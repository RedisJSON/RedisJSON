/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::{ArrayDelta, Change, CheckError, Edit};
use std::borrow::Cow;

use crate::key_value::KeyValue;
use json_path::json_path::{PTracker, PTrackerElement};
use json_path::select_value::{SelectValue, SelectValueType as Kind, ValueRef};
use jsonschema::{
    json::{cmp, Array, Json, Node, NodeIdentity, Object},
    JsonType, Validator,
};
use serde_json::{Number, Value};

pub trait SchemaValue: SelectValue + 'static {}
impl<V: SelectValue + 'static> SchemaValue for V {}

pub(super) struct Model<V>(std::marker::PhantomData<fn() -> V>);

type Updates<'a, V> = &'a [Edit<'a, V>];

#[derive(Clone)]
pub(super) enum NodeRef<'a, V: SelectValue> {
    Value(ValueRef<'a, V>, Updates<'a, V>, usize),
    PropertyName(&'a str),
}

pub(super) struct ContainerRef<'a, V>(&'a V, Updates<'a, V>, usize);

impl<V> Copy for ContainerRef<'_, V> {}
impl<V> Clone for ContainerRef<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, V: SchemaValue> ArrayDelta<'a, V> {
    pub(super) fn len(&self) -> usize {
        self.before.len() + self.values.len() * self.repeats + self.after.len()
    }

    /// Map a final index to a borrowed operand or an original array element.
    /// Only original elements can have pending edits below them.
    fn get(&self, array: ContainerRef<'a, V>, index: usize) -> Option<NodeRef<'a, V>> {
        let added = self.values.len() * self.repeats;
        let original = if index < self.before.len() {
            self.before.start + index
        } else {
            let offset = index - self.before.len();
            if offset < added {
                return Some(view(&self.values[offset % self.values.len()]));
            }
            self.after.clone().nth(offset - added)?
        };
        array.element(original, array.0.get_index(original)?)
    }
}

impl<'a, V: SchemaValue> ContainerRef<'a, V> {
    fn child(
        &self,
        original: Option<ValueRef<'a, V>>,
        cmp: impl Fn(&PTrackerElement) -> std::cmp::Ordering,
    ) -> Option<NodeRef<'a, V>> {
        let Self(_, updates, depth) = *self;
        // Sorted paths with the same next step form one contiguous slice.
        let matches: Updates<'a, V> = match updates {
            [update] if cmp(&update.path[depth]).is_eq() => updates,
            [] | [_] => &[],
            _ => {
                let start = updates.partition_point(|u| cmp(&u.path[depth]).is_lt());
                let tail = &updates[start..];
                &tail[..tail.partition_point(|u| cmp(&u.path[depth]).is_eq())]
            }
        };
        if let Some(edit) = matches.first() {
            if edit.path.len() == depth + 1 {
                return match edit.change {
                    Change::Remove { .. } => None,
                    Change::Replace(value) => original.map(|_| view(value)),
                    Change::Insert { value, .. } => Some(view(value)),
                    Change::Array(_) => Some(NodeRef::Value(original?, matches, depth + 1)),
                };
            }
        }
        Some(NodeRef::Value(original?, matches, depth + 1))
    }

    fn member(&self, key: &str, original: Option<ValueRef<'a, V>>) -> Option<NodeRef<'a, V>> {
        self.child(original, |step| match step {
            PTrackerElement::Key(name) => name.as_str().cmp(key),
            PTrackerElement::Index(_) => std::cmp::Ordering::Greater,
        })
    }

    /// Sorted edits put a change to the array itself before its children.
    fn split_array(mut self) -> (Self, Option<&'a ArrayDelta<'a, V>>) {
        if let [Edit {
            path,
            change: Change::Array(delta),
        }, rest @ ..] = self.1
        {
            if path.len() == self.2 {
                self.1 = rest;
                return (self, Some(delta));
            }
        }
        (self, None)
    }

    fn element(&self, index: usize, original: ValueRef<'a, V>) -> Option<NodeRef<'a, V>> {
        self.child(Some(original), |step| {
            step.cmp(&PTrackerElement::Index(index))
        })
    }

    fn final_len(&self) -> usize {
        for update in self.1 {
            if update.path.len() == self.2 + 1 {
                if let Change::Insert { final_len, .. } | Change::Remove { final_len } =
                    update.change
                {
                    return final_len;
                }
            }
        }
        SelectValue::len(self.0).expect("container node")
    }

    fn inserted(&self) -> impl Iterator<Item = (&'a str, NodeRef<'a, V>)> + 'a {
        let Self(_, updates, depth) = *self;
        updates.iter().filter_map(move |edit| {
            let Change::Insert { value, .. } = edit.change else {
                return None;
            };
            let [PTrackerElement::Key(key)] = &edit.path[depth..] else {
                return None;
            };
            Some((key.as_str(), view(value)))
        })
    }
}

pub(super) fn view<V: SchemaValue>(v: &V) -> NodeRef<'_, V> {
    NodeRef::Value(ValueRef::Borrowed(v), &[], 0)
}

impl<'a, V: SchemaValue> NodeRef<'a, V> {
    fn value(&self) -> Option<&V> {
        match self {
            Self::Value(v, _, _) => Some(v),
            Self::PropertyName(_) => None,
        }
    }

    pub(super) fn with_updates(mut self, updates: Updates<'a, V>) -> Self {
        if let Self::Value(_, edits, _) = &mut self {
            *edits = updates;
        }
        self
    }

    pub(super) fn validate(
        &self,
        validator: &Validator<Model<V>>,
        base: &[PTrackerElement],
    ) -> Result<(), CheckError<'a>> {
        validator.validate(self.clone()).map_err(|error| {
            let path = self
                .clone()
                .error_path(base, error.instance_path().as_str());
            CheckError::Violation(error, path)
        })
    }

    /// Resolve a validator's relative JSON Pointer against the same view it checked.
    pub(super) fn error_path(mut self, base: &[PTrackerElement], pointer: &str) -> String {
        use PTrackerElement::{Index, Key};
        let mut elements = base.to_vec();
        for token in pointer.split('/').skip(1) {
            let step = match token.parse() {
                Ok(index) if self.as_array().is_some() => Index(index),
                _ => Key(token.replace("~1", "/").replace("~0", "~")),
            };
            // Validator pointers use post-delete indices, while edit paths refer to the original array.
            let child = match (&step, &self) {
                (
                    Index(index),
                    Self::Value(
                        _,
                        [Edit {
                            change: Change::Remove { .. },
                            ..
                        }, ..],
                        _,
                    ),
                ) => self
                    .as_array()
                    .and_then(|array| array.elements().nth(*index)),
                _ => self.child(&step),
            };
            elements.push(step);
            let Some(child) = child else { break };
            self = child;
        }
        KeyValue::<V>::format_path(&PTracker { elements })
    }

    pub(super) fn child(&self, step: &PTrackerElement) -> Option<Self> {
        match step {
            PTrackerElement::Key(name) => self.as_object()?.get(name),
            PTrackerElement::Index(index) => {
                let (array, delta) = self.as_array()?.split_array();
                match delta {
                    Some(delta) => delta.get(array, *index),
                    None => array.element(*index, array.0.get_index(*index)?),
                }
            }
        }
    }
}

impl<V: SchemaValue> Json for Model<V> {
    type Node<'a> = NodeRef<'a, V>;
    type PreparedKey = String;
    type StringBuffer = ();
    const ACYCLIC: bool = true;
    fn prepare_key(k: &str) -> String {
        k.to_owned()
    }

    fn with_string_node<T>(_: &mut (), s: &str, f: impl FnOnce(NodeRef<'_, V>) -> T) -> T {
        f(NodeRef::PropertyName(s))
    }
}

impl<'a, V: SchemaValue> Node<'a, Model<V>> for NodeRef<'a, V> {
    type Object = ContainerRef<'a, V>;
    type Array = ContainerRef<'a, V>;
    type Number = Number;
    fn as_object(&self) -> Option<Self::Object> {
        match self {
            Self::Value(ValueRef::Borrowed(v), edits, depth) if v.get_type() == Kind::Object => {
                Some(ContainerRef(v, edits, *depth))
            }
            _ => None,
        }
    }

    fn as_array(&self) -> Option<Self::Array> {
        match self {
            Self::Value(ValueRef::Borrowed(v), edits, depth) if v.is_array() => {
                Some(ContainerRef(v, edits, *depth))
            }
            _ => None,
        }
    }

    fn as_string(&self) -> Option<Cow<'a, str>> {
        match self {
            Self::PropertyName(name) => Some(Cow::Borrowed(*name)),
            Self::Value(ValueRef::Borrowed(v), ..) => v.as_str().map(Cow::Borrowed),
            _ => None,
        }
    }

    fn as_number(&self) -> Option<Number> {
        let v = self.value()?;
        match v.get_type() {
            Kind::Long => v.get_long().map(Number::from),
            // Double also includes u64 values above i64::MAX. Preserve the
            // backend's numeric representation without converting through f64.
            Kind::Double => match serde_json::to_value(v).ok()? {
                Value::Number(n) => Some(n),
                _ => None,
            },
            _ => None,
        }
    }

    fn as_boolean(&self) -> Option<bool> {
        self.value()?.get_bool()
    }

    fn is_null(&self) -> bool {
        self.json_type() == JsonType::Null
    }

    fn json_type(&self) -> JsonType {
        match self.value().map_or(Kind::String, SelectValue::get_type) {
            Kind::Null => JsonType::Null,
            Kind::Bool => JsonType::Boolean,
            Kind::Object => JsonType::Object,
            Kind::String => JsonType::String,
            Kind::Array => JsonType::Array,
            _ => JsonType::Number,
        }
    }

    fn identity(&self) -> Option<NodeIdentity> {
        match self {
            Self::Value(ValueRef::Borrowed(v), [], _) => {
                Some(NodeIdentity::new(std::ptr::from_ref(*v) as usize))
            }
            _ => None,
        }
    }

    // Compare projected children directly, including array inserts and removals.
    fn equals_value(&self, expected: &Value) -> bool {
        match expected {
            Value::Null => self.is_null(),
            Value::Bool(b) => self.as_boolean() == Some(*b),
            Value::String(s) => self.as_string().as_deref() == Some(s.as_str()),
            Value::Number(n) => self
                .as_number()
                .is_some_and(|actual| cmp::equal_numbers(&actual, n)),
            Value::Array(items) => self.as_array().is_some_and(|array| {
                Array::len(&array) == items.len()
                    && array
                        .elements()
                        .zip(items)
                        .all(|(v, expected)| v.equals_value(expected))
            }),
            Value::Object(fields) => self.as_object().is_some_and(|object| {
                Object::len(&object) == fields.len()
                    && fields.iter().all(|(key, expected)| {
                        object.get(key).is_some_and(|v| v.equals_value(expected))
                    })
            }),
        }
    }

    // Materialized only when required by the library, e.g. for error reporting.
    fn to_value(&self) -> Cow<'a, Value> {
        let (v, edits) = match self {
            Self::PropertyName(name) => return Cow::Owned(Value::from(*name)),
            Self::Value(v, edits, _) => (v, edits),
        };
        if !edits.is_empty() {
            if let Some(object) = self.as_object() {
                return Cow::Owned(Value::Object(
                    object
                        .members()
                        .map(|(key, child)| (key.to_owned(), child.to_value().into_owned()))
                        .collect(),
                ));
            }
            if let Some(array) = self.as_array() {
                return Cow::Owned(Value::Array(
                    array
                        .elements()
                        .map(|v| v.to_value().into_owned())
                        .collect(),
                ));
            }
        }
        Cow::Owned(serde_json::to_value(&**v).expect("SelectValue represents JSON"))
    }
}

impl<'a, V: SchemaValue> Object<'a, Model<V>> for ContainerRef<'a, V> {
    type Node = NodeRef<'a, V>;
    type MemberName = &'a str;
    type MembersIter = Box<dyn Iterator<Item = (&'a str, NodeRef<'a, V>)> + 'a>;
    fn len(&self) -> usize {
        self.final_len()
    }

    fn get(&self, key: &String) -> Option<NodeRef<'a, V>> {
        self.member(key, self.0.get_key(key))
    }

    fn members(&self) -> Self::MembersIter {
        let object = *self;
        Box::new(
            self.0
                .items()
                .expect("object node")
                .filter_map(move |(k, v)| object.member(k, Some(v)).map(|value| (k, value)))
                .chain(self.inserted()),
        )
    }
}

impl<'a, V: SchemaValue> Array<'a, Model<V>> for ContainerRef<'a, V> {
    type Node = NodeRef<'a, V>;
    type ElementsIter = Box<dyn Iterator<Item = NodeRef<'a, V>> + 'a>;
    fn len(&self) -> usize {
        if let (_, Some(delta)) = self.split_array() {
            return delta.len();
        }
        if matches!(
            self.1.first(),
            Some(Edit {
                change: Change::Remove { .. },
                ..
            })
        ) {
            return self.final_len();
        }
        SelectValue::len(self.0).expect("array node")
    }

    fn elements(&self) -> Self::ElementsIter {
        let (array, delta) = self.split_array();
        if let Some(delta) = delta {
            return Box::new((0..delta.len()).map(move |i| {
                delta
                    .get(array, i)
                    .expect("prepared array ranges are in bounds")
            }));
        }
        Box::new(
            self.0
                .values()
                .expect("array node")
                .enumerate()
                .filter_map(move |(i, v)| array.element(i, v)),
        )
    }
}
