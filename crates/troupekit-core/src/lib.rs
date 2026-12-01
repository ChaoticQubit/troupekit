//! Core types and storage traits shared by every Troupekit crate.
//! No I/O lives here: providers, tools and hosts build on these types.
//! Storage is a set of async traits with in-memory versions, the default
//! when no durable store is set.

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
pub mod message;
pub mod redact;
pub mod secret;
pub mod store;
pub mod tool;

