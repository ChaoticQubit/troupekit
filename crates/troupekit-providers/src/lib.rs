//! Model providers for Troupekit.
//!
//! Four wire protocols (Anthropic, OpenAI, OpenAI-compatible and Gemini), a
//! provider catalog, injected transports and middleware sit behind one
//! [`Model`] trait. Start with [`Catalog::load`] and
//! `Catalog::connect`, which turns a `vendor/model` choice into a
//! metered model; wrap it in [`RetryModel`] or [`FallbackModel`] as needed.
//! The [`route`] module picks a model per request.
//!
//! Depend on this crate directly when you call models without agents, or
//! implement [`Model`] for your own backend. The `troupekit` facade
//! re-exports it as `troupekit::providers`; use the facade when you build
//! agents and graphs.
//!
//! # Features
//!
//! - `reqwest` (default): adds the reqwest [`Transport`]
//!   (`reqwest_transport::ReqwestTransport`) and `Catalog::connect`, which
//!   uses it. Without it, pass your own transport to
//!   [`Catalog::connect_with`].
//! - `embeddings`: adds `HttpEmbedder` and `Catalog::embedder_with`;
//!   with `reqwest` also on, it adds `Catalog::embedder`.
//!
//! # Examples
//!
//! ```no_run
//! use troupekit_core::secret::Secret;
//! use troupekit_providers::{BUILTIN_CATALOG, Catalog, CompletionRequest, Model};
//!
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let catalog = Catalog::load(BUILTIN_CATALOG)?;
//! let key = Secret::new(std::env::var("ANTHROPIC_API_KEY")?)?;
//! let model = catalog.connect("anthropic/claude-sonnet-5-5", Some(key))?;
//! let reply = model.complete(&CompletionRequest::user("Say hello.", 256)).await?;
//! println!("{}", reply.message.text_content());
//! # Ok(())
//! # }
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

pub mod catalog;
#[cfg(feature = "embeddings")]
pub mod embed;
pub mod fold;
pub mod middleware;
pub mod model;
pub mod request;
#[cfg(feature = "reqwest")]
pub mod reqwest_transport;
pub mod route;
pub mod sse;
pub mod status;
pub mod transport;
pub mod wire;

pub use catalog::{
    BUILTIN_CATALOG, CacheWritePrice, Catalog, CatalogError, EmbeddingSpec, Price, PriceError,
};
#[cfg(feature = "embeddings")]
pub use embed::HttpEmbedder;
pub use middleware::{FallbackModel, MeteredModel, RetryModel, RetryPolicy};
pub use model::{Endpoint, FailedCall, HttpModel, Model, RESEND_NOTE_BYTES};
pub use request::{CacheMode, CompletionRequest, CompletionResponse, Delta, StopReason};
pub use transport::Transport;

use troupekit_trace as _;
