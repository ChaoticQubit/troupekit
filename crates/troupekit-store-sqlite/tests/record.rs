use serde_json::json;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::store::*;
use troupekit_store_sqlite::SqliteStore;

fn call(run_id: RunId, step: u64, seq: u64) -> InteractionRow {
    InteractionRow {
        run_id,
        step,
        seq,
        persona: "coach".into(),
        model: "claude-opus-5-5".into(),
        source: ReplySource::LocalCache,
        request: json!({"messages": [{"role": "user", "text": "[email]"}]}),
        response: json!({"parts": [{"type": "text", "text": "ok"}]}),
        usage: Usage {
            input_tokens: 10,
            cache_write_tokens: 6,
            local_cache_hits: 1,
            ..Default::default()
        },
        started_ms: 1,
        finished_ms: 2,
    }
}

fn tool(run_id: RunId, step: u64, call_id: &str) -> ToolRow {
    ToolRow {
        run_id,
        step,
        call_id: call_id.into(),
        name: "calendar".into(),
        arguments: json!({"days": 3}),
        result: "free".into(),
        is_error: false,
        started_ms: 3,
        finished_ms: 4,
    }
}

#[tokio::test]
async fn interactions_survive_a_reopen_in_order_and_delete_with_their_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let (run, other) = (RunId::new(), RunId::new());
    {
        let s = SqliteStore::open(&path).await.unwrap();
        assert!(s.record_call(call(run, 1, 0)).await.unwrap());
        assert!(s.record_call(call(run, 0, 1)).await.unwrap());
        assert!(s.record_call(call(run, 0, 0)).await.unwrap());
        assert!(!s.record_call(call(run, 0, 0)).await.unwrap());
        assert!(s.record_tool(tool(run, 0, "b")).await.unwrap());
        assert!(s.record_tool(tool(run, 0, "a")).await.unwrap());
        assert!(!s.record_tool(tool(run, 0, "a")).await.unwrap());
        assert!(s.record_call(call(other, 0, 0)).await.unwrap());
    }
    let s = SqliteStore::open(&path).await.unwrap();
    let rows = s.interactions(run).await.unwrap();
    let order: Vec<_> = rows.iter().map(|r| (r.step, r.seq)).collect();
    assert_eq!(order, [(0, 0), (0, 1), (1, 0)]);
    assert_eq!(rows[0], call(run, 0, 0));
    let ids: Vec<_> = s
        .tool_calls(run)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.call_id)
        .collect();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(s.delete_run(run).await.unwrap(), 5);
    assert!(s.interactions(run).await.unwrap().is_empty());
    assert_eq!(s.interactions(other).await.unwrap().len(), 1);
}

fn entry(scope: &str, hash: u64, key: &[u8], expires_ms: i64) -> CacheEntry {
    CacheEntry {
        scope: scope.into(),
        hash,
        key: key.to_vec(),
        reply: json!({"text": String::from_utf8_lossy(key)}),
        expires_ms,
    }
}

#[tokio::test]
async fn cache_answers_only_the_exact_key_in_its_scope_until_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let c = SqliteStore::open(dir.path().join("store.db"))
        .await
        .unwrap();
    c.cache(entry("coach", u64::MAX, b"req-a", 100))
        .await
        .unwrap();
    c.cache(entry("coach", u64::MAX, b"req-b", 100))
        .await
        .unwrap();
    let a = c.cached("coach", u64::MAX, b"req-a", 50).await.unwrap();
    assert_eq!(
        a,
        Some(json!({"text": "req-a"})),
        "same hash, different bytes, own reply"
    );
    assert_eq!(
        c.cached("coach", u64::MAX, b"req-c", 50).await.unwrap(),
        None
    );
    assert_eq!(
        c.cached("writer", u64::MAX, b"req-a", 50).await.unwrap(),
        None
    );
    assert_eq!(
        c.cached("coach", u64::MAX, b"req-a", 100).await.unwrap(),
        None,
        "expired at expires_ms"
    );
    c.cache(entry("coach", u64::MAX, b"req-a", 300))
        .await
        .unwrap();
    assert!(
        c.cached("coach", u64::MAX, b"req-a", 200)
            .await
            .unwrap()
            .is_some(),
        "cache replaces"
    );
    assert_eq!(c.prune_cache(200).await.unwrap(), 1);
    assert_eq!(
        c.cached("coach", u64::MAX, b"req-b", 0).await.unwrap(),
        None,
        "pruned"
    );
}

#[tokio::test]
async fn an_oversized_cache_entry_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let c = SqliteStore::builder(dir.path().join("store.db"))
        .max_blob_bytes(64)
        .open()
        .await
        .unwrap();
    let err = c
        .cache(entry("coach", 1, &[7u8; 80], 100))
        .await
        .unwrap_err();
    assert!(
        matches!(err, troupekit_core::error::CoreError::TooLarge(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn take_expired_deletes_expired_keys_with_the_prefix_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let c = SqliteStore::open(dir.path().join("store.db"))
        .await
        .unwrap();
    c.cache(entry("coach", 1, b"similar:b", 150)).await.unwrap();
    c.cache(entry("coach", 2, b"similar:a", 120)).await.unwrap();
    c.cache(entry("coach", 3, b"similar:c", 300)).await.unwrap();
    c.cache(entry("coach", 4, b"exact", 100)).await.unwrap();
    assert_eq!(
        c.take_expired(200, b"similar:", 1).await.unwrap(),
        vec![b"similar:a".to_vec()]
    );
    assert_eq!(
        c.take_expired(200, b"similar:", 8).await.unwrap(),
        vec![b"similar:b".to_vec()]
    );
    assert!(
        c.take_expired(200, b"similar:", 8)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        c.cached("coach", 3, b"similar:c", 200)
            .await
            .unwrap()
            .is_some(),
        "a live entry stays"
    );
    assert_eq!(
        c.prune_cache(200).await.unwrap(),
        1,
        "only the exact entry was left expired"
    );
}
