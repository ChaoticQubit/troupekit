use crate::catalog::Price;
use crate::model::{FailedCall, Model};
use crate::request::{CompletionRequest, CompletionResponse, Delta};
use crate::status::bad_request;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use troupekit_core::error::ProviderError;
use troupekit_core::event::Usage;
use troupekit_trace::{Level, Trace, trace};

/// Waits between retries.
///
/// [`TokioSleep`] is the real clock; tests inject a recorder so no test
/// sleeps.
#[async_trait]
pub trait Sleep: Send + Sync {
    /// Waits `ms` milliseconds.
    async fn sleep(&self, ms: u64);
}

/// Sleeps on the tokio timer, the default for [`RetryModel`].
///
/// Needs a running tokio runtime with the timer enabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioSleep;

#[async_trait]
impl Sleep for TokioSleep {
    async fn sleep(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

/// How often and how long [`RetryModel`] retries.
///
/// `max_attempts` tries in all, exponential waits from `base_delay_ms`,
/// never waiting longer than `max_delay_ms`. Defaults to 3 tries, 500 ms
/// base, 30 s cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay_ms: 500,
            max_delay_ms: 30_000,
        }
    }
}

impl RetryPolicy {
    /// Returns the wait in milliseconds before the next try after
    /// `failures` failed tries, the last ending in `err`.
    ///
    /// Returns `None` to give up: not retryable, tries used up, or the
    /// server asked to wait past `max_delay_ms`. A server-sent delay within
    /// the cap is used as is.
    ///
    /// # Panics
    ///
    /// Panics when `failures` is 0.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_core::error::{ProviderError, ProviderErrorKind};
    /// use troupekit_providers::RetryPolicy;
    ///
    /// let policy = RetryPolicy::default();
    /// let busy = ProviderError::new(ProviderErrorKind::Server, "overloaded");
    /// assert_eq!(policy.next_delay_ms(1, &busy), Some(500));
    /// assert_eq!(policy.next_delay_ms(2, &busy), Some(1_000));
    /// assert_eq!(policy.next_delay_ms(3, &busy), None);
    /// ```
    pub fn next_delay_ms(&self, failures: u32, err: &ProviderError) -> Option<u64> {
        assert!(failures >= 1, "asked for a retry delay before any failure");
        if !err.is_retryable() || failures >= self.max_attempts {
            return None;
        }
        match err.retry_after_ms {
            Some(ms) if ms <= self.max_delay_ms => Some(ms),
            Some(_) => None,
            None => Some(
                self.base_delay_ms
                    .saturating_mul(1u64 << (failures - 1).min(32))
                    .min(self.max_delay_ms),
            ),
        }
    }
}

/// Retries an inner model on transient failures, honouring server retry
/// delays.
///
/// A stream is retried only while no delta has reached the caller, so a UI
/// never sees a reply twice. `complete` and `stream` return the reply's own
/// usage; `complete_billed` and `stream_billed` add every failed try's
/// usage, which the run records in the ledger. `extra_calls` counts every
/// try `max_attempts` allows, each with the inner model's own extra calls,
/// so a run reserves the worst case of all of them before the call.
///
/// # Examples
///
/// ```no_run
/// use troupekit_core::secret::Secret;
/// use troupekit_providers::{BUILTIN_CATALOG, Catalog, FallbackModel, RetryModel, RetryPolicy};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let catalog = Catalog::load(BUILTIN_CATALOG)?;
/// let anthropic = Secret::new(std::env::var("ANTHROPIC_API_KEY")?)?;
/// let openai = Secret::new(std::env::var("OPENAI_API_KEY")?)?;
/// let first = catalog.connect("anthropic/claude-sonnet-5-5", Some(anthropic))?;
/// let second = catalog.connect("openai/gpt-6.1-terra", Some(openai))?;
/// let retried = RetryModel::new(first, RetryPolicy::default())?;
/// let model = FallbackModel::new(Box::new(retried), vec![second]);
/// # let _ = model;
/// # Ok(())
/// # }
/// ```
pub struct RetryModel {
    inner: Box<dyn Model>,
    policy: RetryPolicy,
    sleep: Arc<dyn Sleep>,
}

impl RetryModel {
    /// Wraps `inner` with `policy`, waiting on the tokio clock.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] of kind `BadRequest` when `max_attempts`
    /// is not 1 to 10 or the base delay is above the max delay.
    pub fn new(inner: Box<dyn Model>, policy: RetryPolicy) -> Result<Self, ProviderError> {
        if !(1..=10).contains(&policy.max_attempts) {
            return Err(bad_request("retry max_attempts must be 1 to 10"));
        }
        if policy.base_delay_ms > policy.max_delay_ms {
            return Err(bad_request("retry base delay is above its max delay"));
        }
        Ok(Self {
            inner,
            policy,
            sleep: Arc::new(TokioSleep),
        })
    }

    /// Replaces the clock with `sleep`, so tests record waits instead of
    /// waiting.
    ///
    /// The policy is unchanged.
    pub fn with_sleep(mut self, sleep: Arc<dyn Sleep>) -> Self {
        self.sleep = sleep;
        self
    }

    fn trace_retry(&self, failures: u32, wait_ms: u64, err: &ProviderError) {
        trace!(
            level: Level::Warn,
            Trace::Models,
            "model.retry",
            model = self.inner.id(),
            failures = failures,
            wait_ms = wait_ms,
            reason = err.kind.code(),
            kind = format!("{:?}", err.kind),
        );
    }
}

impl RetryModel {
    /// Runs every try of `req` and returns the reply with `spent`, the
    /// usage of the failed tries before it, kept apart so `complete` returns
    /// the reply's own usage and `complete_billed` bills every try. On
    /// failure returns the last failure billed with all of it.
    async fn complete_tries(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let mut failures = 0;
        let mut spent = Usage::default();
        loop {
            let failed = match self.inner.complete_split(req).await {
                Ok((reply, more)) => {
                    spent += more;
                    return Ok((reply, spent));
                }
                Err(failed) => failed,
            };
            spent += failed.usage;
            failures += 1;
            match self.policy.next_delay_ms(failures, &failed.error) {
                Some(ms) => {
                    self.trace_retry(failures, ms, &failed.error);
                    self.sleep.sleep(ms).await
                }
                None => return Err(spent_on(failed.error, spent)),
            }
        }
    }

    /// Streams every try of `req` as `complete_tries` runs them, moving on
    /// only while no delta has reached `on_delta`, and returns the reply and
    /// the spend of the failed tries, or the last failure billed with all of
    /// it.
    async fn stream_tries(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let mut failures = 0;
        let mut spent = Usage::default();
        loop {
            let mut emitted = false;
            let result = self
                .inner
                .stream_split(req, &mut |d: &Delta| {
                    emitted = true;
                    on_delta(d);
                })
                .await;
            let failed = match result {
                Ok((reply, more)) => {
                    spent += more;
                    return Ok((reply, spent));
                }
                Err(failed) => failed,
            };
            spent += failed.usage;
            if emitted {
                return Err(spent_on(failed.error, spent));
            }
            failures += 1;
            match self.policy.next_delay_ms(failures, &failed.error) {
                Some(ms) => {
                    self.trace_retry(failures, ms, &failed.error);
                    self.sleep.sleep(ms).await
                }
                None => return Err(spent_on(failed.error, spent)),
            }
        }
    }
}

#[async_trait]
impl Model for RetryModel {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn prices_replies(&self) -> bool {
        self.inner.prices_replies()
    }

    fn failures_carry_usage(&self) -> bool {
        self.inner.failures_carry_usage()
    }

    fn meter_price(&self) -> Option<Price> {
        self.inner.meter_price()
    }

    fn extra_calls(&self, req: &CompletionRequest) -> u32 {
        let tries = self.policy.max_attempts;
        assert!((1..=10).contains(&tries), "new checks the attempt range");
        let per_try = self.inner.extra_calls(req).saturating_add(1);
        per_try.saturating_mul(tries) - 1
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.complete_tries(req)
            .await
            .map(|(reply, _)| reply)
            .map_err(|failed| failed.error)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.stream_tries(req, on_delta)
            .await
            .map(|(reply, _)| reply)
            .map_err(|failed| failed.error)
    }

    async fn complete_billed(
        &self,
        req: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.complete_tries(req)
            .await
            .map(|(reply, spent)| with_spent(reply, spent))
    }

    async fn stream_billed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        self.stream_tries(req, on_delta)
            .await
            .map(|(reply, spent)| with_spent(reply, spent))
    }

    async fn complete_split(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        self.complete_tries(req).await
    }

    async fn stream_split(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        self.stream_tries(req, on_delta).await
    }
}

/// Adds `spent`, the usage of the failed tries before `reply`, to the
/// reply, so a caller bills every try a wrapper made.
fn with_spent(mut reply: CompletionResponse, spent: Usage) -> CompletionResponse {
    reply.usage += spent;
    reply
}

/// The failure a wrapper returns after its last try: `error`, billed
/// with `spent`, the usage every failed try reported.
fn spent_on(error: ProviderError, spent: Usage) -> FailedCall {
    FailedCall {
        error,
        usage: spent,
    }
}

/// Tries an ordered list of models and returns the first success, or
/// the last error when all fail.
///
/// A stream moves on only while no delta has reached the caller.
/// `complete` and `stream` return the reply's own usage; the `*_billed`
/// methods add every failed model's usage. `extra_calls` counts a call to
/// every model in the chain, each with its own extra calls, so a run
/// reserves the worst case of all of them. See [`RetryModel`] for an
/// example that chains both.
pub struct FallbackModel {
    id: String,
    models: Vec<Box<dyn Model>>,
}

impl FallbackModel {
    /// Builds a fallback chain from `first` then each of `rest`, so the
    /// chain is never empty.
    ///
    /// Its id is the model ids joined by commas.
    pub fn new(first: Box<dyn Model>, rest: Vec<Box<dyn Model>>) -> Self {
        let mut models = vec![first];
        models.extend(rest);
        let id = models.iter().map(|m| m.id()).collect::<Vec<_>>().join(",");
        Self { id, models }
    }
}

impl FallbackModel {
    /// Runs every try of `req` and returns the reply with `spent`, the
    /// usage of the failed tries before it, kept apart so `complete` returns
    /// the reply's own usage and `complete_billed` bills every try. On
    /// failure returns the last failure billed with all of it.
    async fn complete_tries(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        assert!(
            !self.models.is_empty(),
            "a fallback chain always holds a model"
        );
        let mut spent = Usage::default();
        let mut last = None;
        for model in &self.models {
            match model.complete_split(req).await {
                Ok((reply, more)) => {
                    spent += more;
                    return Ok((reply, spent));
                }
                Err(failed) => {
                    spent += failed.usage;
                    last = Some(failed.error);
                }
            }
        }
        Err(spent_on(last.expect("the loop ran at least once"), spent))
    }

    /// Streams every try of `req` as `complete_tries` runs them, moving on
    /// only while no delta has reached `on_delta`, and returns the reply and
    /// the spend of the failed tries, or the last failure billed with all of
    /// it.
    async fn stream_tries(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        assert!(
            !self.models.is_empty(),
            "a fallback chain always holds a model"
        );
        let mut spent = Usage::default();
        let mut last = None;
        for model in &self.models {
            let mut emitted = false;
            let result = model
                .stream_split(req, &mut |d: &Delta| {
                    emitted = true;
                    on_delta(d);
                })
                .await;
            match result {
                Ok((reply, more)) => {
                    spent += more;
                    return Ok((reply, spent));
                }
                Err(failed) => {
                    spent += failed.usage;
                    if emitted {
                        return Err(spent_on(failed.error, spent));
                    }
                    last = Some(failed.error);
                }
            }
        }
        Err(spent_on(last.expect("the loop ran at least once"), spent))
    }
}

#[async_trait]
impl Model for FallbackModel {
    fn id(&self) -> &str {
        &self.id
    }

    fn prices_replies(&self) -> bool {
        self.models.iter().all(|m| m.prices_replies())
    }

    fn failures_carry_usage(&self) -> bool {
        self.models.iter().any(|m| m.failures_carry_usage())
    }

    fn meter_price(&self) -> Option<Price> {
        let first = self.models.first()?.meter_price()?;
        let same = self.models.iter().all(|m| m.meter_price() == Some(first));
        same.then_some(first)
    }

    fn extra_calls(&self, req: &CompletionRequest) -> u32 {
        let calls = self.models.iter().fold(0u32, |sum, m| {
            sum.saturating_add(m.extra_calls(req).saturating_add(1))
        });
        assert!(calls >= 1, "a fallback chain always holds a model");
        calls - 1
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.complete_tries(req)
            .await
            .map(|(reply, _)| reply)
            .map_err(|failed| failed.error)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.stream_tries(req, on_delta)
            .await
            .map(|(reply, _)| reply)
            .map_err(|failed| failed.error)
    }

    async fn complete_billed(
        &self,
        req: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.complete_tries(req)
            .await
            .map(|(reply, spent)| with_spent(reply, spent))
    }

    async fn stream_billed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        self.stream_tries(req, on_delta)
            .await
            .map(|(reply, spent)| with_spent(reply, spent))
    }

    async fn complete_split(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        self.complete_tries(req).await
    }

    async fn stream_split(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        self.stream_tries(req, on_delta).await
    }
}

/// Fills in `usage.cost_usd_micros` from catalog prices on every reply.
///
/// `Catalog::connect` wraps each model in one;
/// [`price`](MeteredModel::price) exposes the rates and whether they were
/// verified. It prices its own replies, so a retry or fallback over it
/// bills the sum of its priced tries.
pub struct MeteredModel {
    inner: Box<dyn Model>,
    price: Price,
}

impl MeteredModel {
    /// Wraps `inner`, pricing its replies with `price`.
    ///
    /// The inner model's id is kept.
    pub fn new(inner: Box<dyn Model>, price: Price) -> Self {
        Self { inner, price }
    }

    /// Returns the price this meter applies, including `verified`, so a
    /// budget can refuse to treat an unverified zero as free.
    ///
    /// Never changes after [`new`](MeteredModel::new).
    pub fn price(&self) -> Price {
        self.price
    }

    fn priced(&self, mut reply: CompletionResponse) -> CompletionResponse {
        reply.usage.cost_usd_micros = self.price.reply_cost_usd_micros(&reply);
        reply
    }

    /// Prices `failed`, a failed call to `req`, at this price with
    /// `Price::failure_cost_usd_micros`: its tokens plus the fee of every
    /// web search `req` allows, or 0 when it reported no usage.
    fn priced_failure(&self, req: &CompletionRequest, mut failed: FailedCall) -> FailedCall {
        failed.usage.cost_usd_micros = self.price.failure_cost_usd_micros(req, &failed.usage);
        failed
    }
}

#[async_trait]
impl Model for MeteredModel {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn prices_replies(&self) -> bool {
        true
    }

    fn failures_carry_usage(&self) -> bool {
        self.inner.failures_carry_usage()
    }

    fn meter_price(&self) -> Option<Price> {
        Some(self.price)
    }

    fn extra_calls(&self, req: &CompletionRequest) -> u32 {
        self.inner.extra_calls(req)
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
        self.inner
            .complete_billed(req)
            .await
            .map(|reply| self.priced(reply))
            .map_err(|failed| self.priced_failure(req, failed))
    }

    async fn stream_billed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        self.inner
            .stream_billed(req, on_delta)
            .await
            .map(|reply| self.priced(reply))
            .map_err(|failed| self.priced_failure(req, failed))
    }
}
