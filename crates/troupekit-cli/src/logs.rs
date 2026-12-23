use std::collections::VecDeque;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use troupekit_trace::Level;
use troupekit_trace::view::{FieldValue, Node, NodeKind, ViewLimits, read_jsonl};

use crate::args::LogsArgs;

/// A name or an error in a record: 16 KiB of characters that each escape to
/// 6 bytes, the writer's `...[cut N bytes]` mark and the quotes.
const TEXT_BYTES_MAX: usize = 6 * (16 << 10) + 37;
/// One field: its 64 byte key, escaped, its value, a colon and a comma.
const FIELD_BYTES_MAX: usize = 6 * 64 + 2 + TEXT_BYTES_MAX + 2;
/// The longest line the log writes: its 32 fields, one name or error and
/// less than 512 bytes of everything else.
const LINE_BYTES_MAX: usize = 32 * FIELD_BYTES_MAX + TEXT_BYTES_MAX + 512;
/// More than the values of any record; a line with more is not parsed, since
/// each value costs memory.
const VALUES_MAX: usize = 256;
const CHUNK_BYTES: usize = 64 << 10;
const TRACE_SCAN_BYTES_MAX: u64 = 16 << 20;
const OPEN_SPANS_MAX: usize = 4096;
const FIELDS_SHOWN_MAX: usize = 8;
const NAME_CHARS_MAX: usize = 120;
const VALUE_CHARS_MAX: usize = 80;
const REASON_CHARS_MAX: usize = 512;
const POLL: Duration = Duration::from_millis(250);
const TRACE_KEY: &str = "\"trace\":\"";
const END_PREFIX: &str = "{\"v\":1,\"t\":\"end\",";
const NO_TRACE: &str = "0000000000000000";

/// The order of two log files: time stamp, process id, part number.
type Key = (String, u64, u64);

/// Runs one `troupekit logs` call, writing records to stdout. A closed
/// stdout ends it successfully. Returns a message for exit code 1.
pub fn run(call: &LogsArgs) -> Result<(), String> {
    let named = call.path.clone().or_else(|| {
        std::env::var_os("TROUPEKIT_LOG_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    let place = named.unwrap_or_else(|| PathBuf::from("logs"));
    let (dir, path, key) = find(&place, call.path.is_some())?;
    let cannot_read = |e: io::Error| format!("cannot read {}: {e}", shown_path(&path));
    let (mut file, _) = open_regular(&path).map_err(cannot_read)?;
    let several = several_traces(&mut file).map_err(cannot_read)?;
    let mut printer = Printer::new(call.level, several);
    let mut out = BufWriter::new(io::stdout().lock());
    let result = if call.follow {
        follow(&dir, (file, key), &mut printer, &mut out)
    } else {
        print_once(file, &mut printer, &mut out)
    };
    match result {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => {
            Err(format!("cannot show {}: {e}", shown_path(&path)))
        }
        _ => Ok(()),
    }
}

/// Returns the folder to follow, the file to read and, when its name has the
/// log's shape, its place in the order. Only a file the user named may have
/// another name.
fn find(place: &Path, by_user: bool) -> Result<(PathBuf, PathBuf, Option<Key>), String> {
    if by_user && place.is_file() {
        let parent = place.parent().filter(|p| !p.as_os_str().is_empty());
        let dir = parent.unwrap_or(Path::new(".")).to_path_buf();
        let key = place.file_name().and_then(|n| n.to_str()).and_then(key_of);
        return Ok((dir, place.to_path_buf(), key));
    }
    let newest = match log_files(place) {
        Ok(files) => files.max_by(|a, b| a.0.cmp(&b.0)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            None
        }
        Err(e) => return Err(format!("cannot read {}: {e}", shown_path(place))),
    };
    match newest {
        Some((key, path)) => Ok((place.to_path_buf(), path, Some(key))),
        None => Err(format!(
            "no log in {}; turn logging on with .logging(true) or TROUPEKIT_LOG=info",
            shown_path(place)
        )),
    }
}

/// The regular files of `dir` that are named like a log. Links are skipped.
fn log_files(dir: &Path) -> io::Result<impl Iterator<Item = (Key, PathBuf)>> {
    let entries = std::fs::read_dir(dir)?;
    Ok(entries.filter_map(|entry| {
        let entry = entry.ok()?;
        let key = key_of(entry.file_name().to_str()?)?;
        entry
            .file_type()
            .ok()?
            .is_file()
            .then(|| (key, entry.path()))
    }))
}

/// Reads `troupekit-<stamp>-<pid>-<part>.jsonl`, the name the log gives.
fn key_of(name: &str) -> Option<Key> {
    let rest = name.strip_prefix("troupekit-")?.strip_suffix(".jsonl")?;
    let mut parts = rest.split('-');
    let (stamp, pid, part) = (parts.next()?, parts.next()?, parts.next()?);
    let shape = b"00000000T000000.000000Z";
    let shaped = stamp.len() == shape.len()
        && stamp.bytes().zip(shape).all(|(b, &want)| {
            if want == b'0' {
                b.is_ascii_digit()
            } else {
                b == want
            }
        });
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| text.parse::<u64>().ok()).flatten()
    };
    let key = (stamp.to_owned(), number(pid)?, number(part)?);
    (shaped && parts.next().is_none()).then_some(key)
}

/// The file the same process rolled over to after `key`, if any.
fn successor(dir: &Path, key: &Key) -> Option<(Key, PathBuf)> {
    log_files(dir)
        .ok()?
        .filter(|(next, _)| next.1 == key.1 && next.2 > key.2 && next.0 >= key.0)
        .min_by(|a, b| a.0.cmp(&b.0))
}

/// `O_NONBLOCK` of the targets std builds for, since this crate has no
/// `libc` edge: 4 on the BSD family, 0o4000 on Linux and Android. On any
/// other target it is 0, and a FIFO swapped in after the check can block.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const O_NONBLOCK: i32 = 0x0004;
/// `O_NONBLOCK` on Linux and Android for every architecture except the
/// MIPS, SPARC, Alpha and PA-RISC families, which number it differently.
/// Opening a FIFO with it returns at once instead of waiting for a writer.
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "s390x",
        target_arch = "loongarch64"
    )
))]
const O_NONBLOCK: i32 = 0o4000;
/// No known `O_NONBLOCK` value for this target, so open stays blocking.
/// The opened handle is still checked to be a regular file before reading.
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )),
    not(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "s390x",
            target_arch = "loongarch64"
        )
    ))
))]
const O_NONBLOCK: i32 = 0;

/// Opens `path` without waiting on a FIFO and refuses anything but a regular
/// file, judged on the opened handle.
fn open_regular(path: &Path) -> io::Result<(File, Metadata)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, O_NONBLOCK);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok((file, metadata))
}

fn shown_path(path: &Path) -> String {
    clean(&path.display().to_string(), REASON_CHARS_MAX)
}

/// Splits a byte stream into lines, holding at most `LINE_BYTES_MAX` of an
/// unfinished one.
#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
    too_long: bool,
}

impl Lines {
    /// Reads `source` to its end and calls `line` for every finished line,
    /// with `None` for one over the limit.
    fn read(
        &mut self,
        mut source: impl Read,
        mut line: impl FnMut(Option<&[u8]>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut chunk = vec![0; CHUNK_BYTES];
        loop {
            let count = match source.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(count) => count,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            for piece in chunk[..count].split_inclusive(|&b| b == b'\n') {
                let done = piece.ends_with(b"\n");
                let body = &piece[..piece.len() - usize::from(done)];
                if self.too_long || self.pending.len() + body.len() > LINE_BYTES_MAX {
                    self.too_long = true;
                    self.pending.clear();
                } else {
                    self.pending.extend_from_slice(body);
                }
                if done {
                    line((!self.too_long).then_some(self.pending.as_slice()))?;
                    self.pending.clear();
                    self.too_long = false;
                }
                assert!(self.pending.len() <= LINE_BYTES_MAX);
            }
        }
    }
}

fn trace_of(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once(TRACE_KEY)?;
    let id = rest.get(..16)?;
    id.bytes().all(|b| b.is_ascii_hexdigit()).then_some(id)
}

/// Tells whether a line separates more than `VALUES_MAX` values, counting
/// the commas outside strings.
fn too_many_values(line: &str) -> bool {
    let (mut inside, mut escaped, mut commas) = (false, false, 0usize);
    for byte in line.bytes() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if inside => escaped = true,
            b'"' => inside = !inside,
            b',' if !inside => commas += 1,
            _ => {}
        }
        if commas > VALUES_MAX {
            return true;
        }
    }
    false
}

/// Tells whether the start of `file` holds two trace ids, and rewinds it.
fn several_traces(file: &mut File) -> io::Result<bool> {
    let length = file.metadata()?.len().min(TRACE_SCAN_BYTES_MAX);
    let mut first: Option<String> = None;
    let mut several = false;
    Lines::default().read((&*file).take(length), |line| {
        let id = line
            .and_then(|line| std::str::from_utf8(line).ok())
            .and_then(trace_of)
            .filter(|&id| id != NO_TRACE);
        if let Some(id) = id {
            several |= first.get_or_insert_with(|| id.to_owned()) != id;
        }
        Ok(())
    })?;
    file.rewind()?;
    Ok(several)
}

fn print_once(file: File, printer: &mut Printer, out: &mut impl Write) -> io::Result<()> {
    let length = file.metadata()?.len();
    Lines::default().read(file.take(length), |line| printer.line(line, out))?;
    out.flush()?;
    printer.report_skipped();
    Ok(())
}

/// Prints the file, then whatever is appended to it or to the files the same
/// process rolls over to. Returns only on an error.
fn follow(
    dir: &Path,
    (mut file, mut key): (File, Option<Key>),
    printer: &mut Printer,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut lines = Lines::default();
    loop {
        let next = key.as_ref().and_then(|key| successor(dir, key));
        lines.read(&mut file, |line| printer.line(line, out))?;
        out.flush()?;
        printer.report_skipped();
        match next.and_then(|(key, path)| Some((key, open_regular(&path).ok()?.0))) {
            Some((next_key, next_file)) => {
                (file, key) = (next_file, Some(next_key));
                lines = Lines::default();
            }
            None => std::thread::sleep(POLL),
        }
    }
}

/// What the `end` record of a span does not repeat.
struct Start {
    id: (String, u64),
    what: String,
    fields: Vec<String>,
}

struct Printer {
    min: Level,
    several: bool,
    first_trace: Option<String>,
    open: VecDeque<Start>,
    skipped: u64,
    reported: u64,
}

impl Printer {
    fn new(min: Level, several: bool) -> Printer {
        Printer {
            min,
            several,
            first_trace: None,
            open: VecDeque::new(),
            skipped: 0,
            reported: 0,
        }
    }

    fn report_skipped(&mut self) {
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

    fn line(&mut self, line: Option<&[u8]>, out: &mut impl Write) -> io::Result<()> {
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
fn clean(text: &str, max: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn open_regular_refuses_a_fifo_without_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        let (send, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(open_regular(&path).is_err()));
        assert_eq!(answer.recv_timeout(Duration::from_secs(10)), Ok(true));
    }
}
