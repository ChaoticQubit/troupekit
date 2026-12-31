use crate::common::*;
use std::path::PathBuf;
use troupekit::KitError;

fn bend_file(dir: &tempfile::TempDir, name: &str, bytes: usize) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, "x".repeat(bytes)).unwrap();
    path
}

async fn config_error(agent: troupekit::Agent) -> String {
    match agent.build().await {
        Err(e @ KitError::Config { .. }) => e.to_string(),
        Err(other) => panic!("expected Config, got {other}"),
        Ok(_) => panic!("expected Config, got a built agent"),
    }
}

#[tokio::test]
async fn auto_laws_defaults_to_true() {
    assert!(greeter().build().await.unwrap().laws().auto());
    let off = greeter().auto_laws(false).build().await.unwrap();
    assert!(!off.laws().auto());
}

#[tokio::test]
async fn laws_path_must_be_bend_file_that_exists() {
    let dir = tempfile::tempdir().unwrap();
    let txt = bend_file(&dir, "laws.txt", 4);
    let text = config_error(greeter().laws(&txt)).await;
    assert!(text.contains("must be a .bend file"), "{text}");
    let missing = dir.path().join("absent.bend");
    let text = config_error(greeter().laws(&missing)).await;
    assert!(text.contains("does not exist"), "{text}");
    let folder = dir.path().join("dir.bend");
    std::fs::create_dir(&folder).unwrap();
    let text = config_error(greeter().laws(&folder)).await;
    assert!(text.contains("is not a regular file"), "{text}");
    let text = config_error(greeter().laws("")).await;
    assert!(text.contains("is empty"), "{text}");
}

#[tokio::test]
async fn laws_path_with_dotdot_is_refused() {
    let text = config_error(greeter().laws("rules/../../etc/x.bend")).await;
    assert!(text.starts_with("agent `greeter`: "), "{text}");
    assert!(text.contains("must not contain `..`"), "{text}");
}

#[tokio::test]
async fn laws_file_over_1_mib_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let big = bend_file(&dir, "big.bend", 1024 * 1024 + 1);
    let text = config_error(greeter().laws(&big)).await;
    assert!(text.contains("over 1 MiB"), "{text}");
    let exact = bend_file(&dir, "exact.bend", 1024 * 1024);
    assert!(greeter().laws(&exact).build().await.is_ok());
    let binary = dir.path().join("bin.bend");
    std::fs::write(&binary, [0xff, 0xfe]).unwrap();
    let text = config_error(greeter().laws(&binary)).await;
    assert!(text.contains("not valid UTF-8"), "{text}");
}

#[tokio::test]
async fn inline_law_blank_or_with_nul_is_refused() {
    let text = config_error(greeter().law("  ")).await;
    assert!(text.contains("inline law 1 is blank"), "{text}");
    let text = config_error(greeter().law("ok").law("a\0b")).await;
    assert!(text.contains("inline law 2 contains a NUL byte"), "{text}");
    let text = config_error(greeter().law("x".repeat(64 * 1024 + 1))).await;
    assert!(text.contains("inline law 1 is over 64 KiB"), "{text}");
}

#[tokio::test]
async fn more_than_64_laws_is_refused() {
    let mut agent = greeter();
    for i in 0..65 {
        agent = agent.law(format!("law {i}"));
    }
    let text = config_error(agent).await;
    assert!(text.contains("at most 64 laws, got 65"), "{text}");
}

#[tokio::test]
async fn laws_are_stored_and_run_ignores_them() {
    let dir = tempfile::tempdir().unwrap();
    let file = bend_file(&dir, "rules.bend", 10);
    let built = greeter()
        .laws(&file)
        .law("def main = 1")
        .build()
        .await
        .unwrap();
    assert_eq!(built.laws().paths(), std::slice::from_ref(&file));
    assert_eq!(built.laws().inline(), ["def main = 1".to_string()]);
    assert_eq!(built.run("x").await.unwrap(), "Hello! You said: x");
}

const LOG_CHILD: &str = "TROUPEKIT_TEST_LOG_CHILD";
const PLANTED_DIR: &str = "planted-sk-planted-0000";

/// Builds an agent whose law file is under `dir`, with the log at info, and
/// writes the trace to `dir`.
async fn build_with_a_law_file(dir: &std::path::Path) {
    use troupekit_trace::{LogLevel, MemorySink, Tracer};
    let sink = std::sync::Arc::new(MemorySink::default());
    let tracer = Tracer::builder()
        .log(LogLevel::Info)
        .sink(sink.clone())
        .build()
        .unwrap();
    let laws = dir.join(PLANTED_DIR).join("rules.bend");
    std::fs::create_dir(dir.join(PLANTED_DIR)).unwrap();
    std::fs::write(&laws, "def main = 1").unwrap();
    tracer
        .in_scope(greeter().laws(&laws).build())
        .await
        .unwrap();
    drop(tracer);
    std::fs::write(dir.join("trace"), sink.lines().join("\n")).unwrap();
}

#[tokio::test]
async fn a_law_file_path_stays_out_of_the_log_and_the_trace() {
    if let Some(dir) = std::env::var_os(LOG_CHILD).map(PathBuf::from) {
        return build_with_a_law_file(&dir).await;
    }
    let dir = tempfile::tempdir().unwrap();
    let name = "laws::a_law_file_path_stays_out_of_the_log_and_the_trace";
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(LOG_CHILD, dir.path())
        .env("TROUPEKIT_LOG_DIR", dir.path().join("logs"))
        .env_remove("TROUPEKIT_LOG")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}"
    );
    let log: String = std::fs::read_dir(dir.path().join("logs"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
    for out in [log, trace] {
        assert!(out.contains("law.load"), "{out}");
        assert!(!out.contains(PLANTED_DIR), "{out}");
    }
}
