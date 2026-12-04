use crate::common;

use common::*;
use serde_json::Value;
use std::sync::Arc;
use troupekit_core::error::ProviderErrorKind;
use troupekit_core::event::Usage;
use troupekit_core::secret::Secret;
use troupekit_providers::catalog::{Catalog, CatalogError};
use troupekit_providers::model::MAX_REPLY_BYTES;
use troupekit_providers::request::{CacheMode, CompletionRequest};
use troupekit_providers::transport::{Scripted, ScriptedTransport, Transport};

const CATALOG: &str = troupekit_providers::BUILTIN_CATALOG;

fn key() -> Option<Secret> {
    Some(Secret::new("test-key".into()).unwrap())
}

#[tokio::test]
async fn connect_with_returns_a_metered_model_for_the_vendor() {
    let catalog = Catalog::load(CATALOG).unwrap();
    let transport = Arc::new(ScriptedTransport::new(vec![Scripted::body(
        200,
        golden_text("anthropic_reply.json"),
    )]));
    let model = catalog
        .connect_with("anthropic/claude-opus-5-5", key(), transport.clone())
        .unwrap();
    assert_eq!(model.id(), "anthropic/claude-opus-5-5");
    let mut req = CompletionRequest::user("hi", 64);
    req.temperature = Some(0.3);
    let reply = model.complete(&req).await.unwrap();
    assert_eq!(
        reply.usage.cost_usd_micros, 641,
        "10 input at 4, 2 cache reads at 0.2 and 30 output at 20 micros: 640.4, rounded up"
    );
    let sent = &transport.sent()[0];
    assert_eq!(sent.url, "https://api.anthropic.com/v1/messages");
    assert_eq!(sent.header("x-api-key"), Some("test-key"));
    let body: Value = serde_json::from_slice(sent.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["model"], "claude-opus-5-5");
    assert!(body.get("temperature").is_none());
}

#[tokio::test]
async fn local_vendors_take_unlisted_models_and_send_no_key() {
    let catalog = Catalog::load(CATALOG).unwrap();
    let transport = Arc::new(ScriptedTransport::new(vec![Scripted::body(
        200,
        golden_text("openai_reply.json"),
    )]));
    let model = catalog
        .connect_with("ollama/qwen3:8b", key(), transport.clone())
        .unwrap();
    assert_eq!(
        model
            .complete(&CompletionRequest::user("hi", 64))
            .await
            .unwrap()
            .usage
            .cost_usd_micros,
        0
    );
    let sent = &transport.sent()[0];
    assert_eq!(sent.url, "http://localhost:11434/v1/chat/completions");
    assert!(sent.header("authorization").is_none());
}

#[test]
fn connect_errors_name_the_problem() {
    let catalog = Catalog::load(CATALOG).unwrap();
    let transport = || Arc::new(ScriptedTransport::default()) as Arc<dyn Transport>;
    assert!(matches!(
        catalog.connect_with("anthropic", key(), transport()),
        Err(CatalogError::BadSelector(_))
    ));
    assert!(matches!(
        catalog.connect_with("nobody/x", key(), transport()),
        Err(CatalogError::UnknownVendor(_))
    ));
    assert!(matches!(
        catalog.connect_with("anthropic/claude-nope", key(), transport()),
        Err(CatalogError::UnknownModel(_))
    ));
    assert!(matches!(
        catalog.connect_with("anthropic/claude-opus-5-5", None, transport()),
        Err(CatalogError::MissingKey(_))
    ));
    assert!(
        catalog
            .connect_with("lmstudio/local-model", None, transport())
            .is_ok()
    );
    assert!(
        catalog
            .connect_with("openrouter/anthropic/claude-opus-5.5", key(), transport())
            .is_ok()
    );
}

#[cfg(feature = "reqwest")]
#[test]
fn connect_builds_a_reqwest_backed_model_offline() {
    let catalog = Catalog::load(CATALOG).unwrap();
    let model = catalog.connect("google/gemini-3.8-flash", key()).unwrap();
    assert_eq!(model.id(), "google/gemini-3.8-flash");
}

const NO_WRITE_RATE: &str = r#"
[[vendor]]
id = "plain"
name = "Plain"
protocol = "openai"
base_url = "https://h.test/v1"
auth = "bearer"
price_source = "https://h.test/prices"

[[vendor.model]]
id = "m-1"
context_window = 100000
input_usd_micros_per_mtok = 1000000
output_usd_micros_per_mtok = 2000000
price_verified = true
"#;

fn unread_reply() -> Scripted {
    Scripted::body(200, vec![b' '; MAX_REPLY_BYTES + 1])
}

fn bound(req: &CompletionRequest) -> Usage {
    Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: u64::from(req.max_tokens),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_unread_reply_to_a_cache_marked_anthropic_request_bills_the_cold_write() {
    let catalog = Catalog::load(CATALOG).unwrap();
    let selector = "anthropic/claude-opus-5-5";
    let price = catalog.price(selector).unwrap();
    let transport = Arc::new(ScriptedTransport::new(vec![unread_reply(), unread_reply()]));
    let model = catalog.connect_with(selector, key(), transport).unwrap();
    let mut req = CompletionRequest::user("hi", 64);
    assert!(req.cache.unwrap_or_default().uses_provider());
    let cold = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(cold.error.kind, ProviderErrorKind::Decode);
    assert_eq!(cold.usage.cache_write_tokens, req.max_input_tokens());
    assert_eq!(
        cold.usage.cost_usd_micros,
        price.worst_case_cost_usd_micros(&bound(&req))
    );
    assert!(
        cold.usage.cost_usd_micros > price.cost_usd_micros(&bound(&req)),
        "a cold write the vendor may have made was billed at the plain input rate"
    );

    req.cache = Some(CacheMode::Off);
    let plain = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(
        plain.usage.cache_write_tokens, 0,
        "a request with no cache mark writes nothing"
    );
    assert_eq!(
        plain.usage.cost_usd_micros,
        price.cost_usd_micros(&bound(&req))
    );
}

#[tokio::test]
async fn an_unread_reply_with_no_write_rate_on_openai_bills_the_plain_bound() {
    let catalog = Catalog::load(NO_WRITE_RATE).unwrap();
    let price = catalog.price("plain/m-1").unwrap();
    assert!(price.cache_write_usd_micros_per_mtok.is_none());
    let transport = Arc::new(ScriptedTransport::new(vec![unread_reply()]));
    let model = catalog.connect_with("plain/m-1", key(), transport).unwrap();
    let req = CompletionRequest::user("hi", 64);
    assert!(req.cache.unwrap_or_default().uses_provider());
    let failed = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(
        failed.usage.cache_write_tokens, 0,
        "automatic caching was billed a write"
    );
    assert_eq!(
        failed.usage.cost_usd_micros,
        price.cost_usd_micros(&bound(&req))
    );
    assert!(failed.usage.cost_usd_micros < price.worst_case_cost_usd_micros(&bound(&req)));
}
