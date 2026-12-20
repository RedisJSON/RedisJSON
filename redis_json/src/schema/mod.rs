/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! Compiled Draft 2020-12 checks for RedisJSON values. Policy and path selection
//! belong to the caller, which knows the proposed edit and its document path.

#[cfg(test)]
mod tests;
mod value;

use std::{collections::HashMap, sync::Arc};

use ijson::IValue;
use json_path::json_path::PTrackerElement;
use jsonschema::{paths::Location, Draft, Retrieve, ValidationError, ValidationOptions, Validator};
use serde_json::Value;
use value::{view, Model};

const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

#[derive(Debug)]
pub(crate) enum DefinitionError {
    Json(serde_json::Error),
    UnsupportedKeyword(Location),
    UnsupportedDialect(Location),
    Invalid { path: String, reason: String },
}

#[derive(Debug)]
pub(crate) enum CheckError<'a> {
    UnknownSchemaPath,
    MissingValue,
    ParentViolation(&'static str),
    Violation(ValidationError<'a>),
}

/// Each node validates the whole subtree rooted at its document path.
pub(crate) struct Schema {
    validator: Validator<Model>,
    properties: HashMap<String, Self>,
    items: Option<Box<Self>>,
    additional_properties: Option<Box<Self>>,
    local_rules: Option<Box<LocalRules>>,
}

/// The final length is the parent container's size after the proposed change.
#[derive(Clone, Copy)]
pub(crate) enum Change {
    Replace,
    Insert { final_len: usize },
    Remove { final_len: usize },
}

struct LocalRules {
    required: Box<[Box<str>]>,
    min_properties: u64,
    max_properties: u64,
    min_items: u64,
    max_items: u64,
}

impl LocalRules {
    fn from_schema(schema: &Value) -> Option<Box<Self>> {
        let object = schema.as_object()?;
        // The validator has checked the bounds. Draft 2020-12 also accepts 2.0.
        let bound = |key: &str, default| {
            object
                .get(key)
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|n| n as u64)))
                .unwrap_or(default)
        };
        let min_properties = bound("minProperties", 0);
        let max_properties = bound("maxProperties", u64::MAX);
        let min_items = bound("minItems", 0);
        let max_items = bound("maxItems", u64::MAX);
        let required = object.get("required").and_then(Value::as_array);
        if required.is_none_or(Vec::is_empty)
            && min_properties == 0
            && max_properties == u64::MAX
            && min_items == 0
            && max_items == u64::MAX
        {
            return None;
        }

        Some(Box::new(Self {
            required: required
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(Box::from)
                .collect(),
            min_properties,
            max_properties,
            min_items,
            max_items,
        }))
    }
}

impl Schema {
    /// Return the first structural keyword violated by an edit to a direct child.
    fn parent_violation(&self, child: &PTrackerElement, change: Change) -> Option<&'static str> {
        use PTrackerElement::{Index, Key};

        let rules = self.local_rules.as_deref()?;
        match (child, change) {
            (Key(_), Change::Insert { final_len }) if final_len as u64 > rules.max_properties => {
                Some("maxProperties")
            }
            (Key(name), Change::Remove { .. })
                if rules.required.iter().any(|key| key.as_ref() == name) =>
            {
                Some("required")
            }
            (Key(_), Change::Remove { final_len }) if (final_len as u64) < rules.min_properties => {
                Some("minProperties")
            }
            (Index(_), Change::Insert { final_len }) if final_len as u64 > rules.max_items => {
                Some("maxItems")
            }
            (Index(_), Change::Remove { final_len }) if (final_len as u64) < rules.min_items => {
                Some("minItems")
            }
            _ => None,
        }
    }

    pub(crate) fn compile(input: &[u8]) -> Result<Self, DefinitionError> {
        let schema: Value = serde_json::from_slice(input).map_err(DefinitionError::Json)?;
        // Reject unsupported rules anywhere before handing the root to the compiler.
        check_keywords(&schema, Location::new())?;
        let options = jsonschema::options_for::<Model>().with_draft(Draft::Draft202012);
        Self::build(&schema, Location::new(), &options)
    }

    fn build(
        schema: &Value,
        path: Location,
        options: &ValidationOptions<'_, Arc<dyn Retrieve>, Model>,
    ) -> Result<Self, DefinitionError> {
        let validator = options
            .build(schema)
            .map_err(|err| DefinitionError::Invalid {
                path: format!("{path}{}", err.instance_path()),
                reason: err.masked().to_string(),
            })?;

        let mut properties = HashMap::new();
        if let Some(fields) = schema.get("properties").and_then(Value::as_object) {
            properties.reserve(fields.len());
            let parent = path.join("properties");
            for (name, child) in fields {
                let node = Self::build(child, parent.join(name.as_str()), options)?;
                properties.insert(name.clone(), node);
            }
        }
        let child = |keyword: &str| {
            schema
                .get(keyword)
                .map(|node| Self::build(node, path.join(keyword), options).map(Box::new))
                .transpose()
        };
        Ok(Self {
            validator,
            properties,
            items: child("items")?,
            additional_properties: child("additionalProperties")?,
            local_rules: LocalRules::from_schema(schema),
        })
    }

    pub(crate) fn validate<'a>(&self, document: &'a IValue) -> Result<(), CheckError<'a>> {
        self.validator
            .validate(view(document))
            .map_err(CheckError::Violation)
    }

    /// Walk a resolved document path without encoding a JSON Pointer.
    /// Only the immediate parent changes size. Removal needs no child validator
    /// or replacement value, and removing the root has no parent constraints.
    pub(crate) fn validate_at<'a>(
        &self,
        path: &[PTrackerElement],
        change: Change,
        value: Option<&'a IValue>,
    ) -> Result<(), CheckError<'a>> {
        let mut node = self;
        for (index, step) in path.iter().enumerate() {
            if index + 1 == path.len() {
                if let Some(keyword) = node.parent_violation(step, change) {
                    return Err(CheckError::ParentViolation(keyword));
                }
                if matches!(change, Change::Remove { .. }) {
                    return Ok(());
                }
            }
            node = match step {
                PTrackerElement::Key(name) => node
                    .properties
                    .get(name)
                    .or(node.additional_properties.as_deref()),
                PTrackerElement::Index(_) => node.items.as_deref(),
            }
            .ok_or(CheckError::UnknownSchemaPath)?;
        }
        match change {
            Change::Remove { .. } => Ok(()),
            Change::Replace | Change::Insert { .. } => {
                node.validate(value.ok_or(CheckError::MissingValue)?)
            }
        }
    }

    pub(crate) fn errors<'a>(
        &'a self,
        document: &'a IValue,
    ) -> impl Iterator<Item = ValidationError<'a>> + 'a {
        self.validator.iter_errors(view(document))
    }
}

fn check_keywords(schema: &Value, path: Location) -> Result<(), DefinitionError> {
    // The library checks keyword types and boolean schemas during compilation.
    let Some(object) = schema.as_object() else {
        return Ok(());
    };
    for (key, value) in object {
        match key.as_str() {
            "$schema" if value != DIALECT => {
                return Err(DefinitionError::UnsupportedDialect(path.join("$schema")))
            }
            "properties" => {
                if let Some(properties) = value.as_object() {
                    let parent = path.join("properties");
                    for (name, child) in properties {
                        check_keywords(child, parent.join(name.as_str()))?;
                    }
                }
            }
            "items" | "additionalProperties" => check_keywords(value, path.join(key.as_str()))?,
            "$schema" | "title" | "description" | "type" | "required" | "minProperties"
            | "maxProperties" | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
            | "multipleOf" | "minLength" | "maxLength" | "enum" | "const" | "minItems"
            | "maxItems" => {}
            _ => return Err(DefinitionError::UnsupportedKeyword(path.join(key.as_str()))),
        }
    }
    Ok(())
}
