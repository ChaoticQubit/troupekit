use serde_json::{Map, Number, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Deepest a schema may nest, counted in sub-schemas. A deeper schema
/// is refused when it is compiled.
pub const MAX_SCHEMA_DEPTH: usize = 64;

/// Most sub-schemas one compiled schema may hold, `$defs` included.
pub const MAX_SCHEMA_NODES: usize = 10_000;

/// Most levels one check may descend, counting each child value, each
/// `$ref` followed and each combinator branch. A deeper check fails
/// instead of exhausting the stack.
pub const MAX_VALUE_DEPTH: usize = 128;

/// Most sub-schema checks one value may cost. A value and schema that
/// need more, such as nested `anyOf` branches tried against every item,
/// fail the check instead of running on.
pub const MAX_STEPS: u64 = 10_000_000;

const MAX_ERRORS: usize = 5;
const MAX_MESSAGE_BYTES: usize = 256;

const ANNOTATIONS: [&str; 10] = [
    "$schema",
    "$comment",
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "format",
];

/// A JSON type a `type` keyword can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Null,
    Boolean,
    Integer,
    Number,
    String,
    Array,
    Object,
}

impl Kind {
    /// Parses a `type` name. Output: the kind, or None for an unknown name.
    fn parse(name: &str) -> Option<Kind> {
        Some(match name {
            "null" => Kind::Null,
            "boolean" => Kind::Boolean,
            "integer" => Kind::Integer,
            "number" => Kind::Number,
            "string" => Kind::String,
            "array" => Kind::Array,
            "object" => Kind::Object,
            _ => return None,
        })
    }

    /// The `type` name of this kind. Output: the name.
    fn name(self) -> &'static str {
        match self {
            Kind::Null => "null",
            Kind::Boolean => "boolean",
            Kind::Integer => "integer",
            Kind::Number => "number",
            Kind::String => "string",
            Kind::Array => "array",
            Kind::Object => "object",
        }
    }

    /// Reports whether `value` is of this kind. A number with no fraction,
    /// such as `2.0`, is an integer. Output: true when it is.
    fn matches(self, value: &Value) -> bool {
        match (self, value) {
            (Kind::Null, Value::Null)
            | (Kind::Boolean, Value::Bool(_))
            | (Kind::Number, Value::Number(_))
            | (Kind::String, Value::String(_))
            | (Kind::Array, Value::Array(_))
            | (Kind::Object, Value::Object(_)) => true,
            (Kind::Integer, Value::Number(n)) => integer(n).is_some(),
            _ => false,
        }
    }
}

/// The JSON type name of `value`, for messages. Output: the name.
fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// One compiled sub-schema. Every keyword that is set must hold; an
/// empty list or `None` means the keyword is absent.
#[derive(Debug, Default)]
struct Node {
    never: bool,
    types: Option<Vec<Kind>>,
    enumeration: Option<Vec<Value>>,
    constant: Option<Value>,
    properties: BTreeMap<String, usize>,
    required: Vec<String>,
    additional: Option<usize>,
    property_names: Option<usize>,
    items: Option<usize>,
    prefix: Vec<usize>,
    min_items: Option<u64>,
    max_items: Option<u64>,
    unique: bool,
    min_length: Option<u64>,
    max_length: Option<u64>,
    minimum: Option<Number>,
    maximum: Option<Number>,
    exclusive_minimum: Option<Number>,
    exclusive_maximum: Option<Number>,
    min_properties: Option<u64>,
    max_properties: Option<u64>,
    any_of: Vec<usize>,
    one_of: Vec<usize>,
    all_of: Vec<usize>,
    not: Option<usize>,
    reference: Option<usize>,
}

/// A JSON Schema compiled for checking untrusted values, such as the
/// arguments a model sends to a tool. It supports the assertion keywords
/// `type`, `enum`, `const`, `properties`, `required`,
/// `additionalProperties`, `propertyNames`, `items`, `prefixItems`, `minItems`,
/// `maxItems`, `uniqueItems`, `minLength`, `maxLength`, `minimum`,
/// `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `minProperties`,
/// `maxProperties`, `anyOf`, `oneOf`, `allOf`, `not`, and `$ref` to
/// `#` or to an entry of the root `$defs` or `definitions`. The
/// annotations `$schema`, `$comment`, `title`, `description`, `default`,
/// `examples`, `deprecated`, `readOnly`, `writeOnly` and `format` are
/// ignored, and so are `unevaluatedProperties` and `unevaluatedItems`
/// when `true`, which allow everything. `format` is an annotation, as in
/// draft 2020-12, and never asserted. `pattern` is refused, so a schema
/// that needs a regex fails closed rather than going unchecked. Any
/// other keyword or value is refused when the schema compiles.
#[derive(Debug)]
pub struct Schema {
    nodes: Vec<Node>,
}

impl Schema {
    /// Compiles `schema`, an object or a boolean schema. Output: the
    /// compiled schema, or why it was refused: an unsupported keyword, a
    /// keyword value of the wrong shape, a `$ref` that is not local, or a
    /// schema deeper than `MAX_SCHEMA_DEPTH` or larger than
    /// `MAX_SCHEMA_NODES`.
    pub fn compile(schema: &Value) -> Result<Schema, String> {
        let mut compiler = Compiler {
            root: schema,
            nodes: Vec::new(),
            refs: HashMap::new(),
            pending: Vec::new(),
        };
        let root = compiler.compile(schema, 0, "")?;
        assert_eq!(root, 0, "the root is the first node");
        if let Value::Object(map) = schema {
            for key in ["$defs", "definitions"] {
                if let Some(Value::Object(defs)) = map.get(key) {
                    for name in defs.keys() {
                        compiler.resolve(&format!("#/{key}/{}", escape(name)), "")?;
                    }
                }
            }
        }
        while let Some((index, def, at)) = compiler.pending.pop() {
            compiler.fill(index, def, 1, &at)?;
        }
        assert!(compiler.nodes.len() <= MAX_SCHEMA_NODES);
        Ok(Schema {
            nodes: compiler.nodes,
        })
    }

    /// Checks `value` against the schema. Output: at most five problems,
    /// each `"<JSON pointer>: <message>"` (the message alone at the root)
    /// and at most 256 bytes, or an empty list when the value is valid.
    pub fn errors(&self, value: &Value) -> Vec<String> {
        let mut run = Run {
            schema: self,
            steps: 0,
            aborted: None,
            quiet: 0,
            errors: Vec::new(),
            path: Vec::new(),
        };
        let valid = run.check(0, value, 0);
        if let Some(reason) = run.aborted.take() {
            run.errors.truncate(MAX_ERRORS - 1);
            run.errors.push(reason);
        }
        assert!(
            valid || !run.errors.is_empty(),
            "an invalid value has a reason"
        );
        assert!(
            !valid || run.errors.is_empty(),
            "a valid value has no errors"
        );
        run.errors
    }

    /// Reports whether `value` meets the schema. Output: true when it does.
    pub fn is_valid(&self, value: &Value) -> bool {
        self.errors(value).is_empty()
    }
}

struct Compiler<'a> {
    root: &'a Value,
    nodes: Vec<Node>,
    refs: HashMap<String, usize>,
    pending: Vec<(usize, &'a Value, String)>,
}

impl<'a> Compiler<'a> {
    /// Takes the next node slot. Output: its index, or an error past
    /// `MAX_SCHEMA_NODES`.
    fn alloc(&mut self) -> Result<usize, String> {
        if self.nodes.len() >= MAX_SCHEMA_NODES {
            return Err(format!(
                "schema has more than {MAX_SCHEMA_NODES} sub-schemas"
            ));
        }
        self.nodes.push(Node::default());
        Ok(self.nodes.len() - 1)
    }

    /// Compiles `schema`, found at pointer `at` and `depth` levels down.
    /// Output: the index of its node.
    fn compile(&mut self, schema: &Value, depth: usize, at: &str) -> Result<usize, String> {
        let index = self.alloc()?;
        self.fill(index, schema, depth, at)?;
        Ok(index)
    }

    /// Compiles `schema` into the slot `index`. Output: none, or why the
    /// schema is refused.
    fn fill(&mut self, index: usize, schema: &Value, depth: usize, at: &str) -> Result<(), String> {
        if depth > MAX_SCHEMA_DEPTH {
            return Err(format!(
                "{}: schema nests deeper than {MAX_SCHEMA_DEPTH} levels",
                here(at)
            ));
        }
        let map = match schema {
            Value::Bool(allowed) => {
                self.nodes[index].never = !allowed;
                return Ok(());
            }
            Value::Object(map) => map,
            _ => {
                return Err(format!(
                    "{}: a schema must be an object or a boolean",
                    here(at)
                ));
            }
        };
        let mut node = Node::default();
        for (key, value) in map {
            let at_key = format!("{at}/{}", escape(key));
            let bad = |what: &str| format!("{}: `{key}` must be {what}", here(&at_key));
            let down = depth + 1;
            match key.as_str() {
                "type" => {
                    node.types = Some(
                        types(value)
                            .ok_or_else(|| bad("a type name or a list of distinct type names"))?,
                    )
                }
                "enum" => {
                    let values = value.as_array().ok_or_else(|| bad("an array"))?;
                    node.enumeration = Some(values.clone());
                }
                "const" => node.constant = Some(value.clone()),
                "properties" => {
                    let props = value
                        .as_object()
                        .ok_or_else(|| bad("an object of schemas"))?;
                    for (name, sub) in props {
                        let i = self.compile(sub, down, &format!("{at_key}/{}", escape(name)))?;
                        node.properties.insert(name.clone(), i);
                    }
                }
                "required" => {
                    let names = value.as_array().ok_or_else(|| bad("an array of strings"))?;
                    let mut seen = HashSet::new();
                    for name in names {
                        let name = name.as_str().ok_or_else(|| bad("an array of strings"))?;
                        if seen.insert(name) {
                            node.required.push(name.to_owned());
                        }
                    }
                }
                "additionalProperties" => {
                    node.additional = Some(self.compile(value, down, &at_key)?)
                }
                "propertyNames" => node.property_names = Some(self.compile(value, down, &at_key)?),
                "items" => {
                    if value.is_array() {
                        return Err(bad("one schema; list tuple items under `prefixItems`"));
                    }
                    node.items = Some(self.compile(value, down, &at_key)?);
                }
                "prefixItems" => {
                    node.prefix = self
                        .list(value, down, &at_key)
                        .map_err(|e| e.unwrap_or_else(|| bad("a non-empty array of schemas")))?
                }
                "minItems" => {
                    node.min_items =
                        Some(count(value).ok_or_else(|| bad("a non-negative integer"))?)
                }
                "maxItems" => {
                    node.max_items =
                        Some(count(value).ok_or_else(|| bad("a non-negative integer"))?)
                }
                "minLength" => {
                    node.min_length =
                        Some(count(value).ok_or_else(|| bad("a non-negative integer"))?)
                }
                "maxLength" => {
                    node.max_length =
                        Some(count(value).ok_or_else(|| bad("a non-negative integer"))?)
                }
                "minProperties" => {
                    node.min_properties =
                        Some(count(value).ok_or_else(|| bad("a non-negative integer"))?)
                }
                "maxProperties" => {
                    node.max_properties =
                        Some(count(value).ok_or_else(|| bad("a non-negative integer"))?)
                }
                "uniqueItems" => node.unique = value.as_bool().ok_or_else(|| bad("a boolean"))?,
                "minimum" => node.minimum = Some(number(value).ok_or_else(|| bad("a number"))?),
                "maximum" => node.maximum = Some(number(value).ok_or_else(|| bad("a number"))?),
                "exclusiveMinimum" => {
                    node.exclusive_minimum = Some(number(value).ok_or_else(|| bad("a number"))?)
                }
                "exclusiveMaximum" => {
                    node.exclusive_maximum = Some(number(value).ok_or_else(|| bad("a number"))?)
                }
                "anyOf" => {
                    node.any_of = self
                        .list(value, down, &at_key)
                        .map_err(|e| e.unwrap_or_else(|| bad("a non-empty array of schemas")))?
                }
                "oneOf" => {
                    node.one_of = self
                        .list(value, down, &at_key)
                        .map_err(|e| e.unwrap_or_else(|| bad("a non-empty array of schemas")))?
                }
                "allOf" => {
                    node.all_of = self
                        .list(value, down, &at_key)
                        .map_err(|e| e.unwrap_or_else(|| bad("a non-empty array of schemas")))?
                }
                "not" => node.not = Some(self.compile(value, down, &at_key)?),
                "$ref" => {
                    let target = value.as_str().ok_or_else(|| bad("a string"))?;
                    node.reference = Some(self.resolve(target, &at_key)?);
                }
                "$defs" | "definitions" => {
                    if depth != 0 {
                        return Err(format!(
                            "{}: `{key}` is supported only at the root",
                            here(&at_key)
                        ));
                    }
                    if !value.is_object() {
                        return Err(bad("an object of schemas"));
                    }
                }
                "unevaluatedProperties" | "unevaluatedItems" => {
                    if value != &Value::Bool(true) {
                        return Err(format!(
                            "{}: keyword `{key}` is supported only as `true`",
                            here(at)
                        ));
                    }
                }
                annotation if ANNOTATIONS.contains(&annotation) => {}
                other => {
                    return Err(format!("{}: keyword `{other}` is not supported", here(at)));
                }
            }
        }
        self.nodes[index] = node;
        Ok(())
    }

    /// Compiles a non-empty array of schemas. Output: their indexes; on
    /// failure the error of a sub-schema, or None when `value` is not a
    /// non-empty array.
    fn list(
        &mut self,
        value: &Value,
        depth: usize,
        at: &str,
    ) -> Result<Vec<usize>, Option<String>> {
        let items = value.as_array().filter(|a| !a.is_empty()).ok_or(None)?;
        let mut out = Vec::with_capacity(items.len());
        for (i, sub) in items.iter().enumerate() {
            out.push(
                self.compile(sub, depth, &format!("{at}/{i}"))
                    .map_err(Some)?,
            );
        }
        Ok(out)
    }

    /// Resolves a `$ref` of `#`, `#/$defs/<name>` or
    /// `#/definitions/<name>` against the root, compiling the target once.
    /// Output: the index of the target node, or why the reference is
    /// refused.
    fn resolve(&mut self, target: &str, at: &str) -> Result<usize, String> {
        if target == "#" {
            return Ok(0);
        }
        if let Some(&index) = self.refs.get(target) {
            return Ok(index);
        }
        let refused = || {
            format!(
                "{}: `$ref` `{}` must be `#`, `#/$defs/<name>` or `#/definitions/<name>`",
                here(at),
                clip(target.to_owned())
            )
        };
        let (key, name) = target
            .strip_prefix("#/$defs/")
            .map(|n| ("$defs", n))
            .or_else(|| {
                target
                    .strip_prefix("#/definitions/")
                    .map(|n| ("definitions", n))
            })
            .ok_or_else(refused)?;
        if name.contains('/') {
            return Err(refused());
        }
        let name = unescape(name).ok_or_else(refused)?;
        let def = self
            .root
            .get(key)
            .and_then(|defs| defs.get(&name))
            .ok_or_else(|| {
                format!(
                    "{}: `$ref` `{}` names no definition",
                    here(at),
                    clip(target.to_owned())
                )
            })?;
        let index = self.alloc()?;
        self.refs.insert(target.to_owned(), index);
        self.pending
            .push((index, def, target.trim_start_matches('#').to_owned()));
        Ok(index)
    }
}

/// Parses a `type` value: one name or a non-empty list of distinct names.
/// Output: the kinds, or None for any other shape or an unknown name.
fn types(value: &Value) -> Option<Vec<Kind>> {
    match value {
        Value::String(name) => Some(vec![Kind::parse(name)?]),
        Value::Array(names) if !names.is_empty() => {
            let mut kinds = Vec::with_capacity(names.len());
            for name in names {
                let kind = Kind::parse(name.as_str()?)?;
                if kinds.contains(&kind) {
                    return None;
                }
                kinds.push(kind);
            }
            Some(kinds)
        }
        _ => None,
    }
}

/// A keyword's non-negative integer, such as `minItems`. Output: the
/// count, or None for any other value.
fn count(value: &Value) -> Option<u64> {
    value.as_u64()
}

/// A keyword's number, such as `minimum`. Output: the number, or None.
fn number(value: &Value) -> Option<Number> {
    match value {
        Value::Number(n) => Some(n.clone()),
        _ => None,
    }
}

/// The exact integer value of `n` when it has no fraction and fits in an
/// `i128`. Output: the integer, or None.
fn integer(n: &Number) -> Option<i128> {
    if let Some(i) = n.as_i64() {
        return Some(i128::from(i));
    }
    if let Some(u) = n.as_u64() {
        return Some(i128::from(u));
    }
    let f = n.as_f64()?;
    let fits = f.is_finite() && f.fract() == 0.0 && f.abs() < 1.0e38;
    fits.then_some(f as i128)
}

/// Compares two JSON numbers exactly where either is an integer, so a
/// large integer is never rounded through `f64`. Output: the order.
fn compare(a: &Number, b: &Number) -> Option<Ordering> {
    match (integer(a), integer(b)) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        (Some(x), None) => against_fraction(x, b.as_f64()?),
        (None, Some(y)) => against_fraction(y, a.as_f64()?).map(Ordering::reverse),
        (None, None) => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// Compares the integer `x` with `f`, a number with a fraction. Output:
/// the order of `x` against `f`, never equal.
fn against_fraction(x: i128, f: f64) -> Option<Ordering> {
    let floor = f.floor();
    if !floor.is_finite() {
        return None;
    }
    if floor >= 1.0e38 {
        return Some(Ordering::Less);
    }
    if floor <= -1.0e38 {
        return Some(Ordering::Greater);
    }
    Some(if x <= floor as i128 {
        Ordering::Less
    } else {
        Ordering::Greater
    })
}

/// JSON equality, where `1` equals `1.0`, compared at most
/// `MAX_VALUE_DEPTH` levels down. Output: whether they are equal, or
/// None when the comparison would go deeper.
fn equal(a: &Value, b: &Value, depth: usize) -> Option<bool> {
    if depth > MAX_VALUE_DEPTH {
        return None;
    }
    Some(match (a, b) {
        (Value::Number(x), Value::Number(y)) => compare(x, y) == Some(Ordering::Equal),
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return Some(false);
            }
            for (p, q) in x.iter().zip(y) {
                if !equal(p, q, depth + 1)? {
                    return Some(false);
                }
            }
            true
        }
        (Value::Object(x), Value::Object(y)) => {
            if x.len() != y.len() {
                return Some(false);
            }
            for (k, p) in x {
                match y.get(k) {
                    Some(q) if equal(p, q, depth + 1)? => {}
                    _ => return Some(false),
                }
            }
            true
        }
        _ => a == b,
    })
}

/// The reason a check that went too deep stops. Output: the message.
fn too_deep() -> String {
    format!("the check went deeper than {MAX_VALUE_DEPTH} levels and stopped")
}

/// A string that two values share exactly when they are JSON-equal,
/// used to find repeated items. Output: the key, or None past
/// `MAX_VALUE_DEPTH` levels.
fn identity(value: &Value, depth: usize, out: &mut String) -> Option<()> {
    if depth > MAX_VALUE_DEPTH {
        return None;
    }
    match value {
        Value::Null => out.push('n'),
        Value::Bool(b) => out.push(if *b { 't' } else { 'f' }),
        Value::Number(n) => match integer(n) {
            Some(i) => out.push_str(&format!("i{i};")),
            None => out.push_str(&format!("f{:?};", n.as_f64()?)),
        },
        Value::String(s) => {
            out.push('s');
            out.push_str(&Value::String(s.clone()).to_string());
        }
        Value::Array(items) => {
            out.push('[');
            for item in items {
                identity(item, depth + 1, out)?;
                out.push(',');
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for key in keys {
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                identity(&map[key.as_str()], depth + 1, out)?;
                out.push(',');
            }
            out.push('}');
        }
    }
    Some(())
}

/// Escapes one JSON pointer segment. Output: the segment.
fn escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

/// Unescapes one JSON pointer segment. Output: the segment, or None for
/// a `~` that is not `~0` or `~1`.
fn unescape(segment: &str) -> Option<String> {
    let mut out = String::with_capacity(segment.len());
    let mut chars = segment.chars();
    while let Some(c) = chars.next() {
        if c == '~' {
            match chars.next()? {
                '0' => out.push('~'),
                '1' => out.push('/'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// Names a schema position in a compile error. Output: the pointer, or
/// `schema` for the root.
fn here(at: &str) -> String {
    if at.is_empty() {
        "schema".to_owned()
    } else {
        clip(format!("schema at {at}"))
    }
}

/// Cuts `text` to at most `MAX_MESSAGE_BYTES` bytes on a character
/// boundary, ending a cut text with `...`. Output: the text.
fn clip(mut text: String) -> String {
    if text.len() <= MAX_MESSAGE_BYTES {
        return text;
    }
    let mut end = MAX_MESSAGE_BYTES - 3;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("...");
    text
}

/// One check of a value: its step budget, the errors found, and the
/// pointer of the value under check.
struct Run<'s> {
    schema: &'s Schema,
    steps: u64,
    aborted: Option<String>,
    quiet: usize,
    errors: Vec<String>,
    path: Vec<String>,
}

impl Run<'_> {
    /// Records `message` at the current pointer, unless a branch is being
    /// tried quietly or five errors are already kept.
    fn report(&mut self, message: impl Into<String>) {
        if self.quiet > 0 || self.errors.len() >= MAX_ERRORS {
            return;
        }
        let message = message.into();
        let line = if self.path.is_empty() {
            message
        } else {
            format!("/{}: {message}", self.path.join("/"))
        };
        self.errors.push(clip(line));
    }

    /// Ends the whole check as failed with `reason`, whatever branch it is
    /// in, so a `not` or `oneOf` can never turn a cut-off check into a pass.
    fn abort(&mut self, reason: String) {
        if self.aborted.is_none() {
            self.aborted = Some(clip(reason));
        }
    }

    /// JSON equality of `a` and `b`; a comparison too deep to finish
    /// aborts the check. Output: true when equal.
    fn same(&mut self, a: &Value, b: &Value) -> bool {
        equal(a, b, 0).unwrap_or_else(|| {
            self.abort(too_deep());
            false
        })
    }

    /// Reports whether checking should stop at the first failure: while
    /// trying a branch quietly, once five errors are kept, or once the
    /// budget is spent. Output: true to stop.
    fn stop(&self) -> bool {
        self.quiet > 0 || self.errors.len() >= MAX_ERRORS || self.aborted.is_some()
    }

    /// Checks `value` against `node` quietly, as a branch of a
    /// combinator. Output: true when it passes.
    fn passes(&mut self, node: usize, value: &Value, depth: usize) -> bool {
        self.quiet += 1;
        let ok = self.check(node, value, depth);
        self.quiet -= 1;
        ok
    }

    /// Checks `value` under the child pointer `segment`. Output: true
    /// when it passes.
    fn child(&mut self, segment: String, node: usize, value: &Value, depth: usize) -> bool {
        self.path.push(segment);
        let ok = self.check(node, value, depth + 1);
        self.path.pop();
        ok
    }

    /// Checks `value` against `node`, `depth` levels down. Output: true
    /// when every keyword holds.
    fn check(&mut self, node: usize, value: &Value, depth: usize) -> bool {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            self.abort(format!(
                "the check needed more than {MAX_STEPS} steps and stopped"
            ));
        }
        if depth > MAX_VALUE_DEPTH {
            self.abort(too_deep());
        }
        if self.aborted.is_some() {
            return false;
        }
        let schema = self.schema;
        let n = &schema.nodes[node];
        if n.never {
            self.report("no value is allowed here");
            return false;
        }
        let mut ok = true;
        macro_rules! fail {
            ($msg:expr_2021) => {{
                ok = false;
                self.report($msg);
                if self.stop() {
                    return false;
                }
            }};
        }
        if let Some(types) = &n.types {
            if !types.iter().any(|k| k.matches(value)) {
                let names: Vec<&str> = types.iter().map(|k| k.name()).collect();
                self.report(format!(
                    "expected {}, got {}",
                    names.join(" or "),
                    kind_of(value)
                ));
                return false;
            }
        }
        if let Some(target) = n.reference {
            if !self.check(target, value, depth + 1) {
                ok = false;
                if self.stop() {
                    return false;
                }
            }
        }
        if let Some(values) = &n.enumeration {
            if !values.iter().any(|v| self.same(v, value)) {
                fail!("value is not one of the allowed values");
            }
        }
        if let Some(constant) = &n.constant {
            if !self.same(constant, value) {
                fail!("value is not the allowed constant");
            }
        }
        match value {
            Value::String(s) => {
                if n.min_length.is_some() || n.max_length.is_some() {
                    let length = s.chars().count() as u64;
                    if n.min_length.is_some_and(|min| length < min) {
                        fail!(format!(
                            "string is shorter than {} characters",
                            n.min_length.unwrap_or(0)
                        ));
                    }
                    if n.max_length.is_some_and(|max| length > max) {
                        fail!(format!(
                            "string is longer than {} characters",
                            n.max_length.unwrap_or(0)
                        ));
                    }
                }
            }
            Value::Number(x) => {
                let bounds = [
                    (
                        &n.minimum,
                        [Ordering::Greater, Ordering::Equal],
                        "below the minimum",
                    ),
                    (
                        &n.maximum,
                        [Ordering::Less, Ordering::Equal],
                        "above the maximum",
                    ),
                    (
                        &n.exclusive_minimum,
                        [Ordering::Greater, Ordering::Greater],
                        "not above the exclusive minimum",
                    ),
                    (
                        &n.exclusive_maximum,
                        [Ordering::Less, Ordering::Less],
                        "not below the exclusive maximum",
                    ),
                ];
                for (limit, allowed, what) in bounds {
                    if let Some(limit) = limit {
                        if !compare(x, limit).is_some_and(|o| allowed.contains(&o)) {
                            fail!(format!("number is {what} {limit}"));
                        }
                    }
                }
            }
            Value::Array(items) => {
                let len = items.len() as u64;
                if n.min_items.is_some_and(|min| len < min) {
                    fail!(format!(
                        "array has fewer than {} items",
                        n.min_items.unwrap_or(0)
                    ));
                }
                if n.max_items.is_some_and(|max| len > max) {
                    fail!(format!(
                        "array has more than {} items",
                        n.max_items.unwrap_or(0)
                    ));
                }
                if n.unique {
                    let mut seen = HashSet::with_capacity(items.len());
                    for item in items {
                        let mut key = String::new();
                        if identity(item, depth + 1, &mut key).is_none() {
                            self.abort(too_deep());
                            return false;
                        }
                        if !seen.insert(key) {
                            fail!("array items are not unique");
                            break;
                        }
                    }
                }
                for (i, item) in items.iter().enumerate() {
                    let sub = n.prefix.get(i).copied().or(n.items);
                    if let Some(sub) = sub {
                        if !self.child(i.to_string(), sub, item, depth) {
                            ok = false;
                            if self.stop() {
                                return false;
                            }
                        }
                    }
                }
            }
            Value::Object(map) => {
                ok &= self.object(n, map, depth);
                if !ok && self.stop() {
                    return false;
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
        for &sub in &n.all_of {
            if !self.check(sub, value, depth + 1) {
                ok = false;
                if self.stop() {
                    return false;
                }
            }
        }
        if !n.any_of.is_empty()
            && !n
                .any_of
                .iter()
                .any(|&sub| self.passes(sub, value, depth + 1))
        {
            fail!("value matches none of the `anyOf` schemas");
        }
        if !n.one_of.is_empty() {
            let mut matched = 0;
            for &sub in &n.one_of {
                if self.passes(sub, value, depth + 1) {
                    matched += 1;
                    if matched > 1 {
                        break;
                    }
                }
            }
            if matched != 1 {
                fail!(format!(
                    "value matches {} of the `oneOf` schemas, not exactly one",
                    if matched > 1 { "more than one" } else { "none" }
                ));
            }
        }
        if let Some(sub) = n.not {
            if self.passes(sub, value, depth + 1) {
                fail!("value matches the `not` schema");
            }
        }
        if self.aborted.is_some() {
            return false;
        }
        ok
    }

    /// Checks the object keywords of `n` on `map`. Output: true when they
    /// all hold.
    fn object(&mut self, n: &Node, map: &Map<String, Value>, depth: usize) -> bool {
        let mut ok = true;
        let len = map.len() as u64;
        if n.min_properties.is_some_and(|min| len < min) {
            ok = false;
            self.report(format!(
                "object has fewer than {} properties",
                n.min_properties.unwrap_or(0)
            ));
            if self.stop() {
                return false;
            }
        }
        if n.max_properties.is_some_and(|max| len > max) {
            ok = false;
            self.report(format!(
                "object has more than {} properties",
                n.max_properties.unwrap_or(0)
            ));
            if self.stop() {
                return false;
            }
        }
        for name in &n.required {
            if !map.contains_key(name) {
                ok = false;
                self.report(format!("missing required property `{name}`"));
                if self.stop() {
                    return false;
                }
            }
        }
        for (key, value) in map {
            if let Some(names) = n.property_names {
                if !self.passes(names, &Value::String(key.clone()), depth + 1) {
                    ok = false;
                    self.report(format!("property name `{key}` is not allowed"));
                    if self.stop() {
                        return false;
                    }
                }
            }
            let declared = n.properties.get(key).copied();
            if declared.is_none() && n.additional.is_some_and(|a| self.schema.nodes[a].never) {
                ok = false;
                self.report(format!("property `{key}` is not allowed"));
                if self.stop() {
                    return false;
                }
                continue;
            }
            if let Some(sub) = declared.or(n.additional) {
                if !self.child(escape(key), sub, value, depth) {
                    ok = false;
                    if self.stop() {
                        return false;
                    }
                }
            }
        }
        ok
    }
}

#[cfg(test)]
#[path = "schema_check_tests.rs"]
mod tests;
