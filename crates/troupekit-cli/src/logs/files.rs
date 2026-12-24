use std::collections::VecDeque;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::shown_path;
use super::text::{Lines, clean, time, trace_of};

const DAY_US: u64 = 86_400 * 1_000_000;
const TRACE_SCAN_BYTES_MAX: u64 = 16 << 20;
const NO_TRACE: &str = "0000000000000000";
const SKIPS_NAMED_MAX: usize = 10;

/// The order of two log files: time stamp, process id, part number.
pub(super) type Key = (String, u64, u64);

/// A log file seen in a folder, with the identity it was listed with.
pub(super) struct Found {
    pub(super) key: Key,
    pub(super) path: PathBuf,
    pub(super) identity: Identity,
}

/// A file's owner, device and inode. All are 0 outside Unix.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Identity {
    pub(super) owner: u32,
    pub(super) device: u64,
    pub(super) inode: u64,
}

impl Identity {
    #[cfg(unix)]
    pub(super) fn of(metadata: &Metadata) -> Identity {
        use std::os::unix::fs::MetadataExt;
        Identity {
            owner: metadata.uid(),
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    #[cfg(not(unix))]
    pub(super) fn of(_: &Metadata) -> Identity {
        Identity::default()
    }
}

/// Says what could not be done to `path`, keeping the error's kind.
pub(super) fn cannot(verb: &str, path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    move |e| {
        let text = format!("cannot {verb} {}: {e}", shown_path(path));
        io::Error::new(e.kind(), text)
    }
}

/// Tells whether the start of `file` holds two trace ids, and rewinds it.
pub(super) fn several_traces(file: &mut File) -> io::Result<bool> {
    let length = file.metadata()?.len().min(TRACE_SCAN_BYTES_MAX);
    let mut first: Option<String> = None;
    let mut several = false;
    Lines::default().read((&*file).take(length), &mut io::sink(), |line, _| {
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

/// What a folder lists: the logs to read and, sorted by path, the files named
/// like a log that are left out although they should be told about.
pub(super) struct Listing {
    pub(super) found: Vec<Found>,
    pub(super) skipped: Vec<Skipped>,
}

/// A file that is left out, and why.
#[derive(Debug)]
pub(super) struct Skipped {
    pub(super) path: PathBuf,
    why: Why,
}

#[derive(Debug)]
enum Why {
    Linked,
    Unread(io::Error),
}

impl Skipped {
    /// The stderr line naming the file, its path escaped as [`reading`] does.
    fn line(&self) -> String {
        let path = clean(&self.path.display().to_string(), usize::MAX);
        match &self.why {
            Why::Linked => {
                format!("troupekit: skipping {path}: it has more than one hard link")
            }
            Why::Unread(e) => format!("troupekit: skipping {path}: {e}"),
        }
    }
}

/// What one command has said about skipped files: at most
/// [`SKIPS_NAMED_MAX`] names, then the count of the rest each time it grows.
#[derive(Default)]
pub(super) struct Told {
    named: Vec<PathBuf>,
    earlier: usize,
    counted: usize,
}

impl Told {
    /// Allows [`SKIPS_NAMED_MAX`] further names and a new count, for the files
    /// a followed log may go on in. Names already told stay told.
    pub(super) fn renew(&mut self) {
        self.earlier = self.named.len();
        self.counted = 0;
    }

    /// Returns the lines to write for the `skipped` files of one listing.
    pub(super) fn lines(&mut self, skipped: &[Skipped]) -> Vec<String> {
        let mut lines = Vec::new();
        let mut rest = 0_usize;
        for file in skipped {
            if self.named.contains(&file.path) {
                continue;
            }
            if self.named.len() - self.earlier < SKIPS_NAMED_MAX {
                lines.push(file.line());
                self.named.push(file.path.clone());
            } else {
                rest += 1;
            }
        }
        if rest > self.counted {
            let files = if rest == 1 { "file" } else { "files" };
            lines.push(format!("troupekit: skipping {rest} more {files}"));
            self.counted = rest;
        }
        assert!(self.named.len() - self.earlier <= SKIPS_NAMED_MAX);
        lines
    }
}

/// The regular files of `dir` that are named like a log and pass `keep`.
/// Leaves out symbolic links and names stamped more than a day ahead of the
/// clock. Lists as skipped the files whose metadata cannot be read and, on
/// Unix, those with more than one hard link.
pub(super) fn log_files(dir: &Path, keep: impl Fn(&Key) -> bool) -> io::Result<Listing> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let latest = latest_stamp(now.map_or(0, |since| since.as_micros() as u64));
    let (mut found, mut skipped) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let key = entry.file_name().to_str().and_then(key_of);
        let Some(key) = key.filter(|key| keep(key) && key.0[..latest.len()] <= *latest) else {
            continue;
        };
        match judge(entry.metadata()) {
            Ok(Some(metadata)) => found.push(Found {
                key,
                path: entry.path(),
                identity: Identity::of(&metadata),
            }),
            Ok(None) => {}
            Err(why) => skipped.push(Skipped {
                path: entry.path(),
                why,
            }),
        }
    }
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Listing { found, skipped })
}

/// Says what to do with a listed entry: read it, pass over it in silence when
/// it is gone or is no regular file, or skip it and say why.
fn judge(metadata: io::Result<Metadata>) -> Result<Option<Metadata>, Why> {
    match metadata {
        Ok(metadata) if !metadata.is_file() => Ok(None),
        Ok(metadata) if !single_link(&metadata) => Err(Why::Linked),
        Ok(metadata) => Ok(Some(metadata)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Why::Unread(e)),
    }
}

/// The latest date and time, as `YYYYMMDDTHHMMSS`, that a name may be
/// stamped with when the clock reads `now_us`.
fn latest_stamp(now_us: u64) -> String {
    let dated = time(now_us.saturating_add(DAY_US));
    let kept = dated.chars().filter(|c| !matches!(c, '-' | ':'));
    kept.take("00000000T000000".len()).collect()
}

#[cfg(unix)]
fn single_link(metadata: &Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(metadata) == 1
}

#[cfg(not(unix))]
fn single_link(_: &Metadata) -> bool {
    true
}

/// The user id this process runs as, read from a socket it makes, since std
/// has no call for it.
#[cfg(unix)]
pub(super) fn current_user() -> io::Result<u32> {
    let (end, _) = std::os::unix::net::UnixStream::pair()?;
    let socket = File::from(std::os::fd::OwnedFd::from(end));
    Ok(Identity::of(&socket.metadata()?).owner)
}

#[cfg(not(unix))]
pub(super) fn current_user() -> io::Result<u32> {
    Ok(0)
}

/// Says whether a file of `owner` found at `place` may be shown to the user
/// `me`: `Some(owner)` when it is another user's and `by_user` asked for it.
/// Fails for another user's file when the user named no place.
pub(super) fn admit(owner: u32, me: u32, by_user: bool, place: &Path) -> io::Result<Option<u32>> {
    let other = (owner != me && owner != 0).then_some(owner);
    match other {
        Some(owner) if !by_user => Err(io::Error::other(format!(
            "not reading {}: its log is owned by user {owner}; pass the path to read it anyway",
            shown_path(place)
        ))),
        _ => Ok(other),
    }
}

/// Returns the stderr line naming the file that is read, and its owner when
/// it is `other` than this user and root.
pub(super) fn reading(path: &Path, other: Option<u32>) -> String {
    let path = clean(&path.display().to_string(), usize::MAX);
    let owner = other.map_or(String::new(), |user| format!(" (owned by user {user})"));
    format!("troupekit: reading {path}{owner}")
}

/// Picks the newest file of the user `me` or of root, and another user's
/// only when there is none, which [`admit`] then judges. Only numeric owner
/// ids are compared; the folder's owner plays no part.
pub(super) fn newest(files: impl Iterator<Item = Found>, me: u32) -> Option<Found> {
    let trusted = |found: &Found| found.identity.owner == me || found.identity.owner == 0;
    files.max_by(|a, b| (trusted(a), &a.key).cmp(&(trusted(b), &b.key)))
}

/// Reads `troupekit-<stamp>-<pid>-<part>.jsonl`, the name the log gives.
pub(super) fn key_of(name: &str) -> Option<Key> {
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
pub(super) fn follows(next: &Key, key: &Key) -> bool {
    next.1 == key.1 && next.2 > key.2 && next.0 >= key.0
}

/// The files of `files` that carry on from `key`, oldest first: those of the
/// same owner id as the open file, which has `owner`.
pub(super) fn successors(
    files: impl Iterator<Item = Found>,
    key: &Key,
    owner: u32,
) -> VecDeque<Found> {
    let carries_on = |found: &Found| found.identity.owner == owner && follows(&found.key, key);
    let mut next: Vec<Found> = files.filter(carries_on).collect();
    next.sort_by(|a, b| a.key.cmp(&b.key));
    next.into()
}

/// `O_NONBLOCK` on macOS and on Linux x86_64 and aarch64, as there is no
/// `libc` edge. It is 0 on other Unix systems, where a swapped-in FIFO blocks.
#[cfg(unix)]
const O_NONBLOCK: i32 = if cfg!(target_os = "macos") {
    0x0004
} else if cfg!(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)) {
    0o4000
} else {
    0
};

/// Opens `path` without waiting on a FIFO and refuses anything but a regular
/// file, judged on the opened handle.
pub(super) fn open_regular(path: &Path) -> io::Result<(File, Metadata)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn found(day: u32, part: u64, owner: u32) -> Found {
        let name = format!("troupekit-202601{day:02}T000000.000000Z-7-{part}.jsonl");
        Found {
            key: key_of(&name).unwrap(),
            path: name.into(),
            identity: Identity {
                owner,
                ..Identity::default()
            },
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
    fn a_stamp_may_be_at_most_a_day_ahead() {
        let new_year_us = 1_767_225_600_000_000;
        assert_eq!(latest_stamp(new_year_us), "20260102T000000");
    }

    #[test]
    fn another_users_log_is_shown_only_when_it_was_named() {
        let place = Path::new("shared");
        for owner in [501, 0] {
            assert_eq!(admit(owner, 501, false, place).unwrap(), None);
            assert_eq!(admit(owner, 501, true, place).unwrap(), None);
        }
        assert_eq!(admit(502, 501, true, place).unwrap(), Some(502));
        let refused = admit(502, 501, false, place).unwrap_err().to_string();
        assert_eq!(
            refused,
            "not reading shared: its log is owned by user 502; pass the path to read it anyway"
        );
    }

    #[test]
    fn the_line_naming_a_file_says_when_another_user_owns_it() {
        let path = Path::new("a.jsonl");
        assert_eq!(reading(path, None), "troupekit: reading a.jsonl");
        assert_eq!(
            reading(path, Some(502)),
            "troupekit: reading a.jsonl (owned by user 502)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_wanted_is_not_looked_at() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let name = "troupekit-20260101T000000.000000Z-7-0.jsonl";
        std::fs::write(tmp.path().join(name), "").unwrap();
        let mode = |mode| std::fs::set_permissions(tmp.path(), PermissionsExt::from_mode(mode));
        mode(0o400).unwrap();
        let wanted = log_files(tmp.path(), |_| true);
        let unwanted = log_files(tmp.path(), |_| false);
        mode(0o700).unwrap();
        let unwanted = unwanted.unwrap();
        assert!(unwanted.found.is_empty() && unwanted.skipped.is_empty());
        if current_user().unwrap() != 0 {
            let wanted = wanted.unwrap();
            assert!(wanted.found.is_empty());
            assert_eq!(wanted.skipped.len(), 1, "the file cannot be looked at");
        }
    }

    #[test]
    fn an_entry_that_is_gone_is_silent_and_one_that_cannot_be_read_is_skipped() {
        let failed = |kind| judge(Err(io::Error::from(kind)));
        assert!(matches!(failed(io::ErrorKind::NotFound), Ok(None)));
        let denied = failed(io::ErrorKind::PermissionDenied);
        assert!(
            matches!(&denied, Err(Why::Unread(e)) if e.kind() == io::ErrorKind::PermissionDenied),
            "{denied:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_or_a_link_named_like_a_log_is_silent() {
        let tmp = tempfile::tempdir().unwrap();
        let name = |part| format!("troupekit-20260101T000000.000000Z-7-{part}.jsonl");
        std::fs::create_dir(tmp.path().join(name(0))).unwrap();
        std::os::unix::fs::symlink("nowhere", tmp.path().join(name(1))).unwrap();
        let listing = log_files(tmp.path(), |_| true).unwrap();
        assert!(listing.found.is_empty() && listing.skipped.is_empty());
    }

    fn linked(part: u32) -> Skipped {
        Skipped {
            path: format!("{part:02}").into(),
            why: Why::Linked,
        }
    }

    #[test]
    fn a_skipped_file_is_named_once_and_the_rest_are_counted_once() {
        let mut told = Told::default();
        assert_eq!(told.lines(&[linked(0)]).len(), 1);
        assert!(told.lines(&[linked(0)]).is_empty());
        let many: Vec<Skipped> = (0..1000).map(linked).collect();
        let lines = told.lines(&many);
        assert_eq!(lines.len(), SKIPS_NAMED_MAX);
        assert_eq!(lines[9], "troupekit: skipping 990 more files");
        assert!(told.lines(&many).is_empty());
        assert!(told.lines(&[linked(2000)]).is_empty());
        assert_eq!(told.named.len(), SKIPS_NAMED_MAX);
    }

    #[test]
    fn a_growing_rest_is_counted_again() {
        let mut told = Told::default();
        let mut many: Vec<Skipped> = (0..12).map(linked).collect();
        assert_eq!(told.lines(&many)[10], "troupekit: skipping 2 more files");
        many.push(linked(12));
        assert_eq!(told.lines(&many), ["troupekit: skipping 3 more files"]);
        assert!(told.lines(&many).is_empty());
    }

    #[test]
    fn a_renewed_allowance_names_only_new_files() {
        let mut told = Told::default();
        let many: Vec<Skipped> = (0..12).map(linked).collect();
        told.lines(&many);
        told.renew();
        assert_eq!(told.lines(&many[..10]).len(), 0);
        assert_eq!(told.lines(&[linked(20)]), [linked(20).line()]);
        let later: Vec<Skipped> = (21..41).map(linked).collect();
        assert_eq!(told.lines(&later).len(), SKIPS_NAMED_MAX);
        assert_eq!(told.named.len(), 2 * SKIPS_NAMED_MAX);
    }

    #[test]
    fn one_file_over_the_limit_is_counted_as_one() {
        let many: Vec<Skipped> = (0..11).map(linked).collect();
        let lines = Told::default().lines(&many);
        assert_eq!(lines.last().unwrap(), "troupekit: skipping 1 more file");
    }

    #[cfg(unix)]
    #[test]
    fn the_current_user_owns_the_files_it_makes() {
        let file = tempfile::tempfile().unwrap();
        let owner = Identity::of(&file.metadata().unwrap()).owner;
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
        assert_eq!(
            answer.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(true)
        );
    }
}
