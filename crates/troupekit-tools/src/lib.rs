//! Tools for Troupekit agents: one `Tool` trait, a registry that checks
//! arguments against each tool's JSON Schema, typed tools from serde
//! structs, an SSRF-guarded HTTP client, web fetch, web search and
//! declarative HTTP tools. Third-party text is always fenced as untrusted.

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
    is_public_ip, receive, HttpError, HttpErrorKind, HttpLimits, HttpRequest, HttpResponse, Method,
    Received, Transport,
};
pub use registry::{compile_schema, schema_errors, valid_tool_name, ToolRegistry, Toolkit};
pub use schema::JsonSchema;
pub use schema_check::Schema;
pub use search::{BraveSearch, SearchHit, SearchProvider, SearchToolkit, SearxngSearch};
pub use secrets::{EnvSecrets, SecretSource};
pub use text::{
    cap_chars, fence_capped, fence_untrusted, html_to_text, response_text, MAX_TEXT_CHARS,
};
#[doc(hidden)]
pub use tool::HeldRoom;
pub use tool::{hosted, OwedEntry, Tool, ToolContext, ToolError, ToolOutput};
pub use troupekit_core::tool::HostedTool;
pub use troupekit_core::tool::ToolSpec;
pub use troupekit_macros::JsonSchema;
pub use typed::{typed_tool, TypedTool};
