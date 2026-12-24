//! Persona files: parsing, validation, budgets and trace settings.

use crate::dsl::{Call, parse_call};
use crate::error::PersonaError;
use crate::schema::compile_output;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use troupekit_core::ids::RunId;
use troupekit_core::redact::{RedactConfig, Redactor};
use troupekit_providers::CacheMode;
use troupekit_providers::model::valid_model_id;
use troupekit_tools::valid_tool_name;
use troupekit_trace::{JsonlOptions, JsonlSink, LogLevel, TraceSpec, Tracer, default_trace_path};

/// Model calls a run may make when the persona sets no `max_turns`.
/// Counts every agent model call, the repair call included;
/// judge calls do not count.
pub const DEFAULT_MAX_TURNS: u32 = 8;

/// Output tokens one agent model call may use when the persona sets no
/// `max_tokens`. Also the output side of the worst-case budget estimate,
/// so a tight `call_usd` needs a smaller `max_tokens`.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

const MAX_TURNS_RANGE: std::ops::RangeInclusive<i64> = 2..=50;
const MAX_TOKENS_RANGE: std::ops::RangeInclusive<i64> = 1..=200_000;
const MAX_BUDGET_USD: f64 = 1_000_000.0;

/// Spend limits a persona sets for itself, in millionths of a US dollar.
///
/// Read from `budget = { call_usd = 0.05, run_usd = 0.5 }`, each dollar
/// amount from 0 to 1 000 000 and rounded to the nearest micro-dollar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Budget {
    /// The cap on one model call; `None` is no limit.
    pub call_usd_micros: Option<u64>,
    /// The cap on the whole run; `None` is no limit.
    pub run_usd_micros: Option<u64>,
}

/// A validated persona: who the agent is, which model and tools it uses,
/// its guardrails, evals, typed output schema, turn cap and budget.
///
/// # Examples
///
/// ```
/// use troupekit_agent::Persona;
///
/// let text = "name = 'helper'\ndisplay_name = 'Helper'\nrole = 'Greets.'\n\
///             goal = 'Say hello.'\ninstructions = 'Be brief.'\nmodel = 'openai/gpt-4o'\n\
///             budget = { run_usd = 0.5 }\n";
/// let persona = Persona::parse("helper.toml", text)?;
/// assert_eq!(persona.max_turns, 8);
/// assert_eq!(persona.budget.run_usd_micros, Some(500_000));
/// assert!(persona.system_prompt().starts_with("You are Helper. Greets."));
/// # Ok::<(), troupekit_agent::PersonaError>(())
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct Persona {
    /// The persona name, 1 to 64 of `[a-z0-9-]`;
    /// [`PersonaLoader::load`](crate::PersonaLoader::load) checks that it
    /// equals the file name.
    pub name: String,
    /// The name shown to people and in the system prompt.
    pub display_name: String,
    /// Who the agent is.
    pub role: String,
    /// What the agent works toward.
    pub goal: String,
    /// The instructions; empty until [`Persona::with_instructions`] when
    /// `instructions_file` is set.
    pub instructions: String,
    /// A relative path to read the instructions from, if set.
    pub instructions_file: Option<String>,
    /// Extra context for the system prompt.
    pub context: String,
    /// The model selector: `vendor/model` or a role alias.
    pub model: String,
    /// The tool names the agent may call.
    pub tools: Vec<String>,
    /// Rules added to the system prompt.
    pub guardrails: Vec<String>,
    /// The evals run on the final output.
    pub evals: Vec<Call>,
    /// The compiled JSON Schema of the typed output, if any.
    pub output: Option<Value>,
    /// The most agent model calls per run, 2 to 50; default
    /// [`DEFAULT_MAX_TURNS`].
    pub max_turns: u32,
    /// The most output tokens per model call, 1 to 200 000; default
    /// [`DEFAULT_MAX_TOKENS`].
    pub max_tokens: u32,
    /// The persona's own spend limits.
    pub budget: Budget,
    pub record: Option<RedactConfig>,
    pub cache: CacheSettings,
    pub source: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonaFile {
    name: String,
    display_name: String,
    role: String,
    goal: String,
    instructions: Option<String>,
    instructions_file: Option<String>,
    #[serde(default)]
    context: String,
    model: String,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    guardrails: Vec<String>,
    #[serde(default)]
    evals: Vec<String>,
    output: Option<toml::Table>,
    max_turns: Option<i64>,
    max_tokens: Option<i64>,
    budget: Option<BudgetFile>,
    trace: Option<toml::Value>,
    trace_content: Option<bool>,
    trace_file: Option<String>,
    record: Option<RecordFile>,
    cache: Option<CacheFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheFile {
    mode: Option<CacheMode>,
    ttl: Option<String>,
    #[serde(rename = "match")]
    matching: Option<toml::Value>,
}

/// How an agent uses caches: the mode (default `provider`), the local
/// cache's time to live in milliseconds (no default: without it the
/// local cache does nothing) and how a local entry must match.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct CacheSettings {
    pub mode: CacheMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "CacheMatch::is_exact")]
    pub matching: CacheMatch,
}

/// How a local cache entry must match a request: byte for byte, or by
/// meaning with a cosine score at or above the threshold.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMatch {
    #[default]
    Exact,
    Similar(f32),
}

impl CacheMatch {
    fn is_exact(&self) -> bool {
        *self == CacheMatch::Exact
    }
}

/// Parses a duration such as `90s`, `30m`, `2h` or `1d` to milliseconds.
/// Input: the text. Output: a positive count, or why it is not one.
pub fn duration_ms(text: &str) -> Result<u64, String> {
    let bad = || format!("`{text}` must be a whole number followed by s, m, h or d, above 0");
    let unit = text.chars().last().ok_or_else(bad)?;
    let number = &text[..text.len() - unit.len_utf8()];
    let unit_ms: u64 = match unit {
        's' => 1_000,
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        _ => return Err(bad()),
    };
    let n: u64 = number.parse().map_err(|_| bad())?;
    match n.checked_mul(unit_ms) {
        Some(ms) if ms > 0 && ms <= i64::MAX as u64 => Ok(ms),
        _ => Err(bad()),
    }
}

/// Reads a `match` value: `"exact"` or `{ similar = <0..1> }`.
/// Output: the setting, or why it is not one.
fn cache_match(value: &toml::Value) -> Result<CacheMatch, String> {
    let bad = || "must be \"exact\" or { similar = <0.0 to 1.0> }".to_string();
    match value {
        toml::Value::String(s) if s == "exact" => Ok(CacheMatch::Exact),
        toml::Value::Table(t) if t.len() == 1 => {
            let score = match t.get("similar") {
                Some(toml::Value::Float(f)) => *f,
                Some(toml::Value::Integer(i)) => *i as f64,
                _ => return Err(bad()),
            };
            if (0.0..=1.0).contains(&score) {
                Ok(CacheMatch::Similar(score as f32))
            } else {
                Err(format!("similar = {score} is outside 0.0 to 1.0"))
            }
        }
        _ => Err(bad()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordFile {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    redact: RedactConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetFile {
    call_usd: Option<f64>,
    run_usd: Option<f64>,
}

impl Persona {
    /// Parses and validates persona TOML `text` read from `file`.
    /// With `instructions_file` set, `instructions` stays empty until
    /// [`Persona::with_instructions`] fills it.
    ///
    /// # Errors
    ///
    /// Returns a [`PersonaError`] naming the file, the field and the first
    /// problem found.
    pub fn parse(file: &str, text: &str) -> Result<Persona, PersonaError> {
        let raw: PersonaFile = toml::from_str(text).map_err(|e| toml_error(file, text, &e))?;
        let err = |field: &str, msg: String| PersonaError::new(file, field, msg);
        if !valid_name(&raw.name) {
            return Err(err(
                "name",
                "must be 1 to 64 of [a-z0-9-], not starting with `-`".into(),
            ));
        }
        for (field, value) in [
            ("display_name", &raw.display_name),
            ("role", &raw.role),
            ("goal", &raw.goal),
        ] {
            if value.trim().is_empty() {
                return Err(err(field, "must not be blank".into()));
            }
        }
        let instructions = match (raw.instructions, &raw.instructions_file) {
            (Some(_), Some(_)) => {
                return Err(err(
                    "instructions",
                    "set instructions or instructions_file, not both".into(),
                ));
            }
            (None, None) => {
                return Err(err(
                    "instructions",
                    "set instructions or instructions_file".into(),
                ));
            }
            (Some(text), None) if text.trim().is_empty() => {
                return Err(err("instructions", "must not be blank".into()));
            }
            (Some(text), None) => text,
            (None, Some(path)) if !valid_relative_path(path) => {
                return Err(err(
                    "instructions_file",
                    format!("`{path}` must be a relative path of [A-Za-z0-9_./-] without `..`"),
                ));
            }
            (None, Some(_)) => String::new(),
        };
        if !valid_model(&raw.model) {
            return Err(err(
                "model",
                format!(
                    "`{}` must be vendor/model or a role alias of [a-z0-9_-]",
                    raw.model
                ),
            ));
        }
        for (i, tool) in raw.tools.iter().enumerate() {
            if !valid_tool_name(tool) {
                return Err(err(
                    &format!("tools[{i}]"),
                    format!("`{tool}` must be 1 to 64 of [A-Za-z0-9_-]"),
                ));
            }
            if raw.tools[..i].contains(tool) {
                return Err(err(&format!("tools[{i}]"), format!("`{tool}` repeats")));
            }
        }
        if let Some(i) = raw.guardrails.iter().position(|g| g.trim().is_empty()) {
            return Err(err(&format!("guardrails[{i}]"), "must not be blank".into()));
        }
        let mut evals = Vec::with_capacity(raw.evals.len());
        for (i, src) in raw.evals.iter().enumerate() {
            let call = parse_call(src).and_then(|c| check_judge(&c).map(|_| c));
            evals.push(call.map_err(|e| err(&format!("evals[{i}]"), e))?);
        }
        let output = raw
            .output
            .as_ref()
            .map(compile_output)
            .transpose()
            .map_err(|e| err("output", e))?;
        let max_turns = match raw.max_turns {
            None => DEFAULT_MAX_TURNS,
            Some(n) if MAX_TURNS_RANGE.contains(&n) => u32::try_from(n).expect("range fits in u32"),
            Some(n) => return Err(err("max_turns", format!("{n} is outside 2 to 50"))),
        };
        let max_tokens = match raw.max_tokens {
            None => DEFAULT_MAX_TOKENS,
            Some(n) if MAX_TOKENS_RANGE.contains(&n) => {
                u32::try_from(n).expect("range fits in u32")
            }
            Some(n) => return Err(err("max_tokens", format!("{n} is outside 1 to 200000"))),
        };
        let budget = match raw.budget {
            None => Budget::default(),
            Some(b) => Budget {
                call_usd_micros: usd_micros(b.call_usd).map_err(|e| err("budget.call_usd", e))?,
                run_usd_micros: usd_micros(b.run_usd).map_err(|e| err("budget.run_usd", e))?,
            },
        };
        trace_keys(
            raw.trace.as_ref(),
            raw.trace_content,
            raw.trace_file.as_deref(),
        )
        .map_err(|(field, msg)| err(field, msg))?;
        let record = match raw.record {
            Some(r) if r.enabled => {
                Redactor::new(&r.redact).map_err(|e| err("record.redact", e.to_string()))?;
                Some(r.redact)
            }
            _ => None,
        };
        let cache = match raw.cache {
            None => CacheSettings::default(),
            Some(c) => CacheSettings {
                mode: c.mode.unwrap_or_default(),
                ttl_ms: c
                    .ttl
                    .as_deref()
                    .map(duration_ms)
                    .transpose()
                    .map_err(|e| err("cache.ttl", e))?,
                matching: c
                    .matching
                    .as_ref()
                    .map(cache_match)
                    .transpose()
                    .map_err(|e| err("cache.match", e))?
                    .unwrap_or_default(),
            },
        };
        Ok(Persona {
            name: raw.name,
            display_name: raw.display_name,
            role: raw.role,
            goal: raw.goal,
            instructions,
            instructions_file: raw.instructions_file,
            context: raw.context,
            model: raw.model,
            tools: raw.tools,
            guardrails: raw.guardrails,
            evals,
            output,
            max_turns,
            max_tokens,
            budget,
            record,
            cache,
            source: file.to_string(),
        })
    }

    /// Fills `instructions` with `text` read from `instructions_file`.
    ///
    /// # Errors
    ///
    /// Returns a [`PersonaError`] naming `instructions_file` when the text
    /// is blank.
    pub fn with_instructions(mut self, text: String) -> Result<Persona, PersonaError> {
        if text.trim().is_empty() {
            return Err(PersonaError::new(
                &self.source,
                "instructions_file",
                "file is blank",
            ));
        }
        self.instructions = text;
        Ok(self)
    }

    /// Builds the system prompt in a fixed order: identity and role, goal,
    /// instructions, context, guardrail rules, then the output contract
    /// with the JSON Schema when the persona has typed output.
    ///
    /// # Panics
    ///
    /// Panics when the instructions are blank, as they are after
    /// [`Persona::parse`] of a file with `instructions_file` until
    /// [`Persona::with_instructions`] fills them.
    pub fn system_prompt(&self) -> String {
        assert!(
            !self.instructions.trim().is_empty(),
            "persona instructions are loaded before use"
        );
        let mut parts = vec![
            format!("You are {}. {}", self.display_name, self.role.trim()),
            format!("Goal: {}", self.goal.trim()),
            self.instructions.trim().to_string(),
        ];
        if !self.context.trim().is_empty() {
            parts.push(format!("Context:\n{}", self.context.trim()));
        }
        if !self.guardrails.is_empty() {
            let rules: Vec<String> = self
                .guardrails
                .iter()
                .map(|g| format!("- {}", g.trim()))
                .collect();
            parts.push(format!("Rules:\n{}", rules.join("\n")));
        }
        if let Some(schema) = &self.output {
            parts.push(format!(
                "Output: reply with only one JSON object that matches this JSON Schema:\n{schema}"
            ));
        }
        parts.join("\n\n")
    }
}

/// Returns the trace settings of persona TOML `text` read from `file`:
/// `None` without `trace` or with tracing off. Only the trace keys are
/// validated here; [`Persona::parse`] checks the whole file.
///
/// # Errors
///
/// Returns a [`PersonaError`] when the TOML does not parse into a persona
/// file or a trace key is invalid.
pub fn trace_spec(file: &str, text: &str) -> Result<Option<TraceSpec>, PersonaError> {
    let raw: PersonaFile = toml::from_str(text).map_err(|e| toml_error(file, text, &e))?;
    trace_keys(
        raw.trace.as_ref(),
        raw.trace_content,
        raw.trace_file.as_deref(),
    )
    .map_err(|(field, msg)| PersonaError::new(file, field, msg))
}

/// Validates the `trace`, `trace_content` and `trace_file` keys shared by
/// persona and workflow files, and returns the spec, or `None` when
/// tracing is off.
///
/// # Errors
///
/// Returns the bad key and the reason: `trace_content` or `trace_file`
/// without `trace`, a `trace` value of the wrong type or naming no
/// category, or a `trace_file` that is not a safe relative `.jsonl` path.
pub fn trace_keys(
    trace: Option<&toml::Value>,
    content: Option<bool>,
    file: Option<&str>,
) -> Result<Option<TraceSpec>, (&'static str, String)> {
    let Some(value) = trace else {
        if content.is_some() {
            return Err(("trace_content", "needs `trace`".into()));
        }
        if file.is_some() {
            return Err(("trace_file", "needs `trace`".into()));
        }
        return Ok(None);
    };
    let names: Vec<&str> = match value {
        toml::Value::Boolean(true) => vec!["all"],
        toml::Value::Boolean(false) => vec!["none"],
        toml::Value::String(name) => vec![name.as_str()],
        toml::Value::Array(list) => list
            .iter()
            .map(|v| {
                v.as_str()
                    .ok_or(("trace", "list items must be category names".to_string()))
            })
            .collect::<Result<_, _>>()?,
        _ => {
            return Err((
                "trace",
                "must be true, false, a category name or a list of names".into(),
            ));
        }
    };
    let mut spec = TraceSpec::parse_value(names).map_err(|e| ("trace", e.to_string()))?;
    if let Some(path) = file {
        if !valid_trace_file(path) {
            return Err((
                "trace_file",
                format!(
                    "`{path}` must be a relative `.jsonl` path of [A-Za-z0-9_./-] without `..`"
                ),
            ));
        }
        spec = spec.with_file(path);
    }
    spec = spec.with_content(content.unwrap_or(false));
    assert_eq!(spec.file(), file);
    assert_eq!(spec.content(), content.unwrap_or(false));
    Ok((!spec.categories().is_empty()).then_some(spec))
}

/// A [`TraceSpec`] as plain data, kept in a run's checkpoint so a resumed
/// run traces the same way.
///
/// Made by [`SavedTrace::from_spec`] and read back by [`SavedTrace::spec`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedTrace {
    categories: Vec<String>,
    content: bool,
    #[serde(
        default,
        serialize_with = "persisted_file",
        deserialize_with = "loaded_file"
    )]
    file: Option<String>,
}

/// Whether a trace file may be kept in a persona file or a checkpoint: a
/// path [`valid_relative_path`] accepts that ends in `.jsonl`.
fn valid_trace_file(path: &str) -> bool {
    valid_relative_path(path) && path.ends_with(".jsonl")
}

/// Writes the trace file of a checkpoint: only a relative `.jsonl` path
/// without `..`, so no other path set in code is stored.
fn persisted_file<S: serde::Serializer>(file: &Option<String>, out: S) -> Result<S::Ok, S::Error> {
    file.as_deref()
        .filter(|path| valid_trace_file(path))
        .serialize(out)
}

/// Reads the trace file of a checkpoint. A safe relative path with another
/// ending is left out. An unsafe path is kept for
/// [`SavedTrace::check_loaded`] to refuse.
fn loaded_file<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    let file = Option::<String>::deserialize(input)?;
    Ok(file.filter(|path| !valid_relative_path(path) || valid_trace_file(path)))
}

impl SavedTrace {
    /// Captures `spec` as data.
    pub fn from_spec(spec: &TraceSpec) -> SavedTrace {
        let categories: Vec<String> = spec
            .categories()
            .iter()
            .map(|t| t.as_str().to_owned())
            .collect();
        assert!(categories.len() <= troupekit_trace::Trace::ALL.len());
        SavedTrace {
            categories,
            content: spec.content(),
            file: spec.file().map(str::to_owned),
        }
    }

    /// Checks a saved trace read back from a checkpoint: known categories
    /// and a file path [`valid_relative_path`] accepts, since checkpoint data
    /// must not name a file outside the working folder.
    ///
    /// # Errors
    ///
    /// Returns the reason for an unknown category or an unsafe file path,
    /// quoting neither.
    pub fn check_loaded(&self) -> Result<(), String> {
        self.spec()
            .map_err(|_| "unknown trace category".to_string())?;
        match &self.file {
            Some(path) if !valid_relative_path(path) => {
                Err("the trace file must be a relative path without `..`".into())
            }
            _ => Ok(()),
        }
    }

    /// Rebuilds the spec. The file path is kept as set: a path from TOML
    /// was checked by [`trace_keys`], one set in code may be absolute or have
    /// another ending and is then kept in memory only.
    ///
    /// # Errors
    ///
    /// Returns the reason when a category name is one this build does not
    /// know.
    pub fn spec(&self) -> Result<TraceSpec, String> {
        let mut spec = TraceSpec::parse_value(&self.categories).map_err(|e| e.to_string())?;
        if let Some(path) = &self.file {
            spec = spec.with_file(path.as_str());
        }
        Ok(spec.with_content(self.content))
    }
}

/// Says once per process that a trace file was refused, without its path:
/// every later step would repeat the same record.
fn warn_refused_once() {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if troupekit_trace::current().is_some() && !WARNED.swap(true, Ordering::Relaxed) {
        troupekit_trace::trace!(
            level: troupekit_trace::Level::Warn,
            troupekit_trace::Trace::Agents,
            "trace.refused",
            reason = "the trace file cannot be opened"
        );
    }
}

/// Opens a tracer for a run that steps outside any trace scope: a JSONL
/// file at the spec's `trace_file`, else [`default_trace_path`] named after
/// `name` and `run_id`, appended to on every step. The file's header holds
/// `name` when [`valid_name`] passes it or the spec keeps content, else
/// nothing.
///
/// # Errors
///
/// Returns the reason when the file cannot be opened for appending or the
/// tracer cannot be built; callers step untraced on an error.
pub fn open_trace(spec: &TraceSpec, name: &str, run_id: RunId) -> Result<Tracer, String> {
    let path = spec.file().map_or_else(
        || default_trace_path(name, u128::from_be_bytes(run_id.to_bytes()) as u64),
        std::path::PathBuf::from,
    );
    let header = if valid_name(name) || spec.content() {
        name
    } else {
        ""
    };
    let options = JsonlOptions::default().with_append(true);
    let sink = JsonlSink::with_options(&path, options).map_err(|e| {
        warn_refused_once();
        e.to_string()
    })?;
    Tracer::builder()
        .categories(spec.categories())
        .content(spec.content())
        .name(header)
        .sink(Arc::new(sink))
        .build()
        .map_err(|e| e.to_string())
}

/// A tracer named `name` that only feeds the process log, for a run that
/// steps outside any trace scope. `None` when [`LogLevel::for_process`] is
/// off or the tracer cannot be built.
#[doc(hidden)]
pub fn open_log(name: &str) -> Option<Tracer> {
    let level = LogLevel::for_process();
    if level == LogLevel::Off {
        return None;
    }
    Tracer::builder().name(name).log(level).build().ok()
}

/// The log tracer of one run, opened by its first step outside any trace
/// scope. Kept in this process only: a clone shares the tracer, and two of
/// these compare equal whatever they hold.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct RunLog(Option<Option<Tracer>>);

impl RunLog {
    /// The tracer to step in, opened by [`open_log`] on the first call.
    /// `None` inside a trace scope or when the run does not log.
    pub fn tracer(&mut self, name: &str) -> Option<Tracer> {
        if matches!(self.0, Some(None)) || troupekit_trace::current().is_some() {
            return None;
        }
        self.0.get_or_insert_with(|| open_log(name)).clone()
    }
}

impl std::fmt::Debug for RunLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let open = matches!(self.0, Some(Some(_)));
        f.debug_tuple("RunLog").field(&open).finish()
    }
}

impl PartialEq for RunLog {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// Reports whether `name` is a safe persona name: 1 to 64 of
/// `[a-z0-9-]`, not starting with `-`.
/// Loaders check it before joining any path.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Reports whether `path` is a safe relative file path: 1 to 200 of
/// `[A-Za-z0-9_./-]`, not starting with `/` and with no `..` segment.
/// Persona sources check it before reading.
pub fn valid_relative_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 200
        && !path.starts_with('/')
        && path.split('/').all(|seg| !seg.is_empty() && seg != "..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
}

pub(crate) fn valid_model(model: &str) -> bool {
    match model.split_once('/') {
        Some((vendor, rest)) => !vendor.is_empty() && !rest.is_empty() && valid_model_id(model),
        None => {
            let mut chars = model.chars();
            chars.next().is_some_and(|c| c.is_ascii_lowercase())
                && model.len() <= 64
                && chars
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        }
    }
}

pub(crate) fn check_judge(call: &Call) -> Result<(), String> {
    if call.name != "judge" {
        return Ok(());
    }
    let criteria_ok = call
        .args
        .first()
        .and_then(Value::as_str)
        .is_some_and(|c| !c.trim().is_empty());
    let score_ok = call
        .args
        .get(1)
        .and_then(Value::as_f64)
        .is_some_and(|s| (0.0..=10.0).contains(&s));
    let model_ok = call
        .args
        .get(2)
        .is_none_or(|m| m.as_str().is_some_and(valid_model));
    if !criteria_ok || !score_ok || !model_ok || call.args.len() > 3 {
        return Err("judge takes ('criteria', min_score 0 to 10[, 'model'])".into());
    }
    Ok(())
}

fn usd_micros(usd: Option<f64>) -> Result<Option<u64>, String> {
    let Some(usd) = usd else { return Ok(None) };
    if !usd.is_finite() || !(0.0..=MAX_BUDGET_USD).contains(&usd) {
        return Err(format!(
            "{usd} must be between 0 and {MAX_BUDGET_USD} US dollars"
        ));
    }
    Ok(Some((usd * 1_000_000.0).round() as u64))
}

/// Turns a TOML decode error `e` on `text` read from `file` into a
/// [`PersonaError`] naming the field: the missing or unknown key, else the
/// key on the failing line, else `toml`. Workflow files reuse it.
pub fn toml_error(file: &str, text: &str, e: &toml::de::Error) -> PersonaError {
    let message = e.message().to_string();
    let named = ["missing field `", "unknown field `"]
        .iter()
        .find_map(|p| message.strip_prefix(p))
        .and_then(|rest| rest.split('`').next());
    let at_span = e.span().and_then(|span| {
        let start = text.get(..span.start)?.rfind('\n').map_or(0, |i| i + 1);
        let line = text[start..].lines().next()?;
        let key = line.split_once('=')?.0.trim();
        let key = key.trim_matches('"');
        (!key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.'))
        .then_some(key)
    });
    let field = named.or(at_span).unwrap_or("toml").to_string();
    PersonaError::new(file, &field, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) const FULL: &str = r#"
name = "coach"
display_name = "Coach"
role = "Plans training weeks."
goal = "A safe weekly plan."
instructions = "Plan the week."
context = "The owner trains at home."
model = "anthropic/claude-opus-5-5"
tools = ["web_search"]
guardrails = ["No medical advice."]
evals = ["min_items(actions, 1)", "judge('Plan is safe', 7)"]
max_turns = 6
budget = { call_usd = 0.05, run_usd = 0.5 }

[output]
actions = "list<{name, minutes: int}>"
"#;

    #[test]
    fn parses_full_persona() {
        let p = Persona::parse("lib/coach.toml", FULL).unwrap();
        assert_eq!(
            (p.name.as_str(), p.max_turns, p.tools.len()),
            ("coach", 6, 1)
        );
        assert_eq!(
            p.budget,
            Budget {
                call_usd_micros: Some(50_000),
                run_usd_micros: Some(500_000)
            }
        );
        assert_eq!(
            p.evals[1],
            Call {
                name: "judge".into(),
                args: vec![json!("Plan is safe"), json!(7)]
            }
        );
        assert_eq!(p.output.unwrap()["required"], json!(["actions"]));
        let min = Persona::parse(
            "m.toml",
            "name='m'\ndisplay_name='M'\nrole='r'\ngoal='g'\ninstructions='i'\nmodel='fast'",
        )
        .unwrap();
        assert_eq!(
            (min.max_turns, min.max_tokens, min.budget, min.output),
            (
                DEFAULT_MAX_TURNS,
                DEFAULT_MAX_TOKENS,
                Budget::default(),
                None
            )
        );
    }

    #[test]
    fn system_prompt_order() {
        let prompt = Persona::parse("c.toml", FULL).unwrap().system_prompt();
        let at = |s: &str| {
            prompt
                .find(s)
                .unwrap_or_else(|| panic!("{s} missing in {prompt}"))
        };
        assert!(at("You are Coach. Plans training weeks.") < at("Goal: A safe weekly plan."));
        assert!(
            at("Goal:") < at("Plan the week.") && at("Plan the week.") < at("Context:\nThe owner")
        );
        assert!(
            at("Context:") < at("Rules:\n- No medical advice.")
                && at("Rules:") < at("Output: reply with only one JSON object")
        );
        assert!(prompt.contains("\"additionalProperties\":false"));
    }

    #[test]
    fn errors_name_file_and_field() {
        let cases = [
            (FULL.replace("goal = ", "colour = 'red'\ngoal = "), "colour"),
            (
                FULL.replace("role = \"Plans training weeks.\"\n", ""),
                "role",
            ),
            (
                FULL.replace("anthropic/claude-opus-5-5", "Bad Model"),
                "model",
            ),
            (FULL.replace("max_turns = 6", "max_turns = 1"), "max_turns"),
            (
                FULL.replace("max_turns = 6", "max_turns = \"8\""),
                "max_turns",
            ),
            (
                FULL.replace("max_turns = 6", "max_turns = 6\nmax_tokens = 0"),
                "max_tokens",
            ),
            (
                FULL.replace("tools = [\"web_search\"]", "tools = \"x\""),
                "tools",
            ),
            (
                FULL.replace("max_turns = 6", "max_turns = 6\nnonsense line"),
                "toml",
            ),
            (
                FULL.replace("call_usd = 0.05", "call_usd = -1.0"),
                "budget.call_usd",
            ),
            (
                FULL.replace("judge('Plan is safe', 7)", "judge('Plan is safe', 70)"),
                "evals[1]",
            ),
            (
                FULL.replace("min_items(actions, 1)", "not a call"),
                "evals[0]",
            ),
            (FULL.replace("minutes: int", "minutes: lst"), "output"),
            (
                FULL.replace("[\"web_search\"]", "[\"a\", \"a\"]"),
                "tools[1]",
            ),
            (
                FULL.replace("name = \"coach\"", "name = \"Coach!\""),
                "name",
            ),
            (
                FULL.replace(
                    "instructions = \"Plan the week.\"",
                    "instructions_file = \"../secret.md\"",
                ),
                "instructions_file",
            ),
            (
                FULL.replace(
                    "instructions = \"Plan the week.\"",
                    "instructions = \"a\"\ninstructions_file = \"a.md\"",
                ),
                "instructions",
            ),
        ];
        for (text, field) in cases {
            let e = Persona::parse("lib/coach.toml", &text).unwrap_err();
            assert_eq!(
                (e.file.as_str(), e.field.as_str()),
                ("lib/coach.toml", field),
                "{e}"
            );
            assert!(
                e.to_string()
                    .starts_with(&format!("lib/coach.toml: {field}: ")),
                "{e}"
            );
        }
    }

    #[test]
    fn instructions_file_is_relative_only() {
        for good in ["prompts/coach.md", "coach.md", "a-b_c.txt"] {
            assert!(valid_relative_path(good), "{good}");
        }
        for bad in [
            "/etc/passwd",
            "../x.md",
            "a/../../x",
            "a//b",
            "",
            "a\\b",
            "c:x",
        ] {
            assert!(!valid_relative_path(bad), "{bad}");
        }
        let text = FULL.replace(
            "instructions = \"Plan the week.\"",
            "instructions_file = \"prompts/coach.md\"",
        );
        let p = Persona::parse("c.toml", &text).unwrap();
        assert_eq!(
            (p.instructions.as_str(), p.instructions_file.as_deref()),
            ("", Some("prompts/coach.md"))
        );
        assert!(p.clone().with_instructions("  ".into()).is_err());
        assert_eq!(
            p.with_instructions("Plan it.".into()).unwrap().instructions,
            "Plan it."
        );
    }

    fn traced(keys: &str) -> String {
        format!(
            "name = 'coach'\ndisplay_name = 'C'\nrole = 'r'\ngoal = 'g'\ninstructions = 'i'\nmodel = 'fast'\n{keys}"
        )
    }

    #[test]
    fn persona_trace_keys_parse_and_validate() {
        use troupekit_trace::{Trace, TraceSet};
        assert_eq!(trace_spec("p.toml", &traced("")).unwrap(), None);
        assert_eq!(
            trace_spec("p.toml", &traced("trace = false\n")).unwrap(),
            None
        );
        let all = trace_spec("p.toml", &traced("trace = true\n"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (all.categories(), all.content(), all.file()),
            (TraceSet::all(), false, None)
        );
        let some = trace_spec(
            "p.toml",
            &traced("trace = ['tools', 'laws']\ntrace_content = true\ntrace_file = 'traces/coach.jsonl'\n"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            some.categories(),
            TraceSet::none().with(Trace::Tools).with(Trace::Laws)
        );
        assert!(some.content());
        assert_eq!(some.file(), Some("traces/coach.jsonl"));
        let one = trace_spec("p.toml", &traced("trace = 'models'\n"))
            .unwrap()
            .unwrap();
        assert_eq!(one.categories(), TraceSet::none().with(Trace::Models));
        for (keys, field) in [
            ("trace = ['nope']\n", "trace"),
            ("trace = 3\n", "trace"),
            ("trace = [1]\n", "trace"),
            ("trace_content = true\n", "trace_content"),
            ("trace_file = 'a.jsonl'\n", "trace_file"),
        ] {
            let err = Persona::parse("p.toml", &traced(keys)).unwrap_err();
            assert_eq!(err.field, field, "{keys}");
            assert_eq!(
                trace_spec("p.toml", &traced(keys)).unwrap_err().field,
                field
            );
        }
        let plain = Persona::parse("p.toml", &traced("")).unwrap();
        assert_eq!(
            Persona::parse("p.toml", &traced("trace = true\n")).unwrap(),
            plain
        );
    }

    #[test]
    fn trace_file_with_dotdot_is_refused() {
        for path in [
            "../x.jsonl",
            "traces/../../x.jsonl",
            "/tmp/x.jsonl",
            "a b.jsonl",
            "",
        ] {
            let keys = format!("trace = true\ntrace_file = '{path}'\n");
            let err = trace_spec("p.toml", &traced(&keys)).unwrap_err();
            assert_eq!(err.field, "trace_file", "{path}");
        }
    }

    #[test]
    fn trace_file_must_be_a_jsonl_file() {
        for path in [
            ".env",
            "agent.db",
            ".git/config",
            "Cargo.toml",
            "traces/run.json",
        ] {
            let keys = format!("trace = true\ntrace_file = '{path}'\n");
            let err = trace_spec("p.toml", &traced(&keys)).unwrap_err();
            assert_eq!(err.field, "trace_file", "{path}");
        }
    }

    #[test]
    fn saved_trace_stores_only_a_jsonl_file() {
        for (file, stored) in [
            ("a/b.jsonl", Some("a/b.jsonl")),
            ("notes.txt", None),
            ("a/b.toml", None),
            ("x.jsonl.sh", None),
        ] {
            let spec = TraceSpec::default().with_file(file);
            let saved = SavedTrace::from_spec(&spec);
            assert_eq!(saved.spec().unwrap(), spec);
            let json = serde_json::to_value(&saved).unwrap();
            assert_eq!(json["file"], serde_json::json!(stored), "{file}");
        }
    }

    fn loaded_trace(file: &str) -> SavedTrace {
        let saved = SavedTrace::from_spec(&TraceSpec::default());
        let mut json = serde_json::to_value(&saved).unwrap();
        json["file"] = serde_json::json!(file);
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn saved_trace_loads_without_a_file_of_another_ending() {
        for (file, kept) in [
            ("a/b.jsonl", Some("a/b.jsonl")),
            ("notes.txt", None),
            ("a/b.toml", None),
            ("x.jsonl.sh", None),
        ] {
            let saved = loaded_trace(file);
            assert_eq!(saved.check_loaded(), Ok(()), "{file}");
            assert_eq!(saved.spec().unwrap().file(), kept, "{file}");
        }
    }

    #[test]
    fn saved_trace_with_an_unsafe_file_is_refused() {
        for file in [
            "../x.jsonl",
            "../notes.txt",
            "/tmp/x.jsonl",
            "/tmp/notes.txt",
        ] {
            assert_eq!(
                loaded_trace(file).check_loaded(),
                Err("the trace file must be a relative path without `..`".into()),
                "{file}"
            );
        }
    }

    #[test]
    fn saved_trace_without_a_file_key_loads() {
        let saved = SavedTrace::from_spec(&TraceSpec::default());
        let mut json = serde_json::to_value(&saved).unwrap();
        json.as_object_mut().unwrap().remove("file").unwrap();
        assert_eq!(serde_json::from_value::<SavedTrace>(json).unwrap(), saved);
    }
}
