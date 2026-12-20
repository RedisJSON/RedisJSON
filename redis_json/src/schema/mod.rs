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
    conditional: Option<Box<Conditional>>,
}

struct Conditional {
    dependencies: ConditionalDependencies,
    validator: Validator<Model>,
}

/// A change to any of these direct children can affect the same conditional.
enum ConditionalDependencies {
    Fields(Box<[Box<str>]>),
    AnyChild,
}

impl ConditionalDependencies {
    fn affected_by(&self, step: &PTrackerElement) -> bool {
        match (self, step) {
            (Self::AnyChild, _) => true,
            (Self::Fields(fields), PTrackerElement::Key(name)) => fields
                .binary_search_by(|field| field.as_ref().cmp(name.as_str()))
                .is_ok(),
            (Self::Fields(_), PTrackerElement::Index(_)) => false,
        }
    }

    fn from_schema(schema: &Value) -> Option<Self> {
        let mut fields = Vec::new();
        if Self::collect(schema, &mut fields) {
            return Some(Self::AnyChild);
        }
        if fields.is_empty() {
            return None;
        }
        fields.sort_unstable();
        fields.dedup();
        Some(Self::Fields(fields.into_iter().map(Box::from).collect()))
    }

    /// Return true when the conditional reads the container as a whole.
    fn collect<'a>(schema: &'a Value, fields: &mut Vec<&'a str>) -> bool {
        let Some(condition) = schema.get("if") else {
            return false;
        };
        let then = schema.get("then");
        let otherwise = schema.get("else");
        if then.is_none() && otherwise.is_none() {
            return false;
        }
        for branch in [Some(condition), then, otherwise].into_iter().flatten() {
            let Some(object) = branch.as_object() else {
                continue;
            };
            for (keyword, value) in object {
                match keyword.as_str() {
                    "properties" => {
                        if let Some(properties) = value.as_object() {
                            fields.extend(properties.keys().map(String::as_str));
                        }
                    }
                    "required" => {
                        if let Some(required) = value.as_array() {
                            fields.extend(required.iter().filter_map(Value::as_str));
                        }
                    }
                    "if" if Self::collect(branch, fields) => return true,
                    "if" | "then" | "else" | "$schema" | "title" | "description" | "type"
                    | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
                    | "multipleOf" | "minLength" | "maxLength" => {}
                    _ => return true,
                }
            }
        }
        false
    }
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
        let compile = |fragment: &Value| {
            options
                .build(fragment)
                .map_err(|err| DefinitionError::Invalid {
                    path: format!("{path}{}", err.instance_path()),
                    reason: err.masked().to_string(),
                })
        };
        let validator = compile(schema)?;
        let conditional = if let Some(dependencies) = ConditionalDependencies::from_schema(schema) {
            // Exclude sibling rules so unrelated violations cannot fail a partial check.
            let fragment = Value::Object(
                ["if", "then", "else"]
                    .into_iter()
                    .filter_map(|key| schema.get(key).map(|value| (key.into(), value.clone())))
                    .collect(),
            );
            Some(Box::new(Conditional {
                dependencies,
                validator: compile(&fragment)?,
            }))
        } else {
            None
        };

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
            conditional,
        })
    }

    pub(crate) fn validate<'a>(&self, document: &'a IValue) -> Result<(), CheckError<'a>> {
        self.validator
            .validate(view(document))
            .map_err(CheckError::Violation)
    }

    /// Only affected conditionals read the document. For resolved object paths,
    /// pass the original document. Array paths still require the post-edit document.
    pub(crate) fn validate_at<'a>(
        &self,
        path: &'a [PTrackerElement],
        change: Change,
        value: Option<&'a IValue>,
        document: Option<&'a IValue>,
    ) -> Result<(), CheckError<'a>> {
        let mut node = self;
        let mut cursor = None;
        for (index, step) in path.iter().enumerate() {
            if let Some(rule) = node
                .conditional
                .as_ref()
                .filter(|rule| rule.dependencies.affected_by(step))
            {
                // Resume at the last checked ancestor instead of walking from the root again.
                let (depth, mut parent) = match cursor {
                    Some(previous) => previous,
                    None => {
                        let mut root = view(document.ok_or(CheckError::MissingValue)?);
                        if path
                            .iter()
                            .all(|step| matches!(step, PTrackerElement::Key(_)))
                        {
                            let proposed = match change {
                                Change::Remove { .. } => None,
                                _ => Some(value.ok_or(CheckError::MissingValue)?),
                            };
                            root = root.with_edit(path, change, proposed);
                        }
                        (0, root)
                    }
                };
                for segment in &path[depth..index] {
                    parent = parent.child(segment).ok_or(CheckError::MissingValue)?;
                }
                rule.validator
                    .validate(parent.clone())
                    .map_err(CheckError::Violation)?;
                cursor = Some((index, parent));
            }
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
            "items" | "additionalProperties" | "if" | "then" | "else" => {
                check_keywords(value, path.join(key.as_str()))?
            }
            "$schema" | "title" | "description" | "type" | "required" | "minProperties"
            | "maxProperties" | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
            | "multipleOf" | "minLength" | "maxLength" | "enum" | "const" | "minItems"
            | "maxItems" => {}
            _ => return Err(DefinitionError::UnsupportedKeyword(path.join(key.as_str()))),
        }
    }
    Ok(())
}
