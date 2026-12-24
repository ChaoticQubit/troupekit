use crate::category::{Trace, TraceSet};
use crate::error::TraceError;
use crate::level::Level;
use crate::log::{self, LogLevel};
use crate::record::{self, Counts, Pass};
use crate::redact::{self, Clean, LEARNED_MAX, Learned, Policy};
use crate::sink::TraceSink;
use crate::switch;
use crate::value::{Value, cut_to};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

const SECRETS_MAX: usize = 1024;
const NAME_BYTES_MAX: usize = 128;

thread_local! {
    static CURRENT: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    static EMITTING: Cell<bool> = const { Cell::new(false) };
}

/// The next span id of this process. Every tracer takes its ids here, so
/// records that meet in one trace file or in the log never share an id.
static NEXT_SPAN: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Shared {
    pub(crate) trace_id: u64,
    pub(crate) name: String,
    pub(crate) started_us: u64,
    /// The generation of the log that got the header last, 0 for none.
    headed: AtomicU32,
    /// What the log dropped or cut.
    log_counts: Counts,
    learned: Learned,
}

impl Drop for Shared {
    fn drop(&mut self) {
        log::write_closing(&self.headed, || {
            record::footer(self.trace_id, &self.log_counts)
        });
    }
}

/// A tracer's sink and what its footer says, shared by every scope that
/// writes to it. The footer is written when the last of them drops.
struct Output {
    sink: Arc<dyn TraceSink>,
    trace_id: u64,
    counts: Counts,
}

impl Drop for Output {
    fn drop(&mut self) {
        write_line(&*self.sink, &record::footer(self.trace_id, &self.counts));
        flush_sink(&*self.sink);
    }
}

pub(crate) struct Inner {
    sink: Option<Arc<Output>>,
    pub(crate) shared: Arc<Shared>,
    /// What the sink takes.
    categories: TraceSet,
    /// What is switched on: the sink's categories, or all of them for the log.
    live: TraceSet,
    content: bool,
    content_set: bool,
    pub(crate) scrub: Vec<String>,
    log_min: Option<Level>,
}

impl Inner {
    fn new(
        shared: Arc<Shared>,
        categories: TraceSet,
        content: Option<bool>,
        scrub: Vec<String>,
        sink: Option<Arc<Output>>,
        log_min: Option<Level>,
    ) -> Inner {
        let live = match (log_min, &sink) {
            (Some(_), _) => TraceSet::all(),
            (None, Some(_)) => categories,
            (None, None) => TraceSet::none(),
        };
        switch::acquire(live);
        let content_set = content.is_some();
        Inner {
            shared,
            categories,
            live,
            content: content.unwrap_or(false),
            content_set,
            scrub,
            sink,
            log_min,
        }
    }
}

impl Inner {
    /// What a record of this scope removes: the secrets of the scope and
    /// those its trace has learned since from tracers entered inside it.
    pub(crate) fn secrets(&self) -> Vec<&str> {
        let own = self.scrub.iter().map(String::as_str);
        own.chain(self.shared.learned.iter()).collect()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        switch::release(self.live);
    }
}

/// A live trace: categories, content flag, scrubbed secrets, and a sink,
/// the process-wide log, or both.
///
/// Built with [`Tracer::builder`]. While any clone is alive its sink's
/// categories are switched on, or every category when it feeds the log, but points record only inside [`Tracer::enter`] or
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

    /// Returns the 64-bit trace id; this tracer's sink and the log show it as
    /// 16 hex characters. [`Tracer::enter`] says which id a nested one writes.
    pub fn trace_id(&self) -> u64 {
        self.inner.shared.trace_id
    }

    /// Returns the categories the sink takes.
    ///
    /// The log takes every category whatever this says. A tracer without a
    /// sink returns what it was given, or nothing when its log is off too.
    pub fn categories(&self) -> TraceSet {
        self.inner.categories
    }

    /// Runs `f` with this tracer as the current scope on this thread.
    /// Returns the result of `f`.
    ///
    /// Inside an active scope of another tracer the trace id and parents of
    /// that scope go on, both tracers' secrets are removed, from then on also
    /// from what outer scopes write, and the log takes the lower of their
    /// levels. A sink's records have the trace id of its
    /// header: where only this tracer has a sink, that is this tracer's id,
    /// while the log's records keep the outer one. Where only one of the two
    /// has a sink, the sink, its categories and its content setting are that
    /// one's; a tracer
    /// entered without a sink can still withhold content with
    /// [`TracerBuilder::content`]. Where both have one, the outer sink stays,
    /// the categories are added up and content is kept only when the outer
    /// scope keeps it and this tracer does not refuse it.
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
                sunk: 0,
            },
        }
    }
}

impl TracerBuilder {
    /// Sets the categories the sink takes. The log takes every category.
    pub fn categories(mut self, categories: TraceSet) -> TracerBuilder {
        self.categories = categories;
        self
    }

    /// Keeps (`true`) or withholds content values in the sink. Unset means
    /// withheld, or the value of an outer scope that has a sink. Inside such a
    /// scope `true` cannot turn content on; see [`Tracer::enter`].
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
    /// The log takes every category at or above `level`, whatever
    /// [`TracerBuilder::categories`] says, and adds nothing to the sink.
    ///
    /// The log is one per process, shared by every tracer: JSON lines in the
    /// folder in `TROUPEKIT_LOG_DIR`, else the one given to
    /// [`set_log_dir`](crate::set_log_dir), else `./logs`, opened on the first
    /// record. iOS and Android have no `./logs`: there no record is written,
    /// to a file or to stderr, until a folder is named, and a process whose
    /// first record comes before that keeps no log. A later
    /// `set_log_dir` then returns an error.
    ///
    /// One thread per process writes the file. A warning or an error is in it
    /// when the call returns, unless waits already took 50 ms of that second
    /// (warnings and errors each have their own 50 ms), another thread waits
    /// for its own line, or the disk is slow. Then it is written a moment
    /// later, and a process that is killed, aborts or exits without returning
    /// from `main` can lose it. Info and debug records do not wait unless
    /// 8 MiB are waiting, so such a process can lose the last of them too. A
    /// program that ends normally loses none if its tracers are dropped first
    /// and the disk does not stall: the drop of a tracer waits until its
    /// footer and all before it are written, for at most 1 s. After such a
    /// wait runs out, no drop waits for 10 s. A record that finds 8 MiB
    /// waiting and gets no room is dropped, and counted in the footer of a
    /// trace that has its header in the log. When no thread can be started,
    /// each caller writes its own record and waits as long as the disk takes.
    ///
    /// A file holds at most 16 MiB. The oldest of the log's own
    /// files are deleted to keep them near 128 MiB and near 200 files; a
    /// file a process still writes is not deleted. A file a killed process
    /// left empty, or cut off before the log's name in its first line, stays
    /// and counts toward neither limit: it cannot be told from one another
    /// process has just created. Each forked process that logs writes
    /// its own file, which counts toward the 200. The log always withholds
    /// content, also with [`TracerBuilder::content`], and removes the secrets
    /// of [`TracerBuilder::scrub`]. Warnings and errors also go to stderr, one
    /// line each, cut to 512 bytes. All callers together wait for stderr at
    /// most 50 ms in any second. When more lines wait than a short queue
    /// holds, or stderr refuses a line, it is left out of stderr, and a later
    /// line says how many were. They are in the log file while it can be
    /// written. Lines still queued when the program ends are lost, so an error
    /// logged right before the end can be missing from stderr, after a burst
    /// of warnings or while another thread waits for its own line. A log that
    /// cannot be written is reported once on stderr
    /// and never fails the caller.
    ///
    /// While the process has no free file descriptor, the log writes through
    /// Rust's stderr handle. A child forked at that moment can hang when it
    /// writes to stderr itself, for example with `eprintln!`.
    ///
    /// A forked process that gets the id of a dead ancestor shares that
    /// ancestor's stderr writer, whose thread it does not have: its lines may
    /// not reach stderr, and it may hang. When no process between the two
    /// logged, it shares the ancestor's log writer too, and its lines may not
    /// reach the log file either.
    ///
    /// On Unix `./logs` is refused, and the log reported as unavailable, when
    /// it is a symlink, belongs to a user other than this one or root, or is
    /// writable by everyone. A folder named by `TROUPEKIT_LOG_DIR` or
    /// `set_log_dir` is used as it is, so it must not be writable by untrusted
    /// users. On Unix only
    /// files of this process's user are counted or deleted. The working folder
    /// must not belong to, or be writable by, untrusted users.
    ///
    /// A process file size limit, such as `ulimit -f`, can end the program
    /// when a write passes it. In a program that takes its level from
    /// [`LogLevel::from_env`], `TROUPEKIT_LOG=off` avoids that. On Android the
    /// size and count limits of the folder hold only when built with Rust 1.98
    /// or later.
    ///
    /// [`Tracer::enter`] says what a tracer entered inside another keeps.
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
    /// in every record of this tracer's scope and of the scopes entered
    /// inside it. An empty value is ignored. More than 1024 secrets make
    /// [`TracerBuilder::build`] fail.
    ///
    /// A tracer entered inside another one's scope also has its secrets
    /// removed from every record that trace writes from then on, in outer
    /// scopes too. Records written before keep them. The secrets that one
    /// entry brings and that the scope around did not have make one group.
    /// A secret under 8 bytes is not learned, so that a key such as `o` cannot
    /// blank that letter in everyone's records: it is removed only in its own
    /// tracer's scope and the scopes entered inside it. A span of an outer
    /// scope, entered again inside this tracer's scope, brings that outer
    /// scope back. Its records are cleaned of the outer scope's secrets and
    /// of those the outer trace has learned. Any other secret of this tracer,
    /// such as one under 8 bytes, stays readable in them.
    ///
    /// The outer trace remembers up to 64 groups for its whole life. A server
    /// that runs work for many users should enter one tracer per request and
    /// not one around all of them, because the list can fill up and is then no
    /// longer complete. A further group is removed only inside its own scope,
    /// and the outer scope writes one `trace.secrets_full` warning to its sink
    /// and its log.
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
    /// gets the header with the first record it keeps, and the log of a forked
    /// child with the first one it keeps there.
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
        let own: Vec<&str> = self.scrub.iter().map(String::as_str).collect();
        let name = cut_to(&redact::scrub(&self.name, &own), NAME_BYTES_MAX).to_owned();
        assert!(name.len() <= NAME_BYTES_MAX);
        let shared = Arc::new(Shared {
            trace_id: self.trace_id,
            name,
            started_us: record::now_us(),
            headed: AtomicU32::new(0),
            log_counts: Counts::default(),
            learned: Learned::new(),
        });
        let output = self.sink.map(|sink| {
            Arc::new(Output {
                sink,
                trace_id: self.trace_id,
                counts: Counts::default(),
            })
        });
        let inner = Arc::new(Inner::new(
            shared,
            categories,
            self.content,
            self.scrub,
            output,
            log_min,
        ));
        if let Some(output) = &inner.sink {
            let pass = Pass {
                content: inner.content,
                trace: output.trace_id,
                parent: 0,
                counts: [Some(&output.counts), None],
            };
            let header = record::header(&inner, inner.categories, pass);
            write_line(&*output.sink, &header);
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
    /// The nearest span up to `span` that the sink was given, 0 for none.
    sunk: u64,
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

    /// Returns a scope in the same trace with `categories` added to what its
    /// sink takes. `content` replaces this scope's content flag when given.
    /// Without a sink neither changes what is recorded.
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
            sunk: self.sunk,
        }
    }

    fn merge(&self, other: &Inner) -> Ctx {
        let (outer, union) = (&*self.inner, self.inner.categories.union(other.categories));
        let replaced = if other.content_set {
            other.content
        } else {
            outer.content
        };
        let (categories, content) = match (&outer.sink, &other.sink) {
            (Some(_), None) => (
                outer.categories,
                outer.content && (other.content || !other.content_set),
            ),
            (None, Some(_)) => (other.categories, other.content),
            (Some(_), Some(_)) => (union, outer.content && replaced),
            (None, None) => (union, replaced),
        };
        let mut scrub = self.inner.scrub.clone();
        let mut known: HashSet<&str> = self.inner.scrub.iter().map(String::as_str).collect();
        let mut brought = other.secrets();
        brought.retain(|&secret| known.insert(secret));
        scrub.extend(brought.iter().map(|&secret| secret.to_owned()));
        if self.inner.shared.learned.add(brought) {
            self.warn_secrets_full();
        }
        let inner = Inner::new(
            self.inner.shared.clone(),
            categories,
            Some(content),
            scrub,
            outer.sink.clone().or_else(|| other.sink.clone()),
            outer.log_min.into_iter().chain(other.log_min).min(),
        );
        Ctx {
            inner: Arc::new(inner),
            span: self.span,
            sunk: if outer.sink.is_some() { self.sunk } else { 0 },
        }
    }

    /// Returns the trace id of the outermost tracer of this scope, which the
    /// log's records show. A sink's records show the id of its header.
    pub fn trace_id(&self) -> u64 {
        self.inner.shared.trace_id
    }

    /// Returns the current span id, 0 at the root.
    pub fn span_id(&self) -> u64 {
        self.span
    }

    /// Returns the categories this scope's sink takes.
    ///
    /// Without a sink it returns what the scope's tracers were given. The log
    /// takes every category whatever this says.
    pub fn categories(&self) -> TraceSet {
        self.inner.categories
    }

    /// Returns whether this scope's sink keeps content; `false` without a
    /// sink, as the log never keeps it.
    pub fn content(&self) -> bool {
        self.inner.sink.is_some() && self.inner.content
    }

    /// Returns whether this scope writes to a sink. A scope that only feeds
    /// the log gets one by entering a tracer that has it.
    pub fn has_sink(&self) -> bool {
        self.inner.sink.is_some()
    }

    /// Returns this scope inside span `span`, which the sink was given when
    /// `sunk`.
    pub(crate) fn child(&self, span: u64, sunk: bool) -> Ctx {
        Ctx {
            inner: self.inner.clone(),
            span,
            sunk: if sunk { span } else { self.sunk },
        }
    }

    /// Whether the sink was given the start of the current span.
    pub(crate) fn span_is_sunk(&self) -> bool {
        self.span != 0 && self.sunk == self.span
    }

    /// Whether the sink has no span of this scope open.
    pub(crate) fn sink_at_root(&self) -> bool {
        self.sunk == 0
    }

    /// Whether the sink takes category `cat`.
    pub(crate) fn sinks(&self, cat: Trace) -> bool {
        self.has_sink() && self.inner.categories.contains(cat)
    }

    pub(crate) fn alloc_span(&self) -> u64 {
        let id = NEXT_SPAN.fetch_add(1, Ordering::Relaxed);
        assert!(id < u64::MAX, "span ids exhausted");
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

    /// Writes one record to the outputs that take it: the sink when `sunk`,
    /// the log when `logged`. The sink's record has the id of its header. It is
    /// built once, or twice when the two records would differ, in their trace
    /// id, their parent or because `holds_content` and the sink keeps it.
    pub(crate) fn emit<F: Clone>(
        &self,
        level: Level,
        (sunk, logged): (bool, bool),
        holds_content: bool,
        fields: F,
        build: impl Fn(Pass, F) -> String,
    ) {
        let sunk = self.inner.sink.as_deref().filter(|_| sunk).map(|output| {
            let pass = Pass {
                content: self.inner.content && holds_content,
                trace: output.trace_id,
                parent: self.sunk,
                counts: [Some(&output.counts), None],
            };
            (&*output.sink, pass)
        });
        let logged = logged.then(|| Pass {
            content: false,
            trace: self.inner.shared.trace_id,
            parent: self.span,
            counts: [None, Some(&self.inner.shared.log_counts)],
        });
        match (sunk, logged) {
            (Some((sink, ours)), Some(log))
                if (ours.content, ours.trace, ours.parent)
                    == (log.content, log.trace, log.parent) =>
            {
                let pass = Pass {
                    counts: [ours.counts[0], log.counts[1]],
                    ..log
                };
                let line = build(pass, fields);
                write_line(sink, &line);
                self.log_line(level, &line);
            }
            (Some((sink, ours)), Some(log)) => {
                write_line(sink, &build(ours, fields.clone()));
                self.log_line(level, &build(log, fields));
            }
            (Some((sink, ours)), None) => write_line(sink, &build(ours, fields)),
            (None, Some(log)) => self.log_line(level, &build(log, fields)),
            (None, None) => {}
        }
    }

    /// Adds fields a span could not hold to the outputs that get its end.
    pub(crate) fn count_dropped(&self, (sunk, logged): (bool, bool), dropped: u64) {
        if let Some(output) = self.inner.sink.as_deref().filter(|_| sunk) {
            output.counts.add(dropped, 0);
        }
        if logged {
            self.inner.shared.log_counts.add(dropped, 0);
        }
    }

    /// The counts of the log's footer.
    pub(crate) fn log_counts(&self) -> &Counts {
        &self.inner.shared.log_counts
    }

    /// Writes `line` to the log, after this trace's header the first time.
    pub(crate) fn log_line(&self, level: Level, line: &str) {
        let header = || {
            let pass = Pass {
                content: false,
                trace: self.inner.shared.trace_id,
                parent: 0,
                counts: [None, None],
            };
            record::header(&self.inner, TraceSet::all(), pass)
        };
        let shared = &self.inner.shared;
        if !log::write_headed(&shared.headed, header, line, level) {
            shared.log_counts.add(1, 0);
        }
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
        let secrets = self.inner.secrets();
        let policy = Policy {
            secrets: &secrets,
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
            Some(err) => Some(redact::scrub_cut(err, &secrets).0),
            None => plain("reason").or_else(|| plain("error")),
        };
        let name = redact::scrub(name, &secrets);
        log::alert(level, &name, reason.as_deref());
    }

    /// Says once, as a warning of this scope in its sink and its log, that
    /// the trace holds no more secrets. Stderr gets it only with the log.
    fn warn_secrets_full(&self) {
        const NAME: &str = "trace.secrets_full";
        let reason = format!(
            "more than {LEARNED_MAX} groups of secrets from inner tracers; \
             the rest are removed only inside their own scopes"
        );
        let fields = vec![("reason", Value::from(reason))];
        let outputs = (self.has_sink(), self.logs(Level::Warn));
        let ts_us = record::now_us();
        self.alert(Level::Warn, NAME, None, fields.iter().map(|(k, v)| (*k, v)));
        self.emit(Level::Warn, outputs, false, fields, |pass, fields| {
            record::event(self, pass, Trace::Laws, Level::Warn, NAME, ts_us, fields)
        });
    }

    pub(crate) fn flush(&self) {
        if let Some(output) = &self.inner.sink {
            flush_sink(&*output.sink);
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
                .is_some_and(|ctx| ctx.as_ref().is_some_and(|c| c.inner.live.contains(t)))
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
    let outputs = (ctx.sinks(cat), ctx.logs(level));
    if outputs == (false, false) {
        return;
    }
    let ts_us = record::now_us();
    ctx.alert(level, name, None, fields.iter().map(|(k, v)| (*k, v)));
    let holds_content = holds_content(fields.iter().map(|(_, value)| value));
    ctx.emit(level, outputs, holds_content, fields, |pass, fields| {
        record::event(&ctx, pass, cat, level, name, ts_us, fields)
    });
}

/// Whether any of `values` is user content, which only a sink can keep.
pub(crate) fn holds_content<'a>(mut values: impl Iterator<Item = &'a Value>) -> bool {
    values.any(|value| matches!(value, Value::Content(_)))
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
    fn entering_a_tracer_again_does_not_repeat_its_secrets() {
        let tracer = |secrets: [&str; 2]| {
            let builder = Tracer::builder().log(LogLevel::Off);
            let builder = builder.scrub(secrets[0]).scrub(secrets[1]);
            builder.build().unwrap()
        };
        let outer = tracer(["shared", "outer"]);
        let inner = tracer(["shared", "inner"]);
        let secrets = outer.enter(|| {
            inner.enter(|| inner.enter(|| inner.enter(|| current().unwrap().inner.scrub.clone())))
        });
        assert_eq!(secrets, ["shared", "outer", "inner"]);
    }

    #[test]
    fn trace_ids_differ() {
        assert_ne!(new_trace_id(), new_trace_id());
    }
}
