/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use std::borrow::Cow;

use ijson::IValue;
use json_path::json_path::PTrackerElement;
use json_path::select_value::{SelectValue, SelectValueType as Kind, ValueRef};
use jsonschema::{
    json::{Array, Json, Node, NodeIdentity, Object},
    JsonType,
};
use serde_json::{Number, Value};

pub(super) struct Model;

// Packed arrays yield owned numbers. All containers and strings borrow the document.
#[derive(Clone)]
pub(super) struct NodeRef<'a>(ValueRef<'a, IValue>);

pub(super) fn view(v: &IValue) -> NodeRef<'_> {
    NodeRef(ValueRef::Borrowed(v))
}

impl<'a> NodeRef<'a> {
    pub(super) fn child(&self, step: &PTrackerElement) -> Option<Self> {
        // Owned values are packed numbers and cannot have children.
        let ValueRef::Borrowed(parent) = self.0 else {
            return None;
        };
        match step {
            PTrackerElement::Key(name) => parent.get_key(name),
            PTrackerElement::Index(index) => parent.get_index(*index),
        }
        .map(Self)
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
    type Object = &'a IValue;
    type Array = &'a IValue;
    type Number = Number;
    fn as_object(&self) -> Option<Self::Object> {
        match self.0 {
            ValueRef::Borrowed(v) if v.is_object() => Some(v),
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
        match self.0 {
            ValueRef::Borrowed(v) => Some(NodeIdentity::new(std::ptr::from_ref(v) as usize)),
            _ => None,
        }
    }

    // Materialized only when required by the library, e.g. for literal comparisons.
    fn to_value(&self) -> Cow<'a, Value> {
        Cow::Owned(serde_json::to_value(&*self.0).expect("IValue represents JSON"))
    }
}

impl<'a> Object<'a, Model> for &'a IValue {
    type Node = NodeRef<'a>;
    type MemberName = &'a str;
    type MembersIter = Box<dyn Iterator<Item = (&'a str, NodeRef<'a>)> + 'a>;
    fn len(&self) -> usize {
        SelectValue::len(*self).expect("container node")
    }

    fn get(&self, key: &String) -> Option<NodeRef<'a>> {
        self.get_key(key).map(NodeRef)
    }

    fn members(&self) -> Self::MembersIter {
        Box::new(
            self.items()
                .expect("object node")
                .map(|(k, v)| (k, NodeRef(v))),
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
        Box::new(self.values().expect("array node").map(NodeRef))
    }
}
