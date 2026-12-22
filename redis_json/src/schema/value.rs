/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::{Change, CheckError};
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

// Packed arrays yield owned numbers. All containers and strings borrow the document.
#[derive(Clone)]
pub(super) struct NodeRef<'a>(ValueRef<'a, IValue>, Option<Edit<'a>>);

#[derive(Clone, Copy)]
struct Edit<'a> {
    path: &'a [PTrackerElement],
    change: Change,
    value: Option<&'a IValue>,
}

pub(super) struct ObjectRef<'a>(&'a IValue, Option<Edit<'a>>);

impl<'a> ObjectRef<'a> {
    fn inserted(&self) -> Option<(&'a str, NodeRef<'a>)> {
        match self.1? {
            Edit {
                path: [PTrackerElement::Key(key)],
                change: Change::Insert { .. },
                value: Some(v),
            } => Some((key, view(v))),
            _ => None,
        }
    }

    fn member(&self, key: &str, original: ValueRef<'a, IValue>) -> Option<NodeRef<'a>> {
        if let Some(edit) = self.1 {
            if let [PTrackerElement::Key(name), rest @ ..] = edit.path {
                if name == key {
                    return if rest.is_empty() {
                        edit.value.map(view)
                    } else {
                        Some(NodeRef(original, Some(Edit { path: rest, ..edit })))
                    };
                }
            }
        }
        Some(NodeRef(original, None))
    }
}

pub(super) fn view(v: &IValue) -> NodeRef<'_> {
    NodeRef(ValueRef::Borrowed(v), None)
}

impl<'a> NodeRef<'a> {
    pub(super) fn with_edit(
        mut self,
        path: &'a [PTrackerElement],
        change: Change,
        value: Option<&'a IValue>,
    ) -> Self {
        self.1 = Some(Edit {
            path,
            change,
            value,
        });
        self
    }

    pub(super) fn validate(
        &self,
        validator: &Validator<Model>,
        base: &[PTrackerElement],
    ) -> Result<(), CheckError<'a>> {
        validator.validate(self.clone()).map_err(|error| {
            let path = self.clone().error_path(base, error.instance_path().as_str());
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
            let child = self.child(&step);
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
                self.as_array()?.get_index(*index).map(|v| Self(v, None))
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
    type Object = ObjectRef<'a>;
    type Array = &'a IValue;
    type Number = Number;
    fn as_object(&self) -> Option<Self::Object> {
        match self.0 {
            ValueRef::Borrowed(v) if v.is_object() => Some(ObjectRef(v, self.1)),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<Self::Array> {
        match self.0 {
            ValueRef::Borrowed(v) if v.is_array() => Some(v),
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
        if self.1.is_some() {
            return None;
        }
        match self.0 {
            ValueRef::Borrowed(v) => Some(NodeIdentity::new(std::ptr::from_ref(v) as usize)),
            _ => None,
        }
    }

    // Materialized only when required by the library, e.g. for literal comparisons.
    fn to_value(&self) -> Cow<'a, Value> {
        if self.1.is_some() {
            if let Some(object) = self.as_object() {
                return Cow::Owned(Value::Object(
                    object
                        .members()
                        .map(|(key, child)| (key.to_owned(), child.to_value().into_owned()))
                        .collect(),
                ));
            }
        }
        Cow::Owned(serde_json::to_value(&*self.0).expect("IValue represents JSON"))
    }
}

impl<'a> Object<'a, Model> for ObjectRef<'a> {
    type Node = NodeRef<'a>;
    type MemberName = &'a str;
    type MembersIter = Box<dyn Iterator<Item = (&'a str, NodeRef<'a>)> + 'a>;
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

    fn get(&self, key: &String) -> Option<NodeRef<'a>> {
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

impl<'a> Array<'a, Model> for &'a IValue {
    type Node = NodeRef<'a>;
    type ElementsIter = Box<dyn Iterator<Item = NodeRef<'a>> + 'a>;
    fn len(&self) -> usize {
        SelectValue::len(*self).expect("container node")
    }

    fn elements(&self) -> Self::ElementsIter {
        Box::new(self.values().expect("array node").map(|v| NodeRef(v, None)))
    }
}
