//! Memory and retrieval for Troupekit agents, built on the troupekit-core stores.
//!
//! Covers run history, scoped knowledge, profile facts, chunking, embeddings,
//! hybrid retrieval and a bounded context block to prepend to a prompt.
//! [`memory::Memory`] is the one API over those stores, and
//! [`tools::KnowledgeKit`] hands search and memory to an agent as tools.
//!
//! Most applications reach this crate as `troupekit::context` through the
//! `troupekit` facade with its `knowledge` feature, which also brings the
//! SQLite vector store; depend on it directly to use the retrieval pieces
//! over your own stores.
//!
//! # Feature flags
//!
//! - `onnx` (off by default): the `onnx` module with `OnnxEmbedder`, a
//!   local `intfloat/multilingual-e5-small` embedder run through ONNX
//!   Runtime.
//!
//! # Examples
//!
//! ```
//! use std::collections::BTreeMap;
//! use std::sync::Arc;
//! use troupekit_context::block::ContextBuilder;
//! use troupekit_context::chunk::ChunkConfig;
//! use troupekit_context::embed::HashingEmbedder;
//! use troupekit_context::ingest::{Document, Origin};
//! use troupekit_context::memory::Memory;
//! use troupekit_context::retrieve::RetrievalConfig;
//! use troupekit_core::clock::FixedClock;
//! use troupekit_core::inmem::{InMemMemory, InMemVectors};
//! use troupekit_core::store::Filter;
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let now = 1_700_000_000_000;
//! let memory = Memory::new(
//!     Arc::new(InMemMemory::default()),
//!     Arc::new(InMemVectors::new(64)),
//!     Arc::new(HashingEmbedder::new(64)),
//!     Arc::new(FixedClock::new(now)),
//! )?;
//! let doc = Document {
//!     scope: "goal:1".into(),
//!     source: "notes.md".into(),
//!     text: "Eat a protein breakfast every morning.".into(),
//!     at_ms: now,
//!     origin: Origin::Internal,
//!     meta: BTreeMap::new(),
//! };
//! memory.ingest(&doc, &ChunkConfig { max_tokens: 64, overlap_tokens: 8 }).await?;
//!
//! let builder = ContextBuilder { budget_tokens: 500, retrieval: RetrievalConfig::default() };
//! let block = builder.build(&memory, "protein", &["goal:1"], &Filter::default()).await?;
//! assert_eq!(block.sources, ["notes.md"]);
//! assert!(block.tokens <= 500);
//! # Ok(())
//! # }
//! ```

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
