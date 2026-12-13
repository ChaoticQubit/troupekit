//! Tools for Troupekit agents.
//!
//! The crate holds one [`Tool`] trait, a [`ToolRegistry`] that checks
//! arguments against each tool's JSON Schema, typed tools from serde
//! structs ([`typed_tool`]), an SSRF-guarded HTTP client, web fetch
//! ([`web_fetch`]), web search ([`SearchToolkit`]) and declarative HTTP
//! tools ([`http_toolkit_from_toml`]). Third-party text is always fenced as
//! untrusted.
//!
//! Depend on this crate directly when you write tools for an agent or
//! another crate. The `troupekit` facade re-exports it as
//! `troupekit::tools`; use the facade when you also build and run agents.
//!
//! # Features
//!
//! - `reqwest` (default): adds `GuardedHttp`, the SSRF-guarded
//!   [`Transport`] built on reqwest, and `SearchToolkit::from_toml`, which
//!   uses it. Without it, bring your own [`Transport`].
//!
//! # Examples
//!
//! ```
//! use serde::Deserialize;
//! use std::sync::Arc;
//! use troupekit_tools::{JsonSchema, ToolContext, ToolOutput, ToolRegistry, typed_tool};
//!
//! #[derive(Deserialize, JsonSchema)]
//! #[schema(crate = "::troupekit_tools")]
//! struct Args {
//!     city: String,
//! }
//!
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let weather = typed_tool("weather", "Forecast for a city", |a: Args, _ctx: ToolContext| async move {
//!     Ok(ToolOutput::text(format!("Sunny in {}", a.city)))
//! });
//! let mut tools = ToolRegistry::new();
//! tools.register(Arc::new(weather))?;
//! let out = tools
//!     .call("weather", serde_json::json!({ "city": "Oslo" }), &ToolContext::default())
//!     .await?;
//! assert_eq!(out.content, "Sunny in Oslo");
//! # Ok(())
//! # }
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

pub mod declarative;
pub mod fetch;
pub mod http;
pub mod registry;
pub mod schema;
pub mod schema_check;
pub mod search;
pub mod secrets;
pub mod text;
pub mod tool;
pub mod typed;

pub use declarative::http_toolkit_from_toml;
pub use fetch::web_fetch;
#[cfg(feature = "reqwest")]
pub use http::GuardedHttp;
pub use http::{
    HttpError, HttpErrorKind, HttpLimits, HttpRequest, HttpResponse, Method, Received, Transport,
    is_public_ip, receive,
};
pub use registry::{ToolRegistry, Toolkit, compile_schema, schema_errors, valid_tool_name};
pub use schema::JsonSchema;
pub use schema_check::Schema;
pub use search::{BraveSearch, SearchHit, SearchProvider, SearchToolkit, SearxngSearch};
pub use secrets::{EnvSecrets, SecretSource};
pub use text::{
    MAX_TEXT_CHARS, cap_chars, fence_capped, fence_untrusted, html_to_text, response_text,
};
#[doc(hidden)]
pub use tool::HeldRoom;
pub use tool::{OwedEntry, StopFlag, Tool, ToolContext, ToolError, ToolOutput, hosted};
pub use troupekit_core::tool::HostedTool;
pub use troupekit_core::tool::ToolSpec;
pub use troupekit_macros::JsonSchema;
pub use typed::{TypedTool, typed_tool};
