mod files;
mod text;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::args::LogsArgs;

use files::{
    Found, Identity, Key, Told, admit, cannot, current_user, follows, key_of, log_files, newest,
    open_regular, reading, several_traces, successors,
};
use text::{Lines, Printer, REASON_CHARS_MAX, clean};

const LIST_TRIES_MAX: usize = 16;
const POLL: Duration = Duration::from_millis(250);

/// Runs one `troupekit logs` call, writing records to stdout. A closed
/// stdout ends it successfully. Returns a message for exit code 1. A folder
/// the call does not name shows only this user's and root's files. Systems
/// other than Unix have no owner check.
pub fn run(call: &LogsArgs) -> Result<(), String> {
    let named = call.path.clone().or_else(|| {
        std::env::var_os("TROUPEKIT_LOG_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    let place = named.unwrap_or_else(|| PathBuf::from("logs"));
    let me = current_user().map_err(|e| format!("cannot tell the current user: {e}"))?;
    let mut told = Told::default();
    let Opened {
        dir,
        path,
        key,
        mut file,
        other,
    } = find(&place, call.path.is_some(), me, &mut told)?;
    announce(&path, other);
    let several =
        several_traces(&mut file).map_err(|e| format!("cannot read {}: {e}", shown_path(&path)))?;
    let mut printer = Printer::new(call.level, several);
    let mut out = BufWriter::new(io::stdout().lock());
    let result = if call.follow {
        let open = (file, path, key);
        told.renew();
        follow(&dir, open, other, &mut told, &mut printer, &mut out)
    } else {
        print_once(file, &mut printer, &mut out).map_err(cannot("show", &path))
    };
    match result {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// The file to read, already open, the folder to follow and, when the file's
/// name has the log's shape, its place in the order.
struct Opened {
    dir: PathBuf,
    path: PathBuf,
    key: Option<Key>,
    file: File,
    other: Option<u32>,
}

/// Opens the file `place` names, or the newest log in it. Only a file the
/// user named may have a name of another shape.
fn find(place: &Path, by_user: bool, me: u32, told: &mut Told) -> Result<Opened, String> {
    if by_user && place.is_file() {
        let parent = place.parent().filter(|p| !p.as_os_str().is_empty());
        let (file, metadata) = open_regular(place)
            .map_err(cannot("read", place))
            .map_err(|e| e.to_string())?;
        let owner = Identity::of(&metadata).owner;
        let other = admit(owner, me, by_user, place).map_err(|e| e.to_string())?;
        return Ok(Opened {
            dir: parent.unwrap_or(Path::new(".")).to_path_buf(),
            path: place.to_path_buf(),
            key: place.file_name().and_then(|n| n.to_str()).and_then(key_of),
            file,
            other,
        });
    }
    let list = || listed(place, |_| true, told);
    match open_newest(list, place, me, by_user).map_err(|e| e.to_string())? {
        Some((found, file)) => Ok(Opened {
            dir: place.to_path_buf(),
            other: admit(found.identity.owner, me, by_user, place).map_err(|e| e.to_string())?,
            path: found.path,
            key: Some(found.key),
            file,
        }),
        None => Err(format!(
            "no log in {}; a program logs to ./logs where it runs or to TROUPEKIT_LOG_DIR, \
             and TROUPEKIT_LOG=off turns that off",
            shown_path(place)
        )),
    }
}

/// Lists the logs of `dir` and names on stderr the skipped files not yet told.
fn listed(dir: &Path, keep: impl Fn(&Key) -> bool, told: &mut Told) -> io::Result<Vec<Found>> {
    let listing = log_files(dir, keep)?;
    for line in told.lines(&listing.skipped) {
        let _ = writeln!(io::stderr(), "{line}");
    }
    Ok(listing.found)
}

/// Opens the newest file `list` finds in `place`, listing again when that
/// file is gone by the time it is opened.
fn open_newest(
    mut list: impl FnMut() -> io::Result<Vec<Found>>,
    place: &Path,
    me: u32,
    by_user: bool,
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
        admit(found.identity.owner, me, by_user, place)?;
        match open_regular(&found.path) {
            Ok((file, metadata)) if Identity::of(&metadata) == found.identity => {
                return Ok(Some((found, file)));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(cannot("read", &found.path)(e)),
        }
    }
    let gone = io::Error::other("its files keep disappearing or changing");
    Err(cannot("read", place)(gone))
}

fn shown_path(path: &Path) -> String {
    clean(&path.display().to_string(), REASON_CHARS_MAX)
}

/// Names on stderr a file that is read, so a wrong one is seen.
fn announce(path: &Path, other: Option<u32>) {
    let _ = writeln!(io::stderr(), "{}", reading(path, other));
}

fn print_once(file: File, printer: &mut Printer, out: &mut impl Write) -> io::Result<()> {
    let length = file.metadata()?.len();
    Lines::default().read(file.take(length), out, |line, out| printer.line(line, out))?;
    printer.report_skipped();
    Ok(())
}

/// Prints the file, then whatever is appended to it or to the files the same
/// process rolls over to. The folder is listed again only when the last
/// listing is used up. Returns only on an error.
fn follow(
    dir: &Path,
    (mut file, mut path, mut key): (File, PathBuf, Option<Key>),
    other: Option<u32>,
    told: &mut Told,
    printer: &mut Printer,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut lines = Lines::default();
    let mut waiting = VecDeque::new();
    loop {
        let owner = Identity::of(&file.metadata().map_err(cannot("read", &path))?).owner;
        let listed = match &key {
            Some(key) if waiting.is_empty() => listed(dir, |next| follows(next, key), told)
                .map(|files| waiting = successors(files.into_iter(), key, owner)),
            _ => Ok(()),
        };
        lines
            .read(&mut file, out, |line, out| printer.line(line, out))
            .map_err(cannot("show", &path))?;
        printer.report_skipped();
        listed.map_err(cannot("list", dir))?;
        match open_next(&mut waiting, key.as_ref())? {
            Some((next_file, next)) => {
                announce(&next.path, other);
                (file, path, key) = (next_file, next.path, Some(next.key));
                lines = Lines::default();
            }
            None => std::thread::sleep(POLL),
        }
    }
}

/// Opens the first of `waiting` that still carries on from `key`. A file that
/// is gone or is not the listed one ends the listing, so it is made again.
fn open_next(
    waiting: &mut VecDeque<Found>,
    key: Option<&Key>,
) -> io::Result<Option<(File, Found)>> {
    while let Some(next) = waiting.pop_front() {
        if !key.is_some_and(|key| follows(&next.key, key)) {
            continue;
        }
        match open_regular(&next.path) {
            Ok((file, metadata)) if Identity::of(&metadata) == next.identity => {
                return Ok(Some((file, next)));
            }
            Ok(_) => waiting.clear(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => waiting.clear(),
            Err(e) => return Err(cannot("read", &next.path)(e)),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Seek;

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

    #[derive(Default)]
    struct Flushes {
        written: usize,
        at: Vec<usize>,
    }

    impl Write for Flushes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.written += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.at.push(self.written);
            Ok(())
        }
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
            if let Ok(metadata) = std::fs::metadata(&file.path) {
                file.identity = Identity::of(&metadata);
            }
            Ok(vec![file])
        };
        let opened = open_newest(list, tmp.path(), 501, true).unwrap();
        assert_eq!(opened.map(|(found, _)| found.path), Some(kept));
    }

    /// Puts a link to a file outside the folder where `path` is.
    #[cfg(unix)]
    fn swap_for_a_link(path: &Path, outside: &Path) {
        std::fs::remove_file(path).unwrap();
        std::os::unix::fs::symlink(outside, path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_newest_file_swapped_after_the_listing_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let log = tmp
            .path()
            .join("troupekit-20260101T000000.000000Z-7-0.jsonl");
        std::fs::write(&log, "").unwrap();
        let mut listings = 0;
        let list = || {
            let files = log_files(tmp.path(), |_| true).map(|listing| listing.found);
            listings += 1;
            if listings == 1 {
                swap_for_a_link(&log, outside.path());
            }
            files
        };
        let me = current_user().unwrap();
        assert!(open_newest(list, tmp.path(), me, false).unwrap().is_none());
        assert_eq!(listings, 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_successor_swapped_after_the_listing_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let log = tmp
            .path()
            .join("troupekit-20260101T000000.000000Z-7-1.jsonl");
        std::fs::write(&log, "").unwrap();
        let mut waiting: VecDeque<Found> = log_files(tmp.path(), |_| true).unwrap().found.into();
        let key = key_of("troupekit-20260101T000000.000000Z-7-0.jsonl").unwrap();
        swap_for_a_link(&log, outside.path());
        assert!(open_next(&mut waiting, Some(&key)).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_never_matches_its_listing_ends_in_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::NamedTempFile::new().unwrap();
        let name = "troupekit-20260101T000000.000000Z-7-0.jsonl";
        std::fs::write(tmp.path().join(name), "").unwrap();
        let mut listings = 0;
        let list = || {
            listings += 1;
            let mut files = log_files(tmp.path(), |_| true)?.found;
            files[0].path = other.path().to_path_buf();
            Ok(files)
        };
        let me = current_user().unwrap();
        assert!(open_newest(list, tmp.path(), me, false).is_err());
        assert_eq!(listings, LIST_TRIES_MAX);
    }

    #[cfg(unix)]
    #[test]
    fn a_log_of_another_user_is_refused_unless_it_was_named() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp
            .path()
            .join("troupekit-20260101T000000.000000Z-7-0.jsonl");
        std::fs::write(&log, "").unwrap();
        let owner = Identity::of(&std::fs::metadata(&log).unwrap()).owner;
        if owner == 0 {
            return;
        }
        let other = owner + 1;
        let refused = find(tmp.path(), false, other, &mut Told::default())
            .err()
            .unwrap();
        assert!(
            refused.contains(&format!("owned by user {owner};")),
            "{refused}"
        );
        for named in [tmp.path(), &log] {
            let opened = find(named, true, other, &mut Told::default()).unwrap();
            assert_eq!(opened.other, Some(owner), "{named:?}");
        }
    }

    #[test]
    fn output_is_flushed_before_a_large_file_is_read_to_its_end() {
        let event = r#"{"v":1,"t":"event","trace":"00000000000000a1","span":0,"parent":0,"cat":"tools","name":"one","level":"info","ts_us":0}"#;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(format!("{event}\n").repeat(2000).as_bytes())
            .unwrap();
        file.rewind().unwrap();
        let mut out = Flushes::default();
        print_once(
            file,
            &mut Printer::new(troupekit_trace::Level::Info, false),
            &mut out,
        )
        .unwrap();
        assert!(out.at[0] < out.written / 2, "{:?}", out.at);
    }
}
