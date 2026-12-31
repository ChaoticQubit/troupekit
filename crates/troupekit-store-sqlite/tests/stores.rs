use serde_json::json;
use std::path::PathBuf;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::*;
use troupekit_store_sqlite::{SqliteStore, SqliteStoreBuilder};

struct Temp {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn temp() -> Temp {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    Temp { _dir: dir, path }
}

impl Temp {
    async fn open(&self) -> SqliteStore {
        SqliteStore::open(&self.path).await.unwrap()
    }

    async fn with(&self, f: impl FnOnce(SqliteStoreBuilder) -> SqliteStoreBuilder) -> SqliteStore {
        f(SqliteStore::builder(&self.path)).open().await.unwrap()
    }
}

fn cp(run_id: RunId, step: u64) -> Checkpoint {
    Checkpoint {
        run_id,
        step,
        state: json!({ "step": step }),
    }
}

async fn save_steps(s: &SqliteStore, run: RunId, steps: std::ops::RangeInclusive<u64>) {
    for step in steps {
        s.save(cp(run, step)).await.unwrap();
    }
}

#[tokio::test]
async fn checkpoints_must_advance_by_one() {
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    s.save(Checkpoint {
        run_id: run,
        step: 0,
        state: json!({"a":1}),
    })
    .await
    .unwrap();
    s.save(Checkpoint {
        run_id: run,
        step: 1,
        state: json!({"a":2}),
    })
    .await
    .unwrap();
    let err = s
        .save(Checkpoint {
            run_id: run,
            step: 1,
            state: json!({}),
        })
        .await
        .unwrap_err();
    assert_eq!(
        err,
        CoreError::Conflict {
            expected: 2,
            actual: 1
        }
    );
    assert_eq!(s.latest(run).await.unwrap().unwrap().state, json!({"a":2}));
    assert!(s.latest(RunId::new()).await.unwrap().is_none());
    let err = s.save(cp(RunId::new(), 3)).await.unwrap_err();
    assert_eq!(
        err,
        CoreError::Conflict {
            expected: 0,
            actual: 3
        }
    );
}

#[tokio::test]
async fn checkpoint_survives_reopen() {
    let t = temp();
    let run = RunId::new();
    save_steps(&t.open().await, run, 0..=2).await;
    assert_eq!(t.open().await.latest(run).await.unwrap(), Some(cp(run, 2)));
}

#[tokio::test]
async fn latest_of_unknown_run_is_none() {
    let t = temp();
    assert_eq!(t.open().await.latest(RunId::new()).await.unwrap(), None);
}

#[tokio::test]
async fn history_lists_every_step_in_order() {
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    let other = RunId::new();
    save_steps(&s, run, 0..=4).await;
    save_steps(&s, other, 0..=1).await;
    let expected: Vec<Checkpoint> = (0..=4).map(|n| cp(run, n)).collect();
    assert_eq!(s.history(run).await.unwrap(), expected);
    assert!(s.history(RunId::new()).await.unwrap().is_empty());
}

#[tokio::test]
async fn prune_keeps_the_last_n_steps() {
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    save_steps(&s, run, 0..=5).await;
    assert_eq!(s.prune(run, 2).await.unwrap(), 4);
    assert_eq!(s.history(run).await.unwrap(), vec![cp(run, 4), cp(run, 5)]);
    assert_eq!(s.prune(run, 10).await.unwrap(), 0);
    assert_eq!(s.prune(RunId::new(), 1).await.unwrap(), 0);
}

#[tokio::test]
async fn save_after_prune_takes_the_next_step() {
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    save_steps(&s, run, 0..=5).await;
    s.prune(run, 1).await.unwrap();
    s.save(cp(run, 6)).await.unwrap();
    let err = s.save(cp(run, 0)).await.unwrap_err();
    assert_eq!(
        err,
        CoreError::Conflict {
            expected: 7,
            actual: 0
        }
    );
}

#[tokio::test]
async fn prune_rejects_keep_last_zero() {
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    save_steps(&s, run, 0..=2).await;
    assert!(matches!(s.prune(run, 0).await, Err(CoreError::Store(_))));
    assert_eq!(s.history(run).await.unwrap().len(), 3);
}

#[tokio::test]
async fn step_beyond_i64_is_rejected() {
    let t = temp();
    let s = t.open().await;
    let err = s.save(cp(RunId::new(), u64::MAX)).await.unwrap_err();
    assert!(matches!(err, CoreError::Store(_)), "{err:?}");
}

#[tokio::test]
async fn state_above_the_setting_is_rejected() {
    let t = temp();
    let s = t.with(|b| b.max_state_bytes(16)).await;
    let run = RunId::new();
    let big = Checkpoint {
        run_id: run,
        step: 0,
        state: json!("this text is longer than 16"),
    };
    let err = s.save(big).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::TooLarge(m) if m.contains("max_state_bytes")),
        "{err:?}"
    );
    assert!(s.latest(run).await.unwrap().is_none());
    s.save(Checkpoint {
        run_id: run,
        step: 0,
        state: json!("short"),
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn history_above_the_setting_is_rejected() {
    let t = temp();
    let s = t.with(|b| b.max_history_steps(2)).await;
    let run = RunId::new();
    save_steps(&s, run, 0..=2).await;
    let err = s.history(run).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::TooLarge(m) if m.contains("max_history_steps")),
        "{err:?}"
    );
    s.prune(run, 2).await.unwrap();
    assert_eq!(s.history(run).await.unwrap().len(), 2);
}

#[tokio::test]
async fn history_above_the_byte_setting_is_rejected() {
    let t = temp();
    let one = serde_json::to_vec(&cp(RunId::new(), 0).state)
        .unwrap()
        .len() as u64;
    let s = t.with(|b| b.max_history_bytes(2 * one + 1)).await;
    let run = RunId::new();
    save_steps(&s, run, 0..=2).await;
    let err = s.history(run).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::Store(m) if m.contains("max_history_bytes")),
        "{err:?}"
    );
    s.prune(run, 2).await.unwrap();
    assert_eq!(s.history(run).await.unwrap().len(), 2);
}

#[tokio::test]
async fn at_reads_one_step_past_the_history_cap() {
    let t = temp();
    let s = t.with(|b| b.max_history_steps(2)).await;
    let run = RunId::new();
    save_steps(&s, run, 0..=3).await;
    assert!(
        s.history(run).await.is_err(),
        "the history is above the cap"
    );
    let one = s.at(run, 1).await.unwrap().expect("step 1 is kept");
    assert_eq!(one.step, 1);
    assert_eq!(one.run_id, run);
    assert!(s.at(run, 9).await.unwrap().is_none());
    assert!(s.at(RunId::new(), 0).await.unwrap().is_none());
}

use std::sync::Arc;
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};

#[tokio::test]
async fn second_concurrent_writer_conflicts() {
    let t = temp();
    let m = Arc::new(t.open().await);
    assert_eq!(
        m.append("g1", 0, vec![Message::text(Role::User, "a")])
            .await
            .unwrap(),
        1
    );
    let (a, b) = tokio::join!(
        m.append("g1", 1, vec![Message::text(Role::User, "b")]),
        m.append("g1", 1, vec![Message::text(Role::User, "c")]),
    );
    assert!(a.is_ok() != b.is_ok());
    let err = a.err().or(b.err()).unwrap();
    assert_eq!(
        err,
        CoreError::Conflict {
            expected: 1,
            actual: 2
        }
    );
    assert_eq!(m.read("g1").await.unwrap().len(), 2);
}

#[tokio::test]
async fn conflicting_append_writes_nothing() {
    let t = temp();
    let m = t.open().await;
    m.append("log", 0, vec![Message::text(Role::User, "a")])
        .await
        .unwrap();
    let many = vec![
        Message::text(Role::User, "x"),
        Message::text(Role::User, "y"),
    ];
    let err = m.append("log", 0, many).await.unwrap_err();
    assert_eq!(
        err,
        CoreError::Conflict {
            expected: 0,
            actual: 1
        }
    );
    assert_eq!(
        m.read("log").await.unwrap(),
        vec![Message::text(Role::User, "a")]
    );
}

#[tokio::test]
async fn log_survives_reopen_in_order() {
    let t = temp();
    let texts = ["one", "two", "three", "four"];
    {
        let m = t.open().await;
        m.append("log", 0, vec![Message::text(Role::User, texts[0])])
            .await
            .unwrap();
        let rest = texts[1..]
            .iter()
            .map(|s| Message::text(Role::Assistant, *s))
            .collect();
        assert_eq!(m.append("log", 1, rest).await.unwrap(), 4);
    }
    let read = t.open().await.read("log").await.unwrap();
    assert_eq!(read.len(), 4);
    assert_eq!(read[0], Message::text(Role::User, "one"));
    assert_eq!(read[3], Message::text(Role::Assistant, "four"));
}

#[tokio::test]
async fn unknown_log_reads_empty() {
    let t = temp();
    let m = t.open().await;
    assert!(m.read("nobody").await.unwrap().is_empty());
    assert_eq!(m.append("fresh", 0, Vec::new()).await.unwrap(), 0);
}

#[tokio::test]
async fn append_reads_the_length_from_the_last_index() {
    let t = temp();
    let m = t.open().await;
    m.append("gap", 0, vec![Message::text(Role::User, "a")])
        .await
        .unwrap();
    drop(m);
    {
        let conn = rusqlite::Connection::open(&t.path).unwrap();
        conn.execute(
            "INSERT INTO memory_entry (log, idx, message_json) SELECT log, 4, message_json \
             FROM memory_entry WHERE log = 'gap' AND idx = 0",
            [],
        )
        .unwrap();
    }
    let m = t.open().await;
    let more = vec![Message::text(Role::User, "b")];
    assert_eq!(m.append("gap", 5, more).await.unwrap(), 6);
    let err = m.append("gap", 2, Vec::new()).await.unwrap_err();
    assert!(
        matches!(
            err,
            CoreError::Conflict {
                expected: 2,
                actual: 6
            }
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn every_content_part_round_trips() {
    let t = temp();
    let messages = vec![
        Message {
            role: Role::User,
            parts: vec![
                ContentPart::Text {
                    text: "look".into(),
                },
                ContentPart::Image {
                    media_type: "image/png".into(),
                    source: MediaSource::Base64 {
                        data: "aGk=".into(),
                    },
                },
                ContentPart::Image {
                    media_type: "image/jpeg".into(),
                    source: MediaSource::Url {
                        url: "https://example.com/a.jpg".into(),
                    },
                },
            ],
        },
        Message {
            role: Role::Assistant,
            parts: vec![
                ContentPart::ToolCall {
                    id: "c1".into(),
                    name: "search".into(),
                    arguments: json!({"q": "rust", "n": 3}),
                },
                ContentPart::Hosted {
                    tool: Some("web".into()),
                    block: json!({"raw": [1, 2]}),
                },
            ],
        },
        Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: "c1".into(),
                content: "found".into(),
                is_error: false,
            }],
        },
    ];
    t.open()
        .await
        .append("parts", 0, messages.clone())
        .await
        .unwrap();
    assert_eq!(t.open().await.read("parts").await.unwrap(), messages);
}

#[tokio::test]
async fn blobs_round_trip() {
    let t = temp();
    let b = t.open().await;
    b.put("goals/1/plan.pdf", vec![1, 2, 3]).await.unwrap();
    assert_eq!(b.get("goals/1/plan.pdf").await.unwrap(), vec![1, 2, 3]);
    assert!(matches!(b.get("nope").await, Err(CoreError::NotFound(_))));
}

#[tokio::test]
async fn put_replaces_existing_bytes() {
    let t = temp();
    let b = t.open().await;
    b.put("p", vec![1, 2, 3]).await.unwrap();
    b.put("p", vec![9]).await.unwrap();
    assert_eq!(b.get("p").await.unwrap(), vec![9]);
}

#[tokio::test]
async fn missing_blob_is_not_found() {
    let t = temp();
    let err = t.open().await.get("missing/path").await.unwrap_err();
    assert_eq!(err, CoreError::NotFound("missing/path".into()));
}

#[tokio::test]
async fn empty_blob_round_trips() {
    let t = temp();
    let b = t.open().await;
    b.put("empty", Vec::new()).await.unwrap();
    assert_eq!(b.get("empty").await.unwrap(), Vec::<u8>::new());
}

#[tokio::test]
async fn blob_survives_reopen() {
    let t = temp();
    t.open().await.put("keep", vec![7; 1000]).await.unwrap();
    assert_eq!(t.open().await.get("keep").await.unwrap(), vec![7; 1000]);
}

#[tokio::test]
async fn blob_above_the_setting_is_rejected() {
    let t = temp();
    let b = t.with(|b| b.max_blob_bytes(8)).await;
    b.put("old", vec![1]).await.unwrap();
    let err = b.put("old", vec![0; 9]).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::TooLarge(m) if m.contains("max_blob_bytes")),
        "{err:?}"
    );
    assert_eq!(b.get("old").await.unwrap(), vec![1]);
    b.put("fits", vec![0; 8]).await.unwrap();
}

use troupekit_core::event::Usage;

fn usage_row(path: &std::path::Path, key: &str) -> Option<(i64, i64, i64)> {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(
        "SELECT input_tokens, output_tokens, cost_usd_micros FROM usage_total WHERE ledger_key = ?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .ok()
}

#[tokio::test]
async fn ledger_sums_per_key() {
    let t = temp();
    let ledger = t.open().await;
    let u = Usage {
        input_tokens: 3,
        output_tokens: 4,
        cost_usd_micros: 7,
        ..Default::default()
    };
    for _ in 0..2 {
        ledger.record("goal:1", u).await.unwrap();
        ledger.record("user:1", u).await.unwrap();
    }
    assert_eq!(usage_row(&t.path, "goal:1"), Some((6, 8, 14)));
    assert_eq!(ledger.period_total("user:1").await.unwrap(), 14);
    assert_eq!(usage_row(&t.path, "other"), None);
}

#[tokio::test]
async fn cached_calls_record_their_billed_totals_once_across_reopen() {
    let t = temp();
    let ledger = t.open().await;
    let usage = Usage {
        input_tokens: 1800,
        output_tokens: 284,
        cost_usd_micros: 341,
        cache_read_tokens: 179,
        cache_write_tokens: 573,
        cache_write_1h_tokens: 40,
        local_cache_hits: 1,
    };
    ledger.record("user", usage).await.unwrap();
    ledger.record_once("user", usage, "op").await.unwrap();
    let Hold::Held(id) = ledger.hold(&[("user", 1500)], 500).await.unwrap() else {
        panic!("the hold fits");
    };
    ledger.record_held("user", usage, id).await.unwrap();
    drop(ledger);
    let ledger = t.open().await;
    ledger.record_once("user", usage, "op").await.unwrap();
    ledger.record_held("user", usage, id).await.unwrap();
    assert_eq!(ledger.held("user").await.unwrap(), 0);
    assert_eq!(ledger.period_total("user").await.unwrap(), 1023);
    assert_eq!(usage_row(&t.path, "user"), Some((5400, 852, 1023)));
}

#[tokio::test]
async fn ledger_survives_reopen() {
    let t = temp();
    let u = Usage {
        input_tokens: 1,
        output_tokens: 1,
        cost_usd_micros: 250,
        ..Default::default()
    };
    t.open().await.record("k", u).await.unwrap();
    let ledger = t.open().await;
    ledger.record("k", u).await.unwrap();
    assert_eq!(ledger.period_total("k").await.unwrap(), 500);
}

#[tokio::test]
async fn unknown_key_totals_zero() {
    let t = temp();
    assert_eq!(t.open().await.period_total("nobody").await.unwrap(), 0);
}

#[tokio::test]
async fn usage_overflow_is_an_error() {
    let t = temp();
    let ledger = t.open().await;
    let big = Usage {
        input_tokens: 1,
        output_tokens: 1,
        cost_usd_micros: i64::MAX as u64,
        ..Default::default()
    };
    ledger.record("k", big).await.unwrap();
    let one = Usage {
        input_tokens: 0,
        output_tokens: 0,
        cost_usd_micros: 1,
        ..Default::default()
    };
    let err = ledger.record("k", one).await.unwrap_err();
    assert!(matches!(err, CoreError::Store(_)), "{err:?}");
    assert_eq!(ledger.period_total("k").await.unwrap(), i64::MAX as u64);
    let huge = Usage {
        input_tokens: u64::MAX,
        output_tokens: 0,
        cost_usd_micros: 0,
        ..Default::default()
    };
    assert!(matches!(
        ledger.record("other", huge).await,
        Err(CoreError::Store(_))
    ));
    assert_eq!(usage_row(&t.path, "other"), None);
}

#[tokio::test]
async fn hostile_names_are_stored_as_plain_data() {
    let t = temp();
    let s = t.open().await;
    let names = [
        "x'); DROP TABLE checkpoint; --",
        "\"; DELETE FROM blob_entry; SELECT \"",
        "a;b;c' OR '1'='1",
    ];
    let u = Usage {
        input_tokens: 1,
        output_tokens: 2,
        cost_usd_micros: 3,
        ..Default::default()
    };
    for name in names {
        s.append(name, 0, vec![Message::text(Role::User, name)])
            .await
            .unwrap();
        s.put(name, name.as_bytes().to_vec()).await.unwrap();
        s.record(name, u).await.unwrap();
    }
    for name in names {
        assert_eq!(
            s.read(name).await.unwrap(),
            vec![Message::text(Role::User, name)]
        );
        assert_eq!(s.get(name).await.unwrap(), name.as_bytes().to_vec());
        assert_eq!(s.period_total(name).await.unwrap(), 3);
    }
    let conn = rusqlite::Connection::open(&t.path).unwrap();
    let mut query = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap();
    let tables: Vec<String> = query
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut expected = vec![
        "blob_entry",
        "branch_write",
        "checkpoint",
        "chunk",
        "chunk_fts",
        "chunk_fts_config",
        "chunk_fts_data",
        "chunk_fts_docsize",
        "chunk_fts_idx",
        "chunk_meta",
        "index_page",
        "ingest_source",
        "interaction",
        "job",
        "lease_token",
        "memory_entry",
        "response_cache",
        "run_fork",
        "sqlite_sequence",
        "tool_interaction",
        "usage_hold",
        "usage_hold_key",
        "usage_op",
        "usage_total",
        "vector_index",
    ];
    expected.sort_unstable();
    assert_eq!(tables, expected, "no hostile name created a table");
}

fn nested(depth: usize) -> serde_json::Value {
    let mut value = json!(0);
    for level in 0..depth {
        value = if level % 2 == 0 {
            json!([value])
        } else {
            json!({ "k": value })
        };
    }
    value
}

#[tokio::test]
async fn state_too_deep_to_read_back_is_rejected() {
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    s.save(cp(run, 0)).await.unwrap();
    for depth in [128, 129] {
        let deep = Checkpoint {
            run_id: run,
            step: 1,
            state: nested(depth),
        };
        let err = s.save(deep).await.unwrap_err();
        assert!(
            matches!(&err, CoreError::TooLarge(m) if m.contains("nests deeper")),
            "{err:?}"
        );
        assert_eq!(s.latest(run).await.unwrap(), Some(cp(run, 0)));
    }
    let deepest = Checkpoint {
        run_id: run,
        step: 1,
        state: nested(127),
    };
    s.save(deepest.clone()).await.unwrap();
    assert_eq!(s.latest(run).await.unwrap(), Some(deepest));
}

fn call_with_arguments(depth: usize) -> Message {
    Message {
        role: Role::Assistant,
        parts: vec![ContentPart::ToolCall {
            id: "c1".into(),
            name: "deep".into(),
            arguments: nested(depth),
        }],
    }
}

#[tokio::test]
async fn message_too_deep_to_read_back_is_rejected() {
    let t = temp();
    let m = t.open().await;
    let first = Message::text(Role::User, "one");
    m.append("log", 0, vec![first.clone()]).await.unwrap();
    for depth in [125, 126] {
        let err = m
            .append("log", 1, vec![call_with_arguments(depth)])
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CoreError::TooLarge(m) if m.contains("nests deeper")),
            "{err:?}"
        );
        assert_eq!(m.read("log").await.unwrap(), vec![first.clone()]);
    }
    let deepest = call_with_arguments(124);
    assert_eq!(m.append("log", 1, vec![deepest.clone()]).await.unwrap(), 2);
    assert_eq!(m.read("log").await.unwrap(), vec![first, deepest]);
}

fn trace_records(sink: &troupekit_trace::MemorySink) -> Vec<serde_json::Value> {
    sink.lines()
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn named<'a>(records: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
    let found: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["t"] != "end" && r["name"] == name)
        .collect();
    assert_eq!(found.len(), 1, "{name}: {records:?}");
    found[0]
}

#[tokio::test]
async fn checkpoint_save_emits_store_span() {
    use std::sync::Arc;
    use troupekit_trace::{MemorySink, Tracer};
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    let sink = Arc::new(MemorySink::default());
    let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
    tracer
        .in_scope(async {
            s.save(cp(run, 0)).await.unwrap();
            assert!(s.save(cp(run, 3)).await.is_err());
            assert_eq!(s.latest(run).await.unwrap().unwrap().step, 0);
        })
        .await;
    s.save(cp(run, 1)).await.unwrap();
    drop(tracer);
    let records = trace_records(&sink);
    let saves: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["t"] == "start" && r["name"] == "checkpoint.save")
        .collect();
    assert_eq!(saves.len(), 2, "the untraced save records nothing");
    assert_eq!(saves[0]["cat"], "store");
    assert_eq!(saves[0]["fields"]["run"], run.to_string().as_str());
    assert_eq!(saves[0]["fields"]["step"], 0);
    assert!(saves[0]["fields"]["bytes"].as_u64().unwrap() > 0);
    let latest = named(&records, "checkpoint.latest");
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == latest["span"])
        .unwrap();
    assert_eq!(end["fields"]["found_step"], 0);
    let failed = records
        .iter()
        .filter(|r| r["t"] == "end" && r["ok"] == false)
        .count();
    assert_eq!(failed, 1);
}

#[tokio::test]
async fn failed_save_keeps_error_text_out_of_the_trace() {
    use std::sync::Arc;
    use troupekit_trace::{MemorySink, Tracer};
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    let sink = Arc::new(MemorySink::default());
    let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
    let error = tracer
        .in_scope(async {
            s.save(cp(run, 0)).await.unwrap();
            s.save(cp(run, 3)).await.unwrap_err().to_string()
        })
        .await;
    drop(tracer);
    let records = trace_records(&sink);
    let failed: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["t"] == "end" && r["ok"] == false)
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["err"], "checkpoint save failed");
    assert_eq!(failed[0]["fields"]["error"]["bytes"], error.len());
    assert!(
        sink.lines().iter().all(|l| !l.contains(&error)),
        "the store error text reached a trace with content off"
    );
}

#[tokio::test]
async fn failed_load_keeps_error_text_out_of_the_trace() {
    use std::sync::Arc;
    use troupekit_trace::{MemorySink, Tracer};
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    s.save(cp(run, 0)).await.unwrap();
    rusqlite::Connection::open(&t.path)
        .unwrap()
        .execute(
            "UPDATE checkpoint SET state_json = X'7b22' WHERE step = 0",
            [],
        )
        .unwrap();
    let sink = Arc::new(MemorySink::default());
    let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
    let error = tracer
        .in_scope(async { s.latest(run).await.unwrap_err().to_string() })
        .await;
    drop(tracer);
    let records = trace_records(&sink);
    let failed: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["t"] == "end" && r["ok"] == false)
        .collect();
    assert_eq!(failed.len(), 1, "{records:?}");
    assert_eq!(failed[0]["err"], "checkpoint load failed");
    assert_eq!(failed[0]["fields"]["error"]["bytes"], error.len());
    assert!(
        sink.lines().iter().all(|l| !l.contains(&error)),
        "the load error text reached a trace with content off"
    );
}

#[tokio::test]
async fn failed_upsert_keeps_error_text_out_of_the_trace() {
    use std::sync::Arc;
    use troupekit_core::store::{VectorRecord, VectorStore};
    use troupekit_store_sqlite::VectorSettings;
    use troupekit_trace::{MemorySink, Tracer};
    let t = temp();
    let s = t.with(|b| b.busy_timeout_ms(1)).await;
    let vectors = s.vectors("docs", VectorSettings::new(4)).await.unwrap();
    let lock = rusqlite::Connection::open(&t.path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let record = VectorRecord {
        id: "a".into(),
        vector: vec![1.0, 0.0, 0.0, 0.0],
        text: "t".into(),
        meta: Default::default(),
    };
    let sink = Arc::new(MemorySink::default());
    let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
    let error = tracer
        .in_scope(async { vectors.upsert(vec![record]).await.unwrap_err().to_string() })
        .await;
    drop(tracer);
    drop(lock);
    let records = trace_records(&sink);
    let failed: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["t"] == "end" && r["ok"] == false)
        .collect();
    assert_eq!(failed.len(), 1, "{records:?}");
    assert_eq!(failed[0]["err"], "vector upsert failed");
    assert_eq!(failed[0]["fields"]["error"]["bytes"], error.len());
    assert!(
        sink.lines().iter().all(|l| !l.contains(&error)),
        "the upsert error text reached a trace with content off"
    );
}

#[tokio::test]
async fn blocking_store_call_keeps_parent_span() {
    use std::sync::Arc;
    use troupekit_core::store::{Filter, VectorRecord, VectorStore};
    use troupekit_store_sqlite::VectorSettings;
    use troupekit_trace::{MemorySink, Trace, Tracer, trace_span};
    let t = temp();
    let s = t.open().await;
    let vectors = s.vectors("docs", VectorSettings::new(4)).await.unwrap();
    let sink = Arc::new(MemorySink::default());
    let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
    let outer_id = tracer
        .in_scope(async {
            let outer = trace_span!(Trace::Knowledge, "test.outer");
            let record = VectorRecord {
                id: "a".into(),
                vector: vec![1.0, 0.0, 0.0, 0.0],
                text: "a".into(),
                meta: Default::default(),
            };
            outer
                .instrument(vectors.upsert(vec![record]))
                .await
                .unwrap();
            let hits = outer
                .instrument(vectors.search(&[1.0, 0.0, 0.0, 0.0], 3, &Filter::default()))
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            outer.id()
        })
        .await;
    drop(tracer);
    let records = trace_records(&sink);
    let upsert = named(&records, "vectors.upsert");
    assert_eq!(upsert["parent"], outer_id);
    assert_eq!(upsert["fields"]["records"], 1);
    let search = named(&records, "index.search");
    assert_eq!(
        search["parent"], outer_id,
        "the span from inside spawn_blocking keeps the caller as parent"
    );
    assert_eq!(search["cat"], "knowledge");
}

fn paid(cost_usd_micros: u64) -> troupekit_core::event::Usage {
    troupekit_core::event::Usage {
        input_tokens: 0,
        output_tokens: 0,
        cost_usd_micros,
        ..Default::default()
    }
}

#[tokio::test]
async fn two_handles_cannot_both_hold_the_last_room() {
    let t = temp();
    let first = t.open().await;
    let second = t.open().await;
    first.record("user:1", paid(50)).await.unwrap();
    let caps = [("user:1", 200)];
    let Hold::Held(id) = first.hold(&caps, 100).await.unwrap() else {
        panic!("the first hold fits");
    };
    assert_eq!(second.hold(&caps, 100).await.unwrap(), Hold::Crossed(0));
    assert_eq!(second.held("user:1").await.unwrap(), 100);
    assert_eq!(
        second.period_total("user:1").await.unwrap(),
        50,
        "a hold is not spend"
    );
    first.release(id).await.unwrap();
    assert_eq!(second.held("user:1").await.unwrap(), 0);
    assert!(matches!(
        second.hold(&caps, 100).await.unwrap(),
        Hold::Held(_)
    ));
}

#[tokio::test]
async fn a_hold_its_caller_gave_up_on_holds_nothing() {
    let t = temp();
    let store = t.open().await;
    let lock = rusqlite::Connection::open(&t.path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let caps = [("user:5", 1_000)];
    let waited = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        store.hold(&caps, 100),
    )
    .await;
    assert!(waited.is_err(), "the hold waited on the write lock");
    lock.execute_batch("COMMIT").unwrap();
    assert_eq!(
        store.held("user:5").await.unwrap(),
        0,
        "a hold whose caller gave up kept the room"
    );
    assert!(matches!(
        store.hold(&caps, 1_000).await.unwrap(),
        Hold::Held(_)
    ));
}

#[tokio::test]
async fn a_hold_its_caller_gave_up_before_the_commit_writes_no_row() {
    let wait = std::time::Duration::from_millis(50);
    let t = temp();
    let store = t.with(|b| b.busy_timeout_ms(60_000)).await;
    let lock = rusqlite::Connection::open(&t.path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let caps = [("user:6", 1_000)];
    let mut hold = Box::pin(store.hold(&caps, 100));
    assert!(
        tokio::time::timeout(wait, hold.as_mut()).await.is_err(),
        "the hold waited on the write lock"
    );
    let mut probe = None;
    for _ in 0..200 {
        let mut next = Box::pin(store.held("user:6"));
        if tokio::time::timeout(wait, next.as_mut()).await.is_err() {
            probe = Some(next);
            break;
        }
    }
    let probe = probe.expect("the hold job never took the store's connection");
    drop(hold);
    lock.execute_batch("COMMIT").unwrap();
    assert_eq!(probe.await.unwrap(), 0);
    let rows: i64 = lock
        .query_row("SELECT count(*) FROM usage_hold", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0, "the hold was written and ended, not rolled back");
    let sequenced: i64 = lock
        .query_row(
            "SELECT count(*) FROM sqlite_sequence WHERE name = 'usage_hold'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sequenced, 0, "a hold row was inserted and committed");
}

#[tokio::test]
async fn a_hold_checks_every_cap_and_holds_each_key_once() {
    let t = temp();
    let store = t.open().await;
    store.record("user:2", paid(90)).await.unwrap();
    let caps = [("team:2", 1_000), ("user:2", 100)];
    assert_eq!(store.hold(&caps, 20).await.unwrap(), Hold::Crossed(1));
    assert_eq!(
        store.held("team:2").await.unwrap(),
        0,
        "a refusal holds nothing"
    );
    let same = [("team:2", 1_000), ("team:2", 1_000)];
    assert!(matches!(
        store.hold(&same, 30).await.unwrap(),
        Hold::Held(_)
    ));
    assert_eq!(store.held("team:2").await.unwrap(), 30);
    assert!(store.hold(&caps, 0).await.is_err());
}

#[tokio::test]
async fn an_expired_hold_stops_counting() {
    let t = temp();
    let clock = std::sync::Arc::new(troupekit_core::clock::FixedClock::new(1_000));
    let store = t.with(|b| b.clock(clock.clone()).hold_ms(60_000)).await;
    let caps = [("user:3", 100)];
    let Hold::Held(id) = store.hold(&caps, 100).await.unwrap() else {
        panic!("the hold fits");
    };
    clock.advance(59_999);
    assert_eq!(store.hold(&caps, 1).await.unwrap(), Hold::Crossed(0));
    clock.advance(1);
    assert_eq!(store.held("user:3").await.unwrap(), 0);
    assert!(matches!(
        store.hold(&caps, 100).await.unwrap(),
        Hold::Held(_)
    ));
    store.release(id).await.unwrap();
    assert_eq!(
        store.held("user:3").await.unwrap(),
        100,
        "a stale release frees no newer hold"
    );
}

/// A clock that reads `CALLER_MS` on the thread that built it and
/// `WORKER_MS` on any other thread, so a test can tell a time read before
/// the store queues its write from one read inside the write.
struct ThreadClock(std::thread::ThreadId);

const CALLER_MS: i64 = 1_000;
const WORKER_MS: i64 = 900_000;

impl troupekit_core::clock::Clock for ThreadClock {
    fn now_ms(&self) -> i64 {
        if std::thread::current().id() == self.0 {
            CALLER_MS
        } else {
            WORKER_MS
        }
    }
}

#[tokio::test]
async fn a_released_hold_frees_its_room_for_a_process_whose_clock_is_behind() {
    let t = temp();
    let ahead = std::sync::Arc::new(troupekit_core::clock::FixedClock::new(500_000));
    let behind = std::sync::Arc::new(troupekit_core::clock::FixedClock::new(100_000));
    let first = t.with(|b| b.clock(ahead.clone()).hold_ms(60_000)).await;
    let second = t.with(|b| b.clock(behind.clone()).hold_ms(60_000)).await;
    let caps = [("user:7", 100)];
    let Hold::Held(id) = first.hold(&caps, 100).await.unwrap() else {
        panic!("the hold fits");
    };
    first.release(id).await.unwrap();
    assert!(
        matches!(second.hold(&caps, 100).await.unwrap(), Hold::Held(_)),
        "a released hold must not count for a process whose clock reads earlier"
    );
    let usage = troupekit_core::event::Usage {
        input_tokens: 1,
        output_tokens: 1,
        cost_usd_micros: 30,
        ..Default::default()
    };
    first.record_held("user:7", usage, id).await.unwrap();
    assert_eq!(first.period_total("user:7").await.unwrap(), 30);
    ahead.advance(30 * 24 * 3_600_000);
    assert!(matches!(
        first.hold(&[("other:7", 100)], 1).await.unwrap(),
        Hold::Held(_)
    ));
    first.record_held("user:7", usage, id).await.unwrap();
    assert_eq!(
        first.period_total("user:7").await.unwrap(),
        60,
        "a released hold is purged after the retention, then records as record does"
    );
}

#[tokio::test]
async fn a_hold_expires_hold_ms_after_its_write_runs() {
    let t = temp();
    let clock = std::sync::Arc::new(ThreadClock(std::thread::current().id()));
    let store = t.with(|b| b.clock(clock).hold_ms(60_000)).await;
    let Hold::Held(id) = store.hold(&[("user:4", 100)], 10).await.unwrap() else {
        panic!("the hold fits");
    };
    let conn = rusqlite::Connection::open(&t.path).unwrap();
    let expires: i64 = conn
        .query_row(
            "SELECT expires_at_ms FROM usage_hold WHERE id = ?1",
            [i64::try_from(id).unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        expires,
        WORKER_MS + 60_000,
        "the hold must run hold_ms from its write, not from before the write was queued"
    );
}

#[tokio::test]
async fn a_held_record_takes_its_key_and_ends_the_hold_there_in_one_write() {
    let t = temp();
    let first = t.open().await;
    let second = t.open().await;
    let caps = [("user:5", 1_000), ("team:5", 1_000)];
    let Hold::Held(id) = first.hold(&caps, 100).await.unwrap() else {
        panic!("the hold fits");
    };
    first.record_held("user:5", paid(40), id).await.unwrap();
    assert_eq!(second.period_total("user:5").await.unwrap(), 40);
    assert_eq!(
        second.held("user:5").await.unwrap(),
        0,
        "the key's hold outlived the write that recorded its cost"
    );
    assert_eq!(second.period_total("team:5").await.unwrap(), 0);
    assert_eq!(
        second.held("team:5").await.unwrap(),
        100,
        "a key not yet recorded keeps its hold"
    );
    first.record_held("team:5", paid(40), id).await.unwrap();
    assert_eq!(second.period_total("team:5").await.unwrap(), 40);
    assert_eq!(second.held("team:5").await.unwrap(), 0);
    first.record_held("user:5", paid(5), id).await.unwrap();
    assert_eq!(
        second.period_total("user:5").await.unwrap(),
        40,
        "a repeated record of a key the hold took counted twice"
    );
}

#[tokio::test]
async fn a_failed_held_record_keeps_its_hold_and_the_keys_already_taken() {
    let t = temp();
    let store = t.open().await;
    let caps = [("user:6", 1_000), ("team:6", u64::MAX)];
    let Hold::Held(id) = store.hold(&caps, 100).await.unwrap() else {
        panic!("the hold fits");
    };
    let max = u64::try_from(i64::MAX).unwrap();
    store.record("team:6", paid(max)).await.unwrap();
    store.record_held("user:6", paid(1), id).await.unwrap();
    assert!(store.record_held("team:6", paid(1), id).await.is_err());
    assert_eq!(store.period_total("team:6").await.unwrap(), max);
    assert_eq!(
        store.held("team:6").await.unwrap(),
        100,
        "a failed record freed its key's hold"
    );
    store.record_held("user:6", paid(1), id).await.unwrap();
    assert_eq!(
        store.period_total("user:6").await.unwrap(),
        1,
        "a key the hold already took was recorded again"
    );
    assert_eq!(store.held("user:6").await.unwrap(), 0);
}

#[tokio::test]
async fn hold_ms_of_zero_is_refused() {
    let t = temp();
    let err = SqliteStore::builder(&t.path)
        .hold_ms(0)
        .open()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("hold_ms"), "{err}");
}

#[tokio::test]
async fn record_once_adds_each_op_and_key_once() {
    let t = temp();
    let store = t.open().await;
    store
        .record_once("user:1", paid(10), "r@0#0")
        .await
        .unwrap();
    store
        .record_once("user:1", paid(10), "r@0#0")
        .await
        .unwrap();
    assert_eq!(
        store.period_total("user:1").await.unwrap(),
        10,
        "a repeated op and key added again"
    );
    store
        .record_once("team:1", paid(10), "r@0#0")
        .await
        .unwrap();
    assert_eq!(
        store.period_total("team:1").await.unwrap(),
        10,
        "the same op under another key is its own record"
    );
    store.record_once("user:1", paid(7), "r@0#1").await.unwrap();
    assert_eq!(store.period_total("user:1").await.unwrap(), 17);
}

#[tokio::test]
async fn record_once_keeps_an_op_for_the_longer_of_30_days_and_the_hold() {
    const DAY_MS: i64 = 86_400_000;
    let t = temp();
    let clock = Arc::new(troupekit_core::clock::FixedClock::new(1_000));
    let store = t
        .with(|b| b.clock(clock.clone()).hold_ms(40 * DAY_MS as u64))
        .await;
    store.record_once("user:4", paid(5), "r@1#0").await.unwrap();
    clock.advance(40 * DAY_MS);
    store.record_once("user:4", paid(5), "r@1#0").await.unwrap();
    assert_eq!(
        store.period_total("user:4").await.unwrap(),
        5,
        "an op within the hold length was forgotten"
    );
    clock.advance(1);
    store.record_once("user:4", paid(5), "r@1#0").await.unwrap();
    assert_eq!(
        store.period_total("user:4").await.unwrap(),
        10,
        "an op past the horizon was kept"
    );
}

#[tokio::test]
async fn record_once_refuses_an_op_outside_1_to_512_chars() {
    let t = temp();
    let store = t.open().await;
    assert!(store.record_once("user:7", paid(10), "").await.is_err());
    assert!(
        store
            .record_once("user:7", paid(10), &"a".repeat(513))
            .await
            .is_err()
    );
    assert!(
        store
            .record_once("user:7", paid(10), &"é".repeat(513))
            .await
            .is_err()
    );
    assert_eq!(
        store.period_total("user:7").await.unwrap(),
        0,
        "a refused op recorded"
    );
    let wide = "é".repeat(512);
    assert!(wide.len() > 512);
    store.record_once("user:7", paid(10), &wide).await.unwrap();
    store.record_once("user:7", paid(10), &wide).await.unwrap();
    assert_eq!(store.period_total("user:7").await.unwrap(), 10);
}

#[tokio::test]
async fn a_debt_hold_expires_once_its_last_key_is_recorded() {
    let t = temp();
    let store = t.open().await;
    let id = store
        .hold_debt(&["user:8", "team:8"], 70)
        .await
        .unwrap()
        .unwrap();
    let conn = rusqlite::Connection::open(&t.path).unwrap();
    let expires = || -> i64 {
        conn.query_row(
            "SELECT expires_at_ms FROM usage_hold WHERE id = ?1",
            [i64::try_from(id).unwrap()],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(expires(), i64::MAX);
    store.record_held("user:8", paid(70), id).await.unwrap();
    assert_eq!(expires(), i64::MAX, "a key is still held");
    store.record_held("team:8", paid(70), id).await.unwrap();
    assert!(
        expires() <= 0,
        "the debt hold with no key left never expires and is never swept"
    );
    store.record_held("team:8", paid(70), id).await.unwrap();
    assert_eq!(store.period_total("team:8").await.unwrap(), 70);
    assert_eq!(store.held("user:8").await.unwrap(), 0);
}

fn hold_keys(conn: &rusqlite::Connection, id: u64) -> Vec<String> {
    conn.prepare("SELECT ledger_key FROM usage_hold_key WHERE hold = ?1 ORDER BY ledger_key")
        .unwrap()
        .query_map([i64::try_from(id).unwrap()], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn rows(conn: &rusqlite::Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[tokio::test]
async fn a_spend_hold_writes_one_row_for_each_distinct_key() {
    let t = temp();
    let store = t.open().await;
    let conn = rusqlite::Connection::open(&t.path).unwrap();
    let caps = [("b", 100), ("a", 100), ("b", 100), ("", 100)];
    let Hold::Held(held) = store.hold(&caps, 30).await.unwrap() else {
        panic!("the hold fits");
    };
    assert_eq!(hold_keys(&conn, held), ["", "a", "b"]);
    let debt = store
        .hold_debt(&["b", "a", "b", ""], 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hold_keys(&conn, debt), ["", "a", "b"]);
    for key in ["", "a", "b"] {
        assert_eq!(store.held(key).await.unwrap(), 37);
    }
    let Hold::Held(bare) = store.hold(&[], 30).await.unwrap() else {
        panic!("no cap to cross");
    };
    let bare_debt = store.hold_debt(&[], 7).await.unwrap().unwrap();
    assert!(hold_keys(&conn, bare).is_empty());
    assert!(hold_keys(&conn, bare_debt).is_empty());
    assert_eq!(rows(&conn, "usage_hold"), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_debt_id_taken_at_once_by_many_callers_holds_one_debt() {
    let t = temp();
    let stores = [Arc::new(t.open().await), Arc::new(t.open().await)];
    let id = random_hold_id();
    let repeats: Vec<_> = (0..8)
        .map(|n| {
            let store = stores[n % 2].clone();
            tokio::spawn(async move { store.hold_debt_once(id, &["a", "b"], 7).await })
        })
        .collect();
    for repeat in repeats {
        assert_eq!(repeat.await.unwrap().unwrap(), Some(id));
    }
    for key in ["a", "b"] {
        assert_eq!(stores[0].held(key).await.unwrap(), 7);
    }
    let id = random_hold_id();
    let rivals: Vec<_> = (0..8)
        .map(|n| {
            let store = stores[n % 2].clone();
            let key = format!("rival:{n}");
            tokio::spawn(async move { store.hold_debt_once(id, &[key.as_str()], 7).await })
        })
        .collect();
    let mut won = 0;
    for rival in rivals {
        won += usize::from(rival.await.unwrap().is_ok());
    }
    assert_eq!(won, 1, "one caller takes the id");
    let mut held = 0;
    for n in 0..8 {
        held += stores[0].held(&format!("rival:{n}")).await.unwrap();
    }
    assert_eq!(held, 7);
}

#[tokio::test]
async fn a_debt_id_outside_1_to_i64_max_holds_nothing() {
    let t = temp();
    let store = t.open().await;
    for id in [0, u64::MAX, 1 << 63] {
        let got = store.hold_debt_once(id, &["a"], 7).await;
        assert!(matches!(got, Err(CoreError::Store(_))), "{id}: {got:?}");
    }
    assert_eq!(store.held("a").await.unwrap(), 0);
}

#[tokio::test]
async fn a_failed_key_insert_rolls_the_spend_hold_back() {
    let t = temp();
    let store = t.open().await;
    let conn = rusqlite::Connection::open(&t.path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER no_bad_key BEFORE INSERT ON usage_hold_key \
         WHEN NEW.ledger_key = 'bad' BEGIN SELECT RAISE(ABORT, 'no bad key'); END",
    )
    .unwrap();
    let held = store.hold(&[("bad", 100), ("a", 100)], 30).await;
    assert!(matches!(held, Err(CoreError::Store(_))), "{held:?}");
    let debt = store.hold_debt(&["bad", "a"], 7).await;
    assert!(matches!(debt, Err(CoreError::Store(_))), "{debt:?}");
    assert_eq!(rows(&conn, "usage_hold"), 0);
    assert_eq!(rows(&conn, "usage_hold_key"), 0);
    assert_eq!(store.held("a").await.unwrap(), 0);
    let next = store.hold(&[("a", 100)], 100).await.unwrap();
    assert!(matches!(next, Hold::Held(_)), "{next:?}");
}

const PLANTED_PATH: &str = "/home/planted/secrets.db";
const PLANTED_KEY: &str = "sk-planted-0000";

fn breaks(path: &std::path::Path, sql: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(sql).unwrap();
}

/// Asserts that the failed `name` span has `reason` and that no line of
/// `sink` holds the planted text of `error`.
fn assert_withheld(sink: &troupekit_trace::MemorySink, name: &str, what: &str, error: &CoreError) {
    let text = error.to_string();
    assert!(
        text.contains(PLANTED_PATH) && text.contains(PLANTED_KEY),
        "{text}"
    );
    let records = trace_records(sink);
    let start = named(&records, name);
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == start["span"])
        .unwrap();
    assert_eq!(end["level"], "error", "{end}");
    assert_eq!(end["err"], what, "{end}");
    assert_eq!(end["fields"]["reason"], "store", "{end}");
    let lines = sink.lines().join("\n");
    assert!(!lines.contains(PLANTED_PATH), "{lines}");
    assert!(!lines.contains(PLANTED_KEY), "{lines}");
}

fn refuse_inserts(table: &str) -> String {
    format!(
        "CREATE TRIGGER refuse BEFORE INSERT ON {table} \
         BEGIN SELECT RAISE(ABORT, '{PLANTED_PATH} {PLANTED_KEY}'); END"
    )
}

#[tokio::test]
async fn a_failed_checkpoint_save_says_why_without_its_error_text() {
    use troupekit_trace::{MemorySink, Tracer};
    let t = temp();
    let s = t.open().await;
    breaks(&t.path, &refuse_inserts("checkpoint"));
    let sink = std::sync::Arc::new(MemorySink::default());
    let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
    let error = tracer.in_scope(s.save(cp(RunId::new(), 0))).await;
    drop(tracer);
    let error = error.unwrap_err();
    assert_withheld(&sink, "checkpoint.save", "checkpoint save failed", &error);
}

#[tokio::test]
async fn a_failed_checkpoint_load_says_why_without_its_error_text() {
    use troupekit_trace::{MemorySink, Tracer};
    let t = temp();
    let s = t.open().await;
    let gone = format!("\"{PLANTED_PATH} {PLANTED_KEY}\"");
    breaks(
        &t.path,
        &format!(
            "DROP TABLE checkpoint; \
             CREATE TABLE {gone} (run_id TEXT, step INTEGER, state_json BLOB); \
             CREATE VIEW checkpoint AS SELECT * FROM {gone}; \
             PRAGMA legacy_alter_table = ON; \
             DROP TABLE {gone};"
        ),
    );
    let sink = std::sync::Arc::new(MemorySink::default());
    let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
    let error = tracer.in_scope(s.latest(RunId::new())).await;
    drop(tracer);
    let error = error.unwrap_err();
    assert_withheld(&sink, "checkpoint.latest", "checkpoint load failed", &error);
}

#[tokio::test]
async fn a_failed_vector_upsert_says_why_without_its_error_text() {
    use troupekit_core::store::{VectorRecord, VectorStore};
    use troupekit_store_sqlite::VectorSettings;
    use troupekit_trace::{MemorySink, Tracer};
    let t = temp();
    let s = t.open().await;
    let vectors = s.vectors("docs", VectorSettings::new(4)).await.unwrap();
    breaks(&t.path, &refuse_inserts("chunk"));
    let record = VectorRecord {
        id: "a".into(),
        vector: vec![1.0, 0.0, 0.0, 0.0],
        text: "a".into(),
        meta: Default::default(),
    };
    let sink = std::sync::Arc::new(MemorySink::default());
    let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
    let error = tracer.in_scope(vectors.upsert(vec![record])).await;
    drop(tracer);
    let error = error.unwrap_err();
    assert_withheld(&sink, "vectors.upsert", "vector upsert failed", &error);
}

const LOG_CHILD: &str = "TROUPEKIT_TEST_SQLITE_LOG";

/// Saves and loads a checkpoint, then makes one save fail, with the process
/// log at the level of `TROUPEKIT_LOG`.
async fn log_a_save_and_a_load() {
    use troupekit_trace::{LogLevel, Tracer};
    let level = LogLevel::from_env().expect("TROUPEKIT_LOG names a level");
    let t = temp();
    let s = t.open().await;
    let run = RunId::new();
    Tracer::builder()
        .log(level)
        .build()
        .unwrap()
        .in_scope(async {
            s.save(cp(run, 0)).await.unwrap();
            s.latest(run).await.unwrap().unwrap();
            assert!(s.save(cp(run, 3)).await.is_err());
        })
        .await;
}

/// Runs `name` in a child at `level`, which has a log of its own, and
/// returns the records of that log.
fn log_records_at(name: &str, level: &str) -> Vec<serde_json::Value> {
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1"])
        .env(LOG_CHILD, "1")
        .env("TROUPEKIT_LOG", level)
        .env("TROUPEKIT_LOG_DIR", dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    let log: String = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    log.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn the_log_at_info_holds_only_a_failed_save() {
    if std::env::var_os(LOG_CHILD).is_some() {
        return log_a_save_and_a_load().await;
    }
    let name = "stores::the_log_at_info_holds_only_a_failed_save";
    let started = |records: &[serde_json::Value], name: &str| {
        let starts = records
            .iter()
            .filter(|r| r["t"] == "start" && r["name"] == name);
        starts.map(|r| r["span"].clone()).collect::<Vec<_>>()
    };
    let debug = log_records_at(name, "debug");
    assert_eq!(started(&debug, "checkpoint.save").len(), 2, "{debug:?}");
    assert_eq!(started(&debug, "checkpoint.latest").len(), 1, "{debug:?}");
    let info = log_records_at(name, "info");
    assert_eq!(started(&info, "checkpoint.latest").len(), 0, "{info:?}");
    let saves = started(&info, "checkpoint.save");
    assert_eq!(saves.len(), 1, "only the failed save: {info:?}");
    let failed = info
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == saves[0])
        .unwrap();
    assert_eq!(failed["level"], "error", "{failed}");
    assert_eq!(failed["err"], "checkpoint save failed", "{failed}");
    assert_eq!(failed["fields"]["reason"], "conflict", "{failed}");
}

#[tokio::test]
async fn every_store_value_has_a_ledger_id_of_its_own() {
    let temp = temp();
    let first = temp.open().await;
    let second = temp.open().await;
    let id = first.instance_id();
    assert!(id.is_some_and(|id| id > 0), "{id:?}");
    assert_eq!(first.instance_id(), id);
    assert_ne!(first.clone().instance_id(), id);
    assert_ne!(second.instance_id(), id);
}

/// A call hold of the longest `hold_ms` still expires, so no debt may be
/// held under its id.
#[tokio::test]
async fn a_call_hold_of_the_longest_hold_is_not_a_debt() {
    let t = temp();
    let store = t.with(|b| b.hold_ms(i64::MAX as u64)).await;
    let Hold::Held(id) = store.hold(&[("user:1", 100)], 10).await.unwrap() else {
        panic!("the hold fits");
    };
    let got = store.hold_debt_once(id, &["user:1"], 10).await;
    assert!(got.is_err(), "a call hold passed as a debt: {got:?}");
    assert_eq!(store.held("user:1").await.unwrap(), 10);
}

/// Takes a call hold on a clock at `now_ms` and checks the error, then reads
/// with an early clock that nothing was written.
async fn hold_at_the_clock_end(now_ms: i64) {
    let t = temp();
    let clock = std::sync::Arc::new(troupekit_core::clock::FixedClock::new(now_ms));
    let store = t.with(|b| b.clock(clock).hold_ms(60_000)).await;
    let got = store.hold(&[("user:1", 100)], 10).await;
    let text = got.expect_err("a hold that cannot expire").to_string();
    assert!(
        text.contains("hold of 60000 ms overflows the clock"),
        "{text}"
    );
    let early = std::sync::Arc::new(troupekit_core::clock::FixedClock::new(1_000));
    let reader = t.with(|b| b.clock(early)).await;
    assert_eq!(
        reader.held("user:1").await.unwrap(),
        0,
        "a hold was written"
    );
}

#[tokio::test]
async fn a_hold_one_ms_before_the_clock_end_is_refused() {
    hold_at_the_clock_end(i64::MAX - 1).await;
}

#[tokio::test]
async fn a_hold_at_the_clock_end_is_refused() {
    hold_at_the_clock_end(i64::MAX).await;
}
