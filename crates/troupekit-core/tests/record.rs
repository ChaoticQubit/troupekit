use serde_json::json;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::{InMemInteractions, InMemResponseCache};
use troupekit_core::store::*;

fn call(run_id: RunId, step: u64, seq: u64) -> InteractionRow {
    InteractionRow {
        run_id,
        step,
        seq,
        persona: "coach".into(),
        model: "claude-opus-5-5".into(),
        source: ReplySource::Model,
        request: json!({"messages": [{"role": "user", "text": "[email]"}]}),
        response: json!({"parts": [{"type": "reasoning", "text": "t"}, {"type": "text", "text": "ok"}]}),
        usage: Usage {
            input_tokens: 10,
            cache_read_tokens: 4,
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
async fn interactions_round_trip_in_order_and_keep_the_first_duplicate() {
    let s = InMemInteractions::default();
    let run = RunId::new();
    assert!(s.record_call(call(run, 1, 0)).await.unwrap());
    assert!(s.record_call(call(run, 0, 1)).await.unwrap());
    assert!(s.record_call(call(run, 0, 0)).await.unwrap());
    let mut again = call(run, 0, 0);
    again.persona = "other".into();
    assert!(!s.record_call(again).await.unwrap());
    let rows = s.interactions(run).await.unwrap();
    let order: Vec<_> = rows.iter().map(|r| (r.step, r.seq)).collect();
    assert_eq!(order, [(0, 0), (0, 1), (1, 0)]);
    assert_eq!(rows[0], call(run, 0, 0));
    assert!(s.record_tool(tool(run, 0, "b")).await.unwrap());
    assert!(s.record_tool(tool(run, 0, "a")).await.unwrap());
    assert!(!s.record_tool(tool(run, 0, "a")).await.unwrap());
    let ids: Vec<_> = s
        .tool_calls(run)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.call_id)
        .collect();
    assert_eq!(ids, ["a", "b"]);
}

#[tokio::test]
async fn deleting_a_run_removes_only_its_rows() {
    let s = InMemInteractions::default();
    let (run, other) = (RunId::new(), RunId::new());
    s.record_call(call(run, 0, 0)).await.unwrap();
    s.record_tool(tool(run, 0, "a")).await.unwrap();
    s.record_call(call(other, 0, 0)).await.unwrap();
    assert_eq!(s.delete_run(run).await.unwrap(), 2);
    assert!(s.interactions(run).await.unwrap().is_empty());
    assert!(s.tool_calls(run).await.unwrap().is_empty());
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
    let c = InMemResponseCache::default();
    c.cache(entry("coach", 7, b"req-a", 100)).await.unwrap();
    c.cache(entry("coach", 7, b"req-b", 100)).await.unwrap();
    let a = c.cached("coach", 7, b"req-a", 50).await.unwrap();
    assert_eq!(
        a,
        Some(json!({"text": "req-a"})),
        "same hash, different bytes, own reply"
    );
    assert_eq!(c.cached("coach", 7, b"req-c", 50).await.unwrap(), None);
    assert_eq!(c.cached("writer", 7, b"req-a", 50).await.unwrap(), None);
    assert_eq!(
        c.cached("coach", 7, b"req-a", 100).await.unwrap(),
        None,
        "expired at expires_ms"
    );
    c.cache(entry("coach", 7, b"req-a", 300)).await.unwrap();
    assert!(
        c.cached("coach", 7, b"req-a", 200).await.unwrap().is_some(),
        "put replaces"
    );
    assert_eq!(c.prune_cache(200).await.unwrap(), 1);
    assert_eq!(
        c.cached("coach", 7, b"req-b", 0).await.unwrap(),
        None,
        "pruned"
    );
}

#[tokio::test]
async fn take_expired_deletes_expired_keys_with_the_prefix_oldest_first() {
    let c = InMemResponseCache::default();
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
