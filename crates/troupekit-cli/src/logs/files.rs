use std::collections::VecDeque;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::shown_path;
use super::text::time;

const LIST_TRIES_MAX: usize = 16;
const DAY_US: u64 = 86_400 * 1_000_000;

/// The order of two log files: time stamp, process id, part number.
pub(super) type Key = (String, u64, u64);

/// A log file seen in a folder, with its owner's user id.
pub(super) struct Found {
    pub(super) key: Key,
    pub(super) path: PathBuf,
    owner: u32,
}

/// Says what could not be done to `path`, keeping the error's kind.
pub(super) fn cannot(verb: &str, path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    move |e| {
        let text = format!("cannot {verb} {}: {e}", shown_path(path));
        io::Error::new(e.kind(), text)
    }
}

/// The file to read, already open, the folder to follow and, when the file's
/// name has the log's shape, its place in the order.
pub(super) struct Opened {
    pub(super) dir: PathBuf,
    pub(super) path: PathBuf,
    pub(super) key: Option<Key>,
    pub(super) file: File,
}

/// Opens the file `place` names, or the newest log in it. Only a file the
/// user named may have a name of another shape.
pub(super) fn find(place: &Path, by_user: bool) -> Result<Opened, String> {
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
    match open_newest(|| log_files(place, |_| true), place, me).map_err(|e| e.to_string())? {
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

/// The regular files of `dir` that are named like a log and pass `keep`.
/// Skips symbolic links, names stamped more than a day ahead of the clock and,
/// on Unix, files with more than one hard link.
pub(super) fn log_files(dir: &Path, keep: impl Fn(&Key) -> bool) -> io::Result<Vec<Found>> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let latest = latest_stamp(now.map_or(0, |since| since.as_micros() as u64));
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let key = entry.file_name().to_str().and_then(key_of);
        let Some(key) = key.filter(|key| keep(key) && key.0[..latest.len()] <= *latest) else {
            continue;
        };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if metadata.is_file() && single_link(&metadata) {
            files.push(Found {
                key,
                path: entry.path(),
                owner: owner_of(&metadata),
            });
        }
    }
    Ok(files)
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

#[cfg(unix)]
pub(super) fn owner_of(metadata: &Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::uid(metadata)
}

#[cfg(not(unix))]
pub(super) fn owner_of(_: &Metadata) -> u32 {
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
    let carries_on = |found: &Found| found.owner == owner && follows(&found.key, key);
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

    #[test]
    fn a_stamp_may_be_at_most_a_day_ahead() {
        let new_year_us = 1_767_225_600_000_000;
        assert_eq!(latest_stamp(new_year_us), "20260102T000000");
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
        assert!(unwanted.unwrap().is_empty());
        if current_user().unwrap() != 0 {
            assert!(wanted.is_err(), "the folder lets no file be looked at");
        }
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
        assert_eq!(
            answer.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(true)
        );
    }
}
