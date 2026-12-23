use crate::error::KitError;
use async_trait::async_trait;
use std::sync::{Arc, OnceLock};
use troupekit_agent::ModelHandle;
use troupekit_core::error::ProviderError;
use troupekit_core::event::Usage;
use troupekit_core::secret::Secret;
use troupekit_providers::wire::AuthStyle;
use troupekit_providers::{
    BUILTIN_CATALOG, Catalog, CatalogError, CompletionRequest, CompletionResponse, Delta,
    FailedCall, MeteredModel, Model, Price, Transport,
};

pub(crate) fn builtin_catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| match Catalog::load(BUILTIN_CATALOG) {
        Ok(catalog) => catalog,
        Err(e) => panic!("the built-in catalog is valid: {e}"),
    })
}

pub(crate) struct ModelChoice<'a> {
    pub agent: &'a str,
    pub selector: &'a str,
    pub catalog: &'a Catalog,
    pub client: Option<Arc<dyn Model>>,
    pub price: Option<Price>,
    pub api_key: Option<Secret>,
    pub api_key_env: Option<&'a str>,
    pub transport: Option<Arc<dyn Transport>>,
}

pub(crate) fn resolve(mut choice: ModelChoice<'_>) -> Result<ModelHandle, KitError> {
    let agent = choice.agent;
    let selector = choice.selector;
    if let Some(price) = &choice.price {
        price
            .check_order()
            .map_err(|problem| KitError::config(agent, format!("price: {problem}")))?;
    }
    if let Some(client) = choice.client.take() {
        let price = choice
            .price
            .or_else(|| choice.catalog.price(selector).ok())
            .unwrap_or(Price::FREE);
        let key = trace_secret(selector, choice.api_key.take(), choice.api_key_env);
        let model = match key {
            Some(key) => Arc::new(KeyFree { client, key }) as Arc<dyn Model>,
            None => client,
        };
        return Ok(ModelHandle { model, price });
    }
    if !selector.contains('/') {
        return Err(KitError::config(
            agent,
            format!("model alias `{selector}` needs .model_client(..)"),
        ));
    }
    let catalog_price = choice
        .catalog
        .price(selector)
        .map_err(|source| catalog_error(agent, choice.catalog, source))?;
    let price = choice.price.unwrap_or(catalog_price);
    let vendor_id = selector.split_once('/').map_or(selector, |(v, _)| v);
    let vendor = choice.catalog.vendor(vendor_id);
    assert!(vendor.is_some(), "a priced selector names a catalog vendor");
    let catalog = choice.catalog;
    let (key, transport) = key_and_transport(choice, vendor_id, vendor.map(|v| v.auth))?;
    let model = catalog
        .connect_with(selector, key, transport)
        .map_err(|source| catalog_error(agent, catalog, source))?;
    let model = if price == catalog_price {
        model
    } else {
        Box::new(MeteredModel::new(model, price))
    };
    Ok(ModelHandle {
        model: Arc::from(model),
        price,
    })
}

#[cfg(feature = "knowledge")]
pub(crate) fn default_embedder(
    choice: ModelChoice<'_>,
) -> Result<Arc<dyn troupekit_context::embed::Embedder>, KitError> {
    let agent = choice.agent;
    let none = |why: String| {
        KitError::config(
            agent,
            format!("knowledge needs an embedder: {why}; call Knowledge::embedder(..)"),
        )
    };
    let Some((vendor_id, _)) = choice.selector.split_once('/') else {
        return Err(none(format!(
            "model alias `{}` names no vendor",
            choice.selector
        )));
    };
    let Some(spec) = choice
        .catalog
        .embedding_specs()
        .iter()
        .find(|e| e.vendor == vendor_id)
    else {
        return Err(none(format!(
            "vendor `{vendor_id}` has no embedding model in the catalog"
        )));
    };
    let vendor = choice.catalog.vendor(vendor_id);
    assert!(
        vendor.is_some(),
        "a catalog embedding row names a catalog vendor"
    );
    let catalog = choice.catalog;
    let (key, transport) = key_and_transport(choice, vendor_id, vendor.map(|v| v.auth))?;
    let selector = format!("{}/{}", spec.vendor, spec.id);
    let embedder = catalog
        .embedder_with(&selector, key, transport)
        .map_err(|source| catalog_error(agent, catalog, source))?;
    Ok(Arc::new(embedder))
}

/// Returns the key to send, none for a keyless vendor, and the transport,
/// failing on a missing key before a missing transport.
fn key_and_transport(
    choice: ModelChoice<'_>,
    vendor_id: &str,
    auth: Option<AuthStyle>,
) -> Result<(Option<Secret>, Arc<dyn Transport>), KitError> {
    let key = match auth {
        Some(AuthStyle::NoKey) => None,
        _ => Some(key_for(vendor_id, choice.api_key, choice.api_key_env)?),
    };
    let transport = match choice.transport {
        Some(t) => t,
        None => default_transport(choice.agent)?,
    };
    Ok((key, transport))
}

/// The caller's model client, with the agent's key replaced by
/// `[redacted]` in the message of every error it returns. Catalog clients
/// do this themselves.
struct KeyFree {
    client: Arc<dyn Model>,
    key: Secret,
}

impl KeyFree {
    fn clean(&self, mut error: ProviderError) -> ProviderError {
        error.message = error.message.replace(self.key.expose(), "[redacted]");
        error
    }

    fn clean_failed(&self, mut failed: FailedCall) -> FailedCall {
        failed.error = self.clean(failed.error);
        failed
    }
}

#[async_trait]
impl Model for KeyFree {
    fn id(&self) -> &str {
        self.client.id()
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.client.complete(req).await.map_err(|e| self.clean(e))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        let reply = self.client.stream(req, on_delta).await;
        reply.map_err(|e| self.clean(e))
    }

    fn prices_replies(&self) -> bool {
        self.client.prices_replies()
    }

    fn failures_carry_usage(&self) -> bool {
        self.client.failures_carry_usage()
    }

    fn meter_price(&self) -> Option<Price> {
        self.client.meter_price()
    }

    fn extra_calls(&self, req: &CompletionRequest) -> u32 {
        self.client.extra_calls(req)
    }

    async fn complete_billed(
        &self,
        req: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        let reply = self.client.complete_billed(req).await;
        reply.map_err(|f| self.clean_failed(f))
    }

    async fn stream_billed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        let reply = self.client.stream_billed(req, on_delta).await;
        reply.map_err(|f| self.clean_failed(f))
    }

    async fn complete_split(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let reply = self.client.complete_split(req).await;
        reply.map_err(|f| self.clean_failed(f))
    }

    async fn stream_split(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let reply = self.client.stream_split(req, on_delta).await;
        reply.map_err(|f| self.clean_failed(f))
    }
}

pub(crate) fn trace_secret(
    selector: &str,
    key: Option<Secret>,
    env: Option<&str>,
) -> Option<Secret> {
    match selector.split_once('/') {
        Some((vendor, _)) => key_for(vendor, key, env).ok(),
        None => key.or_else(|| env_key(env?)),
    }
}

fn key_for(vendor: &str, key: Option<Secret>, env: Option<&str>) -> Result<Secret, KitError> {
    if let Some(key) = key {
        return Ok(key);
    }
    let env = env.map_or_else(|| default_key_env(vendor), str::to_string);
    env_key(&env).ok_or_else(|| KitError::MissingKey {
        vendor: vendor.to_string(),
        env,
    })
}

fn env_key(name: &str) -> Option<Secret> {
    std::env::var(name).ok().and_then(|v| Secret::new(v).ok())
}

fn default_key_env(vendor: &str) -> String {
    format!("{}_API_KEY", vendor.to_ascii_uppercase().replace('-', "_"))
}

#[cfg(feature = "reqwest")]
pub(crate) fn default_transport(agent: &str) -> Result<Arc<dyn Transport>, KitError> {
    let transport = troupekit_providers::reqwest_transport::ReqwestTransport::new()
        .map_err(|e| KitError::config(agent, format!("HTTP client: {}", e.message)))?;
    Ok(Arc::new(transport))
}

#[cfg(not(feature = "reqwest"))]
pub(crate) fn default_transport(agent: &str) -> Result<Arc<dyn Transport>, KitError> {
    Err(KitError::config(
        agent,
        "no HTTP transport: enable the `reqwest` feature or call .transport(..)",
    ))
}

fn catalog_error(agent: &str, catalog: &Catalog, source: CatalogError) -> KitError {
    let hint = match &source {
        CatalogError::UnknownModel(selector) => {
            let vendor = selector
                .split_once('/')
                .map_or(selector.as_str(), |(v, _)| v);
            let models = catalog
                .vendor(vendor)
                .map(|v| {
                    v.models
                        .iter()
                        .map(|m| m.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            format!("known models for {vendor}: {models}")
        }
        CatalogError::UnknownVendor(_) => {
            let vendors: Vec<&str> = catalog.vendors().iter().map(|v| v.id.as_str()).collect();
            format!("known vendors: {}", vendors.join(", "))
        }
        _ => "write the model as vendor/model, for example openai/gpt-6-luna".to_string(),
    };
    KitError::Catalog {
        agent: agent.to_string(),
        source,
        hint,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_catalog_loads() {
        let catalog = builtin_catalog();
        assert!(catalog.vendor("openai").is_some());
        assert!(catalog.price("openai/gpt-6-luna").is_ok());
    }

    #[test]
    fn default_key_env_upper_cases_and_maps_dashes() {
        assert_eq!(default_key_env("openai"), "OPENAI_API_KEY");
        assert_eq!(default_key_env("lm-studio"), "LM_STUDIO_API_KEY");
    }
}

#[cfg(test)]
mod prelude_tests {
    use super::*;
    use troupekit_providers::request::CompletionRequest;
    use troupekit_providers::transport::{Scripted, ScriptedTransport};

    const SET_ENV: &str = "CARGO_PKG_NAME";
    #[cfg(any(feature = "knowledge", not(feature = "reqwest")))]
    const UNSET_ENV: &str = "TROUPEKIT_KIT_TEST_NEVER_SET";

    fn choice<'a>(
        selector: &'a str,
        catalog: &'a Catalog,
        api_key: Option<&str>,
        api_key_env: Option<&'a str>,
        transport: Option<Arc<dyn Transport>>,
    ) -> ModelChoice<'a> {
        ModelChoice {
            agent: "a",
            selector,
            catalog,
            client: None,
            price: None,
            api_key: api_key.map(|k| Secret::new(k.to_string()).unwrap()),
            api_key_env,
            transport,
        }
    }

    fn refusing() -> Arc<ScriptedTransport> {
        Arc::new(ScriptedTransport::new(vec![Scripted::body(401, "no")]))
    }

    fn bearer_of_env() -> String {
        format!("Bearer {}", std::env::var(SET_ENV).unwrap())
    }

    async fn chat_sends(api_key: Option<&str>, authorization: &str) -> bool {
        let transport = refusing();
        let handle = resolve(choice(
            "openai/gpt-6-luna",
            builtin_catalog(),
            api_key,
            Some(SET_ENV),
            Some(transport.clone()),
        ))
        .unwrap();
        let request = CompletionRequest::user("hi", 10);
        assert!(handle.model.complete(&request).await.is_err());
        transport.sent()[0].header("authorization") == Some(authorization)
    }

    #[tokio::test]
    async fn chat_takes_the_explicit_key_before_the_env_var() {
        assert!(chat_sends(Some("fake-key"), "Bearer fake-key").await);
        assert!(chat_sends(None, &bearer_of_env()).await);
    }

    #[cfg(not(feature = "reqwest"))]
    #[test]
    fn a_missing_key_wins_over_a_missing_transport() {
        let chat = resolve(choice(
            "openai/gpt-6-luna",
            builtin_catalog(),
            None,
            Some(UNSET_ENV),
            None,
        ));
        assert!(matches!(chat, Err(KitError::MissingKey { .. })));
        #[cfg(feature = "knowledge")]
        {
            let embedder = default_embedder(choice(
                "openai/gpt-6-luna",
                builtin_catalog(),
                None,
                Some(UNSET_ENV),
                None,
            ));
            assert!(matches!(embedder, Err(KitError::MissingKey { .. })));
        }
    }

    #[cfg(feature = "knowledge")]
    fn embedding_catalog(auth: &str) -> Catalog {
        Catalog::load(&format!(
            "[[vendor]]\nid = \"kv\"\nname = \"KV\"\nprotocol = \"openai_compatible\"\nbase_url = \"https://kv.test/v1\"\nauth = \"{auth}\"\n\n[[embedding]]\nvendor = \"kv\"\nid = \"e\"\ndims = 2\nmax_batch = 2\ninput_usd_micros_per_mtok = 0\nprice_verified = false\n"
        ))
        .unwrap()
    }

    #[cfg(feature = "knowledge")]
    async fn embed_authorization(auth: &str, api_key: Option<&str>, env: &str) -> Option<String> {
        let catalog = embedding_catalog(auth);
        let transport = refusing();
        let embedder = default_embedder(choice(
            "kv/chat",
            &catalog,
            api_key,
            Some(env),
            Some(transport.clone()),
        ))
        .unwrap();
        assert!(embedder.embed(&["hi".to_string()]).await.is_err());
        transport.sent()[0]
            .header("authorization")
            .map(str::to_string)
    }

    #[cfg(feature = "knowledge")]
    #[tokio::test]
    async fn embedder_takes_the_explicit_key_before_the_env_var() {
        assert_eq!(
            embed_authorization("bearer", Some("fake-key"), SET_ENV)
                .await
                .as_deref(),
            Some("Bearer fake-key")
        );
        assert_eq!(
            embed_authorization("bearer", None, SET_ENV).await,
            Some(bearer_of_env())
        );
    }

    #[cfg(feature = "knowledge")]
    #[tokio::test]
    async fn a_keyless_embedder_vendor_sends_no_key() {
        assert_eq!(
            embed_authorization("none", Some("fake-key"), UNSET_ENV).await,
            None
        );
        assert_eq!(embed_authorization("none", None, UNSET_ENV).await, None);
    }

    #[cfg(feature = "knowledge")]
    #[test]
    fn an_embedder_without_a_key_names_the_env_var() {
        let catalog = embedding_catalog("bearer");
        for (env, named) in [(Some(UNSET_ENV), UNSET_ENV), (None, "KV_API_KEY")] {
            let result = default_embedder(choice("kv/chat", &catalog, None, env, None));
            assert!(
                matches!(result, Err(KitError::MissingKey { ref vendor, ref env })
                    if vendor == "kv" && env == named),
                "{named}"
            );
        }
    }
}
