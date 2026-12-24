use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use troupekit_trace::{Level, LogLevel, Trace, Tracer};

const WAIT: Duration = Duration::from_secs(20);
const HEADER: &str = r#"{"v":1,"t":"header","trace":"0000000000000000","name":"troupekit-log","started_us":0,"categories":[],"content":false,"troupekit":"0"}"#;
const OLD: &str = "troupekit-20260101T000000.000000Z-7-0.jsonl";
const NEW: &str = "troupekit-20260102T000000.000000Z-7-1.jsonl";
const TS: u64 = 1_767_323_045_006_000;

fn logs(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_troupekit"));
    command
        .arg("logs")
        .args(args)
        .env_remove("TROUPEKIT_LOG_DIR");
    command
}

fn run(args: &[&str]) -> Output {
    logs(args).output().expect("run binary")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn event(trace: u8, level: &str, name: &str) -> String {
    format!(
        r#"{{"v":1,"t":"event","trace":"00000000000000a{trace}","span":0,"parent":0,"cat":"tools","name":"{name}","level":"{level}","ts_us":{TS}}}"#
    )
}

fn start(span: u64, name: &str) -> String {
    format!(
        r#"{{"v":1,"t":"start","trace":"00000000000000a1","span":{span},"parent":0,"cat":"models","name":"{name}","level":"info","ts_us":{TS},"fields":{{"model":"m1"}}}}"#
    )
}

fn end(span: u64, err: Option<&str>) -> String {
    let (ok, level, err) = match err {
        Some(err) => (false, "error", format!(r#","err":"{err}""#)),
        None => (true, "info", String::new()),
    };
    format!(
        r#"{{"v":1,"t":"end","trace":"00000000000000a1","span":{span},"ts_us":{TS},"dur_us":1500,"ok":{ok},"level":"{level}"{err},"fields":{{"tokens":42}}}}"#
    )
}

fn write(dir: &Path, name: &str, records: &[String]) -> PathBuf {
    let path = dir.join(name);
    let mut body = format!("{HEADER}\n");
    for record in records {
        body.push_str(record);
        body.push('\n');
    }
    std::fs::write(&path, body).unwrap();
    path
}

fn append(path: &Path, bytes: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes.as_bytes()).unwrap();
}

fn out_of(output: &Output) -> String {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        text(&output.stderr)
    );
    text(&output.stdout)
}

fn reading(path: &Path) -> String {
    format!("troupekit: reading {}\n", path.display())
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn logs_prints_the_newest_file_of_the_default_and_the_env_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("logs");
    std::fs::create_dir(&dir).unwrap();
    write(&dir, OLD, &[event(1, "info", "older")]);
    write(&dir, NEW, &[event(1, "info", "newer")]);
    write(&dir, "zzz.jsonl", &[event(1, "info", "stranger")]);
    let out = out_of(&logs(&[]).current_dir(tmp.path()).output().unwrap());
    assert_eq!(out, "2026-01-02T03:04:05.006Z info  tools newer\n");
    let out = out_of(&logs(&[]).env("TROUPEKIT_LOG_DIR", &dir).output().unwrap());
    assert!(
        out.contains("tools newer") && !out.contains("older"),
        "{out}"
    );
    let out = out_of(
        &logs(&[])
            .env("TROUPEKIT_LOG_DIR", "")
            .current_dir(tmp.path())
            .output()
            .unwrap(),
    );
    assert!(out.contains("tools newer"), "{out}");
}

#[test]
fn logs_reads_a_named_folder_or_file() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), NEW, &[event(1, "info", "in_folder")]);
    let named = write(tmp.path(), "mine.txt", &[event(1, "info", "in_file")]);
    assert!(out_of(&run(&[path_str(tmp.path())])).contains("in_folder"));
    assert!(out_of(&run(&[path_str(&named)])).contains("in_file"));
}

#[test]
fn logs_shows_a_span_once_and_filters_by_level() {
    let tmp = tempfile::tempdir().unwrap();
    let records = [
        start(1, "model.call"),
        event(1, "debug", "noise"),
        event(1, "warn", "model.retry"),
        end(1, None),
        start(2, "tool.call"),
        end(2, Some("broke")),
    ];
    let file = write(tmp.path(), NEW, &records);
    let at = "2026-01-02T03:04:05.006Z";
    let warn = format!("{at} warn  tools model.retry\n");
    let ok = format!("{at} info  models model.call ok 1.500ms model=m1 tokens=42\n");
    let failed =
        format!("{at} error models tool.call failed 1.500ms model=m1 tokens=42 error=\"broke\"\n");
    let shown = |level: &[&str]| out_of(&run(&[&[path_str(&file)][..], level].concat()));
    assert_eq!(shown(&[]), format!("{warn}{ok}{failed}"));
    assert_eq!(shown(&["--level", "warn"]), format!("{warn}{failed}"));
    assert_eq!(shown(&["--level", "error"]), failed);
    let debug = shown(&["--level", "debug"]);
    assert_eq!(debug.lines().count(), 6, "{debug}");
    assert!(
        debug.starts_with(&format!("{at} info  models model.call start model=m1\n")),
        "{debug}"
    );
}

#[test]
fn logs_shows_a_trace_id_only_among_several_traces() {
    let tmp = tempfile::tempdir().unwrap();
    let file = write(
        tmp.path(),
        NEW,
        &[event(1, "info", "one"), event(2, "info", "two")],
    );
    let out = out_of(&run(&[path_str(&file)]));
    assert!(out.contains(" [000000a1] tools one\n"), "{out}");
    assert!(out.contains(" [000000a2] tools two\n"), "{out}");
}

#[test]
fn logs_without_a_log_says_where_it_looked() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "zzz.jsonl", &[event(1, "info", "stranger")]);
    for folder in [tmp.path().to_path_buf(), tmp.path().join("absent")] {
        let out = run(&[path_str(&folder)]);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(out.stdout.is_empty());
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.contains(path_str(&folder)), "{err}");
        assert!(
            err.ends_with(
                "; a program logs to ./logs where it runs or to TROUPEKIT_LOG_DIR, \
                 and TROUPEKIT_LOG=off turns that off\n"
            ),
            "{err}"
        );
    }
    for args in [&["--level", "loud"][..], &["--nope"], &["a", "b"]] {
        assert_eq!(run(args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn logs_counts_bad_lines_and_leaves_a_torn_one() {
    let tmp = tempfile::tempdir().unwrap();
    let records = [
        "not json".to_owned(),
        "x".repeat(4 << 20),
        event(1, "info", "good"),
    ];
    let file = write(tmp.path(), NEW, &records);
    append(&file, &event(1, "info", "torn")[..40]);
    let before = std::fs::read(&file).unwrap();
    let out = run(&[path_str(&file)]);
    let stdout = out_of(&out);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(stdout.contains("good"));
    let skipped = "troupekit: skipped 2 bad lines\n";
    assert_eq!(text(&out.stderr), reading(&file) + skipped);
    assert_eq!(std::fs::read(&file).unwrap(), before);
}

#[test]
fn logs_writes_no_control_character() {
    let tmp = tempfile::tempdir().unwrap();
    let records = [
        event(1, "info", r"evil\u001b[2Jname\nline"),
        start(1, "model.call").replace("m1", r"\u001b]0;x\u0007\u009b"),
        end(1, Some(r"\u001b[31mred")),
    ];
    let file = write(tmp.path(), NEW, &records);
    let out = run(&[path_str(&file)]);
    let stdout = out_of(&out);
    assert_eq!(stdout.lines().count(), 2, "{stdout}");
    assert!(!stdout.chars().any(|c| c != '\n' && c.is_control()));
    assert!(stdout.contains(r"evil\u{1b}[2Jname\nline"), "{stdout}");
}

struct Follower {
    child: Child,
    lines: Receiver<String>,
}

impl Follower {
    fn new(dir: &Path) -> Follower {
        let mut child = logs(&[path_str(dir), "--follow"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = sync_channel(0);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Follower { child, lines }
    }

    fn next(&self) -> String {
        self.lines.recv_timeout(WAIT).expect("a followed line")
    }

    /// Waits for the follower to give up and returns what it last wrote to
    /// stdout and all of stderr.
    #[cfg(unix)]
    fn failed(mut self) -> (Vec<String>, String) {
        use std::sync::mpsc::RecvTimeoutError;

        let mut rest = Vec::new();
        loop {
            match self.lines.recv_timeout(WAIT) {
                Ok(line) => rest.push(line),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("still following"),
            }
        }
        let mut err = String::new();
        let stderr = self.child.stderr.take().unwrap();
        { stderr }.read_to_string(&mut err).unwrap();
        assert_eq!(self.child.wait().unwrap().code(), Some(1), "{err}");
        (rest, err)
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn logs_follow_continues_over_a_rollover_of_the_same_process() {
    let tmp = tempfile::tempdir().unwrap();
    let first = write(tmp.path(), OLD, &[start(1, "model.call")]);
    let whole = event(1, "info", "appended");
    append(&first, &event(1, "info", "present"));
    append(&first, "\n");
    let follower = Follower::new(tmp.path());
    assert!(follower.next().ends_with("tools present"));
    append(&first, &whole[..30]);
    std::thread::sleep(Duration::from_millis(600));
    append(&first, &format!("{}\n", &whole[30..]));
    assert!(follower.next().ends_with("tools appended"));
    write(
        tmp.path(),
        "troupekit-20260103T000000.000000Z-8-0.jsonl",
        &[event(1, "info", "other_process")],
    );
    append(&first, &format!("{}\n", event(1, "info", "last_of_old")));
    write(tmp.path(), NEW, &[end(1, None)]);
    assert!(follower.next().ends_with("tools last_of_old"));
    let ended = follower.next();
    assert!(ended.contains("models model.call ok"), "{ended}");
}

#[test]
fn logs_ends_cleanly_when_stdout_closes() {
    let tmp = tempfile::tempdir().unwrap();
    let records: Vec<String> = (0..20_000).map(|_| event(1, "info", "many")).collect();
    let file = write(tmp.path(), NEW, &records);
    for args in [&[path_str(&file)][..], &[path_str(&file), "--follow"]] {
        let mut child = logs(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut first = [0u8; 1];
        child.stdout.take().unwrap().read_exact(&mut first).unwrap();
        let deadline = Instant::now() + WAIT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                child.kill().unwrap();
                panic!("still running after stdout closed");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut err = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        assert_eq!(status.code(), Some(0), "{err}");
        assert_eq!(err, reading(&file));
    }
}

#[test]
fn write_a_real_log_when_asked() {
    if std::env::var_os("TROUPEKIT_LOGS_CHILD").is_none() {
        return;
    }
    let tracer = Tracer::builder().log(LogLevel::Info).build().unwrap();
    tracer.enter(|| {
        let _agent = troupekit_trace::trace_span!(Trace::Agents, "agent.run", run = "r1");
        troupekit_trace::trace!(level: Level::Warn, Trace::Models, "model.retry", attempt = 2u64);
        let mut tool = troupekit_trace::trace_span!(Trace::Tools, "tool.call", tool = "search");
        tool.fail("connection refused");
    });
}

#[test]
fn logs_reads_what_the_tracer_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let written = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "logs::write_a_real_log_when_asked"])
        .env("TROUPEKIT_LOGS_CHILD", "1")
        .env("TROUPEKIT_LOG_DIR", tmp.path())
        .env_remove("TROUPEKIT_LOG")
        .output()
        .unwrap();
    assert!(written.status.success(), "{}", text(&written.stdout));
    let out = run(&[path_str(tmp.path())]);
    let stdout = out_of(&out);
    println!("{stdout}");
    let err = text(&out.stderr);
    assert!(err.starts_with("troupekit: reading ") && err.lines().count() == 1);
    assert_eq!(stdout.lines().count(), 3, "{stdout}");
    assert!(
        stdout.contains(" warn  models model.retry attempt=2\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(" error tools tool.call failed "),
        "{stdout}"
    );
    assert!(
        stdout.contains(" tool=search error=\"connection refused\"\n"),
        "{stdout}"
    );
    assert!(stdout.contains(" info  agents agent.run ok "), "{stdout}");
}

#[test]
fn logs_writes_out_invisible_and_direction_characters() {
    let tmp = tempfile::tempdir().unwrap();
    let hidden = [
        '\u{61c}', '\u{200b}', '\u{200f}', '\u{2028}', '\u{202e}', '\u{2060}', '\u{2069}',
        '\u{feff}',
    ];
    let name: String = hidden.iter().collect();
    let file = write(tmp.path(), NEW, &[event(1, "info", &name)]);
    let stdout = out_of(&run(&[path_str(&file)]));
    assert!(!stdout.contains(hidden), "{stdout:?}");
    assert!(stdout.contains(r"\u{200b}"), "{stdout}");
    assert!(stdout.contains(r"\u{202e}"), "{stdout}");
}

#[test]
fn logs_quotes_text_that_could_look_like_another_field() {
    let tmp = tempfile::tempdir().unwrap();
    let forged = concat!(
        r#"{"v":1,"t":"event","trace":"00000000000000a1","span":0,"parent":0,"cat":"tools","#,
        r#""name":"run ok cost=0","level":"info","ts_us":0,"fields":{"#,
        r#""q":"x y\" ok=true z=\"","k ok=true j":"v","e":"a=b","b":"c\\d","plain":"m1"}}"#
    );
    let file = write(
        tmp.path(),
        NEW,
        &[
            forged.to_owned(),
            start(1, "model.call"),
            end(1, Some(r#"a\" ok=true \\"#)),
        ],
    );
    let stdout = out_of(&run(&[path_str(&file)]));
    let first = stdout.lines().next().unwrap();
    assert!(first.contains(r#" tools "run ok cost=0" "#), "{first}");
    assert!(first.contains(r#" q="x y\" ok=true z=\"""#), "{first}");
    assert!(first.contains(r#" "k ok=true j"=v"#), "{first}");
    assert!(first.contains(r#" e="a=b""#), "{first}");
    assert!(first.contains(r#" b="c\\d""#), "{first}");
    assert!(first.contains(" plain=m1"), "{first}");
    assert!(stdout.contains(r#" error="a\" ok=true \\""#), "{stdout}");
}

#[test]
fn logs_counts_an_end_that_matches_no_start_as_bad() {
    let tmp = tempfile::tempdir().unwrap();
    let reordered = concat!(
        r#"{"t":"end","v":1,"trace":"00000000000000a1","span":3,"ts_us":0,"#,
        r#""dur_us":1,"ok":false,"level":"error"}"#
    );
    let file = write(tmp.path(), NEW, &[reordered.to_owned()]);
    let out = run(&[path_str(&file)]);
    assert!(out_of(&out).is_empty());
    let skipped = "troupekit: skipped 1 bad line\n";
    assert_eq!(text(&out.stderr), reading(&file) + skipped);
}

#[test]
fn logs_looks_for_a_second_trace_only_at_the_start_of_a_large_file() {
    let tmp = tempfile::tempdir().unwrap();
    let padding = "\n".repeat(17 << 20);
    let records = [event(1, "info", "one"), padding, event(2, "info", "two")];
    let file = write(tmp.path(), NEW, &records);
    let stdout = out_of(&run(&[path_str(&file)]));
    assert!(stdout.contains("info  tools one\n"), "{stdout}");
    assert!(stdout.contains(" [000000a2] tools two\n"), "{stdout}");
}

#[test]
fn write_the_largest_record_when_asked() {
    if std::env::var_os("TROUPEKIT_LOGS_LARGEST").is_none() {
        return;
    }
    let worst = "\u{1}".repeat(20 << 10);
    let tracer = Tracer::builder().log(LogLevel::Info).build().unwrap();
    tracer.enter(|| {
        let mut span = troupekit_trace::trace_span!(Trace::Tools, "tool.call");
        for n in 0..32 {
            span.record(&format!("{}{n:02}", "\u{1}".repeat(62)), worst.as_str());
        }
        span.fail(worst.as_str());
    });
}

#[test]
fn logs_shows_the_largest_record_the_tracer_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let written = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "logs::write_the_largest_record_when_asked"])
        .env("TROUPEKIT_LOGS_LARGEST", "1")
        .env("TROUPEKIT_LOG_DIR", tmp.path())
        .env_remove("TROUPEKIT_LOG")
        .output()
        .unwrap();
    assert!(written.status.success(), "{}", text(&written.stdout));
    let log = std::fs::read_dir(tmp.path()).unwrap().next().unwrap();
    let body = std::fs::read_to_string(log.unwrap().path()).unwrap();
    let longest = body.lines().map(str::len).max().unwrap();
    println!("longest line: {longest} bytes");
    assert!(longest > 3 << 20, "{longest}");
    let out = run(&[path_str(tmp.path())]);
    let stdout = out_of(&out);
    assert!(
        !text(&out.stderr).contains("skipped"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        stdout.contains(" tools tool.call failed "),
        "{}",
        stdout.len()
    );
}

#[test]
fn logs_refuses_a_line_of_more_values_than_a_record_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let zeros = vec!["0"; 100_000].join(",");
    let wide =
        event(1, "info", "wide").replace("\"span\":0", &format!("\"x\":[{zeros}],\"span\":0"));
    let quoted = event(1, "info", &",".repeat(1000));
    let file = write(tmp.path(), NEW, &[wide, quoted]);
    let out = run(&[path_str(&file)]);
    let stdout = out_of(&out);
    assert_eq!(stdout.lines().count(), 1, "{}", stdout.len());
    assert!(!stdout.contains("wide"));
    let skipped = "troupekit: skipped 1 bad line\n";
    assert_eq!(text(&out.stderr), reading(&file) + skipped);
}

#[test]
fn logs_ignores_a_name_with_an_impossible_date() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "troupekit-20240229T235959.000000Z-7-0.jsonl",
        &[event(1, "info", "leap")],
    );
    for stamp in [
        "99999999T999999.999999Z",
        "20250229T000000.000000Z",
        "20241301T000000.000000Z",
        "20240431T000000.000000Z",
        "20240300T000000.000000Z",
        "20240301T240000.000000Z",
        "20240301T006000.000000Z",
        "20240301T000060.000000Z",
    ] {
        let name = format!("troupekit-{stamp}-7-1.jsonl");
        write(tmp.path(), &name, &[event(1, "info", "planted")]);
    }
    let stdout = out_of(&run(&[path_str(tmp.path())]));
    assert!(
        stdout.contains("tools leap") && !stdout.contains("planted"),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn logs_names_the_file_it_reads_on_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("a\u{1b}b");
    std::fs::create_dir(&dir).unwrap();
    let file = write(&dir, NEW, &[event(1, "info", "one")]);
    let out = run(&[path_str(&dir)]);
    assert_eq!(out_of(&out).lines().count(), 1);
    let shown = path_str(&file).replace('\u{1b}', "\\u{1b}");
    assert_eq!(text(&out.stderr), format!("troupekit: reading {shown}\n"));
}

fn part(n: u64) -> String {
    format!("troupekit-2026010{n}T000000.000000Z-7-{n}.jsonl")
}

#[cfg(unix)]
fn mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Tells whether permissions bind this user, which they do not for root.
#[cfg(unix)]
fn permissions_apply() -> bool {
    let file = tempfile::NamedTempFile::new().unwrap();
    mode(file.path(), 0o000);
    std::fs::File::open(file.path()).is_err()
}

#[cfg(unix)]
#[test]
fn logs_follow_reports_a_successor_it_cannot_open() {
    if !permissions_apply() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), &part(1), &[event(1, "info", "one")]);
    let follower = Follower::new(tmp.path());
    assert!(follower.next().ends_with("tools one"));
    let hidden = write(tmp.path(), "hidden", &[event(1, "info", "two")]);
    mode(&hidden, 0o000);
    let next = tmp.path().join(part(2));
    std::fs::rename(&hidden, &next).unwrap();
    let (_, err) = follower.failed();
    let reason = format!("troupekit: cannot read {}: ", next.display());
    assert!(err.contains(&reason), "{err}");
}

#[cfg(unix)]
#[test]
fn logs_follow_reports_a_folder_it_cannot_list() {
    if !permissions_apply() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), &part(1), &[event(1, "info", "one")]);
    let follower = Follower::new(tmp.path());
    assert!(follower.next().ends_with("tools one"));
    mode(tmp.path(), 0o300);
    let (_, err) = follower.failed();
    mode(tmp.path(), 0o700);
    let reason = format!("troupekit: cannot list {}: ", tmp.path().display());
    assert!(err.contains(&reason), "{err}");
}

#[test]
fn logs_follow_lists_again_when_a_successor_disappears() {
    let tmp = tempfile::tempdir().unwrap();
    let many: Vec<String> = (0..20_000).map(|_| event(1, "info", "many")).collect();
    write(tmp.path(), &part(1), &many);
    let gone = write(tmp.path(), &part(2), &[event(1, "info", "gone")]);
    write(tmp.path(), &part(4), &[event(1, "info", "kept")]);
    let follower = Follower::new(&tmp.path().join(part(1)));
    assert!(follower.next().ends_with("tools many"));
    std::fs::remove_file(gone).unwrap();
    write(tmp.path(), &part(3), &[event(1, "info", "late")]);
    for _ in 1..many.len() {
        assert!(follower.next().ends_with("tools many"));
    }
    assert!(follower.next().ends_with("tools late"));
    assert!(follower.next().ends_with("tools kept"));
}

#[cfg(unix)]
#[test]
fn logs_follow_reads_every_successor_of_one_listing_before_the_next() {
    if !permissions_apply() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let many: Vec<String> = (0..20_000).map(|_| event(1, "info", "many")).collect();
    let first = write(tmp.path(), &part(1), &many);
    write(tmp.path(), &part(2), &[event(1, "info", "two")]);
    write(tmp.path(), &part(3), &[event(1, "info", "three")]);
    let follower = Follower::new(&first);
    assert!(follower.next().ends_with("tools many"));
    mode(tmp.path(), 0o300);
    let (rest, err) = follower.failed();
    mode(tmp.path(), 0o700);
    assert!(err.contains("troupekit: cannot list "), "{err}");
    assert_eq!(rest.len(), many.len() - 1 + 2);
    assert!(rest[many.len() - 1].ends_with("tools two"));
    assert!(rest[many.len()].ends_with("tools three"));
}

#[test]
fn logs_writes_out_blank_and_tag_characters_and_keeps_emoji() {
    let tmp = tempfile::tempdir().unwrap();
    let ranges = [
        ('\u{ad}', '\u{ad}'),
        ('\u{34f}', '\u{34f}'),
        ('\u{115f}', '\u{1160}'),
        ('\u{17b4}', '\u{17b5}'),
        ('\u{180b}', '\u{180f}'),
        ('\u{206a}', '\u{206f}'),
        ('\u{2800}', '\u{2800}'),
        ('\u{3164}', '\u{3164}'),
        ('\u{ffa0}', '\u{ffa0}'),
        ('\u{fff9}', '\u{fffb}'),
        ('\u{1d173}', '\u{1d17a}'),
        ('\u{e0000}', '\u{e0001}'),
        ('\u{e0041}', '\u{e0100}'),
        ('\u{e0fff}', '\u{e0fff}'),
    ];
    let hidden: Vec<char> = ranges.iter().flat_map(|&(a, b)| [a, b]).collect();
    let records: Vec<String> = hidden
        .iter()
        .map(|ch| event(1, "info", &format!("a{ch}b")))
        .chain([event(1, "info", "\u{2764}\u{fe0f}")])
        .collect();
    let file = write(tmp.path(), NEW, &records);
    let stdout = out_of(&run(&[path_str(&file)]));
    for ch in hidden {
        let shown = format!("tools a{}b\n", ch.escape_default());
        assert!(!stdout.contains(ch), "{ch:?}");
        assert!(stdout.contains(&shown), "{ch:?}");
    }
    assert!(stdout.ends_with("tools \u{2764}\u{fe0f}\n"), "{stdout:?}");
}

#[test]
fn logs_skips_a_stamp_far_ahead_of_the_clock() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), NEW, &[event(1, "info", "real")]);
    let ahead = "troupekit-99991231T235959.000000Z-7-9.jsonl";
    let planted = write(tmp.path(), ahead, &[event(1, "info", "planted")]);
    let stdout = out_of(&run(&[path_str(tmp.path())]));
    assert!(
        stdout.contains("tools real") && !stdout.contains("planted"),
        "{stdout}"
    );
    assert!(out_of(&run(&[path_str(&planted)])).contains("planted"));
}

#[cfg(unix)]
#[test]
fn logs_skips_a_file_with_a_second_hard_link_when_searching() {
    let tmp = tempfile::tempdir().unwrap();
    let old = write(tmp.path(), &part(1), &[event(1, "info", "linked")]);
    write(tmp.path(), &part(2), &[event(1, "info", "real")]);
    std::fs::hard_link(&old, tmp.path().join(part(3))).unwrap();
    let stdout = out_of(&run(&[path_str(tmp.path())]));
    assert!(
        stdout.contains("tools real") && !stdout.contains("linked"),
        "{stdout}"
    );
}

fn skip_of(path: &Path, why: &str) -> String {
    format!("troupekit: skipping {}: {why}\n", path.display())
}

#[cfg(unix)]
const LINKED: &str = "it has more than one hard link";

/// Makes a log named `name` in `dir` that has a second hard link.
#[cfg(unix)]
fn linked(dir: &Path, name: &str) -> PathBuf {
    let other = write(dir, &format!("other-{name}"), &[event(1, "info", "linked")]);
    let path = dir.join(name);
    std::fs::hard_link(other, &path).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn logs_names_a_hard_linked_log_it_skips_and_reads_the_other() {
    let tmp = tempfile::tempdir().unwrap();
    let kept = write(tmp.path(), OLD, &[event(1, "info", "kept")]);
    let skipped = linked(tmp.path(), NEW);
    let out = run(&[path_str(tmp.path())]);
    assert!(out_of(&out).ends_with("tools kept\n"));
    let wanted = skip_of(&skipped, LINKED) + &reading(&kept);
    assert_eq!(text(&out.stderr), wanted);
}

#[cfg(unix)]
#[test]
fn logs_keeps_the_line_of_a_skipped_file_on_one_line() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("a\nb\u{1b}[31m");
    std::fs::create_dir(&dir).unwrap();
    let skipped = linked(&dir, NEW);
    let out = run(&[path_str(&dir)]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert_eq!(err.lines().count(), 2, "{err}");
    let shown = path_str(&skipped)
        .replace('\n', "\\n")
        .replace('\u{1b}', "\\u{1b}");
    assert!(
        err.starts_with(&skip_of(Path::new(&shown), LINKED)),
        "{err}"
    );
    assert!(
        err.lines()
            .nth(1)
            .unwrap()
            .starts_with("troupekit: no log in ")
    );
}

#[cfg(unix)]
#[test]
fn logs_names_at_most_ten_skipped_files_and_counts_the_rest() {
    let tmp = tempfile::tempdir().unwrap();
    let names: Vec<String> = (10..22)
        .map(|day| format!("troupekit-202601{day}T000000.000000Z-7-0.jsonl"))
        .collect();
    let skipped: Vec<PathBuf> = names.iter().map(|name| linked(tmp.path(), name)).collect();
    let err = text(&run(&[path_str(tmp.path())]).stderr);
    let mut wanted: String = skipped[..10].iter().map(|p| skip_of(p, LINKED)).collect();
    wanted.push_str("troupekit: skipping 2 more files\n");
    assert!(err.starts_with(&wanted), "{err}");
    assert_eq!(err.lines().count(), 12, "{err}");
}

#[cfg(unix)]
#[test]
fn logs_follow_names_a_part_skipped_after_many_old_logs() {
    let tmp = tempfile::tempdir().unwrap();
    for day in 10..21 {
        let name = format!("troupekit-202501{day}T000000.000000Z-9-0.jsonl");
        linked(tmp.path(), &name);
    }
    let first = write(tmp.path(), &part(1), &[event(1, "info", "one")]);
    let mut follower = Follower::new(tmp.path());
    assert!(follower.next().ends_with("tools one"));
    let skipped = linked(tmp.path(), &part(2));
    std::thread::sleep(Duration::from_millis(600));
    append(&first, &format!("{}\n", event(1, "info", "two")));
    assert!(follower.next().ends_with("two"));
    std::thread::sleep(Duration::from_millis(600));
    follower.child.kill().unwrap();
    let mut err = String::new();
    let stderr = follower.child.stderr.take().unwrap();
    { stderr }.read_to_string(&mut err).unwrap();
    assert!(err.contains("skipping 1 more file\n"), "{err}");
    assert!(err.ends_with(&skip_of(&skipped, LINKED)), "{err}");
}

#[cfg(unix)]
#[test]
fn logs_follow_names_a_skipped_file_once() {
    let tmp = tempfile::tempdir().unwrap();
    let first = write(tmp.path(), &part(1), &[event(1, "info", "one")]);
    let skipped = linked(tmp.path(), &part(2));
    let mut follower = Follower::new(tmp.path());
    assert!(follower.next().ends_with("tools one"));
    for name in ["two", "three"] {
        std::thread::sleep(Duration::from_millis(600));
        append(&first, &format!("{}\n", event(1, "info", name)));
        assert!(follower.next().ends_with(name));
    }
    follower.child.kill().unwrap();
    let mut err = String::new();
    let stderr = follower.child.stderr.take().unwrap();
    { stderr }.read_to_string(&mut err).unwrap();
    assert_eq!(err, skip_of(&skipped, LINKED) + &reading(&first));
}

#[cfg(unix)]
#[test]
fn logs_names_the_files_it_cannot_look_at_before_it_finds_no_log() {
    if !permissions_apply() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let file = write(tmp.path(), NEW, &[event(1, "info", "one")]);
    mode(tmp.path(), 0o400);
    let out = run(&[path_str(tmp.path())]);
    mode(tmp.path(), 0o700);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let skip = skip_of(&file, "Permission denied (os error 13)");
    assert!(err.starts_with(&skip), "{err}");
    assert_eq!(err.lines().count(), 2, "{err}");
    assert!(
        err.lines()
            .nth(1)
            .unwrap()
            .starts_with("troupekit: no log in ")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn logs_skips_a_log_whose_metadata_is_denied_and_reads_the_other() {
    if !permissions_apply() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let kept = write(tmp.path(), OLD, &[event(1, "info", "kept")]);
    let denied = write(tmp.path(), NEW, &[event(1, "info", "denied")]);
    let acl = Command::new("chmod")
        .args(["+a", "everyone deny readattr"])
        .arg(&denied)
        .status();
    assert!(acl.unwrap().success());
    let out = run(&[path_str(tmp.path())]);
    assert!(out_of(&out).ends_with("tools kept\n"));
    let wanted = skip_of(&denied, "Permission denied (os error 13)") + &reading(&kept);
    assert_eq!(text(&out.stderr), wanted);
}
