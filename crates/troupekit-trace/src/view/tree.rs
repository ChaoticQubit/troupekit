use super::link::Links;
use super::parse::Json;
use crate::category::Trace;
use crate::level::Level;
use crate::value::cut_to;

const KEY_BYTES_MAX: usize = 64;
const NAME_BYTES_MAX: usize = 128;
const TEXT_BYTES_MAX: usize = 16 * 1024;
const FIELDS_PER_RECORD_MAX: usize = 32;
const NODE_BYTES: u64 = 192;
const LOG_FILE_TRACE: &str = "0000000000000000";
const FIELD_BYTES: u64 = 48;

/// A field value read back from a trace file.
/// `Withheld` is content written only as its byte count; `Other` stands
/// for an array or object, which the writer never produces.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum FieldValue {
    /// A string, cut to 16 KiB.
    Str(String),
    /// An integer that fits `i64` but not `u64`.
    Int(i64),
    /// An integer that fits `u64`.
    UInt(u64),
    /// Any other number: one with a fraction or exponent, or an integer
    /// outside both integer ranges.
    Float(f64),
    /// A boolean.
    Bool(bool),
    /// A JSON `null`, as the writer gives a float that is not finite.
    Null,
    /// Withheld content; holds its byte count.
    Withheld(u64),
    /// An array or another object.
    Other,
}

/// Whether a node is a span with a duration or a point event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// A span, from a `start` record and its `end` record.
    Span,
    /// A point event, from an `event` record.
    Event,
}

/// One span or event of a [`SpanTree`], with its children in start order.
///
/// Built by [`read_jsonl`](super::read_jsonl); read it through the getters.
#[derive(Clone, Debug)]
pub struct Node {
    kind: NodeKind,
    category: Trace,
    level: Level,
    name: String,
    span: u64,
    parent: u64,
    start_us: u64,
    end_us: Option<u64>,
    dur_us: Option<u64>,
    ok: Option<bool>,
    err: Option<String>,
    fields: Vec<(String, FieldValue)>,
    children: Vec<usize>,
}

impl Node {
    /// Returns whether this node is a span or an event.
    pub fn kind(&self) -> NodeKind {
        self.kind
    }

    /// Returns the category.
    pub fn category(&self) -> Trace {
        self.category
    }

    /// Returns the level.
    ///
    /// A span that ended without success is [`Level::Error`]. A record with
    /// no level, or with one this release does not know, is [`Level::Info`].
    pub fn level(&self) -> Level {
        self.level
    }

    /// Returns the span or event name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the span id, 0 for an event.
    pub fn span_id(&self) -> u64 {
        self.span
    }

    /// Returns the parent span id, 0 at the root.
    pub fn parent_id(&self) -> u64 {
        self.parent
    }

    /// Returns the start time in microseconds since the Unix epoch.
    pub fn start_us(&self) -> u64 {
        self.start_us
    }

    /// Returns the end time, `None` for an event or an open span.
    pub fn end_us(&self) -> Option<u64> {
        self.end_us
    }

    /// Returns the duration in microseconds when the span ended.
    pub fn dur_us(&self) -> Option<u64> {
        self.dur_us
    }

    /// Returns whether the span ended without error; `None` while open.
    pub fn ok(&self) -> Option<bool> {
        self.ok
    }

    /// Returns the error text of a failed span.
    pub fn err(&self) -> Option<&str> {
        self.err.as_deref()
    }

    /// Returns the start fields followed by the end fields.
    pub fn fields(&self) -> &[(String, FieldValue)] {
        &self.fields
    }

    /// Returns the last value written under `key`.
    pub fn field(&self, key: &str) -> Option<&FieldValue> {
        self.fields
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    /// Returns the indexes of the children, in start order.
    pub fn children(&self) -> &[usize] {
        &self.children
    }

    /// Returns whether this is a span whose end record never came.
    pub fn is_open(&self) -> bool {
        self.kind == NodeKind::Span && self.end_us.is_none()
    }
}

/// Every span and event of a trace file as a tree, plus counters for
/// every line or limit the reader refused.
///
/// Built by [`read_jsonl`](super::read_jsonl). It gives the roots, nodes by
/// index, per-category counts and the time range.
#[derive(Clone, Debug, Default)]
pub struct SpanTree {
    name: Option<String>,
    trace_id: Option<String>,
    nodes: Vec<Node>,
    roots: Vec<usize>,
    counts: [u64; Trace::ALL.len()],
    range_us: Option<(u64, u64)>,
    pub(super) bad_lines: u64,
    pub(super) oversized_lines: u64,
    pub(super) deep_lines: u64,
    pub(super) record_limit_hit: bool,
    pub(super) bytes_limit_hit: bool,
    pub(super) kept_bytes: u64,
    dropped_fields: u64,
    cut_values: u64,
    sessions: u64,
    unmatched_ends: u64,
    truncated: bool,
    footer: Option<(u64, u64)>,
    links: Links,
}

impl SpanTree {
    /// Returns the trace name from the header.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the trace id from the header, 16 hex characters.
    pub fn trace_id(&self) -> Option<&str> {
        self.trace_id.as_deref()
    }

    /// Returns the indexes of the root nodes, in start order.
    pub fn roots(&self) -> &[usize] {
        &self.roots
    }

    /// Returns the node at `index`, from [`SpanTree::roots`] or
    /// [`Node::children`].
    ///
    /// # Panics
    ///
    /// Panics when `index` is not an index this tree gave out.
    pub fn node(&self, index: usize) -> &Node {
        &self.nodes[index]
    }

    /// Returns every node in file order.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// Returns how many spans and events have category `t`.
    pub fn count(&self, t: Trace) -> u64 {
        self.counts[t.index()]
    }

    /// Returns the first and last timestamp in microseconds, if any node.
    pub fn time_range_us(&self) -> Option<(u64, u64)> {
        self.range_us
    }

    /// Returns how many lines were not valid records.
    pub fn bad_lines(&self) -> u64 {
        self.bad_lines
    }

    /// Returns how many lines were longer than the line limit.
    pub fn oversized_lines(&self) -> u64 {
        self.oversized_lines
    }

    /// Returns how many lines nested deeper than the depth limit.
    pub fn deep_lines(&self) -> u64 {
        self.deep_lines
    }

    /// Returns whether reading stopped at the record limit.
    pub fn record_limit_hit(&self) -> bool {
        self.record_limit_hit
    }

    /// Returns whether reading stopped at the memory budget
    /// ([`ViewLimits::with_bytes_max`](super::ViewLimits::with_bytes_max)).
    pub fn bytes_limit_hit(&self) -> bool {
        self.bytes_limit_hit
    }

    /// Returns how many fields past 32 per record were dropped, and how
    /// many names, error texts and string values were cut to the writer's
    /// limits (64 bytes for keys, 16 KiB for text).
    pub fn dropped_and_cut(&self) -> (u64, u64) {
        (self.dropped_fields, self.cut_values)
    }

    /// Returns how many trace sessions the file holds: a header with a
    /// new trace id starts one, so appended runs count separately.
    pub fn sessions(&self) -> u64 {
        self.sessions
    }

    /// Returns how many end records matched no start.
    pub fn unmatched_ends(&self) -> u64 {
        self.unmatched_ends
    }

    /// Returns how many spans never ended.
    pub fn open_spans(&self) -> u64 {
        self.nodes.iter().filter(|n| n.is_open()).count() as u64
    }

    /// Returns whether the writer stopped at its byte limit.
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Returns the dropped-field and cut-string counts summed over every
    /// footer, so sessions appended to one file add up; `None` without one.
    pub fn footer_counts(&self) -> Option<(u64, u64)> {
        self.footer
    }

    pub(super) fn apply(&mut self, record: Json) -> Result<(), ()> {
        let Json::Obj(fields) = record else {
            return Err(());
        };
        let rec = Record(&fields);
        match rec.str("t")? {
            "header" => {
                let name = rec.str("name")?;
                let trace = rec.str("trace")?;
                if trace == LOG_FILE_TRACE {
                    return Ok(());
                }
                if self.trace_id.as_deref() != Some(cut_to(trace, NAME_BYTES_MAX)) {
                    self.sessions += 1;
                }
                self.name = Some(self.cut(name, NAME_BYTES_MAX));
                self.trace_id = Some(self.cut(trace, NAME_BYTES_MAX));
            }
            "start" => self.add(&rec, NodeKind::Span)?,
            "event" => self.add(&rec, NodeKind::Event)?,
            "end" => self.end(&rec)?,
            "truncated" => self.truncated = true,
            "footer" => {
                let (dropped, cut) = self.footer.unwrap_or((0, 0));
                let more = (rec.num("dropped")?, rec.num("truncated")?);
                self.footer = Some((dropped.saturating_add(more.0), cut.saturating_add(more.1)));
            }
            _ => return Err(()),
        }
        Ok(())
    }

    fn add(&mut self, rec: &Record<'_>, kind: NodeKind) -> Result<(), ()> {
        let trace = rec.str("trace")?;
        let span = rec.num("span")?;
        let parent = rec.num("parent")?;
        let category: Trace = rec.str("cat")?.parse().map_err(|_| ())?;
        let start_us = rec.num("ts_us")?;
        if kind == NodeKind::Span && (span == 0 || self.links.span(trace, span).is_some()) {
            return Err(());
        }
        let name = rec.str("name")?;
        let name = self.cut(name, TEXT_BYTES_MAX);
        let fields = self.fields(rec);
        self.kept_bytes = self.kept_bytes.saturating_add(NODE_BYTES);
        self.nodes.push(Node {
            kind,
            category,
            level: rec.level().unwrap_or_default(),
            name,
            span,
            parent,
            start_us,
            end_us: None,
            dur_us: None,
            ok: None,
            err: None,
            fields,
            children: Vec::new(),
        });
        let id = (kind == NodeKind::Span).then_some(span);
        let linked = self.links.add(trace, id, parent);
        self.kept_bytes = self.kept_bytes.saturating_add(linked);
        self.counts[category.index()] += 1;
        self.widen(start_us);
        Ok(())
    }

    fn end(&mut self, rec: &Record<'_>) -> Result<(), ()> {
        let (trace, span) = (rec.str("trace")?, rec.num("span")?);
        let end_us = rec.num("ts_us")?;
        let dur_us = rec.num("dur_us")?;
        let ok = rec.bool("ok")?;
        let Some(index) = self.links.span(trace, span) else {
            self.unmatched_ends += 1;
            return Ok(());
        };
        if self.nodes[index].end_us.is_some() {
            return Err(());
        }
        let err = rec
            .str("err")
            .ok()
            .map(|text| self.cut(text, TEXT_BYTES_MAX));
        let fields = self.fields(rec);
        let node = &mut self.nodes[index];
        node.end_us = Some(end_us);
        node.dur_us = Some(dur_us);
        node.ok = Some(ok);
        node.level = if ok {
            rec.level().unwrap_or(node.level)
        } else {
            Level::Error
        };
        node.err = err;
        node.fields.extend(fields);
        self.widen(end_us);
        Ok(())
    }

    /// Places every node under its parent or among the roots, children in
    /// start order. Called once, after the last record.
    pub(super) fn link(&mut self) {
        for (index, up) in self.links.finish().into_iter().enumerate() {
            match up {
                Some(up) => self.nodes[up].children.push(index),
                None => self.roots.push(index),
            }
        }
        let starts: Vec<u64> = self.nodes.iter().map(|node| node.start_us).collect();
        for node in &mut self.nodes {
            node.children.sort_by_key(|&child| starts[child]);
        }
        let mut stack = self.roots.clone();
        let mut placed = 0;
        while let Some(index) = stack.pop() {
            placed += 1;
            stack.extend_from_slice(&self.nodes[index].children);
        }
        assert_eq!(placed, self.nodes.len(), "every node hangs from a root");
    }

    /// Copies `text` cut to `bytes_max` at a char boundary, counting the
    /// cut and the bytes kept.
    fn cut(&mut self, text: &str, bytes_max: usize) -> String {
        let kept = cut_to(text, bytes_max);
        if kept.len() < text.len() {
            self.cut_values += 1;
        }
        self.kept_bytes = self.kept_bytes.saturating_add(kept.len() as u64);
        kept.to_owned()
    }

    /// Returns at most 32 fields of `rec`, keys and string values cut to the
    /// writer's limits, counting what was dropped or cut.
    fn fields(&mut self, rec: &Record<'_>) -> Vec<(String, FieldValue)> {
        let Some(Json::Obj(raw)) = rec.get("fields") else {
            return Vec::new();
        };
        let kept_count = raw.len().min(FIELDS_PER_RECORD_MAX);
        self.dropped_fields += (raw.len() - kept_count) as u64;
        let mut fields = Vec::with_capacity(kept_count);
        for (key, value) in &raw[..kept_count] {
            let key = self.cut(key, KEY_BYTES_MAX);
            let value = match value {
                Json::Str(text) => FieldValue::Str(self.cut(text, TEXT_BYTES_MAX)),
                other => field_value(other),
            };
            self.kept_bytes = self.kept_bytes.saturating_add(FIELD_BYTES);
            fields.push((key, value));
        }
        assert!(fields.len() <= FIELDS_PER_RECORD_MAX);
        fields
    }

    fn widen(&mut self, ts_us: u64) {
        let (first, last) = self.range_us.unwrap_or((ts_us, ts_us));
        self.range_us = Some((first.min(ts_us), last.max(ts_us)));
    }
}

struct Record<'a>(&'a [(String, Json)]);

impl Record<'_> {
    fn get(&self, key: &str) -> Option<&Json> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn str(&self, key: &str) -> Result<&str, ()> {
        match self.get(key) {
            Some(Json::Str(text)) => Ok(text),
            _ => Err(()),
        }
    }

    fn num(&self, key: &str) -> Result<u64, ()> {
        match self.get(key) {
            Some(Json::UInt(n)) => Ok(*n),
            _ => Err(()),
        }
    }

    fn level(&self) -> Option<Level> {
        self.str("level").ok()?.parse().ok()
    }

    fn bool(&self, key: &str) -> Result<bool, ()> {
        match self.get(key) {
            Some(Json::Bool(b)) => Ok(*b),
            _ => Err(()),
        }
    }
}

fn field_value(value: &Json) -> FieldValue {
    match value {
        Json::Str(text) => FieldValue::Str(text.clone()),
        Json::Int(n) => FieldValue::Int(*n),
        Json::UInt(n) => FieldValue::UInt(*n),
        Json::Float(n) => FieldValue::Float(*n),
        Json::Bool(b) => FieldValue::Bool(*b),
        Json::Null => FieldValue::Null,
        Json::Obj(inner) => match inner.as_slice() {
            [(key, Json::UInt(bytes))] if key == "bytes" => FieldValue::Withheld(*bytes),
            _ => FieldValue::Other,
        },
        Json::Arr(_) => FieldValue::Other,
    }
}
