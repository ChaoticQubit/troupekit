//! The embedder trait and a deterministic hashing embedder.

use crate::error::ContextError;
use crate::text::{stable_hash, terms};
use async_trait::async_trait;
use std::sync::Mutex;
use troupekit_core::event::Usage;

/// Vectors plus what the call that made them cost: tokens in
/// `input_tokens` and money in `cost_usd_micros`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Embedded {
    pub vectors: Vec<Vec<f32>>,
    pub usage: Usage,
}

/// A failed `embed_metered` call and what the vendor still charged for
/// it, zero when nothing was charged, so a metered caller bills a paid
/// failure. `?` turns any `ContextError` into one with zero usage.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbedFailure {
    pub error: ContextError,
    pub usage: Usage,
}

impl From<ContextError> for EmbedFailure {
    fn from(error: ContextError) -> Self {
        EmbedFailure {
            error,
            usage: Usage::default(),
        }
    }
}

impl std::fmt::Display for EmbedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for EmbedFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Turns texts into fixed-length vectors for a
/// [`VectorStore`](troupekit_core::store::VectorStore).
///
/// Object safe, so the model can be chosen at runtime as `Arc<dyn Embedder>`.
/// [`HashingEmbedder`] is a deterministic one for tests and examples.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// Returns the length of every vector this embedder makes.
    fn dims(&self) -> usize;

    /// Returns one vector of [`Embedder::dims`] floats per input text, in
    /// order.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::Embed`] when the model call fails.
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError>;

    /// Names the model behind the vectors, such as `openai/text-embedding-3-small`,
    /// so an index built with one embedder refuses another of the same size.
    /// Output: the id, or None for an unnamed embedder, which no index checks.
    fn id(&self) -> Option<String> {
        None
    }

    /// Embeds like `embed` and reports what the call cost. Default: the
    /// vectors of `embed` with zero usage, right for an embedder that runs
    /// on this device; an embedder that bills per token overrides it and
    /// returns a failure with what it was charged for it.
    /// Output: the vectors and usage, or the failure.
    async fn embed_metered(&self, texts: &[String]) -> Result<Embedded, EmbedFailure> {
        Ok(Embedded {
            vectors: self.embed(texts).await?,
            usage: Usage::default(),
        })
    }

    /// The price per million input tokens, in USD micros, used to check a
    /// call against a spend cap before it is sent. Default: 0, free.
    fn price_usd_micros_per_mtok(&self) -> u64 {
        0
    }

    /// Whether the price is confirmed. Under a cap, a `Meter` refuses an
    /// unconfirmed price, as a budget refuses a model with one. Default:
    /// true, for a free embedder.
    fn price_verified(&self) -> bool {
        true
    }

    /// The most texts one vendor request takes, so a `Meter` can send and
    /// bill one request at a time and a later failure never hides what an
    /// earlier request cost. Default: no limit, one call.
    fn max_batch(&self) -> Option<usize> {
        None
    }
}

/// An upper bound on what embedding `texts` costs at `price` per million
/// tokens: one token per byte, rounded up, so a cap check never lets an
/// over-cap call through. Output: USD micros.
pub fn worst_cost_usd_micros(texts: &[String], price: u64) -> u64 {
    let bytes: u128 = texts.iter().map(|t| t.len() as u128).sum();
    u64::try_from((bytes * u128::from(price)).div_ceil(1_000_000)).unwrap_or(u64::MAX)
}

/// Wraps an embedder for one operation and adds what each call costs to
/// `used`, so code that takes a plain `&dyn Embedder` is metered without
/// change. With a cap, a call whose worst cost would take the total past
/// it, or any call at an unconfirmed price, is refused with
/// `ContextError::Embed` and never sent.
pub struct Meter<'a> {
    inner: &'a dyn Embedder,
    used: &'a Mutex<Usage>,
    cap_usd_micros: Option<u64>,
}

impl<'a> Meter<'a> {
    /// Meters `inner` into `used`, with no cap. Output: the meter.
    pub fn new(inner: &'a dyn Embedder, used: &'a Mutex<Usage>) -> Self {
        Self {
            inner,
            used,
            cap_usd_micros: None,
        }
    }

    /// Refuses calls once the total in `used` plus a call's worst cost
    /// would pass `cap` USD micros; `None` means no cap. Output: the meter.
    pub fn with_cap(mut self, cap: Option<u64>) -> Self {
        self.cap_usd_micros = cap;
        self
    }

    fn spent(&self) -> Usage {
        *self.used.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[async_trait]
impl Embedder for Meter<'_> {
    fn dims(&self) -> usize {
        self.inner.dims()
    }

    fn id(&self) -> Option<String> {
        self.inner.id()
    }

    fn price_usd_micros_per_mtok(&self) -> u64 {
        self.inner.price_usd_micros_per_mtok()
    }

    fn price_verified(&self) -> bool {
        self.inner.price_verified()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        match self.embed_metered(texts).await {
            Ok(out) => Ok(out.vectors),
            Err(failure) => Err(failure.error),
        }
    }

    fn max_batch(&self) -> Option<usize> {
        self.inner.max_batch()
    }

    async fn embed_metered(&self, texts: &[String]) -> Result<Embedded, EmbedFailure> {
        let size = self
            .inner
            .max_batch()
            .filter(|n| *n > 0)
            .unwrap_or(texts.len().max(1));
        let mut all = Embedded::default();
        for batch in texts.chunks(size) {
            if let Some(cap) = self.cap_usd_micros {
                if !self.inner.price_verified() {
                    let error = ContextError::Embed(
                        "the embedder's price is not confirmed, so it cannot run under a spend cap"
                            .into(),
                    );
                    return Err(EmbedFailure {
                        error,
                        usage: all.usage,
                    });
                }
                let worst = worst_cost_usd_micros(batch, self.inner.price_usd_micros_per_mtok());
                if self.spent().cost_usd_micros.saturating_add(worst) > cap {
                    let error = ContextError::Embed(format!(
                        "embedding would pass the spend cap of {cap} USD micros"
                    ));
                    return Err(EmbedFailure {
                        error,
                        usage: all.usage,
                    });
                }
            }
            let out = match self.inner.embed_metered(batch).await {
                Ok(out) => out,
                Err(failure) => {
                    *self.used.lock().unwrap_or_else(|p| p.into_inner()) += failure.usage;
                    return Err(EmbedFailure {
                        error: failure.error,
                        usage: all.usage + failure.usage,
                    });
                }
            };
            *self.used.lock().unwrap_or_else(|p| p.into_inner()) += out.usage;
            all.usage += out.usage;
            all.vectors.extend(out.vectors);
        }
        Ok(all)
    }
}

/// Calls `embedder` on `texts` and checks the shape of what comes back.
/// Returns `ContextError::Embed` when the vector count differs from the text
/// count or any vector is not `dims()` long; otherwise the vectors.
pub async fn embed_checked(
    embedder: &dyn Embedder,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, ContextError> {
    let vectors = embedder.embed(texts).await?;
    if vectors.len() != texts.len() {
        return Err(ContextError::Embed(format!(
            "expected {} vectors, got {}",
            texts.len(),
            vectors.len()
        )));
    }
    if let Some(v) = vectors.iter().find(|v| v.len() != embedder.dims()) {
        return Err(ContextError::Embed(format!(
            "expected {} dimensions, got {}",
            embedder.dims(),
            v.len()
        )));
    }
    Ok(vectors)
}

/// Deterministic embedder for tests and examples, with no model.
/// Each term adds plus or minus one to a bucket picked by its stable hash,
/// then the vector is L2 normalised, so shared terms give a positive cosine.
#[derive(Debug, Clone, Copy)]
pub struct HashingEmbedder {
    dims: usize,
}

impl HashingEmbedder {
    /// Creates an embedder producing vectors of `dims` floats.
    ///
    /// # Panics
    ///
    /// Panics when `dims` is zero, which no vector index accepts.
    pub fn new(dims: usize) -> Self {
        assert!(dims > 0, "embedding dimension must be positive");
        Self { dims }
    }

    /// Hashes the terms of `text` into one normalised vector.
    /// Text without terms gives the zero vector.
    fn vector(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0.0f32; self.dims];
        for term in terms(text) {
            let h = stable_hash(&[&term]);
            let sign = if h >> 63 == 1 { -1.0 } else { 1.0 };
            v[(h % self.dims as u64) as usize] += sign;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            v.iter_mut().for_each(|x| *x /= norm);
        }
        v
    }
}

#[async_trait]
impl Embedder for HashingEmbedder {
    fn dims(&self) -> usize {
        self.dims
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        Ok(texts.iter().map(|t| self.vector(t)).collect())
    }

    /// Names the hashing embedder by its size, `hashing:<dims>`.
    fn id(&self) -> Option<String> {
        Some(format!("hashing:{}", self.dims))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use troupekit_core::store::cosine;

    struct Bad {
        count: usize,
        len: usize,
    }

    #[async_trait]
    impl Embedder for Bad {
        fn dims(&self) -> usize {
            4
        }

        async fn embed(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
            Ok(vec![vec![0.5; self.len]; self.count])
        }
    }

    fn one(e: &HashingEmbedder, text: &str) -> Vec<f32> {
        tokio_test_block(e.embed(&[text.to_string()]))
            .unwrap()
            .remove(0)
    }

    fn tokio_test_block<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn hashing_is_deterministic_and_normalised() {
        let e = HashingEmbedder::new(64);
        let a = one(&e, "Protein breakfast at 8");
        assert_eq!(a, one(&e, "Protein breakfast at 8"));
        let norm: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);
        assert!(one(&e, " ... ").iter().all(|x| *x == 0.0));
    }

    #[test]
    fn shared_terms_score_higher() {
        let e = HashingEmbedder::new(256);
        let q = one(&e, "protein breakfast");
        assert!(cosine(&q, &one(&e, "protein shake")) > cosine(&q, &one(&e, "running shoes")));
    }

    #[tokio::test]
    async fn checked_rejects_wrong_shape() {
        let texts = vec!["a".to_string(), "b".to_string()];
        assert!(matches!(
            embed_checked(&Bad { count: 1, len: 4 }, &texts).await,
            Err(ContextError::Embed(_))
        ));
        assert!(matches!(
            embed_checked(&Bad { count: 2, len: 3 }, &texts).await,
            Err(ContextError::Embed(_))
        ));
        assert_eq!(
            embed_checked(&Bad { count: 2, len: 4 }, &texts)
                .await
                .unwrap()
                .len(),
            2
        );
    }

    struct Priced;

    #[async_trait]
    impl Embedder for Priced {
        fn dims(&self) -> usize {
            2
        }

        async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
            Ok(vec![vec![1.0, 0.0]; texts.len()])
        }

        async fn embed_metered(&self, texts: &[String]) -> Result<Embedded, EmbedFailure> {
            let usage = Usage {
                input_tokens: 10,
                cost_usd_micros: 7,
                ..Usage::default()
            };
            Ok(Embedded {
                vectors: self.embed(texts).await?,
                usage,
            })
        }

        fn price_usd_micros_per_mtok(&self) -> u64 {
            1_000_000
        }
    }

    #[tokio::test]
    async fn meter_adds_every_call_and_refuses_past_its_cap() {
        let used = Mutex::new(Usage::default());
        let meter = Meter::new(&Priced, &used).with_cap(Some(17));
        let text = vec!["abcd".to_string()];
        assert_eq!(embed_checked(&meter, &text).await.unwrap().len(), 1);
        assert_eq!(embed_checked(&meter, &text).await.unwrap().len(), 1);
        assert_eq!(used.lock().unwrap().cost_usd_micros, 14);
        assert_eq!(used.lock().unwrap().input_tokens, 20);
        assert!(
            matches!(
                embed_checked(&meter, &text).await,
                Err(ContextError::Embed(_))
            ),
            "14 spent plus a worst of 4 passes 17"
        );
        assert_eq!(
            used.lock().unwrap().cost_usd_micros,
            14,
            "a refused call is never sent"
        );
        assert_eq!(
            worst_cost_usd_micros(&["ab".into(), "c".into()], 1_000_000),
            3
        );
        assert_eq!(worst_cost_usd_micros(&["a".into()], 1), 1, "rounded up");
    }

    struct Unconfirmed;

    #[async_trait]
    impl Embedder for Unconfirmed {
        fn dims(&self) -> usize {
            2
        }

        async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
            Ok(vec![vec![1.0, 0.0]; texts.len()])
        }

        fn price_verified(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn meter_refuses_an_unconfirmed_price_only_under_a_cap() {
        let used = Mutex::new(Usage::default());
        let text = vec!["abcd".to_string()];
        assert!(
            embed_checked(&Meter::new(&Unconfirmed, &used), &text)
                .await
                .is_ok()
        );
        let capped = Meter::new(&Unconfirmed, &used).with_cap(Some(u64::MAX));
        assert!(matches!(
            embed_checked(&capped, &text).await,
            Err(ContextError::Embed(_))
        ));
    }

    #[tokio::test]
    async fn trait_is_object_safe() {
        let e: Arc<dyn Embedder> = Arc::new(HashingEmbedder::new(8));
        let out = embed_checked(e.as_ref(), &["hello world".to_string()])
            .await
            .unwrap();
        assert_eq!(out[0].len(), 8);
    }
}
