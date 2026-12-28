/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::*;
use jsonschema::json::conformance;
use serde_json::json;
use PTrackerElement::{Index, Key};

fn iv(value: Value) -> IValue {
    ijson::to_value(value).unwrap()
}

fn compile(schema: Value) -> Schema {
    Schema::compile(&serde_json::to_vec(&schema).unwrap()).unwrap()
}

fn update(path: &[PTrackerElement], change: Change) -> TypedUpdate {
    use crate::{manager::SetUpdateInfo, write_plan::TypedAddUpdateInfo};
    let path = json_path::json_path::PTracker {
        elements: path.to_vec(),
    };
    match change {
        Change::Replace => TypedUpdate::Set(SetUpdateInfo { path }),
        Change::Insert { final_len } => TypedUpdate::Add(TypedAddUpdateInfo {
            path,
            final_len: std::num::NonZeroUsize::new(final_len),
        }),
        Change::Remove { final_len } => TypedUpdate::Remove { path, final_len },
    }
}

impl Schema {
    fn validate_at(
        &self,
        path: &[PTrackerElement],
        change: Change,
        value: Option<&IValue>,
        document: Option<&IValue>,
    ) -> Result<(), CheckError<'static>> {
        let updates = [(&update(path, change), value)];
        self.validate_at_with_view(path, change, value, || {
            Ok(view(document.ok_or(CheckError::MissingValue)?).with_updates(&updates))
        })
        .map_err(|err| match err {
            // The test inspects the error after the local update has gone away.
            CheckError::Violation(e, path) => CheckError::Violation(e.to_owned(), path),
            CheckError::UnknownSchemaPath => CheckError::UnknownSchemaPath,
            CheckError::MissingValue => CheckError::MissingValue,
            CheckError::ParentViolation(rule) => CheckError::ParentViolation(rule),
        })
    }
}

#[test]
fn adapter_conforms_to_json_model() {
    conformance::assert_conformance::<Model>(&view(&iv(conformance::document())));
}

#[test]
fn reuse_schema_for_root_and_subtree() {
    let schema = compile(json!({
        "$schema": DIALECT, "title":"Account", "description":"User profile",
        "type":"object", "required":["age"],
        "properties":{"age":{"type":"integer","minimum":18}}
    }));
    let doc = iv(json!({"age":15}));
    let Err(error) = schema.validate(&doc) else {
        panic!("expected violation")
    };
    assert_eq!(error.instance_path().as_str(), "/age");
    assert_eq!(error.kind().keyword(), "minimum");
    assert_eq!(error.instance().as_ref(), &json!(15));
    assert_eq!(error.schema_path().as_str(), "/properties/age/minimum");
    schema.validate(&iv(json!({"age":18}))).unwrap();
    schema
        .validate_at(
            &[Key("age".into())],
            Change::Replace,
            Some(&iv(json!(21))),
            None,
        )
        .unwrap();
    assert!(schema
        .validate_at(
            &[Key("age".into())],
            Change::Replace,
            Some(&iv(json!(17))),
            None
        )
        .is_err());
    assert!(matches!(
        schema.validate_at(&[Key("missing".into())], Change::Replace, Some(&doc), None),
        Err(CheckError::UnknownSchemaPath)
    ));
}

#[test]
fn nested_arrays_and_escaped_property_paths() {
    let schema = compile(json!({"items":{"properties":{"a/b~c":{"minimum":0}}}}));
    let doc = iv(json!([{"a/b~c":-1},{"a/b~c":-2}]));
    let paths = schema
        .errors(&doc)
        .map(|e| e.instance_path().to_string())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["/0/a~1b~0c", "/1/a~1b~0c"]);
    let path = &[Index(1), Key("a/b~c".into())];
    schema
        .validate_at(path, Change::Replace, Some(&iv(json!(0))), None)
        .unwrap();
    assert!(schema
        .validate_at(path, Change::Replace, Some(&iv(json!(-1))), None)
        .is_err());
}

#[test]
fn rejects_unsupported_rules_in_all_schema_positions() {
    for (schema, expected) in [
        (json!({"$ref":"https://example.org/schema"}), "/$ref"),
        (
            json!({"properties":{"a/b~c":{"pattern":"x"}}}),
            "/properties/a~1b~0c/pattern",
        ),
        (json!({"items":{"not":true}}), "/items/not"),
        (json!({"if":true,"then":{"not":true}}), "/then/not"),
        (
            json!({"additionalProperties":{"format":"email"}}),
            "/additionalProperties/format",
        ),
    ] {
        let Err(DefinitionError::UnsupportedKeyword(path)) =
            Schema::compile(schema.to_string().as_bytes())
        else {
            panic!("accepted {schema}")
        };
        assert_eq!(path.as_str(), expected);
    }
}

#[test]
fn rejects_invalid_definitions() {
    assert!(matches!(Schema::compile(b"{"),Err(DefinitionError::Json(e)) if e.is_eof()));
    assert!(
        matches!(Schema::compile(br#"{"$schema":"draft-07"}"#),Err(DefinitionError::UnsupportedDialect(path)) if path.as_str()=="/$schema")
    );
    let bad = br#"{"properties":{"age":{"minimum":"18"}}}"#;
    assert!(
        matches!(Schema::compile(bad),Err(DefinitionError::Invalid{path,reason}) if path == "/properties/age/minimum" && !reason.is_empty())
    );
    for input in [
        "1",
        "null",
        "[]",
        r#"{"type":"wrong"}"#,
        r#"{"multipleOf":0}"#,
    ] {
        assert!(Schema::compile(input.as_bytes()).is_err(), "{input}");
    }
    let deep = format!(
        "{}true{}",
        r#"{"items":"#.repeat(json_path::select_value::MAX_DEPTH),
        "}".repeat(json_path::select_value::MAX_DEPTH)
    );
    assert!(matches!(
        Schema::compile(deep.as_bytes()),
        Err(DefinitionError::Json(_))
    ));
}

#[test]
fn property_names_and_literal_data_are_not_keywords() {
    let schema = compile(json!({"properties":{
        "pattern":{"const":{"$ref":"data"}},
        "type":{"enum":[{"not":false},[1,2]]}
    }}));
    let doc = iv(json!({"pattern":{"$ref":"data"},"type":[1,2]}));
    schema.validate(&doc).unwrap();
    assert!(matches!(
        schema.validate_at(
            &[Key("pattern".into()), Key("$ref".into())],
            Change::Replace,
            Some(&iv(json!("changed"))),
            Some(&doc)
        ),
        Err(CheckError::Violation(e, path)) if e.kind().keyword() == "const" && path == "$['pattern']"
    ));
    assert!(schema.validate(&iv(json!({"pattern":{}}))).is_err());
}

#[test]
fn type_union_unicode_and_missing_properties() {
    let schema = compile(json!({
        "properties":{"x":{"type":["null","string"],"minLength":1,"maxLength":1}},
        "required":["x"],"additionalProperties":false
    }));
    for value in [json!({"x":null}), json!({"x":"🌳"})] {
        schema.validate(&iv(value)).unwrap();
    }
    for value in [
        json!({}),
        json!({"x":1}),
        json!({"x":"ab"}),
        json!({"x":"a","y":1}),
    ] {
        assert!(schema.validate(&iv(value)).is_err());
    }
}

#[test]
fn boolean_schemas_and_additional_properties() {
    let doc = iv(json!(true));
    compile(json!(true)).validate(&doc).unwrap();
    assert!(compile(json!(false)).validate(&doc).is_err());
    let schema = compile(json!({"additionalProperties":false}));
    assert!(matches!(
        schema.validate_at(&[Key("other".into())], Change::Replace, Some(&doc), None),
        Err(CheckError::Violation(_, _))
    ));
}

#[test]
fn packed_numbers_and_integer_precision() {
    let array = iv(json!([1, 2, 3]));
    assert!(array.as_array().unwrap().as_slice_of::<IValue>().is_none());
    let schema = compile(json!({"items":{"type":"integer","maximum":2}}));
    assert_eq!(
        schema
            .errors(&array)
            .next()
            .unwrap()
            .instance_path()
            .as_str(),
        "/2"
    );
    let schema = compile(json!({"minimum":9007199254740993_i64}));
    assert!(schema.validate(&iv(json!(9007199254740992_i64))).is_err());
    schema.validate(&iv(json!(9007199254740993_i64))).unwrap();
    schema.validate(&iv(json!(u64::MAX))).unwrap();
    let decimal = compile(json!({"multipleOf":0.1}));
    decimal.validate(&iv(json!(0.3))).unwrap();
    assert!(decimal.validate(&iv(json!(0.35))).is_err());
}

#[test]
fn object_array_and_number_bounds() {
    let schema = compile(json!({
        "minProperties":1, "maxProperties":1,
        "additionalProperties":{
            "type":"array", "minItems":1, "maxItems":2,
            "items":{"type":"number","exclusiveMinimum":0,"exclusiveMaximum":3}
        }
    }));
    schema.validate(&iv(json!({"x":[1,2]}))).unwrap();
    for (doc, keyword) in [
        (json!({}), "minProperties"),
        (json!({"a":[1],"b":[2]}), "maxProperties"),
        (json!({"x":[]}), "minItems"),
        (json!({"x":[1,2,1]}), "maxItems"),
        (json!({"x":[0]}), "exclusiveMinimum"),
        (json!({"x":[3]}), "exclusiveMaximum"),
    ] {
        let doc = iv(doc);
        assert_eq!(
            schema.errors(&doc).next().unwrap().kind().keyword(),
            keyword
        );
    }
}

#[test]
fn nested_properties_use_resolved_document_keys() {
    let schema = compile(json!({
        "properties": {
            "address":{"properties":{"street":{"type":"string","minLength":3}}},
            "street":{"type":"integer"}
        }
    }));
    let path = [Key("address".into()), Key("street".into())];
    schema
        .validate_at(&path, Change::Replace, Some(&iv(json!("Oxford"))), None)
        .unwrap();
    let short = iv(json!("Ox"));
    assert!(
        matches!(schema.validate_at(&path, Change::Replace, Some(&short), None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "minLength")
    );
    schema
        .validate_at(
            &[Key("street".into())],
            Change::Replace,
            Some(&iv(json!(7))),
            None,
        )
        .unwrap();
    assert!(
        matches!(schema.validate_at(&[], Change::Replace, Some(&iv(json!({"address":{"street":"Ox"}}))), None),
        Err(CheckError::Violation(e, _)) if e.instance_path().as_str() == "/address/street")
    );
}

#[test]
fn numeric_keys_and_array_indices_select_different_rules() {
    let schema = compile(json!({
        "properties":{"0":{"type":"string"}},
        "items":{"type":"integer"},
        "additionalProperties":false
    }));
    let key = [Key("0".into())];
    let text = iv(json!("zero"));
    schema
        .validate_at(&key, Change::Replace, Some(&text), None)
        .unwrap();
    for index in [0, 42] {
        schema
            .validate_at(&[Index(index)], Change::Replace, Some(&iv(json!(7))), None)
            .unwrap();
        assert!(matches!(
            schema.validate_at(&[Index(index)], Change::Replace, Some(&text), None),
            Err(CheckError::Violation(_, _))
        ));
    }
    assert!(matches!(
        schema.validate_at(&[Key("42".into())], Change::Replace, Some(&text), None),
        Err(CheckError::Violation(_, _))
    ));
}

#[test]
fn additional_properties_can_contain_nested_rules() {
    let schema = compile(json!({
        "properties":{"known":true},
        "additionalProperties":{"items":{"properties":{"age":{"minimum":18}}}}
    }));
    let path = [Key("guest".into()), Index(2), Key("age".into())];
    assert!(
        matches!(schema.validate_at(&path, Change::Replace, Some(&iv(json!(15))), None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "minimum")
    );
    schema
        .validate_at(&path, Change::Replace, Some(&iv(json!(21))), None)
        .unwrap();
    // A named field never inherits the fallback, even if a deeper rule is missing.
    assert!(matches!(
        schema.validate_at(
            &[Key("known".into()), Index(2)],
            Change::Replace,
            Some(&iv(json!(15))),
            None
        ),
        Err(CheckError::UnknownSchemaPath)
    ));
}

#[test]
fn nested_items_below_depth_limit() {
    let depth = json_path::select_value::MAX_DEPTH - 1;
    let input = format!("{}false{}", r#"{"items":"#.repeat(depth), "}".repeat(depth));
    let schema = Schema::compile(input.as_bytes()).unwrap();
    let path = vec![Index(0); depth];
    assert!(matches!(
        schema.validate_at(&path, Change::Replace, Some(&iv(json!(0))), None),
        Err(CheckError::Violation(_, _))
    ));
}

#[test]
fn structural_rules_are_stored_only_on_the_declaring_node() {
    let schema = compile(json!({
        "required": ["name"], "minProperties": 1, "maxProperties": 3.0,
        "properties": {
            "name": {"type": "string"},
            "scores": {"minItems": 2, "maxItems": 4, "items": {"type":"integer"}}
        },
        "additionalProperties": false
    }));
    let root = schema.root().local_rules.as_ref().unwrap();
    assert_eq!(root.required.as_ref(), &[Box::<str>::from("name")]);
    assert_eq!((root.min_properties, root.max_properties), (1, 3));
    assert_eq!((root.min_items, root.max_items), (0, u64::MAX));

    let scores = &schema[schema.root().properties["scores"]];
    let rules = scores.local_rules.as_ref().unwrap();
    assert!(rules.required.is_empty());
    assert_eq!((rules.min_items, rules.max_items), (2, 4));
    assert_eq!((rules.min_properties, rules.max_properties), (0, u64::MAX));

    assert!(schema[schema.root().properties["name"]]
        .local_rules
        .is_none());
    assert!(schema[scores.items.unwrap()].local_rules.is_none());
    assert!(schema[schema.root().additional_properties.unwrap()]
        .local_rules
        .is_none());
}

#[test]
fn empty_constraints_need_no_storage_but_zero_maximum_does() {
    let empty = compile(json!({"required": [], "minItems": 0, "minProperties": 0}));
    assert!(empty.root().local_rules.is_none());
    let bounded = compile(json!({"maxItems": 0, "maxProperties": 0}));
    let rules = bounded.root().local_rules.as_ref().unwrap();
    assert_eq!((rules.max_items, rules.max_properties), (0, 0));
}

#[test]
fn parent_checks_only_affected_object_rules() {
    use Change::{Insert, Remove, Replace};
    let schema = compile(json!({"required":["name"],"minProperties":2,"maxProperties":3}));
    let name = Key("name".into());
    let other = Key("extra".into());
    for (field, change, expected) in [
        (&name, Replace, None),
        (&other, Insert { final_len: 1 }, None),
        (&other, Insert { final_len: 3 }, None),
        (&other, Insert { final_len: 4 }, Some("maxProperties")),
        (&other, Remove { final_len: 2 }, None),
        (&other, Remove { final_len: 1 }, Some("minProperties")),
        (&name, Remove { final_len: 2 }, Some("required")),
        (&name, Remove { final_len: 1 }, Some("required")),
    ] {
        assert_eq!(schema.root().parent_violation(field, change), expected);
    }
}

#[test]
fn parent_checks_array_bounds_using_final_length() {
    use Change::{Insert, Remove, Replace};
    let schema = compile(json!({"minItems":1,"maxItems":2,"required":["0"]}));
    for (change, expected) in [
        (Replace, None),
        (Insert { final_len: 2 }, None),
        (Insert { final_len: 3 }, Some("maxItems")),
        (Remove { final_len: 1 }, None),
        (Remove { final_len: 0 }, Some("minItems")),
    ] {
        assert_eq!(schema.root().parent_violation(&Index(0), change), expected);
    }
    let unrestricted = compile(json!({}));
    assert_eq!(
        unrestricted
            .root()
            .parent_violation(&Index(0), Remove { final_len: 0 }),
        None
    );
}

#[test]
fn validate_at_checks_the_immediate_parent_before_the_new_value() {
    let schema = compile(json!({
        "maxProperties": 1,
        "properties": {"address": {
            "maxProperties": 2, "required": ["city"],
            "properties": {"city": {"type": "string"}}
        }}
    }));
    let path = [Key("address".into()), Key("city".into())];
    let valid = iv(json!("Paris"));
    let invalid = iv(json!(42));
    schema
        .validate_at(&path, Change::Insert { final_len: 2 }, Some(&valid), None)
        .unwrap();
    assert!(matches!(
        schema.validate_at(&path, Change::Insert { final_len: 3 }, Some(&invalid), None),
        Err(CheckError::ParentViolation("maxProperties"))
    ));
    assert!(matches!(
        schema.validate_at(&path, Change::Insert { final_len: 2 }, Some(&invalid), None),
        Err(CheckError::Violation(_, _))
    ));
    assert!(matches!(
        schema.validate_at(&path, Change::Remove { final_len: 1 }, None, None),
        Err(CheckError::ParentViolation("required"))
    ));
    assert!(matches!(
        schema.validate_at(&path, Change::Replace, None, None),
        Err(CheckError::MissingValue)
    ));
}

#[test]
fn validate_at_removal_does_not_need_a_child_schema() {
    let schema = compile(json!({"minItems":1}));
    schema
        .validate_at(&[Index(0)], Change::Remove { final_len: 1 }, None, None)
        .unwrap();
    assert!(matches!(
        schema.validate_at(&[Index(0)], Change::Remove { final_len: 0 }, None, None),
        Err(CheckError::ParentViolation("minItems"))
    ));
    schema
        .validate_at(&[], Change::Remove { final_len: 0 }, None, None)
        .unwrap();
}

#[test]
fn conditional_dependencies_are_local_to_the_object() {
    let schema = compile(json!({"items":{
        "if":{"properties":{"country":{"const":"US"}},"required":["country"]},
        "then":{"required":["zipCode"]},
        "else":{"properties":{"address":{"required":["city"]}}}
    }}));
    assert!(schema.root().rules.is_empty());
    let item = &schema[schema.root().items.unwrap()];
    let Dependencies::Fields(fields) = &item.rules[0].dependencies else {
        panic!("expected named dependencies")
    };
    assert_eq!(
        fields.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
        ["address", "country", "zipCode"]
    );
}

#[test]
fn nested_conditionals_can_depend_on_any_child() {
    let schema = compile(json!({
        "if":{"required":["country"]},
        "then":{"if":{"required":["zipCode"]},"else":{"maxProperties":2}}
    }));
    assert!(matches!(
        &schema.root().rules[0].dependencies,
        Dependencies::AnyChild
    ));
}

#[test]
fn standalone_conditional_keywords_have_no_dependencies() {
    for keyword in ["if", "then", "else"] {
        let schema = compile(json!({(keyword):{"required":["unused"]}}));
        assert!(schema.root().rules.is_empty());
    }
}

#[test]
fn conditional_validator_checks_only_the_selected_branch() {
    let schema = compile(json!({
        "required":["unrelated"],
        "if":{"required":["country"]},
        "then":{"maxProperties":5},
        "else":{"required":["fallback"]}
    }));
    let validator = &schema.root().rules[0].validator;
    let five = iv(json!({"country":"US","a":1,"b":2,"c":3,"d":4}));
    assert!(schema.validate(&five).is_err());
    validator.validate(view(&five)).unwrap();
    let six = iv(json!({"country":"US","a":1,"b":2,"c":3,"d":4,"e":5}));
    let error = validator.validate(view(&six)).unwrap_err();
    assert_eq!(error.kind().keyword(), "maxProperties");
    assert!(validator.validate(view(&iv(json!({})))).is_err());
    validator
        .validate(view(&iv(json!({"fallback":true}))))
        .unwrap();
}

#[test]
fn only_dependent_fields_need_the_original_document() {
    let schema = compile(json!({
        "properties":{"name":{"minLength":2},"country":true},
        "if":{"properties":{"country":{"const":"US"}},"required":["country"]},
        "then":{"required":["zipCode"]}
    }));
    let name = [Key("name".into())];
    schema
        .validate_at(&name, Change::Replace, Some(&iv(json!("Tal"))), None)
        .unwrap();
    assert!(
        matches!(schema.validate_at(&name, Change::Replace, Some(&iv(json!("T"))), None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "minLength")
    );
    let country = [Key("country".into())];
    let us = iv(json!("US"));
    assert!(matches!(
        schema.validate_at(&country, Change::Replace, Some(&us), None),
        Err(CheckError::MissingValue)
    ));
    let doc = iv(json!({"country":"US"}));
    assert!(
        matches!(schema.validate_at(&country, Change::Replace, Some(&us), Some(&doc)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "required")
    );
    let doc = iv(json!({"country":"US","zipCode":"10001"}));
    assert!(
        matches!(schema.validate_at(&[Key("zipCode".into())], Change::Remove {final_len:1}, None, Some(&doc)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "required")
    );
}

#[test]
fn affected_ancestors_use_their_own_post_edit_values() {
    let schema = compile(json!({
        "if":{"required":["users"]},"then":{"required":["active"]},
        "properties":{"users":{"items":{
            "if":{"required":["country"]},"then":{"maxProperties":1},
            "properties":{"name":true}
        }}}
    }));
    let path = [Key("users".into()), Index(1), Key("name".into())];
    let name = iv(json!("Tal"));
    let doc = iv(json!({"active":true,"users":[{},{"country":"US"}]}));
    assert!(
        matches!(schema.validate_at(&path, Change::Insert{final_len:2}, Some(&name), Some(&doc)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "maxProperties")
    );
    let valid = iv(json!({"active":true,"users":[{},{}]}));
    schema
        .validate_at(
            &path,
            Change::Insert { final_len: 1 },
            Some(&name),
            Some(&valid),
        )
        .unwrap();
}

#[test]
fn replace_checks_country_before_mutating_the_document() {
    let schema = compile(json!({
        "properties":{"country":true},
        "if":{"properties":{"country":{"const":"US"}}},
        "then":{"required":["zipCode"]}
    }));
    let path = [Key("country".into())];
    let us = iv(json!("US"));
    let original = iv(json!({"country":"IL","name":"Tal"}));
    assert!(matches!(
        schema.validate_at(&path, Change::Replace, Some(&us), Some(&original)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "required"
            && e.instance().as_ref() == &json!({"country":"US","name":"Tal"})
    ));
    assert_eq!(original, iv(json!({"country":"IL","name":"Tal"})));

    let with_zip = iv(json!({"country":"IL","zipCode":"10001"}));
    schema
        .validate_at(&path, Change::Replace, Some(&us), Some(&with_zip))
        .unwrap();
    assert_eq!(with_zip, iv(json!({"country":"IL","zipCode":"10001"})));
}

#[test]
fn nested_replace_is_visible_to_both_ancestor_conditions() {
    let schema = compile(json!({
        "if":{"properties":{"address":{"const":{"country":"US"}}}},
        "then":{"required":["active"]},
        "properties":{"address":{
            "properties":{"country":true},
            "if":{"properties":{"country":{"const":"US"}}},
            "then":{"required":["zipCode"]}
        }}
    }));
    let path = [Key("address".into()), Key("country".into())];
    let us = iv(json!("US"));
    for (doc, missing) in [
        (json!({"address":{"country":"IL"}}), "active"),
        (json!({"active":true,"address":{"country":"IL"}}), "zipCode"),
    ] {
        let original = iv(doc);
        let Err(CheckError::Violation(error, _)) =
            schema.validate_at(&path, Change::Replace, Some(&us), Some(&original))
        else {
            panic!("expected missing {missing}");
        };
        assert!(error.to_string().contains(missing));
    }
}

#[test]
fn replacement_view_never_inserts_a_missing_member() {
    use jsonschema::json::Node;
    let doc = iv(json!({"name":"Tal"}));
    let path = [Key("country".into())];
    let us = iv(json!("US"));
    let updates = [(&update(&path, Change::Replace), Some(&us))];
    let projected = view(&doc).with_updates(&updates);
    assert!(projected.child(&path[0]).is_none());
    assert_eq!(projected.to_value().as_ref(), &json!({"name":"Tal"}));
}

#[test]
fn replacing_a_parent_supersedes_duplicate_and_nested_targets() {
    use jsonschema::json::Node;
    let doc = iv(json!({"user":{"age":20},"admin":{"age":30}}));
    let value = iv(json!(25));
    let parent = [Key("user".into())];
    let nested = [Key("user".into()), Key("age".into())];
    let other = [Key("admin".into()), Key("age".into())];
    let targets = [&nested[..], &parent[..], &parent[..], &other[..]]
        .map(|path| update(path, Change::Replace));
    let mut updates = targets.each_ref().map(|u| (u, Some(&value)));
    updates.sort_unstable_by_key(|(u, _)| u.path());
    let projected = view(&doc).with_updates(&updates);
    assert_eq!(
        projected.to_value().as_ref(),
        &json!({"user":25,"admin":{"age":25}})
    );
}

#[test]
fn replacement_view_checks_all_branches_together_without_mutating_the_document() {
    use jsonschema::json::Node;
    let before = json!({"user":{"age":20,"name":"Sam"},"admin":{"age":30},"age":10});
    let doc = iv(before.clone());
    let age = iv(json!(25));
    let user = [Key("user".into()), Key("age".into())];
    let admin = [Key("admin".into()), Key("age".into())];
    let missing = [Key("missing".into())];
    let targets = [&user[..], &admin[..], &missing[..]].map(|path| update(path, Change::Replace));
    let mut updates = targets.each_ref().map(|u| (u, Some(&age)));
    updates.sort_unstable_by_key(|(u, _)| u.path());
    let projected = view(&doc).with_updates(&updates);
    let expected = json!({"user":{"age":25,"name":"Sam"},"admin":{"age":25},"age":10});
    let schema = compile(json!({"const":expected}));
    projected.validate(&schema.root().validator, &[]).unwrap();
    assert_eq!(projected.to_value().as_ref(), &expected);
    assert_eq!(view(&doc).to_value().as_ref(), &before);
}

#[test]
fn replacement_view_keeps_numeric_object_keys_distinct() {
    use jsonschema::json::Node;
    let doc = iv(json!({"1":{"a":1,"b":2},"01":{"a":3,"b":4}}));
    let value = iv(json!(0));
    let a = [Key("1".into()), Key("a".into())];
    let other = [Key("01".into()), Key("a".into())];
    let b = [Key("1".into()), Key("b".into())];
    let targets = [&a[..], &other[..], &b[..]].map(|path| update(path, Change::Replace));
    let mut updates = targets.each_ref().map(|u| (u, Some(&value)));
    updates.sort_unstable_by_key(|(u, _)| u.path());
    assert_eq!(updates.map(|(u, _)| u.path()), [&other[..], &a[..], &b[..]]);
    let projected = view(&doc).with_updates(&updates);
    let child = projected.child(&a[0]).unwrap();
    assert_eq!(child.child(&b[1]).unwrap().to_value().as_ref(), &json!(0));
    assert_eq!(
        projected.to_value().as_ref(),
        &json!({"1":{"a":0,"b":0},"01":{"a":0,"b":4}})
    );
}

#[test]
fn mixed_updates_share_one_view_across_array_elements() {
    use jsonschema::json::Node;
    let doc = iv(json!([{"age":20},{}]));
    let value = iv(json!(25));
    let updates = [
        (
            &update(&[Index(0), Key("age".into())], Change::Replace),
            Some(&value),
        ),
        (
            &update(
                &[Index(1), Key("age".into())],
                Change::Insert { final_len: 1 },
            ),
            Some(&value),
        ),
    ];
    let projected = view(&doc).with_updates(&updates);
    assert_eq!(
        projected.to_value().as_ref(),
        &json!([{"age":25},{"age":25}])
    );
    assert_eq!(doc, iv(json!([{"age":20},{}])));
}

#[test]
fn nested_insert_and_remove_project_members_and_length_only_on_the_parent() {
    use jsonschema::json::{Node, Object};
    let path = [Key("address".into()), Key("zipCode".into())];
    let zip = iv(json!("10001"));
    let before = json!({"address":{"country":"US"}});
    let after = json!({"address":{"country":"US","zipCode":"10001"}});
    for (original, change, value, expected, len) in [
        (
            &before,
            Change::Insert { final_len: 2 },
            Some(&zip),
            &after,
            2,
        ),
        (&after, Change::Remove { final_len: 1 }, None, &before, 1),
    ] {
        let doc = iv(original.clone());
        let updates = [(&update(&path, change), value)];
        let root = view(&doc).with_updates(&updates);
        assert_eq!(root.as_object().unwrap().len(), 1);
        let address = root.child(&path[0]).unwrap();
        let object = address.as_object().unwrap();
        assert_eq!(object.len(), len);
        assert_eq!(object.members().count(), len);
        assert_eq!(address.child(&path[1]).is_some(), value.is_some());
        assert_eq!(root.to_value().as_ref(), expected);
        assert_eq!(view(&doc).to_value().as_ref(), original);
    }
}

#[test]
fn condition_checks_insert_and_remove_against_the_original_object() {
    let schema = compile(json!({
        "properties":{"zipCode":true,"name":true},
        "if":{"required":["country"]},
        "then":{"required":["zipCode"],"maxProperties":2}
    }));
    let zip = [Key("zipCode".into())];
    let value = iv(json!("10001"));
    let empty = iv(json!({"country":"US"}));
    schema
        .validate_at(
            &zip,
            Change::Insert { final_len: 2 },
            Some(&value),
            Some(&empty),
        )
        .unwrap();
    let full = iv(json!({"country":"US","zipCode":"10001"}));
    assert!(
        matches!(schema.validate_at(&zip, Change::Remove{final_len:1}, None, Some(&full)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "required")
    );
    assert!(
        matches!(schema.validate_at(&[Key("name".into())], Change::Insert{final_len:3}, Some(&value), Some(&full)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "maxProperties")
    );
    schema
        .validate_at(
            &[Key("country".into())],
            Change::Remove { final_len: 1 },
            None,
            Some(&full),
        )
        .unwrap();
}

#[test]
fn local_refs_share_one_indexed_target() {
    let schema = compile(json!({
        "$defs":{"a/b~c":{"type":"integer","minimum":18}},
        "properties":{
            "age":{"$ref":"#/$defs/a~1b~0c"},
            "encoded":{"$ref":"#/$defs/%61~1b~0c"},
            "other":{"$ref":"#/properties/age"}
        }
    }));
    assert_eq!(schema.nodes.len(), 2);
    assert_eq!(
        schema.root().properties["age"],
        schema.root().properties["encoded"]
    );
    assert_eq!(
        schema.root().properties["age"],
        schema.root().properties["other"]
    );
    assert!(schema.validate(&iv(json!({"other":12}))).is_err());
    assert!(
        matches!(schema.validate_at(&[Key("other".into())],Change::Replace,Some(&iv(json!(12))),None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword()=="minimum")
    );
}

#[test]
fn recursive_ref_reuses_root_and_enforces_parent_rules() {
    let schema = compile(json!({
        "required":["age"],
        "properties":{"age":{"minimum":18},"children":{"items":{"$ref":"#"}}}
    }));
    assert_eq!(schema.nodes.len(), 3);
    let path = [
        Key("children".into()),
        Index(0),
        Key("children".into()),
        Index(1),
        Key("age".into()),
    ];
    assert!(
        matches!(schema.validate_at(&path, Change::Replace, Some(&iv(json!(10))),None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword()=="minimum")
    );
    assert!(matches!(
        schema.validate_at(&path, Change::Remove { final_len: 0 }, None, None),
        Err(CheckError::ParentViolation("required"))
    ));
    schema
        .validate(&iv(json!({"age":21,"children":[{"age":22}]})))
        .unwrap();
    assert!(schema
        .validate(&iv(json!({"age":21,"children":[{"age":9}]})))
        .is_err());
}

#[test]
fn referenced_and_sibling_rules_both_apply() {
    let schema = compile(json!({
        "$defs":{"base":{"properties":{"age":{"minimum":18}}}},
        "properties":{"user":{"$ref":"#/$defs/base","properties":{"age":{"maximum":100}}}}
    }));
    let path = [Key("user".into()), Key("age".into())];
    for (age, keyword) in [(17, "minimum"), (101, "maximum")] {
        assert!(
            matches!(schema.validate_at(&path,Change::Replace,Some(&iv(json!(age))),None),
            Err(CheckError::Violation(e, _)) if e.kind().keyword()==keyword)
        );
    }
}

#[test]
fn rejects_unresolvable_or_nonprogressing_references() {
    for schema in [
        json!({"$ref":"#"}),
        json!({"$ref":"#/$defs/missing"}),
        json!({"$ref":"#/const", "const":true}),
        json!({"$ref":12}),
        json!({"if":{"$ref":"#"},"then":true}),
        json!({"$defs":{"ok":true,"bad":{"minimum":"invalid"}},"$ref":"#/$defs/ok"}),
        json!({"$defs":{"bad":{"pattern":"unsupported"}}}),
        json!({"$defs":{"a":{"$ref":"#/$defs/b"},"b":{"$ref":"#/$defs/a"}}}),
    ] {
        assert!(
            Schema::compile(schema.to_string().as_bytes()).is_err(),
            "{schema}"
        );
    }
}

#[test]
fn conditional_refs_use_the_original_schema_and_only_relevant_fields() {
    let schema = compile(json!({
        "$defs":{
            "is US":{"properties":{"country":{"const":"US"}},"required":["country"]},
            "needsZip":{"required":["zipCode"]},
            "address":{
                "properties":{"country":true,"name":true},
                "if":{"$ref":"#/$defs/is%20US"},
                "then":{"$ref":"#/$defs/needsZip"}
            }
        },
        "properties":{"billing":{"$ref":"#/$defs/address"}}
    }));
    let original = iv(json!({"billing":{"country":"IL"}}));
    let path = [Key("billing".into()), Key("country".into())];
    assert!(
        matches!(schema.validate_at(&path, Change::Replace, Some(&iv(json!("US"))), Some(&original)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword()=="required")
    );
    schema
        .validate_at(
            &[Key("billing".into()), Key("name".into())],
            Change::Replace,
            Some(&iv(json!("new"))),
            None,
        )
        .unwrap();
    assert!(schema
        .validate(&iv(json!({"billing":{"country":"US"}})))
        .is_err());
}

#[test]
fn root_alias_supports_mutually_recursive_definitions() {
    let schema = compile(json!({
        "$ref":"#/$defs/a",
        "$defs":{
            "a":{"properties":{"b":{"$ref":"#/$defs/b"},"value":{"minimum":1}}},
            "b":{"additionalProperties":{"$ref":"#/$defs/a"}}
        }
    }));
    assert_eq!(schema.nodes.len(), 3);
    let path = [Key("b".into()), Key("any".into()), Key("value".into())];
    assert!(
        matches!(schema.validate_at(&path,Change::Replace,Some(&iv(json!(0))),None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword()=="minimum")
    );
    assert!(schema
        .validate(&iv(json!({"b":{"any":{"value":0}}})))
        .is_err());
}

#[test]
fn repeated_aliases_share_nodes_but_keep_local_parent_rules() {
    let schema = compile(json!({
        "$defs":{"person":{"properties":{"age":{"minimum":18}}}},
        "properties":{
            "billing":{"$ref":"#/$defs/person"},
            "shipping":{"$ref":"#/properties/billing","required":["age"]},
            "other":{"$ref":"#/properties/shipping"}
        }
    }));
    let fields = &schema.root().properties;
    assert_eq!(fields["shipping"], fields["other"]);
    assert_eq!(
        schema[fields["shipping"]].reference,
        Some(fields["billing"])
    );
    let remove = |name: &str| {
        let path = [Key(name.into()), Key("age".into())];
        schema
            .validate_at(&path, Change::Remove { final_len: 0 }, None, None)
            .is_ok()
    };
    assert!(remove("billing"));
    assert!(!remove("shipping"));
    assert!(!remove("other"));
}

#[test]
fn many_references_compile_one_shared_subtree() {
    let fields: serde_json::Map<_, _> = (0..256)
        .map(|i| (i.to_string(), json!({"$ref":"#/$defs/user"})))
        .collect();
    let schema = compile(json!({
        "$defs":{"user":{"properties":{"age":{"type":"integer"}}}},
        "properties":fields
    }));
    assert_eq!(schema.nodes.len(), 3);
}

#[test]
fn modified_only_checks_ancestor_literals_before_the_leaf() {
    let original = iv(json!({"cfg":{"x":1}}));
    let path = [Key("cfg".into()), Key("x".into())];
    for (keyword, allowed, valid, invalid) in [
        ("const", json!({"x":1}), 1, 2),
        ("enum", json!([{"x":1},{"x":2}]), 2, 3),
    ] {
        let schema = compile(json!({"properties":{"cfg":{
            (keyword): allowed, "properties":{"x":{"type":"integer"}}
        }}}));
        schema
            .validate_at(
                &path,
                Change::Replace,
                Some(&iv(json!(valid))),
                Some(&original),
            )
            .unwrap();
        assert!(matches!(
            schema.validate_at(&path, Change::Replace, Some(&iv(json!(invalid))), Some(&original)),
            Err(CheckError::Violation(e, _)) if e.kind().keyword() == keyword
        ));
    }
}

#[test]
fn ancestor_const_checks_insert_and_remove_without_a_child_schema() {
    let schema = compile(json!({"const":{"cfg":{"x":1}}}));
    let doc = iv(json!({"cfg":{"x":1}}));
    for (field, change, value) in [
        ("y", Change::Insert { final_len: 2 }, Some(iv(json!(2)))),
        ("x", Change::Remove { final_len: 0 }, None),
    ] {
        let path = [Key("cfg".into()), Key(field.into())];
        assert!(
            matches!(schema.validate_at(&path, change, value.as_ref(), Some(&doc)),
            Err(CheckError::Violation(e, _)) if e.kind().keyword() == "const")
        );
    }
}

#[test]
fn ancestor_enum_does_not_activate_an_unrelated_conditional() {
    let schema = compile(json!({
        "enum":[{"x":1,"flag":true},{"x":2,"flag":true}],
        "properties":{"x":true},
        "if":{"required":["flag"]},"then":{"required":["legacy"]}
    }));
    let rules = &schema.root().rules;
    assert_eq!(rules.len(), 2);
    assert!(matches!(rules[0].dependencies, Dependencies::AnyChild));
    assert!(matches!(rules[1].dependencies, Dependencies::Fields(_)));
    let doc = iv(json!({"x":1,"flag":true}));
    schema
        .validate_at(
            &[Key("x".into())],
            Change::Replace,
            Some(&iv(json!(2))),
            Some(&doc),
        )
        .unwrap();
}

#[test]
fn matching_rules_check_the_same_proposed_object_in_order() {
    let schema = compile(json!({
        "enum":[{"country":"IL"},{"country":"US"}],
        "properties":{"country":true},
        "if":{"properties":{"country":{"const":"US"}}},
        "then":{"required":["zipCode"]}
    }));
    let doc = iv(json!({"country":"IL"}));
    let path = [Key("country".into())];
    for (country, keyword) in [("CA", "enum"), ("US", "required")] {
        let value = iv(json!(country));
        assert!(matches!(
            schema.validate_at(&path, Change::Replace, Some(&value), Some(&doc)),
            Err(CheckError::Violation(e, _)) if e.kind().keyword() == keyword
        ));
    }
}

#[test]
fn numeric_validation_uses_the_final_result_per_path() {
    let doc = iv(json!([2, "skip", 3]));
    let paths = prepare_num_op(compile_readonly("$[2,1,0,2]").unwrap(), &doc);
    for (op, expected) in [(NumOp::Incr, 7), (NumOp::Mult, 12), (NumOp::Pow, 81)] {
        let values = numeric_results(&paths, "2", op).unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(values[1].0.path(), &[Index(2)]);
        assert_eq!(values[1].1, IValue::from(expected));
        let schema = compile(json!({"items":{"maximum":expected - 1}}));
        let updates = values.iter().map(|(u, v)| (*u, Some(v))).collect_vec();
        for policy in [
            registry::ValidationPolicy::Always,
            registry::ValidationPolicy::ModifiedOnly,
        ] {
            assert!(validate_binding(("limit", &schema, policy), &doc, &updates).is_err());
        }
    }
    assert_eq!(doc, iv(json!([2, "skip", 3])));
}

#[test]
fn numeric_validation_skips_unused_operands_and_checks_intermediate_overflow() {
    let doc = iv(json!([i64::MAX - 1, "skip"]));
    let paths = prepare_num_op(compile_readonly("$[1]").unwrap(), &doc);
    assert!(numeric_results(&paths, "invalid", NumOp::Incr)
        .unwrap()
        .is_empty());
    let paths = prepare_num_op(compile_readonly("$[0,0]").unwrap(), &doc);
    assert!(numeric_results(&paths, "1", NumOp::Incr).is_err());
}

#[test]
fn object_changes_report_structural_violations_at_the_parent() {
    use registry::ValidationPolicy::{Always, ModifiedOnly};
    let schema = compile(json!({"properties":{"address":{"required":["city"],"maxProperties":1}}}));
    let doc = iv(json!({"address":{"city":"Paris"}}));
    let value = iv(json!("France"));
    for policy in [ModifiedOnly, Always] {
        let binding = ("profile", &schema, policy);
        let extra = [Key("note".into())];
        let insert = update(&extra, Change::Insert { final_len: 2 });
        validate_binding(binding, &doc, &[(&insert, Some(&value))]).unwrap();
        let with_note = iv(json!({"address":{"city":"Paris"},"note":"France"}));
        let remove = update(&extra, Change::Remove { final_len: 1 });
        validate_binding(binding, &with_note, &[(&remove, None)]).unwrap();

        let city = [Key("address".into()), Key("city".into())];
        let country = [Key("address".into()), Key("country".into())];
        for (path, change, proposed, keyword) in [
            (
                &country,
                Change::Insert { final_len: 2 },
                Some(&value),
                "maxProperties",
            ),
            (&city, Change::Remove { final_len: 0 }, None, "required"),
        ] {
            let err = validate_binding(binding, &doc, &[(&update(path, change), proposed)])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("Schema 'profile' failed at $['address']:"),
                "{err}"
            );
            if policy == ModifiedOnly {
                assert!(err.contains(keyword), "{err}");
            }
        }
    }
}
