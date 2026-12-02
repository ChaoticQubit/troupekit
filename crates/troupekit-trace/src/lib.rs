//! Trace spans for every Troupekit crate, with no dependencies.
//!
//! A [`Tracer`] switches categories on and sends records to a
//! [`TraceSink`] as JSON lines; the [`trace!`] and [`trace_span!`] macros
//! write points and spans inside its scope. A disabled trace point costs
//! one atomic load and a branch. Secrets given to the builder are scrubbed,
//! and user content is withheld unless the scope keeps it. The [`view`]
//! module reads trace files back and renders them.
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
pub use redact::url_for_trace;
pub use sink::{CallbackSink, JsonlOptions, JsonlSink, MemorySink, TraceSink, default_trace_path};
pub use span::Span;
pub use spec::TraceSpec;
pub use switch::{enabled, live_categories};
pub use tracer::{Ctx, Instrumented, Tracer, TracerBuilder, current, point};
pub use value::{Value, content};

/// Writes one point event: `trace!(Trace::Laws, "law.check", held = true)`.
///
/// Field expressions run only when the category is on in the current scope.
/// Keys are identifiers; values are anything that converts into [`Value`].
#[macro_export]
macro_rules! trace {
    ($cat:expr_2021, $name:expr_2021 $(, $key:ident = $value:expr_2021)* $(,)?) => {{
        let cat: $crate::Trace = $cat;
        if $crate::enabled(cat) {
            $crate::point(
                cat,
                $name,
                ::std::vec![$((::core::stringify!($key), $crate::Value::from($value))),*],
            );
        }
    }};
}

/// Opens a span: `let span = trace_span!(Trace::Models, "model.call", model = id);`.
///
/// Field expressions run only when the category is on in the current scope;
/// otherwise the macro returns a disabled [`Span`].
#[macro_export]
macro_rules! trace_span {
    ($cat:expr_2021, $name:expr_2021 $(, $key:ident = $value:expr_2021)* $(,)?) => {{
        let cat: $crate::Trace = $cat;
        if $crate::enabled(cat) {
            $crate::Span::open(
                cat,
                $name,
                ::std::vec![$((::core::stringify!($key), $crate::Value::from($value))),*],
            )
        } else {
            $crate::Span::none()
        }
    }};
}
