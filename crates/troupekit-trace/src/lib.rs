//! Trace spans for every Troupekit crate, with no dependencies.
//!
//! A [`Tracer`] switches categories on and sends records as JSON lines to a
//! [`TraceSink`], the process-wide log, or both; the [`trace!`] and
//! [`trace_span!`] macros write points and spans inside its scope. A disabled
//! trace point costs one atomic load and a branch. Secrets given to the
//! builder are scrubbed, and user content is withheld unless the scope's sink
//! keeps it. The [`view`] module reads trace files back and renders them.
//!
//! The process log is written by a thread of its own. A warning or an error is
//! written when the call returns, unless waits already took 50 ms of that
//! second (warnings and errors each have their own 50 ms), another thread
//! waits, or the disk is slow. Then it is written a moment later, and a process
//! that is killed or aborts can lose it. Info and debug records do not wait
//! unless 8 MiB are waiting. A program that ends normally loses none if its
//! tracers are dropped first and the disk does not stall: the drop of a tracer
//! that logs waits up to 1 s for the file, and after such a wait runs out,
//! none waits for 10 s. [`TracerBuilder::log`] says the rest.
//!
//! Most applications reach this crate as `troupekit::trace` through the
//! `troupekit` facade; depend on it directly to instrument a crate without
//! the rest of Troupekit. It has no feature flags.
//!
//! # Examples
//!
//! ```
//! use std::sync::Arc;
//! use troupekit_trace::{MemorySink, Trace, TraceSet, Tracer, trace};
//!
//! let sink = Arc::new(MemorySink::default());
//! let tracer = Tracer::builder()
//!     .categories(TraceSet::none().with(Trace::Laws))
//!     .scrub("sk-secret")
//!     .sink(sink.clone())
//!     .build()?;
//! tracer.enter(|| trace!(Trace::Laws, "law.check", held = true, key = "sk-secret"));
//! drop(tracer);
//!
//! let lines = sink.lines();
//! assert!(lines.iter().any(|line| line.contains("law.check")));
//! assert!(lines.iter().all(|line| !line.contains("sk-secret")));
//! # Ok::<(), troupekit_trace::TraceError>(())
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]
#![forbid(unsafe_code)]

mod category;
mod error;
mod json;
mod level;
mod log;
mod origin;
mod record;
mod redact;
mod sink;
mod span;
mod spec;
mod switch;
mod tracer;
mod value;
pub mod view;

pub use category::{Trace, TraceSet};
pub use error::TraceError;
pub use level::Level;
pub use log::{LogLevel, set_log_dir};
#[doc(hidden)]
pub use origin::split_origin;
pub use redact::url_for_trace;
pub use sink::{CallbackSink, JsonlOptions, JsonlSink, MemorySink, TraceSink, default_trace_path};
pub use span::Span;
pub use spec::TraceSpec;
pub use switch::{enabled, live_categories};
pub use tracer::{Ctx, Instrumented, Tracer, TracerBuilder, current, point, point_at};
pub use value::{Value, content};

/// Writes one point event: `trace!(Trace::Laws, "law.check", held = true)`.
///
/// The level is [`Level::Info`] unless `level:` comes first, before the
/// category. Field expressions and the level run only when the category is
/// on in the current scope. Keys are identifiers; values are anything that
/// converts into [`Value`].
///
/// A point at or above the level of the process log also goes there with its
/// plain fields, and that log is on by default for the agents and graphs of
/// `troupekit`. It withholds [`content`](fn@crate::content): wrap user text.
///
/// # Examples
///
/// ```
/// use troupekit_trace::{Level, Trace, trace};
///
/// trace!(Trace::Laws, "law.check", held = true);
/// trace!(level: Level::Warn, Trace::Laws, "law.blocked", law = "no_secrets");
/// ```
#[macro_export]
macro_rules! trace {
    (level: $level:expr, $cat:expr, $name:expr $(, $key:ident = $value:expr)* $(,)?) => {{
        let cat: $crate::Trace = $cat;
        if $crate::enabled(cat) {
            $crate::point_at(
                cat,
                $level,
                $name,
                ::std::vec![$((::core::stringify!($key), $crate::Value::from($value))),*],
            );
        }
    }};
    ($cat:expr, $name:expr $(, $key:ident = $value:expr)* $(,)?) => {
        $crate::trace!(level: $crate::Level::Info, $cat, $name $(, $key = $value)*)
    };
}

/// Opens a span: `let span = trace_span!(Trace::Models, "model.call", model = id);`.
///
/// The level is [`Level::Info`] unless `level:` comes first, before the
/// category; a span marked failed with [`Span::fail`] ends at
/// [`Level::Error`]. Field expressions and the level run only when the
/// category is on in the current scope; otherwise the macro returns a
/// disabled [`Span`].
///
/// Plain fields reach the process log as those of [`trace!`] do, and a span
/// that fails is logged with all its fields whatever its level: wrap user
/// text in [`content`](fn@crate::content). The message of [`Span::fail`] is
/// always plain, in the log and on stderr: keep user text out of it.
///
/// # Examples
///
/// ```
/// use troupekit_trace::{Level, Trace, trace_span};
///
/// let call = trace_span!(Trace::Models, "model.call", model = "m");
/// let detail = trace_span!(level: Level::Debug, Trace::Models, "model.encode");
/// assert!(!call.is_enabled() && !detail.is_enabled());
/// ```
#[macro_export]
macro_rules! trace_span {
    (level: $level:expr, $cat:expr, $name:expr $(, $key:ident = $value:expr)* $(,)?) => {{
        let cat: $crate::Trace = $cat;
        if $crate::enabled(cat) {
            $crate::Span::open(
                cat,
                $level,
                $name,
                ::std::vec![$((::core::stringify!($key), $crate::Value::from($value))),*],
            )
        } else {
            $crate::Span::none()
        }
    }};
    ($cat:expr, $name:expr $(, $key:ident = $value:expr)* $(,)?) => {
        $crate::trace_span!(level: $crate::Level::Info, $cat, $name $(, $key = $value)*)
    };
}
