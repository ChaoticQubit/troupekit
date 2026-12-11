use crate::args::{Arg, parse_args, split_top_level};
use crate::doc::doc_text;
use crate::item::{Attr, parse_fn};
use crate::lit::quote_str;
use crate::tokens::{Delim, Error, Piece, SpanId, Tok};
use crate::tool::crate_path;

const WHAT: &str = "#[agent]";
const KEYS: [&str; 36] = [
    "model",
    "tools",
    "evals",
    "limits",
    "checkpoints",
    "max_turns",
    "max_tokens",
    "retries",
    "role",
    "goal",
    "display_name",
    "instructions",
    "laws",
    "auto_laws",
    "memory",
    "knowledge",
    "model_client",
    "transport",
    "events",
    "agents",
    "delegates",
    "handoffs",
    "manages",
    "members",
    "team",
    "name",
    "crate",
    "trace",
    "trace_content",
    "local",
    "download",
    "route",
    "private",
    "tier",
    "record",
    "cache",
];
const TRACE_MESSAGE: &str = "trace = takes all or a list like [Tools, Laws]";
const DEFAULT_CRATE: &str = "::troupekit";

/// One builder call the `#[agent]` expansion makes: the method name, the
/// original value tokens passed to it, re-emitted with their spans, and
/// the shape they take. Calls run in attribute order, after `new` and
/// `instructions`.
#[derive(Clone, Debug)]
pub struct Call {
    pub method: &'static str,
    pub value: Vec<Piece>,
    pub shape: Shape,
}

/// How a call passes its value: `Plain` as written, `Invoke` as the call
/// `path()`, `InvokeList` as the one-element array `[path()]`.
/// `Members(mode)` as `[path()]` followed by the `TeamMode` variant.
/// `Cache(mode)` as the `CacheMode` variant, with no value tokens.
/// `agents`, `delegates`, `handoffs`, `manages` and `members` name fns
/// that return an Agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Plain,
    Invoke,
    InvokeList,
    Members(&'static str),
    Cache(&'static str),
}

const TEAM_MODES: [(&str, &str); 5] = [
    ("route", "Route"),
    ("coordinate", "Coordinate"),
    ("collaborate", "Collaborate"),
    ("broadcast", "Broadcast"),
    ("tasks", "Tasks"),
];
const TEAM_MESSAGE: &str = "team = takes one of route, coordinate, collaborate, broadcast, tasks";

const CACHE_MODES: [(&str, &str); 4] = [
    ("off", "Off"),
    ("local", "Local"),
    ("provider", "Provider"),
    ("both", "Both"),
];
const CACHE_MESSAGE: &str = "cache = takes one of \"off\", \"local\", \"provider\", \"both\"";

/// A validated `#[agent]` fn, ready for code generation.
/// `name` is the persona name, `instructions` the doc comment unless an
/// `instructions` key replaces it. `calls` holds every other key.
#[derive(Clone, Debug)]
pub struct AgentFn {
    pub attrs: Vec<Attr>,
    pub vis: Vec<SpanId>,
    pub ident_span: SpanId,
    pub fn_name: String,
    pub name: String,
    pub instructions: Option<String>,
    pub calls: Vec<Call>,
    pub krate: String,
}

/// Parses `#[agent(attr)]` on `item` into an `AgentFn`.
/// The fn must be `fn name() {}`; every key is checked for its value
/// shape and every unsupported input fails with its documented message.
pub fn parse_agent(attr: &[Tok], item: &[Tok]) -> Result<AgentFn, Error> {
    let args = parse_args(attr, WHAT)?;
    for arg in &args {
        if !KEYS.contains(&arg.key.as_str()) {
            return Err(Error::new(
                arg.key_span,
                format!(
                    "unknown {WHAT} key `{}`; known keys: {}",
                    arg.key,
                    KEYS.join(", ")
                ),
            ));
        }
    }
    let f = parse_fn(item, WHAT)?;
    if let Some((word, span)) = f.quals.first() {
        let message = if word == "async" {
            format!("{WHAT} fn cannot be async")
        } else {
            format!("{WHAT} fn cannot be const, unsafe or extern")
        };
        return Err(Error::new(*span, message));
    }
    if let Some(span) = f.generics.or(f.where_span) {
        return Err(Error::new(span, format!("{WHAT} fn cannot be generic")));
    }
    let extra = f
        .params
        .first()
        .or(f.ret.first())
        .map(Tok::span)
        .or_else(|| (!f.body.is_empty()).then_some(f.body_span));
    if let Some(span) = extra {
        return Err(Error::new(
            span,
            format!(
                "{WHAT} fn must take no arguments, return nothing and have an empty body {{}}; configure it with attribute keys or use Agent::new"
            ),
        ));
    }
    let ident = f.ident.strip_prefix("r#").unwrap_or(&f.ident);
    let valid_ident = ident
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && ident
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    let mut name = ident.replace('_', "-");
    let mut instructions = None;
    let mut krate = DEFAULT_CRATE.to_string();
    let mut name_set = false;
    let mut calls = Vec::new();
    let mut trace_at = None;
    let mut team: Option<(&'static str, SpanId)> = None;
    for arg in &args {
        let spans = || orig(&arg.value);
        match arg.key.as_str() {
            "name" => {
                name = arg.string(WHAT)?;
                name_set = true;
            }
            "crate" => krate = crate_path(arg, WHAT)?,
            "instructions" => instructions = Some(arg.string(WHAT)?),
            "model" | "role" | "goal" | "display_name" => {
                arg.string(WHAT)?;
                calls.push(Call {
                    method: method(&arg.key),
                    value: spans(),
                    shape: Shape::Plain,
                });
            }
            "tools" => {
                for path in list(arg, "tools = takes a list like [add, math::mul]")? {
                    if !is_path(&path) {
                        return Err(Error::new(
                            path[0].span(),
                            "tools = takes a list like [add, math::mul]",
                        ));
                    }
                    calls.push(Call {
                        method: "tool",
                        value: orig(&path),
                        shape: Shape::Plain,
                    });
                }
            }
            "evals" => {
                let message = "evals = takes a list of string literals";
                for entry in list(arg, message)? {
                    if !matches!(entry.as_slice(), [Tok::Lit(l, _)] if l.starts_with('"') || l.starts_with('r'))
                    {
                        return Err(Error::new(entry[0].span(), message));
                    }
                    calls.push(Call {
                        method: "eval",
                        value: orig(&entry[..1]),
                        shape: Shape::Plain,
                    });
                }
            }
            "laws" => {
                let entries = match arg.value.as_slice() {
                    [Tok::Group(Delim::Bracket, ..)] => list(arg, "")?,
                    _ => vec![arg.value.clone()],
                };
                for entry in entries {
                    let one = Arg {
                        key: arg.key.clone(),
                        key_span: arg.key_span,
                        value: entry,
                    };
                    one.string(WHAT)?;
                    calls.push(Call {
                        method: "laws",
                        value: orig(&one.value),
                        shape: Shape::Plain,
                    });
                }
            }
            "auto_laws" => {
                if !matches!(arg.value.as_slice(), [t] if t.is_ident("true") || t.is_ident("false"))
                {
                    return Err(Error::new(
                        arg.value_span(),
                        "auto_laws = takes true or false",
                    ));
                }
                calls.push(Call {
                    method: "auto_laws",
                    value: spans(),
                    shape: Shape::Plain,
                });
            }
            "trace" => {
                trace_at = Some((calls.len(), arg));
                calls.push(Call {
                    method: "trace",
                    value: Vec::new(),
                    shape: Shape::Plain,
                });
            }
            "trace_content" | "private" | "download" => {
                if !is_bool(&arg.value) {
                    return Err(Error::new(
                        arg.value_span(),
                        format!("{} = takes true or false", arg.key),
                    ));
                }
                calls.push(Call {
                    method: method(&arg.key),
                    value: spans(),
                    shape: Shape::Plain,
                });
            }
            "record" => {
                let method = if is_string(&arg.value) {
                    "record_file"
                } else if is_bool(&arg.value) {
                    "record_enabled"
                } else {
                    return Err(Error::new(
                        arg.value_span(),
                        "record = takes true, false or a redaction file path",
                    ));
                };
                calls.push(Call {
                    method,
                    value: spans(),
                    shape: Shape::Plain,
                });
            }
            "route" => calls.push(Call {
                method: if is_string(&arg.value) {
                    "route_file"
                } else {
                    "route"
                },
                value: spans(),
                shape: Shape::Plain,
            }),
            "tier" => {
                arg.string(WHAT)?;
                calls.push(Call {
                    method: "tier",
                    value: spans(),
                    shape: Shape::Plain,
                });
            }
            "members" => {
                let message = "members = takes a list like [billing, tech]";
                let paths = list(arg, message)?;
                if paths.is_empty() {
                    return Err(Error::new(arg.value_span(), message));
                }
                for path in paths {
                    if !is_path(&path) {
                        return Err(Error::new(path[0].span(), message));
                    }
                    refuse_self(&path, ident, "members")?;
                    calls.push(Call {
                        method: "members",
                        value: orig(&path),
                        shape: Shape::Members("Coordinate"),
                    });
                }
            }
            "team" => team = Some((team_mode(arg)?, arg.key_span)),
            "cache" => calls.push(Call {
                method: "cache_mode",
                value: Vec::new(),
                shape: Shape::Cache(cache_mode(arg)?),
            }),
            "agents" | "delegates" | "handoffs" | "manages" => {
                let (method, shape) = match arg.key.as_str() {
                    "agents" => ("agent_tool", Shape::Invoke),
                    "delegates" => ("delegates", Shape::InvokeList),
                    "handoffs" => ("handoffs", Shape::InvokeList),
                    _ => ("manages", Shape::InvokeList),
                };
                calls.extend(agent_paths(arg, method, shape, ident)?);
            }
            _ => calls.push(Call {
                method: method(&arg.key),
                value: spans(),
                shape: Shape::Plain,
            }),
        }
    }
    if let Some((at, arg)) = trace_at {
        assert_eq!(calls[at].method, "trace", "the placeholder is in place");
        calls[at] = trace_call(arg, &krate)?;
    }
    set_team_mode(&mut calls, team)?;
    if !name_set && !valid_ident {
        return Err(Error::new(
            f.ident_span,
            "agent name must be lowercase ASCII letters, digits and _",
        ));
    }
    if instructions.is_none() {
        let attrs: Vec<Vec<Tok>> = f.attrs.iter().map(|a| a.inner.clone()).collect();
        instructions = doc_text(&attrs, "#[agent] instructions")?;
    }
    if instructions.is_none() {
        return Err(Error::new(
            f.ident_span,
            format!(
                "{WHAT} needs a /// doc comment or instructions = \"...\"; it becomes the instructions"
            ),
        ));
    }
    Ok(AgentFn {
        attrs: f.attrs,
        vis: f.vis,
        ident_span: f.ident_span,
        fn_name: ident.to_string(),
        name,
        instructions,
        calls,
        krate,
    })
}

/// Generates `vis fn name() -> Agent { Agent::new(..).instructions(..)... }`
/// for a parsed `#[agent]` fn. Attributes, doc comments included, stay
/// on the fn. Returns the pieces in output order.
pub fn expand_agent(a: &AgentFn) -> Vec<Piece> {
    let p = format!("{}::__private", a.krate);
    let mut out: Vec<Piece> = a
        .attrs
        .iter()
        .flat_map(|at| [Piece::Orig(at.hash), Piece::Orig(at.group)])
        .collect();
    out.extend(a.vis.iter().map(|s| Piece::Orig(*s)));
    out.push(Piece::Code("fn".into()));
    out.push(Piece::Orig(a.ident_span));
    out.push(Piece::Code(format!("() -> {p}::Agent")));
    let instructions = a
        .instructions
        .as_deref()
        .expect("parse_agent sets instructions");
    let mut body = vec![Piece::Code(format!(
        "static __TROUPEKIT_ID: u8 = 0;\
         let __troupekit_cycle = {p}::cycle_guard(concat!(module_path!(), \"::\", {}), &__TROUPEKIT_ID);\
         {p}::Agent::new({}).instructions({})",
        quote_str(&a.fn_name),
        quote_str(&a.name),
        quote_str(instructions)
    ))];
    for call in &a.calls {
        body.push(Piece::Code(format!(".{}", call.method)));
        if let Shape::Cache(mode) = call.shape {
            assert!(call.value.is_empty(), "a cache call carries only its mode");
            body.push(Piece::Group(
                Delim::Paren,
                vec![Piece::Code(format!("{p}::CacheMode::{mode}"))],
            ));
            continue;
        }
        let mut value: Vec<Piece> = call.value.clone();
        if call.shape != Shape::Plain {
            value.push(Piece::Code("()".into()));
        }
        if matches!(call.shape, Shape::InvokeList | Shape::Members(_)) {
            value = vec![Piece::Group(Delim::Bracket, value)];
        }
        if let Shape::Members(mode) = call.shape {
            value.push(Piece::Code(format!(", {p}::TeamMode::{mode}")));
        }
        body.push(Piece::Group(Delim::Paren, value));
    }
    out.push(Piece::Group(Delim::Brace, body));
    out
}

fn orig(toks: &[Tok]) -> Vec<Piece> {
    toks.iter().map(|t| Piece::Orig(t.span())).collect()
}

fn is_bool(toks: &[Tok]) -> bool {
    matches!(toks, [t] if t.is_ident("true") || t.is_ident("false"))
}

fn is_string(toks: &[Tok]) -> bool {
    matches!(toks, [Tok::Lit(l, _)] if l.starts_with('"') || l.starts_with('r'))
}

fn trace_call(arg: &Arg, krate: &str) -> Result<Call, Error> {
    if matches!(arg.value.as_slice(), [t] if t.is_ident("all")) {
        return Ok(Call {
            method: "tracing",
            value: vec![Piece::Code("true".into())],
            shape: Shape::Plain,
        });
    }
    let mut inner = Vec::new();
    for (i, entry) in list(arg, TRACE_MESSAGE)?.iter().enumerate() {
        if !is_path(entry) {
            return Err(Error::new(entry[0].span(), TRACE_MESSAGE));
        }
        if i > 0 {
            inner.push(Piece::Code(",".into()));
        }
        if entry.len() == 1 {
            inner.push(Piece::Code(format!("{krate}::__private::trace::Trace::")));
        }
        inner.extend(orig(entry));
    }
    assert!(inner.iter().all(|p| !matches!(p, Piece::Group(..))));
    Ok(Call {
        method: "trace",
        value: vec![Piece::Group(Delim::Bracket, inner)],
        shape: Shape::Plain,
    })
}

/// Parses an `agents`, `delegates`, `handoffs` or `manages` list of fn
/// paths into one `method` call per path, in list order. Returns an error
/// on a value that is not a list of paths, or on an empty list other than
/// `agents`.
fn agent_paths(
    arg: &Arg,
    method: &'static str,
    shape: Shape,
    own: &str,
) -> Result<Vec<Call>, Error> {
    let message = format!(
        "{} = takes a list like [researcher, team::checker]",
        arg.key
    );
    let paths = list(arg, &message)?;
    if paths.is_empty() && arg.key != "agents" {
        return Err(Error::new(arg.value_span(), message));
    }
    let mut calls = Vec::with_capacity(paths.len());
    for path in paths {
        if !is_path(&path) {
            return Err(Error::new(path[0].span(), message));
        }
        refuse_self(&path, own, &arg.key)?;
        calls.push(Call {
            method,
            value: orig(&path),
            shape,
        });
    }
    assert!(
        calls
            .iter()
            .all(|c| !c.value.is_empty() && c.shape != Shape::Plain)
    );
    Ok(calls)
}

/// Reads the `team` value, a string literal naming one team mode, and
/// returns its `TeamMode` variant name. Returns the team error for any
/// other value.
fn team_mode(arg: &Arg) -> Result<&'static str, Error> {
    let fail = || Error::new(arg.value_span(), TEAM_MESSAGE);
    let text = arg.string("team").map_err(|_| fail())?;
    let Some((_, variant)) = TEAM_MODES.iter().find(|(name, _)| *name == text) else {
        return Err(fail());
    };
    assert!(
        variant
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
    );
    Ok(variant)
}

/// Reads the `cache` value, a string literal naming one cache mode, and
/// returns its `CacheMode` variant name. Returns the cache error, which
/// names all four modes, for any other value.
fn cache_mode(arg: &Arg) -> Result<&'static str, Error> {
    let fail = || Error::new(arg.value_span(), CACHE_MESSAGE);
    let text = arg.string("cache").map_err(|_| fail())?;
    let Some((_, variant)) = CACHE_MODES.iter().find(|(name, _)| *name == text) else {
        return Err(fail());
    };
    assert!(
        variant
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
    );
    Ok(variant)
}

/// Gives every `members` call the mode of the `team` key, or keeps the
/// default `Coordinate`. Returns an error for `team` without `members`.
/// Calls of other keys are left as they are.
fn set_team_mode(calls: &mut [Call], team: Option<(&'static str, SpanId)>) -> Result<(), Error> {
    let has_members = calls.iter().any(|c| matches!(c.shape, Shape::Members(_)));
    let Some((mode, span)) = team else {
        return Ok(());
    };
    if !has_members {
        return Err(Error::new(
            span,
            format!("{WHAT} key `team` needs members = [..]"),
        ));
    }
    for call in calls
        .iter_mut()
        .filter(|c| matches!(c.shape, Shape::Members(_)))
    {
        call.shape = Shape::Members(mode);
    }
    assert!(calls.iter().any(|c| c.shape == Shape::Members(mode)));
    Ok(())
}

fn method(key: &str) -> &'static str {
    KEYS.iter()
        .copied()
        .find(|k| *k == key)
        .expect("keys are checked before methods are named")
}

fn list(arg: &Arg, message: &str) -> Result<Vec<Vec<Tok>>, Error> {
    let message = if message.is_empty() {
        format!("{WHAT} key `{}` takes a string literal", arg.key)
    } else {
        message.to_string()
    };
    match arg.value.as_slice() {
        [Tok::Group(Delim::Bracket, inner, _)] => Ok(split_top_level(inner)
            .into_iter()
            .filter(|e| !e.is_empty())
            .collect()),
        _ => Err(Error::new(arg.value_span(), message)),
    }
}

/// Returns an error when `path` provably names the fn `own` itself, which
/// only `Self::own` does. A bare `own` or `self::own` may be a module-level
/// fn beside an associated one, so those and cycles through other fns are
/// left to the guard in the expanded fn at run time.
fn refuse_self(path: &[Tok], own: &str, key: &str) -> Result<(), Error> {
    let idents: Vec<&str> = path
        .iter()
        .filter_map(|t| match t {
            Tok::Ident(s, _) => Some(s.strip_prefix("r#").unwrap_or(s)),
            _ => None,
        })
        .collect();
    if matches!(idents.as_slice(), ["Self", one] if *one == own) {
        return Err(Error::new(
            path[0].span(),
            format!("an agent cannot list itself in {key}"),
        ));
    }
    Ok(())
}

fn is_path(toks: &[Tok]) -> bool {
    let mut expect_ident = true;
    let mut i = 0usize;
    if toks.first().is_some_and(|t| t.is_punct(':')) {
        expect_ident = false;
    }
    while i < toks.len() {
        if expect_ident {
            if !matches!(toks[i], Tok::Ident(..)) {
                return false;
            }
            i += 1;
        } else {
            if !(toks[i].is_punct(':') && toks.get(i + 1).is_some_and(|t| t.is_punct(':'))) {
                return false;
            }
            i += 2;
        }
        expect_ident = !expect_ident;
    }
    !toks.is_empty() && !expect_ident
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lex::lex;

    const DOC: &str = "/// Adds numbers.\n";

    fn parse(attr: &str, item: &str) -> Result<AgentFn, Error> {
        parse_agent(&lex(attr), &lex(item))
    }

    fn methods(a: &AgentFn) -> Vec<&'static str> {
        a.calls.iter().map(|c| c.method).collect()
    }

    #[test]
    fn client_transport_and_events_keys_become_builder_calls() {
        let a = parse(
            "model = \"m/x\", model_client = host(), transport = http(1), events = sink()",
            &format!("{DOC}fn calc() {{}}"),
        )
        .unwrap();
        assert_eq!(
            methods(&a),
            ["model", "model_client", "transport", "events"]
        );
        assert_eq!(a.calls[2].value.len(), 2);
    }

    #[test]
    fn memory_and_knowledge_keys_become_builder_calls() {
        let a = parse(
            "model = \"m/x\", memory = mem(1), knowledge = \"docs\"",
            &format!("{DOC}fn calc() {{}}"),
        )
        .unwrap();
        assert_eq!(methods(&a), ["model", "memory", "knowledge"]);
        assert_eq!(a.calls[1].value.len(), 2);
    }

    fn rejects(attr: &str, item: &str, message: &str) -> Error {
        let err = parse(attr, item).unwrap_err();
        assert_eq!(err.message, message, "{attr} {item}");
        err
    }

    #[test]
    fn parses_every_key() {
        let attr = "model = \"openai/gpt-6-luna\", tools = [add], evals = [\"min_items(x, 1)\"], \
            limits = Limits::default(), checkpoints = Storage::memory(), max_turns = 4, \
            max_tokens = 100, retries = 1, role = \"R\", goal = \"G\", display_name = \"D\", \
            instructions = \"I\", laws = [\"a.bend\", \"b.bend\"], auto_laws = false, \
            name = \"adder\", crate = \"::kit\", trace = all, trace_content = true, \
            local = \"qwen\", download = true, route = \"route.toml\", private = true, \
            tier = \"small\",";
        let a = parse(attr, "fn calc() {}").unwrap();
        assert_eq!(a.name, "adder");
        assert_eq!(a.instructions.as_deref(), Some("I"));
        assert_eq!(a.krate, "::kit");
        assert_eq!(
            methods(&a),
            [
                "model",
                "tool",
                "eval",
                "limits",
                "checkpoints",
                "max_turns",
                "max_tokens",
                "retries",
                "role",
                "goal",
                "display_name",
                "laws",
                "laws",
                "auto_laws",
                "tracing",
                "trace_content",
                "local",
                "download",
                "route_file",
                "private",
                "tier"
            ]
        );
        assert_eq!(a.calls[3].value.len(), 5);
    }

    #[test]
    fn agents_and_delegates_call_each_path() {
        let a = parse(
            "agents = [researcher, team::checker], delegates = [writer, ::x::editor]",
            &format!("{DOC}fn lead() {{}}"),
        )
        .unwrap();
        assert_eq!(
            methods(&a),
            ["agent_tool", "agent_tool", "delegates", "delegates"]
        );
        let shapes: Vec<Shape> = a.calls.iter().map(|c| c.shape).collect();
        assert_eq!(
            shapes,
            [
                Shape::Invoke,
                Shape::Invoke,
                Shape::InvokeList,
                Shape::InvokeList
            ]
        );
        let lens: Vec<usize> = a.calls.iter().map(|c| c.value.len()).collect();
        assert_eq!(lens, [1, 4, 1, 6]);
        let item = lex(&format!("{DOC}fn lead() {{}}"));
        let a = parse_agent(&lex("agents = [researcher], delegates = [writer]"), &item).unwrap();
        let pieces = expand_agent(&a);
        let Some(Piece::Group(Delim::Brace, body)) = pieces.last() else {
            panic!("the body is the last piece");
        };
        let invoke = |p: &Piece| match p {
            Piece::Group(Delim::Paren, inner) => {
                matches!(inner.as_slice(), [Piece::Orig(_), Piece::Code(c)] if c == "()")
            }
            _ => false,
        };
        assert!(matches!(&body[1], Piece::Code(c) if c == ".agent_tool"));
        assert!(invoke(&body[2]));
        assert!(matches!(&body[3], Piece::Code(c) if c == ".delegates"));
        let Piece::Group(Delim::Paren, outer) = &body[4] else {
            panic!("delegates takes one argument");
        };
        let [Piece::Group(Delim::Bracket, list)] = outer.as_slice() else {
            panic!("delegates takes an array");
        };
        assert!(invoke(&Piece::Group(Delim::Paren, list.clone())));
    }

    #[test]
    fn handoffs_call_once_with_every_path() {
        let item = format!("{DOC}fn desk() {{}}");
        let a = parse_agent(&lex("handoffs = [billing, ::x::tech]"), &lex(&item)).unwrap();
        assert_eq!(methods(&a), ["handoffs", "handoffs"]);
        assert!(a.calls.iter().all(|c| c.shape == Shape::InvokeList));
        assert_eq!(a.calls[1].value.len(), 6);
        let message = "handoffs = takes a list like [researcher, team::checker]";
        rejects("handoffs = []", &item, message);
        rejects("handoffs = billing", &item, message);
    }

    #[test]
    fn manages_calls_once_with_every_path() {
        let item = lex(&format!("{DOC}fn boss() {{}}"));
        let a = parse_agent(&lex("manages = [researcher, ::x::editor]"), &item).unwrap();
        assert_eq!(methods(&a), ["manages", "manages"]);
        assert!(a.calls.iter().all(|c| c.shape == Shape::InvokeList));
        let message = "manages = takes a list like [researcher, team::checker]";
        rejects("manages = []", &format!("{DOC}fn boss() {{}}"), message);
        rejects("manages = boss", &format!("{DOC}fn boss() {{}}"), message);
    }

    #[test]
    fn cache_takes_one_of_four_modes_through_the_crate_path() {
        let item = format!("{DOC}fn desk() {{}}");
        for (name, variant) in CACHE_MODES {
            let a = parse(&format!("cache = \"{name}\", crate = \"::kit\""), &item).unwrap();
            assert_eq!(methods(&a), ["cache_mode"]);
            assert_eq!(a.calls[0].shape, Shape::Cache(variant));
            let pieces = expand_agent(&a);
            let Some(Piece::Group(Delim::Brace, body)) = pieces.last() else {
                panic!("the body is the last piece");
            };
            let Piece::Group(Delim::Paren, args) = &body[2] else {
                panic!("cache_mode takes its mode");
            };
            let want = format!("::kit::__private::CacheMode::{variant}");
            assert!(
                matches!(args.as_slice(), [Piece::Code(c)] if *c == want),
                "{args:?}"
            );
        }
        let message = "cache = takes one of \"off\", \"local\", \"provider\", \"both\"";
        rejects("cache = \"sometimes\"", &item, message);
        rejects("cache = off", &item, message);
        rejects("cache = \"Off\"", &item, message);
    }

    #[test]
    fn members_take_the_team_mode() {
        let item = format!("{DOC}fn desk() {{}}");
        let a = parse("members = [billing, ::x::tech], team = \"route\"", &item).unwrap();
        assert_eq!(methods(&a), ["members", "members"]);
        assert!(a.calls.iter().all(|c| c.shape == Shape::Members("Route")));
        let a = parse("team = \"broadcast\", members = [billing]", &item).unwrap();
        assert_eq!(a.calls[0].shape, Shape::Members("Broadcast"));
        let a = parse("members = [billing]", &item).unwrap();
        assert_eq!(a.calls[0].shape, Shape::Members("Coordinate"));
        let pieces = expand_agent(&a);
        let Some(Piece::Group(Delim::Brace, body)) = pieces.last() else {
            panic!("the body is the last piece");
        };
        let Piece::Group(Delim::Paren, args) = &body[2] else {
            panic!("members takes arguments");
        };
        assert!(matches!(&args[0], Piece::Group(Delim::Bracket, _)));
        assert!(
            matches!(&args[1], Piece::Code(c) if c == ", ::troupekit::__private::TeamMode::Coordinate")
        );
        let mode = "team = takes one of route, coordinate, collaborate, broadcast, tasks";
        rejects("members = [a], team = \"solo\"", &item, mode);
        rejects("members = [a], team = route", &item, mode);
        let raw = parse("members = [a], team = r\"route\"", &item).unwrap();
        assert_eq!(raw.calls[0].shape, Shape::Members("Route"));
        let escaped = parse("members = [a], team = \"rou\\u{74}e\"", &item).unwrap();
        assert_eq!(escaped.calls[0].shape, Shape::Members("Route"));
        rejects("members = [a], team = 5", &item, mode);
        rejects(
            "team = \"route\"",
            &item,
            "#[agent] key `team` needs members = [..]",
        );
        let list = "members = takes a list like [billing, tech]";
        rejects("members = billing", &item, list);
        rejects("members = []", &item, list);
        rejects("members = [\"billing\"]", &item, list);
    }

    #[test]
    fn agents_and_delegates_take_paths() {
        let item = format!("{DOC}fn lead() {{}}");
        let agents = "agents = takes a list like [researcher, team::checker]";
        let delegates = "delegates = takes a list like [researcher, team::checker]";
        rejects("agents = researcher", &item, agents);
        rejects("agents = [researcher()]", &item, agents);
        rejects("delegates = writer", &item, delegates);
        rejects("delegates = [\"writer\"]", &item, delegates);
        rejects("delegates = []", &item, delegates);
        assert!(parse("agents = []", &item).unwrap().calls.is_empty());
    }

    #[test]
    fn tools_list_keeps_paths() {
        let a = parse(
            "tools = [add, math::mul, ::ext::div,]",
            &format!("{DOC}fn calc() {{}}"),
        )
        .unwrap();
        let lens: Vec<usize> = a.calls.iter().map(|c| c.value.len()).collect();
        assert_eq!(lens, [1, 4, 6]);
        rejects(
            "tools = add",
            &format!("{DOC}fn calc() {{}}"),
            "tools = takes a list like [add, math::mul]",
        );
        rejects(
            "tools = [add()]",
            &format!("{DOC}fn calc() {{}}"),
            "tools = takes a list like [add, math::mul]",
        );
        rejects(
            "tools = [\"add\"]",
            &format!("{DOC}fn calc() {{}}"),
            "tools = takes a list like [add, math::mul]",
        );
    }

    #[test]
    fn evals_must_be_string_literals() {
        let a = parse(
            "evals = [\"a(1)\", r\"b(2)\"]",
            &format!("{DOC}fn calc() {{}}"),
        )
        .unwrap();
        assert_eq!(methods(&a), ["eval", "eval"]);
        rejects(
            "evals = [a]",
            &format!("{DOC}fn calc() {{}}"),
            "evals = takes a list of string literals",
        );
        rejects(
            "evals = \"a\"",
            &format!("{DOC}fn calc() {{}}"),
            "evals = takes a list of string literals",
        );
    }

    #[test]
    fn fn_name_maps_underscore_to_dash() {
        let a = parse("", &format!("{DOC}pub fn web_researcher_2() {{}}")).unwrap();
        assert_eq!(a.name, "web-researcher-2");
        assert_eq!(a.instructions.as_deref(), Some("Adds numbers."));
        assert_eq!(a.krate, "::troupekit");
    }

    #[test]
    fn expansion_builds_on_agent_new() {
        let item = lex(&format!("{DOC}pub fn calc() {{}}"));
        let attr = lex("model = \"m/x\", tools = [add]");
        let a = parse_agent(&attr, &item).unwrap();
        let pieces = expand_agent(&a);
        let code: Vec<String> = pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Code(s) => Some(s.clone()),
                Piece::Group(_, inner) => Some(
                    inner
                        .iter()
                        .filter_map(|q| match q {
                            Piece::Code(s) => Some(s.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(""),
                ),
                Piece::Orig(_) => None,
            })
            .collect();
        assert_eq!(code[0], "fn");
        assert_eq!(code[1], "() -> ::troupekit::__private::Agent");
        assert_eq!(
            code[2],
            "static __TROUPEKIT_ID: u8 = 0;let __troupekit_cycle = ::troupekit::__private::cycle_guard(concat!(module_path!(), \"::\", \"calc\"), &__TROUPEKIT_ID);::troupekit::__private::Agent::new(\"calc\").instructions(\"Adds numbers.\").model.tool"
        );
    }

    #[test]
    fn rejects_an_agent_listing_itself() {
        let item = format!("{DOC}fn lead() {{}}");
        for key in ["agents", "delegates", "handoffs", "manages", "members"] {
            let expected = format!("an agent cannot list itself in {key}");
            rejects(&format!("{key} = [Self::lead]"), &item, &expected);
            rejects(&format!("{key} = [other, Self::lead]"), &item, &expected);
        }
        for list in ["lead", "self::lead", "other::lead", "Other::lead"] {
            assert!(parse(&format!("delegates = [{list}]"), &item).is_ok());
        }
    }

    #[test]
    fn rejects_non_fn() {
        rejects("", "struct S;", "#[agent] goes on a fn");
    }

    #[test]
    fn rejects_arguments_return_and_body() {
        let message = "#[agent] fn must take no arguments, return nothing and have an empty body {}; configure it with attribute keys or use Agent::new";
        let item = lex(&format!("{DOC}fn calc(a: i64) {{}}"));
        let err = parse_agent(&[], &item).unwrap_err();
        assert_eq!(err.message, message);
        rejects("", &format!("{DOC}fn calc() -> Agent {{}}"), message);
        rejects("", &format!("{DOC}fn calc() {{ todo!() }}"), message);
    }

    #[test]
    fn rejects_async() {
        rejects(
            "",
            &format!("{DOC}async fn calc() {{}}"),
            "#[agent] fn cannot be async",
        );
    }

    #[test]
    fn rejects_generic() {
        rejects(
            "",
            &format!("{DOC}fn calc<T>() {{}}"),
            "#[agent] fn cannot be generic",
        );
        rejects(
            "",
            &format!("{DOC}fn calc() where u8: Copy {{}}"),
            "#[agent] fn cannot be generic",
        );
    }

    #[test]
    fn rejects_missing_doc() {
        let item = lex("fn calc() {}");
        let err = parse_agent(&[], &item).unwrap_err();
        assert_eq!(
            err.message,
            "#[agent] needs a /// doc comment or instructions = \"...\"; it becomes the instructions"
        );
        assert_eq!(err.span, item[1].span());
    }

    #[test]
    fn rejects_bad_name() {
        let item = lex(&format!("{DOC}fn Calc() {{}}"));
        let err = parse_agent(&[], &item).unwrap_err();
        assert_eq!(
            err.message,
            "agent name must be lowercase ASCII letters, digits and _"
        );
        assert_eq!(err.span, item[3].span());
        rejects(
            "",
            &format!("{DOC}fn _calc() {{}}"),
            "agent name must be lowercase ASCII letters, digits and _",
        );
        assert!(parse("name = \"calc\"", &format!("{DOC}fn Calc() {{}}")).is_ok());
    }

    #[test]
    fn rejects_unknown_key() {
        rejects(
            "x = 1",
            &format!("{DOC}fn calc() {{}}"),
            "unknown #[agent] key `x`; known keys: model, tools, evals, limits, checkpoints, max_turns, max_tokens, retries, role, goal, display_name, instructions, laws, auto_laws, memory, knowledge, model_client, transport, events, agents, delegates, handoffs, manages, members, team, name, crate, trace, trace_content, local, download, route, private, tier, record, cache",
        );
    }

    #[test]
    fn rejects_duplicate_key() {
        rejects(
            "model = \"a/b\", model = \"a/c\"",
            &format!("{DOC}fn calc() {{}}"),
            "#[agent] key `model` is set twice",
        );
    }

    #[test]
    fn rejects_non_string_value() {
        rejects(
            "model = gpt",
            &format!("{DOC}fn calc() {{}}"),
            "#[agent] key `model` takes a string literal",
        );
        rejects(
            "laws = [rules]",
            &format!("{DOC}fn calc() {{}}"),
            "#[agent] key `laws` takes a string literal",
        );
    }

    fn code_of(pieces: &[Piece]) -> String {
        pieces
            .iter()
            .map(|p| match p {
                Piece::Code(s) => s.clone(),
                Piece::Orig(_) => "#".into(),
                Piece::Group(_, inner) => format!("[{}]", code_of(inner)),
            })
            .collect()
    }

    #[test]
    fn trace_all_and_list_become_builder_calls() {
        let item = format!("{DOC}fn calc() {{}}");
        let all = parse("trace = all", &item).unwrap();
        assert_eq!(methods(&all), ["tracing"]);
        assert_eq!(code_of(&all.calls[0].value), "true");
        let list = parse(
            "trace = [Tools, Trace::Laws, ::x::Trace::Agents], crate = \"::kit\"",
            &item,
        )
        .unwrap();
        assert_eq!(methods(&list), ["trace"]);
        assert_eq!(
            code_of(&list.calls[0].value),
            "[::kit::__private::trace::Trace::#,####,#########]"
        );
        let empty = parse("trace = []", &item).unwrap();
        assert_eq!(code_of(&empty.calls[0].value), "[]");
        for bad in [
            "trace = true",
            "trace = \"all\"",
            "trace = [1]",
            "trace = none",
        ] {
            rejects(bad, &item, TRACE_MESSAGE);
        }
    }

    #[test]
    fn local_and_route_accept_literal_or_expression() {
        let item = format!("{DOC}fn calc() {{}}");
        let a = parse(
            "local = \"qwen\", route = \"route.toml\", tier = \"small\"",
            &item,
        )
        .unwrap();
        assert_eq!(methods(&a), ["local", "route_file", "tier"]);
        let b = parse("local = my_model(), route = office_policy()", &item).unwrap();
        assert_eq!(methods(&b), ["local", "route"]);
        assert_eq!(b.calls[0].value.len(), 2);
        rejects(
            "tier = small",
            &item,
            "#[agent] key `tier` takes a string literal",
        );
        for key in ["private", "trace_content", "download"] {
            rejects(
                &format!("{key} = maybe"),
                &item,
                &format!("{key} = takes true or false"),
            );
        }
        let flags = parse("private = false, download = false", &item).unwrap();
        assert_eq!(methods(&flags), ["private", "download"]);
    }

    #[test]
    fn record_takes_a_flag_or_a_redaction_file() {
        let item = format!("{DOC}fn calc() {{}}");
        let a = parse("record = true", &item).unwrap();
        assert_eq!(methods(&a), ["record_enabled"]);
        let b = parse("record = \"redact.toml\"", &item).unwrap();
        assert_eq!(methods(&b), ["record_file"]);
        rejects(
            "record = rules()",
            &item,
            "record = takes true, false or a redaction file path",
        );
    }

    #[test]
    fn rejects_bad_auto_laws() {
        rejects(
            "auto_laws = yes",
            &format!("{DOC}fn calc() {{}}"),
            "auto_laws = takes true or false",
        );
    }
}
