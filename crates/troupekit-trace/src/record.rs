use crate::category::Trace;
use crate::json::{push_f64, push_i64, push_key, push_str, push_u64};
use crate::level::Level;
use crate::redact::{self, Clean, FIELDS_MAX, Policy};
use crate::span::Open;
use crate::tracer::{Ctx, Inner, Shared};
use crate::value::Value;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

const VERSION: u64 = 1;

/// How one build of a record treats content, and whether what it drops or
/// cuts counts towards the footer.
#[derive(Clone, Copy)]
pub(crate) struct Pass {
    pub(crate) content: bool,
    pub(crate) count: bool,
}

/// Returns wall-clock microseconds since the Unix epoch, 0 before it.
pub(crate) fn now_us() -> u64 {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros());
    u64::try_from(micros).unwrap_or(u64::MAX)
}

fn open_record(out: &mut String, kind: &str, trace_id: u64) {
    out.push_str("{\"v\":");
    push_u64(out, VERSION);
    out.push_str(",\"t\":");
    push_str(out, kind);
    out.push_str(",\"trace\":\"");
    out.push_str(&format!("{trace_id:016x}"));
    out.push('"');
}

fn push_num(out: &mut String, key: &str, value: u64) {
    push_key(out, key, false);
    push_u64(out, value);
}

fn push_level(out: &mut String, level: Level) {
    push_key(out, "level", false);
    push_str(out, level.as_str());
}

/// Returns the `header` record line of a new tracer.
pub(crate) fn header(inner: &Inner, pass: Pass) -> String {
    let mut out = String::with_capacity(256);
    open_record(&mut out, "header", inner.shared.trace_id);
    push_key(&mut out, "name", false);
    push_str(&mut out, &scrub(inner, pass, &inner.shared.name));
    push_num(&mut out, "started_us", inner.shared.started_us);
    push_key(&mut out, "categories", false);
    out.push('[');
    for (i, t) in inner.categories.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_str(&mut out, t.as_str());
    }
    out.push(']');
    push_key(&mut out, "content", false);
    out.push_str(if pass.content { "true" } else { "false" });
    push_key(&mut out, "troupekit", false);
    push_str(&mut out, env!("CARGO_PKG_VERSION"));
    out.push('}');
    out
}

/// Returns the `start` record line of span `span` under the scope's span.
pub(crate) fn start(
    (scope, pass): (&Ctx, Pass),
    span: u64,
    ts_us: u64,
    cat: Trace,
    level: Level,
    name: &str,
    fields: Vec<(&'static str, Value)>,
) -> String {
    assert!(span > scope.span_id());
    let mut out = String::with_capacity(160);
    open_record(&mut out, "start", scope.trace_id());
    push_num(&mut out, "span", span);
    point_tail(
        &mut out,
        (scope, pass),
        cat,
        level,
        name,
        ts_us,
        fields.into_iter().map(|(k, v)| (k.to_owned(), v)),
    );
    out
}

/// Returns an `event` record line under the scope's current span.
pub(crate) fn event(
    scope: &Ctx,
    pass: Pass,
    cat: Trace,
    level: Level,
    name: &str,
    ts_us: u64,
    fields: Vec<(&'static str, Value)>,
) -> String {
    let mut out = String::with_capacity(160);
    open_record(&mut out, "event", scope.trace_id());
    push_num(&mut out, "span", 0);
    point_tail(
        &mut out,
        (scope, pass),
        cat,
        level,
        name,
        ts_us,
        fields.into_iter().map(|(k, v)| (k.to_owned(), v)),
    );
    out
}

fn point_tail(
    out: &mut String,
    (scope, pass): (&Ctx, Pass),
    cat: Trace,
    level: Level,
    name: &str,
    ts_us: u64,
    fields: impl Iterator<Item = (String, Value)>,
) {
    push_num(out, "parent", scope.span_id());
    push_key(out, "cat", false);
    push_str(out, cat.as_str());
    push_key(out, "name", false);
    push_str(out, &scrub(&scope.inner, pass, name));
    push_level(out, level);
    push_num(out, "ts_us", ts_us);
    push_fields(out, &scope.inner, pass, fields);
    out.push('}');
}

/// Returns the `end` record line of an open span.
pub(crate) fn end(open: &Open, pass: Pass, ts_us: u64, dur_us: u64) -> String {
    let ctx = &open.ctx;
    let mut out = String::with_capacity(128);
    open_record(&mut out, "end", ctx.trace_id());
    push_num(&mut out, "span", ctx.span_id());
    push_num(&mut out, "ts_us", ts_us);
    push_num(&mut out, "dur_us", dur_us);
    push_key(&mut out, "ok", false);
    out.push_str(if open.err.is_none() { "true" } else { "false" });
    let failed = open.err.is_some();
    push_level(&mut out, if failed { Level::Error } else { open.level });
    if let Some(err) = &open.err {
        push_key(&mut out, "err", false);
        push_str(&mut out, &scrub(&ctx.inner, pass, err));
    }
    push_fields(&mut out, &ctx.inner, pass, open.fields.iter().cloned());
    out.push('}');
    out
}

/// Returns the `footer` record line written when a trace ends.
/// `dropped` counts fields dropped past the per-record cap and `truncated`
/// counts string values cut at the size cap.
pub(crate) fn footer(shared: &Shared) -> String {
    let mut out = String::with_capacity(96);
    open_record(&mut out, "footer", shared.trace_id);
    push_num(&mut out, "dropped", shared.dropped.load(Ordering::Relaxed));
    push_num(
        &mut out,
        "truncated",
        shared.truncated.load(Ordering::Relaxed),
    );
    out.push('}');
    out
}

fn push_fields(
    out: &mut String,
    inner: &Inner,
    pass: Pass,
    fields: impl Iterator<Item = (String, Value)>,
) {
    let policy = Policy {
        secrets: &inner.scrub,
        content: pass.content,
    };
    let mut written = 0usize;
    let mut dropped = 0u64;
    let mut names: Vec<String> = Vec::new();
    for (key, value) in fields {
        if written == FIELDS_MAX {
            dropped += 1;
            continue;
        }
        out.push_str(if written == 0 { ",\"fields\":{" } else { "," });
        let name = redact::unique_name(redact::name(&key, policy.secrets), &names);
        push_str(out, &name);
        names.push(name);
        out.push(':');
        let (clean, was_cut) = redact::value(&key, value, &policy);
        push_clean(out, clean);
        if was_cut && pass.count {
            inner.shared.truncated.fetch_add(1, Ordering::Relaxed);
        }
        written += 1;
    }
    if written > 0 {
        out.push('}');
    }
    assert!(written <= FIELDS_MAX);
    assert_eq!(names.len(), written);
    if pass.count {
        inner.shared.dropped.fetch_add(dropped, Ordering::Relaxed);
    }
}

fn push_clean(out: &mut String, clean: Clean) {
    match clean {
        Clean::Str(text) => push_str(out, &text),
        Clean::Int(n) => push_i64(out, n),
        Clean::UInt(n) => push_u64(out, n),
        Clean::Float(n) => push_f64(out, n),
        Clean::Bool(b) => out.push_str(if b { "true" } else { "false" }),
        Clean::Withheld(bytes) => {
            out.push_str("{\"bytes\":");
            push_u64(out, bytes);
            out.push('}');
        }
    }
}

fn scrub(inner: &Inner, pass: Pass, text: &str) -> String {
    let (clean, was_cut) = redact::scrub_cut(text, &inner.scrub);
    if was_cut && pass.count {
        inner.shared.truncated.fetch_add(1, Ordering::Relaxed);
    }
    clean
}

/// Returns the `truncated` record a file sink writes when it stops, using
/// the trace id of the line it refused.
/// A line without a readable trace id gives the id of all zeros.
pub(crate) fn truncated_from(line: &str) -> String {
    let trace_id = line
        .split_once("\"trace\":\"")
        .and_then(|(_, rest)| rest.get(..16))
        .filter(|id| {
            id.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
        .and_then(|id| u64::from_str_radix(id, 16).ok())
        .unwrap_or(0);
    let mut out = String::with_capacity(80);
    open_record(&mut out, "truncated", trace_id);
    push_num(&mut out, "ts_us", now_us());
    out.push('}');
    out
}
