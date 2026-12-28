//! Core types and storage traits shared by every Troupekit crate.
//!
//! Messages, events, usage, errors, secrets and tool specs live here, plus
//! the storage traits ([`store::CheckpointStore`], [`store::UsageLedger`],
//! [`store::JobQueue`] and the rest) with in-memory versions in [`inmem`],
//! the default when no durable store is set. No I/O lives here: providers,
//! tools and hosts build on these types.
//!
//! Depend on this crate directly when you implement a store, a model or a
//! tool and want only the shared types. To build and run agents, depend on
//! the `troupekit` facade, which re-exports this crate as `troupekit::core`.
//!
//! The crate has no feature flags.
//!
//! # Examples
//!
//! ```
//! use troupekit_core::event::Usage;
//! use troupekit_core::message::{ContentPart, Message, Role};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let question = Message::text(Role::User, "What is the capital of France?");
//! assert_eq!(question.text_content(), "What is the capital of France?");
//!
//! let call = ContentPart::ToolCall {
//!     id: "call-1".into(),
//!     name: "search".into(),
//!     arguments: serde_json::json!({ "query": "capital of France" }),
//! };
//! assert!(Message::new(Role::User, vec![call]).is_err());
//!
//! let step = Usage { input_tokens: 12, output_tokens: 3, cost_usd_micros: 40, ..Usage::default() };
//! assert_eq!((step + step).cost_usd_micros, 80);
//! # Ok(())
//! # }
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

pub mod clock;
pub mod error;
pub mod event;
pub mod http;
pub mod ids;
pub mod inmem;
pub mod join;
pub mod message;
pub mod redact;
pub mod secret;
pub mod store;
pub mod tool;

/// Unix open flag that prevents waiting for a writer on a FIFO.
/// An unknown target uses zero, so opening a FIFO there can block.
/// Callers must check the opened handle before reading from it.
#[cfg(unix)]
#[doc(hidden)]
pub const O_NONBLOCK: i32 = if cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)) {
    0x0004
} else if cfg!(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "s390x",
        target_arch = "loongarch64"
    )
)) {
    0o4000
} else {
    0
};
