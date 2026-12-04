use serde_json::{Value, json};
use std::sync::Arc;
use troupekit::core::secret::Secret;
use troupekit::{Agent, KitError, Storage};
use troupekit_providers::Price;
use troupekit_providers::route::RoutePolicy;
use troupekit_providers::transport::{Scripted, ScriptedTransport};

const KEY: &str = "sk-TROUPEKIT-ROUTE-0123456789";

fn answer() -> Scripted {
    let events: Vec<Value> = vec![
        json!({"id": "c", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Done."}, "finish_reason": null}], "usage": null}),
        json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": null}),
        json!({"id": "c", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
    ];
    let body = events
        .iter()
        .map(|e| format!("data: {e}\n\n"))
        .collect::<String>()
        + "data: [DONE]\n\n";
    Scripted::chunked(&body, 64)
}

fn cloud_agent(transport: Arc<ScriptedTransport>) -> Agent {
    Agent::new("routed")
        .instructions("Answer in one word.")
        .model("openai/gpt-6-luna")
        .api_key(Secret::new(KEY.into()).unwrap())
        .transport(transport)
        .retries(0)
}

#[tokio::test]
async fn route_cap_survives_a_restart_on_sqlite_storage() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("app.db");
    let capped = RoutePolicy::parse(
        "office.toml",
        "name = \"office\"\n[budget]\ncloud_usd_per_day = 0.0001\n[[target]]\nid = \"cloud\"\n",
    )
    .unwrap();
    let paid = Price {
        input_usd_micros_per_mtok: 100_000_000,
        ..Price::FREE
    };
    let first = Arc::new(ScriptedTransport::new(vec![answer()]));
    let built = cloud_agent(first.clone())
        .price(paid)
        .route(capped.clone())
        .checkpoints(Storage::sqlite(&db))
        .build()
        .await
        .unwrap();
    assert_eq!(built.run("Go").await.unwrap(), "Done.");
    assert_eq!(first.sent().len(), 1);
    drop(built);

    let second = Arc::new(ScriptedTransport::new(vec![answer()]));
    let rebuilt = cloud_agent(second.clone())
        .price(paid)
        .route(capped)
        .checkpoints(Storage::sqlite(&db))
        .build()
        .await
        .unwrap();
    assert!(rebuilt.run("Go").await.is_err(), "the day's cap is spent");
    assert!(second.sent().is_empty(), "no cloud call past the cap");
}

#[tokio::test]
async fn private_agent_refuses_web_fetch_at_build() {
    let web = Arc::new(ScriptedTransport::new(vec![]));
    let fetch = troupekit_tools::web_fetch(web.clone(), 1000);
    let model = Arc::new(ScriptedTransport::new(vec![]));
    let err = cloud_agent(model)
        .private(true)
        .tool_arc(fetch)
        .build()
        .await
        .unwrap_err();
    assert!(
        matches!(err, KitError::Config { .. }),
        "expected a Config error, got {err}"
    );
    assert!(
        err.to_string().contains("network tool `web_fetch`"),
        "{err}"
    );
    assert!(web.sent().is_empty(), "nothing was fetched");
}
