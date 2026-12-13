#![cfg(feature = "sqlite")]

use std::sync::{Arc, Mutex};
use troupekit_core::clock::FixedClock;
use troupekit_core::store::UsageLedger;
use troupekit_ffi_core::{
    AgentBuilder, ErrorCode, HostError, HostModel, HostModelCaps, HostReply, HostRequest, TokenSink,
};
use troupekit_store_sqlite::SqliteStore;

const PRICE_MICROS_PER_MTOK: u64 = 1_000_000;
const INPUT_TOKENS: u64 = 1_000;
const MAX_TOKENS: u32 = 10;

struct Fixed;

impl HostModel for Fixed {
    fn id(&self) -> String {
        "host/fixed".into()
    }

    fn capabilities(&self) -> HostModelCaps {
        HostModelCaps::default()
    }

    fn generate(
        &self,
        _request: HostRequest,
        _sink: Arc<TokenSink>,
    ) -> Result<HostReply, HostError> {
        let mut reply = HostReply::default();
        reply.text = "ok".into();
        reply.input_tokens = INPUT_TOKENS;
        reply.output_tokens = 0;
        Ok(reply)
    }
}

fn agent(db: &str, key: &str, cap: u64) -> Arc<AgentBuilder> {
    AgentBuilder::new("spender".into())
        .instructions("Answer.".into())
        .max_tokens(MAX_TOKENS)
        .host_model_priced(
            Arc::new(Fixed),
            PRICE_MICROS_PER_MTOK,
            PRICE_MICROS_PER_MTOK,
        )
        .spend_ledger(db.into(), key.into(), cap, None)
}

fn db_path(dir: &tempfile::TempDir) -> String {
    dir.path().join("spend.db").to_string_lossy().into_owned()
}

#[tokio::test]
async fn two_agents_on_one_ledger_stop_at_the_period_cap() {
    let dir = tempfile::tempdir().unwrap();
    let db = db_path(&dir);
    let cap = 5_500;
    let first = agent(&db, "period-1", cap).build().await.unwrap();
    let second = agent(&db, "period-1", cap).build().await.unwrap();
    let mut recorded = 0;
    let mut refused = None;
    for turn in 0..20 {
        let handle = if turn % 2 == 0 { &first } else { &second };
        match handle.run_outcome("hi".into()).await {
            Ok(result) => recorded += result.usage.cost_usd_micros,
            Err(err) => {
                refused = Some(err);
                break;
            }
        }
    }
    let err = refused.expect("the period cap refuses a later run");
    assert_eq!(err.code, ErrorCode::Paused, "{err}");
    assert!(err.message.contains("scope"), "{err}");
    assert!(recorded > 0, "some runs fit under the cap");
    assert!(recorded <= cap, "recorded {recorded} over the cap {cap}");
    let again = first.run_outcome("hi".into()).await.unwrap_err();
    assert_eq!(again.code, ErrorCode::Paused, "{again}");
    let other = agent(&db, "period-1", cap).build().await.unwrap();
    let late = other.run_outcome("hi".into()).await.unwrap_err();
    assert_eq!(late.code, ErrorCode::Paused, "{late}");
}

#[tokio::test]
async fn a_new_key_starts_a_fresh_period() {
    let dir = tempfile::tempdir().unwrap();
    let db = db_path(&dir);
    let cap = 5_500;
    let used = agent(&db, "day-1", cap).build().await.unwrap();
    used.run_outcome("hi".into()).await.unwrap();
    let mut refused = None;
    for _ in 0..20 {
        if let Err(err) = used.run_outcome("hi".into()).await {
            refused = Some(err);
            break;
        }
    }
    assert_eq!(refused.expect("day-1 fills up").code, ErrorCode::Paused);
    let next = agent(&db, "day-2", cap).build().await.unwrap();
    next.run_outcome("hi".into()).await.unwrap();
}

#[tokio::test]
async fn persona_run_cap_still_stops_a_run_under_a_large_period_cap() {
    let dir = tempfile::tempdir().unwrap();
    let db = db_path(&dir);
    let persona = "name = \"spender\"\ndisplay_name = \"Spender\"\nrole = \"Answers.\"\ngoal = \"Answer.\"\ninstructions = \"Answer.\"\nmodel = \"host/fixed\"\nbudget = { run_usd = 0.0000001 }\n";
    let capped = AgentBuilder::from_toml(persona.into())
        .max_tokens(MAX_TOKENS)
        .host_model_priced(
            Arc::new(Fixed),
            PRICE_MICROS_PER_MTOK,
            PRICE_MICROS_PER_MTOK,
        )
        .spend_ledger(db.clone(), "period-big".into(), 1_000_000_000, None)
        .build()
        .await
        .unwrap();
    let err = capped.run_outcome("hi".into()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Paused, "{err}");
    assert!(err.message.contains("run"), "{err}");
    assert!(!err.message.contains("scope"), "{err}");
    let free = agent(&db, "period-big", 1_000_000_000)
        .build()
        .await
        .unwrap();
    free.run_outcome("hi".into()).await.unwrap();
}

#[tokio::test]
async fn bad_spend_ledger_input_is_refused_at_build() {
    let dir = tempfile::tempdir().unwrap();
    let db = db_path(&dir);
    for (path, key, cap, what) in [
        (db.as_str(), "k", 0, "max_usd_micros"),
        (db.as_str(), "", 5, "key"),
        ("", "k", 5, "path"),
    ] {
        let err = agent(path, key, cap).build().await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument, "{what}: {err}");
        assert!(err.message.contains(what), "{err}");
    }
}

const HOUR_MS: i64 = 3_600_000;

struct Probe {
    db: String,
    key: String,
    seen: Arc<Mutex<Option<u64>>>,
}

impl HostModel for Probe {
    fn id(&self) -> String {
        "host/fixed".into()
    }

    fn capabilities(&self) -> HostModelCaps {
        HostModelCaps::default()
    }

    fn generate(
        &self,
        _request: HostRequest,
        _sink: Arc<TokenSink>,
    ) -> Result<HostReply, HostError> {
        let (db, key) = (self.db.clone(), self.key.clone());
        let later = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            + HOUR_MS
            + 60_000;
        let held = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let store = SqliteStore::builder(db)
                    .clock(Arc::new(FixedClock::new(later)))
                    .open()
                    .await
                    .unwrap();
                store.held(&key).await.unwrap()
            })
        })
        .join()
        .unwrap();
        *self.seen.lock().unwrap() = Some(held);
        let mut reply = HostReply::default();
        reply.text = "ok".into();
        reply.input_tokens = INPUT_TOKENS;
        Ok(reply)
    }
}

async fn held_an_hour_into_a_call(hold_ms: Option<u64>) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let db = db_path(&dir);
    let seen = Arc::new(Mutex::new(None));
    let probe = Probe {
        db: db.clone(),
        key: "period-hold".into(),
        seen: seen.clone(),
    };
    let built = AgentBuilder::new("spender".into())
        .instructions("Answer.".into())
        .max_tokens(MAX_TOKENS)
        .host_model_priced(
            Arc::new(probe),
            PRICE_MICROS_PER_MTOK,
            PRICE_MICROS_PER_MTOK,
        )
        .spend_ledger(db, "period-hold".into(), 1_000_000, hold_ms)
        .build()
        .await
        .unwrap();
    built.run_outcome("hi".into()).await.unwrap();
    seen.lock().unwrap().expect("the model call ran")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_set_to_two_hours_still_counts_after_one() {
    let held = held_an_hour_into_a_call(Some(2 * HOUR_MS as u64)).await;
    assert!(held > 0, "the hold expired inside its two hours");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_default_hold_lasts_one_hour() {
    assert_eq!(held_an_hour_into_a_call(None).await, 0);
}

#[tokio::test]
async fn a_zero_hold_is_refused_at_build() {
    let dir = tempfile::tempdir().unwrap();
    let err = agent(&db_path(&dir), "k", 5)
        .spend_ledger(db_path(&dir), "k".into(), 5, Some(0))
        .build()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument, "{err}");
    assert!(err.message.contains("hold_ms"), "{err}");
}

#[tokio::test]
async fn a_hold_above_i64_max_is_refused_at_build() {
    let dir = tempfile::tempdir().unwrap();
    let err = agent(&db_path(&dir), "k", 5)
        .spend_ledger(db_path(&dir), "k".into(), 5, Some(u64::MAX))
        .build()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument, "{err}");
    assert!(err.message.contains("hold_ms"), "{err}");
}
