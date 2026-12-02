//! Vector indexes for Troupekit: exact brute force and approximate HNSW,
//! with f32, f16 or i8 vectors in memory.
//!
//! The crate is sync and pure: no I/O, no async. A store persists the
//! vectors and the opaque pages an index emits through
//! [`VectorIndex::take_changes`], and hands both back to
//! [`VectorIndex::restore`] on open. `troupekit-store-sqlite` does this
//! for its named vector indexes; the `troupekit` facade re-exports the
//! settings types behind its `knowledge` feature. Depend on this crate
//! directly only to search vectors in memory or to back an index with
//! another store. It has no feature flags.
//!
//! # Examples
//!
//! ```
//! use troupekit_index::{IndexKind, Quantization, new_index};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut index = new_index(&IndexKind::BruteForce, 3, Quantization::F32)?;
//! index.insert(1, &[1.0, 0.0, 0.0])?;
//! index.insert(2, &[0.0, 1.0, 0.0])?;
//!
//! let hits = index.search(&[0.9, 0.1, 0.0], 1, None)?;
//! assert_eq!(hits.len(), 1);
//! assert_eq!(hits[0].id, 1);
//! # Ok(())
//! # }
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

mod brute;
mod hnsw;
mod page;
mod quant;
mod rng;

use std::fmt;

pub use brute::BruteForce;
pub use hnsw::Hnsw;

/// Largest vector dimension an index accepts.
///
/// [`new_index`] refuses a larger `dims`, which bounds memory per vector
/// and the cost of one score.
pub const MAX_DIMS: usize = 65_536;

/// Largest `k` a search accepts.
///
/// [`VectorIndex::search`] refuses a larger `k` with
/// [`IndexError::Invalid`], which bounds the result heap and the HNSW
/// beam width.
pub const MAX_K: usize = 1_000;

/// One search result: an id and its cosine similarity to the query.
///
/// Higher scores are closer. [`VectorIndex::search`] returns results
/// sorted by score descending, ties broken by the lower id.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Neighbor {
    /// The id the vector was inserted under.
    pub id: u64,
    /// The cosine similarity to the query, from -1.0 to 1.0.
    pub score: f32,
}

impl Neighbor {
    /// Creates a result entry from an id and its cosine score.
    ///
    /// Callers outside the crate use this, since the struct is
    /// `#[non_exhaustive]` and may grow.
    pub fn new(id: u64, score: f32) -> Self {
        Self { id, score }
    }
}

/// Key of one persisted page.
///
/// Only [`Hnsw`] emits pages; [`BruteForce`] emits none.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PageKey {
    /// The page holding graph-wide state.
    Header,
    /// The page holding the links of one id.
    Node(u64),
}

/// One page change since the last [`VectorIndex::take_changes`] call.
///
/// The bytes are opaque to the store and untrusted on
/// [`VectorIndex::restore`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageChange {
    /// Writes or replaces the bytes of a key.
    Put(PageKey, Vec<u8>),
    /// Removes a key.
    Delete(PageKey),
}

/// In-memory format of stored vectors; queries stay f32.
///
/// The default is [`Quantization::F32`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quantization {
    /// Exact f32 values, 4 bytes per dimension.
    #[default]
    F32,
    /// IEEE 754 half precision, 2 bytes per dimension.
    F16,
    /// Symmetric i8 codes with one f32 scale per vector, `dims + 4` bytes.
    I8,
}

/// Build and search settings of an HNSW index.
///
/// Fields are private: start from [`Default`] and use the `with_*`
/// setters. [`new_index`] validates the values.
///
/// # Examples
///
/// ```
/// use troupekit_index::{HnswParams, IndexKind, Quantization, new_index};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let params = HnswParams::default().with_m(8).with_ef_search(32).with_seed(7);
/// let index = new_index(&IndexKind::Hnsw(params), 4, Quantization::F16)?;
/// assert_eq!(index.dims(), 4);
/// assert!(index.is_empty());
/// # Ok(())
/// # }
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct HnswParams {
    m: usize,
    ef_construction: usize,
    ef_search: usize,
    seed: u64,
    max_deleted_fraction: f32,
}

impl Default for HnswParams {
    fn default() -> Self {
        Self {
            m: 16,
            ef_construction: 200,
            ef_search: 64,
            seed: 0x5452_4B54,
            max_deleted_fraction: 0.25,
        }
    }
}

impl HnswParams {
    /// Sets the link count per node on upper layers; layer 0 keeps `2 * m`.
    ///
    /// Valid in `2..=128`; [`new_index`] refuses other values.
    pub fn with_m(mut self, m: usize) -> Self {
        self.m = m;
        self
    }

    /// Sets the beam width used while inserting.
    ///
    /// Valid in `1..=MAX_K * 4`; [`new_index`] refuses other values.
    pub fn with_ef_construction(mut self, ef: usize) -> Self {
        self.ef_construction = ef;
        self
    }

    /// Sets the beam width used while searching; a query raises it to its `k`.
    ///
    /// Valid in `1..=MAX_K * 4`; [`new_index`] refuses other values.
    pub fn with_ef_search(mut self, ef: usize) -> Self {
        self.ef_search = ef;
        self
    }

    /// Sets the seed of the level generator, so builds are reproducible.
    ///
    /// Any value is accepted; a zero seed is replaced by a fixed non-zero
    /// one internally.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Sets the share of removals since the last build that triggers a
    /// rebuild, as a fraction of the node count.
    ///
    /// Valid in `(0.0, 1.0]`; [`new_index`] refuses other values.
    pub fn with_max_deleted_fraction(mut self, fraction: f32) -> Self {
        self.max_deleted_fraction = fraction;
        self
    }

    /// Returns the link count per node on upper layers, 16 by default.
    ///
    /// Layer 0 allows twice this many.
    pub fn m(&self) -> usize {
        self.m
    }

    /// Returns the beam width used while inserting, 200 by default.
    ///
    /// Higher builds a better graph more slowly.
    pub fn ef_construction(&self) -> usize {
        self.ef_construction
    }

    /// Returns the beam width used while searching, 64 by default.
    ///
    /// A query with a larger `k` widens it to `k`.
    pub fn ef_search(&self) -> usize {
        self.ef_search
    }

    /// Returns the seed of the level generator, `0x5452_4B54` by default.
    ///
    /// The same seed and insert order give the same graph.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Returns the share of removals since the last build that triggers
    /// a rebuild, 0.25 by default.
    ///
    /// Each removal repairs links locally; a rebuild restores full graph
    /// quality.
    pub fn max_deleted_fraction(&self) -> f32 {
        self.max_deleted_fraction
    }
}

/// Which index [`new_index`] builds.
///
/// The default is [`IndexKind::BruteForce`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Default)]
pub enum IndexKind {
    /// The exact [`BruteForce`] index.
    #[default]
    BruteForce,
    /// The approximate [`Hnsw`] index, faster on large sets.
    Hnsw(HnswParams),
}

/// Failure of an index call; caller input gets an error, never a panic.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum IndexError {
    /// A vector or query has a length other than the index dimension:
    /// `expected` is the dimension, `actual` the length given.
    #[error("dimension mismatch: expected {expected}, got {actual}")]
    DimensionMismatch { expected: usize, actual: usize },
    /// A setting, vector, `k` or restore input is out of range; the text
    /// names it.
    #[error("invalid input: {0}")]
    Invalid(String),
    /// Persisted pages were refused on restore; the store then rebuilds
    /// the index from its vectors.
    #[error("corrupt page: {0}")]
    CorruptPage(String),
    /// The operation is not supported by this index.
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
}

/// A vector index over `u64` ids with one fixed dimension.
///
/// Search uses cosine similarity, higher is closer, ties go to the lower
/// id, and a search returns at most `k` results, only ids where `allow`
/// returns true. [`new_index`] builds one.
pub trait VectorIndex: Send + Sync {
    /// Returns the fixed dimension of every vector and query.
    ///
    /// Set once by [`new_index`] and never changed; inserts and searches
    /// of another length are refused.
    fn dims(&self) -> usize;

    /// Returns the number of stored ids.
    ///
    /// A replaced id counts once; a removed id is gone at once and not
    /// counted.
    fn len(&self) -> usize;

    /// Returns true when no id is stored, the same as `len() == 0`.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the bytes held by stored vectors and graph links.
    ///
    /// Vectors count in their in-memory format: `4 * dims`, `2 * dims` or
    /// `dims + 4` bytes each for f32, f16 and i8.
    fn heap_bytes(&self) -> usize;

    /// Inserts a vector under `id`, replacing any vector already there.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::DimensionMismatch`] when `vector` is not
    /// [`dims`](VectorIndex::dims) long, and [`IndexError::Invalid`] for a
    /// NaN or infinite component or, for [`Hnsw`], a new id past
    /// `u32::MAX` nodes.
    fn insert(&mut self, id: u64, vector: &[f32]) -> Result<(), IndexError>;

    /// Removes `id` and its vector from the index at once.
    ///
    /// Returns true when the id was stored; an unknown or already removed
    /// id returns false. Its page is deleted on the next
    /// [`take_changes`](VectorIndex::take_changes).
    fn remove(&mut self, id: u64) -> bool;

    /// Returns at most `k` nearest live ids allowed by `allow`, sorted by
    /// score descending, ties by lower id.
    ///
    /// A `k` of 0 returns no results.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::DimensionMismatch`] when `query` is not
    /// [`dims`](VectorIndex::dims) long, and [`IndexError::Invalid`] for a
    /// NaN or infinite component or a `k` above [`MAX_K`].
    fn search(
        &self,
        query: &[f32],
        k: usize,
        allow: Option<&dyn Fn(u64) -> bool>,
    ) -> Result<Vec<Neighbor>, IndexError>;

    /// Drains the page changes made since the last call.
    ///
    /// The store writes them in the same transaction as the vectors.
    /// Pages hold links only, never a vector; [`BruteForce`] emits none.
    fn take_changes(&mut self) -> Vec<PageChange>;

    /// Loads vectors and persisted pages into an empty index.
    ///
    /// Pages are untrusted. On any error the index is left empty, so the
    /// store can rebuild it from the vectors alone.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Invalid`] when the index is not empty or, for
    /// [`Hnsw`], a vector id is given twice, [`IndexError::DimensionMismatch`] or
    /// [`IndexError::Invalid`] for a vector [`insert`](VectorIndex::insert)
    /// would refuse, and [`IndexError::CorruptPage`] for any page that does
    /// not match the vectors and settings, including any page at all for
    /// [`BruteForce`].
    fn restore(
        &mut self,
        vectors: &mut dyn Iterator<Item = (u64, Vec<f32>)>,
        pages: &mut dyn Iterator<Item = (PageKey, Vec<u8>)>,
    ) -> Result<(), IndexError>;
}

impl fmt::Debug for dyn VectorIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VectorIndex")
            .field("dims", &self.dims())
            .field("len", &self.len())
            .finish()
    }
}

/// Builds an empty index of the given kind, dimension and in-memory format.
///
/// # Errors
///
/// Returns [`IndexError::Invalid`] naming the bad setting when `dims` is
/// outside `1..=MAX_DIMS`, or for [`IndexKind::Hnsw`] when a value of
/// [`HnswParams`] is outside the range its setter states.
///
/// # Examples
///
/// ```
/// use troupekit_index::{IndexError, IndexKind, Quantization, new_index};
///
/// let refused = new_index(&IndexKind::BruteForce, 0, Quantization::F32);
/// assert!(matches!(refused, Err(IndexError::Invalid(_))));
/// ```
pub fn new_index(
    kind: &IndexKind,
    dims: usize,
    quant: Quantization,
) -> Result<Box<dyn VectorIndex>, IndexError> {
    if dims == 0 || dims > MAX_DIMS {
        return Err(IndexError::Invalid(format!(
            "dims must be in 1..={MAX_DIMS}, got {dims}"
        )));
    }
    match kind {
        IndexKind::BruteForce => Ok(Box::new(BruteForce::new(dims, quant))),
        IndexKind::Hnsw(params) => {
            hnsw::validate_params(params)?;
            Ok(Box::new(Hnsw::new(dims, quant, params.clone())))
        }
    }
}

/// Checks a vector or query against the index dimension, refusing a
/// wrong length with `DimensionMismatch` and NaN or inf with `Invalid`.
pub(crate) fn check_vector(dims: usize, v: &[f32]) -> Result<(), IndexError> {
    if v.len() != dims {
        return Err(IndexError::DimensionMismatch {
            expected: dims,
            actual: v.len(),
        });
    }
    if let Some(i) = v.iter().position(|x| !x.is_finite()) {
        return Err(IndexError::Invalid(format!("component {i} is not finite")));
    }
    Ok(())
}

/// Checks a search `k` against `MAX_K`, refusing a larger one with
/// `Invalid`; a `k` of zero is valid and returns no results.
pub(crate) fn check_k(k: usize) -> Result<(), IndexError> {
    if k > MAX_K {
        return Err(IndexError::Invalid(format!(
            "k must be at most {MAX_K}, got {k}"
        )));
    }
    Ok(())
}
