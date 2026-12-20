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

use std::collections::HashMap;

use ijson::IValue;
use jsonschema::{paths::Location, Draft, ValidationError, Validator};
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

pub(crate) struct Schema {
    validators: HashMap<String, Validator<Model>>,
}

impl Schema {
    /// Parse with serde_json's default recursion guard, as for ordinary JSON.
    pub(crate) fn compile(input: &[u8]) -> Result<Self, DefinitionError> {
        let schema: Value = serde_json::from_slice(input).map_err(DefinitionError::Json)?;
        let mut nodes = Vec::new();
        collect_schemas(&schema, Location::new(), &mut nodes)?;

        // build_map also visits literal objects in enum/const and silently
        // omits failed compilations. Only compile the checked schema positions.
        let options = jsonschema::options_for::<Model>().with_draft(Draft::Draft202012);
        let mut validators = HashMap::with_capacity(nodes.len());
        for (path, node) in nodes {
            let validator = options
                .build(node)
                .map_err(|err| DefinitionError::Invalid {
                    path: format!("{path}{}", err.instance_path()),
                    reason: err.masked().to_string(),
                })?;
            validators.insert(format!("#{path}"), validator);
        }
        Ok(Self { validators })
    }

    pub(crate) fn validate<'a>(&self, document: &'a IValue) -> Result<(), CheckError<'a>> {
        self.validate_at("#", document)
    }

    /// The fragment selects a schema, e.g. #/properties/users/items.
    /// The returned instance path is relative to the supplied value.
    pub(crate) fn validate_at<'a>(
        &self,
        fragment: &str,
        value: &'a IValue,
    ) -> Result<(), CheckError<'a>> {
        self.validators
            .get(fragment)
            .ok_or(CheckError::UnknownSchemaPath)?
            .validate(view(value))
            .map_err(CheckError::Violation)
    }

    pub(crate) fn errors<'a>(
        &'a self,
        document: &'a IValue,
    ) -> impl Iterator<Item = ValidationError<'a>> + 'a {
        self.validators["#"].iter_errors(view(document))
    }
}

fn collect_schemas<'a>(
    schema: &'a Value,
    path: Location,
    nodes: &mut Vec<(Location, &'a Value)>,
) -> Result<(), DefinitionError> {
    nodes.push((path.clone(), schema));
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
                        collect_schemas(child, parent.join(name.as_str()), nodes)?;
                    }
                }
            }
            "items" | "additionalProperties" => {
                collect_schemas(value, path.join(key.as_str()), nodes)?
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
