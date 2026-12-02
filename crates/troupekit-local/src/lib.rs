//! On-device models for Troupekit: one blocking [`LocalModel`] trait, a
//! checked model catalog and cache, and llama.cpp behind the `llama`
//! feature.
//!
//! [`LocalChat`] puts a [`LocalModel`] behind the provider `Model`
//! interface, so an agent runs on device with no network; tool calls and
//! structured output are forced with GBNF grammars ([`tool_grammar`],
//! [`schema_to_gbnf`]). [`LocalCatalog`] lists downloadable models and
//! [`ModelCache`] fetches and checks them by SHA-256.
//!
//! Most apps use this crate through the `troupekit` facade, which
//! re-exports it as `troupekit::local` under its `local` feature (`llama`
//! adds llama.cpp). Depend on `troupekit-local` directly to build a model
//! layer without the rest of the framework.
//!
//! # Features
//!
//! - default: no features; the build compiles no C or C++ code.
//! - `llama`: the `llama` module, llama.cpp built from source.
//! - `llama-vulkan`: `llama` with the Vulkan GPU backend.
//! - `embed`: `LocalEmbedder`, an embedder for `troupekit-context`.
//!
//! # Examples
//!
//! ```
//! use troupekit_local::{DeviceClass, GenParams, LocalCatalog, schema_to_gbnf};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let pick = LocalCatalog::builtin().pick(DeviceClass::Desktop, 64 * 1024 * 1024 * 1024);
//! println!("recommended: {:?}", pick.map(|spec| spec.id()));
//!
//! let schema = serde_json::json!({ "type": "boolean" });
//! let params = GenParams::default()
//!     .with_temperature(0.0)
//!     .with_grammar(Some(schema_to_gbnf(&schema)?));
//! assert!(params.grammar().is_some());
//! # Ok(())
//! # }
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

mod cache;
mod catalog;
mod chat;
#[cfg(feature = "embed")]
mod embed;
mod error;
mod gbnf;
mod model;
mod reply;
pub mod sha256;
mod tools;

#[cfg(feature = "llama")]
pub mod llama;

pub use cache::ModelCache;
pub use catalog::{DeviceClass, LocalCatalog, LocalSpec};
pub use chat::{LocalChat, LocalChatSettings};
#[cfg(feature = "embed")]
pub use embed::LocalEmbedder;
pub use error::LocalError;
pub use gbnf::schema_to_gbnf;
pub use model::{
    ChatMessage, ChatRole, Flow, GenParams, GenStop, Generation, Grammar, LocalInfo, LocalMetrics,
    LocalModel,
};
pub use reply::{REPLY_MAX_BYTES, parse_reply};
pub use tools::{ToolMode, output_grammar, tool_grammar, tool_prompt};
