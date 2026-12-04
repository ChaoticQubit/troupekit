use crate::agent::Agent;
use crate::error::KitError;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use troupekit_local::{LocalCatalog, LocalChat, LocalModel, ModelCache};
use troupekit_providers::{Price, Transport};

/// Where an on-device model comes from: a row id of the built-in local
/// catalog (`&str`), a GGUF file (`PathBuf`), or a loaded model
/// (`Arc<dyn LocalModel>`). Converts with `From`; read at `build`.
#[non_exhaustive]
#[derive(Clone)]
pub enum LocalChoice {
    Catalog(String),
    File(PathBuf),
    Model(Arc<dyn LocalModel>),
}

impl fmt::Debug for LocalChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LocalChoice::Catalog(id) => f.debug_tuple("Catalog").field(id).finish(),
            LocalChoice::File(path) => f.debug_tuple("File").field(path).finish(),
            LocalChoice::Model(_) => f.write_str("Model(..)"),
        }
    }
}

impl From<&str> for LocalChoice {
    fn from(id: &str) -> Self {
        LocalChoice::Catalog(id.to_string())
    }
}

impl From<String> for LocalChoice {
    fn from(id: String) -> Self {
        LocalChoice::Catalog(id)
    }
}

impl From<PathBuf> for LocalChoice {
    fn from(path: PathBuf) -> Self {
        LocalChoice::File(path)
    }
}

impl From<&Path> for LocalChoice {
    fn from(path: &Path) -> Self {
        LocalChoice::File(path.to_path_buf())
    }
}

impl From<Arc<dyn LocalModel>> for LocalChoice {
    fn from(model: Arc<dyn LocalModel>) -> Self {
        LocalChoice::Model(model)
    }
}

impl LocalChoice {
    fn key(&self) -> Option<String> {
        match self {
            LocalChoice::Catalog(id) => Some(format!("catalog:{id}")),
            LocalChoice::File(path) => Some(format!("file:{}", path.display())),
            LocalChoice::Model(_) => None,
        }
    }

    fn chat_id(&self) -> String {
        match self {
            LocalChoice::Catalog(id) => format!("local/{id}"),
            LocalChoice::File(path) => {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("model");
                format!("local/{stem}")
            }
            LocalChoice::Model(_) => "local/model".to_string(),
        }
    }
}

/// Models loaded during one `build`, by catalog id or file path, so two
/// graph nodes naming the same model share one load.
pub(crate) type Loads = BTreeMap<String, Arc<dyn LocalModel>>;

/// Settings `load` reads from the agent: whether `build` may download a
/// catalog model, and the transport to download it with.
pub(crate) struct Fetch<'a> {
    pub owner: &'a str,
    pub download: bool,
    pub transport: Option<Arc<dyn Transport>>,
}

/// Loads `choice` for agent `fetch.owner`, reusing a model in `loads`;
/// a file or catalog row loads with embeddings on when `embeddings` is
/// set. A catalog row is downloaded only when `fetch.download` is set.
pub(crate) async fn load(
    choice: &LocalChoice,
    fetch: &Fetch<'_>,
    loads: &mut Loads,
    embeddings: bool,
) -> Result<Arc<dyn LocalModel>, KitError> {
    let key = match (choice, choice.key()) {
        (LocalChoice::Model(model), _) => return Ok(model.clone()),
        (_, key) => key.expect("file and catalog choices have a key"),
    };
    let key = if embeddings {
        format!("{key}:embed")
    } else {
        key
    };
    if let Some(model) = loads.get(&key) {
        return Ok(model.clone());
    }
    let path = match choice {
        LocalChoice::File(path) => path.clone(),
        LocalChoice::Catalog(id) => cached(id, fetch).await?,
        LocalChoice::Model(_) => unreachable!("a loaded model returns above"),
    };
    let model = load_file(fetch.owner, &path, embeddings)?;
    loads.insert(key, model.clone());
    assert!(!loads.is_empty());
    Ok(model)
}

async fn cached(id: &str, fetch: &Fetch<'_>) -> Result<PathBuf, KitError> {
    let Some(spec) = LocalCatalog::builtin().get(id) else {
        return Err(KitError::config(
            fetch.owner,
            format!("unknown local model `{id}`: pick an id from LocalCatalog::builtin()"),
        ));
    };
    let cache = ModelCache::default_dir()?;
    if let Some(path) = cache.path(spec) {
        return Ok(path);
    }
    if !fetch.download {
        return Err(KitError::config(
            fetch.owner,
            format!(
                "local model `{id}` is not in {}: call .download(true) to let build \
                 fetch it with ModelCache::fetch, or pass a file to .local(..)",
                cache.dir().display()
            ),
        ));
    }
    let transport = match &fetch.transport {
        Some(t) => t.clone(),
        None => crate::model::default_transport(fetch.owner)?,
    };
    let path = cache.fetch(spec, transport.as_ref()).await?;
    assert!(
        cache.path(spec).is_some(),
        "a fetched model is in the cache"
    );
    Ok(path)
}

#[cfg(feature = "llama")]
fn load_file(owner: &str, path: &Path, embeddings: bool) -> Result<Arc<dyn LocalModel>, KitError> {
    use troupekit_local::llama::{LlamaModel, LlamaSettings};
    assert!(!owner.is_empty());
    let settings = LlamaSettings::default().with_embeddings(embeddings);
    let model = LlamaModel::load(path, settings)?;
    assert!(
        !embeddings || model.info().embedding_dims() > 0,
        "an embedding load advertises its dimensions"
    );
    Ok(Arc::new(model))
}

#[cfg(not(feature = "llama"))]
fn load_file(owner: &str, path: &Path, _embeddings: bool) -> Result<Arc<dyn LocalModel>, KitError> {
    Err(KitError::config(
        owner,
        format!(
            "loading `{}` needs the `llama` feature; or pass a loaded model to .local(..)",
            path.display()
        ),
    ))
}

impl Agent {
    /// Sets the on-device model: a local catalog id, a GGUF file path or
    /// a loaded `Arc<dyn LocalModel>`. Without `.model(..)` the agent is
    /// local only. Default: none. Needs feature `llama` to load a file.
    pub fn local(mut self, choice: impl Into<LocalChoice>) -> Self {
        self.local = Some(choice.into());
        self
    }

    /// Lets `build` download a catalog model that is not in the model
    /// cache yet. Default false: a missing model fails `build` instead.
    /// Has no effect on a file or a loaded model.
    pub fn download(mut self, on: bool) -> Self {
        self.download = on;
        self
    }

    /// Sets how the on-device chat model samples and calls tools: tool
    /// mode, the temperature used when a request has none, the seed, the
    /// end-of-text ban and the confidence floor. Default:
    /// `LocalChatSettings::default()`. Applies to the `.local(..)` model.
    pub fn local_settings(mut self, settings: troupekit_local::LocalChatSettings) -> Self {
        self.local_settings = settings;
        self
    }

    pub(crate) fn fetch(&self) -> Fetch<'_> {
        Fetch {
            owner: self.name(),
            download: self.download,
            transport: self.transport_handle(),
        }
    }

    /// Loads the on-device model named by `.local(..)` or a
    /// `local/<id>` selector, from `.model(..)` or a TOML persona, into
    /// the route's on-device slot; without a cloud model the agent becomes
    /// local only.
    pub(crate) async fn load_local(mut self, loads: &mut Loads) -> Result<Self, KitError> {
        if self.route.local_model.is_some() {
            return Ok(self);
        }
        let selector = self.selector();
        let from_selector = selector
            .as_deref()
            .and_then(|s| s.strip_prefix("local/"))
            .filter(|_| !self.has_client())
            .map(str::to_string);
        let choice = match (from_selector.clone(), self.local.clone()) {
            (Some(_), Some(_)) => {
                return Err(KitError::config(
                    self.name(),
                    "name the on-device model once: .model(\"local/<id>\") or .local(..)",
                ));
            }
            (Some(id), None) => LocalChoice::Catalog(id),
            (None, Some(choice)) => choice,
            (None, None) => return Ok(self),
        };
        if !troupekit_agent::persona::valid_name(self.name()) {
            return Err(KitError::config(
                self.name(),
                "name must be 1 to 64 of [a-z0-9-], not starting with `-`",
            ));
        }
        let local_only = !self.has_client() && (selector.is_none() || from_selector.is_some());
        let model = load(&choice, &self.fetch(), loads, false).await?;
        if selector.is_none() {
            self.set_selector(choice.chat_id());
        }
        let chat = LocalChat::new(model.clone(), choice.chat_id())
            .with_settings(self.local_settings.clone());
        self.route.on_device = Some((Arc::new(chat), Price::FREE));
        self.route.local_model = Some(model);
        self.route.local_only = local_only;
        assert!(self.selector().is_some(), "a loaded agent has a selector");
        Ok(self)
    }

    /// Loads `choice` and wraps it as an on-device knowledge embedder, or
    /// fails with a `Config` error when the model cannot embed.
    #[cfg(feature = "knowledge")]
    pub(crate) async fn local_embedder(
        &self,
        choice: &LocalChoice,
    ) -> Result<Arc<dyn troupekit_context::embed::Embedder>, KitError> {
        let model = load(choice, &self.fetch(), &mut Loads::new(), true).await?;
        embedder_of(self.name(), &model, choice.embedder_id())
    }
}

impl LocalChoice {
    /// The id an on-device embedder from this choice reports: `local/<id>`
    /// for a catalog model, `file:<path>` for a file, and `None` for a
    /// model value, which has no stable name.
    #[cfg(feature = "knowledge")]
    pub(crate) fn embedder_id(&self) -> Option<String> {
        match self {
            LocalChoice::Catalog(id) => Some(format!("local/{id}")),
            LocalChoice::File(path) => Some(format!("file:{}", path.display())),
            LocalChoice::Model(_) => None,
        }
    }
}

/// An on-device embedder with the id of the model it was loaded from,
/// so an ingest can tell one local model from another.
#[cfg(feature = "knowledge")]
struct NamedEmbedder {
    inner: troupekit_local::LocalEmbedder,
    id: Option<String>,
}

#[cfg(feature = "knowledge")]
#[async_trait::async_trait]
impl troupekit_context::embed::Embedder for NamedEmbedder {
    fn dims(&self) -> usize {
        self.inner.dims()
    }

    async fn embed(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, troupekit_context::error::ContextError> {
        self.inner.embed(texts).await
    }

    fn id(&self) -> Option<String> {
        self.id.clone()
    }
}

/// Wraps `model` as an on-device embedder for agent `owner` that reports
/// `id`, the name of the model it was loaded from. Fails with a `Config`
/// error naming `Knowledge::local_embedder(..)` when the model cannot
/// embed.
#[cfg(feature = "knowledge")]
pub(crate) fn embedder_of(
    owner: &str,
    model: &Arc<dyn LocalModel>,
    id: Option<String>,
) -> Result<Arc<dyn troupekit_context::embed::Embedder>, KitError> {
    match troupekit_local::LocalEmbedder::new(model.clone()) {
        Ok(inner) => Ok(Arc::new(NamedEmbedder { inner, id })),
        Err(troupekit_local::LocalError::Unsupported(_)) => Err(KitError::config(
            owner,
            "the local model cannot embed: call Knowledge::dir(..).local_embedder(..) \
             with a model that can, or .on_device_embedder(..)",
        )),
        Err(other) => Err(other.into()),
    }
}

#[cfg(all(test, feature = "knowledge"))]
mod tests {
    use super::*;
    use troupekit_local::{ChatMessage, Flow, GenParams, Generation, LocalError, LocalInfo};

    struct Embeds(LocalInfo);

    impl LocalModel for Embeds {
        fn info(&self) -> &LocalInfo {
            &self.0
        }

        fn tokenize(&self, text: &str, _special: bool) -> Result<Vec<u32>, LocalError> {
            Ok(text.bytes().map(u32::from).collect())
        }

        fn detokenize(&self, tokens: &[u32]) -> Result<String, LocalError> {
            Ok(tokens.iter().map(|t| char::from(*t as u8)).collect())
        }

        fn render_chat(&self, msgs: &[ChatMessage], _add: bool) -> Result<String, LocalError> {
            Ok(msgs.iter().map(|m| m.content().to_string()).collect())
        }

        fn generate(
            &self,
            _prompt: &[u32],
            _params: &GenParams,
            _on_token: &mut dyn FnMut(&str) -> Flow,
        ) -> Result<Generation, LocalError> {
            Err(LocalError::Unsupported("generation"))
        }

        fn score(&self, _tokens: &[u32]) -> Result<f64, LocalError> {
            Ok(0.0)
        }

        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LocalError> {
            Ok(texts.iter().map(|_| vec![1.0; 8]).collect())
        }

        fn reset(&self) {}
    }

    async fn file_embedder_id(path: &str) -> Option<String> {
        let model: Arc<dyn LocalModel> = Arc::new(Embeds(LocalInfo::new(4_096, 256, 8, true)));
        let mut loads = Loads::new();
        loads.insert(format!("file:{path}"), model);
        let agent = Agent::new("solo")
            .local(PathBuf::from(path))
            .load_local(&mut loads)
            .await
            .unwrap();
        agent.default_embedder().unwrap().id()
    }

    #[tokio::test]
    async fn two_model_files_with_one_stem_embed_under_different_ids() {
        let a = file_embedder_id("/models/a/embed.gguf").await;
        let b = file_embedder_id("/models/b/embed.gguf").await;
        assert_eq!(a.as_deref(), Some("file:/models/a/embed.gguf"));
        assert_ne!(a, b, "two model files shared one embedder id");
        assert_eq!(file_embedder_id("/models/a/embed.gguf").await, a);
    }
}
