mod queue;
mod stderr;
mod waits;

use crate::error::TraceError;
use crate::level::Level;
use crate::sink::{create_private_dirs, locked};
use crate::view::escape;
use queue::Queue;
use std::ffi::OsString;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use stderr::{say, say_once};

const FILE_BYTES_MAX: u64 = 16 * 1024 * 1024;
const DIR_BYTES_MAX: u64 = 128 * 1024 * 1024;
const FILES_MAX: usize = 200;
const NAME_TRIES_MAX: u32 = 16;
const REASON_BYTES_MAX: usize = 512;
const PREFIX: &str = "troupekit-";
const SUFFIX: &str = ".jsonl";
const STAMP_SHAPE: &[u8] = b"00000000T000000.000000Z";
const OFF_WORDS: [&str; 4] = ["0", "false", "no", "none"];
const FIRST_LINE: &str =
    "{\"v\":1,\"t\":\"header\",\"trace\":\"0000000000000000\",\"name\":\"troupekit-log\",";
/// The chain of logs, one for each process, which holds the chosen folder.
static FIRST: OnceLock<Box<Slot>> = OnceLock::new();

/// The least severe [`Level`] the process-wide log keeps, or nothing.
///
/// Given to [`TracerBuilder::log`](crate::TracerBuilder::log). The default
/// is [`LogLevel::Info`]. [`FromStr`] reads `off`, `error`, `warn`, `info`
/// or `debug`, ignoring case and surrounding spaces.
///
/// # Examples
///
/// ```
/// use troupekit_trace::LogLevel;
///
/// assert_eq!("warn".parse::<LogLevel>()?, LogLevel::Warn);
/// assert_eq!(LogLevel::default(), LogLevel::Info);
/// # Ok::<(), troupekit_trace::TraceError>(())
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LogLevel {
    /// Nothing is logged.
    Off,
    /// Only failures.
    Error,
    /// Failures and warnings.
    Warn,
    /// Everything but debugging detail.
    #[default]
    Info,
    /// Everything.
    Debug,
}

impl LogLevel {
    /// Reads `TROUPEKIT_LOG`.
    ///
    /// `0`, `false`, `no` and `none` mean `off`, ignoring case and
    /// surrounding spaces like the five levels. Returns `None` when the
    /// variable is unset or empty, and also when it holds any other word, so
    /// the caller's default applies. The first such wrong value of the
    /// process writes one warning to stderr.
    pub fn from_env() -> Option<LogLevel> {
        static WARNED: AtomicBool = AtomicBool::new(false);
        let value = std::env::var_os("TROUPEKIT_LOG").filter(|value| !value.is_empty())?;
        let text = value.to_string_lossy();
        let word = text.trim();
        let level = if OFF_WORDS.iter().any(|off| word.eq_ignore_ascii_case(off)) {
            Some(LogLevel::Off)
        } else {
            word.parse().ok()
        };
        if level.is_none() && !WARNED.swap(true, Ordering::Relaxed) {
            say_once(&format!(
                "troupekit: TROUPEKIT_LOG is `{}`, not off, error, warn, info or debug; \
                 using the default",
                escape(&text)
            ));
        }
        level
    }

    /// The level of a run stepped outside any trace scope, whose code gave
    /// none: [`LogLevel::from_env`], else [`LogLevel::Off`].
    pub fn for_process() -> LogLevel {
        LogLevel::from_env().unwrap_or(LogLevel::Off)
    }

    pub(crate) fn min(self) -> Option<Level> {
        match self {
            LogLevel::Off => None,
            LogLevel::Error => Some(Level::Error),
            LogLevel::Warn => Some(Level::Warn),
            LogLevel::Info => Some(Level::Info),
            LogLevel::Debug => Some(Level::Debug),
        }
    }
}

impl FromStr for LogLevel {
    type Err = TraceError;

    fn from_str(text: &str) -> Result<LogLevel, TraceError> {
        let word = text.trim();
        if word.eq_ignore_ascii_case("off") {
            return Ok(LogLevel::Off);
        }
        Ok(match word.to_ascii_lowercase().parse::<Level>()? {
            Level::Debug => LogLevel::Debug,
            Level::Info => LogLevel::Info,
            Level::Warn => LogLevel::Warn,
            Level::Error => LogLevel::Error,
        })
    }
}

/// Names the folder of this process's log.
///
/// A non-empty `TROUPEKIT_LOG_DIR` still wins, so whoever runs a program can
/// redirect its log: the call then succeeds and changes nothing. Otherwise
/// the log goes to `dir`, which is made absolute now, so a later change of
/// the current folder does not move it. Nothing is opened or created until
/// the first record. The folder is set once, and a forked child inherits it.
///
/// Call this before the first agent or graph is built. On iOS and Android
/// nothing is written without it. Give a folder private to the app and left
/// out of backups, because the log names tools, agents and models.
///
/// # Errors
///
/// [`TraceError::EmptyLogDir`] for an empty path,
/// [`TraceError::UnresolvedLogDir`] when a relative path cannot be made
/// absolute, and [`TraceError::LogDirInUse`] when the process already has
/// another folder, or wrote its first record on a phone without one.
///
/// # Examples
///
/// ```no_run
/// troupekit_trace::set_log_dir("/data/app/no_backup/troupekit")?;
/// # Ok::<(), troupekit_trace::TraceError>(())
/// ```
pub fn set_log_dir(dir: impl Into<PathBuf>) -> Result<(), TraceError> {
    let dir = dir.into();
    if dir.as_os_str().is_empty() {
        return Err(TraceError::EmptyLogDir);
    }
    if env_dir().is_some() {
        return Ok(());
    }
    let dir = std::path::absolute(dir).map_err(|_| TraceError::UnresolvedLogDir)?;
    claim(&FIRST, process_id(), dir)
}

/// Makes the absolute `dir` the log's folder, unless it already has another.
/// Whoever sets the first slot decides, a record or a caller.
fn claim(first: &OnceLock<Box<Slot>>, process: u32, dir: PathBuf) -> Result<(), TraceError> {
    let chosen = slot(first, process, || Folder {
        dir: Some(dir.clone()),
        default_dir: false,
    });
    if chosen.folder.dir.as_ref() == Some(&dir) {
        Ok(())
    } else {
        Err(TraceError::LogDirInUse)
    }
}

fn env_dir() -> Option<OsString> {
    std::env::var_os("TROUPEKIT_LOG_DIR").filter(|dir| !dir.is_empty())
}

fn process_id() -> u32 {
    if cfg!(unix) { std::process::id() } else { 0 }
}

/// The folder nobody named. A phone app has none: its current folder is not
/// its own.
fn default_dir(target_os: &str) -> Option<&'static str> {
    (!matches!(target_os, "ios" | "android")).then_some("logs")
}

/// The folder of a log whose first record comes before any call to
/// [`set_log_dir`].
fn unclaimed_folder(named: Option<OsString>, target_os: &str) -> Folder {
    let default = named.is_none();
    let dir = named
        .map(PathBuf::from)
        .or_else(|| default_dir(target_os).map(PathBuf::from));
    Folder {
        dir: dir.map(|dir| std::path::absolute(&dir).unwrap_or(dir)),
        default_dir: default,
    }
}

/// Whether the log has no folder, or would choose none now. Chooses nothing.
fn folderless(first: &OnceLock<Box<Slot>>, named: impl FnOnce() -> bool, target_os: &str) -> bool {
    first.get().map_or_else(
        || !named() && default_dir(target_os).is_none(),
        |slot| slot.folder.dir.is_none(),
    )
}

/// Queues `line` for this process's log, after `header()` when the log has not
/// had it, so no other record of the trace comes first. `headed` keeps the
/// generation of the log that got the header last. An `urgent` line, a warning
/// or an error, is written when this returns unless the disk is slow. Returns
/// `false` when the queue had no room and the line is dropped.
pub(crate) fn write_headed(
    headed: &AtomicU32,
    header: impl FnOnce() -> String,
    line: &str,
    urgent: bool,
) -> bool {
    let slot = slot(&FIRST, process_id(), || {
        unclaimed_folder(env_dir(), std::env::consts::OS)
    });
    slot.since.get_or_init(SystemTime::now);
    let to = (slot.generation, headed);
    slot.queue.record(to, header, line, urgent, writer(slot))
}

/// Queues the closing `line()` of a trace, only for the log that got its
/// header. It never chooses the folder or starts the log of a forked child.
pub(crate) fn write_closing(headed: &AtomicU32, line: impl FnOnce() -> String) {
    let headed = headed.load(Ordering::Relaxed);
    let Some(slot) = own_slot(&FIRST, process_id()).filter(|slot| slot.generation == headed) else {
        return;
    };
    slot.queue.close(&line(), writer(slot));
}

/// What writes the queued lines of `slot` to its files.
fn writer(slot: &'static Slot) -> impl Fn(&str) -> Option<String> + Copy + Send + 'static {
    move |lines| {
        let mut files = locked(&slot.files);
        if files.part == 0 {
            files.since = slot.since.get().copied();
        }
        files.write_lines(lines)
    }
}

/// Where the log writes.
#[derive(Clone)]
struct Folder {
    /// `None` when the log has no folder and writes nothing.
    dir: Option<PathBuf>,
    default_dir: bool,
}

/// The log of one process. A forked child adds its own behind its parent's,
/// whose lock a thread that the child does not have may hold.
struct Slot {
    process: u32,
    /// 1 for the first log of the chain, then one more for each. Unlike the
    /// process id it is never used again.
    generation: u32,
    /// Kept outside the lock, for a child to copy.
    folder: Folder,
    files: Mutex<LogFiles>,
    /// The lines on their way to `files`.
    queue: Queue,
    /// When the first record came, which names the first file. So files sort
    /// by when their logs started, not by when a writer got to open them.
    since: OnceLock<SystemTime>,
    next: OnceLock<Box<Slot>>,
}

/// The log of `process`, which is the last slot of the chain or a new one.
/// An earlier slot with the same id belongs to a dead ancestor. A new slot
/// takes the folder of the one before it, and only a first slot calls `choose`.
/// A slot is built before it is set, so a child forked meanwhile has no
/// half-set cell to wait on.
fn slot(first: &OnceLock<Box<Slot>>, process: u32, choose: impl Fn() -> Folder) -> &Slot {
    let mut link = first;
    let mut before: Option<&Box<Slot>> = None;
    loop {
        let slot = link.get().unwrap_or_else(|| {
            let folder = before.map_or_else(&choose, |slot| slot.folder.clone());
            let dir = folder.dir.clone().unwrap_or_default();
            let mut files = LogFiles::new(dir, FILE_BYTES_MAX, DIR_BYTES_MAX);
            files.default_dir = folder.default_dir;
            files.failed = folder.dir.is_none();
            let built = Box::new(Slot {
                process,
                generation: before.map_or(1, |slot| slot.generation + 1),
                queue: Queue::new(folder.dir.is_none()),
                since: OnceLock::new(),
                folder,
                files: Mutex::new(files),
                next: OnceLock::new(),
            });
            if link.set(built).is_ok()
                && let Some(ancestor) = before
            {
                close_inherited(&ancestor.files);
            }
            link.get().expect("a slot was just set")
        });
        if slot.process == process && slot.next.get().is_none() {
            return slot;
        }
        before = Some(slot);
        link = &slot.next;
    }
}

/// The log `process` already has, without making one.
fn own_slot(first: &OnceLock<Box<Slot>>, process: u32) -> Option<&Slot> {
    let mut last = first.get()?;
    while let Some(next) = last.next.get() {
        last = next;
    }
    (last.process == process).then_some(last)
}

/// Closes the log file a forked child inherited. It is not unlocked: the
/// lock belongs to the open file the ancestor still holds. A mutex that was
/// held at the fork stays held, and its file open.
fn close_inherited(files: &Mutex<LogFiles>) {
    if let Ok(mut files) = files.try_lock() {
        files.current = None;
    }
}

/// Writes a warning or an error to stderr as one line, unless the log has no
/// folder.
pub(crate) fn alert(level: Level, name: &str, reason: Option<&str>) {
    let named = || env_dir().is_some();
    if let Some(line) = alert_line(&FIRST, named, std::env::consts::OS, level, name, reason) {
        say(&line);
    }
}

/// The line [`alert`] writes, or `None` when the log has no folder.
fn alert_line(
    first: &OnceLock<Box<Slot>>,
    named: impl FnOnce() -> bool,
    target_os: &str,
    level: Level,
    name: &str,
    reason: Option<&str>,
) -> Option<String> {
    if folderless(first, named, target_os) {
        return None;
    }
    let mut line = format!(
        "{} {} {}",
        rfc3339(SystemTime::now()),
        level.as_str(),
        escape(name)
    );
    if let Some(reason) = reason {
        let kept = crate::value::cut_to(reason, REASON_BYTES_MAX);
        line.push_str(": ");
        line.push_str(&escape(kept));
        if kept.len() < reason.len() {
            line.push_str("...");
        }
    }
    Some(line)
}

struct LogFiles {
    dir: PathBuf,
    /// The folder is `./logs`, which nobody named, so it must prove private.
    default_dir: bool,
    file_max: u64,
    dir_max: u64,
    current: Option<(File, u64)>,
    part: u32,
    /// The time in the next file's name, when it is not the time of its open.
    since: Option<SystemTime>,
    failed: bool,
}

impl LogFiles {
    fn new(dir: PathBuf, file_max: u64, dir_max: u64) -> LogFiles {
        assert!(file_max <= dir_max, "one file fits in the folder");
        LogFiles {
            dir,
            default_dir: false,
            file_max,
            dir_max,
            current: None,
            part: 0,
            since: None,
            failed: false,
        }
    }

    #[cfg(test)]
    fn write(&mut self, line: &str) -> Option<String> {
        self.write_lines(&format!("{line}\n"))
    }

    /// Appends the whole `lines`, each with its newline, in as few writes as
    /// the file limit allows. Returns the message to show when the log stops.
    fn write_lines(&mut self, lines: &str) -> Option<String> {
        if self.failed {
            return None;
        }
        let error = self.append(lines.as_bytes()).err()?;
        self.failed = true;
        self.current = None;
        Some(format!(
            "troupekit: log file unavailable in {}: {}; only warnings and errors go to stderr",
            escape(&self.dir.display().to_string()),
            escape(&error.to_string())
        ))
    }

    fn append(&mut self, mut rest: &[u8]) -> io::Result<()> {
        assert!(rest.ends_with(b"\n"), "only whole lines are written");
        let newline = |&byte: &u8| byte == b'\n';
        while !rest.is_empty() {
            let first = rest
                .iter()
                .position(newline)
                .map_or(rest.len(), |at| at + 1);
            let full = self
                .current
                .as_ref()
                .is_none_or(|(_, written)| written + first as u64 > self.file_max);
            if full {
                self.current = None;
                self.current = Some(self.open_next()?);
            }
            let (file, written) = self.current.as_mut().expect("a file was just opened");
            let room = self.file_max.saturating_sub(*written);
            let end = match rest.get(..usize::try_from(room).unwrap_or(usize::MAX)) {
                Some(head) => head.iter().rposition(newline).map_or(first, |at| at + 1),
                None => rest.len(),
            };
            file.write_all(&rest[..end])?;
            *written += end as u64;
            rest = &rest[end..];
        }
        Ok(())
    }

    /// Creates and locks the next file, makes room and writes its header. The
    /// file is removed again when the folder is refused or the header fails.
    fn open_next(&mut self) -> io::Result<(File, u64)> {
        make_dir(&self.dir)?;
        let mut tries = 0;
        let (path, file) = loop {
            let at = self.since.take().unwrap_or_else(SystemTime::now);
            let name = file_name(at, std::process::id(), self.part);
            self.part = self.part.wrapping_add(1);
            tries += 1;
            let path = self.dir.join(name);
            match create_locked(&path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < NAME_TRIES_MAX => {}
                result => break (path, result?),
            }
        };
        self.start(file).inspect_err(|_| {
            let _ = std::fs::remove_file(path);
        })
    }

    /// Checks the folder, prunes it and heads `file`, whose owner is taken as
    /// this process's user. Returns it with the header's size, and closes it
    /// on failure.
    fn start(&self, mut file: File) -> io::Result<(File, u64)> {
        let owner = owner(&file.metadata()?);
        #[cfg(unix)]
        if let (true, Some(user)) = (self.default_dir, owner) {
            check_private(&self.dir, user)?;
        }
        prune_owned(
            &self.dir,
            self.dir_max - self.file_max,
            FILES_MAX - 1,
            owner,
        );
        let started_us = since_epoch(SystemTime::now()).as_micros();
        let header = format!(
            "{FIRST_LINE}\"started_us\":{started_us},\"categories\":[],\"content\":false,\
             \"troupekit\":\"{}\"}}\n",
            env!("CARGO_PKG_VERSION")
        );
        file.write_all(header.as_bytes())?;
        Ok((file, header.len() as u64))
    }
}

/// The user a file belongs to, where the platform says.
fn owner(meta: &Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        Some(std::os::unix::fs::MetadataExt::uid(meta))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// Refuses a folder that is a symlink, belongs to someone other than `user`
/// or root, or can be written by everyone.
#[cfg(unix)]
fn check_private(dir: &Path, user: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.is_dir() && [user, 0].contains(&meta.uid()) && meta.mode() & 0o002 == 0 {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "the folder is a symlink, another user's or writable by everyone; \
         set TROUPEKIT_LOG_DIR to a folder only you can write",
    ))
}

/// Creates `dir` when missing. Only the call that creates it adds the
/// `.gitignore`.
fn make_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dirs(parent)?;
    }
    #[cfg(unix)]
    let created =
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(dir);
    #[cfg(not(unix))]
    let created = std::fs::create_dir(dir);
    match created {
        Ok(()) => {
            if let Ok(mut ignore) = create_locked(&dir.join(".gitignore")) {
                let _ = ignore.write_all(b"*\n");
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

/// Creates a new private file and holds it against [`remove_idle`] for as
/// long as it stays open. A symlink at `path` is refused.
fn create_locked(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 1);
    let file = options.open(path)?;
    #[cfg(unix)]
    let _ = file.try_lock();
    Ok(file)
}

/// Deletes the oldest idle log files until at most `files_keep` with a log's
/// name remain, holding at most `bytes_keep` bytes. Only the files about to be
/// deleted are opened: one the log did not make is kept and leaves the count,
/// so one newer than the last deletion still counts. Files too short to name
/// the log and files of a user other than `user` are never counted or touched.
fn prune_owned(dir: &Path, bytes_keep: u64, files_keep: usize, user: Option<u32>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, Metadata)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_str().is_some_and(is_log_name))
        .filter_map(|entry| {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).ok()?;
            let ours = user.is_none() || owner(&meta) == user;
            (ours && meta.is_file() && meta.len() >= FIRST_LINE.len() as u64)
                .then_some((path, meta))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, meta)| meta.len()).sum();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut count = files.len();
    for (path, meta) in files {
        if total <= bytes_keep && count <= files_keep {
            break;
        }
        if !is_own(&path, &meta) || remove_idle(&path, &meta) {
            total -= meta.len();
            count -= 1;
        }
    }
}

/// Opens the file `meta` describes, refusing one that was swapped since.
fn open_same(path: &Path, meta: &Metadata) -> Option<File> {
    let file = File::open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = file.metadata().ok()?;
        if (now.dev(), now.ino()) != (meta.dev(), meta.ino()) {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    Some(file)
}

fn is_own(path: &Path, meta: &Metadata) -> bool {
    let mut first = Vec::new();
    open_same(path, meta).is_some_and(|file| {
        file.take(FIRST_LINE.len() as u64)
            .read_to_end(&mut first)
            .is_ok()
            && first == FIRST_LINE.as_bytes()
    })
}

/// Removes the file unless a process still writes it. On Unix the writer's
/// lock says so, on Windows the refused delete does. Elsewhere nothing is
/// removed.
fn remove_idle(path: &Path, meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        let Some(file) = open_same(path, meta) else {
            return false;
        };
        file.try_lock().is_ok() && std::fs::remove_file(path).is_ok()
    }
    #[cfg(windows)]
    {
        let _ = meta;
        std::fs::remove_file(path).is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, meta);
        false
    }
}

fn file_name(now: SystemTime, pid: u32, part: u32) -> String {
    let stamp: String = rfc3339(now)
        .chars()
        .filter(|c| !matches!(c, '-' | ':'))
        .collect();
    format!("{PREFIX}{stamp}-{pid}-{part}{SUFFIX}")
}

fn is_log_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix(SUFFIX))
    else {
        return false;
    };
    let number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mut parts = rest.split('-');
    let (Some(stamp), Some(pid), Some(part), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let shaped = stamp.len() == STAMP_SHAPE.len()
        && stamp.bytes().zip(STAMP_SHAPE).all(|(b, &want)| {
            if want == b'0' {
                b.is_ascii_digit()
            } else {
                b == want
            }
        });
    shaped && number(pid) && number(part)
}

fn since_epoch(now: SystemTime) -> std::time::Duration {
    now.duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// `YYYY-MM-DDTHH:MM:SS.ffffffZ` in UTC, by the days-to-civil-date method.
fn rfc3339(now: SystemTime) -> String {
    let since = since_epoch(now);
    let seconds = since.as_secs();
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
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:06}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        since.subsec_micros()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn scratch(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("troupekit-log-unit-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn prune(dir: &Path, bytes_keep: u64, files_keep: usize) {
        prune_owned(dir, bytes_keep, files_keep, None);
    }

    #[test]
    fn a_footer_counts_the_records_a_full_queue_dropped() {
        const CHILD: &str = "TROUPEKIT_TEST_LOG_FULL_QUEUE";
        const RECORDS: usize = 200_000;
        if std::env::var_os(CHILD).is_none() {
            let dir = scratch("full-queue");
            let name = "a_footer_counts_the_records_a_full_queue_dropped";
            let (_, module) = module_path!().split_once("::").unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("{module}::{name}")])
                .env(CHILD, "1")
                .env("TROUPEKIT_LOG_DIR", &dir)
                .status()
                .unwrap();
            assert!(status.success());
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        let slot = slot(&FIRST, process_id(), || {
            unclaimed_folder(env_dir(), std::env::consts::OS)
        });
        let stalled = locked(&slot.files);
        let tracer = crate::Tracer::builder()
            .name("full")
            .log(LogLevel::Info)
            .build()
            .unwrap();
        tracer.enter(|| {
            for n in 0..RECORDS {
                crate::trace!(crate::Trace::Tools, "tool.result", n = n);
            }
        });
        drop(stalled);
        drop(tracer);
        let dir = slot.folder.dir.clone().unwrap();
        let read = |name: &String| std::fs::read_to_string(dir.join(name)).unwrap();
        let text: String = names(&dir).iter().map(read).collect();
        let written = text.matches("\"name\":\"tool.result\"").count();
        assert!(written < RECORDS, "nothing was dropped");
        let dropped = format!("\"dropped\":{},", RECORDS - written);
        let footer = text.lines().find(|l| l.contains("\"t\":\"footer\""));
        assert!(footer.unwrap().contains(&dropped), "{footer:?} {dropped}");
    }

    fn old(n: u32) -> String {
        file_name(UNIX_EPOCH + Duration::from_secs(u64::from(n)), 1, 0)
    }

    fn plant(dir: &Path, name: &str, first: &str) {
        std::fs::write(dir.join(name), format!("{first}{}\n", "x".repeat(400))).unwrap();
    }

    #[test]
    #[should_panic(expected = "one file fits in the folder")]
    fn a_file_limit_above_the_folder_limit_is_a_bug() {
        LogFiles::new(PathBuf::new(), 2, 1);
    }

    #[test]
    fn dates_and_names() {
        let at = |seconds| UNIX_EPOCH + Duration::new(seconds, 123_000);
        assert_eq!(rfc3339(at(0)), "1970-01-01T00:00:00.000123Z");
        assert_eq!(rfc3339(at(951_827_696)), "2000-02-29T12:34:56.000123Z");
        assert_eq!(rfc3339(at(1_798_761_599)), "2026-12-31T23:59:59.000123Z");
        let name = file_name(at(951_827_696), 42, 3);
        assert_eq!(name, "troupekit-20000229T123456.000123Z-42-3.jsonl");
        assert!(is_log_name(&name));
        for other in [
            "troupekit-notes.jsonl",
            "troupekit-20000229T123456.000123Z-42.jsonl",
            "troupekit-20000229T123456.000123Z-42-3-1.jsonl",
            "troupekit-20000229X123456.000123Z-42-3.jsonl",
            "troupekit-20000229T123456.000123Z-a-3.jsonl",
        ] {
            assert!(!is_log_name(other), "{other}");
        }
    }

    #[test]
    fn a_full_file_rolls_and_the_folder_stays_under_its_limit() {
        let dir = scratch("roll");
        let mut files = LogFiles::new(dir.clone(), 1000, 3000);
        for _ in 0..100 {
            assert_eq!(files.write(&"y".repeat(100)), None);
            let sizes: Vec<u64> = names(&dir)
                .iter()
                .map(|n| std::fs::metadata(dir.join(n)).unwrap().len())
                .collect();
            assert!(sizes.iter().all(|&s| s <= 1000), "{sizes:?}");
            assert!(sizes.iter().sum::<u64>() <= 3000, "{sizes:?}");
        }
        assert_eq!(names(&dir).len(), 3);
        drop(files);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lines_written_at_once_split_at_the_file_limit() {
        let dir = scratch("batch");
        let mut files = LogFiles::new(dir.clone(), 1000, 100_000);
        let lines: String = (0..100).map(|n| format!("{n:0>100}\n")).collect();
        assert_eq!(files.write_lines(&lines), None);
        let mut kept = String::new();
        for name in names(&dir) {
            let text = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(text.len() <= 1000 && text.ends_with('\n'), "{text}");
            text.lines()
                .filter(|line| !line.starts_with(FIRST_LINE))
                .for_each(|line| kept = format!("{kept}{line}\n"));
        }
        assert_eq!(kept, lines);
        drop(files);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[should_panic(expected = "only whole lines are written")]
    fn a_torn_line_is_a_bug() {
        let _ = LogFiles::new(PathBuf::new(), 1, 1).append(b"torn");
    }

    #[test]
    fn only_files_the_log_made_are_counted_or_deleted() {
        let dir = scratch("foreign");
        plant(&dir, "notes.txt", FIRST_LINE);
        plant(&dir, "troupekit-mine.jsonl", FIRST_LINE);
        plant(&dir, &old(1), "{\"v\":1,\"t\":\"header\",\"trace\":\"ab\",");
        plant(&dir, &old(2), "");
        std::fs::write(dir.join(old(3)), "").unwrap();
        std::fs::create_dir(dir.join(old(4))).unwrap();
        plant(&dir, &old(5), FIRST_LINE);
        let before = names(&dir);
        prune(&dir, 0, FILES_MAX);
        let gone: Vec<String> = before
            .into_iter()
            .filter(|n| !names(&dir).contains(n))
            .collect();
        assert_eq!(gone, [old(5)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_never_followed_or_removed() {
        let dir = scratch("link");
        let outside = scratch("link-outside");
        plant(&outside, "target", FIRST_LINE);
        std::os::unix::fs::symlink(outside.join("target"), dir.join(old(1))).unwrap();
        prune(&dir, 0, FILES_MAX);
        assert_eq!(names(&dir), [old(1)]);
        assert_eq!(names(&outside), ["target"]);
        assert!(create_locked(&dir.join(old(1))).is_err());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_still_open_for_writing_is_kept() {
        let dir = scratch("live");
        let mut live = LogFiles::new(dir.clone(), 1000, 3000);
        assert_eq!(live.write("first"), None);
        let held = names(&dir);
        prune(&dir, 0, FILES_MAX);
        assert_eq!(names(&dir), held);
        drop(live);
        prune(&dir, 0, FILES_MAX);
        assert!(names(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn another_users_files_are_neither_counted_nor_deleted() {
        let dir = scratch("owner");
        plant(&dir, &old(1), FIRST_LINE);
        let user = owner(&std::fs::metadata(dir.join(old(1))).unwrap()).unwrap();
        prune_owned(&dir, 0, 0, Some(user.wrapping_add(1)));
        assert_eq!(names(&dir), [old(1)]);
        prune_owned(&dir, 0, 0, Some(user));
        assert!(names(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn each_process_id_gets_its_own_log_whatever_its_parent_holds() {
        let first = OnceLock::new();
        let folder = |dir: &str| Folder {
            dir: Some(PathBuf::from(dir)),
            default_dir: true,
        };
        let open = || folder("parent");
        let parent = &slot(&first, 7, open).files;
        assert!(std::ptr::eq(parent, &slot(&first, 7, open).files));
        let _held = locked(parent);
        let child = &slot(&first, 8, || folder("elsewhere")).files;
        assert_eq!(locked(child).dir, PathBuf::from("parent"));
        assert!(locked(child).default_dir);
        assert!(!std::ptr::eq(parent, child));
        assert!(child.try_lock().is_ok());
        assert!(std::ptr::eq(child, &slot(&first, 8, open).files));
        let reused = &slot(&first, 7, open).files;
        assert!(!std::ptr::eq(parent, reused) && !std::ptr::eq(child, reused));
    }

    #[test]
    fn a_second_caller_does_not_wait_for_the_first_to_build_its_slot() {
        static FIRST: OnceLock<Box<Slot>> = OnceLock::new();
        let folder = |dir: &str| Folder {
            dir: Some(PathBuf::from(dir)),
            default_dir: true,
        };
        let outer = slot(&FIRST, 7, || {
            let (done, finished) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let inner = &slot(&FIRST, 7, || folder("inner")).files;
                done.send(locked(inner).dir.clone()).unwrap();
            });
            let dir = finished.recv_timeout(Duration::from_secs(5));
            assert_eq!(
                dir.expect("the second caller waits"),
                PathBuf::from("inner")
            );
            folder("outer")
        });
        assert_eq!(locked(&outer.files).dir, PathBuf::from("inner"));
    }

    #[test]
    fn a_child_closes_the_log_file_it_inherited() {
        let dir = scratch("inherited");
        let first = OnceLock::new();
        let open = || Folder {
            dir: Some(dir.clone()),
            default_dir: false,
        };
        let parent = &slot(&first, 7, open).files;
        assert_eq!(locked(parent).write("{}"), None);
        let child = &slot(&first, 8, open).files;
        assert!(locked(parent).current.is_none());
        assert_eq!(locked(child).write("{}"), None);
        let held = locked(child);
        slot(&first, 9, open);
        drop(held);
        assert!(locked(child).current.is_some());
        assert_eq!(names(&dir).iter().filter(|n| is_log_name(n)).count(), 2);
        drop(first);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_forked_child_keeps_the_named_folder_and_writes_to_it() {
        let base = scratch("forked");
        let dir = base.join("app");
        let first = OnceLock::new();
        assert_eq!(claim(&first, 7, dir.clone()), Ok(()));
        assert!(!dir.exists());
        let parent = slot(&first, 7, || unreachable!("the folder is chosen"));
        let held = locked(&parent.files);
        assert_eq!(
            claim(&first, 8, base.join("other")),
            Err(TraceError::LogDirInUse)
        );
        assert_eq!(claim(&first, 8, dir.clone()), Ok(()));
        let child = slot(&first, 8, || unreachable!("the folder is inherited"));
        assert!(!child.folder.default_dir);
        assert_eq!(locked(&child.files).write("{}"), None);
        assert_eq!(names(&dir).iter().filter(|n| is_log_name(n)).count(), 1);
        drop(held);
        drop(first);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_phone_without_a_named_folder_writes_and_prints_nothing() {
        for os in ["ios", "android"] {
            let first = OnceLock::new();
            assert!(folderless(&first, || false, os));
            assert!(!folderless(&first, || true, os));
            assert!(first.get().is_none(), "asking chooses nothing");
            let chosen = slot(&first, 7, || unclaimed_folder(None, os));
            assert_eq!(chosen.folder.dir, None);
            assert_eq!(locked(&chosen.files).write("{}"), None);
            assert!(locked(&chosen.files).current.is_none());
            assert!(folderless(&first, || true, os));
            let late = claim(&first, 7, std::env::temp_dir().join("late"));
            assert_eq!(late, Err(TraceError::LogDirInUse));
        }
        assert!(!folderless(&OnceLock::new(), || false, "macos"));
    }

    #[test]
    fn a_warning_is_shown_only_where_the_log_has_a_folder() {
        let shown = |named: bool, os| {
            let first = OnceLock::new();
            alert_line(
                &first,
                || named,
                os,
                Level::Warn,
                "tool.retry",
                Some("busy"),
            )
        };
        assert_eq!(shown(false, "ios"), None);
        assert_eq!(shown(false, "android"), None);
        for (named, os) in [(false, "macos"), (true, "ios")] {
            let line = shown(named, os).unwrap();
            assert!(line.ends_with(" warn tool.retry: busy"), "{line}");
        }
    }

    #[test]
    fn only_a_phone_lacks_a_default_folder() {
        assert_eq!(default_dir("ios"), None);
        assert_eq!(default_dir("android"), None);
        assert_eq!(default_dir("linux"), Some("logs"));
        assert!(unclaimed_folder(Some("/named".into()), "ios").dir.is_some());
    }
}
