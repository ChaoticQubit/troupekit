use super::{BuiltGraph, Busy, Graph, GraphReport, input_state, start};
use crate::built::{
    Cancel, Claim, Held, MAX_STEPS_PER_WINDOW, Progress, Queue, RunStream, StreamIo,
    StreamSettings, detached, kept_store, leased, settle_if_lost, text_of,
};
use crate::error::KitError;
use crate::trace::{close_root, in_trace, open_root};
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use troupekit_agent::{AgentError, AgentIo, EventSink, Persona};
use troupekit_core::ids::RunId;
use troupekit_core::store::{CheckpointStore, LeaseKeeper};
use troupekit_graph::{Conditions, Flow, GraphError, GraphIo};
use troupekit_graph::{GraphOutcome, GraphRun, GraphStatus};
use troupekit_trace::{Trace, TraceSpec};

impl Graph {
    /// Sends every event of the graph and of its agent nodes to `sink`.
    /// Agent nodes run under their own run ids, so order by `seq` only
    /// within one run id. Defaults to a sink that drops events.
    pub fn events(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = Some(sink);
        self
    }

    /// Builds the graph and starts a streamed run on `input`, returning the
    /// stream once the run id is known.
    ///
    /// Keep a [`BuiltGraph`] to run many times.
    ///
    /// # Errors
    ///
    /// Fails as [`build`](Self::build) does, then as
    /// [`BuiltGraph::stream`].
    pub async fn stream(
        self,
        input: impl Into<String>,
    ) -> Result<RunStream<GraphReport>, KitError> {
        self.build().await?.stream(input).await
    }
}

impl BuiltGraph {
    /// Starts a graph run on `input`: saves the first checkpoint and
    /// returns the run id, with no node run yet.
    ///
    /// Continue it with [`resume`](Self::resume) or
    /// [`resume_for`](Self::resume_for).
    ///
    /// # Errors
    ///
    /// [`KitError::Config`] when the graph has in-memory checkpoints,
    /// [`KitError::Graph`] when the run cannot start, and
    /// [`KitError::Store`] when the first checkpoint cannot be saved.
    pub async fn start(&self, input: impl Into<String>) -> Result<RunId, KitError> {
        let input = input.into();
        self.traced(None, self.start_untraced(input), |run_id| *run_id)
            .await
    }

    async fn start_untraced(&self, input: String) -> Result<RunId, KitError> {
        let inner = &self.inner;
        let store = self.durable("start")?;
        let state = input_state(&input);
        let run = start(
            &inner.workflow,
            inner.flow.as_ref(),
            state,
            inner.limits.clone(),
            &inner.io,
        )
        .await?;
        let checkpoint = run.checkpoint();
        assert_eq!(checkpoint.step, 0);
        store.save(checkpoint).await?;
        Ok(run.run_id())
    }

    /// Continues graph run `run_id` for about `budget` on the io clock,
    /// saving after every step.
    ///
    /// A node in flight finishes, so leave one model call of slack. Returns
    /// the last node's output as text when done, whatever the budget; a
    /// retry wait that would pass the budget is [`Progress::Pending`], as is
    /// a run another call in this process steps. Only one process may
    /// resume a run at a time.
    ///
    /// # Errors
    ///
    /// Same as [`resume`](Self::resume).
    pub async fn resume_for(&self, run_id: RunId, budget: Duration) -> Result<Progress, KitError> {
        let work = self.resume_for_untraced(run_id, budget);
        self.traced(Some(run_id), work, |_| run_id).await
    }

    async fn resume_for_untraced(
        &self,
        run_id: RunId,
        budget: Duration,
    ) -> Result<Progress, KitError> {
        let budget_ms = i64::try_from(budget.as_millis()).unwrap_or(i64::MAX);
        let deadline_ms = self
            .inner
            .io
            .base
            .agent
            .clock()
            .now_ms()
            .saturating_add(budget_ms);
        let store = self.durable("resume_for")?;
        let Some(claim) = Claim::try_take(run_id) else {
            return Ok(Progress::Pending { run_id });
        };
        let busy = self.busy(run_id)?;
        let graph = self.clone();
        detached(claim, move |stop| async move {
            let Some(held) = graph.try_hold(run_id).await? else {
                return Ok(Progress::Pending { run_id });
            };
            let keeper = held.as_ref().map(Held::keeper);
            leased(run_id, held, async move {
                let run = graph.load(run_id).await?;
                graph
                    .window(run, store, deadline_ms, &stop, busy, keeper)
                    .await
            })
            .await
        })
        .await
    }

    /// Steps `run` until it ends, the io clock reaches `deadline_ms`,
    /// `MAX_STEPS_PER_WINDOW` steps ran or `cancel` is set after a step,
    /// saving after each step. Input: the restored run, its store, the
    /// deadline, the stop flag and the guard taken before the run was
    /// loaded. Output: the progress or the error.
    async fn window(
        &self,
        mut run: GraphRun,
        store: Arc<dyn CheckpointStore>,
        deadline_ms: i64,
        cancel: &Cancel,
        busy: Busy,
        keeper: Option<LeaseKeeper>,
    ) -> Result<Progress, KitError> {
        let inner = &self.inner;
        let run_id = run.run_id();
        let io = inner.io.kept(keeper.clone());
        let keeper = keeper.as_ref();
        assert_eq!(busy.run_id, run_id, "a run is stepped under its own guard");
        let clock = inner.io.base.agent.clock();
        let settled = !matches!(
            run.status(),
            GraphStatus::Queued | GraphStatus::Checkpointed
        );
        run.set_stop(cancel.stop());
        cancel.stepped(run.owes(), None);
        let mut steps = 0u32;
        while steps < MAX_STEPS_PER_WINDOW && (settled || clock.now_ms() < deadline_ms) {
            if cancel.is_set() {
                return Err(KitError::Cancelled { run_id });
            }
            let before = run.steps();
            let stepped = match run.step_durable(&io, store.as_ref()).await {
                Ok(outcome) if run.steps() == before => Ok(outcome),
                Ok(outcome) => {
                    assert_eq!(run.steps(), before + 1);
                    self.keep_held(&run, keeper).await.map(|()| outcome)
                }
                Err(e) => Err(e.into()),
            };
            let outcome = match stepped {
                Ok(outcome) => outcome,
                Err(e) => {
                    let owed = run.owed_entries();
                    let ledger = inner.io.agent().ledger();
                    let e = settle_if_lost(run_id, ledger, owed, e).await;
                    return Err(KitError::in_run(run_id, e));
                }
            };
            steps += 1;
            cancel.stepped(run.owes(), crate::graph::step_word(&outcome));
            if cancel.is_set() {
                return Err(KitError::Cancelled { run_id });
            }
            let max_retries = inner.workflow.max_retries;
            if let Some(at_ms) = super::owed_retry_at(&run, &outcome, max_retries, clock)? {
                if at_ms >= deadline_ms {
                    return Ok(Progress::Pending { run_id });
                }
                if super::wait_until(clock, at_ms, super::RETRY_WAIT_CHUNK_MS, cancel).await {
                    return Err(KitError::Cancelled { run_id });
                }
                continue;
            }
            match outcome {
                GraphOutcome::Continue => {}
                GraphOutcome::RetryAt { at_ms, .. } if at_ms >= deadline_ms => {
                    return Ok(Progress::Pending { run_id });
                }
                GraphOutcome::RetryAt { at_ms, .. } => {
                    if super::wait_until(clock, at_ms, super::RETRY_WAIT_CHUNK_MS, cancel).await {
                        return Err(KitError::Cancelled { run_id });
                    }
                }
                GraphOutcome::Waiting(reason) => return Err(KitError::Paused { run_id, reason }),
                GraphOutcome::Failed(reason) => {
                    return Err(KitError::failed(run_id, reason, run.host_failed()));
                }
                GraphOutcome::Done(state) => {
                    let Some(output) = inner.lasts.iter().find_map(|l| state.get(l)) else {
                        assert!(
                            inner.flow.is_some(),
                            "a finished chain run wrote its last node"
                        );
                        return Err(KitError::Failed {
                            run_id,
                            reason: "the run ended before its last node: an approval was declined"
                                .into(),
                        });
                    };
                    return Ok(Progress::Done(text_of(output)));
                }
            }
        }
        assert!(steps <= MAX_STEPS_PER_WINDOW);
        Ok(Progress::Pending { run_id })
    }

    /// Starts a graph run on `input` and returns the stream of its events
    /// and its agent nodes' events, with the default buffer. Needs no
    /// durable storage.
    ///
    /// # Errors
    ///
    /// [`KitError::Graph`] when the run cannot start and
    /// [`KitError::Store`] when the first checkpoint cannot be saved.
    /// Errors of the run itself come from
    /// [`RunStream::finish`](crate::RunStream::finish).
    pub async fn stream(
        &self,
        input: impl Into<String>,
    ) -> Result<RunStream<GraphReport>, KitError> {
        self.stream_with(input, StreamSettings::default()).await
    }

    /// Starts a streamed graph run on `input` with `settings`. Events also
    /// reach the graph's own [`events`](crate::Graph::events) sink.
    ///
    /// # Errors
    ///
    /// [`KitError::Config`] when the capacity is out of range, else as
    /// [`stream`](Self::stream).
    pub async fn stream_with(
        &self,
        input: impl Into<String>,
        settings: StreamSettings,
    ) -> Result<RunStream<GraphReport>, KitError> {
        let inner = &self.inner;
        settings.check(&inner.owner)?;
        let queue = Arc::new(Queue::new(settings.capacity));
        let io = StreamGraphIo {
            graph: self.clone(),
            agent: StreamIo {
                base: inner.io.base.agent.clone(),
                queue: queue.clone(),
            },
            store: inner.io.checkpoints(),
        };
        let scope = inner.trace.scope();
        let mut span = open_root(
            inner.trace.traced.as_ref(),
            Trace::Graphs,
            "graph.run",
            inner.workflow.name.as_str(),
        );
        let state = input_state(&input.into());
        let setup = async {
            let run = start(
                &inner.workflow,
                inner.flow.as_ref(),
                state,
                inner.limits.clone(),
                &io,
            )
            .await?;
            let claim = Claim::wait(run.run_id()).await;
            let busy = self.busy(run.run_id())?;
            self.keep(&run).await?;
            Ok::<_, KitError>((run, busy, claim))
        };
        let (mut run, busy, claim) = match in_trace(scope.clone(), span.instrument(setup)).await {
            Ok(ready) => ready,
            Err(err) => {
                span.fail("run did not start");
                span.record("reason", err.code());
                return Err(err);
            }
        };
        let run_id = run.run_id();
        span.record("run_id", run_id.to_string());
        let graph = self.clone();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        let stop_seen = cancel.clone();
        let task = in_trace(scope, async move {
            let _claim = claim;
            let lessor = graph.clone();
            let work = Box::pin(lessor.with_lease(run_id, move |keeper| async move {
                let mut io = io;
                io.store = io.store.map(|store| kept_store(store, keeper.clone()));
                graph.finish(&io, &mut run, &stop, busy, keeper).await
            }));
            close_root(span, &stop_seen, work).await
        });
        assert_eq!(queue.dropped(), 0);
        Ok(RunStream::spawn(run_id, queue, cancel, task))
    }

    /// Returns the store of a graph with durable storage, `Storage::sqlite`
    /// or `Storage::custom`, for `what`. Memory storage returns `Config`.
    /// Read only.
    pub(super) fn durable(&self, what: &str) -> Result<Arc<dyn CheckpointStore>, KitError> {
        match self.inner.durable {
            true => Ok(self.inner.store.clone()),
            false => Err(KitError::config(
                &self.inner.owner,
                format!("{what} needs Storage::sqlite(..) or Storage::custom(..) checkpoints"),
            )),
        }
    }
}

struct StreamGraphIo {
    graph: BuiltGraph,
    agent: StreamIo<Arc<dyn AgentIo>>,
    store: Option<Arc<dyn CheckpointStore>>,
}

#[async_trait]
impl GraphIo for StreamGraphIo {
    fn agent(&self) -> &dyn AgentIo {
        &self.agent
    }

    async fn persona(&self, name: &str) -> Result<Persona, AgentError> {
        self.graph.inner.io.persona(name).await
    }

    fn conditions(&self) -> &Conditions {
        self.graph.inner.io.conditions()
    }

    async fn persona_trace(&self, name: &str) -> Option<TraceSpec> {
        self.graph.inner.io.persona_trace(name).await
    }

    fn agent_arc(&self) -> Option<Arc<dyn AgentIo>> {
        self.graph.inner.io.agent_arc()
    }

    fn checkpoints(&self) -> Option<Arc<dyn CheckpointStore>> {
        self.store.clone()
    }

    fn allow_model(&self, node: &str, persona: &Persona, selector: &str) -> Result<(), String> {
        self.graph.inner.io.allow_model(node, persona, selector)
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        self.graph.inner.io.flow(name).await
    }
}
