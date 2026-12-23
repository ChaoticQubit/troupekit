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
const LIST_TRIES_MAX: usize = 16;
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

/// A log file seen in a folder, with its owner's user id.
struct Found {
    key: Key,
    path: PathBuf,
    owner: u32,
}

/// Runs one `troupekit logs` call, writing records to stdout. A closed
/// stdout ends it successfully. Returns a message for exit code 1.
pub fn run(call: &LogsArgs) -> Result<(), String> {
    let named = call.path.clone().or_else(|| {
        std::env::var_os("TROUPEKIT_LOG_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    let place = named.unwrap_or_else(|| PathBuf::from("logs"));
    let Opened {
        dir,
        path,
        key,
        mut file,
    } = find(&place, call.path.is_some())?;
    announce(&path);
    let several =
        several_traces(&mut file).map_err(|e| format!("cannot read {}: {e}", shown_path(&path)))?;
    let mut printer = Printer::new(call.level, several);
    let mut out = BufWriter::new(io::stdout().lock());
    let result = if call.follow {
        follow(&dir, (file, path, key), &mut printer, &mut out)
    } else {
        print_once(file, &mut printer, &mut out).map_err(cannot("show", &path))
    };
    match result {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// Says what could not be done to `path`, keeping the error's kind.
fn cannot(verb: &str, path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    move |e| {
        let text = format!("cannot {verb} {}: {e}", shown_path(path));
        io::Error::new(e.kind(), text)
    }
}

/// The file to read, already open, the folder to follow and, when the file's
/// name has the log's shape, its place in the order.
struct Opened {
    dir: PathBuf,
    path: PathBuf,
    key: Option<Key>,
    file: File,
}

/// Opens the file `place` names, or the newest log in it. Only a file the
/// user named may have a name of another shape.
fn find(place: &Path, by_user: bool) -> Result<Opened, String> {
    if by_user && place.is_file() {
        let parent = place.parent().filter(|p| !p.as_os_str().is_empty());
        let (file, _) = open_regular(place)
            .map_err(cannot("read", place))
            .map_err(|e| e.to_string())?;
        return Ok(Opened {
            dir: parent.unwrap_or(Path::new(".")).to_path_buf(),
            path: place.to_path_buf(),
            key: place.file_name().and_then(|n| n.to_str()).and_then(key_of),
            file,
        });
    }
    let me = current_user().map_err(|e| format!("cannot tell the current user: {e}"))?;
    match open_newest(|| log_files(place), place, me).map_err(|e| e.to_string())? {
        Some((found, file)) => Ok(Opened {
            dir: place.to_path_buf(),
            path: found.path,
            key: Some(found.key),
            file,
        }),
        None => Err(format!(
            "no log in {}; turn logging on with .logging(true) or TROUPEKIT_LOG=info",
            shown_path(place)
        )),
    }
}

/// Opens the newest file `list` finds in `place`, listing again when that
/// file is gone by the time it is opened.
fn open_newest(
    mut list: impl FnMut() -> io::Result<Vec<Found>>,
    place: &Path,
    me: u32,
) -> io::Result<Option<(Found, File)>> {
    for _ in 0..LIST_TRIES_MAX {
        let files = match list() {
            Ok(files) => files,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Vec::new()
            }
            Err(e) => return Err(cannot("read", place)(e)),
        };
        let Some(found) = newest(files.into_iter(), me) else {
            return Ok(None);
        };
        match open_regular(&found.path) {
            Ok((file, _)) => return Ok(Some((found, file))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(cannot("read", &found.path)(e)),
        }
    }
    let gone = io::Error::other("its files keep disappearing");
    Err(cannot("read", place)(gone))
}

/// The regular files of `dir` that are named like a log. Links are skipped.
fn log_files(dir: &Path) -> io::Result<Vec<Found>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(key) = entry.file_name().to_str().and_then(key_of) else {
            continue;
        };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if metadata.is_file() {
            files.push(Found {
                key,
                path: entry.path(),
                owner: owner_of(&metadata),
            });
        }
    }
    Ok(files)
}

#[cfg(unix)]
fn owner_of(metadata: &Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::uid(metadata)
}

#[cfg(not(unix))]
fn owner_of(_: &Metadata) -> u32 {
    0
}

/// The user id this process runs as, read from a socket it makes, since std
/// has no call for it.
#[cfg(unix)]
fn current_user() -> io::Result<u32> {
    let (end, _) = std::os::unix::net::UnixStream::pair()?;
    let socket = File::from(std::os::fd::OwnedFd::from(end));
    Ok(owner_of(&socket.metadata()?))
}

#[cfg(not(unix))]
fn current_user() -> io::Result<u32> {
    Ok(0)
}

/// Picks the newest file of the user `me` or of root, and another user's
/// only when there is none, so a name planted in a shared folder does not
/// take the log's place. Only numeric owner ids are compared, those of the
/// files with the process's own and with 0; the folder's owner plays no part.
/// Systems other than Unix have no owner check.
fn newest(files: impl Iterator<Item = Found>, me: u32) -> Option<Found> {
    let trusted = |found: &Found| found.owner == me || found.owner == 0;
    files.max_by(|a, b| (trusted(a), &a.key).cmp(&(trusted(b), &b.key)))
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
    (shaped && real_time(stamp) && parts.next().is_none()).then_some(key)
}

/// Tells whether a stamp of the log's shape names a date and time that
/// exist.
fn real_time(stamp: &str) -> bool {
    let at = |from: usize, to: usize| stamp[from..to].parse::<u32>().unwrap_or(u32::MAX);
    let (year, month, day) = (at(0, 4), at(4, 6), at(6, 8));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u32::from(leap),
        _ => 0,
    };
    (1..=days).contains(&day) && at(9, 11) < 24 && at(11, 13) < 60 && at(13, 15) < 60
}

/// Tells whether `next` is a later part of the process that wrote `key`.
fn follows(next: &Key, key: &Key) -> bool {
    next.1 == key.1 && next.2 > key.2 && next.0 >= key.0
}

/// The files of `files` that carry on from `key`, oldest first: those of the
/// same owner id as the open file, which has `owner`.
fn successors(files: impl Iterator<Item = Found>, key: &Key, owner: u32) -> VecDeque<Found> {
    let carries_on = |found: &Found| found.owner == owner && follows(&found.key, key);
    let mut next: Vec<Found> = files.filter(carries_on).collect();
    next.sort_by(|a, b| a.key.cmp(&b.key));
    next.into()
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

/// Names on stderr a file that is read, so a wrong one is seen.
fn announce(path: &Path) {
    let path = clean(&path.display().to_string(), usize::MAX);
    let _ = writeln!(io::stderr(), "troupekit: reading {path}");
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
/// process rolls over to. The folder is listed again only when the last
/// listing is used up. Returns only on an error.
fn follow(
    dir: &Path,
    (mut file, mut path, mut key): (File, PathBuf, Option<Key>),
    printer: &mut Printer,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut lines = Lines::default();
    let mut waiting = VecDeque::new();
    loop {
        let owner = owner_of(&file.metadata().map_err(cannot("read", &path))?);
        let listed = match &key {
            Some(key) if waiting.is_empty() => {
                log_files(dir).map(|files| waiting = successors(files.into_iter(), key, owner))
            }
            _ => Ok(()),
        };
        lines
            .read(&mut file, |line| printer.line(line, out))
            .and_then(|()| out.flush())
            .map_err(cannot("show", &path))?;
        printer.report_skipped();
        listed.map_err(cannot("list", dir))?;
        match open_next(&mut waiting, key.as_ref(), owner)? {
            Some((next_file, next)) => {
                announce(&next.path);
                (file, path, key) = (next_file, next.path, Some(next.key));
                lines = Lines::default();
            }
            None => std::thread::sleep(POLL),
        }
    }
}

/// Opens the first of `waiting` that still carries on from `key` and belongs
/// to `owner`. A file that is gone ends the listing, so it is made again.
fn open_next(
    waiting: &mut VecDeque<Found>,
    key: Option<&Key>,
    owner: u32,
) -> io::Result<Option<(File, Found)>> {
    while let Some(next) = waiting.pop_front() {
        if !key.is_some_and(|key| follows(&next.key, key)) {
            continue;
        }
        match open_regular(&next.path) {
            Ok((file, metadata)) if owner_of(&metadata) == owner => return Ok(Some((file, next))),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => waiting.clear(),
            Err(e) => return Err(cannot("read", &next.path)(e)),
        }
    }
    Ok(None)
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

    fn found(day: u32, part: u64, owner: u32) -> Found {
        let name = format!("troupekit-202601{day:02}T000000.000000Z-7-{part}.jsonl");
        Found {
            key: key_of(&name).unwrap(),
            path: name.into(),
            owner,
        }
    }

    #[test]
    fn the_newest_file_of_this_user_or_root_wins_over_another_users() {
        let part = |files: Vec<Found>| newest(files.into_iter(), 501).unwrap().key.2;
        assert_eq!(part(vec![found(1, 0, 501), found(2, 1, 502)]), 0);
        assert_eq!(part(vec![found(1, 0, 0), found(2, 1, 502)]), 0);
        assert_eq!(part(vec![found(1, 0, 0), found(2, 1, 501)]), 1);
        assert_eq!(part(vec![found(1, 0, 502), found(2, 1, 503)]), 1);
    }

    #[test]
    fn only_a_file_of_the_same_owner_carries_on() {
        let files = vec![found(2, 1, 502), found(4, 3, 501), found(3, 2, 501)];
        let next = successors(files.into_iter(), &found(1, 0, 501).key, 501);
        let parts: Vec<u64> = next.iter().map(|found| found.key.2).collect();
        assert_eq!(parts, [2, 3]);
    }

    #[test]
    fn the_newest_file_is_looked_for_again_when_it_is_gone_before_the_open() {
        let tmp = tempfile::tempdir().unwrap();
        let kept = tmp.path().join("kept");
        std::fs::write(&kept, "").unwrap();
        let mut listings = [tmp.path().join("gone"), kept.clone()].into_iter();
        let list = || {
            let mut file = found(1, 0, 501);
            file.path = listings.next().unwrap();
            Ok(vec![file])
        };
        let opened = open_newest(list, tmp.path(), 501).unwrap();
        assert_eq!(opened.map(|(found, _)| found.path), Some(kept));
    }

    #[cfg(unix)]
    #[test]
    fn the_current_user_owns_the_files_it_makes() {
        let file = tempfile::tempfile().unwrap();
        let owner = owner_of(&file.metadata().unwrap());
        assert_eq!(current_user().unwrap(), owner);
    }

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
