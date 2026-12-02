use crate::args::{parse_args, split_top_level, Arg};
use crate::doc::doc_text;
use crate::lit::quote_str;
use crate::tokens::{Delim, Error, Piece, SpanId, Tok};
use crate::tool::{crate_path, split_params, type_head};

const WHAT: &str = "#[derive(JsonSchema)]";
const DEFAULT_PATH: &str = "::troupekit::tools";
const MAX_FIELDS: usize = 256;

/// One validation rule of a field: the schema type it applies to, the
/// keyword it sets and the value tokens, such as
/// `("string", "minLength", 1)` from `length(min = 1)`.
pub type Rule = (&'static str, &'static str, Vec<Tok>);

/// One named field of a struct deriving `JsonSchema`: the serde name,
/// doc text, the original type tokens, `default` from `#[serde(default)]`
/// and the validation rules as `(type, key, value tokens)`.
#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub doc: String,
    pub ty: Vec<Tok>,
    pub default: bool,
    pub rules: Vec<Rule>,
}

/// A struct deriving `JsonSchema`, checked: its ident span, doc text,
/// whether serde denies unknown fields, the path of the schema module
/// and the fields in declaration order.
#[derive(Clone, Debug)]
pub struct SchemaStruct {
    pub ident: SpanId,
    pub doc: String,
    pub deny_unknown_fields: bool,
    pub path: String,
    pub fields: Vec<Field>,
}

/// Parses the item a `JsonSchema` derive sees. Accepts a struct with
/// named fields and no generics; refuses enums, tuple and unit structs
/// and every serde or schema key it does not read, at the token at fault.
pub fn parse_schema(item: &[Tok]) -> Result<SchemaStruct, Error> {
    let first = item.first().map_or(SpanId(0), Tok::span);
    let (attrs, rest) = split_attrs(item);
    let mut pos = 0;
    if rest.first().is_some_and(|t| t.is_ident("pub")) {
        pos += 1;
        if let Some(Tok::Group(Delim::Paren, _, _)) = rest.get(pos) {
            pos += 1;
        }
    }
    let shape = |t: Option<&Tok>| {
        Error::new(
            t.map_or(first, Tok::span),
            format!("{WHAT} takes a struct with named fields"),
        )
    };
    if !rest.get(pos).is_some_and(|t| t.is_ident("struct")) {
        return Err(shape(rest.get(pos)));
    }
    let Some(Tok::Ident(_, ident)) = rest.get(pos + 1) else {
        return Err(shape(rest.get(pos + 1)));
    };
    match rest.get(pos + 2) {
        Some(Tok::Group(Delim::Brace, body, _)) if rest.len() == pos + 3 => {
            let mut parsed = container(&attrs)?;
            parsed.ident = *ident;
            parsed.fields = fields(body)?;
            Ok(parsed)
        }
        Some(t) if t.is_punct('<') || t.is_ident("where") => Err(Error::new(
            t.span(),
            format!("{WHAT} does not take generics yet"),
        )),
        other => Err(shape(other)),
    }
}

/// Generates the `JsonSchema` impl of a parsed struct: one
/// `Object::field` call per field, in order, then `finish`.
/// Returns the pieces in output order.
pub fn expand_schema(s: &SchemaStruct) -> Vec<Piece> {
    let p = &s.path;
    let code = |t: &str| Piece::Code(t.to_string());
    let mut body = vec![code(&format!(
        "let mut __troupekit_object = {p}::schema::Object::new({}, {});",
        s.deny_unknown_fields,
        quote_str(&s.doc)
    ))];
    for field in &s.fields {
        body.push(code("__troupekit_object.field::<"));
        body.extend(field.ty.iter().map(|t| Piece::Orig(t.span())));
        body.push(code(">"));
        let mut rules = Vec::new();
        for (ty, key, value) in &field.rules {
            rules.push(code(&format!("{p}::schema::Rule::new")));
            let mut args = vec![code(&format!("{}, {},", quote_str(ty), quote_str(key)))];
            args.extend(value.iter().map(|t| Piece::Orig(t.span())));
            rules.push(Piece::Group(Delim::Paren, args));
            rules.push(code(","));
        }
        body.push(Piece::Group(
            Delim::Paren,
            vec![
                code(&format!(
                    "{}, {}, {}, &",
                    quote_str(&field.name),
                    quote_str(&field.doc),
                    field.default
                )),
                Piece::Group(Delim::Bracket, rules),
            ],
        ));
        body.push(code(";"));
    }
    body.push(code("__troupekit_object.finish()"));
    assert!(body.len() >= 2, "a schema starts and finishes");
    let mut out = vec![
        code(&format!("impl {p}::schema::JsonSchema for")),
        Piece::Orig(s.ident),
    ];
    out.push(Piece::Group(
        Delim::Brace,
        vec![
            code(&format!("fn json_schema() -> {p}::schema::Value")),
            Piece::Group(Delim::Brace, body),
        ],
    ));
    out
}

fn split_attrs(item: &[Tok]) -> (Vec<Vec<Tok>>, &[Tok]) {
    let mut attrs = Vec::new();
    let mut pos = 0;
    while let (Some(hash), Some(Tok::Group(Delim::Bracket, inner, _))) =
        (item.get(pos), item.get(pos + 1))
    {
        if !hash.is_punct('#') {
            break;
        }
        attrs.push(inner.clone());
        pos += 2;
    }
    (attrs, &item[pos..])
}

/// Returns the entries inside `#[name(...)]` attributes among `attrs`,
/// split at top-level commas, empty ones dropped.
fn entries(attrs: &[Vec<Tok>], name: &str) -> Vec<Vec<Tok>> {
    attrs
        .iter()
        .filter_map(|a| match a.as_slice() {
            [Tok::Ident(n, _), Tok::Group(Delim::Paren, inner, _)] if n == name => Some(inner),
            _ => None,
        })
        .flat_map(|inner| split_top_level(inner))
        .filter(|e| !e.is_empty())
        .collect()
}

fn unread(entry: &[Tok], attr: &str) -> Error {
    let key = match &entry[0] {
        Tok::Ident(k, _) => k.clone(),
        other => format!("{other:?}"),
    };
    Error::new(
        entry[0].span(),
        format!("{WHAT} does not read #[{attr}({key})] yet"),
    )
}

fn container(attrs: &[Vec<Tok>]) -> Result<SchemaStruct, Error> {
    let mut deny_unknown_fields = false;
    for entry in entries(attrs, "serde") {
        match entry.as_slice() {
            [t] if t.is_ident("deny_unknown_fields") => deny_unknown_fields = true,
            [t, eq, ..] if t.is_ident("crate") && eq.is_punct('=') => {}
            _ => return Err(unread(&entry, "serde")),
        }
    }
    let mut path = DEFAULT_PATH.to_string();
    for entry in entries(attrs, "schema") {
        let args = parse_args(&entry, WHAT)?;
        let arg: &Arg = &args[0];
        if arg.key != "crate" {
            return Err(unread(&entry, "schema"));
        }
        path = crate_path(arg, WHAT)?;
    }
    Ok(SchemaStruct {
        ident: SpanId(0),
        doc: doc_text(attrs, "doc comment")?.unwrap_or_default(),
        deny_unknown_fields,
        path,
        fields: Vec::new(),
    })
}

fn fields(body: &[Tok]) -> Result<Vec<Field>, Error> {
    let mut out: Vec<Field> = Vec::new();
    for entry in split_params(body).into_iter().filter(|e| !e.is_empty()) {
        if out.len() == MAX_FIELDS {
            return Err(Error::new(
                entry[0].span(),
                format!("{WHAT} takes at most {MAX_FIELDS} fields"),
            ));
        }
        out.push(field(&entry)?);
    }
    Ok(out)
}

fn field(entry: &[Tok]) -> Result<Field, Error> {
    let (attrs, rest) = split_attrs(entry);
    let mut pos = 0;
    if rest.first().is_some_and(|t| t.is_ident("pub")) {
        pos += 1;
        if let Some(Tok::Group(Delim::Paren, _, _)) = rest.get(pos) {
            pos += 1;
        }
    }
    let (Some(Tok::Ident(ident, span)), Some(colon)) = (rest.get(pos), rest.get(pos + 1)) else {
        let at = rest.get(pos).or(entry.first()).map_or(SpanId(0), Tok::span);
        return Err(Error::new(
            at,
            format!("{WHAT} takes a struct with named fields"),
        ));
    };
    let ty = rest[pos + 2..].to_vec();
    if !colon.is_punct(':') || ty.is_empty() {
        return Err(Error::new(
            *span,
            format!("{WHAT} takes a struct with named fields"),
        ));
    }
    let mut default = false;
    for e in entries(&attrs, "serde") {
        match e.as_slice() {
            [t] if t.is_ident("default") => default = true,
            _ => return Err(unread(&e, "serde")),
        }
    }
    if default && type_head(&ty) != Some("Option") {
        return Err(Error::new(
            *span,
            format!("{WHAT} reads #[serde(default)] only on an Option field"),
        ));
    }
    let mut rules = Vec::new();
    for e in entries(&attrs, "schema") {
        rules.extend(rule(&e)?);
    }
    Ok(Field {
        name: ident.strip_prefix("r#").unwrap_or(ident).to_string(),
        doc: doc_text(&attrs, "doc comment")?.unwrap_or_default(),
        ty,
        default,
        rules,
    })
}

/// Reads one `length(min = .., max = ..)` or `range(min = .., max = ..)`
/// entry into its rules: length sets string and array bounds, range
/// number bounds. Refuses any other key or bound.
fn rule(entry: &[Tok]) -> Result<Vec<Rule>, Error> {
    let [Tok::Ident(kind, _), Tok::Group(Delim::Paren, inner, _)] = entry else {
        return Err(unread(entry, "schema"));
    };
    let keys: &[(&str, &'static str, &'static str)] = match kind.as_str() {
        "length" => &[
            ("min", "string", "minLength"),
            ("max", "string", "maxLength"),
            ("min", "array", "minItems"),
            ("max", "array", "maxItems"),
        ],
        "range" => &[("min", "number", "minimum"), ("max", "number", "maximum")],
        _ => return Err(unread(entry, "schema")),
    };
    let args = parse_args(inner, WHAT)?;
    if let Some(bad) = args.iter().find(|a| a.key != "min" && a.key != "max") {
        return Err(Error::new(
            bad.key_span,
            format!("{WHAT} key `{kind}` takes min and max"),
        ));
    }
    let mut rules = Vec::new();
    for (bound, ty, key) in keys {
        if let Some(arg) = args.iter().find(|a| a.key == *bound) {
            rules.push((*ty, *key, arg.value.clone()));
        }
    }
    assert!(rules.len() <= keys.len());
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lex::lex;

    fn parse(src: &str) -> Result<SchemaStruct, Error> {
        parse_schema(&lex(src))
    }

    #[test]
    fn reads_fields_docs_and_attributes() {
        let s = parse(
            "/// Search args.\n#[serde(deny_unknown_fields)]\n#[schema(crate = \"crate\")]\n\
             pub struct A {\n/// What.\n#[schema(length(min = 1))]\npub query: String,\n\
             #[serde(default)]\n#[schema(range(min = 1, max = 20))]\nlimit: Option<u8>,\n\
             r#type: HashMap<String, bool>,\n}",
        )
        .unwrap();
        assert_eq!(s.doc, "Search args.");
        assert!(s.deny_unknown_fields);
        assert_eq!(s.path, "crate");
        let names: Vec<&str> = s.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["query", "limit", "type"]);
        assert_eq!(s.fields[0].doc, "What.");
        assert_eq!(s.fields[0].rules.len(), 2);
        assert!(s.fields[1].default);
        assert_eq!(s.fields[1].rules.len(), 2);
        assert_eq!(s.fields[2].ty.len(), 6);
    }

    #[test]
    fn refuses_what_it_does_not_read() {
        let message = |src: &str| parse(src).unwrap_err().message;
        assert_eq!(
            message("enum E { A }"),
            "#[derive(JsonSchema)] takes a struct with named fields"
        );
        assert_eq!(
            message("struct T(u8);"),
            "#[derive(JsonSchema)] takes a struct with named fields"
        );
        assert_eq!(
            message("struct G<T> { t: T }"),
            "#[derive(JsonSchema)] does not take generics yet"
        );
        assert_eq!(
            message("#[serde(rename_all = \"camelCase\")] struct S { a: u8 }"),
            "#[derive(JsonSchema)] does not read #[serde(rename_all)] yet"
        );
        assert_eq!(
            message("struct S { #[serde(default)] a: u8 }"),
            "#[derive(JsonSchema)] reads #[serde(default)] only on an Option field"
        );
        assert_eq!(
            message("struct S { #[schema(pattern = \"x\")] a: String }"),
            "#[derive(JsonSchema)] does not read #[schema(pattern)] yet"
        );
    }

    #[test]
    fn empty_struct_has_no_fields() {
        let s = parse("struct S {}").unwrap();
        assert!(s.fields.is_empty() && !s.deny_unknown_fields);
        assert_eq!(s.path, DEFAULT_PATH);
        assert_eq!(expand_schema(&s).len(), 3);
    }
}
