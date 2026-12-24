//! The user spend cap holds across two Postgres pools that serve one
//! agent each. Needs `TROUPEKIT_PG_URL`; without it the case prints a
//! named skip, and fails when `TROUPEKIT_PG_REQUIRED` is set.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use troupekit_core::event::Usage;
use troupekit_core::message::{Message, Role};
use troupekit_core::secret::Secret;
use troupekit_core::store::*;
use troupekit_store_postgres::{PgStore, PgStoreBuilder};

fn url(case: &str) -> Option<String> {
    match std::env::var("TROUPEKIT_PG_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var_os("TROUPEKIT_PG_REQUIRED").is_some() => {
            panic!("{case}: TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not")
        }
        Err(_) => {
            std::io::stderr()
                .write_all(format!("SKIP {case}: TROUPEKIT_PG_URL is not set\n").as_bytes())
                .unwrap();
            None
        }
    }
}

fn fresh_schema() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "t_{}_{}_{}",
        std::process::id(),
        nanos,
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn builder(url: &str, schema: &str) -> PgStoreBuilder {
    PgStore::builder()
        .url(Secret::new(url.into()).unwrap())
        .schema(schema)
}

/// A paid model that takes 500 ms to answer, so every host's admission
/// happens while the first admitted call is still in flight.
#[derive(Default)]
struct Slow(std::sync::atomic::AtomicUsize, &'static str);

#[async_trait::async_trait]
impl troupekit_providers::model::Model for Slow {
    fn id(&self) -> &str {
        self.1
    }

    async fn complete(
        &self,
        _: &troupekit_providers::request::CompletionRequest,
    ) -> Result<
        troupekit_providers::request::CompletionResponse,
        troupekit_core::error::ProviderError,
    > {
        self.0.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        Ok(troupekit_providers::request::CompletionResponse {
            message: Message::text(Role::Assistant, "paid"),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cost_usd_micros: 0,
                ..Default::default()
            },
            stop: troupekit_providers::request::StopReason::EndTurn,
        })
    }

    async fn stream(
        &self,
        req: &troupekit_providers::request::CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d troupekit_providers::request::Delta) + Send),
    ) -> Result<
        troupekit_providers::request::CompletionResponse,
        troupekit_core::error::ProviderError,
    > {
        self.complete(req).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_runs_on_two_pools_never_pass_the_user_cap_together() {
    let Some(url) = url("agent_runs_on_two_pools_never_pass_the_user_cap_together") else {
        return;
    };
    let schema = fresh_schema();
    let mut stores = Vec::new();
    for _ in 0..2 {
        stores.push(builder(&url, &schema).open().await.unwrap());
    }
    let model = Arc::new(Slow(Default::default(), "fake/m"));
    let mut agents = Vec::new();
    for store in &stores {
        let agent = troupekit_kit::Agent::new("payer")
            .instructions("Answer.")
            .model("fake/m")
            .model_client(model.clone())
            .price(troupekit_providers::catalog::Price {
                output_usd_micros_per_mtok: 1_000_000,
                ..troupekit_providers::catalog::Price::FREE
            })
            .max_tokens(1_000)
            .limits(troupekit_agent::Limits {
                user: Some(troupekit_agent::PeriodLimit {
                    key: "user-1".into(),
                    max_usd_micros: 1_500,
                }),
                ..Default::default()
            })
            .ledger(Arc::new(store.clone()))
            .retries(0)
            .build()
            .await
            .unwrap();
        agents.push(agent);
    }
    let (a, b) = tokio::join!(agents[0].run_with("Pay"), agents[1].run_with("Pay"));
    assert_eq!(
        model.0.load(Ordering::SeqCst),
        1,
        "a 1000 worst case fits a 1500 cap once; the other pool sees the hold: {:?} {:?}",
        a.as_ref().err(),
        b.as_ref().err()
    );
    assert!(stores[0].period_total("user-1").await.unwrap() <= 1_500);
    assert_eq!(
        stores[1].held_total("user-1").await.unwrap(),
        0,
        "the settled hold is gone"
    );
}
