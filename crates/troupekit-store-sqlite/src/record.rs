use crate::stores::{check_depth, corrupt, to_sql_int};
use crate::{db, SqliteStore};
use async_trait::async_trait;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{CacheEntry, InteractionRow, InteractionStore, ResponseCache, ToolRow};

/// Encodes one record or cache value, already turned into JSON, refusing
/// values the read path could not decode or that pass `max` bytes.
/// Input: the conversion result, what it is and the byte cap.
/// Output: the bytes.
fn encode(json: serde_json::Result<Value>, what: &str, max: u64) -> Result<Vec<u8>, CoreError> {
    let json = json.map_err(|e| CoreError::Store(format!("cannot encode {what}: {e}")))?;
    check_depth(&json, what)?;
    let bytes = serde_json::to_vec(&json)
        .map_err(|e| CoreError::Store(format!("cannot encode {what}: {e}")))?;
    if bytes.len() as u64 > max {
        return Err(CoreError::TooLarge(format!(
            "{what} is {} bytes, above max_blob_bytes {max}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Maps a failed decode of stored JSON to a corrupt-store error.
/// Input: what was read and the error. Output: the error.
fn not_json(what: &str, e: serde_json::Error) -> CoreError {
    corrupt(format!("{what} is not valid JSON: {e}"))
}

/// Stores a `u64` hash in a SQLite integer by its bits, so every hash fits.
/// Input: the hash. Output: the same 64 bits as `i64`.
fn hash_bits(hash: u64) -> i64 {
    i64::from_ne_bytes(hash.to_ne_bytes())
}

/// Inserts `row_json` keyed by run, step and a third key unless that key
/// is taken. Input: the SQL, its parameters. Output: true when inserted.
fn insert_once(
    conn: &rusqlite::Connection,
    sql: &str,
    run: String,
    step: i64,
    third: rusqlite::types::Value,
    row: Vec<u8>,
) -> Result<bool, CoreError> {
    let inserted = conn
        .execute(sql, params![run, step, third, row])
        .map_err(db)?;
    assert!(inserted <= 1, "one row per key");
    Ok(inserted == 1)
}

#[async_trait]
impl InteractionStore for SqliteStore {
    async fn record_call(&self, row: InteractionRow) -> Result<bool, CoreError> {
        let bytes = encode(
            serde_json::to_value(&row),
            "interaction",
            self.limits().blob_bytes_max,
        )?;
        let step = to_sql_int("step", row.step)?;
        let seq = to_sql_int("seq", row.seq)?;
        let run = row.run_id.to_string();
        self.call(move |conn| {
            insert_once(
                conn,
                "INSERT INTO interaction (run_id, step, seq, row_json) VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
                run,
                step,
                seq.into(),
                bytes,
            )
        })
        .await
    }

    async fn record_tool(&self, row: ToolRow) -> Result<bool, CoreError> {
        let bytes = encode(
            serde_json::to_value(&row),
            "tool interaction",
            self.limits().blob_bytes_max,
        )?;
        let step = to_sql_int("step", row.step)?;
        let run = row.run_id.to_string();
        let call_id = row.call_id.clone();
        self.call(move |conn| {
            insert_once(
                conn,
                "INSERT INTO tool_interaction (run_id, step, call_id, row_json) VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
                run,
                step,
                call_id.into(),
                bytes,
            )
        })
        .await
    }

    async fn interactions(&self, run_id: RunId) -> Result<Vec<InteractionRow>, CoreError> {
        let run = run_id.to_string();
        self.call(move |conn| {
            let mut stmt = conn
                .prepare("SELECT row_json FROM interaction WHERE run_id = ?1 ORDER BY step, seq")
                .map_err(db)?;
            let rows = stmt
                .query_map([&run], |r| r.get::<_, Vec<u8>>(0))
                .map_err(db)?;
            rows.map(|r| {
                serde_json::from_slice(&r.map_err(db)?).map_err(|e| not_json("interaction", e))
            })
            .collect()
        })
        .await
    }

    async fn tool_calls(&self, run_id: RunId) -> Result<Vec<ToolRow>, CoreError> {
        let run = run_id.to_string();
        self.call(move |conn| {
            let mut stmt = conn
                .prepare("SELECT row_json FROM tool_interaction WHERE run_id = ?1 ORDER BY step, call_id")
                .map_err(db)?;
            let rows = stmt.query_map([&run], |r| r.get::<_, Vec<u8>>(0)).map_err(db)?;
            rows.map(|r| serde_json::from_slice(&r.map_err(db)?).map_err(|e| not_json("tool interaction", e))).collect()
        })
        .await
    }

    async fn delete_run(&self, run_id: RunId) -> Result<u64, CoreError> {
        let run = run_id.to_string();
        self.call(move |conn| {
            let tx = crate::stores::immediate(conn)?;
            let calls = tx
                .execute("DELETE FROM interaction WHERE run_id = ?1", [&run])
                .map_err(db)?;
            let tools = tx
                .execute("DELETE FROM tool_interaction WHERE run_id = ?1", [&run])
                .map_err(db)?;
            tx.commit().map_err(db)?;
            Ok(u64::try_from(calls + tools).expect("row count fits in u64"))
        })
        .await
    }
}

#[async_trait]
impl ResponseCache for SqliteStore {
    async fn cached(
        &self,
        scope: &str,
        hash: u64,
        key: &[u8],
        now_ms: i64,
    ) -> Result<Option<Value>, CoreError> {
        let (scope, key) = (scope.to_string(), key.to_vec());
        self.call(move |conn| {
            let bytes: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT reply_json FROM response_cache \
                     WHERE scope = ?1 AND key_hash = ?3 AND key = ?2 AND expires_ms > ?4",
                    params![scope, key, hash_bits(hash), now_ms],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?;
            bytes
                .map(|b| serde_json::from_slice(&b).map_err(|e| not_json("cached reply", e)))
                .transpose()
        })
        .await
    }

    async fn cache(&self, entry: CacheEntry) -> Result<(), CoreError> {
        let max = self.limits().blob_bytes_max;
        let reply = encode(Ok(entry.reply.clone()), "cached reply", max)?;
        let size = entry.key.len() as u64 + reply.len() as u64;
        if size > max {
            return Err(CoreError::TooLarge(format!(
                "cache entry is {size} bytes, above max_blob_bytes {max}"
            )));
        }
        self.call(move |conn| {
            let tx = crate::stores::immediate(conn)?;
            let hash = hash_bits(entry.hash);
            tx.execute(
                "DELETE FROM response_cache WHERE scope = ?1 AND key_hash = ?2 AND key = ?3",
                params![entry.scope, hash, entry.key],
            )
            .map_err(db)?;
            let written = tx
                .execute(
                    "INSERT INTO response_cache (scope, key, key_hash, reply_json, expires_ms) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![entry.scope, entry.key, hash, reply, entry.expires_ms],
                )
                .map_err(db)?;
            assert_eq!(written, 1);
            tx.commit().map_err(db)
        })
        .await
    }

    async fn prune_cache(&self, now_ms: i64) -> Result<u64, CoreError> {
        self.call(move |conn| {
            let removed = conn
                .execute(
                    "DELETE FROM response_cache WHERE expires_ms <= ?1",
                    [now_ms],
                )
                .map_err(db)?;
            Ok(u64::try_from(removed).expect("row count fits in u64"))
        })
        .await
    }

    async fn take_expired(
        &self,
        now_ms: i64,
        prefix: &[u8],
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, CoreError> {
        let prefix = prefix.to_vec();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.call(move |conn| {
            let tx = crate::stores::immediate(conn)?;
            let keys = {
                let mut stmt = tx
                    .prepare_cached(
                        "DELETE FROM response_cache WHERE id IN (\
                         SELECT id FROM response_cache \
                         WHERE expires_ms <= ?1 AND substr(key, 1, ?3) = ?2 \
                         ORDER BY expires_ms, id LIMIT ?4) RETURNING key",
                    )
                    .map_err(db)?;
                let rows = stmt
                    .query_map(params![now_ms, prefix, prefix.len() as i64, limit], |r| {
                        r.get::<_, Vec<u8>>(0)
                    })
                    .map_err(db)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(db)?
            };
            tx.commit().map_err(db)?;
            Ok(keys)
        })
        .await
    }
}
