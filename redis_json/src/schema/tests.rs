/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::*;
use ijson::IValue;
use jsonschema::json::conformance;
use serde_json::json;
use PTrackerElement::{Index, Key};

type Schema = super::Schema<IValue>;

fn iv(value: Value) -> IValue {
    ijson::to_value(value).unwrap()
}

fn compile(schema: Value) -> Schema {
    Schema::compile(&serde_json::to_vec(&schema).unwrap()).unwrap()
}

impl<V: SchemaValue> super::Schema<V> {
    fn validate_at(
        &self,
        path: &[PTrackerElement],
        change: Change<'_, V>,
        document: Option<&V>,
    ) -> Result<(), CheckError<'static>> {
        self.validate_edit(document, &[Edit { path, change }], 0)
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
fn validation_message_respects_utf8_and_the_exact_byte_limit() {
    let exact = "😀".repeat(128);
    assert_eq!(validation_message(&exact), exact);
    // Overflow in a later write must also leave room for the ellipsis.
    let truncated = validation_message(format_args!("{exact}!"));
    assert_eq!(truncated, format!("{}...", "😀".repeat(127)));
    assert_eq!(
        validation_message("x".repeat(513)),
        format!("{}...", "x".repeat(509))
    );
}

#[test]
fn adapter_conforms_to_json_model() {
    conformance::assert_conformance::<Model<IValue>>(&view(&iv(conformance::document())));
    conformance::assert_conformance::<Model<Value>>(&view(&conformance::document()));
}

#[test]
fn property_names_borrow_the_input_without_backend_conversion() {
    use jsonschema::json::{Json, Node};
    use std::borrow::Cow;

    fn check<V: json_path::select_value::SelectValue + 'static>(name: &str) {
        Model::<V>::with_string_node(&mut (), name, |node| {
            let Some(Cow::Borrowed(text)) = node.as_string() else {
                panic!("expected a borrowed property name");
            };
            assert!(std::ptr::eq(text, name));
            assert!(node.equals_value(&json!(name)));
            assert_eq!(node.to_value().as_ref(), &json!(name));
        });
    }

    check::<IValue>("age");
    check::<Value>("שם");
}

#[test]
fn literal_equality_preserves_numeric_precision_and_container_semantics() {
    use jsonschema::json::Node;

    fn check<V: SchemaValue>(doc: &V) {
        let node = view(doc);
        assert!(node.equals_value(&json!({"id": u64::MAX, "a": [1.0, 2, 3]})));
        for different in [
            json!({"a": [1, 2, 3], "id": u64::MAX - 1}),
            json!({"a": [1, 3, 2], "id": u64::MAX}),
            json!({"a": [1, 2], "id": u64::MAX}),
            json!({"a": [1, 2, 3]}),
            json!({"a": [1, 2, 3], "other": u64::MAX}),
        ] {
            assert!(!node.equals_value(&different));
        }
    }

    let doc = json!({"a": [1, 2, 3], "id": u64::MAX});
    check(&doc);
    check(&iv(doc));
}

#[test]
fn set_and_delete_plans_enforce_rules_for_both_backends() {
    use crate::auto_create::{PreparedSet, SetTarget};
    use crate::manager::compile_readonly;
    use crate::write_plan::prepare_delete;
    use json_path::json_path::PTracker;

    fn check<V: SchemaValue>(doc: V, invalid: V) {
        let schema = Rc::new(NamedSchema {
            name: "profile".into(),
            compiled: super::Schema::<V>::compile(
                br#"{"required":["age"],"properties":{"age":{"minimum":0}}}"#,
            )
            .unwrap(),
        });
        let set = PreparedSet::<V, _> {
            updates: vec![SetTarget::Replace(PTracker {
                elements: vec![Key("age".into())],
            })],
            additions: Ok(vec![]),
            has_existing_targets: true,
        };
        let delete = prepare_delete(&doc, compile_readonly("$.age").unwrap());
        for policy in [ValidationPolicy::Always, ValidationPolicy::ModifiedOnly] {
            let rules = Rules(smallvec![(schema.clone(), policy)]);
            rules.validate_document(&doc).unwrap();
            assert!(set.validate(&rules, &doc, &invalid).is_err());
            assert!(delete.validate(&rules, &doc).is_err());
        }
    }

    check(json!({"age":1}), json!(-1));
    check(iv(json!({"age":1})), iv(json!(-1)));
}

#[test]
fn both_backends_preserve_unsigned_numbers_and_project_edits() {
    use jsonschema::json::Node;

    fn check<V: SchemaValue>(doc: &V, number: &V, wrong: &V) {
        assert_eq!(view(number).as_number(), Some(u64::MAX.into()));
        let schema = super::Schema::<V>::compile(
            br##"{
                "$defs":{"id":{"type":"integer"}},
                "properties":{"id":{"$ref":"#/$defs/id"}},
                "const":{"id":18446744073709551615}
            }"##,
        )
        .unwrap();
        let path = [Key("id".into())];
        let insert = |value| {
            schema.validate_at(
                &path,
                Change::Insert {
                    value,
                    final_len: 1,
                },
                Some(doc),
            )
        };
        insert(number).unwrap();
        assert!(matches!(
            insert(wrong),
            Err(CheckError::Violation(e, _)) if e.kind().keyword() == "const"
        ));
        assert_eq!(view(doc).to_value().as_ref(), &json!({}));
    }

    check(&json!({}), &json!(u64::MAX), &json!(0));
    check(&iv(json!({})), &iv(json!(u64::MAX)), &iv(json!(0)));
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
        .validate_at(&[Key("age".into())], Change::Replace(&iv(json!(21))), None)
        .unwrap();
    assert!(schema
        .validate_at(&[Key("age".into())], Change::Replace(&iv(json!(17))), None)
        .is_err());
    assert!(matches!(
        schema.validate_at(&[Key("missing".into())], Change::Replace(&doc), None),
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
        .validate_at(path, Change::Replace(&iv(json!(0))), None)
        .unwrap();
    assert!(schema
        .validate_at(path, Change::Replace(&iv(json!(-1))), None)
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
fn schema_errors_preserve_paths_and_mask_instance_values() {
    let error = Schema::compile(br#"{"items":{"not":true}}"#).err().unwrap();
    assert_eq!(
        error.to_string(),
        "Unsupported schema keyword at #/items/not"
    );

    let schema = compile(json!({"type":"string"}));
    let doc = iv(json!(42));
    let error = schema
        .validate_at(&[], Change::Replace(&doc), None)
        .unwrap_err();
    let CheckError::Violation(ref violation, _) = error else {
        panic!("expected a validation error");
    };
    assert_eq!(error.to_string(), violation.masked().to_string());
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
            Change::Replace(&iv(json!("changed"))), Some(&doc)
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
        schema.validate_at(&[Key("other".into())], Change::Replace(&doc), None),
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
        .validate_at(&path, Change::Replace(&iv(json!("Oxford"))), None)
        .unwrap();
    let short = iv(json!("Ox"));
    assert!(
        matches!(schema.validate_at(&path, Change::Replace(&short), None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "minLength")
    );
    schema
        .validate_at(
            &[Key("street".into())],
            Change::Replace(&iv(json!(7))),
            None,
        )
        .unwrap();
    assert!(
        matches!(schema.validate_at(&[], Change::Replace(&iv(json!({"address":{"street":"Ox"}}))), None),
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
        .validate_at(&key, Change::Replace(&text), None)
        .unwrap();
    for index in [0, 42] {
        schema
            .validate_at(&[Index(index)], Change::Replace(&iv(json!(7))), None)
            .unwrap();
        assert!(matches!(
            schema.validate_at(&[Index(index)], Change::Replace(&text), None),
            Err(CheckError::Violation(_, _))
        ));
    }
    assert!(matches!(
        schema.validate_at(&[Key("42".into())], Change::Replace(&text), None),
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
        matches!(schema.validate_at(&path, Change::Replace(&iv(json!(15))), None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "minimum")
    );
    schema
        .validate_at(&path, Change::Replace(&iv(json!(21))), None)
        .unwrap();
    // A named field never inherits the fallback, even if a deeper rule is missing.
    assert!(matches!(
        schema.validate_at(
            &[Key("known".into()), Index(2)],
            Change::Replace(&iv(json!(15))),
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
        schema.validate_at(&path, Change::Replace(&iv(json!(0))), None),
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
    let value = &IValue::NULL;
    let schema = compile(json!({"required":["name"],"minProperties":2,"maxProperties":3}));
    let name = Key("name".into());
    let other = Key("extra".into());
    for (field, change, expected) in [
        (&name, Replace(value), None),
        (
            &other,
            Insert {
                value,
                final_len: 1,
            },
            None,
        ),
        (
            &other,
            Insert {
                value,
                final_len: 3,
            },
            None,
        ),
        (
            &other,
            Insert {
                value,
                final_len: 4,
            },
            Some("maxProperties"),
        ),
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
    let value = &IValue::NULL;
    let schema = compile(json!({"minItems":1,"maxItems":2,"required":["0"]}));
    for (change, expected) in [
        (Replace(value), None),
        (
            Insert {
                value,
                final_len: 2,
            },
            None,
        ),
        (
            Insert {
                value,
                final_len: 3,
            },
            Some("maxItems"),
        ),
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
        .validate_at(
            &path,
            Change::Insert {
                final_len: 2,
                value: &valid,
            },
            None,
        )
        .unwrap();
    assert!(matches!(
        schema.validate_at(
            &path,
            Change::Insert {
                final_len: 3,
                value: &invalid
            },
            None
        ),
        Err(CheckError::ParentViolation("maxProperties"))
    ));
    assert!(matches!(
        schema.validate_at(
            &path,
            Change::Insert {
                final_len: 2,
                value: &invalid
            },
            None
        ),
        Err(CheckError::Violation(_, _))
    ));
    assert!(matches!(
        schema.validate_at(&path, Change::Remove { final_len: 1 }, None),
        Err(CheckError::ParentViolation("required"))
    ));
}

#[test]
fn validate_at_removal_does_not_need_a_child_schema() {
    let schema = compile(json!({"minItems":1}));
    schema
        .validate_at(&[Index(0)], Change::Remove { final_len: 1 }, None)
        .unwrap();
    assert!(matches!(
        schema.validate_at(&[Index(0)], Change::Remove { final_len: 0 }, None),
        Err(CheckError::ParentViolation("minItems"))
    ));
    schema
        .validate_at(&[], Change::Remove { final_len: 0 }, None)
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
fn shared_conditional_runs_once_but_every_leaf_is_checked() {
    let schema = compile(json!({
        "properties":{"items":{"items":{"properties":{"v":{"minimum":0}}}}},
        "if":{"required":["kind"]},
        "then":{"properties":{"items":{"items":{"properties":{"v":{"type":"integer"}}}}}}
    }));
    let doc = iv(json!({"kind":"a","items":[{"v":0},{"v":0},{"v":0}]}));
    let paths = [0, 1, 2].map(|i| [Key("items".into()), Index(i), Key("v".into())]);
    let values = [iv(json!(1)), iv(json!(2)), iv(json!(-1))];
    let edits = [0, 1, 2].map(|i| Edit {
        path: &paths[i],
        change: Change::Replace(&values[i]),
    });

    // Only the first edit needs the document to evaluate the root conditional.
    assert!(matches!(
        schema.validate_edit(None, &edits, 0),
        Err(CheckError::MissingValue)
    ));
    schema.validate_edit(Some(&doc), &edits, 0).unwrap();
    schema.validate_edit(None, &edits, 1).unwrap();
    assert!(matches!(
        schema.validate_edit(None, &edits, 2),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "minimum"
    ));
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
        .validate_at(&name, Change::Replace(&iv(json!("Tal"))), None)
        .unwrap();
    assert!(
        matches!(schema.validate_at(&name, Change::Replace(&iv(json!("T"))), None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "minLength")
    );
    let country = [Key("country".into())];
    let us = iv(json!("US"));
    assert!(matches!(
        schema.validate_at(&country, Change::Replace(&us), None),
        Err(CheckError::MissingValue)
    ));
    let doc = iv(json!({"country":"US"}));
    assert!(
        matches!(schema.validate_at(&country, Change::Replace(&us), Some(&doc)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "required")
    );
    let doc = iv(json!({"country":"US","zipCode":"10001"}));
    assert!(
        matches!(schema.validate_at(&[Key("zipCode".into())], Change::Remove {final_len:1}, Some(&doc)),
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
        matches!(schema.validate_at(&path, Change::Insert {final_len: 2, value: &name}, Some(&doc)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "maxProperties")
    );
    let valid = iv(json!({"active":true,"users":[{},{}]}));
    schema
        .validate_at(
            &path,
            Change::Insert {
                final_len: 1,
                value: &name,
            },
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
        schema.validate_at(&path, Change::Replace(&us), Some(&original)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "required"
            && e.instance().as_ref() == &json!({"country":"US","name":"Tal"})
    ));
    assert_eq!(original, iv(json!({"country":"IL","name":"Tal"})));

    let with_zip = iv(json!({"country":"IL","zipCode":"10001"}));
    schema
        .validate_at(&path, Change::Replace(&us), Some(&with_zip))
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
            schema.validate_at(&path, Change::Replace(&us), Some(&original))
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
    let updates = [Edit {
        path: &path,
        change: Change::Replace(&us),
    }];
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
    let mut updates = [&nested[..], &parent[..], &parent[..], &other[..]].map(|path| Edit {
        path,
        change: Change::Replace(&value),
    });
    updates.sort_unstable_by_key(|u| u.path);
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
    let mut updates = [&user[..], &admin[..], &missing[..]].map(|path| Edit {
        path,
        change: Change::Replace(&age),
    });
    updates.sort_unstable_by_key(|u| u.path);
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
    let mut updates = [&a[..], &other[..], &b[..]].map(|path| Edit {
        path,
        change: Change::Replace(&value),
    });
    updates.sort_unstable_by_key(|u| u.path);
    assert_eq!(updates.map(|u| u.path), [&other[..], &a[..], &b[..]]);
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
        Edit {
            path: &[Index(0), Key("age".into())],
            change: Change::Replace(&value),
        },
        Edit {
            path: &[Index(1), Key("age".into())],
            change: Change::Insert {
                value: &value,
                final_len: 1,
            },
        },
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
    for (original, change, expected, len) in [
        (
            &before,
            Change::Insert {
                final_len: 2,
                value: &zip,
            },
            &after,
            2,
        ),
        (&after, Change::Remove { final_len: 1 }, &before, 1),
    ] {
        let doc = iv(original.clone());
        let updates = [Edit {
            path: &path,
            change,
        }];
        let root = view(&doc).with_updates(&updates);
        assert_eq!(root.as_object().unwrap().len(), 1);
        let address = root.child(&path[0]).unwrap();
        let object = address.as_object().unwrap();
        assert_eq!(object.len(), len);
        assert_eq!(object.members().count(), len);
        assert_eq!(
            address.child(&path[1]).is_some(),
            matches!(change, Change::Insert { .. })
        );
        assert!(root.equals_value(expected));
        assert!(!root.equals_value(original));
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
            Change::Insert {
                final_len: 2,
                value: &value,
            },
            Some(&empty),
        )
        .unwrap();
    let full = iv(json!({"country":"US","zipCode":"10001"}));
    assert!(
        matches!(schema.validate_at(&zip, Change::Remove{final_len:1}, Some(&full)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "required")
    );
    assert!(
        matches!(schema.validate_at(&[Key("name".into())], Change::Insert {final_len: 3, value: &value}, Some(&full)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword() == "maxProperties")
    );
    schema
        .validate_at(
            &[Key("country".into())],
            Change::Remove { final_len: 1 },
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
        matches!(schema.validate_at(&[Key("other".into())],Change::Replace(&iv(json!(12))), None),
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
        matches!(schema.validate_at(&path, Change::Replace(&iv(json!(10))), None),
        Err(CheckError::Violation(e, _)) if e.kind().keyword()=="minimum")
    );
    assert!(matches!(
        schema.validate_at(&path, Change::Remove { final_len: 0 }, None),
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
            matches!(schema.validate_at(&path,Change::Replace(&iv(json!(age))), None),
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
        matches!(schema.validate_at(&path, Change::Replace(&iv(json!("US"))), Some(&original)),
        Err(CheckError::Violation(e, _)) if e.kind().keyword()=="required")
    );
    schema
        .validate_at(
            &[Key("billing".into()), Key("name".into())],
            Change::Replace(&iv(json!("new"))),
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
        matches!(schema.validate_at(&path,Change::Replace(&iv(json!(0))), None),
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
            .validate_at(&path, Change::Remove { final_len: 0 }, None)
            .is_ok()
    };
    assert!(remove("billing"));
    assert!(!remove("shipping"));
    assert!(!remove("other"));
}

#[test]
fn at_ref_limit_references_still_share_one_subtree() {
    let fields: serde_json::Map<_, _> = (0..128)
        .map(|i| (i.to_string(), json!({"$ref":"#/$defs/user"})))
        .collect();
    let schema = compile(json!({
        "$defs":{"user":{"properties":{"age":{"type":"integer"}}}},
        "properties":fields
    }));
    assert_eq!(schema.nodes.len(), 3);
}

#[test]
fn rejects_ref_chain_over_limit_before_compilation() {
    let mut defs = json!({"128":true});
    for i in 0..128 {
        defs[i.to_string()] = json!({"type":"object","$ref":format!("#/$defs/{}", i + 1)});
    }
    let schema = json!({"$defs":defs,"$ref":"#/$defs/0"});
    assert!(matches!(
        Schema::compile(schema.to_string().as_bytes()),
        Err(DefinitionError::Invalid { path, reason })
            if path == "/$ref" && reason.contains("128")
    ));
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
            .validate_at(&path, Change::Replace(&iv(json!(valid))), Some(&original))
            .unwrap();
        assert!(matches!(
            schema.validate_at(&path, Change::Replace(&iv(json!(invalid))), Some(&original)),
            Err(CheckError::Violation(e, _)) if e.kind().keyword() == keyword
        ));
    }
}

#[test]
fn ancestor_const_checks_insert_and_remove_without_a_child_schema() {
    let schema = compile(json!({"const":{"cfg":{"x":1}}}));
    let doc = iv(json!({"cfg":{"x":1}}));
    let new = iv(json!(2));
    for (field, change) in [
        (
            "y",
            Change::Insert {
                final_len: 2,
                value: &new,
            },
        ),
        ("x", Change::Remove { final_len: 0 }),
    ] {
        let path = [Key("cfg".into()), Key(field.into())];
        assert!(matches!(schema.validate_at(&path, change, Some(&doc)),
            Err(CheckError::Violation(e, _)) if e.kind().keyword() == "const"));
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
            Change::Replace(&iv(json!(2))),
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
            schema.validate_at(&path, Change::Replace(&value), Some(&doc)),
            Err(CheckError::Violation(e, _)) if e.kind().keyword() == keyword
        ));
    }
}

fn append<'a>(len: usize, values: &'a [IValue], repeats: usize) -> ArrayDelta<'a, IValue> {
    ArrayDelta {
        before: 0..len,
        values,
        repeats,
        after: 0..0,
    }
}

#[test]
fn projected_array_borrows_operands_and_reports_their_final_indices() {
    use jsonschema::json::{Array, Node};
    let doc = IValue::from(vec![1i64, 2]);
    let args = [iv(json!(3)), iv(json!({"n":4}))];
    let edits = [Edit {
        path: &[],
        change: Change::Array(&append(2, &args, 1)),
    }];
    let projected = view(&doc).with_updates(&edits);
    assert_eq!(projected.as_array().unwrap().len(), 4);
    assert_eq!(
        projected.child(&Index(1)).unwrap().to_value().as_ref(),
        &json!(2)
    );
    assert_eq!(
        projected.child(&Index(3)).unwrap().identity(),
        view(&args[1]).identity()
    );
    assert!(projected.child(&Index(4)).is_none());
    assert_eq!(projected.to_value().as_ref(), &json!([1,2,3,{"n":4}]));
    let schema = compile(json!({"items":{"properties":{"n":{"maximum":3}}}}));
    let Err(CheckError::Violation(_, path)) = projected.validate(&schema.root().validator, &[])
    else {
        panic!("expected invalid appended item");
    };
    assert_eq!(path, "$[3]['n']");
    assert_eq!(doc, IValue::from(vec![1i64, 2]));
}

#[test]
fn projected_arrays_keep_nested_appends_distinct_from_replacements() {
    use jsonschema::json::{Array, Node};
    let doc = iv(json!({"a":[[],[1]],"b":[2]}));
    let args = [iv(json!(2)), iv(json!(3))];
    let edits = [
        Edit {
            path: &[Key("a".into())],
            change: Change::Array(&append(2, &args, 1)),
        },
        Edit {
            path: &[Key("a".into()), Index(0)],
            change: Change::Array(&append(0, &args, 2)),
        },
        Edit {
            path: &[Key("b".into())],
            change: Change::Replace(&iv(json!([4]))),
        },
    ];
    let projected = view(&doc).with_updates(&edits);
    let a = projected.child(&Key("a".into())).unwrap();
    let nested = a.child(&Index(0)).unwrap();
    assert_eq!(nested.as_array().unwrap().len(), 4);
    assert_eq!(
        nested.child(&Index(2)).unwrap().to_value().as_ref(),
        &json!(2)
    );
    assert_eq!(
        projected.to_value().as_ref(),
        &json!({"a":[[2,3,2,3],[1],2,3],"b":[4]})
    );
}

fn array_rules(schema: Value, policy: ValidationPolicy) -> Rules<IValue> {
    Rules(smallvec![(
        Rc::new(NamedSchema {
            name: "limit".into(),
            compiled: compile(schema)
        }),
        policy
    )])
}

#[test]
fn array_rules_see_all_targets_including_repeated_matches() {
    use ValidationPolicy::{Always, ModifiedOnly};
    let doc = iv(json!({"a":[],"b":[]}));
    let args = [iv(json!(1))];
    let one = append(0, &args, 1);
    let two = append(0, &args, 2);
    let mut edits = [
        Edit {
            path: &[Key("a".into())],
            change: Change::Array(&one),
        },
        Edit {
            path: &[Key("b".into())],
            change: Change::Array(&one),
        },
    ];
    for policy in [Always, ModifiedOnly] {
        let rules = array_rules(
            json!({
                "if":{"properties":{"a":{"minItems":1}}},
                "then":{"properties":{"b":{"minItems":1}}},
                "properties":{"a":{"maxItems":1}}
            }),
            policy,
        );
        edits[0].change = Change::Array(&one);
        assert!(rules.validate_sorted(&doc, &edits[..1]).is_err());
        rules.validate_sorted(&doc, &edits).unwrap();
        edits[0].change = Change::Array(&two);
        let err = rules.validate_sorted(&doc, &edits).unwrap_err();
        assert!(err.to_string().contains("$['a']"));
        let root = array_rules(json!({"maxItems":1}), policy);
        assert!(root
            .validate(
                &iv(json!([])),
                [Edit {
                    path: &[],
                    change: Change::Array(&two)
                }]
            )
            .is_err());
    }
}

#[test]
fn array_ranges_preserve_original_paths_and_report_shifted_indices() {
    use jsonschema::json::Node;
    let doc = iv(json!([[0], [1], [2], [3]]));
    let insert = [iv(json!([8]))];
    let operands = [IValue::TRUE];
    let inner = append(1, &operands, 1);
    for (before, values, after, expected, index) in [
        (
            0..2,
            &insert[..],
            2..4,
            json!([[0], [1], [8], [2, true], [3]]),
            3,
        ),
        (0..1, &[][..], 2..4, json!([[0], [2, true], [3]]), 1),
        (2..3, &[][..], 0..0, json!([[2, true]]), 0),
    ] {
        let delta = ArrayDelta {
            before,
            values,
            repeats: 1,
            after,
        };
        let edits = [
            Edit {
                path: &[],
                change: Change::Array(&delta),
            },
            Edit {
                path: &[Index(2)],
                change: Change::Array(&inner),
            },
        ];
        let projected = view(&doc).with_updates(&edits);
        assert_eq!(projected.to_value().as_ref(), &expected);
        for policy in [ValidationPolicy::Always, ValidationPolicy::ModifiedOnly] {
            let rules = array_rules(json!({"items":{"items":{"type":"integer"}}}), policy);
            let error = rules.validate_sorted(&doc, &edits).unwrap_err();
            assert!(error.to_string().contains(&format!("$[{index}][1]")));
        }
    }
}
