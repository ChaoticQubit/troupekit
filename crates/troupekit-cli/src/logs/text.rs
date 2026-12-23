use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::Path;

use troupekit_trace::Level;
use troupekit_trace::view::{FieldValue, Node, NodeKind, ViewLimits, read_jsonl};

use super::lines::{LINE_BYTES_MAX, too_many_values, trace_of};

const OPEN_SPANS_MAX: usize = 4096;
const FIELDS_SHOWN_MAX: usize = 8;
const NAME_CHARS_MAX: usize = 120;
const VALUE_CHARS_MAX: usize = 80;
const REASON_CHARS_MAX: usize = 512;
const END_PREFIX: &str = "{\"v\":1,\"t\":\"end\",";

pub(super) fn shown_path(path: &Path) -> String {
    clean(&path.display().to_string(), REASON_CHARS_MAX)
}

/// What the `end` record of a span does not repeat.
struct Start {
    id: (String, u64),
    what: String,
    fields: Vec<String>,
}

pub(super) struct Printer {
    min: Level,
    several: bool,
    first_trace: Option<String>,
    open: VecDeque<Start>,
    skipped: u64,
    reported: u64,
}

impl Printer {
    pub(super) fn new(min: Level, several: bool) -> Printer {
        Printer {
            min,
            several,
            first_trace: None,
            open: VecDeque::new(),
            skipped: 0,
            reported: 0,
        }
    }

    pub(super) fn report_skipped(&mut self) {
        if self.skipped > self.reported {
            self.reported = self.skipped;
            let plural = if self.skipped == 1 { "" } else { "s" };
            let _ = writeln!(
                io::stderr(),
                "troupekit: skipped {} bad line{plural}",
                self.skipped
            );
        }
    }

    pub(super) fn line(&mut self, line: Option<&[u8]>, out: &mut impl Write) -> io::Result<()> {
        match line.and_then(|line| std::str::from_utf8(line).ok()) {
            Some(text) if text.trim().is_empty() => Ok(()),
            Some(text) if too_many_values(text) => {
                self.skipped += 1;
                Ok(())
            }
            Some(text) => match self.record(text) {
                Ok(Some(shown)) => writeln!(out, "{shown}"),
                Ok(None) => Ok(()),
                Err(()) => {
                    self.skipped += 1;
                    Ok(())
                }
            },
            None => {
                self.skipped += 1;
                Ok(())
            }
        }
    }

    /// Returns the text of one record, `None` for one that is not shown.
    /// An `end` record is parsed after a stand-in `start` of its span, which
    /// the viewer needs to keep it.
    fn record(&mut self, text: &str) -> Result<Option<String>, ()> {
        let trace = trace_of(text);
        let is_end = text.starts_with(END_PREFIX);
        let mut input = String::new();
        if is_end {
            let trace = trace.ok_or(())?;
            let span = text.split_once("\"span\":").ok_or(())?.1;
            let span: String = span.chars().take_while(char::is_ascii_digit).collect();
            input = format!(
                "{{\"t\":\"start\",\"trace\":\"{trace}\",\"span\":{span},\"parent\":0,\
                 \"cat\":\"agents\",\"name\":\"\",\"ts_us\":0}}\n"
            );
        }
        input.push_str(text);
        let limits = ViewLimits::default().with_line_bytes_max(LINE_BYTES_MAX);
        let tree = read_jsonl(input.as_bytes(), limits).map_err(|_| ())?;
        let lost = tree.bad_lines() + tree.deep_lines() + tree.oversized_lines();
        if lost + tree.unmatched_ends() > 0 {
            return Err(());
        }
        let Some(node) = tree.nodes().first() else {
            return Ok(None);
        };
        let trace = trace.ok_or(())?;
        self.several |= self.first_trace.get_or_insert_with(|| trace.to_owned()) != trace;
        let id = (trace.to_owned(), node.span_id());
        let tag = match self.several {
            true => format!(" [{}]", &trace[8..]),
            false => String::new(),
        };
        if is_end {
            return self.ended(node, id, &tag);
        }
        let what = format!(
            "{} {}",
            node.category().as_str(),
            word(node.name(), NAME_CHARS_MAX)
        );
        let fields = fields_of(node);
        let is_span = node.kind() == NodeKind::Span;
        let visible = node.level() >= self.min && (!is_span || self.min == Level::Debug);
        let shown = visible.then(|| {
            let mark = if is_span { " start" } else { "" };
            let head = head(node.start_us(), node.level(), &tag);
            format!("{head} {what}{mark}{}", joined(&fields))
        });
        if is_span {
            if self.open.len() == OPEN_SPANS_MAX {
                self.open.pop_front();
            }
            self.open.push_back(Start { id, what, fields });
        }
        Ok(shown)
    }

    fn ended(&mut self, node: &Node, id: (String, u64), tag: &str) -> Result<Option<String>, ()> {
        let (Some(ok), Some(end_us), Some(dur_us)) = (node.ok(), node.end_us(), node.dur_us())
        else {
            return Err(());
        };
        let start = self
            .open
            .iter()
            .rposition(|start| start.id == id)
            .and_then(|at| self.open.remove(at));
        if node.level() < self.min {
            return Ok(None);
        }
        let (what, mut fields) = match start {
            Some(start) => (start.what, start.fields),
            None => (format!("- span#{}", id.1), Vec::new()),
        };
        fields.extend(fields_of(node));
        let outcome = if ok { "ok" } else { "failed" };
        let mut shown = format!(
            "{} {what} {outcome} {}.{:03}ms{}",
            head(end_us, node.level(), tag),
            dur_us / 1000,
            dur_us % 1000,
            joined(&fields)
        );
        if let Some(reason) = node.err() {
            shown.push_str(&format!(" error={}", quoted(reason, REASON_CHARS_MAX)));
        }
        Ok(Some(shown))
    }
}

fn head(ts_us: u64, level: Level, tag: &str) -> String {
    format!("{} {:<5}{tag}", time(ts_us), level.as_str())
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` in UTC, by the days-to-civil-date method.
fn time(ts_us: u64) -> String {
    let seconds = ts_us / 1_000_000;
    let days = seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = (shifted_month + 2) % 12 + 1;
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        ts_us / 1000 % 1000
    )
}

/// Tells whether a character would act on the terminal or hide in it: a
/// control, direction or invisible character.
fn hidden(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{61c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{feff}'
        )
}

/// Returns at most `max` characters of `text` with every hidden character
/// written out, and `"` and backslash escaped when the text goes in quotes.
fn written(text: &str, max: usize, quoted: bool) -> String {
    let mut chars = text.chars();
    let mut out = String::new();
    for ch in chars.by_ref().take(max) {
        if hidden(ch) || (quoted && matches!(ch, '"' | '\\')) {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    if chars.next().is_some() {
        out.push_str("...");
    }
    assert!(!out.chars().any(hidden));
    out
}

/// Returns `text` cut and safe for the terminal, so file content cannot
/// drive it.
pub(super) fn clean(text: &str, max: usize) -> String {
    written(text, max, false)
}

fn quoted(text: &str, max: usize) -> String {
    format!("\"{}\"", written(text, max, true))
}

/// Returns a name, key or value, quoted when bare it could be read as more
/// than one of those.
fn word(text: &str, max: usize) -> String {
    let breaks = |ch: char| ch.is_whitespace() || matches!(ch, '"' | '=' | '\\');
    if text.is_empty() || text.contains(breaks) {
        quoted(text, max)
    } else {
        clean(text, max)
    }
}

fn fields_of(node: &Node) -> Vec<String> {
    let shown = node.fields().iter().take(FIELDS_SHOWN_MAX + 1);
    shown
        .map(|(key, value)| {
            let value = match value {
                FieldValue::Str(text) => word(text, VALUE_CHARS_MAX),
                FieldValue::Int(n) => n.to_string(),
                FieldValue::UInt(n) => n.to_string(),
                FieldValue::Float(n) => n.to_string(),
                FieldValue::Bool(b) => b.to_string(),
                FieldValue::Null => "null".to_owned(),
                FieldValue::Withheld(bytes) => format!("<{bytes} bytes>"),
                _ => "...".to_owned(),
            };
            format!("{}={value}", word(key, VALUE_CHARS_MAX))
        })
        .collect()
}

fn joined(fields: &[String]) -> String {
    let mut out = String::new();
    for field in fields.iter().take(FIELDS_SHOWN_MAX) {
        out.push(' ');
        out.push_str(field);
    }
    if fields.len() > FIELDS_SHOWN_MAX {
        out.push_str(" ...");
    }
    out
}
