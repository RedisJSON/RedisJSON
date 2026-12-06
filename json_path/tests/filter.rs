/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

#[macro_use]
extern crate serde_json;

use common::{read_json, select_and_then_compare, setup};

mod common;

#[test]
fn quote() {
    setup();

    select_and_then_compare(
        r#"$['single\'quote']"#,
        json!({"single'quote":"value"}),
        json!(["value"]),
    );
    select_and_then_compare(
        r#"$["double\"quote"]"#,
        json!({"double\"quote":"value"}),
        json!(["value"]),
    );
}

#[test]
fn filter_next_all() {
    setup();

    for path in &[r#"$.*"#, r#"$[*]"#] {
        select_and_then_compare(
            path,
            json!(["string", 42, { "key": "value" }, [0, 1]]),
            json!(["string", 42, { "key": "value" }, [0, 1]]),
        );
    }
}

#[test]
fn filter_all() {
    setup();

    for path in &[r#"$..*"#, r#"$..[*]"#] {
        select_and_then_compare(
            path,
            json!(["string", 42, { "key": "value" }, [0, 1]]),
            json!([ "string", 42, { "key" : "value" }, [ 0, 1 ], "value", 0, 1 ]),
        );
    }
}

#[test]
fn filter_array_next_all() {
    setup();

    for path in &[r#"$.*.*"#, r#"$[*].*"#, r#"$.*[*]"#, r#"$[*][*]"#] {
        select_and_then_compare(
            path,
            json!(["string", 42, { "key": "value" }, [0, 1]]),
            json!(["value", 0, 1]),
        );
    }
}

#[test]
fn filter_all_complex() {
    setup();

    for path in &[r#"$..friends.*"#, r#"$[*].friends.*"#] {
        select_and_then_compare(
            path,
            read_json("./json_examples/data_array.json"),
            json!([
               { "id" : 0, "name" : "Millicent Norman" },
               { "id" : 1, "name" : "Vincent Cannon" },
               { "id" : 2, "name" : "Gray Berry" },
               { "id" : 0, "name" : "Tillman Mckay" },
               { "id" : 1, "name" : "Rivera Berg" },
               { "id" : 2, "name" : "Rosetta Erickson" }
            ]),
        );
    }
}

#[test]
fn filter_parent_with_matched_child() {
    setup();

    select_and_then_compare(
        "$[?(@.b.c == 1)]",
        json!({
            "a": {
                "b": {
                    "c": 1
                }
            }
        }),
        json!([
           {
              "b" : {
                 "c" : 1
              }
           }
        ]),
    );

    select_and_then_compare(
        "$.a[?(@.b.c == 1)]",
        json!({
            "a": {
                "b": {
                    "c": 1
                }
            }
        }),
        json!([]),
    );
}

#[test]
fn filter_parent_exist_child() {
    setup();

    select_and_then_compare(
        "$[?(@.b.c)]",
        json!({
            "a": {
                "b": {
                    "c": 1
                }
            }
        }),
        json!([
           {
              "b" : {
                 "c" : 1
              }
           }
        ]),
    );
}

#[test]
fn filter_parent_paths() {
    setup();

    select_and_then_compare(
        "$[?(@.key.subKey == 'subKey2')]",
        json!([
           {"key": {"seq": 1, "subKey": "subKey1"}},
           {"key": {"seq": 2, "subKey": "subKey2"}},
           {"key": 42},
           {"some": "value"}
        ]),
        json!([{"key": {"seq": 2, "subKey": "subKey2"}}]),
    );
}

#[test]
fn bugs33_exist_in_all() {
    setup();

    select_and_then_compare(
        "$..[?(@.first.second)]",
        json!({
            "foo": {
                "first": { "second": "value" }
            },
            "foo2": {
                "first": {}
            },
            "foo3": {
            }
        }),
        json!([
            {
                "first": {
                    "second": "value"
                }
            }
        ]),
    );
}

#[test]
fn bugs33_exist_left_in_all_with_and_condition() {
    setup();

    select_and_then_compare(
        "$..[?(@.first && @.first.second)]",
        json!({
            "foo": {
                "first": { "second": "value" }
            },
            "foo2": {
                "first": {}
            },
            "foo3": {
            }
        }),
        json!([
            {
                "first": {
                    "second": "value"
                }
            }
        ]),
    );
}

#[test]
fn bugs33_exist_right_in_all_with_and_condition() {
    setup();

    select_and_then_compare(
        "$..[?(@.b.c.d && @.b)]",
        json!({
            "a": {
                "b": {
                    "c": {
                        "d" : {
                            "e" : 1
                        }
                    }
                }
            }
        }),
        json!([
           {
              "b" : {
                "c" : {
                   "d" : {
                      "e" : 1
                   }
                }
              }
           }
        ]),
    );
}

#[test]
fn bugs38_array_notation_in_filter() {
    setup();

    select_and_then_compare(
        "$[?(@['key']==42)]",
        json!([
           {"key": 0},
           {"key": 42},
           {"key": -1},
           {"key": 41},
           {"key": 43},
           {"key": 42.0001},
           {"key": 41.9999},
           {"key": 100},
           {"some": "value"}
        ]),
        json!([{"key": 42}]),
    );

    select_and_then_compare(
        "$[?(@['key'].subKey == 'subKey2')]",
        json!([
           {"key": {"seq": 1, "subKey": "subKey1"}},
           {"key": {"seq": 2, "subKey": "subKey2"}},
           {"key": 42},
           {"some": "value"}
        ]),
        json!([{"key": {"seq": 2, "subKey": "subKey2"}}]),
    );

    select_and_then_compare(
        "$[?(@['key']['subKey'] == 'subKey2')]",
        json!([
           {"key": {"seq": 1, "subKey": "subKey1"}},
           {"key": {"seq": 2, "subKey": "subKey2"}},
           {"key": 42},
           {"some": "value"}
        ]),
        json!([{"key": {"seq": 2, "subKey": "subKey2"}}]),
    );

    select_and_then_compare(
        "$..key[?(@['subKey'] == 'subKey2')]",
        json!([
           {"key": [{"seq": 1, "subKey": "subKey1"}]},
           {"key": [{"seq": 2, "subKey": "subKey2"}]},
           {"key": [42]},
           {"some": "value"}
        ]),
        json!([{"seq": 2, "subKey": "subKey2"}]),
    );
}

#[test]
fn unimplemented_in_filter() {
    setup();

    let json = json!([{
       "store": {
           "book": [
             {"authors": [
                 {"firstName": "Nigel",
                   "lastName": "Rees"},
                 {"firstName": "Evelyn",
                   "lastName": "Waugh"}
               ],
               "title": "SayingsoftheCentury"},
             {"authors": [
                 {"firstName": "Herman",
                   "lastName": "Melville"},
                 {"firstName": "Somebody",
                   "lastName": "Else"}
               ],
               "title": "MobyDick"}
           ]}
    }]);

    // Should not panic
    //  unimplemented!("range syntax in filter")
    select_and_then_compare("$.store.book[?(@.authors[0:1])]", json.clone(), json!([]));

    // Should not panic
    //  unimplemented!("union syntax in filter")
    select_and_then_compare("$.store.book[?(@.authors[0,1])]", json.clone(), json!([]));

    // Should not panic
    //  unimplemented!("keys in filter");
    select_and_then_compare("$.store[?(@.book['authors', 'title'])]", json, json!([]));
}

#[test]
fn filter_nested() {
    setup();

    select_and_then_compare(
        "$.store.book[?(@.authors[?(@.lastName == 'Rees')])].title",
        json!({
            "store": {
                "book": [
                    {
                        "authors": [
                            {
                                "firstName": "Nigel",
                                "lastName": "Rees"
                            },
                            {
                                "firstName": "Evelyn",
                                "lastName": "Waugh"
                            }
                        ],
                        "title": "Sayings of the Century"
                    },
                    {
                        "authors": [
                            {
                                "firstName": "Herman",
                                "lastName": "Melville"
                            },
                            {
                                "firstName": "Somebody",
                                "lastName": "Else"
                            }
                        ],
                        "title": "Moby Dick"
                    }
                ]
            }
        }),
        json!(["Sayings of the Century"]),
    );
}

#[test]
fn filter_inner() {
    setup();

    select_and_then_compare(
        "$[?(@.inner.for.inner=='u8')].id",
        json!(
        {
            "a": {
              "id": "0:4",
              "inner": {
                "for": {"inner": "u8", "kind": "primitive"}
              }
            }
        }),
        json!(["0:4"]),
    );
}

#[test]
fn op_object_or_nonexisting_default() {
    setup();

    select_and_then_compare(
        "$.friends[?(@.id >= 2 || @.id == 4 || @.id == 6)]",
        read_json("./json_examples/data_obj.json"),
        json!([
            { "id" : 2, "name" : "Gray Berry" }
        ]),
    );
}

#[test]
fn recursive_descent_filter_no_duplicate_scalars() {
    setup();

    // GH#968 $..[?@>=1] must not list each scalar twice
    select_and_then_compare(r#"$..[?@>=1]"#, json!([1, 2, 3]), json!([1, 2, 3]));

    select_and_then_compare(r#"$..[?@>=1]"#, json!({ "a": [1, 2, 3] }), json!([1, 2, 3]));

    // Nested containers: each scalar appears once
    select_and_then_compare(r#"$..[?@>=1]"#, json!([[1, 2], 3]), json!([3, 1, 2]));

    // Mixed object + array nesting
    select_and_then_compare(
        r#"$..[?@>=1]"#,
        json!({"a": 1, "b": [2, 3]}),
        json!([1, 2, 3]),
    );

    select_and_then_compare(
        r#"$..[?@==@]"#,
        json!({"a":[1,2,3,["b",4],{"c":5},{"d":null}], "e":6}),
        json!([
            [1,2,3,["b",4],{"c":5},{"d":null}], 6,
            1, 2, 3, ["b",4], {"c":5}, {"d":null},
            "b", 4, 5, null
        ]),
    );
}

#[test]
fn filter_with_wildcard_subpath() {
    setup();

    // GH#963: @.* in filter should match when ANY child satisfies the condition.
    // Previously, @.*.x producing multiple results was treated as Invalid (always false).
    select_and_then_compare(
        "$[?(@.*.x > 10)]",
        json!([
            {"a": {"x": 5}, "b": {"x": 15}},
            {"c": {"x": 3}},
            {"d": {"x": 20}, "e": {"x": 1}}
        ]),
        json!([
            {"a": {"x": 5}, "b": {"x": 15}},
            {"d": {"x": 20}, "e": {"x": 1}}
        ]),
    );

    // Single result still works as before
    select_and_then_compare(
        "$[?(@.x > 10)]",
        json!([{"x": 5}, {"x": 15}, {"x": 3}]),
        json!([{"x": 15}]),
    );

    // Wildcard + equality
    select_and_then_compare(
        "$[?(@.*.v == 42)]",
        json!([
            {"a": {"v": 1}, "b": {"v": 42}},
            {"c": {"v": 7}}
        ]),
        json!([{"a": {"v": 1}, "b": {"v": 42}}]),
    );

    // Recursive descent in filter sub-path: @..key
    select_and_then_compare(
        "$[?(@..code > 2)]",
        json!([
            {"mode": {"code": 4}},
            {"code": 1},
            {"nested": {"deep": {"code": 10}}}
        ]),
        json!([
            {"mode": {"code": 4}},
            {"nested": {"deep": {"code": 10}}}
        ]),
    );

    // Wildcard sub-path with regex
    select_and_then_compare(
        r#"$[?(@.* =~ "^foo")]"#,
        json!([
            {"a": "foobar", "b": "baz"},
            {"c": "qux"}
        ]),
        json!([{"a": "foobar", "b": "baz"}]),
    );

    // Wildcard sub-path where no child matches
    select_and_then_compare(
        "$[?(@.*.x > 100)]",
        json!([{"a": {"x": 1}, "b": {"x": 2}}]),
        json!([]),
    );

    // NodeList ne: per RFC 9535, != is !(==), so NodeList([1,2]) != 1 is false
    // because NodeList([1,2]) == 1 is true (element 1 matches).
    select_and_then_compare(
        "$[?(@.*.v != 1)]",
        json!([
            {"a": {"v": 1}, "b": {"v": 2}},
            {"c": {"v": 1}},
            {"d": {"v": 3}, "e": {"v": 4}}
        ]),
        json!([{"d": {"v": 3}, "e": {"v": 4}}]),
    );
}

#[test]
fn recursive_descent_filter_on_objects() {
    setup();

    // Recursive descent with filter on nested objects (no scalars involved)
    select_and_then_compare(
        "$..[?(@.active==true)]",
        json!({
            "users": [
                {"name": "Alice", "active": true},
                {"name": "Bob", "active": false}
            ]
        }),
        json!([{"name": "Alice", "active": true}]),
    );

    // Recursive descent with comparison filter on mixed nesting
    select_and_then_compare(
        "$..[?(@.score > 80)]",
        json!({
            "teams": {
                "a": [{"score": 90}, {"score": 70}],
                "b": [{"score": 85}]
            }
        }),
        json!([{"score": 90}, {"score": 85}]),
    );
}

#[test]
fn regex_with_nodelist_pattern() {
    setup();

    // Right side of =~ is a NodeList: match if ANY pattern matches the value.
    select_and_then_compare(
        r#"$[?(@.val =~ @.*.pat)]"#,
        json!([
            {"val": "abc", "x": {"pat": "^a"}, "y": {"pat": "^z"}},
            {"val": "xyz", "x": {"pat": "^a"}, "y": {"pat": "^x"}},
            {"val": "nope", "x": {"pat": "^a"}, "y": {"pat": "^z"}}
        ]),
        json!([
            {"val": "abc", "x": {"pat": "^a"}, "y": {"pat": "^z"}},
            {"val": "xyz", "x": {"pat": "^a"}, "y": {"pat": "^x"}}
        ]),
    );

    // Both sides are NodeLists: left @.* produces multiple strings,
    // right @.*.pat produces multiple regex patterns.
    select_and_then_compare(
        r#"$[?(@.* =~ @.*.pat)]"#,
        json!([
            {"a": "foobar", "x": {"pat": "^foo"}, "y": {"pat": "^nope"}}
        ]),
        json!([
            {"a": "foobar", "x": {"pat": "^foo"}, "y": {"pat": "^nope"}}
        ]),
    );
}

#[test]
fn singular_operand_filters_match_general_evaluation() {
    setup();

    // The integer comparison may be reused across candidates. Extra operands,
    // grouping and unsupported leaves must preserve the same selections.
    let doc = json!({
        "t": 2, "on": true,
        "rows": [
            {"id": 0, "a\"b": 7, "k": 1, "name": "ab", "f": 1.5, "n": null, "s": "a\"b", "v": [1, 2], "x": 1},
            {"id": 1, "k": 2, "name": "cd", "f": 2.5, "v": {"0": 1}, "y": 1, "d": {"x": 2}},
            {"id": 2, "k": 3, "name": "ab", "n": 0, "s": "ab", "v": [3]}
        ]
    });
    let cases = [
        (r#"@["a\"b"] == 7"#, json!([0])),
        (r#"@["name"] == "ab""#, json!([0, 2])),
        (r#"@['x','y']"#, json!([0, 1])),
        (r#"@.v[0] == 1"#, json!([0])),
        (r#"@.v[-1] == 3"#, json!([2])),
        (r#"@.v[-1] == 2"#, json!([0])),
        (r#"@.v[0,1]"#, json!([0, 2])),
        (r#"@..x"#, json!([0, 1])),
        (r#"@.f == 1.5"#, json!([0])),
        (r#"@.n == null"#, json!([0])),
        (r#"@.s == "a\"b""#, json!([0])),
        (r#"@.k <= 2"#, json!([0, 1])),
        (r#"@.k != 2"#, json!([0, 2])),
        (r#"@.s =~ "^a""#, json!([0, 2])),
        (r#"!(@.k == $.t)"#, json!([0, 2])),
        (r#"@.k >= 2 && !@.n || @.k < 2"#, json!([0, 1])),
        (r#"@.k > 2"#, json!([2])),
        (r#"@.k + 1 == 2"#, json!([0])),
        (r#"@.k * 2 == 4"#, json!([1])),
        (r#"-@.k == -3"#, json!([2])),
        (r#"(@.k == 1 || @.k == 3) && @.name == "ab""#, json!([0, 2])),
        (r#"true"#, json!([0, 1, 2])),
        (r#"false"#, json!([])),
    ];
    for (filter, ids) in cases {
        for path in [
            format!("$.rows[?{filter}].id"),
            format!("$.rows[?({filter}) && $.on].id"),
            format!("$.rows[?!$.missing && ({filter})].id"),
        ] {
            select_and_then_compare(&path, doc.clone(), ids.clone());
        }
    }
}

#[test]
fn nested_filter_negations_over_three_candidates() {
    setup();
    let doc = json!({"rows": [{"k": 1}, {"k": 3}, {"k": 2}]});
    for depth in [16, 17] {
        let path = format!("$.rows[?{}(@.k > 1)].k", "!".repeat(depth));
        let expected = if depth % 2 == 0 {
            json!([3, 2])
        } else {
            json!([1])
        };
        select_and_then_compare(&path, doc.clone(), expected);
    }
}

#[test]
fn filter_on_single_candidate() {
    setup();

    select_and_then_compare(
        r#"$.one[?@.k == 1].id"#,
        json!({"one": [{"id": 0, "k": 1}]}),
        json!([0]),
    );
    select_and_then_compare(
        r#"$.one[?@.k == 2].id"#,
        json!({"one": [{"id": 0, "k": 1}]}),
        json!([]),
    );
}

#[test]
fn singular_operand_filter_paths() {
    setup();

    let doc = json!({"t": 2, "rows": [{"k": 1}, {"k": 3}, {"k": 2}]});
    for path in ["$.rows[?@.k >= 2].k", "$.rows[?@.k >= $.t].k"] {
        let query = json_path::compile(path).unwrap();
        assert_eq!(
            json_path::calc_once_paths(query, &doc),
            vec![vec!["rows", "1", "k"], vec!["rows", "2", "k"]],
            "{path}"
        );
    }
}
