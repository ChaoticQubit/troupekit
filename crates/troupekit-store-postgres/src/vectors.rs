use crate::stores::{corrupt, from_sql_int};
use crate::{BYTEA, INT4_ARRAY, INT8, INT8_ARRAY, PgStore, TEXT, TEXT_ARRAY, pg};
use async_trait::async_trait;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use tokio_postgres::{IsolationLevel, Transaction};
use troupekit_core::error::CoreError;
use troupekit_core::store::{Filter, KeywordStore, Scored, VectorRecord, VectorStore};
use troupekit_index::{MAX_DIMS, MAX_K};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark as unicode_mark;

const NAME_BYTES_MAX: usize = 64;
const ID_BYTES_MAX: usize = 256;
const EMBEDDER_BYTES_MAX: usize = 256;
const MAX_TEXT_BYTES_DEFAULT: usize = 1024 * 1024;
const MAX_META_PAIRS_DEFAULT: usize = 64;
const MAX_META_KEY_BYTES_DEFAULT: usize = 256;
const MAX_META_VALUE_BYTES_DEFAULT: usize = 4096;
const MAX_BATCH_DEFAULT: usize = 10_000;
const MAX_QUERY_TERMS_DEFAULT: usize = 32;
const MAX_QUERY_CHARS_DEFAULT: usize = 2_000;
const HNSW_DIMS_MAX: usize = 2_000;
const HNSW_EF_SEARCH_MIN: usize = 40;
const SCAN_PAGE: i64 = 1_024;
const MODE_PORTABLE: &str = "portable";
const MODE_PGVECTOR: &str = "pgvector";

/// Where an index keeps and searches its vectors. `Auto` picks `Pgvector`
/// when the `vector` extension is installed in the database, else
/// `Portable`. `Pgvector` refuses to open without the extension, naming
/// the SQL to run; troupekit never installs it. `Portable` keeps vectors
/// as bytes and searches them exactly. The mode is fixed when the index
/// is created; a later open keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum VectorMode {
    #[default]
    Auto,
    Portable,
    Pgvector,
}

/// Settings of one Postgres vector index, with the SQLite index's caps as
/// defaults: 1 MiB of text, 64 meta pairs of 256-byte keys and 4 KiB
/// values, 10 000 records per batch, 32 query terms of 2 000 chars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgVectorSettings {
    dims: usize,
    mode: VectorMode,
    embedder: Option<String>,
    max_text_bytes: usize,
    max_meta_pairs: usize,
    max_meta_key_bytes: usize,
    max_meta_value_bytes: usize,
    max_batch: usize,
    max_query_terms: usize,
    max_query_chars: usize,
}

impl PgVectorSettings {
    /// Settings for vectors of `dims` components, every other value at
    /// its default. `PgStore::vectors` refuses 0 and anything above
    /// 65 536. Output: the settings.
    pub fn new(dims: usize) -> Self {
        Self {
            dims,
            mode: VectorMode::Auto,
            embedder: None,
            max_text_bytes: MAX_TEXT_BYTES_DEFAULT,
            max_meta_pairs: MAX_META_PAIRS_DEFAULT,
            max_meta_key_bytes: MAX_META_KEY_BYTES_DEFAULT,
            max_meta_value_bytes: MAX_META_VALUE_BYTES_DEFAULT,
            max_batch: MAX_BATCH_DEFAULT,
            max_query_terms: MAX_QUERY_TERMS_DEFAULT,
            max_query_chars: MAX_QUERY_CHARS_DEFAULT,
        }
    }

    /// Sets where vectors are kept. Defaults to `VectorMode::Auto`.
    /// Output: the settings.
    pub fn with_mode(mut self, mode: VectorMode) -> Self {
        self.mode = mode;
        self
    }

    /// Names the embedder the vectors come from. An index built with one
    /// embedder refuses to open with another. Output: the settings.
    pub fn with_embedder(mut self, id: impl Into<String>) -> Self {
        self.embedder = Some(id.into());
        self
    }

    /// Sets the largest record text, in bytes. Output: the settings.
    pub fn with_max_text_bytes(mut self, bytes: usize) -> Self {
        self.max_text_bytes = bytes;
        self
    }

    /// Sets how many meta pairs a record or a filter has at most.
    /// Output: the settings.
    pub fn with_max_meta_pairs(mut self, pairs: usize) -> Self {
        self.max_meta_pairs = pairs;
        self
    }

    /// Sets the largest meta key, in bytes. Output: the settings.
    pub fn with_max_meta_key_bytes(mut self, bytes: usize) -> Self {
        self.max_meta_key_bytes = bytes;
        self
    }

    /// Sets the largest meta value, in bytes. Output: the settings.
    pub fn with_max_meta_value_bytes(mut self, bytes: usize) -> Self {
        self.max_meta_value_bytes = bytes;
        self
    }

    /// Sets how many records one `upsert` takes at most.
    /// Output: the settings.
    pub fn with_max_batch(mut self, records: usize) -> Self {
        self.max_batch = records;
        self
    }

    /// Sets how many terms a keyword query has at most.
    /// Output: the settings.
    pub fn with_max_query_terms(mut self, terms: usize) -> Self {
        self.max_query_terms = terms;
        self
    }

    /// Sets how many chars a keyword query has at most.
    /// Output: the settings.
    pub fn with_max_query_chars(mut self, chars: usize) -> Self {
        self.max_query_chars = chars;
        self
    }
}

/// How an open index reaches its vectors: exact search over bytes, or a
/// pgvector table whose type and operators live in schema `ext`, quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Backing {
    Portable,
    Pgvector { ext: String },
}

/// One named vector index in a Postgres store. Implements `VectorStore`
/// (cosine similarity, exact in portable mode and for filtered searches;
/// approximate HNSW in pgvector mode when the search has no filter and
/// `dims` is at most 2 000, so a true neighbour can be missed) and
/// `KeywordStore` (BM25 with the same formula as SQLite FTS5).
#[derive(Clone)]
pub struct PgVectors {
    store: PgStore,
    id: i64,
    name: String,
    settings: PgVectorSettings,
    backing: Backing,
}

impl std::fmt::Debug for PgVectors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgVectors")
            .field("name", &self.name)
            .field("dims", &self.settings.dims)
            .field(
                "pgvector",
                &matches!(self.backing, Backing::Pgvector { .. }),
            )
            .finish_non_exhaustive()
    }
}

/// Quotes `name` as a Postgres identifier, doubling any `"` inside.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn check_name(name: &str) -> Result<(), CoreError> {
    let ok = (1..=NAME_BYTES_MAX).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if ok {
        return Ok(());
    }
    Err(CoreError::Store(format!(
        "vector index name must match [a-z0-9_]{{1,{NAME_BYTES_MAX}}}"
    )))
}

fn check_settings(s: &PgVectorSettings) -> Result<(), CoreError> {
    if s.dims == 0 || s.dims > MAX_DIMS {
        return Err(CoreError::Store(format!(
            "dims must be 1 to {MAX_DIMS}, got {}",
            s.dims
        )));
    }
    for (field, value) in [
        ("max_text_bytes", s.max_text_bytes),
        ("max_meta_pairs", s.max_meta_pairs),
        ("max_meta_key_bytes", s.max_meta_key_bytes),
        ("max_meta_value_bytes", s.max_meta_value_bytes),
        ("max_batch", s.max_batch),
        ("max_query_terms", s.max_query_terms),
        ("max_query_chars", s.max_query_chars),
    ] {
        if value == 0 {
            return Err(CoreError::Store(format!("{field} must be at least 1")));
        }
    }
    if let Some(id) = &s.embedder {
        if id.is_empty() || id.len() > EMBEDDER_BYTES_MAX || id.contains('\0') {
            return Err(CoreError::Store(format!(
                "embedder id must be 1 to {EMBEDDER_BYTES_MAX} bytes without NUL"
            )));
        }
    }
    Ok(())
}

/// Refuses text Postgres `text` and `jsonb` cannot hold. Input: the
/// value and what it is. Output: `Ok`, or `CoreError::Store`.
fn no_nul(value: &str, what: &str) -> Result<(), CoreError> {
    if value.contains('\0') {
        return Err(CoreError::Store(format!(
            "{what} holds a NUL char, which Postgres text cannot store"
        )));
    }
    Ok(())
}

fn check_records(records: &[VectorRecord], s: &PgVectorSettings) -> Result<(), CoreError> {
    if records.len() > s.max_batch {
        return Err(CoreError::Store(format!(
            "batch of {} records, above max_batch {}",
            records.len(),
            s.max_batch
        )));
    }
    for (position, record) in records.iter().enumerate() {
        if record.id.is_empty() || record.id.len() > ID_BYTES_MAX {
            return Err(CoreError::Store(format!(
                "record {position}: id must be 1 to {ID_BYTES_MAX} bytes"
            )));
        }
        if record.vector.len() != s.dims {
            return Err(CoreError::DimensionMismatch {
                expected: s.dims,
                actual: record.vector.len(),
            });
        }
        if record.vector.iter().any(|x| !x.is_finite()) {
            return Err(CoreError::Store(format!(
                "record {position}: vector has a non-finite component"
            )));
        }
        if record.text.len() > s.max_text_bytes {
            return Err(CoreError::Store(format!(
                "record {position}: text is {} bytes, above max_text_bytes {}",
                record.text.len(),
                s.max_text_bytes
            )));
        }
        if record.meta.len() > s.max_meta_pairs {
            return Err(CoreError::Store(format!(
                "record {position}: {} meta pairs, above max_meta_pairs {}",
                record.meta.len(),
                s.max_meta_pairs
            )));
        }
        no_nul(&record.id, &format!("record {position}: id"))?;
        no_nul(&record.text, &format!("record {position}: text"))?;
        for (key, value) in &record.meta {
            if key.is_empty() || key.len() > s.max_meta_key_bytes {
                return Err(CoreError::Store(format!(
                    "record {position}: meta key must be 1 to {} bytes",
                    s.max_meta_key_bytes
                )));
            }
            if value.len() > s.max_meta_value_bytes {
                return Err(CoreError::Store(format!(
                    "record {position}: meta value above {} bytes",
                    s.max_meta_value_bytes
                )));
            }
            no_nul(key, &format!("record {position}: meta key"))?;
            no_nul(value, &format!("record {position}: meta value"))?;
        }
    }
    Ok(())
}

/// Checks `k` and the filter of a search and returns the filter as the
/// JSON text `@>` takes. Output: the JSON, or `CoreError::Store`.
fn check_search(k: usize, filter: &Filter, s: &PgVectorSettings) -> Result<String, CoreError> {
    if k > MAX_K {
        return Err(CoreError::Store(format!(
            "k must be at most {MAX_K}, got {k}"
        )));
    }
    if filter.0.len() > s.max_meta_pairs {
        return Err(CoreError::Store(format!(
            "filter has {} pairs, above max_meta_pairs {}",
            filter.0.len(),
            s.max_meta_pairs
        )));
    }
    for (key, value) in &filter.0 {
        no_nul(key, "filter key")?;
        no_nul(value, "filter value")?;
    }
    serde_json::to_string(&filter.0).map_err(|e| CoreError::Store(format!("filter: {e}")))
}

/// Tells whether `c` is in a combining diacritical mark block, the same
/// blocks the SQLite store keeps inside a query term.
fn is_combining_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}' | '\u{1AB0}'..='\u{1AFF}' | '\u{1DC0}'..='\u{1DFF}' | '\u{20D0}'..='\u{20FF}' | '\u{FE20}'..='\u{FE2F}')
}

/// Splits `text` into keyword tokens the way the SQLite store's
/// `unicode61 remove_diacritics 2` tokenizer does for Latin text: runs of
/// alphanumeric chars and combining marks, decomposed, marks dropped,
/// lowercased. Non-Latin scripts are close, not equal. Output: the tokens
/// in order, repeats kept.
pub(crate) fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && !is_combining_mark(c))
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| {
            t.nfd()
                .filter(|c| !unicode_mark(*c))
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// Counts each distinct token of `text`. Output: the terms in byte
/// order with their counts, and the token total the BM25 length uses.
fn term_counts(text: &str) -> Result<(Vec<String>, Vec<i32>, i32), CoreError> {
    let all = tokens(text);
    let total = i32::try_from(all.len())
        .map_err(|_| CoreError::Store("text has more than i32::MAX tokens".into()))?;
    let mut counts: BTreeMap<String, i32> = BTreeMap::new();
    for token in all {
        *counts.entry(token).or_insert(0) += 1;
    }
    let (terms, tfs) = counts.into_iter().unzip();
    Ok((terms, tfs, total))
}

/// Encodes a vector as little-endian f32 bytes, `4 * len` long.
fn encode(vector: &[f32]) -> Vec<u8> {
    vector.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Decodes `bytes` back into a vector of `dims` components.
/// Output: the vector, or `corrupt store` for a wrong length.
fn decode(bytes: &[u8], dims: usize) -> Result<Vec<f32>, CoreError> {
    if bytes.len() != dims * 4 {
        return Err(corrupt(format!(
            "vector is {} bytes, not {}",
            bytes.len(),
            dims * 4
        )));
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect())
}

/// Writes `vector` in pgvector's text form, `[x,y,...]`.
fn vector_text(vector: &[f32]) -> String {
    assert!(vector.iter().all(|x| x.is_finite()));
    let parts: Vec<String> = vector.iter().map(f32::to_string).collect();
    format!("[{}]", parts.join(","))
}

/// Cosine of `query`, whose norm is `query_norm`, against `v`, with sums
/// in f64 like the SQLite brute-force index. Output: -1.0..=1.0, or 0.0
/// when either vector is all zeros.
fn cosine(query: &[f32], query_norm: f64, v: &[f32]) -> f32 {
    assert_eq!(query.len(), v.len());
    let (mut dot, mut norm) = (0f64, 0f64);
    for (a, b) in query.iter().zip(v) {
        dot += f64::from(*a) * f64::from(*b);
        norm += f64::from(*b) * f64::from(*b);
    }
    if query_norm == 0.0 || norm == 0.0 {
        return 0.0;
    }
    (dot / (query_norm * norm.sqrt())).clamp(-1.0, 1.0) as f32
}

/// A candidate in the top-k heap: higher score first, then lower key.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Ranked {
    score: f32,
    key: i64,
}

impl Eq for Ranked {}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.key.cmp(&self.key))
    }
}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Reads the schema the `vector` extension lives in, quoted, or `None`
/// when it is not installed in this database.
async fn pgvector_schema(tx: &Transaction<'_>) -> Result<Option<String>, CoreError> {
    let rows = tx
        .query_typed(
            "SELECT n.nspname FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
             WHERE e.extname = 'vector'",
            &[],
        )
        .await
        .map_err(pg)?;
    assert!(rows.len() <= 1);
    rows.first()
        .map(|r| r.try_get::<_, String>(0).map(|n| quote_ident(&n)))
        .transpose()
        .map_err(pg)
}

impl PgStore {
    /// Opens the vector index `name`, creating it with `settings` the first
    /// time. A later open must give the same `dims`, and an embedder that
    /// matches the stored one; the stored mode is kept. Output: the index,
    /// or `CoreError::Store`, or `DimensionMismatch` for other `dims`.
    pub async fn vectors(
        &self,
        name: &str,
        settings: PgVectorSettings,
    ) -> Result<PgVectors, CoreError> {
        check_name(name)?;
        check_settings(&settings)?;
        let s = self.schema();
        let dims = i64::try_from(settings.dims).expect("dims bounded by MAX_DIMS");
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let lock = format!("troupekit-vectors:{}:{name}", self.schema_name());
        tx.query_typed(
            "SELECT pg_advisory_xact_lock(hashtext($1))",
            &[(&lock, TEXT)],
        )
        .await
        .map_err(pg)?;
        let ext = pgvector_schema(&tx).await?;
        let row = tx
            .query_typed(
                &format!(
                    "SELECT id, dims::bigint, mode, embedder FROM {s}.vector_index WHERE name = $1"
                ),
                &[(&name, TEXT)],
            )
            .await
            .map_err(pg)?;
        assert!(row.len() <= 1);
        let (id, mode) = match row.first() {
            Some(row) => {
                let id: i64 = row.try_get(0).map_err(pg)?;
                let stored_dims: i64 = row.try_get(1).map_err(pg)?;
                let mode: String = row.try_get(2).map_err(pg)?;
                let embedder: Option<String> = row.try_get(3).map_err(pg)?;
                if stored_dims != dims {
                    return Err(CoreError::DimensionMismatch {
                        expected: usize::try_from(stored_dims).unwrap_or(0),
                        actual: settings.dims,
                    });
                }
                match (embedder.as_deref(), settings.embedder.as_deref()) {
                    (Some(stored), Some(wanted)) if stored != wanted => {
                        return Err(CoreError::Store(format!(
                            "vector index `{name}` was built with embedder `{stored}`, not `{wanted}`: \
                             re-ingest the documents into a new index name"
                        )));
                    }
                    (None, Some(wanted)) => {
                        tx.execute_typed(
                            &format!("UPDATE {s}.vector_index SET embedder = $2 WHERE id = $1"),
                            &[(&id, INT8), (&wanted, TEXT)],
                        )
                        .await
                        .map_err(pg)?;
                    }
                    _ => {}
                }
                (id, mode)
            }
            None => {
                let mode = match (settings.mode, &ext) {
                    (VectorMode::Portable, _) | (VectorMode::Auto, None) => MODE_PORTABLE,
                    (VectorMode::Pgvector | VectorMode::Auto, Some(_)) => MODE_PGVECTOR,
                    (VectorMode::Pgvector, None) => return Err(missing_extension()),
                };
                let id: i64 = tx
                    .query_typed_one(
                        &format!(
                            "INSERT INTO {s}.vector_index (name, dims, mode, embedder) \
                             VALUES ($1, $2::bigint::integer, $3, $4) RETURNING id"
                        ),
                        &[
                            (&name, TEXT),
                            (&dims, INT8),
                            (&mode, TEXT),
                            (&settings.embedder, TEXT),
                        ],
                    )
                    .await
                    .map_err(pg)?
                    .try_get(0)
                    .map_err(pg)?;
                (id, mode.to_string())
            }
        };
        let backing = match (mode.as_str(), ext) {
            (MODE_PORTABLE, _) => Backing::Portable,
            (MODE_PGVECTOR, Some(ext)) => {
                tx.batch_execute(&format!(
                    "CREATE TABLE IF NOT EXISTS {s}.chunk_vec_{id} (\
                         key bigint PRIMARY KEY REFERENCES {s}.chunk (key) ON DELETE CASCADE, \
                         embedding {ext}.vector({dims}) NOT NULL)"
                ))
                .await
                .map_err(pg)?;
                if settings.dims <= HNSW_DIMS_MAX {
                    tx.batch_execute(&format!(
                        "CREATE INDEX IF NOT EXISTS chunk_vec_{id}_hnsw ON {s}.chunk_vec_{id} \
                         USING hnsw (embedding {ext}.vector_cosine_ops)"
                    ))
                    .await
                    .map_err(pg)?;
                }
                Backing::Pgvector { ext }
            }
            (MODE_PGVECTOR, None) => return Err(missing_extension()),
            (other, _) => return Err(corrupt(format!("vector index mode {other:?}"))),
        };
        tx.commit().await.map_err(pg)?;
        Ok(PgVectors {
            store: self.clone(),
            id,
            name: name.to_string(),
            settings,
            backing,
        })
    }
}

fn missing_extension() -> CoreError {
    CoreError::Store(
        "the pgvector extension is not installed in this database; \
         an administrator runs CREATE EXTENSION vector; troupekit never installs it"
            .into(),
    )
}

impl PgVectors {
    /// Returns how many records the index holds. Read only.
    pub async fn len(&self) -> Result<usize, CoreError> {
        let rows = self
            .store
            .one(
                &format!(
                    "SELECT docs FROM {}.vector_index WHERE id = $1",
                    self.store.schema()
                ),
                &[(&self.id, INT8)],
                true,
            )
            .await?;
        assert_eq!(rows.len(), 1, "an open index keeps its row");
        let docs = from_sql_int("docs", rows[0].try_get(0).map_err(pg)?)?;
        usize::try_from(docs).map_err(|_| corrupt(format!("docs {docs}")))
    }

    /// Tells whether the index holds no record. Read only.
    pub async fn is_empty(&self) -> Result<bool, CoreError> {
        Ok(self.len().await? == 0)
    }

    /// Reads the id, text and meta of `keys` and pairs them with their
    /// scores, in the order of `ranked`. A key deleted meanwhile is left
    /// out. Input: the transaction and the ranked keys.
    async fn hits(
        &self,
        tx: &Transaction<'_>,
        ranked: &[Ranked],
    ) -> Result<Vec<Scored>, CoreError> {
        let keys: Vec<i64> = ranked.iter().map(|r| r.key).collect();
        let rows = tx
            .query_typed(
                &format!(
                    "SELECT key, id, text, meta::text FROM {}.chunk WHERE key = ANY($1)",
                    self.store.schema()
                ),
                &[(&keys, INT8_ARRAY)],
            )
            .await
            .map_err(pg)?;
        let mut by_key = HashMap::with_capacity(rows.len());
        for row in rows {
            let key: i64 = row.try_get(0).map_err(pg)?;
            let id: String = row.try_get(1).map_err(pg)?;
            let text: String = row.try_get(2).map_err(pg)?;
            let meta: String = row.try_get(3).map_err(pg)?;
            let meta: BTreeMap<String, String> =
                serde_json::from_str(&meta).map_err(|e| corrupt(format!("chunk meta: {e}")))?;
            by_key.insert(key, (id, text, meta));
        }
        Ok(ranked
            .iter()
            .filter_map(|r| {
                by_key.remove(&r.key).map(|(id, text, meta)| Scored {
                    id,
                    score: r.score,
                    text,
                    meta,
                })
            })
            .collect())
    }

    /// Exact cosine search over the stored bytes, read in pages of 1 024
    /// rows by key inside one snapshot, keeping only the best `k`.
    async fn search_portable(
        &self,
        tx: &Transaction<'_>,
        query: &[f32],
        k: usize,
        filter: &str,
    ) -> Result<Vec<Ranked>, CoreError> {
        let s = self.store.schema();
        let norm = query
            .iter()
            .map(|x| f64::from(*x) * f64::from(*x))
            .sum::<f64>()
            .sqrt();
        let mut best: BinaryHeap<Reverse<Ranked>> = BinaryHeap::with_capacity(k + 1);
        let mut after = 0i64;
        loop {
            let rows = tx
                .query_typed(
                    &format!(
                        "SELECT key, vector FROM {s}.chunk WHERE index_id = $1 AND key > $2 \
                         AND meta @> $3::jsonb ORDER BY key LIMIT $4"
                    ),
                    &[
                        (&self.id, INT8),
                        (&after, INT8),
                        (&filter, TEXT),
                        (&SCAN_PAGE, INT8),
                    ],
                )
                .await
                .map_err(pg)?;
            for row in &rows {
                let key: i64 = row.try_get(0).map_err(pg)?;
                let bytes: Vec<u8> = row.try_get(1).map_err(pg)?;
                assert!(key > after, "pages advance by key");
                after = key;
                let score = cosine(query, norm, &decode(&bytes, self.settings.dims)?);
                best.push(Reverse(Ranked { score, key }));
                if best.len() > k {
                    best.pop();
                }
            }
            if (rows.len() as i64) < SCAN_PAGE {
                break;
            }
        }
        let mut ranked: Vec<Ranked> = best.into_iter().map(|Reverse(r)| r).collect();
        ranked.sort_by(|a, b| b.cmp(a));
        Ok(ranked)
    }

    /// Cosine search through pgvector. Without a filter the HNSW index
    /// serves it, which is approximate: it reads the `max(k, 40)` nearest
    /// candidates the index finds, the same number `hnsw.ef_search` makes
    /// it visit, and ranks them by score then lower key, so ties among the
    /// candidates break as on SQLite, but a true neighbour the index misses
    /// is not returned. With a filter it orders by an expression the index
    /// cannot serve, an exact scan of the rows the filter keeps.
    async fn search_pgvector(
        &self,
        tx: &Transaction<'_>,
        ext: &str,
        query: &[f32],
        k: usize,
        filter: &Filter,
        filter_json: &str,
    ) -> Result<Vec<Ranked>, CoreError> {
        let s = self.store.schema();
        let id = self.id;
        let q = vector_text(query);
        let limit = i64::try_from(k).expect("k bounded by MAX_K");
        let distance = format!("(v.embedding OPERATOR({ext}.<=>) $1::text::{ext}.vector)");
        let rows = if filter.0.is_empty() {
            let ef = k.max(HNSW_EF_SEARCH_MIN);
            assert!(ef <= MAX_K.max(HNSW_EF_SEARCH_MIN));
            tx.batch_execute(&format!("SET LOCAL hnsw.ef_search = {ef}"))
                .await
                .map_err(pg)?;
            let candidates = i64::try_from(ef).expect("ef bounded by MAX_K");
            tx.query_typed(
                &format!(
                    "SELECT v.key, {distance}::float8 FROM {s}.chunk_vec_{id} v \
                     ORDER BY v.embedding OPERATOR({ext}.<=>) $1::text::{ext}.vector LIMIT $2"
                ),
                &[(&q, TEXT), (&candidates, INT8)],
            )
            .await
            .map_err(pg)?
        } else {
            tx.query_typed(
                &format!(
                    "SELECT v.key, {distance}::float8 AS d FROM {s}.chunk_vec_{id} v \
                     JOIN {s}.chunk c ON c.key = v.key WHERE c.meta @> $3::jsonb \
                     ORDER BY {distance} + 0, v.key LIMIT $2"
                ),
                &[(&q, TEXT), (&limit, INT8), (&filter_json, TEXT)],
            )
            .await
            .map_err(pg)?
        };
        let mut ranked = Vec::with_capacity(rows.len());
        for row in rows {
            let key: i64 = row.try_get(0).map_err(pg)?;
            let d: f64 = row.try_get(1).map_err(pg)?;
            let score = if d.is_nan() {
                0.0
            } else {
                (1.0 - d).clamp(-1.0, 1.0) as f32
            };
            ranked.push(Ranked { score, key });
        }
        ranked.sort_by(|a, b| b.cmp(a));
        ranked.truncate(k);
        Ok(ranked)
    }
}

#[async_trait]
impl VectorStore for PgVectors {
    fn dims(&self) -> usize {
        self.settings.dims
    }

    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), CoreError> {
        check_records(&records, &self.settings)?;
        if records.is_empty() {
            return Ok(());
        }
        let s = self.store.schema();
        let id = self.id;
        let mut client = self.store.client().await?;
        let tx = self
            .store
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let head = tx
            .query_typed_one(
                &format!("SELECT docs, tokens FROM {s}.vector_index WHERE id = $1 FOR UPDATE"),
                &[(&id, INT8)],
            )
            .await
            .map_err(pg)?;
        let mut docs: i64 = head.try_get(0).map_err(pg)?;
        let mut total: i64 = head.try_get(1).map_err(pg)?;
        for record in &records {
            let meta = serde_json::to_string(&record.meta)
                .map_err(|e| CoreError::Store(format!("chunk meta: {e}")))?;
            let bytes = encode(&record.vector);
            let (terms, tfs, count) = term_counts(&record.text)?;
            let old = tx
                .query_typed(
                    &format!("SELECT key, tokens FROM {s}.chunk WHERE index_id = $1 AND id = $2"),
                    &[(&id, INT8), (&record.id, TEXT)],
                )
                .await
                .map_err(pg)?;
            assert!(old.len() <= 1);
            let key: i64 = match old.first() {
                Some(row) => {
                    let key: i64 = row.try_get(0).map_err(pg)?;
                    let old_count: i32 = row.try_get(1).map_err(pg)?;
                    tx.execute_typed(
                        &format!(
                            "UPDATE {s}.chunk SET text = $2, meta = $3::jsonb, vector = $4, \
                             tokens = $5::bigint::integer WHERE key = $1"
                        ),
                        &[
                            (&key, INT8),
                            (&record.text, TEXT),
                            (&meta, TEXT),
                            (&bytes, BYTEA),
                            (&i64::from(count), INT8),
                        ],
                    )
                    .await
                    .map_err(pg)?;
                    tx.execute_typed(
                        &format!("DELETE FROM {s}.chunk_term WHERE key = $1"),
                        &[(&key, INT8)],
                    )
                    .await
                    .map_err(pg)?;
                    total = total - i64::from(old_count) + i64::from(count);
                    key
                }
                None => {
                    docs += 1;
                    total += i64::from(count);
                    tx.query_typed_one(
                        &format!(
                            "INSERT INTO {s}.chunk (index_id, id, text, meta, vector, tokens) \
                             VALUES ($1, $2, $3, $4::jsonb, $5, $6::bigint::integer) RETURNING key"
                        ),
                        &[
                            (&id, INT8),
                            (&record.id, TEXT),
                            (&record.text, TEXT),
                            (&meta, TEXT),
                            (&bytes, BYTEA),
                            (&i64::from(count), INT8),
                        ],
                    )
                    .await
                    .map_err(pg)?
                    .try_get(0)
                    .map_err(pg)?
                }
            };
            if !terms.is_empty() {
                tx.execute_typed(
                    &format!(
                        "INSERT INTO {s}.chunk_term (key, term, tf) \
                         SELECT $1, t, f FROM unnest($2::text[], $3::integer[]) AS u(t, f)"
                    ),
                    &[(&key, INT8), (&terms, TEXT_ARRAY), (&tfs, INT4_ARRAY)],
                )
                .await
                .map_err(pg)?;
            }
            if let Backing::Pgvector { ext } = &self.backing {
                let text = vector_text(&record.vector);
                tx.execute_typed(
                    &format!(
                        "INSERT INTO {s}.chunk_vec_{id} (key, embedding) VALUES ($1, $2::text::{ext}.vector) \
                         ON CONFLICT (key) DO UPDATE SET embedding = excluded.embedding"
                    ),
                    &[(&key, INT8), (&text, TEXT)],
                )
                .await
                .map_err(pg)?;
            }
        }
        assert!(docs >= 0 && total >= 0, "stats never go negative");
        let updated = tx
            .execute_typed(
                &format!("UPDATE {s}.vector_index SET docs = $2, tokens = $3 WHERE id = $1"),
                &[(&id, INT8), (&docs, INT8), (&total, INT8)],
            )
            .await
            .map_err(pg)?;
        assert_eq!(updated, 1);
        tx.commit().await.map_err(pg)
    }

    async fn search(
        &self,
        query: &[f32],
        k: usize,
        filter: &Filter,
    ) -> Result<Vec<Scored>, CoreError> {
        if query.len() != self.settings.dims {
            return Err(CoreError::DimensionMismatch {
                expected: self.settings.dims,
                actual: query.len(),
            });
        }
        if !query.iter().all(|v| v.is_finite()) {
            return Err(CoreError::Store("query vector must be finite".into()));
        }
        let filter_json = check_search(k, filter, &self.settings)?;
        if k == 0 {
            return Ok(Vec::new());
        }
        let mut client = self.store.client().await?;
        let tx = self
            .store
            .begin(&mut client, IsolationLevel::RepeatableRead, true)
            .await?;
        let ranked = match &self.backing {
            Backing::Portable => self.search_portable(&tx, query, k, &filter_json).await?,
            Backing::Pgvector { ext } => {
                self.search_pgvector(&tx, ext, query, k, filter, &filter_json)
                    .await?
            }
        };
        let hits = self.hits(&tx, &ranked).await?;
        tx.commit().await.map_err(pg)?;
        assert!(hits.len() <= k, "search returned more than k hits");
        assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
        Ok(hits)
    }
}

#[async_trait]
impl KeywordStore for PgVectors {
    async fn search_text(
        &self,
        query: &str,
        k: usize,
        filter: &Filter,
    ) -> Result<Vec<Scored>, CoreError> {
        let chars = query.chars().count();
        if chars > self.settings.max_query_chars {
            return Err(CoreError::Store(format!(
                "query is {chars} chars, above max_query_chars {}",
                self.settings.max_query_chars
            )));
        }
        let filter_json = check_search(k, filter, &self.settings)?;
        let terms = tokens(query);
        if terms.len() > self.settings.max_query_terms {
            return Err(CoreError::Store(format!(
                "query has {} terms, above max_query_terms {}",
                terms.len(),
                self.settings.max_query_terms
            )));
        }
        if terms.is_empty() || k == 0 {
            return Ok(Vec::new());
        }
        let s = self.store.schema();
        let limit = i64::try_from(k).expect("k bounded by MAX_K");
        let rows = self
            .store
            .one(
                &format!(
                    "WITH q AS (SELECT term FROM unnest($2::text[]) AS term), \
                     stats AS (SELECT docs::float8 AS n_docs, \
                         CASE WHEN docs = 0 THEN 1::float8 ELSE tokens::float8 / docs::float8 END AS avgdl \
                         FROM {s}.vector_index WHERE id = $1), \
                     df AS (SELECT q.term, (SELECT count(*)::float8 FROM {s}.chunk_term t \
                         JOIN {s}.chunk c ON c.key = t.key WHERE c.index_id = $1 AND t.term = q.term) AS n FROM q), \
                     idf AS (SELECT df.term, CASE \
                         WHEN ln((stats.n_docs - df.n + 0.5::float8) / (df.n + 0.5::float8)) <= 0::float8 THEN 1e-6::float8 \
                         ELSE ln((stats.n_docs - df.n + 0.5::float8) / (df.n + 0.5::float8)) END AS w \
                         FROM df CROSS JOIN stats) \
                     SELECT c.id, c.text, c.meta::text, sum(idf.w * (t.tf::float8 * 2.2::float8) / \
                         (t.tf::float8 + 1.2::float8 * (0.25::float8 + 0.75::float8 * c.tokens::float8 / stats.avgdl)))::float8 AS score \
                     FROM idf JOIN {s}.chunk_term t ON t.term = idf.term \
                     JOIN {s}.chunk c ON c.key = t.key CROSS JOIN stats \
                     WHERE c.index_id = $1 AND c.meta @> $3::jsonb \
                     GROUP BY c.key, c.id, c.text, c.meta \
                     ORDER BY score DESC, c.id COLLATE \"C\" ASC LIMIT $4"
                ),
                &[(&self.id, INT8), (&terms, TEXT_ARRAY), (&filter_json, TEXT), (&limit, INT8)],
                true,
            )
            .await?;
        let mut hits = Vec::with_capacity(rows.len());
        for row in rows {
            let id: String = row.try_get(0).map_err(pg)?;
            let text: String = row.try_get(1).map_err(pg)?;
            let meta: String = row.try_get(2).map_err(pg)?;
            let score: f64 = row.try_get(3).map_err(pg)?;
            let meta: BTreeMap<String, String> =
                serde_json::from_str(&meta).map_err(|e| corrupt(format!("chunk meta: {e}")))?;
            hits.push(Scored {
                id,
                score: score as f32,
                text,
                meta,
            });
        }
        assert!(hits.len() <= k, "keyword search returned more than k hits");
        assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_fold_case_and_diacritics_and_keep_repeats() {
        assert_eq!(
            tokens("Café, CAFE! naïve-e\u{301}t\u{e9} 42"),
            ["cafe", "cafe", "naive", "ete", "42"].map(String::from)
        );
        assert!(tokens("  -- !! ").is_empty());
        let (terms, tfs, total) = term_counts("b a b").unwrap();
        assert_eq!(
            (terms, tfs, total),
            (vec!["a".to_string(), "b".to_string()], vec![1, 2], 3)
        );
    }

    #[test]
    fn vectors_round_trip_and_score_like_the_brute_index() {
        let v = [1.5f32, -2.0, 0.25];
        assert_eq!(decode(&encode(&v), 3).unwrap(), v);
        assert!(decode(&encode(&v), 4).is_err());
        assert_eq!(vector_text(&[1.0, -0.5]), "[1,-0.5]");
        let norm = (1.5f64 * 1.5 + 4.0 + 0.0625).sqrt();
        assert!((cosine(&v, norm, &v) - 1.0).abs() < 1e-6);
        assert_eq!(cosine(&v, norm, &[0.0, 0.0, 0.0]), 0.0);
    }

    #[test]
    fn ranking_prefers_higher_scores_then_lower_keys() {
        let mut r = [
            Ranked { score: 0.5, key: 9 },
            Ranked { score: 0.9, key: 3 },
            Ranked { score: 0.5, key: 2 },
        ];
        r.sort_by(|a, b| b.cmp(a));
        assert_eq!(r.iter().map(|x| x.key).collect::<Vec<_>>(), [3, 2, 9]);
    }

    #[test]
    fn bad_names_records_and_filters_are_refused() {
        assert!(check_name("docs_1").is_ok());
        for bad in ["", "Docs", "a-b", &"a".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        let s = PgVectorSettings::new(2);
        let rec = |text: &str| VectorRecord {
            id: "a".into(),
            vector: vec![0.0, 1.0],
            text: text.into(),
            meta: BTreeMap::new(),
        };
        assert!(check_records(&[rec("ok")], &s).is_ok());
        assert!(
            check_records(&[rec("a\0b")], &s)
                .unwrap_err()
                .to_string()
                .contains("NUL")
        );
        let mut nan = rec("x");
        nan.vector[0] = f32::NAN;
        assert!(check_records(&[nan], &s).is_err());
        let filter = Filter(BTreeMap::from([("k".to_string(), "v\0".to_string())]));
        assert!(check_search(1, &filter, &s).is_err());
        assert!(check_search(MAX_K + 1, &Filter::default(), &s).is_err());
        assert_eq!(check_search(1, &Filter::default(), &s).unwrap(), "{}");
    }
}
