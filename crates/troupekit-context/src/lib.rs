//! Memory and retrieval for Troupekit agents, built on the troupekit-core stores.
//! Covers run history, scoped knowledge, profile facts, chunking, embeddings,
//! hybrid retrieval and a bounded context block to prepend to a prompt.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

pub mod block;
pub mod chunk;
pub mod embed;
pub mod error;
pub mod facts;
pub mod hybrid;
pub mod ingest;
pub mod load;
pub mod memory;
#[cfg(feature = "onnx")]
pub mod onnx;
pub mod retrieve;
pub mod summary;
pub mod text;
pub mod tools;

pub use error::ContextError;

