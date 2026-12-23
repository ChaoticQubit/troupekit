mod files;
mod text;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::args::LogsArgs;

use files::{
    Found, Key, Opened, cannot, find, follows, log_files, open_regular, owner_of, successors,
};
use text::{Lines, Printer, REASON_CHARS_MAX, clean, trace_of};

const TRACE_SCAN_BYTES_MAX: u64 = 16 << 20;
const NO_TRACE: &str = "0000000000000000";
const POLL: Duration = Duration::from_millis(250);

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

fn shown_path(path: &Path) -> String {
    clean(&path.display().to_string(), REASON_CHARS_MAX)
}

/// Names on stderr a file that is read, so a wrong one is seen.
fn announce(path: &Path) {
    let path = clean(&path.display().to_string(), usize::MAX);
    let _ = writeln!(io::stderr(), "troupekit: reading {path}");
}

/// Tells whether the start of `file` holds two trace ids, and rewinds it.
fn several_traces(file: &mut File) -> io::Result<bool> {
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
    printer: &mut Printer,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut lines = Lines::default();
    let mut waiting = VecDeque::new();
    loop {
        let owner = owner_of(&file.metadata().map_err(cannot("read", &path))?);
        let listed = match &key {
            Some(key) if waiting.is_empty() => log_files(dir, |next| follows(next, key))
                .map(|files| waiting = successors(files.into_iter(), key, owner)),
            _ => Ok(()),
        };
        lines
            .read(&mut file, out, |line, out| printer.line(line, out))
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

#[cfg(test)]
mod tests {
    use super::*;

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
