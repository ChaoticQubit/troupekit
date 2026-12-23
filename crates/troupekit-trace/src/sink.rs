use crate::record;
use std::collections::VecDeque;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

const MEMORY_CAPACITY_DEFAULT: usize = 100_000;
const MEMORY_BYTES_DEFAULT: usize = 64 * 1024 * 1024;
const MARKER_BYTES_MAX: u64 = 80;
const HEADER_LINE_BYTES_MAX: u64 = 64 * 1024;
const MAX_BYTES_DEFAULT: u64 = 256 * 1024 * 1024;
const FLUSH_EVERY_DEFAULT: u32 = 64;
const PATH_NAME_BYTES_MAX: usize = 64;

/// A destination for finished trace record lines.
///
/// Each call to [`TraceSink::write`] gets one JSON line without a trailing
/// newline. A sink never returns an error and never panics through the
/// caller. [`JsonlSink`], [`MemorySink`] and [`CallbackSink`] implement it.
pub trait TraceSink: Send + Sync {
    /// Takes one record line. Errors are counted by the sink, not returned.
    fn write(&self, line: &str);

    /// Pushes buffered lines to their destination. The default does nothing.
    /// Trace points made during a flush are suppressed, as during a write.
    fn flush(&self) {}
}

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Settings for [`JsonlSink::with_options`].
///
/// Defaults: refuse an existing file, stop at 256 MiB with one `truncated`
/// record inside the limit, flush every 64 records.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct JsonlOptions {
    append: bool,
    max_bytes: u64,
    flush_every: u32,
}

impl Default for JsonlOptions {
    fn default() -> JsonlOptions {
        JsonlOptions {
            append: false,
            max_bytes: MAX_BYTES_DEFAULT,
            flush_every: FLUSH_EVERY_DEFAULT,
        }
    }
}

impl JsonlOptions {
    /// Appends to an existing file instead of refusing it. It must be a
    /// regular file, not a symlink, FIFO or device, and be empty or start
    /// with a trace header line; it is made private (on Unix, group, other
    /// and special mode bits are cleared) before the first write. On Unix,
    /// a file with more than one hard link, a file whose mode this process
    /// may not set, and a path that names another file by the time it is
    /// open are refused.
    /// A file already at or over the byte limit opens stopped: nothing more
    /// is written to it.
    pub fn with_append(mut self, append: bool) -> JsonlOptions {
        self.append = append;
        self
    }

    /// Sets the byte limit of the file, the `truncated` record included.
    /// A limit too small for that record ends the file without it.
    pub fn with_max_bytes(mut self, max_bytes: u64) -> JsonlOptions {
        self.max_bytes = max_bytes;
        self
    }

    /// Flushes after this many records; 0 counts as 1.
    pub fn with_flush_every(mut self, flush_every: u32) -> JsonlOptions {
        self.flush_every = flush_every.max(1);
        self
    }
}

struct JsonlState {
    out: BufWriter<File>,
    written: u64,
    pending: u32,
    stopped: bool,
}

/// Writes record lines to a private JSON lines file.
///
/// The file is created with mode 0600 and missing folders with 0700 on
/// Unix. I/O errors are counted, never returned to the traced run; a
/// failed record write stops the sink, since its bytes on disk are unknown.
///
/// # Examples
///
/// ```no_run
/// use troupekit_trace::{JsonlOptions, JsonlSink};
///
/// let options = JsonlOptions::default().with_max_bytes(16 * 1024 * 1024);
/// let sink = JsonlSink::with_options("traces/run.jsonl", options)?;
/// assert_eq!(sink.errors(), 0);
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct JsonlSink {
    state: Mutex<JsonlState>,
    options: JsonlOptions,
    errors: AtomicU64,
    path: PathBuf,
}

impl JsonlSink {
    /// Creates `path` with the default options; an existing file is refused.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when `path` already exists
    /// ([`io::ErrorKind::AlreadyExists`]) or when its folders or the file
    /// cannot be created.
    pub fn create(path: impl AsRef<Path>) -> io::Result<JsonlSink> {
        JsonlSink::with_options(path, JsonlOptions::default())
    }

    /// Creates `path`, or with [`JsonlOptions::with_append`] set, opens it
    /// for appending.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when the missing folders or the file cannot be
    /// created or opened. Without append, an existing file fails with
    /// [`io::ErrorKind::AlreadyExists`]. With append, a path that is not a
    /// regular file, or on Unix one with more than one hard link or that
    /// changes while it is opened, fails with
    /// [`io::ErrorKind::InvalidInput`], a non-empty file that does not start
    /// with a trace header line fails with [`io::ErrorKind::InvalidData`],
    /// and making the file private or ending its last line can fail too.
    pub fn with_options(path: impl AsRef<Path>, options: JsonlOptions) -> io::Result<JsonlSink> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dirs(parent)?;
        }
        let mut file = open_private(&path, options.append)?;
        let written = prepare_existing(&mut file)?;
        let state = JsonlState {
            out: BufWriter::new(file),
            written,
            pending: 0,
            stopped: written >= options.max_bytes,
        };
        Ok(JsonlSink {
            state: Mutex::new(state),
            options,
            errors: AtomicU64::new(0),
            path,
        })
    }

    /// Returns the file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the number of I/O errors so far.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Returns the bytes in the file, buffered lines included.
    pub fn bytes_written(&self) -> u64 {
        locked(&self.state).written
    }

    fn count(&self, result: io::Result<()>) {
        if result.is_err() {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl TraceSink for JsonlSink {
    fn write(&self, line: &str) {
        let mut state = locked(&self.state);
        if state.stopped {
            return;
        }
        let size = line.len() as u64 + 1;
        let reserved = state.written.saturating_add(MARKER_BYTES_MAX + 1);
        if reserved.saturating_add(size) > self.options.max_bytes {
            state.stopped = true;
            let marker = record::truncated_from(line);
            let marker_size = marker.len() as u64 + 1;
            assert!(marker_size <= MARKER_BYTES_MAX + 1);
            if state.written + marker_size <= self.options.max_bytes {
                let result = writeln!(state.out, "{marker}").and_then(|()| state.out.flush());
                if result.is_ok() {
                    state.written += marker_size;
                }
                self.count(result);
            }
            assert!(state.written <= self.options.max_bytes);
            return;
        }
        let result = writeln!(state.out, "{line}");
        if result.is_err() {
            state.stopped = true;
            self.count(result);
            return;
        }
        state.written += size;
        state.pending += 1;
        if state.pending >= self.options.flush_every {
            state.pending = 0;
            let result = state.out.flush();
            self.count(result);
        }
        assert!(state.written <= self.options.max_bytes);
    }

    fn flush(&self) {
        let mut state = locked(&self.state);
        state.pending = 0;
        let result = state.out.flush();
        self.count(result);
    }
}

impl Drop for JsonlSink {
    fn drop(&mut self) {
        TraceSink::flush(self);
    }
}

#[cfg(unix)]
pub(crate) fn create_private_dirs(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
pub(crate) fn create_private_dirs(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

fn open_private(path: &Path, append: bool) -> io::Result<File> {
    if !append {
        return private_options().write(true).create_new(true).open(path);
    }
    if let Ok(found) = std::fs::symlink_metadata(path) {
        refuse_unless_regular(&found)?;
    }
    let file = open_append(path)?;
    check_opened(&file, path)?;
    Ok(file)
}

fn private_options() -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn open_append(path: &Path) -> io::Result<File> {
    private_options()
        .read(true)
        .append(true)
        .create_new(true)
        .open(path)
        .or_else(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => private_options().read(true).append(true).open(path),
            _ => Err(error),
        })
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why)
}

fn refuse_unless_regular(found: &Metadata) -> io::Result<()> {
    if found.file_type().is_symlink() {
        return Err(refused("trace file is a symlink"));
    }
    if !found.is_file() {
        return Err(refused("trace file is not a regular file"));
    }
    Ok(())
}

/// Refuses an opened file that is not the regular file `path` names now,
/// or that has more than one hard link.
#[cfg(unix)]
fn check_opened(file: &File, path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let opened = file.metadata()?;
    let named = std::fs::symlink_metadata(path)?;
    refuse_unless_regular(&opened)?;
    refuse_unless_regular(&named)?;
    if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
        return Err(refused("trace file changed while it was opened"));
    }
    if opened.nlink() != 1 {
        return Err(refused("trace file has more than one hard link"));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_opened(_file: &File, _path: &Path) -> io::Result<()> {
    Ok(())
}

/// Checks a file opened for appending before the first write: an existing
/// file must be empty or start with a trace header line and is made
/// private, and a last line without its newline gets one, so no new record joins it.
/// Returns the file length after the fix.
fn prepare_existing(file: &mut File) -> io::Result<u64> {
    let len = file.metadata()?.len();
    if len == 0 {
        make_private(file)?;
        return Ok(0);
    }
    let mut first = String::new();
    BufReader::new(Read::by_ref(file).take(HEADER_LINE_BYTES_MAX)).read_line(&mut first)?;
    if !(first.starts_with("{\"v\":") && first.contains(",\"t\":\"header\",")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "existing file is not a trace",
        ));
    }
    make_private(file)?;
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(len);
    }
    file.write_all(b"\n")?;
    Ok(len + 1)
}

#[cfg(unix)]
fn make_private(file: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = file.metadata()?.permissions().mode();
    file.set_permissions(std::fs::Permissions::from_mode(mode & 0o700))
}

#[cfg(not(unix))]
fn make_private(_file: &File) -> io::Result<()> {
    Ok(())
}

/// Keeps the newest record lines in memory, dropping the oldest past its
/// capacity (default 100 000 lines) or its byte limit (default 64 MiB),
/// and counting what it dropped.
///
/// Read the lines back with [`MemorySink::lines`] and the count with
/// [`MemorySink::dropped`].
pub struct MemorySink {
    lines: Mutex<MemoryLines>,
    capacity: usize,
    max_bytes: usize,
    dropped: AtomicU64,
}

struct MemoryLines {
    lines: VecDeque<String>,
    bytes: usize,
}

impl Default for MemorySink {
    fn default() -> MemorySink {
        MemorySink::new(MEMORY_CAPACITY_DEFAULT)
    }
}

impl MemorySink {
    /// Returns an empty sink holding at most `capacity` lines; 0 counts as 1.
    pub fn new(capacity: usize) -> MemorySink {
        let capacity = capacity.max(1);
        MemorySink {
            lines: Mutex::new(MemoryLines {
                lines: VecDeque::new(),
                bytes: 0,
            }),
            capacity,
            max_bytes: MEMORY_BYTES_DEFAULT,
            dropped: AtomicU64::new(0),
        }
    }

    /// Sets the byte limit of the kept lines; 0 counts as 1. A line longer
    /// than the limit is dropped and counted.
    pub fn with_max_bytes(mut self, max_bytes: usize) -> MemorySink {
        self.max_bytes = max_bytes.max(1);
        self
    }

    /// Returns a copy of the kept lines, oldest first.
    pub fn lines(&self) -> Vec<String> {
        locked(&self.lines).lines.iter().cloned().collect()
    }

    /// Returns how many lines were dropped.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Returns the line capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the byte limit.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

impl TraceSink for MemorySink {
    fn write(&self, line: &str) {
        if line.len() > self.max_bytes {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut kept = locked(&self.lines);
        while kept.lines.len() == self.capacity || kept.bytes + line.len() > self.max_bytes {
            let old = kept
                .lines
                .pop_front()
                .expect("a line over the limit was refused");
            kept.bytes -= old.len();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        kept.bytes += line.len();
        kept.lines.push_back(line.to_owned());
        assert!(kept.lines.len() <= self.capacity);
        assert!(kept.bytes <= self.max_bytes);
    }
}

type Callback = Box<dyn Fn(&str) + Send + Sync>;

/// Hands every record line to a callback. A panic in the callback is
/// caught, counted and disables the sink, so it never fails the run.
pub struct CallbackSink {
    callback: Callback,
    disabled: AtomicBool,
    panics: AtomicU64,
}

impl CallbackSink {
    /// Returns a sink that calls `callback` with each line.
    pub fn new(callback: impl Fn(&str) + Send + Sync + 'static) -> CallbackSink {
        CallbackSink {
            callback: Box::new(callback),
            disabled: AtomicBool::new(false),
            panics: AtomicU64::new(0),
        }
    }

    /// Returns how many times the callback panicked.
    pub fn panics(&self) -> u64 {
        self.panics.load(Ordering::Relaxed)
    }

    /// Returns whether a panic disabled the sink.
    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Relaxed)
    }
}

impl TraceSink for CallbackSink {
    fn write(&self, line: &str) {
        if self.is_disabled() {
            return;
        }
        if catch_unwind(AssertUnwindSafe(|| (self.callback)(line))).is_err() {
            self.disabled.store(true, Ordering::Relaxed);
            self.panics.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Returns the default trace file path: `$TROUPEKIT_TRACE_DIR` or
/// `./traces`, file `<name>-<trace id>.jsonl`. Bytes of `name` outside
/// `[a-z0-9_-]` become `_`; the name is cut to 64 bytes, empty is `trace`.
pub fn default_trace_path(name: &str, trace_id: u64) -> PathBuf {
    let dir = std::env::var_os("TROUPEKIT_TRACE_DIR")
        .map_or_else(|| PathBuf::from("traces"), PathBuf::from);
    dir.join(format!("{}-{trace_id:016x}.jsonl", file_stem(name)))
}

fn file_stem(name: &str) -> String {
    if name.is_empty() {
        return "trace".to_owned();
    }
    let stem: String = name
        .bytes()
        .take(PATH_NAME_BYTES_MAX)
        .map(|b| match b {
            b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' => char::from(b),
            _ => '_',
        })
        .collect();
    assert!(stem.len() <= PATH_NAME_BYTES_MAX);
    assert!(!stem.contains(['/', '\\', '.']));
    stem
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn an_opened_file_must_be_the_one_the_path_names() {
        let name = format!("troupekit-trace-opened-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let (path, other) = (dir.join("t.jsonl"), dir.join("other.jsonl"));
        std::fs::write(&path, "").unwrap();
        std::fs::write(&other, "").unwrap();
        let file = File::open(&path).unwrap();
        assert!(check_opened(&file, &path).is_ok());
        std::fs::rename(&other, &path).unwrap();
        let kind = check_opened(&file, &path).err().map(|error| error.kind());
        assert_eq!(kind, Some(io::ErrorKind::InvalidInput));
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &path).unwrap();
        assert!(check_opened(&file, &path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opening_for_append_creates_nothing_through_a_link() {
        let name = format!("troupekit-trace-append-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let (link, target) = (dir.join("t.jsonl"), dir.join("elsewhere"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_append(&link).is_err());
        assert!(!target.exists());
        std::fs::write(&target, "kept").unwrap();
        assert!(open_append(&target).is_ok());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_write_stops_the_sink_without_charging_bytes() {
        let full = OpenOptions::new().append(true).open("/dev/full").unwrap();
        let state = JsonlState {
            out: BufWriter::new(full),
            written: 0,
            pending: 0,
            stopped: false,
        };
        let sink = JsonlSink {
            state: Mutex::new(state),
            options: JsonlOptions::default(),
            errors: AtomicU64::new(0),
            path: PathBuf::from("/dev/full"),
        };
        sink.write(&"x".repeat(64 * 1024));
        assert!(sink.errors() >= 1);
        assert_eq!(sink.bytes_written(), 0);
        sink.write("{}");
        assert_eq!(sink.bytes_written(), 0);
    }
}
