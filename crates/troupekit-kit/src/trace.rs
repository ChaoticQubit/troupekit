use crate::agent::Agent;
use crate::built::Cancel;
use crate::error::KitError;
use crate::graph::{Graph, Node};
use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use troupekit_core::ids::RunId;
use troupekit_core::secret::Secret;
use troupekit_trace::{
    JsonlSink, Level, LogLevel, Span, Trace, TraceError, TraceSet, TraceSink, Tracer,
    TracerBuilder, default_trace_path, trace, trace_span,
};

#[derive(Clone, Default)]
pub(crate) struct TraceConfig {
    categories: TraceSet,
    content: bool,
    sink: Option<Arc<dyn TraceSink>>,
    file: Option<PathBuf>,
    log: Option<LogLevel>,
}

#[derive(Clone)]
pub(crate) struct Traced {
    pub tracer: Tracer,
    pub path: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub(crate) struct Tracing {
    pub traced: Option<Traced>,
    pub bare: Option<Tracer>,
    pub quiet: Option<Arc<Quiet>>,
}

/// What a quiet tracer is built from, so each run can have its own.
pub(crate) struct Quiet {
    owner: String,
    keys: Vec<Secret>,
}

impl Tracing {
    pub(crate) fn scope(&self) -> Option<Tracer> {
        match &self.traced {
            Some(traced) => Some(traced.tracer.clone()),
            None => self.bare_scope(),
        }
    }

    /// Returns the scope of a run without a trace of its own. Inside a scope
    /// it is the stored tracer. Without one, only a quiet run has a scope: a
    /// new tracer, so that the keys it learns end with the run. If that
    /// tracer cannot be built, the stored one still keeps the log off.
    pub(crate) fn bare_scope(&self) -> Option<Tracer> {
        if troupekit_trace::current().is_some() {
            return self.bare.clone();
        }
        let quiet = self.quiet.as_deref()?;
        let fresh = silent(&quiet.owner, &quiet.keys).inspect_err(warn_log_unavailable);
        fresh.ok().or_else(|| self.bare.clone())
    }

    /// Returns the scope of a build without a trace of its own: a quiet one
    /// when no scope is around, so the build writes nothing to the log.
    pub(crate) fn build_scope(&self) -> Option<Tracer> {
        match troupekit_trace::current() {
            Some(_) => None,
            None => self.bare_scope(),
        }
    }
}

pub(crate) enum Brought<'a> {
    Agent(&'a Agent),
    Graph(&'a Graph),
}

pub(crate) fn model_keys(root: Brought<'_>) -> Vec<Secret> {
    let mut keys = Vec::new();
    let mut unread = vec![root];
    while let Some(brought) = unread.pop() {
        match brought {
            Brought::Agent(agent) => {
                keys.extend(agent.trace_secret());
                unread.extend(agent.members.agents().map(Brought::Agent));
            }
            Brought::Graph(graph) => {
                unread.extend(graph.nodes.iter().filter_map(|(_, node)| match node {
                    Node::Agent(agent) => Some(Brought::Agent(agent)),
                    Node::Step(_) => None,
                    Node::Sub(sub) => Some(Brought::Graph(&sub.graph)),
                }));
            }
        }
    }
    keys
}

impl TraceConfig {
    pub(crate) fn is_on(&self) -> bool {
        !self.categories.is_empty()
    }

    fn set_categories(&mut self, categories: TraceSet) {
        self.categories = categories;
    }

    fn set_logging(&mut self, on: bool) {
        self.log = Some(if on { LogLevel::Info } else { LogLevel::Off });
    }

    pub(crate) fn sets_log(&self) -> bool {
        self.log.is_some()
    }

    pub(crate) fn follow_log(&mut self, leader: &TraceConfig) {
        self.log = leader.log;
    }

    fn log_level(&self, env: Option<LogLevel>, default: LogLevel) -> LogLevel {
        if env == Some(LogLevel::Off) {
            LogLevel::Off
        } else {
            self.log.or(env).unwrap_or(default)
        }
    }

    pub(crate) fn bare(&self, owner: &str, keys: &[Secret]) -> Result<Tracing, KitError> {
        let quiet = self.log == Some(LogLevel::Off);
        if !quiet && keys.is_empty() {
            return Ok(Tracing::default());
        }
        let tracer =
            silent(owner, keys).map_err(|e| KitError::config(owner, format!("tracer: {e}")))?;
        let quiet = quiet.then(|| {
            Arc::new(Quiet {
                owner: owner.to_owned(),
                keys: keys.to_vec(),
            })
        });
        Ok(Tracing {
            traced: None,
            bare: Some(tracer),
            quiet,
        })
    }

    /// Returns the traces of a graph. With more keys than can be scrubbed
    /// and tracing off, the graph is quiet and one warning says so; with
    /// tracing on, this fails.
    pub(crate) fn of_graph(
        &self,
        owner: &str,
        name: &str,
        keys: &[Secret],
    ) -> Result<(Option<Traced>, Tracing), KitError> {
        match silent(name, keys) {
            Err(error @ TraceError::TooManySecrets(_)) if !self.is_on() => {
                self.warn_unscrubbed(&error);
                let off = TraceConfig {
                    log: Some(LogLevel::Off),
                    ..TraceConfig::default()
                };
                Ok((None, off.bare(owner, &[])?))
            }
            _ => Ok((self.open(owner, name, keys)?, self.bare(owner, keys)?)),
        }
    }

    fn warn_unscrubbed(&self, error: &TraceError) {
        if troupekit_trace::enabled(Trace::Agents) {
            trace!(
                level: Level::Warn,
                Trace::Agents,
                "log.unavailable",
                reason = error.to_string()
            );
        } else if self.log_level(LogLevel::from_env(), LogLevel::Warn) != LogLevel::Off {
            warn_log_unavailable(error);
        }
    }

    pub(crate) fn open(
        &self,
        owner: &str,
        name: &str,
        secrets: &[Secret],
    ) -> Result<Option<Traced>, KitError> {
        let categories = (!self.categories.is_empty()).then_some(self.categories);
        let level = self.log_level(LogLevel::from_env(), LogLevel::default());
        let log = (level != LogLevel::Off).then_some(level);
        if categories.is_none() && log.is_none() {
            return Ok(None);
        }
        let mut builder = scrubbing(name, secrets);
        if let Some(level) = log {
            builder = builder.log(level);
        }
        let Some(categories) = categories else {
            let only_log = builder.build().inspect_err(warn_log_unavailable).ok();
            return Ok(only_log.map(|tracer| Traced { tracer, path: None }));
        };
        builder = builder.categories(categories).content(self.content);
        let (sink, path): (Arc<dyn TraceSink>, Option<PathBuf>) = match &self.sink {
            Some(sink) => (sink.clone(), None),
            None => {
                let path = self
                    .file
                    .clone()
                    .unwrap_or_else(|| default_trace_path(name, builder.trace_id()));
                let sink = JsonlSink::create(&path).map_err(|e| {
                    KitError::config(owner, format!("trace file `{}`: {e}", path.display()))
                })?;
                (Arc::new(sink), Some(path))
            }
        };
        let tracer = builder
            .sink(sink)
            .build()
            .map_err(|e| KitError::config(owner, format!("tracer: {e}")))?;
        assert_eq!(
            tracer.categories(),
            categories,
            "the tracer keeps the categories"
        );
        Ok(Some(Traced { tracer, path }))
    }
}

fn scrubbing(name: &str, secrets: &[Secret]) -> TracerBuilder {
    let mut builder = Tracer::builder().name(name);
    let distinct: BTreeSet<&str> = secrets.iter().map(Secret::expose).collect();
    for secret in distinct {
        builder = builder.scrub(secret);
    }
    builder
}

fn silent(name: &str, keys: &[Secret]) -> Result<Tracer, TraceError> {
    scrubbing(name, keys).log(LogLevel::Off).build()
}

fn warn_log_unavailable(error: &TraceError) {
    let plain = Tracer::builder().name("troupekit").log(LogLevel::Warn);
    if let Ok(tracer) = plain.build() {
        tracer.enter(|| {
            trace!(
                level: Level::Warn,
                Trace::Agents,
                "log.unavailable",
                reason = error.to_string()
            );
        });
    }
}

/// Opens the root span `span_name` of a streamed run before its setup,
/// as the root of `traced`, or a disabled span when tracing is off. Input: the trace, category, span and owner names.
/// Output: the span, for `in_trace` and `close_root`.
pub(crate) fn open_root(
    traced: Option<&Traced>,
    cat: Trace,
    span_name: &'static str,
    owner: &str,
) -> Span {
    let mut span = match traced {
        Some(traced) => traced
            .tracer
            .enter(|| trace_span!(cat, span_name, name = owner)),
        None => Span::none(),
    };
    span.fail(DROPPED);
    span
}

const DROPPED: &str = "run dropped before it finished";

/// Runs `fut` with `scope` as the current trace scope, or as it is without
/// one, so spans of a category the root span lacks still reach the sink.
/// Input: the scope and the future. Output: its output.
pub(crate) async fn in_trace<F: Future>(scope: Option<Tracer>, fut: F) -> F::Output {
    match scope {
        Some(tracer) => tracer.in_scope(fut).await,
        None => fut.await,
    }
}

/// Runs `work` inside the open root `span`, whose run id is already
/// recorded, and ends the span as `verdict` says once `work` ended.
/// Input: the span, the run's stop request and the work.
/// Output: the result of `work`.
pub(crate) async fn close_root<T>(
    mut span: Span,
    cancel: &Cancel,
    work: impl Future<Output = Result<T, KitError>>,
) -> Result<T, KitError> {
    let result = span.instrument(work).await;
    verdict(&mut span, cancel, result.as_ref().err());
    result
}

/// Marks the root `span` of a run that ended with `error`, or without one.
/// A run its caller dropped gets a `reason`, and counts as failed only
/// when its last step or its saving did, or while it owes the ledger a cost.
fn verdict(span: &mut Span, cancel: &Cancel, error: Option<&KitError>) {
    let code = error.map(KitError::code);
    let (failed, reason) = if cancel.is_abandoned() {
        let reason = match code {
            None | Some("cancelled") => cancel.last_step().unwrap_or("cancelled"),
            Some(code) => code,
        };
        (!matches!(reason, "cancelled" | "paused"), Some(reason))
    } else {
        (error.is_some(), None)
    };
    if failed {
        span.fail("run did not finish");
    } else {
        span.complete();
    }
    if let Some(reason) = reason {
        span.record("reason", reason);
    }
}

/// The open root span of a run that is not streamed, offered by
/// `root_span` to the task that does the run's work.
pub(crate) struct Root {
    span: Span,
    has_run_id: bool,
}

type RootSlot = Arc<Mutex<Option<Root>>>;

tokio::task_local! {
    static ROOT: RootSlot;
}

/// Takes the root span offered to the current task, if any, so the caller
/// of this ends it instead of `root_span`.
pub(crate) fn take_root() -> Option<Root> {
    let taken = ROOT.try_with(|slot| slot.lock().unwrap_or_else(PoisonError::into_inner).take());
    taken.ok().flatten()
}

impl Root {
    /// Records `run_id` unless the span has one, then ends the span as
    /// `close_root` does. Output: the result of `work`.
    pub(crate) async fn close<T>(
        mut self,
        run_id: RunId,
        cancel: &Cancel,
        work: impl Future<Output = Result<T, KitError>>,
    ) -> Result<T, KitError> {
        if !self.has_run_id {
            self.span.record("run_id", run_id.to_string());
        }
        close_root(self.span, cancel, work).await
    }
}

/// Runs `work` as one root span `span_name` in `tracing`, or without a span
/// when tracing is off. `run_id` is known for a resume; otherwise it is read
/// from the result. A `detached` call inside `work` takes the span over and
/// ends it with its own task. Returns the result of `work` unchanged.
pub(crate) async fn root_span<T>(
    tracing: &Tracing,
    cat: Trace,
    span_name: &'static str,
    owner: &str,
    run_id: Option<RunId>,
    work: impl Future<Output = Result<T, KitError>>,
    id_of: impl Fn(&T) -> RunId,
) -> Result<T, KitError> {
    let Some(traced) = &tracing.traced else {
        let work = ROOT.scope(RootSlot::default(), Box::pin(work));
        return match tracing.bare_scope() {
            Some(tracer) => tracer.in_scope(work).await,
            None => work.await,
        };
    };
    let scoped = async {
        let mut span = trace_span!(cat, span_name, name = owner);
        if let Some(id) = run_id {
            span.record("resumed", true);
            span.record("run_id", id.to_string());
        }
        span.fail(DROPPED);
        let work = Box::pin(span.instrument(work));
        let has_run_id = run_id.is_some();
        let slot = RootSlot::new(Mutex::new(Some(Root { span, has_run_id })));
        let result = ROOT.scope(slot.clone(), work).await;
        let left = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        let Some(Root { mut span, .. }) = left else {
            return result;
        };
        let found = match &result {
            Ok(value) => Some(id_of(value)),
            Err(err) => err.run_id(),
        };
        if let (None, Some(id)) = (run_id, found) {
            span.record("run_id", id.to_string());
        }
        if result.is_err() {
            span.fail("run did not finish");
        } else {
            span.complete();
        }
        result
    };
    traced.tracer.in_scope(scoped).await
}

pub(crate) fn path_of(traced: &Option<Traced>) -> Option<&Path> {
    traced.as_ref().and_then(|t| t.path.as_deref())
}

impl Agent {
    /// Turns tracing on with every category, or off. Default off.
    /// Covers `build` and every run; spans go to `trace_to`, `trace_file`
    /// or `./traces/<name>-<trace id>.jsonl` (`$TROUPEKIT_TRACE_DIR`).
    ///
    /// [`Graph::build`](crate::Graph::build) refuses a node agent with
    /// tracing on: set it on the graph.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_kit::Agent;
    ///
    /// let traced = Agent::new("helper").tracing(true);
    /// ```
    pub fn tracing(mut self, on: bool) -> Self {
        self.trace.categories = on.then(TraceSet::all).unwrap_or_default();
        self
    }

    /// Turns the process-wide log on at [`LogLevel::Info`], or off.
    /// The same as [`log_level`](Self::log_level); the last call wins.
    ///
    /// [Tool members](Self::agent_tool) and [delegates](Self::delegates)
    /// follow their leader, also a leader without this call.
    ///
    /// [`Graph::build`](crate::Graph::build) refuses a node agent with this
    /// set, on or off: set it on the graph. A team refuses it on a member.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_kit::Agent;
    ///
    /// let quiet = Agent::new("helper").logging(false);
    /// ```
    pub fn logging(mut self, on: bool) -> Self {
        self.trace.set_logging(on);
        self
    }

    /// Turns the process-wide log on at `level`, or off with
    /// [`LogLevel::Off`]. The last call of this or
    /// [`logging`](Self::logging) wins.
    ///
    /// The log is one per process: JSON lines in `./logs`, or the folder in
    /// `TROUPEKIT_LOG_DIR`. `TROUPEKIT_LOG=off` turns it off whatever the
    /// code says; otherwise the code wins over the variable. Without a call,
    /// the variable sets the level, and without either it is
    /// [`LogLevel::Info`].
    /// Off in the code also holds while a run steps: it starts no log of its
    /// own. Inside a trace scope that is already there, that scope decides.
    /// Turning [`tracing`](Self::tracing) off, or an empty
    /// [`trace`](Self::trace) list, leaves the log as it is.
    ///
    /// The log records every category at or above its level;
    /// [`trace`](Self::trace) limits only the trace file or sink. The log
    /// withholds content, also with
    /// [`trace_content`](Self::trace_content), and never makes `build` or a
    /// run fail: a log that cannot start is left off with one warning. It
    /// has no [`trace_path`](crate::BuiltAgent::trace_path).
    ///
    /// A write past a process file size limit, such as `ulimit -f`, can end
    /// the program; `TROUPEKIT_LOG=off` avoids that. A log folder the log
    /// makes keeps itself out of git, one that already exists does not. A web
    /// server run by the same user on the working folder also serves `./logs`.
    ///
    /// [Tool members](Self::agent_tool) and [delegates](Self::delegates)
    /// follow their leader: its setting, or its lack of one, also holds while
    /// they are built, and a member's own setting has no effect.
    ///
    /// [`Graph::build`](crate::Graph::build) refuses a node agent with a log
    /// setting: set it on the graph. A team refuses one on a
    /// [member](Self::members) or [handoff](Self::handoffs): set it on the
    /// leader.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_kit::prelude::{Agent, LogLevel};
    ///
    /// let careful = Agent::new("helper").log_level(LogLevel::Warn);
    /// ```
    pub fn log_level(mut self, level: LogLevel) -> Self {
        self.trace.log = Some(level);
        self
    }

    /// Turns tracing on for the listed categories only.
    /// An empty list turns tracing off.
    /// Returns the builder.
    pub fn trace(mut self, categories: impl IntoIterator<Item = Trace>) -> Self {
        self.trace.set_categories(categories.into_iter().collect());
        self
    }

    /// Keeps prompt, reply, tool argument, query and document text in
    /// spans. Default off: spans then hold only byte counts.
    ///
    /// Either way, and in the log too, the model API keys are scrubbed: the
    /// agent's own and those of every member and of every member's members.
    ///
    /// A finished [`BuiltAgent`](crate::BuiltAgent) that runs inside another
    /// trace, as a tool, in a tool closure or in a host, first tells that
    /// trace its keys and those of its members. They are removed from what
    /// that trace writes from then on, not from earlier records. The trace
    /// keeps no key under 8 bytes, and keys for at most 64 such groups; past
    /// that it warns once, and a run with its log off and no trace of its own
    /// has nowhere to show that warning. A key that a tool closure, an
    /// embedder, a store or a model client holds itself is not known here.
    ///
    /// A finished agent with its own log or trace file, run inside this one,
    /// writes them under its own settings, not under this agent's.
    pub fn trace_content(mut self, on: bool) -> Self {
        self.trace.content = on;
        self
    }

    /// Sends trace records to `sink` instead of a file.
    /// Takes effect only with tracing on; replaces `trace_file`.
    /// Returns the builder.
    pub fn trace_to(mut self, sink: Arc<dyn TraceSink>) -> Self {
        self.trace.sink = Some(sink);
        self.trace.file = None;
        self
    }

    /// Writes trace records to the new file `path`; an existing file is
    /// refused at `build`. Takes effect only with tracing on; replaces
    /// `trace_to`.
    pub fn trace_file(mut self, path: impl AsRef<Path>) -> Self {
        self.trace.file = Some(path.as_ref().to_path_buf());
        self.trace.sink = None;
        self
    }
}

impl Graph {
    /// Turns tracing on with every category, or off. Default off.
    /// Covers `build`, every run and every agent node; spans go to
    /// `trace_to`, `trace_file` or `./traces/<name>-<trace id>.jsonl`.
    ///
    /// `build` refuses a subgraph with tracing on, and a node agent with
    /// tracing on: set it on the outer graph.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_kit::Graph;
    ///
    /// let traced = Graph::new("pipeline").tracing(true);
    /// ```
    pub fn tracing(mut self, on: bool) -> Self {
        self.trace.categories = on.then(TraceSet::all).unwrap_or_default();
        self
    }

    /// Turns the process-wide log on at [`LogLevel::Info`], or off.
    /// The same as [`log_level`](Self::log_level); the last call wins.
    ///
    /// `build` refuses a node agent or a subgraph with this set, on or off:
    /// set it on the outer graph.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_kit::Graph;
    ///
    /// let quiet = Graph::new("pipeline").logging(false);
    /// ```
    pub fn logging(mut self, on: bool) -> Self {
        self.trace.set_logging(on);
        self
    }

    /// Turns the process-wide log on at `level`, or off with
    /// [`LogLevel::Off`]. The last call of this or
    /// [`logging`](Self::logging) wins.
    ///
    /// The log is one per process: JSON lines in `./logs`, or the folder in
    /// `TROUPEKIT_LOG_DIR`. `TROUPEKIT_LOG=off` turns it off whatever the
    /// code says; otherwise the code wins over the variable. Without a call,
    /// the variable sets the level, and without either it is
    /// [`LogLevel::Info`].
    /// Off in the code also holds while a run steps: it starts no log of its
    /// own. Inside a trace scope that is already there, that scope decides.
    /// Turning [`tracing`](Self::tracing) off, or an empty
    /// [`trace`](Self::trace) list, leaves the log as it is.
    ///
    /// The log records every category at or above its level;
    /// [`trace`](Self::trace) limits only the trace file or sink. The log
    /// withholds content, also with
    /// [`trace_content`](Self::trace_content), and never makes `build` or a
    /// run fail: a log that cannot start is left off with one warning. It
    /// has no [`trace_path`](crate::BuiltGraph::trace_path).
    ///
    /// [`Agent::log_level`](crate::Agent::log_level) says what a file size
    /// limit, git and a web server do with the log.
    ///
    /// The graph's setting covers its agent nodes and subgraphs; `build`
    /// refuses a log setting on a node's agent or on a subgraph.
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_kit::prelude::{Graph, LogLevel};
    ///
    /// let careful = Graph::new("pipeline").log_level(LogLevel::Warn);
    /// ```
    pub fn log_level(mut self, level: LogLevel) -> Self {
        self.trace.log = Some(level);
        self
    }

    /// Turns tracing on for the listed categories only.
    /// An empty list turns tracing off.
    /// Returns the builder.
    pub fn trace(mut self, categories: impl IntoIterator<Item = Trace>) -> Self {
        self.trace.set_categories(categories.into_iter().collect());
        self
    }

    /// Keeps prompt, reply, tool argument, query and document text in
    /// spans. Default off: spans then hold only byte counts.
    ///
    /// Either way, and in the log too, the model API keys are scrubbed: those
    /// of every agent node, in subgraphs too.
    ///
    /// A finished [`BuiltAgent`](crate::BuiltAgent) that a tool or a step
    /// runs first tells the graph's trace its keys and those of its members.
    /// They are removed from what the trace writes from then on, not from
    /// earlier records; the limits of
    /// [`Agent::trace_content`](crate::Agent::trace_content) apply. A key
    /// that a tool closure, an embedder, a store or a model client holds
    /// itself is not known here.
    ///
    /// A trace can remove at most 1024 different keys. With more, `build`
    /// fails when tracing is on. Otherwise the runs keep the process log off
    /// and `build` warns once with `log.unavailable`, unless the graph's own
    /// log is turned off. A trace scope that is already there still decides what is
    /// written, and it is told none of the graph's keys.
    ///
    /// A finished agent with its own log or trace file, run by a tool or a
    /// step, writes them under its own settings: those of the graph do not
    /// cover it.
    /// A run with its log off and no trace of its own also has nowhere to show
    /// the warning of the 64-group limit of
    /// [`Agent::trace_content`](crate::Agent::trace_content).
    pub fn trace_content(mut self, on: bool) -> Self {
        self.trace.content = on;
        self
    }

    /// Sends trace records to `sink` instead of a file.
    /// Takes effect only with tracing on; replaces `trace_file`.
    /// Returns the builder.
    pub fn trace_to(mut self, sink: Arc<dyn TraceSink>) -> Self {
        self.trace.sink = Some(sink);
        self.trace.file = None;
        self
    }

    /// Writes trace records to the new file `path`; an existing file is
    /// refused at `build`. Takes effect only with tracing on; replaces
    /// `trace_to`.
    pub fn trace_file(mut self, path: impl AsRef<Path>) -> Self {
        self.trace.file = Some(path.as_ref().to_path_buf());
        self.trace.sink = None;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_tracing_off_leaves_the_log_to_its_own_settings() {
        let switched = Agent::new("a").tracing(false);
        let emptied = Agent::new("a").trace([]);
        for agent in [switched, emptied] {
            assert_eq!(agent.trace.log_level(None, LogLevel::Info), LogLevel::Info);
        }
    }

    #[test]
    fn the_variable_off_then_code_then_the_variable_then_the_default() {
        let (off, info, debug) = (LogLevel::Off, LogLevel::Info, LogLevel::Debug);
        let mut config = TraceConfig::default();
        assert_eq!(config.log_level(None, info), info);
        assert_eq!(config.log_level(Some(debug), info), debug);
        assert_eq!(config.log_level(Some(off), info), off);
        config.log = Some(debug);
        assert_eq!(config.log_level(Some(off), info), off);
        assert_eq!(config.log_level(Some(info), off), debug);
        config.log = Some(off);
        assert_eq!(config.log_level(Some(debug), info), off);
    }

    #[test]
    fn a_traced_build_over_the_secret_limit_is_refused() {
        let mut config = TraceConfig::default();
        let secrets: Vec<Secret> = (0..=1024)
            .map(|n| Secret::new(format!("k{n}")).unwrap())
            .collect();
        config.set_categories(TraceSet::all());
        config.sink = Some(Arc::new(troupekit_trace::MemorySink::default()));
        assert!(config.open("o", "n", &secrets).is_err());
    }

    #[test]
    fn a_repeated_secret_is_counted_once() {
        let mut config = TraceConfig::default();
        config.set_categories(TraceSet::all());
        config.sink = Some(Arc::new(troupekit_trace::MemorySink::default()));
        let secrets = vec![Secret::new("k".to_string()).unwrap(); 1025];
        assert!(matches!(config.open("o", "n", &secrets), Ok(Some(_))));
    }
}
