use crate::category::Trace;
use crate::level::Level;
use crate::record::{self, Pass};
use crate::redact::FIELDS_MAX;
use crate::tracer::{Ctx, current, holds_content};
use crate::value::Value;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::time::Instant;

/// A span guard: writes a `start` record when opened and an `end` record
/// when dropped.
///
/// Open one with [`trace_span!`](crate::trace_span). A span opened outside
/// any scope, or for a category that is off, is disabled and every method
/// on it does nothing.
#[must_use = "a span ends when it is dropped"]
pub struct Span {
    open: Option<Open>,
}

pub(crate) struct Open {
    pub(crate) ctx: Ctx,
    /// The span this one was opened under.
    parent: u64,
    /// The sink was given this span and no span around it.
    sink_root: bool,
    pub(crate) level: Level,
    pub(crate) started: Instant,
    cat: Trace,
    name: &'static str,
    started_us: u64,
    /// Start fields of a span the log skipped, kept in case it fails.
    held: Vec<(&'static str, Value)>,
    pub(crate) fields: Vec<(String, Value)>,
    /// Fields recorded past the cap.
    lost: u64,
    pub(crate) err: Option<String>,
}

impl Span {
    /// Opens a span of category `cat` under the current span.
    /// Called by `trace_span!` after `enabled`; not meant to be called directly.
    #[doc(hidden)]
    pub fn open(
        cat: Trace,
        level: Level,
        name: &'static str,
        fields: Vec<(&'static str, Value)>,
    ) -> Span {
        let Some(scope) = current() else {
            return Span::none();
        };
        let id = scope.alloc_span();
        let held = if scope.has_log() && !scope.logs(level) {
            fields.clone()
        } else {
            Vec::new()
        };
        let started_us = record::now_us();
        let sunk = scope.sinks(cat);
        let outputs = (sunk, scope.logs(level));
        let content = holds_content(fields.iter().map(|(_, value)| value));
        scope.emit(level, outputs, content, fields, |pass, fields| {
            record::start((&scope, pass), id, started_us, cat, level, name, fields)
        });
        let ctx = scope.child(id, sunk);
        assert_eq!(ctx.span_id(), id);
        let open = Open {
            ctx,
            parent: scope.span_id(),
            sink_root: sunk && scope.sink_at_root(),
            level,
            started: Instant::now(),
            cat,
            name,
            started_us,
            held,
            fields: Vec::new(),
            lost: 0,
            err: None,
        };
        Span { open: Some(open) }
    }

    /// Returns a disabled span that records nothing.
    pub fn none() -> Span {
        Span { open: None }
    }

    /// Returns whether this span records.
    pub fn is_enabled(&self) -> bool {
        self.open.is_some()
    }

    /// Returns the span id, or 0 when disabled. No two spans of a process
    /// share an id, whichever tracers opened them.
    pub fn id(&self) -> u64 {
        self.open.as_ref().map_or(0, |open| open.ctx.span_id())
    }

    /// Adds a field written in the `end` record.
    ///
    /// Past 32 fields the field is dropped and counted in the trace footer.
    pub fn record(&mut self, key: &str, value: impl Into<Value>) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        if open.fields.len() == FIELDS_MAX {
            open.lost += 1;
            return;
        }
        open.fields.push((key.to_owned(), value.into()));
        assert!(open.fields.len() <= FIELDS_MAX);
    }

    /// Marks the span failed with `msg`; the `end` record has `ok: false`
    /// and level [`Level::Error`].
    pub fn fail(&mut self, msg: impl Into<String>) {
        if let Some(open) = self.open.as_mut() {
            open.err = Some(msg.into());
        }
    }

    /// Clears a failure set by [`fail`](Self::fail); the `end` record has
    /// `ok: true` again. Use it to guard a span against being dropped
    /// early: fail it when opened, complete it when the work finishes.
    pub fn complete(&mut self) {
        if let Some(open) = self.open.as_mut() {
            open.err = None;
        }
    }

    /// Runs `f` with this span as the current parent on this thread and
    /// returns its result.
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        match &self.open {
            Some(open) => open.ctx.enter(f),
            None => f(),
        }
    }

    /// Wraps `fut` so this span is the current parent on every poll.
    /// A disabled span leaves the caller's scope as it is. Nothing is
    /// boxed: the future is pinned inside the returned future.
    pub fn instrument<F: Future>(&self, fut: F) -> impl Future<Output = F::Output> + use<F> {
        let ctx = self.open.as_ref().map(|open| open.ctx.clone());
        async move {
            let mut fut = pin!(fut);
            poll_fn(|cx| match &ctx {
                Some(ctx) => ctx.enter(|| fut.as_mut().poll(cx)),
                None => fut.as_mut().poll(cx),
            })
            .await
        }
    }
}

impl Open {
    /// Writes the start the log skipped, so a failure has a span to end.
    fn log_start(&mut self) {
        let fields = std::mem::take(&mut self.held);
        let pass = Pass {
            content: false,
            trace: self.ctx.trace_id(),
            parent: self.parent,
            counts: [None, Some(self.ctx.log_counts())],
        };
        let start = record::start(
            (&self.ctx, pass),
            self.ctx.span_id(),
            self.started_us,
            self.cat,
            self.level,
            self.name,
            fields,
        );
        self.ctx.log_line(self.level, &start);
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(mut open) = self.open.take() else {
            return;
        };
        let level = if open.err.is_some() {
            Level::Error
        } else {
            open.level
        };
        let logged = open.ctx.logs(level);
        if logged && !open.ctx.logs(open.level) {
            open.log_start();
        }
        let fields = open.fields.iter().map(|(k, v)| (k.as_str(), v));
        open.ctx
            .alert(level, open.name, open.err.as_deref(), fields);
        let ts_us = record::now_us();
        let dur_us = u64::try_from(open.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let outputs = (open.ctx.span_is_sunk(), logged);
        open.ctx.count_dropped(outputs, open.lost);
        let content = holds_content(open.fields.iter().map(|(_, value)| value));
        open.ctx.emit(level, outputs, content, (), |pass, ()| {
            record::end(&open, pass, ts_us, dur_us)
        });
        if open.sink_root {
            open.ctx.flush();
        }
    }
}
