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
    let Err(CheckError::Violation(error)) = schema.validate(&doc) else {
        panic!("expected violation")
    };
    assert_eq!(error.instance_path().as_str(), "/age");
    assert_eq!(error.kind().keyword(), "minimum");
    assert_eq!(error.instance().as_ref(), &json!(15));
    assert_eq!(error.schema_path().as_str(), "/properties/age/minimum");
    schema.validate(&iv(json!({"age":18}))).unwrap();
    schema
        .validate_at(&[Key("age".into())], &iv(json!(21)))
        .unwrap();
    assert!(schema
        .validate_at(&[Key("age".into())], &iv(json!(17)))
        .is_err());
    assert!(matches!(
        schema.validate_at(&[Key("missing".into())], &doc),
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
    schema.validate_at(path, &iv(json!(0))).unwrap();
    assert!(schema.validate_at(path, &iv(json!(-1))).is_err());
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
        schema.validate_at(&[Key("pattern".into()), Key("const".into())], &doc),
        Err(CheckError::UnknownSchemaPath)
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
        schema.validate_at(&[Key("other".into())], &doc),
        Err(CheckError::Violation(_))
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
    schema.validate_at(&path, &iv(json!("Oxford"))).unwrap();
    let short = iv(json!("Ox"));
    assert!(matches!(schema.validate_at(&path, &short),
        Err(CheckError::Violation(e)) if e.kind().keyword() == "minLength"));
    schema
        .validate_at(&[Key("street".into())], &iv(json!(7)))
        .unwrap();
    assert!(
        matches!(schema.validate_at(&[], &iv(json!({"address":{"street":"Ox"}}))),
        Err(CheckError::Violation(e)) if e.instance_path().as_str() == "/address/street")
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
    schema.validate_at(&key, &text).unwrap();
    for index in [0, 42] {
        schema.validate_at(&[Index(index)], &iv(json!(7))).unwrap();
        assert!(matches!(
            schema.validate_at(&[Index(index)], &text),
            Err(CheckError::Violation(_))
        ));
    }
    assert!(matches!(
        schema.validate_at(&[Key("42".into())], &text),
        Err(CheckError::Violation(_))
    ));
}

#[test]
fn additional_properties_can_contain_nested_rules() {
    let schema = compile(json!({
        "properties":{"known":true},
        "additionalProperties":{"items":{"properties":{"age":{"minimum":18}}}}
    }));
    let path = [Key("guest".into()), Index(2), Key("age".into())];
    assert!(matches!(schema.validate_at(&path, &iv(json!(15))),
        Err(CheckError::Violation(e)) if e.kind().keyword() == "minimum"));
    schema.validate_at(&path, &iv(json!(21))).unwrap();
    // A named field never inherits the fallback, even if a deeper rule is missing.
    assert!(matches!(
        schema.validate_at(&[Key("known".into()), Index(2)], &iv(json!(15))),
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
        schema.validate_at(&path, &iv(json!(0))),
        Err(CheckError::Violation(_))
    ));
}
