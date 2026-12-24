use super::*;
use crate::request::{CompletionResponse, StopReason};
use std::collections::{BTreeMap, BTreeSet};
use troupekit_core::clock::FixedClock;
use troupekit_core::message::{Message, Role};
use troupekit_core::store::check_record_op;

const NOON: i64 = 20_800 * DAY_MS + DAY_MS / 2;

struct Hundred;

#[async_trait]
impl Model for Hundred {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        Ok(CompletionResponse {
            message: Message::text(Role::Assistant, "cloud"),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 10,
                cost_usd_micros: 100,
                ..Default::default()
            },
            stop: StopReason::EndTurn,
        })
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

/// One write the ledger was asked for: its key, its op and its cost.
type Write = (String, Option<String>, u64);

/// A ledger that remembers `(op, key)` as the stores do. The next `refuse`
/// writes fail with nothing added; the next `lose` writes after those land
/// and then fail, as a commit whose answer was lost does.
#[derive(Default)]
struct Store {
    totals: BTreeMap<String, u64>,
    ops: BTreeSet<(String, String)>,
    refuse: usize,
    lose: usize,
    writes: Vec<Write>,
}

#[derive(Default)]
struct Faulty(Mutex<Store>);

impl Faulty {
    fn write(&self, key: &str, usage: Usage, op: Option<&str>) -> Result<(), CoreError> {
        let mut store = self.0.lock().unwrap();
        let op = op.map(str::to_owned);
        let cost = usage.cost_usd_micros;
        store.writes.push((key.to_owned(), op.clone(), cost));
        if store.refuse > 0 {
            store.refuse -= 1;
            return Err(CoreError::Store("disk full".into()));
        }
        if op.is_none_or(|op| store.ops.insert((op, key.to_owned()))) {
            *store.totals.entry(key.to_owned()).or_default() += cost;
        }
        if store.lose > 0 {
            store.lose -= 1;
            return Err(CoreError::Store("connection reset".into()));
        }
        Ok(())
    }

    fn total(&self, key: &str) -> u64 {
        self.0.lock().unwrap().totals.get(key).copied().unwrap_or(0)
    }

    fn writes(&self) -> Vec<Write> {
        self.0.lock().unwrap().writes.clone()
    }
}

#[async_trait]
impl UsageLedger for Faulty {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        Ok(self.total(key))
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.write(key, usage, None)
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        check_record_op(op)?;
        self.write(key, usage, Some(op))
    }
}

struct Route {
    model: RoutedModel,
    ledger: Arc<Faulty>,
    clock: Arc<FixedClock>,
}

impl Route {
    fn without_a_cap() -> Self {
        let policy = RoutePolicy::parse("r.toml", "name = \"r\"\n[[target]]\nid = \"cloud\"\n");
        let ledger = Arc::new(Faulty::default());
        let clock = Arc::new(FixedClock::new(NOON));
        let price = Price {
            input_usd_micros_per_mtok: 1,
            output_usd_micros_per_mtok: 2,
            verified: true,
            long_context: None,
            search_usd_micros: 0,
            cache_read_usd_micros_per_mtok: None,
            cache_write_usd_micros_per_mtok: None,
        };
        let model = RoutedModel::builder(policy.unwrap())
            .remote("cloud", Arc::new(Hundred), price)
            .clock(clock.clone())
            .ledger(ledger.clone())
            .build()
            .unwrap();
        Route {
            model,
            ledger,
            clock,
        }
    }

    async fn charge(&self) {
        let request = CompletionRequest::user("hi", 16);
        self.model.complete(&request).await.unwrap();
    }

    fn parked(&self, key: &str) -> u64 {
        let owed = self.model.shared.pool.unrecorded.lock().unwrap();
        owed.usage(key).cost_usd_micros
    }

    fn nothing_parked(&self) -> bool {
        self.model.shared.pool.unrecorded.lock().unwrap().is_empty()
    }

    fn fail(&self, refuse: usize, lose: usize) {
        let mut store = self.ledger.0.lock().unwrap();
        store.refuse = refuse;
        store.lose = lose;
    }
}

#[tokio::test]
async fn a_write_that_landed_and_lost_its_answer_is_counted_once() {
    let route = Route::without_a_cap();
    let key = route.model.day_key();
    route.fail(0, 1);
    route.charge().await;
    assert_eq!(route.ledger.total(&key), 100);
    assert_eq!(route.parked(&key), 100);
    assert!(!route.nothing_parked(), "a waiting batch is parked spend");
    route.charge().await;
    assert_eq!(route.ledger.total(&key), 200);
    assert!(route.nothing_parked());
}

#[tokio::test]
async fn a_charge_that_arrives_before_the_repeat_is_a_later_batch() {
    let route = Route::without_a_cap();
    let key = route.model.day_key();
    route.fail(0, 2);
    route.charge().await;
    assert_eq!(route.parked(&key), 100);
    route.charge().await;
    assert_eq!(route.parked(&key), 200);
    route.charge().await;
    assert_eq!(route.parked(&key), 0);
    assert_eq!(route.ledger.total(&key), 300);
    let writes = route.ledger.writes();
    let costs: Vec<u64> = writes.iter().map(|w| w.2).collect();
    assert_eq!(costs, [100, 100, 100, 200]);
    assert_eq!(writes[0].1, writes[1].1);
    assert_eq!(writes[0].1, writes[2].1);
    assert_ne!(writes[0].1, writes[3].1);
}

#[tokio::test]
async fn a_write_that_did_not_land_is_repeated_under_its_op() {
    let route = Route::without_a_cap();
    let key = route.model.day_key();
    route.fail(1, 0);
    route.charge().await;
    assert_eq!(route.ledger.total(&key), 0);
    assert_eq!(route.parked(&key), 100);
    route.charge().await;
    assert_eq!(route.ledger.total(&key), 200);
    assert!(route.nothing_parked());
    let writes = route.ledger.writes();
    let ops: Vec<&str> = writes.iter().filter_map(|w| w.1.as_deref()).collect();
    assert_eq!(ops.len(), 3, "every write of loose spend carries an op");
    assert_eq!(ops[0], ops[1]);
    assert_ne!(ops[1], ops[2]);
    let id = ops[0].strip_prefix("route:").expect("a route op");
    assert!(id.parse::<RunId>().is_ok(), "the op holds a new id only");
}

#[tokio::test]
async fn an_error_over_several_passes_and_two_days_counts_every_charge_once() {
    let route = Route::without_a_cap();
    let first = route.model.day_key();
    route.fail(0, 3);
    route.charge().await;
    route.clock.advance(DAY_MS);
    let second = route.model.day_key();
    route.charge().await;
    assert_eq!((route.parked(&first), route.parked(&second)), (100, 100));
    route.charge().await;
    assert_eq!((route.parked(&first), route.parked(&second)), (0, 0));
    assert_eq!(route.ledger.total(&first), 100);
    assert_eq!(route.ledger.total(&second), 200);
}

#[test]
#[should_panic(expected = "a batch keeps its amount and op while it waits")]
fn a_batch_that_changed_while_it_waited_is_refused() {
    let mut owed = Parked::default();
    owed.loose.insert("day".into(), Usage::default());
    let mut sent = owed.next_batch("day").unwrap();
    sent.usage.cost_usd_micros += 1;
    owed.written("day", &sent);
}

#[tokio::test]
async fn a_failed_pass_records_all_that_is_owed_and_not_only_the_batch() {
    let route = Route::without_a_cap();
    route.fail(usize::MAX, 0);
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder().sink(sink.clone());
    let tracer = tracer.build().unwrap();
    for _ in 0..3 {
        tracer.in_scope(route.charge()).await;
    }
    drop(tracer);
    let owed: Vec<u64> = sink
        .lines()
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|r| r["fields"]["law"] == "route_spend_recorded")
        .map(|r| r["fields"]["owed_usd_micros"].as_u64().unwrap())
        .collect();
    assert_eq!(owed, [100, 200, 300]);
    assert_eq!(route.parked(&route.model.day_key()), 300);
}
