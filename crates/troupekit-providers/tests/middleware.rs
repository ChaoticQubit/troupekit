use crate::common::{PLANTED_PROMPT, assert_failures, child_tracer, traced_and_logged};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::message::{Message, Role};
use troupekit_providers::catalog::Price;
use troupekit_providers::middleware::{
    FallbackModel, MeteredModel, RetryModel, RetryPolicy, Sleep,
};
use troupekit_providers::model::{FailedCall, Model};
use troupekit_providers::request::{CompletionRequest, CompletionResponse, Delta, StopReason};

enum Step {
    Reply,
    Fail(ProviderError),
    DeltaThenFail(ProviderError),
}

struct Fake {
    id: String,
    script: Mutex<VecDeque<Step>>,
    calls: Arc<AtomicUsize>,
}

fn fake(id: &str, steps: Vec<Step>) -> (Box<dyn Model>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Fake {
        id: id.into(),
        script: Mutex::new(steps.into()),
        calls: calls.clone(),
    };
    (Box::new(model), calls)
}

fn reply() -> CompletionResponse {
    CompletionResponse {
        message: Message::text(Role::Assistant, "ok"),
        usage: Usage {
            input_tokens: 1000,
            output_tokens: 2000,
            cost_usd_micros: 0,
            ..Default::default()
        },
        stop: StopReason::EndTurn,
    }
}

impl Fake {
    fn next(&self) -> Step {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .expect("script ran out")
    }
}

#[async_trait]
impl Model for Fake {
    fn id(&self) -> &str {
        &self.id
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        match self.next() {
            Step::Reply => Ok(reply()),
            Step::Fail(e) | Step::DeltaThenFail(e) => Err(e),
        }
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        let text = Delta::TextDelta { text: "ok".into() };
        match self.next() {
            Step::Reply => {
                on_delta(&text);
                Ok(reply())
            }
            Step::Fail(e) => Err(e),
            Step::DeltaThenFail(e) => {
                on_delta(&text);
                Err(e)
            }
        }
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<u64>>);

#[async_trait]
impl Sleep for Recorder {
    async fn sleep(&self, ms: u64) {
        self.0.lock().unwrap().push(ms);
    }
}

fn err(kind: ProviderErrorKind) -> ProviderError {
    ProviderError::new(kind, "x")
}

fn policy() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 3,
        base_delay_ms: 100,
        max_delay_ms: 5000,
    }
}

fn retrying(inner: Box<dyn Model>, policy: RetryPolicy) -> (RetryModel, Arc<Recorder>) {
    let sleeps = Arc::new(Recorder::default());
    (
        RetryModel::new(inner, policy)
            .unwrap()
            .with_sleep(sleeps.clone()),
        sleeps,
    )
}

fn req() -> CompletionRequest {
    CompletionRequest::user("hi", 10)
}

#[tokio::test]
async fn retries_retryable_errors_with_backoff_and_server_delays() {
    let limited = err(ProviderErrorKind::RateLimited).with_retry_after(1200);
    let (inner, calls) = fake(
        "a",
        vec![
            Step::Fail(err(ProviderErrorKind::Server)),
            Step::Fail(limited),
            Step::Reply,
        ],
    );
    let (model, sleeps) = retrying(inner, policy());
    assert_eq!(model.complete(&req()).await.unwrap(), reply());
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(*sleeps.0.lock().unwrap(), vec![100, 1200]);
    assert_eq!(model.id(), "a");
}

#[tokio::test]
async fn extra_calls_cover_every_try_the_retry_bills() {
    let server = || Step::Fail(err(ProviderErrorKind::Server));
    let (inner, calls) = fake("a", vec![server(), server(), server()]);
    let (model, _) = retrying(inner, policy());
    let request = req();
    let failed = model.complete_billed(&request).await.unwrap_err();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let extra = model.extra_calls(&request);
    assert_eq!(extra, 2, "three tries are the first call and two more");
    let bound = u64::from(request.max_tokens);
    assert_eq!(failed.usage.output_tokens, 3 * bound);
    assert!(
        failed.usage.output_tokens <= u64::from(extra + 1) * bound,
        "the retry billed more calls than it reported"
    );

    let (inner, _) = fake("a", vec![]);
    let twice = RetryPolicy {
        max_attempts: 2,
        ..policy()
    };
    let (once_retried, _) = retrying(inner, twice);
    let (nested, _) = retrying(Box::new(once_retried), policy());
    assert_eq!(nested.extra_calls(&request), 5, "three tries of two calls");
}

#[tokio::test]
async fn stops_at_max_attempts_and_on_permanent_errors() {
    let server = || Step::Fail(err(ProviderErrorKind::Server));
    let (inner, calls) = fake("a", vec![server(), server(), server(), Step::Reply]);
    let (model, sleeps) = retrying(inner, policy());
    assert_eq!(
        model.complete(&req()).await.unwrap_err().kind,
        ProviderErrorKind::Server
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(*sleeps.0.lock().unwrap(), vec![100, 200]);

    let (inner, calls) = fake(
        "a",
        vec![Step::Fail(err(ProviderErrorKind::Auth)), Step::Reply],
    );
    let (model, sleeps) = retrying(inner, policy());
    assert_eq!(
        model.complete(&req()).await.unwrap_err().kind,
        ProviderErrorKind::Auth
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(sleeps.0.lock().unwrap().is_empty());

    let too_long = err(ProviderErrorKind::RateLimited).with_retry_after(60_000);
    let (inner, calls) = fake("a", vec![Step::Fail(too_long), Step::Reply]);
    let (model, _) = retrying(inner, policy());
    assert_eq!(
        model.complete(&req()).await.unwrap_err().retry_after_ms,
        Some(60_000)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stream_retries_only_before_the_first_delta() {
    let (inner, calls) = fake(
        "a",
        vec![Step::Fail(err(ProviderErrorKind::Network)), Step::Reply],
    );
    let (model, _) = retrying(inner, policy());
    let mut seen = 0;
    assert!(
        model
            .stream(&req(), &mut |_: &Delta| seen += 1)
            .await
            .is_ok()
    );
    assert_eq!((calls.load(Ordering::SeqCst), seen), (2, 1));

    let (inner, calls) = fake(
        "a",
        vec![
            Step::DeltaThenFail(err(ProviderErrorKind::Network)),
            Step::Reply,
        ],
    );
    let (model, _) = retrying(inner, policy());
    let mut seen = 0;
    assert_eq!(
        model
            .stream(&req(), &mut |_: &Delta| seen += 1)
            .await
            .unwrap_err()
            .kind,
        ProviderErrorKind::Network
    );
    assert_eq!((calls.load(Ordering::SeqCst), seen), (1, 1));
}

#[test]
fn checks_policies_and_caps_backoff() {
    for bad in [
        RetryPolicy {
            max_attempts: 0,
            ..policy()
        },
        RetryPolicy {
            max_attempts: 11,
            ..policy()
        },
        RetryPolicy {
            base_delay_ms: 6000,
            ..policy()
        },
    ] {
        let (inner, _) = fake("a", vec![]);
        assert_eq!(
            RetryModel::new(inner, bad).err().unwrap().kind,
            ProviderErrorKind::BadRequest
        );
    }
    let wide = RetryPolicy {
        max_attempts: 100,
        ..policy()
    };
    assert_eq!(
        wide.next_delay_ms(7, &err(ProviderErrorKind::Server)),
        Some(5000)
    );
    assert_eq!(
        wide.next_delay_ms(90, &err(ProviderErrorKind::Server)),
        Some(5000)
    );
    assert_eq!(wide.next_delay_ms(1, &err(ProviderErrorKind::Decode)), None);
}

#[test]
#[should_panic(expected = "before any failure")]
fn a_delay_before_any_failure_is_a_bug() {
    let _ = policy().next_delay_ms(0, &err(ProviderErrorKind::Server));
}

#[tokio::test]
async fn fallback_tries_models_in_order() {
    let (a, a_calls) = fake(
        "a",
        vec![
            Step::Fail(err(ProviderErrorKind::Auth)),
            Step::Fail(err(ProviderErrorKind::Server)),
        ],
    );
    let (b, b_calls) = fake(
        "b",
        vec![Step::Reply, Step::Fail(err(ProviderErrorKind::RateLimited))],
    );
    let model = FallbackModel::new(a, vec![b]);
    assert_eq!(model.id(), "a,b");
    assert_eq!(model.complete(&req()).await.unwrap(), reply());
    assert_eq!(
        model.complete(&req()).await.unwrap_err().kind,
        ProviderErrorKind::RateLimited
    );
    assert_eq!(
        (
            a_calls.load(Ordering::SeqCst),
            b_calls.load(Ordering::SeqCst)
        ),
        (2, 2)
    );
}

#[tokio::test]
async fn fallback_stream_stops_after_a_delta() {
    let (a, _) = fake(
        "a",
        vec![Step::DeltaThenFail(err(ProviderErrorKind::Server))],
    );
    let (b, b_calls) = fake("b", vec![Step::Reply]);
    let model = FallbackModel::new(a, vec![b]);
    let mut sink = |_: &Delta| {};
    assert_eq!(
        model.stream(&req(), &mut sink).await.unwrap_err().kind,
        ProviderErrorKind::Server
    );
    assert_eq!(b_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn meter_fills_in_the_cost() {
    let price = Price {
        input_usd_micros_per_mtok: 3_000_000,
        output_usd_micros_per_mtok: 15_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    };
    let (inner, _) = fake("a", vec![Step::Reply, Step::Reply]);
    let model = MeteredModel::new(inner, price);
    assert_eq!(model.price(), price);
    assert_eq!(
        model.complete(&req()).await.unwrap().usage.cost_usd_micros,
        33_000
    );
    let mut sink = |_: &Delta| {};
    assert_eq!(
        model
            .stream(&req(), &mut sink)
            .await
            .unwrap()
            .usage
            .cost_usd_micros,
        33_000
    );
}

#[test]
fn metered_models_and_chains_of_them_price_their_own_replies() {
    let metered = || MeteredModel::new(fake("m", vec![]).0, Price::FREE);
    assert!(!fake("a", vec![]).0.prices_replies());
    assert!(metered().prices_replies());
    let (retry, _) = retrying(Box::new(metered()), policy());
    assert!(retry.prices_replies());
    let all = FallbackModel::new(Box::new(metered()), vec![Box::new(metered())]);
    assert!(all.prices_replies());
    let mixed = FallbackModel::new(Box::new(metered()), vec![fake("b", vec![]).0]);
    assert!(!mixed.prices_replies());
}

/// A model that answers from a script of billed results: a reply, or a
/// failure carrying the usage its provider reported.
struct BilledFake(Mutex<VecDeque<Result<CompletionResponse, FailedCall>>>);

fn billed(script: Vec<Result<CompletionResponse, FailedCall>>) -> Box<dyn Model> {
    Box::new(BilledFake(Mutex::new(script.into())))
}

fn spent(tokens: u64) -> FailedCall {
    FailedCall {
        error: err(ProviderErrorKind::Server),
        usage: Usage {
            input_tokens: tokens,
            output_tokens: tokens,
            cost_usd_micros: 0,
            ..Default::default()
        },
    }
}

impl BilledFake {
    fn next(&self) -> Result<CompletionResponse, FailedCall> {
        self.0.lock().unwrap().pop_front().expect("script ran out")
    }
}

#[async_trait]
impl Model for BilledFake {
    fn id(&self) -> &str {
        "billed"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.next().map_err(|failed| failed.error)
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.next().map_err(|failed| failed.error)
    }

    async fn complete_billed(
        &self,
        _: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.next()
    }

    async fn stream_billed(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        self.next()
    }
}

#[tokio::test]
async fn retries_bill_every_failed_try() {
    let mut want = reply().usage;
    want += spent(5).usage;
    let (model, _) = retrying(billed(vec![Err(spent(5)), Ok(reply())]), policy());
    assert_eq!(model.complete_billed(&req()).await.unwrap().usage, want);
    let (model, _) = retrying(billed(vec![Err(spent(5)), Ok(reply())]), policy());
    let streamed = model
        .stream_billed(&req(), &mut |_: &Delta| {})
        .await
        .unwrap();
    assert_eq!(streamed.usage, want);
    let (model, _) = retrying(
        billed(vec![Err(spent(5)), Err(spent(5)), Err(spent(5))]),
        policy(),
    );
    let failed = model.complete_billed(&req()).await.unwrap_err();
    assert_eq!(failed.usage, spent(15).usage, "three tries billed");
    assert_eq!(failed.error.kind, ProviderErrorKind::Server);
}

#[tokio::test]
async fn plain_calls_return_the_replys_own_usage() {
    let (model, _) = retrying(billed(vec![Err(spent(5)), Ok(reply())]), policy());
    assert_eq!(model.complete(&req()).await.unwrap(), reply());
    let (model, _) = retrying(billed(vec![Err(spent(5)), Ok(reply())]), policy());
    let streamed = model.stream(&req(), &mut |_: &Delta| {}).await.unwrap();
    assert_eq!(streamed, reply());
    let model = FallbackModel::new(billed(vec![Err(spent(5))]), vec![billed(vec![Ok(reply())])]);
    assert_eq!(model.complete(&req()).await.unwrap(), reply());
    let model = FallbackModel::new(billed(vec![Err(spent(5))]), vec![billed(vec![Ok(reply())])]);
    let streamed = model.stream(&req(), &mut |_: &Delta| {}).await.unwrap();
    assert_eq!(streamed, reply());
}

#[tokio::test]
async fn split_keeps_every_nested_failed_try_apart_from_the_reply() {
    let (plain, _) = retrying(billed(vec![Ok(reply())]), policy());
    let (got, kept) = plain.complete_split(&req()).await.unwrap();
    assert_eq!((got, kept), (reply(), Usage::default()));
    let (inner, _) = retrying(billed(vec![Err(spent(5)), Ok(reply())]), policy());
    let (outer, _) = retrying(Box::new(inner), policy());
    let (got, kept) = outer.complete_split(&req()).await.unwrap();
    assert_eq!((got, kept), (reply(), spent(5).usage));
    let (inner, _) = retrying(billed(vec![Err(spent(5)), Ok(reply())]), policy());
    let model = FallbackModel::new(billed(vec![Err(spent(2))]), vec![Box::new(inner)]);
    let (got, kept) = model
        .stream_split(&req(), &mut |_: &Delta| {})
        .await
        .unwrap();
    let mut want = spent(2).usage;
    want += spent(5).usage;
    assert_eq!((got, kept), (reply(), want));
}

#[tokio::test]
async fn fallback_bills_every_failed_model() {
    let model = FallbackModel::new(billed(vec![Err(spent(5))]), vec![billed(vec![Ok(reply())])]);
    let mut want = reply().usage;
    want += spent(5).usage;
    assert_eq!(model.complete_billed(&req()).await.unwrap().usage, want);
    let model = FallbackModel::new(
        billed(vec![Err(spent(5))]),
        vec![billed(vec![Err(spent(2))])],
    );
    let failed = model
        .stream_billed(&req(), &mut |_: &Delta| {})
        .await
        .unwrap_err();
    let mut want = spent(5).usage;
    want += spent(2).usage;
    assert_eq!(failed.usage, want);
}

#[tokio::test]
async fn fallback_extra_calls_cover_every_model_it_bills() {
    let server = || Step::Fail(err(ProviderErrorKind::Server));
    let (first, _) = fake("a", vec![server()]);
    let (second, _) = fake("b", vec![server()]);
    let model = FallbackModel::new(first, vec![second]);
    let request = req();
    let failed = model.complete_billed(&request).await.unwrap_err();
    let extra = model.extra_calls(&request);
    assert_eq!(extra, 1, "two models are the first call and one more");
    let bound = u64::from(request.max_tokens);
    assert_eq!(failed.usage.output_tokens, 2 * bound);
    assert!(
        failed.usage.output_tokens <= u64::from(extra + 1) * bound,
        "the fallback billed more calls than it reported"
    );

    let (first, _) = fake("a", vec![]);
    let (inner, _) = fake("b", vec![]);
    let (retried, _) = retrying(inner, policy());
    let chained = FallbackModel::new(first, vec![Box::new(retried)]);
    assert_eq!(chained.extra_calls(&request), 3, "one call and three tries");
}

#[tokio::test]
async fn meter_prices_a_failed_call_and_keeps_its_error() {
    let price = Price {
        input_usd_micros_per_mtok: 1_000_000,
        output_usd_micros_per_mtok: 2_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    };
    let model = MeteredModel::new(billed(vec![Err(spent(10)), Err(spent(10))]), price);
    let failed = model.complete_billed(&req()).await.unwrap_err();
    assert_eq!(failed.usage.cost_usd_micros, 30, "10 in at 1, 10 out at 2");
    assert_eq!(
        model.complete(&req()).await.unwrap_err(),
        err(ProviderErrorKind::Server)
    );
}

#[test]
fn a_meter_price_is_known_only_when_every_try_meters_at_one_price() {
    let other = Price {
        input_usd_micros_per_mtok: 1,
        ..Price::FREE
    };
    let metered = |price| MeteredModel::new(fake("m", vec![]).0, price);
    assert_eq!(fake("a", vec![]).0.meter_price(), None);
    assert_eq!(metered(other).meter_price(), Some(other));
    let (retry, _) = retrying(Box::new(metered(other)), policy());
    assert_eq!(retry.meter_price(), Some(other));
    let same = FallbackModel::new(Box::new(metered(other)), vec![Box::new(metered(other))]);
    assert_eq!(same.meter_price(), Some(other));
    let split = FallbackModel::new(
        Box::new(metered(other)),
        vec![Box::new(metered(Price::FREE))],
    );
    assert_eq!(split.meter_price(), None);
    let mixed = FallbackModel::new(Box::new(metered(other)), vec![fake("b", vec![]).0]);
    assert_eq!(mixed.meter_price(), None);
}

/// A request that allows `max_uses` hosted web searches.
/// Output: the request.
fn search_req(max_uses: u32) -> CompletionRequest {
    use troupekit_core::tool::{HostedTool, ToolSpec};
    let hosted = HostedTool::WebSearch { max_uses };
    let mut req = req();
    req.tools = vec![ToolSpec {
        name: hosted.name().into(),
        description: "d".into(),
        schema: serde_json::json!({"type": "object"}),
        hosted: Some(hosted),
    }];
    req
}

fn bound(req: &CompletionRequest) -> Usage {
    Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: u64::from(req.max_tokens),
        cost_usd_micros: 0,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_model_that_reports_no_usage_bills_a_failure_at_the_request_bound() {
    let r = req();
    for kind in [
        ProviderErrorKind::Server,
        ProviderErrorKind::Network,
        ProviderErrorKind::Stalled,
        ProviderErrorKind::Decode,
        ProviderErrorKind::Host,
    ] {
        let (model, _) = fake("a", vec![Step::Fail(err(kind)), Step::Fail(err(kind))]);
        let failed = model.complete_billed(&r).await.unwrap_err();
        assert_eq!(failed.usage, bound(&r), "{kind:?} was billed nothing");
        let streamed = model
            .stream_billed(&r, &mut |_: &Delta| {})
            .await
            .unwrap_err();
        assert_eq!(
            streamed.usage,
            bound(&r),
            "{kind:?} stream was billed nothing"
        );
    }
    for kind in [
        ProviderErrorKind::RateLimited,
        ProviderErrorKind::Auth,
        ProviderErrorKind::BadRequest,
    ] {
        let (model, _) = fake("a", vec![Step::Fail(err(kind))]);
        let failed = model.complete_billed(&r).await.unwrap_err();
        assert_eq!(
            failed.usage,
            Usage::default(),
            "a refused {kind:?} is never billed"
        );
    }
    let (inner, _) = fake(
        "a",
        vec![
            Step::Fail(err(ProviderErrorKind::Server)),
            Step::Fail(err(ProviderErrorKind::Server)),
            Step::Fail(err(ProviderErrorKind::Server)),
        ],
    );
    let (model, _) = retrying(inner, policy());
    let failed = model.complete_billed(&r).await.unwrap_err();
    let mut want = bound(&r);
    want += bound(&r);
    want += bound(&r);
    assert_eq!(failed.usage, want, "each retried try is billed");
}

#[tokio::test]
async fn meter_bills_every_allowed_search_on_a_failed_call() {
    let price = Price {
        input_usd_micros_per_mtok: 1_000_000,
        output_usd_micros_per_mtok: 2_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 10_000,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    };
    let r = search_req(3);
    let model = MeteredModel::new(billed(vec![Err(spent(10)), Err(spent(10))]), price);
    let failed = model.complete_billed(&r).await.unwrap_err();
    assert_eq!(
        failed.usage.cost_usd_micros,
        30 + 3 * 10_000,
        "a failed call that reached the provider dropped its search fees"
    );
    let streamed = model
        .stream_billed(&r, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(streamed.usage.cost_usd_micros, 30 + 3 * 10_000);
    let refused = MeteredModel::new(
        billed(vec![Err(FailedCall::from(err(ProviderErrorKind::Auth)))]),
        price,
    );
    let failed = refused.complete_billed(&r).await.unwrap_err();
    assert_eq!(
        failed.usage.cost_usd_micros, 0,
        "a refused call runs no search"
    );
}

#[tokio::test]
async fn meter_bills_the_search_allowance_of_a_failed_call_that_reached_the_vendor() {
    let price = Price {
        input_usd_micros_per_mtok: 1_000_000,
        output_usd_micros_per_mtok: 2_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 10_000,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    };
    let script = vec![Err(spent(10)), Err(err(ProviderErrorKind::Server).into())];
    let model = MeteredModel::new(billed(script), price);
    let failed = model.complete_billed(&search_req(2)).await.unwrap_err();
    assert_eq!(
        failed.usage.cost_usd_micros,
        30 + 20_000,
        "tokens plus 2 searches"
    );
    let failed = model.complete_billed(&search_req(2)).await.unwrap_err();
    assert_eq!(failed.usage.cost_usd_micros, 0, "never reached the vendor");
}

#[tokio::test]
async fn a_retry_is_a_warning_with_the_reason_of_the_failed_try() {
    let test = "middleware::a_retry_is_a_warning_with_the_reason_of_the_failed_try";
    if let Some(seen) = traced_and_logged(test) {
        let want = [("warn", "server"), ("warn", "rate_limited")];
        assert_failures(&seen, "model.retry", &want);
        return;
    }
    let failed = |kind| Step::Fail(ProviderError::new(kind, PLANTED_PROMPT));
    let (inner, _) = fake(
        "m",
        vec![
            failed(ProviderErrorKind::Server),
            failed(ProviderErrorKind::RateLimited),
            Step::Reply,
        ],
    );
    let model = RetryModel::new(inner, RetryPolicy::default())
        .unwrap()
        .with_sleep(Arc::new(Recorder::default()));
    let req = CompletionRequest::user(PLANTED_PROMPT, 10);
    child_tracer().in_scope(model.complete(&req)).await.unwrap();
}

type Scripted = (bool, Result<CompletionResponse, FailedCall>);

#[derive(Clone, Default)]
struct Methods(Arc<Mutex<Vec<&'static str>>>);

impl Methods {
    fn seen(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().clone()
    }
}

struct Tries {
    script: Mutex<VecDeque<Scripted>>,
    methods: Methods,
}

fn tries(script: Vec<Scripted>) -> (Box<dyn Model>, Methods) {
    let methods = Methods::default();
    let model = Tries {
        script: Mutex::new(script.into()),
        methods: methods.clone(),
    };
    (Box::new(model), methods)
}

impl Tries {
    fn next(&self, method: &'static str) -> Scripted {
        self.methods.0.lock().unwrap().push(method);
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .expect("script ran out")
    }
}

#[async_trait]
impl Model for Tries {
    fn id(&self) -> &str {
        "tries"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!("a wrapper asks for the billed call")
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("a wrapper asks for the billed call")
    }

    async fn complete_billed(
        &self,
        _: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.next("complete").1
    }

    async fn stream_billed(
        &self,
        _: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        let (emits, result) = self.next("stream");
        if emits {
            on_delta(&Delta::ToolCallArgs {
                index: 0,
                json: "{".into(),
            });
        }
        result
    }
}

fn cut(tokens: u64, kind: ProviderErrorKind) -> FailedCall {
    FailedCall {
        error: err(kind),
        ..spent(tokens)
    }
}

async fn run(
    model: &dyn Model,
    streamed: bool,
    seen: &mut usize,
) -> Result<CompletionResponse, FailedCall> {
    if streamed {
        model
            .stream_billed(&req(), &mut |_: &Delta| *seen += 1)
            .await
    } else {
        model.complete_billed(&req()).await
    }
}

#[tokio::test]
async fn a_retried_stream_stops_at_a_delta_and_bills_every_try() {
    let (inner, methods) = tries(vec![
        (false, Err(cut(5, ProviderErrorKind::RateLimited))),
        (true, Err(cut(2, ProviderErrorKind::Network))),
    ]);
    let (model, sleeps) = retrying(inner, policy());
    let mut seen = 0;
    let failed = run(&model, true, &mut seen).await.unwrap_err();
    assert_eq!(failed.usage, spent(7).usage);
    assert_eq!(failed.error.kind, ProviderErrorKind::Network);
    assert_eq!(methods.seen(), ["stream", "stream"]);
    assert_eq!(*sleeps.0.lock().unwrap(), [100]);
    assert_eq!(seen, 1);
}

#[tokio::test]
async fn a_streamed_retry_warns_only_for_the_try_that_runs_again() {
    let test = "middleware::a_streamed_retry_warns_only_for_the_try_that_runs_again";
    if let Some(seen) = traced_and_logged(test) {
        assert_failures(&seen, "model.retry", &[("warn", "server")]);
        return;
    }
    let (inner, _) = tries(vec![
        (false, Err(cut(1, ProviderErrorKind::Server))),
        (true, Err(cut(1, ProviderErrorKind::Network))),
    ]);
    let (model, _) = retrying(inner, policy());
    let mut seen = 0;
    let call = run(&model, true, &mut seen);
    assert!(child_tracer().in_scope(call).await.is_err());
}

#[tokio::test]
async fn whole_and_streamed_retries_bill_and_wait_alike() {
    for (streamed, method) in [(false, "complete"), (true, "stream")] {
        let (inner, methods) = tries(vec![
            (false, Err(cut(1, ProviderErrorKind::Server))),
            (false, Err(cut(2, ProviderErrorKind::Server))),
            (false, Err(cut(3, ProviderErrorKind::RateLimited))),
        ]);
        let (model, sleeps) = retrying(inner, policy());
        let failed = run(&model, streamed, &mut 0).await.unwrap_err();
        assert_eq!(failed.usage, spent(6).usage, "streamed {streamed}");
        assert_eq!(failed.error.kind, ProviderErrorKind::RateLimited);
        assert_eq!(methods.seen(), [method; 3]);
        assert_eq!(*sleeps.0.lock().unwrap(), [100, 200]);
    }
}

#[tokio::test]
async fn whole_and_streamed_fallbacks_bill_every_model_alike() {
    for (streamed, method) in [(false, "complete"), (true, "stream")] {
        let (a, a_methods) = tries(vec![(false, Err(cut(5, ProviderErrorKind::Server)))]);
        let (b, b_methods) = tries(vec![(false, Err(cut(2, ProviderErrorKind::Network)))]);
        let model = FallbackModel::new(a, vec![b]);
        let failed = run(&model, streamed, &mut 0).await.unwrap_err();
        assert_eq!(failed.usage, spent(7).usage, "streamed {streamed}");
        assert_eq!(failed.error.kind, ProviderErrorKind::Network);
        assert_eq!(
            (a_methods.seen(), b_methods.seen()),
            (vec![method], vec![method])
        );
    }
}

#[tokio::test]
async fn a_fallback_stream_stops_at_a_delta_and_bills_every_model() {
    let (a, _) = tries(vec![(false, Err(cut(5, ProviderErrorKind::Server)))]);
    let (b, _) = tries(vec![(true, Err(cut(2, ProviderErrorKind::Network)))]);
    let (c, c_methods) = tries(vec![]);
    let model = FallbackModel::new(a, vec![b, c]);
    let mut seen = 0;
    let failed = run(&model, true, &mut seen).await.unwrap_err();
    assert_eq!(failed.usage, spent(7).usage);
    assert_eq!(failed.error.kind, ProviderErrorKind::Network);
    assert!(c_methods.seen().is_empty());
    assert_eq!(seen, 1);
}
