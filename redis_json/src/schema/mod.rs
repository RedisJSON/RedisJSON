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
    Violation(ValidationError<'a>),
}

/// Each node validates the whole subtree rooted at its document path.
pub(crate) struct Schema {
    validator: Validator<Model>,
    properties: HashMap<String, Self>,
    items: Option<Box<Self>>,
    additional_properties: Option<Box<Self>>,
}

impl Schema {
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
        })
    }

    pub(crate) fn validate<'a>(&self, document: &'a IValue) -> Result<(), CheckError<'a>> {
        self.validator
            .validate(view(document))
            .map_err(CheckError::Violation)
    }

    /// Walk a resolved document path without encoding a JSON Pointer.
    /// An empty path selects the root. Errors are relative to the supplied value.
    pub(crate) fn validate_at<'a>(
        &self,
        path: &[PTrackerElement],
        value: &'a IValue,
    ) -> Result<(), CheckError<'a>> {
        let mut node = self;
        for step in path {
            node = match step {
                PTrackerElement::Key(name) => node
                    .properties
                    .get(name)
                    .or(node.additional_properties.as_deref()),
                PTrackerElement::Index(_) => node.items.as_deref(),
            }
            .ok_or(CheckError::UnknownSchemaPath)?;
        }
        node.validate(value)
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
