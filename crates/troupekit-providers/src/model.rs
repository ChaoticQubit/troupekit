use crate::catalog::Price;
use crate::fold::Fold;
use crate::request::{CompletionRequest, CompletionResponse, Delta};
use crate::sse::{SseEvent, SseParser};
use crate::status::{bad_request, decode_error, redact_secret, redacted_status_error};
use crate::transport::{HttpError, HttpErrorKind, HttpRequest, Transport, read_body};
use crate::wire::{self, AuthStyle, Decoder, Protocol, Quirks, anthropic};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::secret::Secret;
use troupekit_trace::{Span, Trace, content, split_origin, trace_span, url_for_trace};

/// Largest reply body or stream, in bytes, a model reads before failing
/// with `Decode`.
///
/// Bounds memory against a runaway or hostile server. Applies to unary
/// bodies and to the total bytes of a stream.
pub const MAX_REPLY_BYTES: usize = 32 * 1024 * 1024;

/// Most bytes of note a model may add to a request it resends after its
/// first reply, such as a repair prompt.
///
/// A run budgets each extra call from [`Model::extra_calls`] with this many
/// input bytes on top.
pub const RESEND_NOTE_BYTES: usize = 512;

/// A chat model behind one object-safe interface.
///
/// Providers, fakes and middleware all implement it, so callers hold
/// `Box<dyn Model>`. Build one from the catalog with
/// `Catalog::connect`, or directly with
/// [`HttpModel::new`].
#[async_trait]
pub trait Model: Send + Sync {
    /// Returns the model's name, usually `vendor/model`.
    fn id(&self) -> &str;
    /// Sends `req` and returns the whole reply.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] whose kind names the failure: a request
    /// the model refuses ([`ProviderErrorKind::BadRequest`]), a missing or
    /// rejected key, a rate limit, a server or network failure, a stall or
    /// a reply that does not decode. [`ProviderError::is_retryable`] tells
    /// whether a retry may help.
    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError>;
    /// Sends `req` as a stream, hands each delta to `on_delta` and returns
    /// what [`complete`](Model::complete) would.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`complete`](Model::complete); an error can
    /// arrive after some deltas were handed out.
    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError>;

    /// Reports whether each reply's `usage.cost_usd_micros` is already the
    /// cost of the model that served it, as a routed or metered model's is.
    ///
    /// A run then bills that cost instead of its own price, so a retry or
    /// fallback that sums priced tries is billed that sum. Default false.
    fn prices_replies(&self) -> bool {
        false
    }

    /// Reports whether a failed call can carry billable usage, as an HTTP
    /// call cut after the provider started work does.
    ///
    /// A route with no billing target reserves nothing for a free target
    /// that reports false, as a model that runs on the device does. A route
    /// with a billing target reserves a try for every target, since a
    /// re-pricing parent bills a free target's reply together with the
    /// failed tries before it. Default true.
    fn failures_carry_usage(&self) -> bool {
        true
    }

    /// Returns the price that meters each try when every reply is priced
    /// at one price, as a metered model and a retry over one are.
    ///
    /// A caller trusts the reply cost only when it equals its own declared
    /// price. Default `None`.
    fn meter_price(&self) -> Option<Price> {
        None
    }

    /// Returns how many more provider calls one call with `req` can make
    /// after the first, each resending `req` with at most the previous
    /// reply and [`RESEND_NOTE_BYTES`] of note: a repair resend, or a retry
    /// or fallback that sends `req` again.
    ///
    /// A run budgets them before the call. Default 0.
    fn extra_calls(&self, req: &CompletionRequest) -> u32 {
        let _ = req;
        0
    }

    /// Runs [`complete`](Model::complete) and, when the call fails, keeps
    /// the usage the provider reported before it failed, so a caller can
    /// bill it.
    ///
    /// Default: `complete`; since this model reports no usage, a failure
    /// is billed the request bound, `max_input_tokens` in and
    /// `max_tokens` out, unless the provider refused the call with a
    /// rate-limit, auth or bad-request error, which is billed nothing. A
    /// model that sees usage overrides it, and a wrapper forwards it to its
    /// inner model.
    async fn complete_billed(
        &self,
        req: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.complete(req)
            .await
            .map_err(|error| unreported(req, error))
    }

    /// Runs [`stream`](Model::stream) and, when the call fails, keeps the
    /// usage the provider reported before it failed, as
    /// [`complete_billed`](Model::complete_billed) does.
    ///
    /// Default: `stream`, a failure billed as for `complete_billed`.
    ///
    /// # Errors
    ///
    /// Returns a [`FailedCall`] holding the error of `stream` and the usage
    /// to bill for it.
    async fn stream_billed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        self.stream(req, on_delta)
            .await
            .map_err(|error| unreported(req, error))
    }

    /// Runs `complete_billed` but keeps apart `spent`, the usage of the
    /// failed tries made before the reply, so a caller can return the
    /// reply's own usage and still bill the sum. Output: the reply and
    /// `spent`, or the failed call billed with every try. Default:
    /// `complete_billed` with zero `spent`; a model that retries overrides
    /// it, and a wrapper over a model that may retry forwards it.
    async fn complete_split(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        self.complete_billed(req)
            .await
            .map(|reply| (reply, Usage::default()))
    }

    /// Runs `stream_billed` and keeps `spent` apart as `complete_split`
    /// does. Default: `stream_billed` with zero `spent`.
    async fn stream_split(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        self.stream_billed(req, on_delta)
            .await
            .map(|reply| (reply, Usage::default()))
    }
}

/// The failed call of a model that reports no usage of its own: zero
/// usage when the provider refused `req` (rate limit, auth or bad
/// request), else the request bound, `max_input_tokens` in and
/// `max_tokens` out, since the call may have reached the provider and
/// been billed.
fn unreported(req: &CompletionRequest, error: ProviderError) -> FailedCall {
    let usage = if refused(&error) {
        Usage::default()
    } else {
        Usage {
            input_tokens: req.max_input_tokens(),
            output_tokens: u64::from(req.max_tokens),
            ..Usage::default()
        }
    };
    FailedCall { error, usage }
}

/// Reports whether `error` says the provider refused the request before
/// generating anything: a rate limit, auth or bad-request error.
fn refused(error: &ProviderError) -> bool {
    matches!(
        error.kind,
        ProviderErrorKind::RateLimited | ProviderErrorKind::Auth | ProviderErrorKind::BadRequest
    )
}

/// A failed model call and the usage to bill for it.
///
/// The usage is what its provider reported, zero when the provider never
/// accepted the request. A model that keeps the default `*_billed` methods
/// bills a failure that is not a rate-limit, auth or bad-request refusal
/// at the request bound. An [`HttpModel`] reply accepted and then cut off,
/// unread or reporting no usage bills the request bound,
/// `max_input_tokens` in and `max_tokens` out. A provider-declared error,
/// such as an in-band overloaded event, keeps the usage the reply
/// reported. `cost_usd_micros` is set by whatever prices the call, as for
/// a reply. Returned by [`Model::complete_billed`] and
/// [`Model::stream_billed`].
#[derive(Debug, Clone, PartialEq)]
pub struct FailedCall {
    pub error: ProviderError,
    pub usage: Usage,
}

impl From<ProviderError> for FailedCall {
    fn from(error: ProviderError) -> Self {
        Self {
            error,
            usage: Usage::default(),
        }
    }
}

/// Where and how to reach one vendor: protocol, base URL, auth style and
/// quirks.
///
/// Catalog vendors turn into one; hosts may also build one for a
/// self-hosted server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub protocol: Protocol,
    pub base_url: String,
    pub auth: AuthStyle,
    pub quirks: Quirks,
}

impl Endpoint {
    /// Builds the HTTP request for one call of wire `model` with `req`:
    /// URL, content and auth headers, encoded body.
    ///
    /// Pure, no I/O.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderErrorKind::BadRequest`] when `req` cannot be
    /// encoded for the protocol, such as one with no message left to send,
    /// and [`ProviderErrorKind::Auth`] when the endpoint needs a key and
    /// `key` is `None`.
    pub fn request(
        &self,
        model: &str,
        key: Option<&Secret>,
        req: &CompletionRequest,
        stream: bool,
    ) -> Result<HttpRequest, ProviderError> {
        let body = wire::encode(self.protocol, &self.quirks, model, req, stream)?;
        let base = self.base_url.trim_end_matches('/');
        let url = match (self.protocol, stream) {
            (Protocol::Anthropic, _) => format!("{base}/v1/messages"),
            (Protocol::OpenAi | Protocol::OpenAiCompatible, _) => {
                format!("{base}/chat/completions")
            }
            (Protocol::OpenAiResponses, _) => format!("{base}/responses"),
            (Protocol::Gemini, false) => format!("{base}/models/{model}:generateContent"),
            (Protocol::Gemini, true) => {
                format!("{base}/models/{model}:streamGenerateContent?alt=sse")
            }
        };
        let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        if stream {
            headers.push(("accept".into(), "text/event-stream".into()));
        }
        if self.protocol == Protocol::Anthropic {
            headers.push(("anthropic-version".into(), anthropic::API_VERSION.into()));
        }
        if self.auth != AuthStyle::NoKey && key.is_none() {
            return Err(ProviderError::new(
                ProviderErrorKind::Auth,
                "this endpoint needs an API key",
            ));
        }
        if let Some((name, value)) = self.auth_header(key) {
            headers.push((name.to_owned(), value));
        }
        let body = serde_json::to_vec(&body)
            .map_err(|e| bad_request(format!("request does not serialize: {e}")))?;
        Ok(HttpRequest::post(url, headers, body))
    }

    /// Returns the header that carries `key` in this endpoint's auth style,
    /// or `None` for a keyless endpoint or a missing key.
    pub(crate) fn auth_header(&self, key: Option<&Secret>) -> Option<(&'static str, String)> {
        match (self.auth, key) {
            (AuthStyle::NoKey, _) | (_, None) => None,
            (AuthStyle::Bearer, Some(k)) => {
                Some(("authorization", format!("Bearer {}", k.expose())))
            }
            (AuthStyle::XApiKey, Some(k)) => Some(("x-api-key", k.expose().to_owned())),
            (AuthStyle::XGoogApiKey, Some(k)) => Some(("x-goog-api-key", k.expose().to_owned())),
        }
    }
}

/// Reports whether `id` is safe to place in a URL path as a model id:
/// 1 to 200 ASCII letters, digits and `._:/-`, with no `..` anywhere.
///
/// The catalog and [`HttpModel`] both check it.
///
/// # Examples
///
/// ```
/// use troupekit_providers::model::valid_model_id;
///
/// assert!(valid_model_id("claude-sonnet-4-5"));
/// assert!(!valid_model_id("../admin"));
/// ```
pub fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
}

/// A model reached over HTTP through an injected [`Transport`].
///
/// Unary and streamed calls share one encoder, one decoder per protocol
/// and one [`Fold`], so both return the same response for the same reply.
pub struct HttpModel {
    id: String,
    model: String,
    endpoint: Endpoint,
    key: Option<Secret>,
    transport: Arc<dyn Transport>,
    price: Option<Price>,
}

impl HttpModel {
    /// Builds a model named `id` (usually `vendor/model`) that sends wire
    /// `model` to `endpoint` with an optional `key` through `transport`.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderErrorKind::BadRequest`] when `model` fails
    /// [`valid_model_id`].
    pub fn new(
        id: impl Into<String>,
        model: impl Into<String>,
        endpoint: Endpoint,
        key: Option<Secret>,
        transport: Arc<dyn Transport>,
    ) -> Result<Self, ProviderError> {
        let model = model.into();
        if !valid_model_id(&model) {
            return Err(bad_request(format!("model id {model:?} is not allowed")));
        }
        Ok(Self {
            id: id.into(),
            model,
            endpoint,
            key,
            transport,
            price: None,
        })
    }

    /// Gives this model the `price` its replies are metered at, so a cut-off
    /// reply on a cache-marked request is billed the cold write that price
    /// charges. Set by `Catalog::connect_with`. Output: the model.
    pub(crate) fn with_price(mut self, price: Price) -> Self {
        self.price = Some(price);
        self
    }

    /// Builds the error for a non-success reply with this model's API key
    /// replaced by `[redacted]` before the detail is cut, since error
    /// bodies can echo the request. Input: status, headers and body.
    /// Output: the error.
    fn status_error(
        &self,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
    ) -> ProviderError {
        redacted_status_error(status, headers, body, self.exposed_key())
    }

    /// Replaces this model's API key with `[redacted]` in `failed`'s
    /// message, so no error leaving the HTTP paths, status or in-band,
    /// carries the key.
    fn redact_failed(&self, mut failed: FailedCall) -> FailedCall {
        if let Some(key) = self.exposed_key() {
            failed.error.message = redact_secret(&failed.error.message, key);
        }
        failed
    }

    fn exposed_key(&self) -> Option<&str> {
        self.key
            .as_ref()
            .map(Secret::expose)
            .filter(|k| !k.is_empty())
    }

    fn prepare(&self, req: &CompletionRequest, stream: bool) -> Result<HttpRequest, ProviderError> {
        req.validate()?;
        if let Some(asked) = req.model.as_deref().filter(|m| *m != self.model) {
            return Err(bad_request(format!(
                "request names model {asked}, this handle serves {}",
                self.model
            )));
        }
        self.endpoint
            .request(&self.model, self.key.as_ref(), req, stream)
    }
}

#[async_trait]
impl Model for HttpModel {
    fn id(&self) -> &str {
        &self.id
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.complete_billed(req)
            .await
            .map_err(|failed| failed.error)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.stream_billed(req, on_delta)
            .await
            .map_err(|failed| failed.error)
    }

    async fn complete_billed(
        &self,
        req: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        let mut span = self.http_span(false);
        let mut stats = HttpStats::default();
        let result = span
            .instrument(self.complete_http(req, &mut stats))
            .await
            .map_err(|failed| self.redact_failed(failed));
        stats.finish(&mut span, result.as_ref().err().map(|f| &f.error));
        result
    }

    async fn stream_billed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        let mut span = self.http_span(true);
        let mut stats = HttpStats::default();
        let result = span
            .instrument(self.stream_http(req, on_delta, &mut stats))
            .await
            .map_err(|failed| self.redact_failed(failed));
        stats.finish(&mut span, result.as_ref().err().map(|f| &f.error));
        result
    }
}

#[derive(Default)]
struct HttpStats {
    status: Option<u16>,
    reply_bytes: usize,
}

impl HttpStats {
    fn finish(&self, span: &mut Span, error: Option<&ProviderError>) {
        if !span.is_enabled() {
            return;
        }
        if let Some(status) = self.status {
            span.record("status", status);
        }
        span.record("reply_bytes", self.reply_bytes);
        if let Some(e) = error {
            span.fail("http call failed");
            span.record("reason", e.kind.code());
            span.record("kind", format!("{:?}", e.kind));
        }
    }
}

impl HttpModel {
    /// Opens the `model.http` span. The address path is content, because
    /// some gateways carry a key in it; a lone `/` is no path.
    fn http_span(&self, stream: bool) -> Span {
        let clean = url_for_trace(&self.endpoint.base_url);
        let (origin, path) = split_origin(&clean);
        let model = self.id.as_str();
        match path {
            "" | "/" => trace_span!(
                Trace::Models,
                "model.http",
                model = model,
                url = origin,
                stream = stream,
            ),
            _ => trace_span!(
                Trace::Models,
                "model.http",
                model = model,
                url = origin,
                path = content(path),
                stream = stream,
            ),
        }
    }

    async fn complete_http(
        &self,
        req: &CompletionRequest,
        stats: &mut HttpStats,
    ) -> Result<CompletionResponse, FailedCall> {
        let request = self.prepare(req, false)?;
        let mut reply = self
            .transport
            .send(request)
            .await
            .map_err(|error| self.unsent(req, error))?;
        stats.status = Some(reply.status);
        let accepted = (200..300).contains(&reply.status);
        let cut = |error: ProviderError| FailedCall {
            error,
            usage: self.cut_off(req, Usage::default()),
        };
        let body = match read_body(reply.body.as_mut(), MAX_REPLY_BYTES).await {
            Ok(body) => body,
            Err(error) if accepted => return Err(cut(error)),
            Err(error) => return Err(error.into()),
        };
        stats.reply_bytes = body.len();
        if !accepted {
            return Err(self
                .status_error(reply.status, &reply.headers, &body)
                .into());
        }
        let value: Value = serde_json::from_slice(&body)
            .map_err(|e| cut(decode_error(format!("reply is not JSON: {e}"))))?;
        let deltas = wire::decode_body(self.endpoint.protocol, &value).map_err(|error| {
            let usage = reported(&[wire::body_usage(self.endpoint.protocol, &value)]);
            let complete = wire::usage_complete(&wire::body_usage(self.endpoint.protocol, &value));
            let unbilled = !complete && wire::body_may_be_billed(self.endpoint.protocol, &value);
            if declared(&error) && !unbilled {
                FailedCall { error, usage }
            } else {
                FailedCall {
                    error,
                    usage: self.cut_off(req, usage),
                }
            }
        })?;
        let stopped = deltas.iter().any(|d| matches!(d, Delta::Stop { .. }));
        let usage = if stopped {
            self.whole(req, reported(&deltas))
        } else {
            self.cut_off(req, reported(&deltas))
        };
        let mut fold = Fold::new();
        let folded = deltas.iter().try_for_each(|delta| fold.push(delta));
        folded
            .and_then(|()| fold.finish())
            .map(|reply| self.billed(req, reply))
            .map_err(|error| FailedCall { error, usage })
    }

    async fn stream_http(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
        stats: &mut HttpStats,
    ) -> Result<CompletionResponse, FailedCall> {
        let request = self.prepare(req, true)?;
        let mut reply = self
            .transport
            .send(request)
            .await
            .map_err(|error| self.unsent(req, error))?;
        stats.status = Some(reply.status);
        if !(200..300).contains(&reply.status) {
            let body = read_body(reply.body.as_mut(), MAX_REPLY_BYTES)
                .await
                .unwrap_or_default();
            stats.reply_bytes = body.len();
            return Err(self
                .status_error(reply.status, &reply.headers, &body)
                .into());
        }
        let mut parser = SseParser::new();
        let mut decoder = Decoder::new(self.endpoint.protocol);
        let mut fold = Fold::new();
        let read: Result<(), StreamError> = async {
            let mut received = 0usize;
            while let Some(chunk) = reply.body.chunk().await.map_err(StreamError::local)? {
                received += chunk.len();
                stats.reply_bytes = received;
                if received > MAX_REPLY_BYTES {
                    return Err(StreamError::local(decode_error(
                        "reply stream is too large",
                    )));
                }
                let events = parser.push(&chunk).map_err(StreamError::local)?;
                apply(events, &mut decoder, &mut fold, self.price, on_delta)?;
            }
            let events = parser.finish().map_err(StreamError::local)?;
            apply(events, &mut decoder, &mut fold, self.price, on_delta)
        }
        .await;
        let usage = match &read {
            Ok(()) if fold.stopped() => self.whole(req, fold.usage()),
            Err(StreamError {
                declared: true,
                carried: Some(carried),
                ..
            }) => *carried,
            Err(StreamError { declared: true, .. }) if !decoder.output_started() => {
                if fold.usage_complete() || !fold.usage_reported() {
                    fold.usage()
                } else {
                    self.cut_off(req, fold.usage())
                }
            }
            _ => self.cut_off(req, fold.usage()),
        };
        read.map_err(|e| e.error)
            .and_then(|()| fold.finish())
            .map(|reply| self.billed(req, reply))
            .map_err(|error| FailedCall { error, usage })
    }
}

/// An error that ended an accepted stream. `declared` is true only for an
/// error the provider declared in the reply, decoded by `Decoder::sse`;
/// a transport, chunk, SSE parser or fold error is local and bills the
/// cut-off bound. `carried` is the complete usage the declared error itself
/// carried, which is billed exactly.
struct StreamError {
    error: ProviderError,
    declared: bool,
    carried: Option<Usage>,
}

impl StreamError {
    /// Wraps an error that did not come from the provider's reply as a
    /// local stream error.
    fn local(error: impl Into<ProviderError>) -> StreamError {
        StreamError {
            error: error.into(),
            declared: false,
            carried: None,
        }
    }
}

/// Reports whether `error`, decoded from the provider's reply by
/// `wire::decode_body` or `Decoder::sse`, is one the provider declared,
/// such as an overloaded or rate-limit error event. Call it only on
/// errors of that origin: the same kinds from a transport or a parser
/// are local. A declared error keeps the usage the reply reported.
fn declared(error: &ProviderError) -> bool {
    matches!(
        error.kind,
        ProviderErrorKind::RateLimited
            | ProviderErrorKind::Auth
            | ProviderErrorKind::BadRequest
            | ProviderErrorKind::Server
    )
}

/// Reports whether a request whose transport `send` failed with `kind` may
/// have reached the vendor and so may be billed: false for Invalid, Blocked,
/// Rejected and Connect, true for Network, Timeout and any kind added later.
/// Chat and embedding failures share it so the two paths cannot drift.
pub(crate) fn request_may_have_left(kind: HttpErrorKind) -> bool {
    !matches!(
        kind,
        HttpErrorKind::Invalid
            | HttpErrorKind::Blocked
            | HttpErrorKind::Rejected
            | HttpErrorKind::Connect
    )
}

impl HttpModel {
    /// The failed call of a request whose transport `send` failed with
    /// `error`: zero usage when it never left (Invalid, Blocked, Connect) or
    /// the head that came back is no model reply (Rejected), else
    /// `cut_off(req, 0)`, the bound. Network and Timeout cannot tell a
    /// request that left from one that did not, and an unknown kind is billed
    /// the bound, never zero.
    fn unsent(&self, req: &CompletionRequest, error: HttpError) -> FailedCall {
        let usage = if request_may_have_left(error.kind) {
            self.cut_off(req, Usage::default())
        } else {
            Usage::default()
        };
        FailedCall {
            error: error.into(),
            usage,
        }
    }

    /// The usage to bill for an accepted reply that was cut off before it
    /// ended: `reported` with its input raised to `max_input_tokens` and its
    /// output to `max_tokens`, since the provider counts what it generated,
    /// not what arrived. Reported tokens are kept. When nothing was reported,
    /// a cache-marked `req` to a vendor that charges writes (the Anthropic
    /// protocol, or a price with a write rate) bills the whole input as a
    /// cold write, as `worst_case_cost_usd_micros` prices it. Output: usage.
    fn cut_off(&self, req: &CompletionRequest, reported: Usage) -> Usage {
        let bound = Usage {
            input_tokens: reported.input_tokens.max(req.max_input_tokens()),
            output_tokens: reported.output_tokens.max(u64::from(req.max_tokens)),
            cost_usd_micros: 0,
            ..reported
        };
        let nothing_reported = reported.input_tokens == 0
            && reported.cache_read_tokens == 0
            && reported.cache_write_tokens == 0;
        let writes_charged = self.endpoint.protocol == Protocol::Anthropic
            || self
                .price
                .is_some_and(|p| p.cache_write_usd_micros_per_mtok.is_some());
        if !(nothing_reported && writes_charged && req.cache.unwrap_or_default().uses_provider()) {
            return bound;
        }
        let five_minute = Usage {
            cache_write_tokens: bound.input_tokens,
            cache_write_1h_tokens: 0,
            ..bound
        };
        let one_hour = Usage {
            cache_write_1h_tokens: bound.input_tokens,
            ..five_minute
        };
        let Some(price) = self.price else {
            return one_hour;
        };
        let cold = [bound, five_minute, one_hour]
            .into_iter()
            .max_by_key(|u| price.cost_usd_micros(u))
            .expect("three candidates");
        assert_eq!(
            price.cost_usd_micros(&cold),
            price.worst_case_cost_usd_micros(&bound),
            "a cold cut-off is billed the pre-flight bound"
        );
        cold
    }

    /// The usage to bill for a reply that arrived whole, folded or not:
    /// what it `reported`, or `cut_off` when it reported none.
    /// Output: the usage.
    fn whole(&self, req: &CompletionRequest, reported: Usage) -> Usage {
        if reported == Usage::default() {
            self.cut_off(req, reported)
        } else {
            reported
        }
    }

    /// A reply that arrived whole and folded, with its usage set to what
    /// `whole` bills, so a reply that reported no usage is billed the bound
    /// and never zero. Input: the request and the folded reply.
    /// Output: the reply.
    fn billed(&self, req: &CompletionRequest, mut reply: CompletionResponse) -> CompletionResponse {
        reply.usage = self.whole(req, reply.usage);
        assert!(
            reply.usage != Usage::default(),
            "a whole reply is never billed zero"
        );
        reply
    }
}

/// The usage the `deltas` of one reply report, totalled as a fold totals
/// it, with zero cost, so a unary reply that fails to fold is still billed
/// for what it reported.
fn reported(deltas: &[Delta]) -> Usage {
    let mut fold = Fold::new();
    for delta in deltas.iter().filter(|d| matches!(d, Delta::Usage { .. })) {
        fold.push(delta).expect("a usage delta always folds");
    }
    fold.usage()
}

/// A candidate merge of two reports of one call, per count, cost zero; a
/// caller keeps the costliest of it and both reports. A count
/// that raises the bill (input, output, cache writes, 1-hour writes) takes
/// the larger report; cache reads are billed below plain input, so they take
/// the smaller. `local_cache_hits` is not billed and takes the larger.
/// Input: both usages. Output: the merged usage.
fn worst_of(a: Usage, b: Usage) -> Usage {
    Usage {
        input_tokens: a.input_tokens.max(b.input_tokens),
        output_tokens: a.output_tokens.max(b.output_tokens),
        cost_usd_micros: 0,
        cache_read_tokens: a.cache_read_tokens.min(b.cache_read_tokens),
        cache_write_tokens: a.cache_write_tokens.max(b.cache_write_tokens),
        local_cache_hits: a.local_cache_hits.max(b.local_cache_hits),
        cache_write_1h_tokens: a.cache_write_1h_tokens.max(b.cache_write_1h_tokens),
    }
}

/// The usage to bill for an error's own report `own` after the `folded`
/// usage of earlier reports. With no earlier report (`had_folded` false) it
/// is `own` unchanged, so cached input stays a reported subset priced at the
/// cache-read rate. With two reports it is the costliest of `folded`, `own`
/// and their `worst_of` merge under `price`, so the bill never falls below
/// either report; with no price it is the merge.
/// Input: the price, both usages, whether any earlier usage was folded.
/// Output: the usage to bill.
fn merge_reports(price: Option<Price>, folded: Usage, own: Usage, had_folded: bool) -> Usage {
    if !had_folded {
        return own;
    }
    let merged = worst_of(folded, own);
    match price {
        Some(price) => [folded, own, merged]
            .into_iter()
            .max_by_key(|u| price.cost_usd_micros(u))
            .expect("three candidates"),
        None => merged,
    }
}

/// A usage delta that moves the folded usage `now` to `chosen`, setting only
/// the counts that differ. Input: the usage to keep and the folded usage.
fn restore_usage(chosen: Usage, now: Usage) -> Delta {
    let restore = |w: u64, n: u64| (w != n).then_some(w);
    Delta::Usage {
        input_tokens: restore(chosen.input_tokens, now.input_tokens),
        output_tokens: restore(chosen.output_tokens, now.output_tokens),
        cache_read_tokens: restore(chosen.cache_read_tokens, now.cache_read_tokens),
        cache_write_tokens: restore(chosen.cache_write_tokens, now.cache_write_tokens),
        cache_write_1h_tokens: restore(chosen.cache_write_1h_tokens, now.cache_write_1h_tokens),
    }
}

/// Whether a usage delta carries at least one count. Input: the delta.
/// Output: false for a delta whose every field is absent.
fn reports_counts(delta: &Delta) -> bool {
    !matches!(
        delta,
        Delta::Usage {
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
        }
    )
}

fn apply(
    events: Vec<SseEvent>,
    decoder: &mut Decoder,
    fold: &mut Fold,
    price: Option<Price>,
    on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
) -> Result<(), StreamError> {
    for event in &events {
        let deltas = match decoder.sse(event) {
            Ok(deltas) => deltas,
            Err(error) => {
                let mut carried = None;
                if let Some(delta) = decoder.take_error_usage().filter(reports_counts) {
                    let folded = fold.usage();
                    let had_folded = fold.usage_reported();
                    let mut own = Fold::new();
                    let _ = own.push(&delta);
                    let chosen = merge_reports(price, folded, own.usage(), had_folded);
                    if wire::usage_complete(&delta) {
                        carried = Some(chosen);
                    }
                    let _ = fold.push(&delta);
                    let _ = fold.push(&restore_usage(chosen, fold.usage()));
                    on_delta(&delta);
                }
                let declared = declared(&error);
                return Err(StreamError {
                    declared,
                    carried: carried.filter(|_| declared),
                    error,
                });
            }
        };
        for delta in deltas {
            fold.push(&delta).map_err(StreamError::local)?;
            on_delta(&delta);
        }
    }
    Ok(())
}

#[cfg(test)]
mod worst_of_tests {
    use super::*;

    /// The merge of two usages never costs less than either, for every
    /// pairing on a grid that crosses the cache reads, writes and the
    /// long-context threshold. Input: none. Output: none.
    #[test]
    fn the_merge_costs_at_least_the_costlier_report() {
        let price = Price {
            input_usd_micros_per_mtok: 3_000_000,
            output_usd_micros_per_mtok: 15_000_000,
            verified: true,
            long_context: Some(crate::catalog::LongContextPrice {
                above_input_tokens: 800,
                input_usd_micros_per_mtok: 6_000_000,
                output_usd_micros_per_mtok: 22_500_000,
                cache_read_usd_micros_per_mtok: Some(600_000),
                cache_write_usd_micros_per_mtok: Some(7_500_000),
            }),
            search_usd_micros: 0,
            cache_read_usd_micros_per_mtok: Some(300_000),
            cache_write_usd_micros_per_mtok: Some(3_750_000.into()),
        };
        let mut grid = Vec::new();
        for input_tokens in [0, 300, 1000] {
            for output_tokens in [0, 9] {
                for cache_read_tokens in [0, 300, 1000] {
                    for cache_write_tokens in [0, 300] {
                        for cache_write_1h_tokens in [0, 300] {
                            grid.push(Usage {
                                input_tokens,
                                output_tokens,
                                cost_usd_micros: 0,
                                cache_read_tokens,
                                cache_write_tokens,
                                local_cache_hits: 0,
                                cache_write_1h_tokens,
                            });
                        }
                    }
                }
            }
        }
        let mut wrong = Vec::new();
        for a in &grid {
            for b in &grid {
                let merged = price.cost_usd_micros(&worst_of(*a, *b));
                let floor = price.cost_usd_micros(a).max(price.cost_usd_micros(b));
                if merged < floor {
                    wrong.push(format!("{a:?} + {b:?}: {merged} < {floor}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The merge costs at least the costlier report under every shipped
    /// catalog price, on a grid that crosses each long-context threshold
    /// and mixes reads, short and 1-hour writes. Input: none. Output: none.
    #[test]
    fn the_merge_costs_at_least_the_costlier_report_under_every_shipped_price() {
        let catalog =
            crate::Catalog::load(crate::BUILTIN_CATALOG).expect("the builtin catalog loads");
        let mut prices: Vec<Price> = Vec::new();
        for vendor in catalog.vendors() {
            for model in &vendor.models {
                let price = model.price();
                if !prices.contains(&price) {
                    prices.push(price);
                }
            }
        }
        assert!(!prices.is_empty());
        let mut wrong = Vec::new();
        for price in &prices {
            let threshold = price.long_context.map_or(1000, |lc| lc.above_input_tokens);
            let mut grid = Vec::new();
            for input_tokens in [0, 300, threshold, threshold + 1, threshold * 2] {
                for output_tokens in [0, 9] {
                    for cache_read_tokens in [0, input_tokens / 3, input_tokens, input_tokens + 5] {
                        for cache_write_tokens in
                            [0, input_tokens / 3, input_tokens, input_tokens + 5]
                        {
                            for cache_write_1h_tokens in
                                [0, cache_write_tokens / 2, cache_write_tokens + 1]
                            {
                                grid.push(Usage {
                                    input_tokens,
                                    output_tokens,
                                    cost_usd_micros: 0,
                                    cache_read_tokens,
                                    cache_write_tokens,
                                    local_cache_hits: 0,
                                    cache_write_1h_tokens,
                                });
                            }
                        }
                    }
                }
            }
            for a in &grid {
                for b in &grid {
                    let merged = price.cost_usd_micros(&worst_of(*a, *b));
                    let floor = price.cost_usd_micros(a).max(price.cost_usd_micros(b));
                    if merged < floor {
                        wrong.push(format!("{price:?} {a:?} + {b:?}: {merged} < {floor}"));
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} violations, first: {}",
            wrong.len(),
            wrong[0]
        );
    }

    /// The merge costs at least the costlier report under every price order
    /// the catalog accepts: reads at most input, input at most a short write,
    /// a short at most a long write, long-context rates at least the base
    /// ones. Input: none. Output: none.
    #[test]
    fn the_merge_costs_at_least_the_costlier_report_under_every_accepted_price_order() {
        use crate::catalog::{CacheWritePrice, LongContextPrice};
        let mut prices = Vec::new();
        for read in [None, Some(100), Some(1000)] {
            for write in [None, Some(1000), Some(2000), Some(3250), Some(9000)] {
                for permille in [None, Some(1000), Some(2500), Some(4000)] {
                    for long in [false, true] {
                        let cache_write = write
                            .map(|w| CacheWritePrice::new(w, permille).expect("permille is valid"));
                        let long_context = long.then_some(LongContextPrice {
                            above_input_tokens: 800,
                            input_usd_micros_per_mtok: 1500,
                            output_usd_micros_per_mtok: 3000,
                            cache_read_usd_micros_per_mtok: read.map(|r| r + 50),
                            cache_write_usd_micros_per_mtok: write.map(|w| w + 3000),
                        });
                        prices.push(Price {
                            input_usd_micros_per_mtok: 1000,
                            output_usd_micros_per_mtok: 2000,
                            verified: true,
                            long_context,
                            search_usd_micros: 0,
                            cache_read_usd_micros_per_mtok: read,
                            cache_write_usd_micros_per_mtok: cache_write,
                        });
                    }
                }
            }
        }
        let mut grid = Vec::new();
        for input_tokens in [0, 300, 800, 801, 2000] {
            for output_tokens in [0, 9] {
                for cache_read_tokens in [0, input_tokens / 3, input_tokens, input_tokens + 5] {
                    for cache_write_tokens in [0, input_tokens / 3, input_tokens, input_tokens + 5]
                    {
                        for cache_write_1h_tokens in
                            [0, cache_write_tokens / 2, cache_write_tokens + 1]
                        {
                            grid.push(Usage {
                                input_tokens,
                                output_tokens,
                                cost_usd_micros: 0,
                                cache_read_tokens,
                                cache_write_tokens,
                                local_cache_hits: 0,
                                cache_write_1h_tokens,
                            });
                        }
                    }
                }
            }
        }
        let mut wrong = Vec::new();
        for price in &prices {
            for a in &grid {
                for b in &grid {
                    let merged = price.cost_usd_micros(&worst_of(*a, *b));
                    let floor = price.cost_usd_micros(a).max(price.cost_usd_micros(b));
                    if merged < floor {
                        wrong.push(format!("{price:?} {a:?} + {b:?}: {merged} < {floor}"));
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} violations, first: {}",
            wrong.len(),
            wrong[0]
        );
    }
}
