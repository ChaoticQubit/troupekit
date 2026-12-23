use crate::category::{Trace, TraceSet};
use crate::error::TraceError;
use crate::level::Level;
use crate::log::{self, LogLevel};
use crate::record::{self, Pass};
use crate::redact::{self, Clean, Policy};
use crate::sink::TraceSink;
use crate::switch;
use crate::value::{Value, cut_to};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

const SECRETS_MAX: usize = 1024;
const NAME_BYTES_MAX: usize = 128;

thread_local! {
    static CURRENT: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    static EMITTING: Cell<bool> = const { Cell::new(false) };
}

pub(crate) struct Shared {
    pub(crate) trace_id: u64,
    pub(crate) name: String,
    sink: Option<Arc<dyn TraceSink>>,
    pub(crate) started_us: u64,
    logged: AtomicBool,
    next_span: AtomicU64,
    pub(crate) dropped: AtomicU64,
    pub(crate) truncated: AtomicU64,
}

impl Shared {
    fn alloc_span(&self) -> u64 {
        let id = self.next_span.fetch_add(1, Ordering::Relaxed);
        assert!(id > 0, "span ids start at 1");
        assert!(id < u64::MAX, "span ids exhausted");
        id
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let line = record::footer(self);
        if let Some(sink) = &self.sink {
            write_line(&**sink, &line);
            flush_sink(&**sink);
        }
        if self.logged.load(Ordering::Relaxed) {
            log::write(&line);
        }
    }
}

pub(crate) struct Inner {
    pub(crate) shared: Arc<Shared>,
    pub(crate) categories: TraceSet,
    pub(crate) content: bool,
    content_set: bool,
    pub(crate) scrub: Vec<String>,
    sink: Option<Arc<dyn TraceSink>>,
    log_min: Option<Level>,
}

impl Inner {
    fn new(
        shared: Arc<Shared>,
        categories: TraceSet,
        content: Option<bool>,
        scrub: Vec<String>,
        sink: Option<Arc<dyn TraceSink>>,
        log_min: Option<Level>,
    ) -> Inner {
        switch::acquire(categories);
        let content_set = content.is_some();
        Inner {
            shared,
            categories,
            content: content.unwrap_or(false),
            content_set,
            scrub,
            sink,
            log_min,
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        switch::release(self.categories);
    }
}

/// A live trace: categories, content flag, scrubbed secrets, and a sink,
/// the process-wide log, or both.
///
/// Built with [`Tracer::builder`]. While any clone is alive its categories
/// are switched on, but points record only inside [`Tracer::enter`] or
/// [`Tracer::in_scope`]. When the last clone and scope drop, a `footer`
/// record is written and the sink is flushed.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use troupekit_trace::{MemorySink, Trace, TraceSet, Tracer, trace, trace_span};
///
/// let sink = Arc::new(MemorySink::default());
/// let tracer = Tracer::builder()
///     .categories(TraceSet::none().with(Trace::Tools))
///     .name("demo")
///     .sink(sink.clone())
///     .build()?;
/// tracer.enter(|| {
///     let _span = trace_span!(Trace::Tools, "tool.call", tool = "search");
///     trace!(Trace::Tools, "tool.result", ok = true);
/// });
/// drop(tracer);
///
/// let lines = sink.lines();
/// assert!(lines[0].contains("\"t\":\"header\""));
/// assert!(lines.iter().any(|line| line.contains("\"name\":\"tool.result\"")));
/// assert!(lines.iter().any(|line| line.contains("\"t\":\"footer\"")));
/// # Ok::<(), troupekit_trace::TraceError>(())
/// ```
#[derive(Clone)]
pub struct Tracer {
    inner: Arc<Inner>,
}

/// Settings for a new [`Tracer`], made by [`Tracer::builder`].
///
/// The trace id is chosen when the builder is made, so a caller can name a
/// file after it, for example with
/// [`default_trace_path`](crate::default_trace_path), before picking the
/// sink. Defaults: every category, content withheld, name `trace`.
pub struct TracerBuilder {
    trace_id: u64,
    categories: TraceSet,
    content: Option<bool>,
    sink: Option<Arc<dyn TraceSink>>,
    log: Option<LogLevel>,
    scrub: Vec<String>,
    name: String,
}

impl Tracer {
    /// Starts a tracer with the default settings and a fresh trace id.
    ///
    /// [`TracerBuilder::sink`] or [`TracerBuilder::log`] must be set before
    /// [`TracerBuilder::build`].
    pub fn builder() -> TracerBuilder {
        TracerBuilder {
            trace_id: new_trace_id(),
            categories: TraceSet::all(),
            content: None,
            sink: None,
            log: None,
            scrub: Vec::new(),
            name: "trace".to_owned(),
        }
    }

    /// Returns the 64-bit trace id; records show it as 16 hex characters.
    pub fn trace_id(&self) -> u64 {
        self.inner.shared.trace_id
    }

    /// Returns the categories this tracer switches on.
    pub fn categories(&self) -> TraceSet {
        self.inner.categories
    }

    /// Runs `f` with this tracer as the current scope on this thread.
    /// Returns the result of `f`. Inside an active scope of another tracer
    /// it nests (see [`Ctx::nest`]).
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        self.scope_ctx().enter(f)
    }

    /// Wraps `fut` so this tracer is the current scope on every poll,
    /// on whatever thread polls it. The scope is fixed when this is called.
    pub fn in_scope<F: Future>(&self, fut: F) -> Instrumented<F> {
        self.scope_ctx().in_scope(fut)
    }

    fn scope_ctx(&self) -> Ctx {
        match current() {
            Some(outer) if Arc::ptr_eq(&outer.inner.shared, &self.inner.shared) => outer,
            Some(outer) => outer.merge(&self.inner),
            None => Ctx {
                inner: self.inner.clone(),
                span: 0,
            },
        }
    }
}

impl TracerBuilder {
    /// Sets the categories.
    pub fn categories(mut self, categories: TraceSet) -> TracerBuilder {
        self.categories = categories;
        self
    }

    /// Keeps (`true`) or withholds content values. Unset means withheld, or
    /// the outer scope's value.
    pub fn content(mut self, content: bool) -> TracerBuilder {
        self.content = Some(content);
        self
    }

    /// Sets the sink that receives every record line. Required unless
    /// [`TracerBuilder::log`] is called.
    pub fn sink(mut self, sink: Arc<dyn TraceSink>) -> TracerBuilder {
        self.sink = Some(sink);
        self
    }

    /// Feeds the process-wide log with the records at `level` or above,
    /// alone or besides the sink. [`LogLevel::Off`] feeds it nothing.
    ///
    /// The log is one per process, shared by every tracer: JSON lines in
    /// `./logs`, or the folder in `TROUPEKIT_LOG_DIR`, opened on the first
    /// record. A file holds at most 16 MiB. The oldest of the log's own
    /// files are deleted to keep them near 128 MiB and near 200 files; a
    /// file a process still writes is not deleted. A file a killed process
    /// left empty, or cut off before the log's name in its first line, stays
    /// and counts toward neither limit: it cannot be told from one another
    /// process has just created. The log always withholds content, also with
    /// [`TracerBuilder::content`], and removes the secrets of
    /// [`TracerBuilder::scrub`]. Warnings and errors also go to stderr, one
    /// line each. A log that cannot be written is reported once on stderr and
    /// never fails the caller.
    ///
    /// On Unix `./logs` is refused, and the log reported as unavailable, when
    /// it is a symlink, belongs to a user other than this one or root, or is
    /// writable by everyone. A folder named by `TROUPEKIT_LOG_DIR` is used as
    /// it is, so it must not be writable by untrusted users. On Unix only
    /// files of this process's user are counted or deleted.
    ///
    /// A process file size limit, such as `ulimit -f`, can end the program
    /// when a write passes it. In a program that takes its level from
    /// [`LogLevel::from_env`], `TROUPEKIT_LOG=off` avoids that. On Android the
    /// size and count limits of the folder hold only when built with Rust 1.98
    /// or later.
    ///
    /// A tracer with no sink that is entered inside another keeps the outer
    /// trace; one with a sink entered inside a log-only tracer still writes
    /// its records to that sink, under the outer trace id.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_trace::{LogLevel, Tracer};
    ///
    /// let tracer = Tracer::builder().log(LogLevel::Off).build()?;
    /// assert!(tracer.categories().iter().next().is_none());
    /// # Ok::<(), troupekit_trace::TraceError>(())
    /// ```
    pub fn log(mut self, level: LogLevel) -> TracerBuilder {
        self.log = Some(level);
        self
    }

    /// Adds a secret value, such as an API key, replaced by `[redacted]`
    /// in every record. An empty value is ignored. More than 1024 secrets
    /// make [`TracerBuilder::build`] fail.
    pub fn scrub(mut self, secret: &str) -> TracerBuilder {
        if !secret.is_empty() {
            self.scrub.push(secret.to_owned());
        }
        self
    }

    /// Sets the trace name written in the header. [`TracerBuilder::build`]
    /// scrubs it first and then cuts it to 128 bytes, so a secret across the
    /// cut is removed.
    pub fn name(mut self, name: &str) -> TracerBuilder {
        self.name = name.to_owned();
        self
    }

    /// Returns the trace id the tracer will have.
    pub fn trace_id(&self) -> u64 {
        self.trace_id
    }

    /// Builds the tracer and writes the header record to its sink. The log
    /// gets the header with the first record it keeps.
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::MissingSink`] when neither a sink nor a log was
    /// set,
    /// [`TraceError::TooManySecrets`] for more than 1024 secrets, and
    /// [`TraceError::InsideSink`] when called from a sink write or flush,
    /// where the header could not be written.
    pub fn build(self) -> Result<Tracer, TraceError> {
        if self.sink.is_none() && self.log.is_none() {
            return Err(TraceError::MissingSink);
        }
        let log_min = self.log.and_then(LogLevel::min);
        let categories = if self.sink.is_none() && log_min.is_none() {
            TraceSet::none()
        } else {
            self.categories
        };
        if self.scrub.len() > SECRETS_MAX {
            return Err(TraceError::TooManySecrets(self.scrub.len()));
        }
        if EMITTING.try_with(Cell::get).unwrap_or(true) {
            return Err(TraceError::InsideSink);
        }
        assert_ne!(self.trace_id, 0);
        let name = cut_to(&redact::scrub(&self.name, &self.scrub), NAME_BYTES_MAX).to_owned();
        assert!(name.len() <= NAME_BYTES_MAX);
        let shared = Arc::new(Shared {
            trace_id: self.trace_id,
            name,
            sink: self.sink.clone(),
            started_us: record::now_us(),
            logged: AtomicBool::new(false),
            next_span: AtomicU64::new(1),
            dropped: AtomicU64::new(0),
            truncated: AtomicU64::new(0),
        });
        let inner = Arc::new(Inner::new(
            shared,
            categories,
            self.content,
            self.scrub,
            self.sink,
            log_min,
        ));
        if let Some(sink) = &inner.sink {
            let pass = Pass {
                content: inner.content,
                count: true,
            };
            write_line(&**sink, &record::header(&inner, pass));
        }
        Ok(Tracer { inner })
    }
}

/// A captured trace scope: a tracer plus the current span id.
///
/// Get one with [`current`] and re-enter it in a spawned task or a
/// blocking closure with [`Ctx::enter`] or [`Ctx::in_scope`], so parents
/// stay right.
#[derive(Clone)]
pub struct Ctx {
    pub(crate) inner: Arc<Inner>,
    pub(crate) span: u64,
}

impl Ctx {
    /// Runs `f` with this scope current on this thread, restoring the
    /// previous scope afterwards, also when `f` panics. Returns the result
    /// of `f`.
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = ScopeGuard::set(Some(self.clone()));
        f()
    }

    /// Wraps `fut` so this scope is current on every poll.
    pub fn in_scope<F: Future>(&self, fut: F) -> Instrumented<F> {
        Instrumented {
            fut: Box::pin(fut),
            ctx: self.clone(),
        }
    }

    /// Returns a scope in the same trace and sink with `categories` added.
    /// `content` replaces this scope's content flag when given.
    pub fn nest(&self, categories: TraceSet, content: Option<bool>) -> Ctx {
        let inner = Inner::new(
            self.inner.shared.clone(),
            self.inner.categories.union(categories),
            Some(content.unwrap_or(self.inner.content)),
            self.inner.scrub.clone(),
            self.inner.sink.clone(),
            self.inner.log_min,
        );
        Ctx {
            inner: Arc::new(inner),
            span: self.span,
        }
    }

    fn merge(&self, other: &Inner) -> Ctx {
        let content = if other.content_set {
            other.content
        } else {
            self.inner.content
        };
        let mut scrub = self.inner.scrub.clone();
        scrub.extend(other.scrub.iter().cloned());
        let inner = Inner::new(
            self.inner.shared.clone(),
            self.inner.categories.union(other.categories),
            Some(content),
            scrub,
            self.inner.sink.clone().or_else(|| other.sink.clone()),
            self.inner.log_min.into_iter().chain(other.log_min).min(),
        );
        Ctx {
            inner: Arc::new(inner),
            span: self.span,
        }
    }

    /// Returns the trace id.
    pub fn trace_id(&self) -> u64 {
        self.inner.shared.trace_id
    }

    /// Returns the current span id, 0 at the root.
    pub fn span_id(&self) -> u64 {
        self.span
    }

    /// Returns the categories of this scope.
    pub fn categories(&self) -> TraceSet {
        self.inner.categories
    }

    /// Returns whether this scope keeps content.
    pub fn content(&self) -> bool {
        self.inner.content
    }

    pub(crate) fn child(&self, span: u64) -> Ctx {
        Ctx {
            inner: self.inner.clone(),
            span,
        }
    }

    pub(crate) fn alloc_span(&self) -> u64 {
        let id = self.inner.shared.alloc_span();
        check_parent(self.span, id);
        id
    }

    /// Whether the log keeps a record of `level` from this scope.
    pub(crate) fn logs(&self, level: Level) -> bool {
        self.inner.log_min.is_some_and(|min| level >= min)
    }

    /// Whether this scope feeds the log at any level.
    pub(crate) fn has_log(&self) -> bool {
        self.inner.log_min.is_some()
    }

    pub(crate) fn has_sink(&self) -> bool {
        self.inner.sink.is_some()
    }

    /// Writes one record of `level` to the sink, the log, or both. `build`
    /// runs a second time only when the sink keeps content, so the log gets
    /// a record without it.
    pub(crate) fn emit<F: Clone>(
        &self,
        level: Level,
        fields: F,
        build: impl Fn(Pass, F) -> String,
    ) {
        let logs = self.logs(level);
        let Some(sink) = &self.inner.sink else {
            if logs {
                let pass = Pass {
                    content: false,
                    count: true,
                };
                self.log_line(&build(pass, fields));
            }
            return;
        };
        let pass = Pass {
            content: self.inner.content,
            count: true,
        };
        if !logs {
            write_line(&**sink, &build(pass, fields));
        } else if !pass.content {
            let line = build(pass, fields);
            write_line(&**sink, &line);
            self.log_line(&line);
        } else {
            write_line(&**sink, &build(pass, fields.clone()));
            let pass = Pass {
                content: false,
                count: false,
            };
            self.log_line(&build(pass, fields));
        }
    }

    /// Writes `line` to the log, after this trace's header the first time.
    pub(crate) fn log_line(&self, line: &str) {
        let header = || {
            let pass = Pass {
                content: false,
                count: false,
            };
            record::header(&self.inner, pass)
        };
        log::write_headed(&self.inner.shared.logged, header, line);
    }

    /// Shows a kept warning or error on stderr. The reason is `err`, or else
    /// a plain `reason` or `error` field.
    pub(crate) fn alert<'a>(
        &self,
        level: Level,
        name: &str,
        err: Option<&str>,
        fields: impl Iterator<Item = (&'a str, &'a Value)> + Clone,
    ) {
        if level < Level::Warn || !self.logs(level) {
            return;
        }
        let policy = Policy {
            secrets: &self.inner.scrub,
            content: false,
        };
        let plain = |key: &str| {
            let (_, value) = fields.clone().find(|(name, _)| *name == key)?;
            match redact::value(key, value.clone(), &policy).0 {
                Clean::Str(text) => Some(text),
                _ => None,
            }
        };
        let reason = match err {
            Some(err) => Some(redact::scrub_cut(err, &self.inner.scrub).0),
            None => plain("reason").or_else(|| plain("error")),
        };
        let name = redact::scrub(name, &self.inner.scrub);
        log::alert(level, &name, reason.as_deref());
    }

    pub(crate) fn flush(&self) {
        if let Some(sink) = &self.inner.sink {
            flush_sink(&**sink);
        }
    }
}

/// Returns a clone of the trace scope current on this thread, if any, to
/// pass into a spawned task or a blocking closure and re-enter there.
pub fn current() -> Option<Ctx> {
    CURRENT
        .try_with(|cell| cell.try_borrow().ok().and_then(|ctx| ctx.clone()))
        .ok()
        .flatten()
}

pub(crate) fn scope_contains(t: Trace) -> bool {
    if EMITTING.try_with(Cell::get).unwrap_or(true) {
        return false;
    }
    CURRENT
        .try_with(|cell| {
            cell.try_borrow()
                .ok()
                .is_some_and(|ctx| ctx.as_ref().is_some_and(|c| c.inner.categories.contains(t)))
        })
        .unwrap_or(false)
}

/// Writes a point event of category `cat` at [`Level::Info`] in the current
/// scope. For callers that check `enabled` themselves.
#[doc(hidden)]
pub fn point(cat: Trace, name: &'static str, fields: Vec<(&'static str, Value)>) {
    point_at(cat, Level::Info, name, fields);
}

/// Writes a point event of category `cat` at `level` in the current scope.
/// Called by `trace!` after `enabled`; not meant to be called directly.
#[doc(hidden)]
pub fn point_at(cat: Trace, level: Level, name: &'static str, fields: Vec<(&'static str, Value)>) {
    let Some(ctx) = current() else { return };
    let ts_us = record::now_us();
    ctx.alert(level, name, None, fields.iter().map(|(k, v)| (*k, v)));
    ctx.emit(level, fields, |pass, fields| {
        record::event(&ctx, pass, cat, level, name, ts_us, fields)
    });
}

fn write_line(sink: &dyn TraceSink, line: &str) {
    if EMITTING.try_with(|flag| flag.replace(true)).unwrap_or(true) {
        return;
    }
    let _guard = EmitGuard;
    sink.write(line);
}

/// Flushes `sink` under the same guard as `write_line`, so a flush that
/// traces cannot flush again and its trace points are suppressed.
fn flush_sink(sink: &dyn TraceSink) {
    if EMITTING.try_with(|flag| flag.replace(true)).unwrap_or(true) {
        return;
    }
    let _guard = EmitGuard;
    sink.flush();
}

struct EmitGuard;

impl Drop for EmitGuard {
    fn drop(&mut self) {
        let _ = EMITTING.try_with(|flag| flag.set(false));
    }
}

fn check_parent(parent: u64, id: u64) {
    assert!(id > 0, "span id 0 is reserved");
    assert!(
        parent < id,
        "parent span {parent} not opened before span {id}"
    );
}

struct ScopeGuard {
    prev: Option<Ctx>,
}

impl ScopeGuard {
    fn set(ctx: Option<Ctx>) -> ScopeGuard {
        let prev = CURRENT.try_with(|cell| cell.replace(ctx)).ok().flatten();
        ScopeGuard { prev }
    }
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        let _ = CURRENT.try_with(|cell| cell.replace(prev));
    }
}

/// A future that installs a trace scope on every poll and restores the
/// previous one after, so the scope follows the task across threads.
/// Made by [`Tracer::in_scope`] and [`Ctx::in_scope`].
pub struct Instrumented<F> {
    fut: Pin<Box<F>>,
    ctx: Ctx,
}

impl<F: Future> Future for Instrumented<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.get_mut();
        let _guard = ScopeGuard::set(Some(this.ctx.clone()));
        this.fut.as_mut().poll(cx)
    }
}

fn new_trace_id() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let id = splitmix64((nanos as u64) ^ count.rotate_left(32) ^ u64::from(std::process::id()));
    if id == 0 { 1 } else { id }
}

fn splitmix64(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "not opened before")]
    fn parent_after_child_panics() {
        check_parent(5, 3);
    }

    #[test]
    fn trace_ids_differ() {
        assert_ne!(new_trace_id(), new_trace_id());
    }
}
