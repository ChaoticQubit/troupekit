//! Trace spans for every Troupekit crate, with no dependencies.
//! A disabled trace point costs one atomic load and a branch.
//! Records go to sinks as JSON lines; the `view` module reads them back.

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
pub use sink::{default_trace_path, CallbackSink, JsonlOptions, JsonlSink, MemorySink, TraceSink};
pub use span::Span;
pub use spec::TraceSpec;
pub use switch::{enabled, live_categories};
pub use tracer::{current, point, Ctx, Instrumented, Tracer, TracerBuilder};
pub use value::{content, Value};

/// Writes one point event: `trace!(Trace::Laws, "law.check", held = true)`.
/// Field expressions run only when the category is on in the current scope.
/// Keys are identifiers; values are anything that converts into `Value`.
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
/// Field expressions run only when the category is on in the current scope;
/// otherwise the macro returns a disabled `Span`.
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
