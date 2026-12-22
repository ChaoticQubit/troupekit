use super::tree::{FieldValue, Node, NodeKind, SpanTree};
use crate::category::TraceSet;
use crate::level::Level;
use std::fmt::Write;

const LABEL_CHARS: usize = 24;
const BAR_CHARS_MIN: usize = 10;
const WIDTH_MIN: usize = LABEL_CHARS + 3 + BAR_CHARS_MIN;
const INDENT_LEVELS_MAX: usize = 32;
const VALUE_CHARS_MAX: usize = 80;
const GREEN: &str = "\u{1b}[32m";
const RED: &str = "\u{1b}[31m";
const YELLOW: &str = "\u{1b}[33m";
const RESET: &str = "\u{1b}[0m";

/// Settings for [`render_terminal`]. Defaults: 100 columns, no color, every
/// category, at most 2 000 rows per section. The CLI turns color on when
/// its output is a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TermOptions {
    width: usize,
    color: bool,
    only: TraceSet,
    max_rows: usize,
}

impl Default for TermOptions {
    fn default() -> TermOptions {
        TermOptions {
            width: 100,
            color: false,
            only: TraceSet::all(),
            max_rows: 2_000,
        }
    }
}

impl TermOptions {
    /// Sets the line width; values below 37 columns count as 37.
    pub fn with_width(mut self, width: usize) -> TermOptions {
        self.width = width;
        self
    }

    /// Turns plain ANSI color codes on or off.
    pub fn with_color(mut self, color: bool) -> TermOptions {
        self.color = color;
        self
    }

    /// Shows only nodes of these categories.
    pub fn with_only(mut self, only: TraceSet) -> TermOptions {
        self.only = only;
        self
    }

    /// Sets the most rows per section; 0 counts as 1.
    pub fn with_max_rows(mut self, max_rows: usize) -> TermOptions {
        self.max_rows = max_rows.max(1);
        self
    }
}

/// Renders a span tree as text: a header line, a `partial` line when the
/// writer or the reader stopped early, the tree with category, status,
/// duration and fields, a blank line, then one timeline row per span.
/// A warning row starts with `WARN` and draws its bar with `!`; an error
/// row starts with `ERROR` and draws its bar with `x`.
/// A file with several sessions gets a combined header. Control
/// characters in traced text print as `\xNN`.
pub fn render_terminal(tree: &SpanTree, options: &TermOptions) -> String {
    let rows = visible_rows(tree, options.only);
    let mut out = String::new();
    let name = escape(tree.name().unwrap_or("-"));
    let id = escape(tree.trace_id().unwrap_or("-"));
    if tree.sessions() > 1 {
        let _ = writeln!(
            out,
            "trace combined {} sessions, last {name} {id}",
            tree.sessions()
        );
    } else {
        let _ = writeln!(out, "trace {name} {id}");
    }
    if tree.truncated() {
        out.push_str("partial: the writer stopped at its byte limit\n");
    }
    if tree.record_limit_hit() || tree.bytes_limit_hit() {
        out.push_str("partial: the reader stopped at its limit\n");
    }
    push_capped(
        &mut out,
        rows.iter(),
        options.max_rows,
        |&(index, depth)| tree_row(tree.node(index), depth, options.color),
    );
    out.push('\n');
    let spans = rows
        .iter()
        .filter(|&&(index, _)| tree.node(index).kind() == NodeKind::Span);
    push_capped(&mut out, spans, options.max_rows, |&(index, depth)| {
        timeline_row(tree, tree.node(index), depth, options)
    });
    assert!(out.bytes().all(|b| b >= 0x20 || b == b'\n' || b == 0x1b));
    out
}

/// Writes the first `max_rows` items formatted by `format`, then counts the
/// rest without formatting them into one `... N more` line.
fn push_capped<T>(
    out: &mut String,
    mut items: impl Iterator<Item = T>,
    max_rows: usize,
    format: impl Fn(T) -> String,
) {
    for item in items.by_ref().take(max_rows) {
        out.push_str(&format(item));
        out.push('\n');
    }
    let hidden = items.count();
    if hidden > 0 {
        let _ = writeln!(out, "... {hidden} more");
    }
}

fn visible_rows(tree: &SpanTree, only: TraceSet) -> Vec<(usize, usize)> {
    let mut rows = Vec::new();
    let mut stack: Vec<(usize, usize)> = tree.roots().iter().rev().map(|&i| (i, 0)).collect();
    while let Some((index, depth)) = stack.pop() {
        let node = tree.node(index);
        let shown = only.contains(node.category());
        if shown {
            rows.push((index, depth));
        }
        let child_depth = if shown { depth + 1 } else { depth };
        for &child in node.children().iter().rev() {
            assert!(child > index, "a child is always read after its parent");
            stack.push((child, child_depth));
        }
    }
    assert!(rows.len() <= tree.nodes().len());
    rows
}

fn tree_row(node: &Node, depth: usize, color: bool) -> String {
    let mut row = indent(depth);
    if let Some((tag, code, _)) = alert(node.level()) {
        paint(&mut row, tag, code, color);
        row.push(' ');
    }
    let _ = write!(row, "{} [{}] ", escape(node.name()), node.category());
    let (word, code) = status(node);
    paint(&mut row, word, code, color);
    if let Some(dur_us) = node.dur_us() {
        let _ = write!(row, " {}", duration(dur_us));
    }
    if let Some(err) = node.err() {
        let _ = write!(row, " err={}", escape(cut(err)));
    }
    for (key, value) in node.fields() {
        let _ = write!(row, " {}={}", escape(cut(key)), field_text(value));
    }
    row
}

fn timeline_row(tree: &SpanTree, node: &Node, depth: usize, options: &TermOptions) -> String {
    let bar_chars = options.width.max(WIDTH_MIN) - LABEL_CHARS - 3;
    let (first, last) = tree.time_range_us().unwrap_or((0, 0));
    let total = (last - first).max(1);
    let column = |ts: u64| {
        let offset = u128::from(ts.clamp(first, last) - first);
        usize::try_from(offset * bar_chars as u128 / u128::from(total)).unwrap_or(bar_chars)
    };
    let begin = column(node.start_us()).min(bar_chars - 1);
    let end = column(node.end_us().unwrap_or(last)).clamp(begin + 1, bar_chars);
    let mut label = String::new();
    let mut columns = 0usize;
    for ch in (indent(depth) + &escape(node.name())).chars() {
        let width = char_width(ch);
        if columns + width > LABEL_CHARS {
            break;
        }
        columns += width;
        label.push(ch);
    }
    assert!(columns <= LABEL_CHARS);
    let pad = " ".repeat(LABEL_CHARS - columns);
    let mut row = format!("{label}{pad} |{}", " ".repeat(begin));
    let (mark, code) = match alert(node.level()) {
        Some((_, code, mark)) => (mark, code),
        None => ("#", status(node).1),
    };
    paint(&mut row, &mark.repeat(end - begin), code, options.color);
    let _ = write!(row, "{}|", " ".repeat(bar_chars - end));
    row
}

/// Returns the terminal columns `ch` takes: 0 for combining marks and
/// zero-width characters, 2 for East Asian wide and fullwidth characters
/// and common emoji, 1 for the rest.
fn char_width(ch: char) -> usize {
    match u32::from(ch) {
        0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// Returns the tag, color and bar mark of a level that must stand out.
fn alert(level: Level) -> Option<(&'static str, &'static str, &'static str)> {
    match level {
        Level::Warn => Some(("WARN", YELLOW, "!")),
        Level::Error => Some(("ERROR", RED, "x")),
        Level::Debug | Level::Info => None,
    }
}

fn status(node: &Node) -> (&'static str, &'static str) {
    match (node.kind(), node.ok()) {
        (NodeKind::Event, _) => ("event", GREEN),
        (NodeKind::Span, None) => ("open", YELLOW),
        (NodeKind::Span, Some(true)) => ("ok", GREEN),
        (NodeKind::Span, Some(false)) => ("err", RED),
    }
}

fn paint(out: &mut String, text: &str, code: &str, color: bool) {
    if color {
        let _ = write!(out, "{code}{text}{RESET}");
    } else {
        out.push_str(text);
    }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth.min(INDENT_LEVELS_MAX))
}

fn duration(dur_us: u64) -> String {
    match dur_us {
        0..=999 => format!("{dur_us}us"),
        1_000..=999_999 => format!("{}.{:03}ms", dur_us / 1_000, dur_us % 1_000),
        _ => format!("{}.{:03}s", dur_us / 1_000_000, dur_us / 1_000 % 1_000),
    }
}

fn field_text(value: &FieldValue) -> String {
    match value {
        FieldValue::Str(text) => escape(cut(text)),
        FieldValue::Int(n) => n.to_string(),
        FieldValue::UInt(n) => n.to_string(),
        FieldValue::Float(n) => n.to_string(),
        FieldValue::Bool(b) => b.to_string(),
        FieldValue::Null => "null".to_owned(),
        FieldValue::Withheld(bytes) => format!("<{bytes} bytes>"),
        _ => "[..]".to_owned(),
    }
}

fn cut(text: &str) -> &str {
    match text.char_indices().nth(VALUE_CHARS_MAX) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// Returns `text` with every control character written out: C0 and DEL
/// as `\xNN`, C1 as `\u{NN}`, so traced text cannot move the cursor.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = u32::from(ch);
        if code < 0x20 || code == 0x7f {
            let _ = write!(out, "\\x{code:02x}");
        } else if (0x80..0xa0).contains(&code) {
            let _ = write!(out, "\\u{{{code:x}}}");
        } else {
            out.push(ch);
        }
    }
    assert!(!out.chars().any(char::is_control));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn row_cap_formats_only_the_shown_rows() {
        let formatted = Cell::new(0usize);
        let mut out = String::new();
        push_capped(&mut out, 0..20_000, 3, |i: i32| {
            formatted.set(formatted.get() + 1);
            i.to_string()
        });
        assert_eq!(formatted.get(), 3);
        assert_eq!(out, "0\n1\n2\n... 19997 more\n");
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(char_width('a'), 1);
        assert_eq!(char_width('\u{51e6}'), 2);
        assert_eq!(char_width('\u{0301}'), 0);
    }
}
