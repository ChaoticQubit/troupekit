//! Hosting for Troupekit graph runs.
//!
//! The crate holds a job queue with one leased job per run ([`InMemQueue`]
//! over the [`JobQueue`] trait), an event log that dedupes on
//! `(run_id, seq)` ([`EventLog`]), and a [`Runner`] that claims a job, steps
//! the run from its latest checkpoint and saves it, in worker mode
//! ([`Runner::work`], a loop) or step mode ([`Runner::tick`], one call per
//! serverless request).
//!
//! Depend on this crate when you run graph workflows from a queue across
//! several workers or requests. The `troupekit` facade re-exports it as
//! `troupekit::host`; use the facade when you also build the agents and
//! graphs.
//!
//! # Features
//!
//! - `reqwest` (default): turns on the `reqwest` feature of the agent and
//!   graph crates, which gives their tools the reqwest HTTP client.
//!
//! # Examples
//!
//! ```no_run
//! use std::sync::Arc;
//! use troupekit_core::clock::SystemClock;
//! use troupekit_core::inmem::InMemCheckpoints;
//! use troupekit_graph::{GraphIo, GraphRun};
//! use troupekit_host::{HostError, InMemQueue, Runner, TickOptions};
//!
//! async fn host(io: Arc<dyn GraphIo>, run: GraphRun) -> Result<(), HostError> {
//!     let queue = Arc::new(InMemQueue::new(Arc::new(SystemClock)));
//!     let runner = Runner::new(queue, Arc::new(InMemCheckpoints::default()), io);
//!     runner.enqueue(&run).await?;
//!     let report = runner.tick(TickOptions::default()).await?;
//!     println!("processed {} jobs, lost {}", report.processed, report.lost);
//!     Ok(())
//! }
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

pub mod error;
pub mod events;
mod job_io;
pub mod queue;
pub mod runner;

pub use error::HostError;
pub use events::EventLog;
pub use queue::{InMemQueue, JobQueue, JobState, Lease};
pub use runner::{Processed, Runner, TickOptions, TickReport, WorkOptions};
