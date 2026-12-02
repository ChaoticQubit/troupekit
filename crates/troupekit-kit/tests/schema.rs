use crate::tools_mod::{add, echo_type, has_run, small};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use troupekit::{JsonSchema, Tool};
use troupekit_tools::ToolContext;

/// Every field type the 0.4 tests derived with schemars.
#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Every {
    count: i64,
    small: u8,
    label: Option<String>,
    values: Vec<f64>,
    flags: HashMap<String, bool>,
    raw: Value,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Forecast {
    city: String,
    days: Option<u8>,
}

/// Arguments of a search.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Bounded {
    /// What to find.
    #[schema(length(min = 1, max = 64))]
    query: String,
    /// # Count
    ///
    /// How many, 1 to 20.
    #[serde(default)]
    #[schema(range(min = 1, max = 20))]
    limit: Option<u8>,
    #[schema(length(max = 3))]
    tags: Vec<String>,
    order: BTreeMap<String, u32>,
    narrow: i16,
    wide: u64,
    ratio: f32,
    flag: bool,
}

/// Passes any JSON value through.
#[troupekit::tool]
fn pass_any(input: Value) -> String {
    input.to_string()
}

/// Answers without arguments.
#[troupekit::tool]
fn nothing(_ctx: &ToolContext) -> String {
    "ok".into()
}

#[test]
fn derived_schemas_match_schemars_1_2_3() {
    let int64 = json!({"type": "integer", "format": "int64"});
    assert_eq!(
        Every::json_schema(),
        json!({
            "type": "object",
            "description": "Every field type the 0.4 tests derived with schemars.",
            "properties": {
                "count": int64,
                "small": {"type": "integer", "format": "uint8", "minimum": 0, "maximum": 255},
                "label": {"type": ["string", "null"]},
                "values": {"type": "array", "items": {"type": "number", "format": "double"}},
                "flags": {"type": "object", "additionalProperties": {"type": "boolean"}},
                "raw": true
            },
            "required": ["count", "small", "values", "flags", "raw"]
        })
    );
    assert_eq!(
        Forecast::json_schema(),
        json!({
            "type": "object",
            "properties": {
                "city": {"type": "string"},
                "days": {"type": ["integer", "null"], "format": "uint8", "minimum": 0, "maximum": 255}
            },
            "required": ["city"]
        })
    );
    assert_eq!(
        Bounded::json_schema(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "description": "Arguments of a search.",
            "properties": {
                "query": {"type": "string", "description": "What to find.", "minLength": 1, "maxLength": 64},
                "limit": {
                    "type": ["integer", "null"], "format": "uint8", "minimum": 1, "maximum": 20,
                    "title": "Count", "description": "How many, 1 to 20.", "default": null
                },
                "tags": {"type": "array", "items": {"type": "string"}, "maxItems": 3},
                "order": {"type": "object", "additionalProperties": {"type": "integer", "format": "uint32", "minimum": 0}},
                "narrow": {"type": "integer", "format": "int16", "minimum": -32768, "maximum": 32767},
                "wide": {"type": "integer", "format": "uint64", "minimum": 0},
                "ratio": {"type": "number", "format": "float"},
                "flag": {"type": "boolean"}
            },
            "required": ["query", "tags", "order", "narrow", "wide", "ratio", "flag"]
        })
    );
}

#[test]
fn tool_macro_schemas_match_schemars_1_2_3() {
    let closed = |properties: Value, required: Value| {
        let mut schema =
            json!({"type": "object", "additionalProperties": false, "properties": properties});
        if required != json!([]) {
            schema["required"] = required;
        }
        schema
    };
    let int64 = json!({"type": "integer", "format": "int64"});
    assert_eq!(
        add.spec().schema,
        closed(json!({"a": int64, "b": int64}), json!(["a", "b"]))
    );
    assert_eq!(
        has_run.spec().schema,
        closed(
            json!({"label": {"type": ["string", "null"], "default": null}}),
            json!([])
        )
    );
    assert_eq!(
        small.spec().schema,
        closed(
            json!({"n": {"type": "integer", "format": "uint8", "minimum": 0, "maximum": 255}}),
            json!(["n"])
        )
    );
    assert_eq!(
        echo_type.spec().schema,
        closed(json!({"type": {"type": "string"}}), json!(["type"]))
    );
    assert_eq!(
        pass_any.spec().schema,
        closed(json!({"input": true}), json!(["input"]))
    );
    assert_eq!(
        nothing.spec().schema,
        json!({"type": "object", "additionalProperties": false})
    );
}
