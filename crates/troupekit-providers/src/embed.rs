use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use troupekit_context::ContextError;
use troupekit_context::embed::{EmbedFailure, Embedded, Embedder};
use troupekit_core::event::Usage;
use troupekit_core::secret::Secret;

use crate::model::{Endpoint, MAX_REPLY_BYTES, request_may_have_left};
use crate::transport::{HttpRequest, Transport, read_body};
use crate::wire::{AuthStyle, Protocol};

const ERROR_SNIPPET_CHARS: usize = 200;
const JSON_BYTES_PER_FLOAT: usize = 32;
const JSON_BYTES_PER_ITEM: usize = 256;
const JSON_BYTES_FIXED: usize = 4_096;

/// An `Embedder` backed by a vendor's embeddings endpoint.
///
/// OpenAI and OpenAI-compatible vendors use `POST /embeddings`, Gemini
/// `batchEmbedContents`. Build one with
/// [`Catalog::embedder_with`](crate::Catalog::embedder_with).
pub struct HttpEmbedder {
    selector: String,
    model: String,
    endpoint: Endpoint,
    key: Option<Secret>,
    transport: Arc<dyn Transport>,
    dims: usize,
    max_batch: usize,
    price_usd_micros_per_mtok: u64,
    price_verified: bool,
}

impl fmt::Debug for HttpEmbedder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpEmbedder")
            .field("selector", &self.selector)
            .field("dims", &self.dims)
            .field("max_batch", &self.max_batch)
            .finish_non_exhaustive()
    }
}

impl HttpEmbedder {
    /// Builds an embedder from a resolved catalog row.
    /// Input: selector, wire model id, endpoint, key, transport, dims,
    /// batch size, the price per million input tokens and whether it is
    /// confirmed, all checked by the catalog. Output: the embedder.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        selector: String,
        model: String,
        endpoint: Endpoint,
        key: Option<Secret>,
        transport: Arc<dyn Transport>,
        dims: usize,
        max_batch: usize,
        price_usd_micros_per_mtok: u64,
        price_verified: bool,
    ) -> Self {
        assert!(
            endpoint.protocol != Protocol::Anthropic,
            "anthropic has no embeddings endpoint"
        );
        assert!(
            dims > 0 && max_batch > 0,
            "catalog checked dims and max_batch"
        );
        assert!(
            key.is_some() || endpoint.auth == AuthStyle::NoKey,
            "catalog checked the key"
        );
        Self {
            selector,
            model,
            endpoint,
            key,
            transport,
            dims,
            max_batch,
            price_usd_micros_per_mtok,
            price_verified,
        }
    }

    /// What one request for `batch` cost: the input tokens the reply's
    /// `usage` names, or one token per byte when it names none, so a
    /// vendor that reports nothing is never under-charged; priced at the
    /// catalog rate, rounded up. Output: the usage.
    fn batch_usage(&self, value: &Value, batch: &[String]) -> Usage {
        let reported = value
            .pointer("/usage/prompt_tokens")
            .or_else(|| value.pointer("/usage/total_tokens"))
            .and_then(Value::as_u64);
        let tokens = reported.unwrap_or_else(|| batch.iter().map(|t| t.len() as u64).sum());
        let cost =
            (u128::from(tokens) * u128::from(self.price_usd_micros_per_mtok)).div_ceil(1_000_000);
        Usage {
            input_tokens: tokens,
            cost_usd_micros: u64::try_from(cost).unwrap_or(u64::MAX),
            ..Usage::default()
        }
    }

    fn reply_limit(&self, items: usize) -> usize {
        let per_item = self
            .dims
            .saturating_mul(JSON_BYTES_PER_FLOAT)
            .saturating_add(JSON_BYTES_PER_ITEM);
        per_item
            .saturating_mul(items)
            .saturating_add(JSON_BYTES_FIXED)
            .min(MAX_REPLY_BYTES)
    }

    fn redact(&self, text: &str) -> String {
        match self.key.as_ref() {
            Some(k) => crate::status::redact_secret(text, k.expose()),
            None => text.to_owned(),
        }
    }

    fn fail(&self, why: impl fmt::Display) -> ContextError {
        ContextError::Embed(format!("{}: {why}", self.selector))
    }

    fn request(&self, batch: &[String]) -> HttpRequest {
        let base = self.endpoint.base_url.trim_end_matches('/');
        let (url, body) = match self.endpoint.protocol {
            Protocol::Gemini => {
                let requests: Vec<Value> = batch.iter().map(|t| json!({ "model": format!("models/{}", self.model), "content": { "parts": [{ "text": t }] } })).collect();
                (
                    format!("{base}/models/{}:batchEmbedContents", self.model),
                    json!({ "requests": requests }),
                )
            }
            _ => (
                format!("{base}/embeddings"),
                json!({ "model": self.model, "input": batch, "encoding_format": "float" }),
            ),
        };
        let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        match (self.endpoint.auth, self.key.as_ref()) {
            (AuthStyle::Bearer, Some(k)) => {
                headers.push(("authorization".into(), format!("Bearer {}", k.expose())))
            }
            (AuthStyle::XApiKey, Some(k)) => {
                headers.push(("x-api-key".into(), k.expose().to_owned()))
            }
            (AuthStyle::XGoogApiKey, Some(k)) => {
                headers.push(("x-goog-api-key".into(), k.expose().to_owned()))
            }
            _ => {}
        }
        let bytes = serde_json::to_vec(&body).expect("a JSON value always serializes");
        HttpRequest::post(url, headers, bytes)
    }

    fn vector(&self, value: Option<&Value>) -> Result<Vec<f32>, ContextError> {
        let items = value
            .and_then(Value::as_array)
            .ok_or_else(|| self.fail("reply item has no vector"))?;
        if items.len() != self.dims {
            return Err(self.fail(format!(
                "expected {} dimensions, got {}",
                self.dims,
                items.len()
            )));
        }
        let mut out = Vec::with_capacity(self.dims);
        for x in items {
            let f = x
                .as_f64()
                .ok_or_else(|| self.fail("vector holds a non-number"))? as f32;
            if !f.is_finite() {
                return Err(self.fail("vector holds a non-finite value"));
            }
            out.push(f);
        }
        Ok(out)
    }

    fn decode(&self, value: &Value, count: usize) -> Result<Vec<Vec<f32>>, ContextError> {
        let items = match self.endpoint.protocol {
            Protocol::Gemini => value.get("embeddings"),
            _ => value.get("data"),
        }
        .and_then(Value::as_array)
        .ok_or_else(|| self.fail("reply has no embeddings list"))?;
        if items.len() != count {
            return Err(self.fail(format!("expected {count} vectors, got {}", items.len())));
        }
        let mut slots: Vec<Option<Vec<f32>>> = vec![None; count];
        for (pos, item) in items.iter().enumerate() {
            let (at, v) = match self.endpoint.protocol {
                Protocol::Gemini => (pos, self.vector(item.get("values"))?),
                _ => {
                    let at = match item.get("index") {
                        None => pos,
                        Some(i) => i
                            .as_u64()
                            .and_then(|i| usize::try_from(i).ok())
                            .ok_or_else(|| self.fail("reply index is not a number"))?,
                    };
                    (at, self.vector(item.get("embedding"))?)
                }
            };
            let slot = slots
                .get_mut(at)
                .ok_or_else(|| self.fail("reply index out of range"))?;
            if slot.replace(v).is_some() {
                return Err(self.fail("reply index repeated"));
            }
        }
        let out: Vec<Vec<f32>> = slots.into_iter().flatten().collect();
        assert_eq!(
            out.len(),
            count,
            "count checked and every index filled once"
        );
        Ok(out)
    }

    async fn embed_batch(&self, batch: &[String]) -> Result<Embedded, EmbedFailure> {
        assert!(
            !batch.is_empty() && batch.len() <= self.max_batch,
            "batch size out of range"
        );
        let charged = |error: ContextError| EmbedFailure {
            error,
            usage: self.batch_usage(&Value::Null, batch),
        };
        let mut reply = self
            .transport
            .send(self.request(batch))
            .await
            .map_err(|e| {
                let error = self.fail(format!("transport: {:?}", e.kind));
                if request_may_have_left(e.kind) {
                    charged(error)
                } else {
                    error.into()
                }
            })?;
        let paid = (200..300).contains(&reply.status);
        let body = read_body(reply.body.as_mut(), self.reply_limit(batch.len()))
            .await
            .map_err(|e| {
                let error = self.fail(e.message);
                if paid { charged(error) } else { error.into() }
            })?;
        if !paid {
            let text: String = self
                .redact(&String::from_utf8_lossy(&body))
                .chars()
                .take(ERROR_SNIPPET_CHARS)
                .collect();
            return Err(self.fail(format!("HTTP {}: {text}", reply.status)).into());
        }
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| charged(self.fail("reply is not JSON")))?;
        let usage = self.batch_usage(&value, batch);
        let vectors = self
            .decode(&value, batch.len())
            .map_err(|error| EmbedFailure { error, usage })?;
        Ok(Embedded { vectors, usage })
    }
}

#[async_trait]
impl Embedder for HttpEmbedder {
    fn dims(&self) -> usize {
        self.dims
    }

    /// Names the embedder by its catalog selector, `vendor/model`.
    fn id(&self) -> Option<String> {
        Some(self.selector.clone())
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        match self.embed_metered(texts).await {
            Ok(out) => Ok(out.vectors),
            Err(failure) => Err(failure.error),
        }
    }

    /// Embeds in requests of at most `max_batch` texts and adds up what
    /// each reply says it used, priced at the catalog rate. A failure
    /// carries what the earlier batches and a paid failing reply cost.
    async fn embed_metered(&self, texts: &[String]) -> Result<Embedded, EmbedFailure> {
        if texts.iter().any(|t| t.trim().is_empty()) {
            return Err(ContextError::Invalid("cannot embed a blank text".into()).into());
        }
        let mut out = Embedded::default();
        for batch in texts.chunks(self.max_batch) {
            let one = self
                .embed_batch(batch)
                .await
                .map_err(|failure| EmbedFailure {
                    error: failure.error,
                    usage: out.usage + failure.usage,
                })?;
            out.vectors.extend(one.vectors);
            out.usage += one.usage;
        }
        assert_eq!(out.vectors.len(), texts.len(), "one vector per input text");
        Ok(out)
    }

    fn price_usd_micros_per_mtok(&self) -> u64 {
        self.price_usd_micros_per_mtok
    }

    fn max_batch(&self) -> Option<usize> {
        Some(self.max_batch)
    }

    fn price_verified(&self) -> bool {
        self.price_verified
    }
}
