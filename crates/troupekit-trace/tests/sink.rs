use crate::support::{lock, scratch_dir};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use troupekit_trace::{
    CallbackSink, JsonlOptions, JsonlSink, MemorySink, Trace, TraceSet, TraceSink, Tracer,
    default_trace_path, trace_span,
};

const HEADER: &str = "{\"v\":1,\"t\":\"header\",\"trace\":\"00000000000000ab\"}";

/// Bytes the JSONL sink keeps free for its `truncated` record: the
/// longest marker plus its newline, as `MARKER_BYTES_MAX + 1` in the sink.
const MARKER_RESERVE: usize = 81;

fn append() -> JsonlOptions {
    JsonlOptions::default().with_append(true)
}

#[cfg(unix)]
#[test]
fn jsonl_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("private");
    let path = dir.join("a").join("b").join("t.jsonl");
    let sink = JsonlSink::create(&path).unwrap();
    sink.write("{}");
    drop(sink);
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&dir.join("a")), 0o700);
    assert_eq!(mode(&dir.join("a").join("b")), 0o700);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn jsonl_refuses_existing_file_without_append() {
    let dir = scratch_dir("existing");
    let path = dir.join("t.jsonl");
    let first = JsonlSink::create(&path).unwrap();
    first.write(HEADER);
    drop(first);
    assert!(JsonlSink::create(&path).is_err());
    let again = JsonlSink::with_options(&path, append()).unwrap();
    again.write("{\"n\":2}");
    drop(again);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{HEADER}\n{{\"n\":2}}\n")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn jsonl_stops_at_max_bytes_with_one_truncated_record() {
    let dir = scratch_dir("max");
    let path = dir.join("t.jsonl");
    let options = JsonlOptions::default().with_max_bytes(1_000);
    let sink = JsonlSink::with_options(&path, options).unwrap();
    let line = format!(
        "{{\"v\":1,\"t\":\"event\",\"trace\":\"00000000000000ab\",\"x\":\"{}\"}}",
        "y".repeat(40)
    );
    for _ in 0..100 {
        sink.write(&line);
    }
    drop(sink);
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let truncated: Vec<&&str> = lines
        .iter()
        .filter(|l| l.contains("\"t\":\"truncated\""))
        .collect();
    assert_eq!(truncated.len(), 1);
    assert_eq!(lines.last(), truncated.first().copied());
    let record: serde_json::Value = serde_json::from_str(truncated[0]).unwrap();
    assert_eq!(record["trace"], "00000000000000ab");
    assert!(record["ts_us"].is_u64());
    let body: usize = lines[..lines.len() - 1].iter().map(|l| l.len() + 1).sum();
    assert!(text.len() <= 1_000, "the marker is inside the limit");
    assert!(body + MARKER_RESERVE <= 1_000);
    assert!(body + line.len() + 1 + MARKER_RESERVE > 1_000);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn memory_sink_drops_oldest_and_counts() {
    let sink = MemorySink::new(3);
    for i in 1..=5 {
        sink.write(&i.to_string());
    }
    assert_eq!(sink.lines(), ["3", "4", "5"]);
    assert_eq!(sink.dropped(), 2);
    assert_eq!(MemorySink::new(0).capacity(), 1);
    assert_eq!(MemorySink::default().capacity(), 100_000);
}

#[test]
fn panicking_callback_never_fails_the_run() {
    let _guard = lock();
    let calls = Arc::new(AtomicU32::new(0));
    let seen = calls.clone();
    let sink = Arc::new(CallbackSink::new(move |_line: &str| {
        if seen.fetch_add(1, Ordering::SeqCst) == 1 {
            panic!("callback failed");
        }
    }));
    let t = Tracer::builder()
        .categories(TraceSet::all())
        .sink(sink.clone())
        .build()
        .unwrap();
    let finished = t.enter(|| {
        for _ in 0..3 {
            drop(trace_span!(Trace::Tools, "tool.call"));
        }
        true
    });
    drop(t);
    assert!(finished);
    assert_eq!(sink.panics(), 1);
    assert!(sink.is_disabled());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn root_span_end_flushes_the_file() {
    let _guard = lock();
    let dir = scratch_dir("flush");
    let path = dir.join("t.jsonl");
    let options = JsonlOptions::default().with_flush_every(1_000_000);
    let sink = Arc::new(JsonlSink::with_options(&path, options).unwrap());
    let t = Tracer::builder().sink(sink.clone()).build().unwrap();
    t.enter(|| drop(trace_span!(Trace::Agents, "agent.run")));
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        text.lines().filter(|l| l.contains("\"t\":\"end\"")).count(),
        1
    );
    drop(t);
    drop(sink);
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("\"t\":\"footer\"")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn default_path_sanitizes_name() {
    let path = default_trace_path("My Agent/../x\u{e9}", 0xab);
    let file = path.file_name().unwrap().to_str().unwrap();
    assert_eq!(file, "_y__gent____x__-00000000000000ab.jsonl");
    let empty = default_trace_path("", 1);
    assert_eq!(empty.file_name().unwrap(), "trace-0000000000000001.jsonl");
    let long = default_trace_path(&"a".repeat(500), 1);
    assert_eq!(
        long.file_name().unwrap().len(),
        64 + "-0000000000000001.jsonl".len()
    );
}

#[test]
fn tracer_built_inside_a_sink_write_is_refused() {
    let _guard = lock();
    let results = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = results.clone();
    let sink = Arc::new(CallbackSink::new(move |_line: &str| {
        let built = Tracer::builder()
            .sink(Arc::new(MemorySink::default()))
            .build()
            .map(|_| ());
        seen.lock().unwrap().push(built);
    }));
    let t = Tracer::builder().sink(sink).build().unwrap();
    drop(t);
    let results = results.lock().unwrap();
    assert!(!results.is_empty());
    assert!(
        results
            .iter()
            .all(|r| *r == Err(troupekit_trace::TraceError::InsideSink))
    );
}

struct TracingFlush {
    flushes: AtomicU32,
}

impl TraceSink for TracingFlush {
    fn write(&self, _line: &str) {}

    fn flush(&self) {
        let depth = self.flushes.fetch_add(1, Ordering::SeqCst);
        assert!(depth < 100, "flush re-entered itself");
        drop(trace_span!(Trace::Tools, "inside.flush"));
    }
}

#[test]
fn a_sink_flush_that_traces_does_not_flush_again() {
    let _guard = lock();
    let sink = Arc::new(TracingFlush {
        flushes: AtomicU32::new(0),
    });
    let t = Tracer::builder()
        .categories(TraceSet::all())
        .sink(sink.clone())
        .build()
        .unwrap();
    t.enter(|| drop(trace_span!(Trace::Tools, "root")));
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 1);
    drop(t);
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 2);
}

#[test]
fn append_separates_a_last_line_without_newline() {
    let dir = scratch_dir("tail");
    let path = dir.join("t.jsonl");
    std::fs::write(&path, format!("{HEADER}\n{{\"n\":1}}")).unwrap();
    let sink = JsonlSink::with_options(&path, append()).unwrap();
    sink.write("{\"n\":2}");
    drop(sink);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, format!("{HEADER}\n{{\"n\":1}}\n{{\"n\":2}}\n"));
    std::fs::write(&path, format!("{HEADER}\n")).unwrap();
    drop(JsonlSink::with_options(&path, append()).unwrap());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{HEADER}\n")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn append_to_a_file_over_the_limit_stops_without_panicking() {
    let dir = scratch_dir("over");
    let path = dir.join("t.jsonl");
    let old = format!("{HEADER}\n{}\n", "{\"n\":1}\n".repeat(30).trim_end());
    std::fs::write(&path, &old).unwrap();
    let size = old.len() as u64;
    for max in [size / 2, size] {
        let sink = JsonlSink::with_options(&path, append().with_max_bytes(max)).unwrap();
        for _ in 0..3 {
            sink.write("{\"n\":2}");
        }
        assert_eq!(sink.bytes_written(), size);
        assert_eq!(sink.errors(), 0);
        drop(sink);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn append_refuses_a_file_that_is_not_a_trace() {
    let dir = scratch_dir("foreign");
    let path = dir.join(".env");
    std::fs::write(&path, "KEY=value\n").unwrap();
    assert!(JsonlSink::with_options(&path, append()).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "KEY=value\n");
    let empty = dir.join("empty.jsonl");
    std::fs::write(&empty, "").unwrap();
    assert!(JsonlSink::with_options(&empty, append()).is_ok());
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn append_refuses_a_symlink_and_makes_the_file_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("link");
    let target = dir.join("target.jsonl");
    std::fs::write(&target, format!("{HEADER}\n")).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = dir.join("link.jsonl");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(JsonlSink::with_options(&link, append()).is_err());
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&target), 0o644);
    drop(JsonlSink::with_options(&target, append()).unwrap());
    assert_eq!(mode(&target), 0o600);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn append_makes_an_empty_file_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("empty-mode");
    let path = dir.join("t.jsonl");
    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let sink = JsonlSink::with_options(&path, append()).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    drop(sink);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn append_refuses_a_fifo_and_a_device() {
    let dir = scratch_dir("fifo");
    let fifo = dir.join("t.jsonl");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());
    for path in [fifo.as_path(), std::path::Path::new("/dev/null")] {
        let refused = JsonlSink::with_options(path, append()).err();
        let kind = refused.map(|error| error.kind());
        assert_eq!(kind, Some(std::io::ErrorKind::InvalidInput), "{path:?}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn append_refuses_a_file_with_another_hard_link() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("hard-link");
    let (other, path) = (dir.join("other"), dir.join("t.jsonl"));
    std::fs::write(&other, "").unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::hard_link(&other, &path).unwrap();
    let refused = JsonlSink::with_options(&path, append()).err();
    let kind = refused.map(|error| error.kind());
    assert_eq!(kind, Some(std::io::ErrorKind::InvalidInput));
    let mode = std::fs::metadata(&other).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
    assert_eq!(std::fs::read(&other).unwrap(), b"");
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn append_sets_the_private_mode_even_on_a_private_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("always-mode");
    let path = dir.join("t.jsonl");
    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o4600)).unwrap();
    let sink = JsonlSink::with_options(&path, append()).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o600);
    drop(sink);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn file_limit_counts_the_truncated_record() {
    let dir = scratch_dir("tiny");
    let path = dir.join("t.jsonl");
    let sink = JsonlSink::with_options(&path, JsonlOptions::default().with_max_bytes(1)).unwrap();
    sink.write(HEADER);
    assert_eq!(sink.bytes_written(), 0);
    drop(sink);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    let path = dir.join("u.jsonl");
    let sink = JsonlSink::with_options(&path, JsonlOptions::default().with_max_bytes(300)).unwrap();
    for _ in 0..10 {
        sink.write(HEADER);
    }
    let written = sink.bytes_written();
    drop(sink);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.len() as u64, written);
    assert!(written <= 300);
    assert!(text.lines().last().unwrap().contains("\"t\":\"truncated\""));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn memory_sink_drops_oldest_past_its_byte_limit() {
    let sink = MemorySink::new(100).with_max_bytes(10);
    for line in ["aaaa", "bbbb", "cccc"] {
        sink.write(line);
    }
    assert_eq!(sink.lines(), ["bbbb", "cccc"]);
    sink.write(&"z".repeat(11));
    assert_eq!(sink.lines(), ["bbbb", "cccc"]);
    assert_eq!(sink.dropped(), 2);
    assert_eq!(MemorySink::default().max_bytes(), 64 * 1024 * 1024);
}
