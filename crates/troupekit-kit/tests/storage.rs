use crate::common::*;
use troupekit::Storage;

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_checkpoints_allow_resume() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let built = greeter()
        .checkpoints(Storage::sqlite(&path))
        .build()
        .await
        .unwrap();
    let first = built.run_with("I am Ada").await.unwrap();
    let again = built.resume(first.run_id()).await.unwrap();
    assert_eq!(again, "Hello! You said: I am Ada");
    let reopened = greeter()
        .checkpoints(Storage::sqlite(&path))
        .build()
        .await
        .unwrap();
    assert_eq!(
        reopened.resume(first.run_id()).await.unwrap(),
        "Hello! You said: I am Ada"
    );
    let unknown = reopened.resume(troupekit_core::ids::RunId::new()).await;
    assert!(matches!(unknown, Err(troupekit::KitError::Config { .. })));
}

#[tokio::test]
async fn memory_checkpoints_do_not_grow_across_runs() {
    let built = greeter()
        .checkpoints(Storage::memory())
        .build()
        .await
        .unwrap();
    let first = built.run_with("one").await.unwrap();
    built.run("two").await.unwrap();
    let err = built.resume(first.run_id()).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "agent `greeter`: resume needs Storage::sqlite(..) or Storage::custom(..) checkpoints"
    );
}

#[tokio::test]
async fn custom_store_keeps_runs_for_resume() {
    let store = std::sync::Arc::new(troupekit_core::inmem::InMemCheckpoints::default());
    let built = greeter()
        .checkpoints(Storage::custom(store))
        .build()
        .await
        .unwrap();
    let first = built.run_with("Ada").await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            built.resume(first.run_id()).await.unwrap(),
            "Hello! You said: Ada"
        );
    }
}

#[cfg(feature = "sqlite")]
async fn exhausted_run(
    path: &std::path::Path,
    model: std::sync::Arc<troupekit_graph::testing::FnModel>,
) -> troupekit_core::ids::RunId {
    let err = greeter()
        .model_client(model)
        .retries(1)
        .checkpoints(Storage::sqlite(path))
        .run("hi")
        .await
        .unwrap_err();
    match err {
        troupekit::KitError::Retries {
            run_id, attempts, ..
        } => {
            assert_eq!(attempts, 1);
            run_id
        }
        other => panic!("expected Retries, got {other}"),
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn resume_keeps_the_retry_budget_of_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let model = failing_model(troupekit_core::error::ProviderErrorKind::Server);
    let run_id = exhausted_run(&path, model.clone()).await;
    assert_eq!(model.calls(), 2);
    let again = greeter()
        .model_client(model.clone())
        .retries(1)
        .checkpoints(Storage::sqlite(&path))
        .build()
        .await
        .unwrap();
    let err = again.resume(run_id).await.unwrap_err();
    assert!(
        matches!(err, troupekit::KitError::Retries { attempts: 1, .. }),
        "{err}"
    );
    assert_eq!(
        model.calls(),
        2,
        "an exhausted run makes no further model call"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn resume_refuses_a_run_of_another_agent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let run_id = exhausted_run(
        &path,
        failing_model(troupekit_core::error::ProviderErrorKind::Server),
    )
    .await;
    let other = troupekit::Agent::new("other")
        .instructions("Greet the user.")
        .model("fake/m")
        .model_client(echo_model())
        .retries(5)
        .checkpoints(Storage::sqlite(&path))
        .build()
        .await
        .unwrap();
    let err = other.resume(run_id).await.unwrap_err().to_string();
    assert!(err.contains("was started by agent `greeter`"), "{err}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn resume_applies_the_stricter_current_limits() {
    use troupekit_core::store::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let model = troupekit_graph::testing::FnModel::new("fake/m", |_req| {
        Err(troupekit_core::error::ProviderError::new(
            troupekit_core::error::ProviderErrorKind::Server,
            "busy",
        ))
    });
    let err = greeter()
        .model_client(std::sync::Arc::new(model))
        .retries(0)
        .checkpoints(Storage::sqlite(&path))
        .run("hi")
        .await
        .unwrap_err();
    let troupekit::KitError::Retries { run_id, .. } = err else {
        panic!("expected Retries, got {err}");
    };
    let ledger = std::sync::Arc::new(troupekit_agent::InMemoryLedger::default());
    let spent = troupekit_core::event::Usage {
        input_tokens: 0,
        output_tokens: 0,
        cost_usd_micros: 1_000,
        ..Default::default()
    };
    ledger.record("user-1", spent).await.unwrap();
    let capped = troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 10,
        }),
        ..Default::default()
    };
    let strict = greeter()
        .retries(5)
        .limits(capped)
        .ledger(ledger)
        .checkpoints(Storage::sqlite(&path))
        .build()
        .await
        .unwrap();
    let resumed = strict.resume(run_id).await;
    assert!(
        matches!(resumed, Err(troupekit::KitError::Paused { .. })),
        "{resumed:?}"
    );
}

#[cfg(feature = "sqlite")]
struct GatedModel {
    entered: tokio::sync::Notify,
    gate: tokio::sync::Semaphore,
    calls: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl troupekit_providers::Model for GatedModel {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(
        &self,
        _req: &troupekit_providers::CompletionRequest,
    ) -> Result<troupekit_providers::CompletionResponse, troupekit_core::error::ProviderError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.entered.notify_one();
        let _open = self.gate.acquire().await.unwrap();
        troupekit_graph::testing::text_reply("paid", 1)
    }

    async fn stream(
        &self,
        req: &troupekit_providers::CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d troupekit_providers::Delta) + Send),
    ) -> Result<troupekit_providers::CompletionResponse, troupekit_core::error::ProviderError> {
        self.complete(req).await
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn two_store_handles_cannot_both_spend_the_last_room() {
    use std::sync::Arc;
    use troupekit_core::store::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let model = Arc::new(GatedModel {
        entered: tokio::sync::Notify::new(),
        gate: tokio::sync::Semaphore::new(0),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let price = troupekit_providers::Price {
        output_usd_micros_per_mtok: 1_000_000,
        ..troupekit_providers::Price::FREE
    };
    let limits = troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user:9".into(),
            max_usd_micros: 1_500,
        }),
        ..Default::default()
    };
    let agent = |ledger: Arc<dyn UsageLedger>| {
        troupekit::Agent::new("payer")
            .instructions("Answer.")
            .model("fake/m")
            .model_client(model.clone())
            .price(price)
            .max_tokens(1_000)
            .retries(0)
            .limits(limits.clone())
            .ledger(ledger)
    };
    let first_store = troupekit_store_sqlite::SqliteStore::open(&path)
        .await
        .unwrap();
    let second_store = troupekit_store_sqlite::SqliteStore::open(&path)
        .await
        .unwrap();
    let first = agent(Arc::new(first_store)).build().await.unwrap();
    let second = agent(Arc::new(second_store.clone())).build().await.unwrap();
    let running = first.run("hi");
    tokio::pin!(running);
    tokio::select! {
        done = &mut running => panic!("the first run ended with the gate shut: {done:?}"),
        () = model.entered.notified() => {}
    }
    let refused = tokio::time::timeout(std::time::Duration::from_secs(10), second.run("hi"))
        .await
        .expect("the second run reached the model: the first run's hold was not seen");
    assert!(
        matches!(
            &refused,
            Err(troupekit::KitError::Paused {
                reason: troupekit_core::event::PauseReason::Budget { limit },
                ..
            }) if limit == "user_held"
        ),
        "{refused:?}"
    );
    model.gate.add_permits(1);
    assert_eq!(running.await.unwrap(), "paid");
    assert_eq!(model.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let spent = second_store.period_total("user:9").await.unwrap();
    assert!(
        spent > 0 && spent <= 1_000,
        "one call billed within its estimate: {spent}"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn two_store_handles_cannot_both_start_the_last_cloud_call() {
    use std::sync::Arc;
    use troupekit_core::store::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("route.db");
    let model = Arc::new(GatedModel {
        entered: tokio::sync::Notify::new(),
        gate: tokio::sync::Semaphore::new(0),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let capped = troupekit_providers::route::RoutePolicy::parse(
        "route.toml",
        "name = \"office\"\n[budget]\ncloud_usd_per_day = 0.0001\n[[target]]\nid = \"cloud\"\n",
    )
    .unwrap();
    let paid = troupekit_providers::Price {
        input_usd_micros_per_mtok: 100_000_000,
        ..troupekit_providers::Price::FREE
    };
    let agent = |ledger: Arc<dyn UsageLedger>| {
        troupekit::Agent::new("router")
            .instructions("Answer.")
            .model("fake/m")
            .model_client(model.clone())
            .price(paid)
            .retries(0)
            .route(capped.clone())
            .ledger(ledger)
    };
    let first = agent(Arc::new(
        troupekit_store_sqlite::SqliteStore::open(&path)
            .await
            .unwrap(),
    ))
    .build()
    .await
    .unwrap();
    let second = agent(Arc::new(
        troupekit_store_sqlite::SqliteStore::open(&path)
            .await
            .unwrap(),
    ))
    .build()
    .await
    .unwrap();
    let running = first.run("hi");
    tokio::pin!(running);
    tokio::select! {
        done = &mut running => panic!("the first run ended with the gate shut: {done:?}"),
        () = model.entered.notified() => {}
    }
    let refused = tokio::time::timeout(std::time::Duration::from_secs(10), second.run("hi"))
        .await
        .expect("the second handle started a cloud call: the first call's hold was not seen")
        .unwrap_err();
    assert!(refused.to_string().contains("in-flight"), "{refused}");
    model.gate.add_permits(1);
    assert_eq!(running.await.unwrap(), "paid");
    assert_eq!(model.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_cancelled_cloud_call_gives_its_cap_room_back() {
    use std::sync::Arc;
    use troupekit_providers::Model;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cancel.db");
    let model = Arc::new(GatedModel {
        entered: tokio::sync::Notify::new(),
        gate: tokio::sync::Semaphore::new(0),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let capped = troupekit_providers::route::RoutePolicy::parse(
        "route.toml",
        "name = \"office\"\n[budget]\ncloud_usd_per_day = 0.0001\n[[target]]\nid = \"cloud\"\n",
    )
    .unwrap();
    let paid = troupekit_providers::Price {
        input_usd_micros_per_mtok: 100_000_000,
        ..troupekit_providers::Price::FREE
    };
    let store = Arc::new(
        troupekit_store_sqlite::SqliteStore::open(&path)
            .await
            .unwrap(),
    );
    let routed = troupekit_providers::route::RoutedModel::builder(capped)
        .remote("cloud", model.clone(), paid)
        .ledger(store)
        .clock(Arc::new(troupekit_core::clock::FixedClock::new(
            1_800_000_000_000,
        )))
        .build()
        .unwrap();
    let request = troupekit_providers::CompletionRequest::user("hi", 16);
    {
        let mut cancelled = Box::pin(routed.complete(&request));
        tokio::select! {
            done = &mut cancelled => panic!("the call ended with the gate shut: {done:?}"),
            () = model.entered.notified() => {}
        }
    }
    model.gate.add_permits(16);
    let mut answer = None;
    for _ in 0..100 {
        match routed.complete(&request).await {
            Ok(reply) => {
                answer = Some(reply.message.text_content());
                break;
            }
            Err(e) => {
                assert!(e.to_string().contains("in-flight"), "{e}");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }
    assert_eq!(
        answer.as_deref(),
        Some("paid"),
        "the cancelled call still holds the day's cloud room"
    );
    assert_eq!(model.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}
