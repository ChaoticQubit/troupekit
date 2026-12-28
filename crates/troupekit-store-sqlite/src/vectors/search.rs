use super::{
    Cached, IndexState, SqliteVectors, VectorSettings, index_err, read_cached, read_generation,
    refresh, to_id,
};
use crate::db;
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};
use std::collections::HashSet;
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::store::{Filter, KeywordStore, Scored};
use troupekit_index::MAX_K;

const SNAPSHOT_TRIES: usize = 4;

impl SqliteVectors {
    pub(super) async fn search_vector(
        &self,
        query: &[f32],
        k: usize,
        filter: &Filter,
    ) -> Result<Vec<Scored>, CoreError> {
        if query.len() != self.state.dims {
            return Err(CoreError::DimensionMismatch {
                expected: self.state.dims,
                actual: query.len(),
            });
        }
        if !query.iter().all(|v| v.is_finite()) {
            return Err(CoreError::Store("query vector must be finite".into()));
        }
        let settings = read_cached(&self.state).settings.clone();
        check_search(k, filter, &settings)?;
        let state = Arc::clone(&self.state);
        let query = query.to_vec();
        let pairs = filter_pairs(filter);
        self.store
            .call(move |conn| {
                for _ in 0..SNAPSHOT_TRIES {
                    let tx = conn.transaction().map_err(db)?;
                    let generation = read_generation(&tx, &state.name)?;
                    let cached = read_cached(&state);
                    if state.cached.is_poisoned() || cached.stale || cached.generation != generation
                    {
                        drop(cached);
                        drop(tx);
                        refresh(conn, &state)?;
                        continue;
                    }
                    return search_snapshot(&tx, &state, &cached, &query, k, &pairs);
                }
                Err(CoreError::Store(format!(
                    "index changed under {SNAPSHOT_TRIES} searches in a row; try again"
                )))
            })
            .await
    }
}

/// Searches the cached index and reads the hits inside one read
/// transaction whose generation matches the cache, so a hit's score and
/// its text come from the same committed version.
fn search_snapshot(
    tx: &Transaction<'_>,
    state: &IndexState,
    cached: &Cached,
    query: &[f32],
    k: usize,
    pairs: &[(String, String)],
) -> Result<Vec<Scored>, CoreError> {
    let allowed = if pairs.is_empty() {
        None
    } else {
        Some(allowed_keys(tx, &state.name, pairs)?)
    };
    if allowed.as_ref().is_some_and(HashSet::is_empty) {
        return Ok(Vec::new());
    }
    let neighbors = {
        let allow_fn = |id: u64| allowed.as_ref().is_none_or(|set| set.contains(&id));
        let allow: Option<&dyn Fn(u64) -> bool> = if allowed.is_some() {
            Some(&allow_fn)
        } else {
            None
        };
        cached.index.search(query, k, allow).map_err(index_err)?
    };
    let mut stmt = tx
        .prepare_cached("SELECT id, text, meta_json FROM chunk WHERE key = ?1 AND index_name = ?2")
        .map_err(db)?;
    let mut hits = Vec::with_capacity(neighbors.len());
    for neighbor in &neighbors {
        let key = i64::try_from(neighbor.id)
            .map_err(|_| CoreError::Store("index id out of range".into()))?;
        let row: Option<(String, String, String)> = stmt
            .query_row(params![key, state.name], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()
            .map_err(db)?;
        let Some((id, text, meta_json)) = row else {
            continue;
        };
        hits.push(hit(id, text, meta_json, neighbor.score)?);
    }
    assert!(hits.len() <= k, "search returned more than k hits");
    Ok(hits)
}

#[async_trait]
impl KeywordStore for SqliteVectors {
    async fn search_text(
        &self,
        query: &str,
        k: usize,
        filter: &Filter,
    ) -> Result<Vec<Scored>, CoreError> {
        let settings = read_cached(&self.state).settings.clone();
        let chars = query.chars().count();
        if chars > settings.max_query_chars {
            return Err(CoreError::Store(format!(
                "query is {chars} chars, above max_query_chars {}",
                settings.max_query_chars
            )));
        }
        check_search(k, filter, &settings)?;
        let (terms, fts) = fts_query(query);
        if terms.len() > settings.max_query_terms {
            return Err(CoreError::Store(format!(
                "query has {} terms, above max_query_terms {}",
                terms.len(),
                settings.max_query_terms
            )));
        }
        if terms.is_empty() || k == 0 {
            return Ok(Vec::new());
        }
        let name = self.state.name.clone();
        let pairs = filter_pairs(filter);
        self.store
            .call(move |conn| {
                let limit = 3 + 2 * pairs.len();
                let sql = format!(
                    "SELECT c.id, c.text, c.meta_json, -bm25(chunk_fts) AS score \
                     FROM chunk_fts JOIN chunk c ON c.key = chunk_fts.rowid \
                     WHERE chunk_fts MATCH ?1 AND c.index_name = ?2{} \
                     ORDER BY score DESC, c.id ASC LIMIT ?{limit}",
                    meta_clauses("c.key", pairs.len(), 3)
                );
                let mut values: Vec<rusqlite::types::Value> = vec![fts.into(), name.into()];
                for (key, value) in pairs {
                    values.push(key.into());
                    values.push(value.into());
                }
                values.push((k as i64).into());
                let mut stmt = conn.prepare(&sql).map_err(db)?;
                let rows = stmt
                    .query_map(params_from_iter(values), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, f64>(3)?,
                        ))
                    })
                    .map_err(db)?;
                let mut hits = Vec::new();
                for row in rows {
                    let (id, text, meta_json, score) = row.map_err(db)?;
                    hits.push(hit(id, text, meta_json, score as f32)?);
                }
                assert!(hits.len() <= k, "keyword search returned more than k hits");
                assert!(
                    hits.windows(2).all(|w| w[0].score >= w[1].score),
                    "keyword hits sorted by score"
                );
                Ok(hits)
            })
            .await
    }
}

fn hit(id: String, text: String, meta_json: String, score: f32) -> Result<Scored, CoreError> {
    let meta = serde_json::from_str(&meta_json)
        .map_err(|e| CoreError::Store(format!("corrupt store: chunk meta: {e}")))?;
    Ok(Scored {
        id,
        score,
        text,
        meta,
    })
}

fn filter_pairs(filter: &Filter) -> Vec<(String, String)> {
    filter
        .0
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Refuses a `k` above `MAX_K`, then a filter above `max_meta_pairs`.
fn check_search(k: usize, filter: &Filter, settings: &VectorSettings) -> Result<(), CoreError> {
    if k > MAX_K {
        return Err(CoreError::Store(format!(
            "k must be at most {MAX_K}, got {k}"
        )));
    }
    if filter.0.len() > settings.max_meta_pairs {
        return Err(CoreError::Store(format!(
            "filter has {} pairs, above max_meta_pairs {}",
            filter.0.len(),
            settings.max_meta_pairs
        )));
    }
    Ok(())
}

/// Returns the keys of chunks of `name` whose meta has every pair.
/// Values are bound as parameters; only the pair count, at least one,
/// shapes the SQL.
fn allowed_keys(
    conn: &Connection,
    name: &str,
    pairs: &[(String, String)],
) -> Result<HashSet<u64>, CoreError> {
    assert!(!pairs.is_empty(), "an empty filter allows every key");
    let sql = format!(
        "SELECT key FROM chunk WHERE index_name = ?1{}",
        meta_clauses("key", pairs.len(), 2)
    );
    let mut values: Vec<&str> = vec![name];
    for (key, value) in pairs {
        values.push(key);
        values.push(value);
    }
    let mut stmt = conn.prepare(&sql).map_err(db)?;
    let rows = stmt
        .query_map(params_from_iter(values), |row| row.get::<_, i64>(0))
        .map_err(db)?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(to_id(row.map_err(db)?)?);
    }
    Ok(out)
}

/// Builds one `AND <column> IN (...)` clause per filter pair, with the
/// key and value of pair `i` bound at `?first + 2i` and the next number.
/// The SQL text is shaped by the count alone, never by a value.
fn meta_clauses(column: &str, pairs: usize, first: usize) -> String {
    let mut sql = String::new();
    for position in 0..pairs {
        let k = first + 2 * position;
        sql.push_str(&format!(
            " AND {column} IN (SELECT chunk_key FROM chunk_meta WHERE key = ?{k} AND value = ?{})",
            k + 1
        ));
    }
    sql
}

/// Turns caller text into an FTS5 query of plain terms: split on every
/// non-alphanumeric char, lowercased, each term quoted, joined with `OR`.
/// No operator, column filter, prefix or `NEAR` survives. Returns the
/// terms and the query, both empty when no term is left.
fn fts_query(text: &str) -> (Vec<String>, String) {
    let terms: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric() && !is_combining_mark(c))
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(str::to_lowercase)
        .collect();
    let quoted: Vec<String> = terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    (terms, quoted.join(" OR "))
}

/// Tells whether `c` is in a combining diacritical mark block, so a
/// decomposed `e` plus U+0301 stays one term and the unicode61 tokenizer
/// folds it like the composed form.
fn is_combining_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}' | '\u{1AB0}'..='\u{1AFF}' | '\u{1DC0}'..='\u{1DFF}' | '\u{20D0}'..='\u{20FF}' | '\u{FE20}'..='\u{FE2F}')
}

#[cfg(test)]
mod tests {
    use super::fts_query;

    #[test]
    fn fts_query_quotes_plain_terms() {
        assert_eq!(fts_query("NEAR(a b)").1, "\"near\" OR \"a\" OR \"b\"");
        assert_eq!(
            fts_query("text:secret a*").1,
            "\"text\" OR \"secret\" OR \"a\""
        );
        assert_eq!(fts_query("\" ^ * ()").0.len(), 0);
        assert_eq!(fts_query("Café-au-lait").0, ["café", "au", "lait"]);
        assert_eq!(
            fts_query("Re\u{301}sume\u{301} x").0,
            ["re\u{301}sume\u{301}", "x"]
        );
        assert_eq!(fts_query("a \u{301} b").0, ["a", "b"]);
    }
}
