use std::collections::{BTreeMap, HashMap};

pub use serde_json::Value;
use serde_json::{json, Map};

/// The JSON Schema of a type as a tool's arguments or one of their fields,
/// in the draft 2020-12 form models read. Derive it with
/// `#[derive(JsonSchema)]` on a struct with named fields; the field types
/// need it too. Output: a schema object, or `true` for any value.
pub trait JsonSchema {
    /// Returns the schema of the type.
    /// A struct gives an object schema with its properties; a primitive
    /// gives its `type` and, for integers, `format` and bounds.
    fn json_schema() -> Value;

    /// Returns true for `Option<T>`, whose struct field may be left out.
    /// Every other type returns false. Used by the derive.
    #[doc(hidden)]
    fn is_option() -> bool {
        false
    }
}

macro_rules! simple {
    ($($ty:ty => $schema:tt),* $(,)?) => {$(
        impl JsonSchema for $ty {
            fn json_schema() -> Value {
                json!($schema)
            }
        }
    )*};
}

simple! {
    String => {"type": "string"},
    bool => {"type": "boolean"},
    f32 => {"type": "number", "format": "float"},
    f64 => {"type": "number", "format": "double"},
    i8 => {"type": "integer", "format": "int8", "minimum": i8::MIN, "maximum": i8::MAX},
    i16 => {"type": "integer", "format": "int16", "minimum": i16::MIN, "maximum": i16::MAX},
    i32 => {"type": "integer", "format": "int32"},
    i64 => {"type": "integer", "format": "int64"},
    i128 => {"type": "integer", "format": "int128"},
    isize => {"type": "integer", "format": "int"},
    u8 => {"type": "integer", "format": "uint8", "minimum": u8::MIN, "maximum": u8::MAX},
    u16 => {"type": "integer", "format": "uint16", "minimum": u16::MIN, "maximum": u16::MAX},
    u32 => {"type": "integer", "format": "uint32", "minimum": 0},
    u64 => {"type": "integer", "format": "uint64", "minimum": 0},
    u128 => {"type": "integer", "format": "uint128", "minimum": 0},
    usize => {"type": "integer", "format": "uint", "minimum": 0},
}

impl JsonSchema for Value {
    fn json_schema() -> Value {
        Value::Bool(true)
    }
}

impl<T: JsonSchema> JsonSchema for Option<T> {
    fn json_schema() -> Value {
        nullable(T::json_schema())
    }

    fn is_option() -> bool {
        true
    }
}

impl<T: JsonSchema> JsonSchema for Vec<T> {
    fn json_schema() -> Value {
        json!({"type": "array", "items": T::json_schema()})
    }
}

impl<V: JsonSchema, S> JsonSchema for HashMap<String, V, S> {
    fn json_schema() -> Value {
        json!({"type": "object", "additionalProperties": V::json_schema()})
    }
}

impl<V: JsonSchema> JsonSchema for BTreeMap<String, V> {
    fn json_schema() -> Value {
        json!({"type": "object", "additionalProperties": V::json_schema()})
    }
}

/// Lets `schema` also accept `null`: a `type` name becomes `[type,
/// "null"]` and a `type` list gains `"null"` once. A schema with no
/// `type`, such as `true`, already accepts it. Output: the schema.
fn nullable(mut schema: Value) -> Value {
    let Some(ty) = schema.as_object_mut().and_then(|m| m.get_mut("type")) else {
        return schema;
    };
    match ty {
        Value::String(name) if name != "null" => {
            let name = std::mem::take(name);
            *ty = json!([name, "null"]);
        }
        Value::Array(names) if !names.contains(&json!("null")) => names.push(json!("null")),
        _ => {}
    }
    assert!(
        has_type(&schema, "null"),
        "a nullable schema with a type allows null"
    );
    schema
}

/// Reports whether `schema`'s `type` is `name` or a list holding it.
/// `number` also matches `integer`, as a number bound applies to both.
/// False for a schema without a `type`.
fn has_type(schema: &Value, name: &str) -> bool {
    let is = |t: &Value| t == name || (name == "number" && t == "integer");
    match schema.get("type") {
        Some(Value::Array(names)) => names.iter().any(is),
        Some(t) => is(t),
        None => false,
    }
}

/// Returns `schema` as a map, turning `true` into `{}` and `false` into
/// `{"not": {}}` first, so keywords can be added to it.
/// Panics on a value that is not a schema.
fn object(schema: &mut Value) -> &mut Map<String, Value> {
    match schema {
        Value::Bool(true) => *schema = json!({}),
        Value::Bool(false) => *schema = json!({"not": {}}),
        _ => {}
    }
    schema
        .as_object_mut()
        .expect("a schema is an object or a bool")
}

/// Splits a doc comment into a title and a description: a first line
/// starting with `#` is the title without its `#`s, the rest the
/// description; otherwise all of it is the description. Both trimmed.
fn title_and_description(doc: &str) -> (&str, &str) {
    let doc = doc.trim_ascii();
    match doc.strip_prefix('#') {
        Some(_) => {
            let end = doc.find('\n').unwrap_or(doc.len());
            let title = doc[..end].trim_start_matches('#').trim_ascii();
            (title, doc[end..].trim_ascii())
        }
        None => ("", doc),
    }
}

/// One validation keyword a field attribute adds, such as `minLength`
/// from `#[schema(length(min = 1))]`. It applies only when the field's
/// schema has `required_type`. Built by the derive.
#[doc(hidden)]
pub struct Rule {
    required_type: &'static str,
    key: &'static str,
    value: Value,
}

impl Rule {
    /// Builds the rule setting `key` to `value` on a schema of type
    /// `required_type`, where `number` also covers `integer`.
    /// Output: the rule.
    pub fn new(required_type: &'static str, key: &'static str, value: impl Into<Value>) -> Rule {
        Rule {
            required_type,
            key,
            value: value.into(),
        }
    }
}

/// The object schema of a struct with named fields, built field by field
/// in declaration order by the `JsonSchema` derive. `finish` returns it.
/// Not for hand-written schemas.
#[doc(hidden)]
pub struct Object {
    schema: Map<String, Value>,
    properties: Map<String, Value>,
    required: Vec<Value>,
}

impl Object {
    /// Starts the schema of a struct: `additionalProperties: false` when
    /// it denies unknown fields, and the struct's doc as `description`.
    /// Output: the builder with no fields yet.
    pub fn new(deny_unknown_fields: bool, doc: &str) -> Object {
        let mut schema = Map::new();
        schema.insert("type".into(), json!("object"));
        if deny_unknown_fields {
            schema.insert("additionalProperties".into(), json!(false));
        }
        let (_, description) = title_and_description(doc);
        if !description.is_empty() {
            schema.insert("description".into(), json!(description));
        }
        Object {
            schema,
            properties: Map::new(),
            required: Vec::new(),
        }
    }

    /// Adds field `name` of type `T` with its doc as title and
    /// description, then `rules`, and `default: null` when `default_null`
    /// is set. The field is required unless it is an `Option` or defaulted.
    pub fn field<T: JsonSchema>(
        &mut self,
        name: &str,
        doc: &str,
        default_null: bool,
        rules: &[Rule],
    ) {
        assert!(
            !default_null || T::is_option(),
            "the derive defaults only Option fields"
        );
        let mut schema = T::json_schema();
        let (title, description) = title_and_description(doc);
        for (key, text) in [("title", title), ("description", description)] {
            if !text.is_empty() {
                object(&mut schema).insert(key.into(), json!(text));
            }
        }
        for rule in rules {
            if has_type(&schema, rule.required_type) {
                object(&mut schema).insert(rule.key.into(), rule.value.clone());
            }
        }
        if default_null {
            object(&mut schema).insert("default".into(), Value::Null);
        }
        let duplicate = self.properties.insert(name.into(), schema);
        assert!(
            duplicate.is_none(),
            "serde refuses two fields with one name"
        );
        if !default_null && !T::is_option() {
            self.required.push(json!(name));
        }
    }

    /// Returns the finished schema: `properties` once a field was added,
    /// `required` once a required field was added, in field order.
    /// Output: the object schema.
    pub fn finish(mut self) -> Value {
        assert!(self.required.len() <= self.properties.len());
        if !self.properties.is_empty() {
            self.schema
                .insert("properties".into(), Value::Object(self.properties));
        }
        if !self.required.is_empty() {
            self.schema
                .insert("required".into(), Value::Array(self.required));
        }
        Value::Object(self.schema)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_adds_null_once_and_keeps_true() {
        assert_eq!(
            Option::<Option<u8>>::json_schema(),
            json!({"type": ["integer", "null"], "format": "uint8", "minimum": 0, "maximum": 255})
        );
        assert_eq!(Option::<Value>::json_schema(), json!(true));
        assert!(Option::<String>::is_option() && !String::is_option());
    }

    #[test]
    fn doc_title_only_from_a_heading() {
        assert_eq!(
            title_and_description(" Plain.\nMore. "),
            ("", "Plain.\nMore.")
        );
        assert_eq!(title_and_description("# Head\n\nBody."), ("Head", "Body."));
    }

    #[test]
    fn rules_apply_only_to_their_type() {
        let mut o = Object::new(false, "");
        let rules = [
            Rule::new("string", "minLength", 1),
            Rule::new("array", "minItems", 1),
            Rule::new("number", "maximum", 9),
        ];
        o.field::<String>("s", "", false, &rules);
        o.field::<Option<u8>>("n", "", true, &rules);
        o.field::<Value>("v", "Any.", false, &rules);
        assert_eq!(
            o.finish(),
            json!({
                "type": "object",
                "properties": {
                    "s": {"type": "string", "minLength": 1},
                    "n": {"type": ["integer", "null"], "format": "uint8", "minimum": 0, "maximum": 9, "default": null},
                    "v": {"description": "Any."}
                },
                "required": ["s", "v"]
            })
        );
    }
}
