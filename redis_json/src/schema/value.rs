/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::Change;
use std::borrow::Cow;

use crate::key_value::KeyValue;
use json_path::json_path::{PTracker, PTrackerElement};
use json_path::select_value::{SelectValue, SelectValueType as Kind, ValueRef};
use jsonschema::{
    json::{cmp, Array, Json, Node, NodeIdentity, Object},
    JsonType,
};
use serde_json::{Number, Value};

pub(crate) trait SchemaValue: SelectValue + 'static {}
impl<V: SelectValue + 'static> SchemaValue for V {}

pub(super) struct Model<V>(std::marker::PhantomData<fn() -> V>);

// Packed arrays yield owned numbers. All containers and strings borrow the document.
#[derive(Clone)]
pub(super) enum NodeRef<'a, V: SelectValue> {
    Value(ValueRef<'a, V>, Option<Edit<'a, V>>),
    // The validator can inspect a property name without creating a backend value.
    PropertyName(&'a str),
}

pub(super) struct Edit<'a, V> {
    path: &'a [PTrackerElement],
    change: Change,
    value: Option<&'a V>,
}

// An edit only holds references, even when the value itself isn't Copy.
impl<V> Copy for Edit<'_, V> {}
impl<V> Clone for Edit<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}

pub(super) struct ObjectRef<'a, V>(&'a V, Option<Edit<'a, V>>);

impl<'a, V: SchemaValue> ObjectRef<'a, V> {
    fn inserted(&self) -> Option<(&'a str, NodeRef<'a, V>)> {
        match self.1? {
            Edit {
                path: [PTrackerElement::Key(key)],
                change: Change::Insert { .. },
                value: Some(v),
            } => Some((key, view(v))),
            _ => None,
        }
    }

    fn member(&self, key: &str, original: ValueRef<'a, V>) -> Option<NodeRef<'a, V>> {
        if let Some(edit) = self.1 {
            if let [PTrackerElement::Key(name), rest @ ..] = edit.path {
                if name == key {
                    return if rest.is_empty() {
                        edit.value.map(view)
                    } else {
                        Some(NodeRef::Value(original, Some(Edit { path: rest, ..edit })))
                    };
                }
            }
        }
        Some(NodeRef::Value(original, None))
    }
}

pub(super) fn view<V: SchemaValue>(v: &V) -> NodeRef<'_, V> {
    NodeRef::Value(ValueRef::Borrowed(v), None)
}

impl<'a, V: SchemaValue> NodeRef<'a, V> {
    fn value(&self) -> Option<&V> {
        match self {
            Self::Value(v, _) => Some(v),
            Self::PropertyName(_) => None,
        }
    }

    pub(super) fn with_edit(
        mut self,
        path: &'a [PTrackerElement],
        change: Change,
        value: Option<&'a V>,
    ) -> Self {
        if let Self::Value(_, edit) = &mut self {
            *edit = Some(Edit {
                path,
                change,
                value,
            });
        }
        self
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
            let child = self.child(&step);
            elements.push(step);
            let Some(child) = child else { break };
            self = child;
        }
        KeyValue::<V>::format_path(&PTracker { elements })
    }

    pub(super) fn child(&self, step: &PTrackerElement) -> Option<Self> {
        match step {
            PTrackerElement::Key(name) => self.as_object()?.get(name),
            PTrackerElement::Index(index) => self
                .as_array()?
                .0
                .get_index(*index)
                .map(|v| Self::Value(v, None)),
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
    type Object = ObjectRef<'a, V>;
    type Array = ArrayRef<'a, V>;
    type Number = Number;
    fn as_object(&self) -> Option<Self::Object> {
        match self {
            Self::Value(ValueRef::Borrowed(v), edit) if v.get_type() == Kind::Object => {
                Some(ObjectRef(v, *edit))
            }
            _ => None,
        }
    }

    fn as_array(&self) -> Option<Self::Array> {
        match self {
            Self::Value(ValueRef::Borrowed(v), _) if v.is_array() => Some(ArrayRef(v)),
            _ => None,
        }
    }

    fn as_string(&self) -> Option<Cow<'a, str>> {
        match self {
            Self::PropertyName(name) => Some(Cow::Borrowed(*name)),
            Self::Value(ValueRef::Borrowed(v), _) => v.as_str().map(Cow::Borrowed),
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
            Self::Value(ValueRef::Borrowed(v), None) => {
                Some(NodeIdentity::new(std::ptr::from_ref(*v) as usize))
            }
            _ => None,
        }
    }

    // Walk the literal so we can look up children without boxing the view's iterators.
    fn equals_value(&self, expected: &Value) -> bool {
        match expected {
            Value::Null => self.is_null(),
            Value::Bool(b) => self.as_boolean() == Some(*b),
            Value::String(s) => self.as_string().as_deref() == Some(s.as_str()),
            Value::Number(n) => self
                .as_number()
                .is_some_and(|actual| cmp::equal_numbers(&actual, n)),
            Value::Array(items) => self.as_array().is_some_and(|array| {
                array.len() == items.len()
                    && items.iter().enumerate().all(|(i, expected)| {
                        array
                            .0
                            .get_index(i)
                            .is_some_and(|v| Self::Value(v, None).equals_value(expected))
                    })
            }),
            Value::Object(fields) => self.as_object().is_some_and(|object| {
                object.len() == fields.len()
                    && fields.iter().all(|(key, expected)| {
                        object.get(key).is_some_and(|v| v.equals_value(expected))
                    })
            }),
        }
    }

    // Materialized only when required by the library, e.g. for error reporting.
    fn to_value(&self) -> Cow<'a, Value> {
        let (v, edit) = match self {
            Self::PropertyName(name) => return Cow::Owned(Value::from(*name)),
            Self::Value(v, edit) => (v, edit),
        };
        if edit.is_some() {
            if let Some(object) = self.as_object() {
                return Cow::Owned(Value::Object(
                    object
                        .members()
                        .map(|(key, child)| (key.to_owned(), child.to_value().into_owned()))
                        .collect(),
                ));
            }
        }
        Cow::Owned(serde_json::to_value(v).expect("SelectValue represents JSON"))
    }
}

impl<'a, V: SchemaValue> Object<'a, Model<V>> for ObjectRef<'a, V> {
    type Node = NodeRef<'a, V>;
    type MemberName = &'a str;
    type MembersIter = Box<dyn Iterator<Item = (&'a str, NodeRef<'a, V>)> + 'a>;
    fn len(&self) -> usize {
        match self.1 {
            Some(Edit {
                path: [_],
                change: Change::Insert { final_len } | Change::Remove { final_len },
                ..
            }) => final_len,
            _ => SelectValue::len(self.0).expect("container node"),
        }
    }

    fn get(&self, key: &String) -> Option<NodeRef<'a, V>> {
        if let Some((name, value)) = self.inserted() {
            if name == key {
                return Some(value);
            }
        }
        self.0.get_key(key).and_then(|v| self.member(key, v))
    }

    fn members(&self) -> Self::MembersIter {
        let object = ObjectRef(self.0, self.1);
        Box::new(
            self.0
                .items()
                .expect("object node")
                .filter_map(move |(k, v)| object.member(k, v).map(|value| (k, value)))
                .chain(self.inserted()),
        )
    }
}

pub(super) struct ArrayRef<'a, V>(&'a V);

impl<'a, V: SchemaValue> Array<'a, Model<V>> for ArrayRef<'a, V> {
    type Node = NodeRef<'a, V>;
    type ElementsIter = Box<dyn Iterator<Item = NodeRef<'a, V>> + 'a>;
    fn len(&self) -> usize {
        SelectValue::len(self.0).expect("container node")
    }

    fn elements(&self) -> Self::ElementsIter {
        Box::new(
            self.0
                .values()
                .expect("array node")
                .map(|v| NodeRef::Value(v, None)),
        )
    }
}
