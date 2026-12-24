/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::{Change, CheckError, TypedUpdate};
use std::borrow::Cow;

use crate::key_value::KeyValue;
use ijson::IValue;
use json_path::json_path::{PTracker, PTrackerElement};
use json_path::select_value::{SelectValue, SelectValueType as Kind, ValueRef};
use jsonschema::{
    json::{Array, Json, Node, NodeIdentity, Object},
    JsonType, Validator,
};
use serde_json::{Number, Value};

pub(super) struct Model;

// Each insertion borrows the actual branch built by auto-create.
pub(super) type Updates<'a> = &'a [(&'a TypedUpdate, Option<&'a IValue>)];

#[derive(Clone)]
pub(super) struct NodeRef<'a>(ValueRef<'a, IValue>, Updates<'a>, usize);

#[derive(Clone, Copy)]
pub(super) struct ContainerRef<'a>(&'a IValue, Updates<'a>, usize);

impl<'a> ContainerRef<'a> {
    fn child(
        &self,
        original: Option<ValueRef<'a, IValue>>,
        cmp: impl Fn(&PTrackerElement) -> std::cmp::Ordering,
    ) -> Option<NodeRef<'a>> {
        let Self(_, updates, depth) = *self;
        // Sorted paths with the same next step form one contiguous slice.
        let matches: Updates<'a> = match updates {
            [(update, _)] if cmp(&update.path()[depth]).is_eq() => updates,
            [] | [_] => &[],
            _ => {
                let start = updates.partition_point(|(u, _)| cmp(&u.path()[depth]).is_lt());
                let tail = &updates[start..];
                &tail[..tail.partition_point(|(u, _)| cmp(&u.path()[depth]).is_eq())]
            }
        };
        if let Some((update, value)) = matches.first() {
            if update.path().len() == depth + 1 {
                if original.is_none() && !matches!(update, TypedUpdate::Add(_)) {
                    return None;
                }
                return value.map(view);
            }
        }
        Some(NodeRef(original?, matches, depth + 1))
    }

    fn member(&self, key: &str, original: Option<ValueRef<'a, IValue>>) -> Option<NodeRef<'a>> {
        self.child(original, |step| match step {
            PTrackerElement::Key(name) => name.as_str().cmp(key),
            PTrackerElement::Index(_) => std::cmp::Ordering::Greater,
        })
    }

    fn element(&self, index: usize, original: ValueRef<'a, IValue>) -> Option<NodeRef<'a>> {
        self.child(Some(original), |step| {
            step.cmp(&PTrackerElement::Index(index))
        })
    }

    fn final_len(&self) -> usize {
        for (update, _) in self.1 {
            if update.path().len() == self.2 + 1 {
                if let Some(Change::Insert { final_len } | Change::Remove { final_len }) =
                    update.change()
                {
                    return final_len;
                }
            }
        }
        SelectValue::len(self.0).expect("container node")
    }

    fn inserted(&self) -> impl Iterator<Item = (&'a str, NodeRef<'a>)> + 'a {
        let Self(_, updates, depth) = *self;
        updates.iter().filter_map(move |&(update, value)| {
            let TypedUpdate::Add(add) = update else {
                return None;
            };
            let [PTrackerElement::Key(key)] = &add.path.elements[depth..] else {
                return None;
            };
            Some((key.as_str(), view(value?)))
        })
    }
}

pub(super) fn view(v: &IValue) -> NodeRef<'_> {
    NodeRef(ValueRef::Borrowed(v), &[], 0)
}

impl<'a> NodeRef<'a> {
    pub(super) fn container_len(&self) -> Option<usize> {
        SelectValue::len(&*self.0)
    }

    pub(super) fn with_updates(mut self, updates: Updates<'a>) -> Self {
        self.1 = updates;
        self
    }

    pub(super) fn validate(
        &self,
        validator: &Validator<Model>,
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
            let child = match (&step, self.1.first()) {
                (Index(index), Some((TypedUpdate::Remove { .. }, _))) => self
                    .as_array()
                    .and_then(|array| array.elements().nth(*index)),
                _ => self.child(&step),
            };
            elements.push(step);
            let Some(child) = child else { break };
            self = child;
        }
        KeyValue::<IValue>::format_path(&PTracker { elements })
    }

    pub(super) fn child(&self, step: &PTrackerElement) -> Option<Self> {
        match step {
            PTrackerElement::Key(name) => self.as_object()?.get(name),
            PTrackerElement::Index(index) => {
                let array = self.as_array()?;
                array.element(*index, array.0.get_index(*index)?)
            }
        }
    }
}

impl Json for Model {
    type Node<'a> = NodeRef<'a>;
    type PreparedKey = String;
    type StringBuffer = IValue;
    const ACYCLIC: bool = true;
    fn prepare_key(k: &str) -> String {
        k.to_owned()
    }

    fn with_string_node<T>(b: &mut IValue, s: &str, f: impl FnOnce(NodeRef<'_>) -> T) -> T {
        *b = IValue::from(s);
        f(view(b))
    }
}

impl<'a> Node<'a, Model> for NodeRef<'a> {
    type Object = ContainerRef<'a>;
    type Array = ContainerRef<'a>;
    type Number = Number;
    fn as_object(&self) -> Option<Self::Object> {
        match self.0 {
            ValueRef::Borrowed(v) if v.is_object() => Some(ContainerRef(v, self.1, self.2)),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<Self::Array> {
        match self.0 {
            ValueRef::Borrowed(v) if v.is_array() => Some(ContainerRef(v, self.1, self.2)),
            _ => None,
        }
    }

    fn as_string(&self) -> Option<Cow<'a, str>> {
        match self.0 {
            ValueRef::Borrowed(v) => v.as_str().map(Cow::Borrowed),
            _ => None,
        }
    }

    fn as_number(&self) -> Option<Number> {
        let n = self.0.as_number()?;
        if !n.has_decimal_point() {
            if let Some(v) = n.to_i64() {
                return Some(v.into());
            }
            if let Some(v) = n.to_u64() {
                return Some(v.into());
            }
        }
        Number::from_f64(n.to_f64_lossy())
    }

    fn as_boolean(&self) -> Option<bool> {
        self.0.to_bool()
    }

    fn is_null(&self) -> bool {
        self.0.is_null()
    }

    fn json_type(&self) -> JsonType {
        match self.0.get_type() {
            Kind::Null => JsonType::Null,
            Kind::Bool => JsonType::Boolean,
            Kind::Object => JsonType::Object,
            Kind::String => JsonType::String,
            Kind::Array => JsonType::Array,
            _ => JsonType::Number,
        }
    }

    fn identity(&self) -> Option<NodeIdentity> {
        if !self.1.is_empty() {
            return None;
        }
        match self.0 {
            ValueRef::Borrowed(v) => Some(NodeIdentity::new(std::ptr::from_ref(v) as usize)),
            _ => None,
        }
    }

    // Materialized only when required by the library, e.g. for literal comparisons.
    fn to_value(&self) -> Cow<'a, Value> {
        if !self.1.is_empty() {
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
        Cow::Owned(serde_json::to_value(&*self.0).expect("IValue represents JSON"))
    }
}

impl<'a> Object<'a, Model> for ContainerRef<'a> {
    type Node = NodeRef<'a>;
    type MemberName = &'a str;
    type MembersIter = Box<dyn Iterator<Item = (&'a str, NodeRef<'a>)> + 'a>;
    fn len(&self) -> usize {
        self.final_len()
    }

    fn get(&self, key: &String) -> Option<NodeRef<'a>> {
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

impl<'a> Array<'a, Model> for ContainerRef<'a> {
    type Node = NodeRef<'a>;
    type ElementsIter = Box<dyn Iterator<Item = NodeRef<'a>> + 'a>;
    fn len(&self) -> usize {
        // SET only replaces array elements and never changes the array length.
        if matches!(self.1.first(), Some((TypedUpdate::Remove { .. }, _))) {
            return self.final_len();
        }
        SelectValue::len(self.0).expect("array node")
    }

    fn elements(&self) -> Self::ElementsIter {
        let array = *self;
        Box::new(
            self.0
                .values()
                .expect("array node")
                .enumerate()
                .filter_map(move |(i, v)| array.element(i, v)),
        )
    }
}
