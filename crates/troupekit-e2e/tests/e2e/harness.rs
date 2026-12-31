use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use troupekit::agent::{Limits, PeriodLimit, UsageLedger};
use troupekit::{Agent, SqliteStore, SqliteStoreBuilder};

pub const REQUIRE: &str = "E2E_REQUIRE";
pub const SPEND_DB: &str = "E2E_SPEND_DB";
pub const RUN_KEY: &str = "E2E_RUN_KEY";
pub const ROLE: &str = "E2E_ROLE";
pub const RUN_CAP_USD_MICROS: u64 = 5_000_000;
pub const AGENT_RUN_CAP_USD_MICROS: u64 = 200_000;
pub const MAX_TOKENS: u32 = 400;
pub const MAX_TURNS: u32 = 4;
pub const E2E_JOB_TIMEOUT_MINUTES: u64 = 120;
pub const SPEND_HOLD_MS: u64 = E2E_JOB_TIMEOUT_MINUTES * 60_000;

/// One online provider row: the cheapest catalog model of the vendor and
/// the environment variable that holds its key. `need` is the name the
/// CI job lists in `E2E_REQUIRE` to turn a missing key into a failure.
#[derive(Debug, Clone, Copy)]
pub struct Online {
    pub need: &'static str,
    pub model: &'static str,
    pub key_env: &'static str,
}

pub const ANTHROPIC: Online = Online {
    need: "anthropic",
    model: "anthropic/claude-haiku-5-5",
    key_env: "ANTHROPIC_API_KEY",
};
pub const OPENAI: Online = Online {
    need: "openai",
    model: "openai/gpt-6-luna",
    key_env: "OPENAI_API_KEY",
};
pub const OPENAI_RESPONSES: Online = Online {
    need: "openai",
    model: "openai/gpt-6.2-sol",
    key_env: "OPENAI_API_KEY",
};
pub const GEMINI: Online = Online {
    need: "gemini",
    model: "google/gemini-3.5-flash-lite",
    key_env: "GEMINI_API_KEY",
};

/// Reports whether `need` is listed in `E2E_REQUIRE` (comma separated).
/// Input: a need name such as `anthropic` or `gguf`.
/// Output: true when a missing resource must fail the test.
fn required(need: &str) -> bool {
    std::env::var(REQUIRE)
        .unwrap_or_default()
        .split(',')
        .any(|n| n.trim() == need)
}

/// Decides whether a row that needs `need` runs. `present` is whether
/// the resource exists. Missing and required panics with `fix`; missing
/// and optional prints one SKIP line and returns false.
pub fn ready(need: &str, present: bool, fix: &str) -> bool {
    if present {
        return true;
    }
    assert!(
        !required(need),
        "{need} is required by {REQUIRE} but missing: {fix}"
    );
    eprintln!("SKIP {need}: {fix}");
    false
}

impl Online {
    /// Reports whether this provider's key is set, or skips the row.
    /// Panics when the key is missing and the provider is required.
    /// Output: true when the row should run.
    pub fn ready(&self) -> bool {
        let set = std::env::var(self.key_env).is_ok_and(|v| !v.trim().is_empty());
        ready(
            self.need,
            set,
            &format!("set {} to run this row", self.key_env),
        )
    }

    /// Points `agent` at this provider's model and key variable and puts
    /// the suite's spend limits on it. Input: the agent and the spend.
    /// Output: the agent, ready to build.
    pub fn agent(&self, agent: Agent, spend: &Spend) -> Agent {
        spend.cap(agent.model(self.model).api_key_env(self.key_env))
    }

    /// Points `agent` at this provider for use as a graph node: model, key
    /// variable and the token and turn bounds, but no ledger or limits,
    /// since a graph refuses those on its nodes and carries them itself.
    /// Input: the agent. Output: the node agent.
    pub fn node(&self, agent: Agent) -> Agent {
        agent
            .model(self.model)
            .api_key_env(self.key_env)
            .max_tokens(MAX_TOKENS)
            .max_turns(MAX_TURNS)
    }
}

/// Returns the builder of the suite ledger at `path`, with spend holds
/// that last the whole e2e job, so a model call in flight keeps its room.
pub fn spend_store(path: &std::path::Path) -> SqliteStoreBuilder {
    SqliteStore::builder(path).hold_ms(SPEND_HOLD_MS)
}

/// Returns the ledger path `E2E_SPEND_DB` names.
///
/// # Errors
///
/// The path is relative or padded, so it may name a second ledger.
fn spend_path(raw: OsString) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    let text = path.to_string_lossy();
    if !path.is_absolute() || text != text.trim() {
        return Err(format!(
            "{SPEND_DB} must be an absolute path with no surrounding whitespace, got {}",
            path.display()
        ));
    }
    Ok(path)
}

/// Returns the period key `E2E_RUN_KEY` names.
///
/// # Errors
///
/// The key is not UTF-8 or is padded, so it may name a second period.
fn run_key(raw: OsString) -> Result<String, String> {
    let key = raw
        .into_string()
        .map_err(|_| format!("{RUN_KEY} is not valid UTF-8"))?;
    if key != key.trim() {
        return Err(format!(
            "{RUN_KEY} must not start or end with whitespace, got {key:?}"
        ));
    }
    Ok(key)
}

#[test]
fn a_padded_or_relative_spend_path_is_refused() {
    let file = std::env::temp_dir().join("spend.db").display().to_string();
    assert_eq!(spend_path(file.clone().into()), Ok(PathBuf::from(&file)));
    for bad in [
        format!("{file} "),
        format!("{file}\n"),
        format!(" {file}"),
        "spend.db".to_string(),
    ] {
        assert!(spend_path(bad.clone().into()).is_err(), "{bad:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_padded_spend_path_that_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStringExt;
    let raw = OsString::from_vec(b"/tmp/x\xff.db ".to_vec());
    assert!(spend_path(raw).is_err());
}

#[test]
fn a_padded_run_key_is_refused() {
    assert_eq!(run_key("1-1".into()), Ok("1-1".to_string()));
    for bad in ["1-1 ", "1-1\n", " 1-1"] {
        assert!(run_key(bad.into()).is_err(), "{bad:?}");
    }
}

/// The run-wide spend cap, enforced by the framework itself: one SQLite
/// usage ledger file shared by every test and child process of a CI run,
/// and a scope limit of 5 USD on that run's key plus 0.20 USD per agent
/// run. Every test in this process gets the same ledger value, so the
/// framework's admission reservations hold across concurrent rows.
#[derive(Clone)]
pub struct Spend {
    pub ledger: Arc<dyn UsageLedger>,
    pub limits: Limits,
    pub key: String,
}

impl Spend {
    /// Returns the suite ledger at `E2E_SPEND_DB` (default: one file in
    /// the temp dir) under `E2E_RUN_KEY` (default: this process id),
    /// opened once per process and shared by every caller.
    /// Output: the ledger and the limits every online agent carries.
    pub async fn open() -> Spend {
        static SPEND: tokio::sync::OnceCell<Spend> = tokio::sync::OnceCell::const_new();
        SPEND.get_or_init(Spend::open_once).await.clone()
    }

    /// Opens the suite ledger and builds the limits. Output: the spend.
    async fn open_once() -> Spend {
        let path = match std::env::var_os(SPEND_DB) {
            Some(raw) => spend_path(raw).unwrap_or_else(|why| panic!("{why}")),
            None => std::env::temp_dir().join("troupekit-e2e-spend.db"),
        };
        let key = match std::env::var_os(RUN_KEY) {
            Some(raw) => run_key(raw).unwrap_or_else(|why| panic!("{why}")),
            None => format!("local-{}", std::process::id()),
        };
        let store = spend_store(&path)
            .open()
            .await
            .expect("open the spend ledger");
        let limits = Limits {
            run: Some(AGENT_RUN_CAP_USD_MICROS),
            scope: Some(PeriodLimit {
                key: key.clone(),
                max_usd_micros: RUN_CAP_USD_MICROS,
            }),
            ..Limits::default()
        };
        Spend {
            ledger: Arc::new(store),
            limits,
            key,
        }
    }

    /// Puts the ledger, the limits and small token and turn bounds on
    /// `agent`, so no row can spend past the run cap.
    /// Output: the capped agent.
    pub fn cap(&self, agent: Agent) -> Agent {
        agent
            .ledger(self.ledger.clone())
            .limits(self.limits.clone())
            .max_tokens(MAX_TOKENS)
            .max_turns(MAX_TURNS)
            .retries(2)
    }
}

/// Builds a command that runs one ignored worker test of this binary in
/// a child process with role `role`. The child inherits the spend ledger
/// and run key so its calls count toward the same cap.
pub fn child(test: &str, role: &str, spend: &Spend) -> Command {
    let mut cmd = Command::new(std::env::current_exe().expect("own path"));
    cmd.args([
        "--ignored",
        "--exact",
        test,
        "--test-threads=1",
        "--nocapture",
    ])
    .env(ROLE, role)
    .env(RUN_KEY, &spend.key);
    cmd
}

/// Reports whether this process was started as worker `role`.
/// Worker tests return at once when it is false.
/// Output: true inside the matching child.
pub fn is_role(role: &str) -> bool {
    std::env::var(ROLE).as_deref() == Ok(role)
}

/// Returns a value unique to this process and moment, so a model can
/// only produce it by calling the tool that returns it.
/// Output: a short alphanumeric string.
pub fn nonce(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .subsec_nanos();
    format!("{tag}{}x{nanos}", std::process::id())
}

pub const RESULTS: &str = "E2E_RESULTS";

/// Whether a row talks to a cloud provider or runs on the device.
/// Written to the results file as `online` or `offline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Online,
    Offline,
}

/// One matrix row being proven. Created at the top of a test with
/// `row!`, it appends one JSON line to `E2E_RESULTS` when dropped:
/// pass, fail when the test panicked, or skip when `skip` was called.
pub struct Row {
    id: &'static str,
    test: &'static str,
    file: &'static str,
    line: u32,
    mode: Mode,
    start: std::time::Instant,
    cost: std::sync::atomic::AtomicU64,
    measured: std::sync::atomic::AtomicBool,
    skipped: std::sync::atomic::AtomicBool,
}

impl Row {
    /// Starts row `id` for `test` declared at `file:line`.
    /// Input: a stable feature id from the matrix and the row's mode.
    /// Output: the row; it records itself when dropped.
    pub fn new(
        id: &'static str,
        test: &'static str,
        file: &'static str,
        line: u32,
        mode: Mode,
    ) -> Row {
        assert!(
            !id.is_empty() && id.len() <= 64,
            "feature id must be 1 to 64 bytes"
        );
        Row {
            id,
            test,
            file,
            line,
            mode,
            start: std::time::Instant::now(),
            cost: std::sync::atomic::AtomicU64::new(0),
            measured: std::sync::atomic::AtomicBool::new(false),
            skipped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Marks the row skipped, for a missing key or model file.
    /// The test returns right after.
    /// Output: none.
    pub fn skip(&self) {
        self.skipped
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Adds `usd_micros` of model spend to this row's cost. A row that
    /// never calls it reports its cost as null: not measured, not zero.
    /// Input: the cost a run reported in its usage.
    pub fn spent(&self, usd_micros: u64) {
        self.measured
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.cost
            .fetch_add(usd_micros, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for Row {
    fn drop(&mut self) {
        let Some(path) = std::env::var_os(RESULTS) else {
            return;
        };
        let status = if std::thread::panicking() {
            "fail"
        } else if self.skipped.load(std::sync::atomic::Ordering::SeqCst) {
            "skip"
        } else {
            "pass"
        };
        let line = serde_json::json!({
            "feature": self.id,
            "test": self.test,
            "source": format!("{}:{}", self.file, self.line),
            "mode": match self.mode { Mode::Online => "online", Mode::Offline => "offline" },
            "status": status,
            "duration_ms": u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX),
            "cost_usd_micros": self
                .measured
                .load(std::sync::atomic::Ordering::SeqCst)
                .then(|| self.cost.load(std::sync::atomic::Ordering::SeqCst)),
        });
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open the results file");
        file.write_all(format!("{line}\n").as_bytes())
            .expect("append a result line");
    }
}

/// Starts a results row at the caller's file and line.
/// Input: the feature id, the test name and `Mode`.
/// Output: a `Row` guard that records the outcome when dropped.
#[macro_export]
macro_rules! row {
    ($id:expr_2021, $test:expr_2021, $mode:expr_2021) => {
        $crate::harness::Row::new($id, $test, file!(), line!(), $mode)
    };
}

pub fn http_statuses(sink: &troupekit::trace::MemorySink) -> Vec<u16> {
    sink.lines()
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["t"] == "end")
        .filter_map(|record| u16::try_from(record["fields"]["status"].as_u64()?).ok())
        .filter(|status| (100..=599).contains(status))
        .collect()
}

/// Returns what each local model call saw and said, from a sink a run
/// traced to with content on: every `model.call` start's `messages` and
/// every matching end's `reply`, in order. Input: the sink. Output: one
/// string per field, for a failure message.
/// Output tokens every on-device row allows: room for a Qwen3 think
/// block to close before the answer, which a smaller cap cuts off.
#[cfg(feature = "local")]
pub const LOCAL_MAX_TOKENS: u32 = 1024;

/// The sampling seed every on-device row uses.
#[cfg(feature = "local")]
pub const LOCAL_SEED: u32 = 0x4532_4531;

/// The on-device settings every local row runs with: greedy sampling
/// (temperature 0) and a fixed seed, so a row gets the same reply on
/// every run. Output: the settings.
#[cfg(feature = "local")]
pub fn greedy() -> troupekit::local::LocalChatSettings {
    troupekit::local::LocalChatSettings::default()
        .with_default_temperature(0.0)
        .with_seed(LOCAL_SEED)
}

#[cfg(feature = "local")]
pub fn model_turns(sink: &troupekit::trace::MemorySink) -> Vec<String> {
    let records: Vec<serde_json::Value> = sink
        .lines()
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let mut calls = Vec::new();
    let mut out = Vec::new();
    for r in &records {
        let key = (r["trace"].clone(), r["span"].clone());
        if r["t"] == "start" && r["name"] == "model.call" {
            out.push(format!("messages: {}", r["fields"]["messages"]));
            calls.push(key);
        } else if r["t"] == "end" && calls.contains(&key) {
            out.push(format!("reply: {}", r["fields"]["reply"]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use troupekit::core::clock::FixedClock;
    use troupekit::core::store::Hold;

    #[tokio::test]
    async fn an_unreleased_hold_keeps_its_room_for_the_whole_job() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FixedClock::new(1_000));
        let store = spend_store(&dir.path().join("spend.db"))
            .clock(clock.clone())
            .open()
            .await
            .unwrap();
        let caps = [("scope", 100)];
        assert!(matches!(
            store.hold(&caps, 100).await.unwrap(),
            Hold::Held(_)
        ));
        clock.advance(3_600_000 + 1);
        assert_eq!(
            store.hold(&caps, 1).await.unwrap(),
            Hold::Crossed(0),
            "a hold expired inside the job and its room was admitted again"
        );
        clock.advance(i64::try_from(SPEND_HOLD_MS).unwrap() - 3_600_000 - 2);
        assert_eq!(store.hold(&caps, 1).await.unwrap(), Hold::Crossed(0));
    }

    #[test]
    fn the_hold_covers_the_e2e_job_timeout() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.github/workflows/e2e.yml");
        let text = std::fs::read_to_string(path).unwrap();
        let job = text
            .split("\n  e2e:\n")
            .nth(1)
            .expect("the e2e job")
            .split("\n    steps:")
            .next()
            .unwrap();
        let minutes: u64 = job
            .lines()
            .find_map(|l| l.trim().strip_prefix("timeout-minutes:"))
            .expect("the e2e job timeout")
            .trim()
            .parse()
            .unwrap();
        assert!(
            SPEND_HOLD_MS >= minutes * 60_000,
            "the spend hold is shorter than the e2e job timeout of {minutes} minutes"
        );
    }
}
