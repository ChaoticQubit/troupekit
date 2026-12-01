use super::*;
use serde_json::json;
use std::time::{Duration, Instant};

fn schema(value: Value) -> Schema {
    Schema::compile(&value).unwrap_or_else(|e| panic!("{value} should compile: {e}"))
}

fn refused(value: Value) -> String {
    Schema::compile(&value).expect_err(&format!("{value} should be refused"))
}

/// Checks that `s` accepts every value of `good` and rejects every value
/// of `bad`.
fn holds(s: Value, good: &[Value], bad: &[Value]) {
    let compiled = schema(s.clone());
    for v in good {
        assert_eq!(compiled.errors(v), Vec::<String>::new(), "{s} should accept {v}");
    }
    for v in bad {
        assert!(!compiled.is_valid(v), "{s} should reject {v}");
    }
}

#[test]
fn type_accepts_one_name_or_a_list() {
    holds(json!({"type": "string"}), &[json!("a")], &[json!(1), json!(null)]);
    holds(json!({"type": "null"}), &[json!(null)], &[json!(false)]);
    holds(json!({"type": "boolean"}), &[json!(true)], &[json!(0)]);
    holds(json!({"type": "number"}), &[json!(1), json!(1.5)], &[json!("1")]);
    holds(
        json!({"type": "integer"}),
        &[json!(1), json!(-3), json!(2.0), json!(u64::MAX)],
        &[json!(2.5), json!("2")],
    );
    holds(json!({"type": "array"}), &[json!([])], &[json!({})]);
    holds(json!({"type": "object"}), &[json!({})], &[json!([])]);
    holds(json!({"type": ["string", "null"]}), &[json!("a"), json!(null)], &[json!(1)]);
    let errors = schema(json!({"type": "string"})).errors(&json!(1));
    assert_eq!(errors, ["expected string, got number"]);
}

#[test]
fn enum_and_const_compare_as_json() {
    holds(
        json!({"enum": ["a", 1, null, {"k": [1]}]}),
        &[json!("a"), json!(1.0), json!(null), json!({"k": [1.0]})],
        &[json!("b"), json!(2), json!({"k": [2]}), json!({"k": [1], "x": 1})],
    );
    holds(json!({"const": 3}), &[json!(3), json!(3.0)], &[json!(4), json!("3")]);
}

#[test]
fn object_keywords_hold() {
    let s = json!({
        "type": "object",
        "properties": {"q": {"type": "string"}, "n": {"type": "integer"}},
        "required": ["q"],
        "additionalProperties": false,
        "minProperties": 1,
        "maxProperties": 2
    });
    holds(
        s.clone(),
        &[json!({"q": "a"}), json!({"q": "a", "n": 1})],
        &[json!({}), json!({"n": 1}), json!({"q": 1}), json!({"q": "a", "x": 1})],
    );
    let errors = schema(s).errors(&json!({"q": "a", "x": 1}));
    assert_eq!(errors, ["property `x` is not allowed"]);
    holds(
        json!({"additionalProperties": {"type": "integer"}}),
        &[json!({"a": 1})],
        &[json!({"a": "1"})],
    );
    holds(
        json!({"propertyNames": {"enum": ["a", "b"]}}),
        &[json!({"a": 1, "b": 2}), json!({})],
        &[json!({"c": 1})],
    );
    holds(json!({"maxProperties": 1}), &[json!({"a": 1})], &[json!({"a": 1, "b": 2})]);
    holds(json!({"minProperties": 2}), &[json!({"a": 1, "b": 2})], &[json!({"a": 1})]);
}

#[test]
fn array_keywords_hold() {
    holds(
        json!({"items": {"type": "integer"}, "minItems": 1, "maxItems": 2}),
        &[json!([1]), json!([1, 2])],
        &[json!([]), json!([1, 2, 3]), json!(["a"])],
    );
    holds(
        json!({"prefixItems": [{"type": "string"}, {"type": "integer"}], "items": false}),
        &[json!(["a", 1]), json!(["a"])],
        &[json!([1, "a"]), json!(["a", 1, 2])],
    );
    holds(
        json!({"uniqueItems": true}),
        &[json!([1, 2, "1", [1], {"a": 1}, {"a": 2}])],
        &[json!([1, 1.0]), json!([{"a": 1, "b": 2}, {"b": 2, "a": 1}]), json!([[1], [1]])],
    );
    holds(json!({"uniqueItems": false}), &[json!([1, 1])], &[]);
}

#[test]
fn string_and_number_keywords_hold() {
    holds(
        json!({"minLength": 2, "maxLength": 3}),
        &[json!("ab"), json!("é漢字"), json!(5)],
        &[json!("a"), json!("abcd")],
    );
    holds(
        json!({"minimum": 1, "maximum": 3}),
        &[json!(1), json!(3), json!(2.5), json!("x")],
        &[json!(0), json!(3.5), json!(0.999)],
    );
    holds(
        json!({"exclusiveMinimum": 1, "exclusiveMaximum": 3}),
        &[json!(1.5), json!(2)],
        &[json!(1), json!(3), json!(1.0)],
    );
    holds(
        json!({"maximum": 9007199254740993_u64}),
        &[json!(9007199254740993_u64)],
        &[json!(9007199254740994_u64)],
    );
    holds(
        json!({"minimum": 0, "maximum": 255}),
        &[json!(0), json!(255)],
        &[json!(-1), json!(256), json!(u64::MAX), json!(i64::MIN)],
    );
}

#[test]
fn combinators_hold() {
    holds(
        json!({"anyOf": [{"type": "string"}, {"type": "integer"}]}),
        &[json!("a"), json!(1)],
        &[json!(1.5), json!(null)],
    );
    holds(
        json!({"oneOf": [{"type": "integer"}, {"minimum": 2}]}),
        &[json!(1), json!(2.5), json!("a")],
        &[json!(3)],
    );
    holds(
        json!({"allOf": [{"type": "integer"}, {"minimum": 2}]}),
        &[json!(2)],
        &[json!(1), json!(2.5)],
    );
    holds(json!({"not": {"type": "null"}}), &[json!(0)], &[json!(null)]);
    holds(json!(true), &[json!(null), json!({"a": [1]})], &[]);
    holds(json!(false), &[], &[json!(null), json!(1)]);
}

#[test]
fn annotations_are_ignored() {
    holds(
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$comment": "c", "title": "t", "description": "d", "default": 1,
            "examples": [1], "deprecated": true, "readOnly": true,
            "writeOnly": false, "format": "email", "type": "string"
        }),
        &[json!("not an email")],
        &[json!(1)],
    );
}

#[test]
fn local_refs_resolve_and_may_recurse() {
    holds(
        json!({
            "$defs": {"N": {"type": "integer"}},
            "definitions": {"S": {"type": "string"}},
            "properties": {"n": {"$ref": "#/$defs/N"}, "s": {"$ref": "#/definitions/S"}}
        }),
        &[json!({"n": 1, "s": "a"})],
        &[json!({"n": "1"}), json!({"s": 1})],
    );
    let tree = json!({
        "type": "object",
        "properties": {"kids": {"type": "array", "items": {"$ref": "#"}}},
        "additionalProperties": false
    });
    holds(
        tree,
        &[json!({"kids": [{"kids": []}, {}]})],
        &[json!({"kids": [{"kids": [{"x": 1}]}]})],
    );
    holds(
        json!({"$defs": {"a/b": {"type": "null"}}, "$ref": "#/$defs/a~1b"}),
        &[json!(null)],
        &[json!(0)],
    );
}

#[test]
fn errors_carry_the_pointer_of_the_bad_value() {
    let s = schema(json!({
        "properties": {"a": {"items": {"properties": {"b/c": {"type": "string"}}}}}
    }));
    assert_eq!(
        s.errors(&json!({"a": [{"b/c": "ok"}, {"b/c": 1}]})),
        ["/a/1/b~1c: expected string, got number"]
    );
}

#[test]
fn unsupported_keywords_are_refused() {
    for keyword in [
        "pattern", "patternProperties", "unevaluatedProperties", "unevaluatedItems",
        "contains", "minContains", "maxContains", "multipleOf", "dependentRequired",
        "dependentSchemas", "dependencies", "additionalItems", "nullable", "$id",
        "$anchor", "$dynamicRef", "$dynamicAnchor", "$vocabulary", "if", "then", "else",
        "contentEncoding", "contentMediaType", "contentSchema", "x-custom", "typo",
    ] {
        let mut s = json!({"type": "object"});
        s[keyword] = json!({});
        let nested = json!({"type": "object", "properties": {"a": {keyword: "x"}}});
        let e = refused(s);
        assert!(e.contains(keyword), "{keyword}: {e}");
        assert!(refused(nested).contains(keyword), "{keyword} nested");
    }
}

#[test]
fn malformed_keywords_are_refused() {
    for s in [
        json!({"type": "nope"}),
        json!({"type": []}),
        json!({"type": ["string", "string"]}),
        json!({"type": 1}),
        json!({"enum": "a"}),
        json!({"properties": []}),
        json!({"properties": {"a": 1}}),
        json!({"required": "a"}),
        json!({"required": [1]}),
        json!({"items": [{"type": "string"}]}),
        json!({"prefixItems": []}),
        json!({"minItems": -1}),
        json!({"maxLength": 1.5}),
        json!({"uniqueItems": "yes"}),
        json!({"minimum": "1"}),
        json!({"anyOf": []}),
        json!({"oneOf": {}}),
        json!({"not": 1}),
        json!({"$ref": 1}),
        json!({"properties": {"a": {"$defs": {}}}}),
        json!(1),
        json!("object"),
    ] {
        refused(s);
    }
}

#[test]
fn only_local_definition_refs_are_allowed() {
    let start = Instant::now();
    for target in [
        "http://192.0.2.1/s.json",
        "file:///etc/passwd",
        "#/properties/a",
        "#/$defs/missing",
        "#/$defs/a/b",
        "#/$defs/bad~2",
        "other.json#/$defs/a",
        "#anchor",
    ] {
        let e = refused(json!({"$defs": {"a": true}, "properties": {"x": {"$ref": target}}}));
        assert!(e.contains("$ref"), "{target}: {e}");
    }
    assert!(start.elapsed() < Duration::from_secs(2), "no I/O is attempted");
}

#[test]
fn every_definition_is_checked_even_when_unused() {
    let e = refused(json!({"$defs": {"unused": {"pattern": "x"}}}));
    assert!(e.contains("pattern"), "{e}");
}

#[test]
fn a_schema_deeper_than_the_limit_is_refused() {
    let mut deep = json!({"type": "string"});
    for _ in 0..MAX_SCHEMA_DEPTH {
        deep = json!({"properties": {"a": deep}});
    }
    assert!(Schema::compile(&deep).is_ok());
    let deeper = json!({"properties": {"a": deep}});
    assert!(refused(deeper).contains("deeper"));
}

#[test]
fn a_schema_with_too_many_parts_is_refused() {
    let props: Map<String, Value> = (0..MAX_SCHEMA_NODES)
        .map(|i| (format!("p{i}"), json!(true)))
        .collect();
    let e = refused(json!({"properties": props}));
    assert!(e.contains("sub-schemas"), "{e}");
}

#[test]
fn a_deeply_nested_value_fails_instead_of_overflowing() {
    let s = schema(json!({"anyOf": [{"type": "integer"}, {"items": {"$ref": "#"}}]}));
    let mut value = json!(1);
    for _ in 0..1_000 {
        value = json!([value]);
    }
    let errors = s.errors(&value);
    assert!(!errors.is_empty());
    let mut shallow = json!(1);
    for _ in 0..20 {
        shallow = json!([shallow]);
    }
    assert!(s.is_valid(&shallow));
    let unique = schema(json!({"uniqueItems": true}));
    let mut deep = json!(1);
    for _ in 0..500 {
        deep = json!([deep]);
    }
    assert!(!unique.is_valid(&json!([deep.clone(), 2])), "too deep to compare fails closed");
    let mut boxed = json!(1);
    for _ in 0..500 {
        boxed = json!({"k": boxed});
    }
    assert!(!schema(json!({"enum": [1]})).is_valid(&boxed));
}

#[test]
fn a_huge_array_is_checked_in_linear_time() {
    let s = schema(json!({"items": {"type": "integer"}, "uniqueItems": true}));
    let mut items: Vec<Value> = (0..300_000).map(|i| json!(i)).collect();
    let start = Instant::now();
    assert!(s.is_valid(&Value::Array(items.clone())));
    items.push(json!("x"));
    assert_eq!(
        s.errors(&Value::Array(items.clone())),
        ["/300000: expected integer, got string"]
    );
    items.pop();
    items.push(json!(7.0));
    assert_eq!(s.errors(&Value::Array(items)), ["array items are not unique"]);
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
}

#[test]
fn errors_are_capped_at_five_and_clipped() {
    let s = schema(json!({"additionalProperties": false}));
    let wide: Map<String, Value> = (0..100_000).map(|i| (format!("k{i}"), json!(i))).collect();
    assert_eq!(s.errors(&Value::Object(wide)).len(), 5);
    let mut long = Map::new();
    long.insert("x".repeat(100_000), json!(1));
    let errors = s.errors(&Value::Object(long));
    assert_eq!(errors.len(), 1);
    assert!(errors[0].len() <= 256, "{}", errors[0].len());
    assert!(errors[0].ends_with("..."));
}

#[test]
fn exponential_branching_stops_at_the_work_limit() {
    let mut defs = Map::new();
    for k in 0..40 {
        let next = format!("#/$defs/d{}", k + 1);
        defs.insert(format!("d{k}"), json!({"anyOf": [{"$ref": next}, {"$ref": next}]}));
    }
    defs.insert("d40".into(), json!(false));
    let s = schema(json!({"$defs": defs, "$ref": "#/$defs/d0"}));
    let start = Instant::now();
    let errors = s.errors(&json!(1));
    assert!(errors.iter().any(|e| e.contains("steps")), "{errors:?}");
    assert!(start.elapsed() < Duration::from_secs(30), "{:?}", start.elapsed());
}

#[test]
fn a_ref_cycle_without_progress_fails_closed() {
    let s = schema(json!({"$defs": {"a": {"$ref": "#/$defs/b"}, "b": {"$ref": "#/$defs/a"}}, "$ref": "#/$defs/a"}));
    assert!(!s.is_valid(&json!(1)));
}

/// Shapes `schemars` derives for tool arguments, so a typed tool or a
/// `#[tool]` fn keeps registering once the derive moves.
mod derived {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(serde::Serialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Inner {
        label: String,
    }

    /// A unit variant enum with doc comments, which derives `oneOf`.
    #[derive(serde::Serialize, schemars::JsonSchema)]
    #[serde(rename_all = "lowercase")]
    enum Mode {
        /// Fast.
        Fast,
        /// Slow.
        Slow,
    }

    #[derive(serde::Serialize, schemars::JsonSchema)]
    #[serde(tag = "kind")]
    enum Shape {
        Dot,
        Circle { radius: f64 },
    }

    #[derive(serde::Serialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Args {
        /// The query.
        #[schemars(length(min = 1))]
        query: String,
        #[schemars(range(min = 1, max = 20))]
        count: u8,
        ratio: f32,
        big: u64,
        signed: i32,
        flag: bool,
        letter: char,
        tags: Vec<String>,
        set: BTreeSet<u16>,
        map: BTreeMap<String, i64>,
        pair: (String, u32),
        fixed: [u8; 2],
        inner: Inner,
        maybe: Option<Inner>,
        maybe_text: Option<String>,
        mode: Mode,
        shape: Shape,
        nested: Vec<Vec<Inner>>,
    }

    fn sample() -> Args {
        Args {
            query: "q".into(),
            count: 3,
            ratio: 0.5,
            big: u64::MAX,
            signed: -4,
            flag: true,
            letter: 'é',
            tags: vec!["a".into()],
            set: [1, 2].into_iter().collect(),
            map: [("k".to_string(), -1)].into_iter().collect(),
            pair: ("p".into(), 7),
            fixed: [1, 2],
            inner: Inner { label: "l".into() },
            maybe: None,
            maybe_text: Some("t".into()),
            mode: Mode::Slow,
            shape: Shape::Circle { radius: 1.0 },
            nested: vec![vec![Inner { label: "n".into() }]],
        }
    }

    #[test]
    fn a_derived_schema_compiles_and_checks() {
        let mut generated = serde_json::to_value(schemars::schema_for!(Args)).unwrap();
        generated.as_object_mut().unwrap().remove("title");
        let s = Schema::compile(&generated).unwrap_or_else(|e| panic!("{e}\n{generated:#}"));
        let good = serde_json::to_value(sample()).unwrap();
        assert_eq!(s.errors(&good), Vec::<String>::new());
        let mut other = good.clone();
        other["mode"] = serde_json::to_value(Mode::Fast).unwrap();
        other["shape"] = serde_json::to_value(Shape::Dot).unwrap();
        assert_eq!(s.errors(&other), Vec::<String>::new());
        for (pointer, bad) in [
            ("/query", json!("")),
            ("/count", json!(0)),
            ("/count", json!(21)),
            ("/big", json!(-1)),
            ("/signed", json!(1.5)),
            ("/letter", json!("ab")),
            ("/set", json!([1, 1])),
            ("/map", json!({"k": "v"})),
            ("/pair", json!(["p"])),
            ("/fixed", json!([1, 2, 3])),
            ("/fixed", json!([256, 1])),
            ("/inner", json!({"label": "l", "extra": 1})),
            ("/maybe", json!({"label": 1})),
            ("/mode", json!("medium")),
            ("/shape", json!({"kind": "Square"})),
            ("/nested", json!([[{"label": 2}]])),
        ] {
            let mut v = good.clone();
            *v.pointer_mut(pointer).unwrap() = bad.clone();
            assert!(!s.is_valid(&v), "{pointer} = {bad} should fail");
        }
        let mut extra = good.clone();
        extra["unknown"] = json!(1);
        assert!(!s.is_valid(&extra));
        let mut missing = good;
        missing.as_object_mut().unwrap().remove("query");
        assert!(!s.is_valid(&missing));
    }
}

#[test]
fn unevaluated_keywords_are_allowed_only_as_true() {
    holds(
        json!({"properties": {"a": {"type": "integer"}}, "unevaluatedProperties": true, "unevaluatedItems": true}),
        &[json!({"a": 1, "b": 2})],
        &[json!({"a": "1"})],
    );
    for keyword in ["unevaluatedProperties", "unevaluatedItems"] {
        let mut s = json!({"type": "object"});
        s[keyword] = json!(false);
        assert!(refused(s).contains(keyword));
    }
}

#[test]
fn an_empty_enum_allows_nothing_and_repeated_required_names_are_kept_once() {
    holds(json!({"enum": []}), &[], &[json!(null), json!("a")]);
    holds(
        json!({"required": ["a", "a"]}),
        &[json!({"a": 1})],
        &[json!({})],
    );
    assert_eq!(schema(json!({"required": ["a", "a"]})).errors(&json!({})).len(), 1);
}

#[test]
fn a_long_ref_chain_compiles_without_deep_recursion() {
    let mut defs = Map::new();
    let links = MAX_SCHEMA_NODES - 2;
    for k in 0..links {
        defs.insert(format!("d{k}"), json!({"$ref": format!("#/$defs/d{}", k + 1)}));
    }
    defs.insert(format!("d{links}"), json!({"type": "integer"}));
    let s = schema(json!({"$defs": defs, "$ref": "#/$defs/d0"}));
    assert!(!s.is_valid(&json!(1)), "the chain is deeper than a check may go");
    assert!(!s.is_valid(&json!("a")));
}

fn nested_arrays(levels: usize) -> Value {
    let mut value = json!([]);
    for _ in 0..levels {
        value = json!([value]);
    }
    value
}

#[test]
fn a_cut_off_check_under_not_or_one_of_still_fails() {
    let tree = json!({"type": "array", "items": {"$ref": "#/$defs/t"}});
    let not = schema(json!({"$defs": {"t": tree.clone()}, "not": {"$ref": "#/$defs/t"}}));
    assert!(!not.is_valid(&nested_arrays(2)), "a shallow tree matches the `not`");
    let errors = not.errors(&nested_arrays(200));
    assert!(errors.iter().any(|e| e.contains("deeper")), "{errors:?}");
    let one_of = schema(json!({
        "$defs": {"t": tree},
        "oneOf": [{"type": "array"}, {"$ref": "#/$defs/t"}]
    }));
    assert!(!one_of.is_valid(&nested_arrays(2)), "both branches match");
    assert!(!one_of.is_valid(&nested_arrays(200)));
    let deep_const = schema(json!({"not": {"const": nested_arrays(200)}}));
    let errors = deep_const.errors(&nested_arrays(200));
    assert!(errors.iter().any(|e| e.contains("deeper")), "{errors:?}");
}
