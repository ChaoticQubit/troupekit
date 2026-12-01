use super::{input_state, start, BuiltGraph, Graph, GraphReport};
use crate::built::{detached, Cancel, Progress, Queue, RunStream, StreamIo, StreamSettings, MAX_STEPS_PER_WINDOW};
use crate::error::KitError;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use troupekit_agent::{AgentError, AgentIo, EventSink, Persona};
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::CheckpointStore;
use troupekit_graph::{Conditions, Flow, GraphError, GraphIo};
use troupekit_trace::TraceSpec;
use troupekit_graph::{GraphOutcome, GraphRun, GraphStatus};

impl Graph {
    /// Sends every event of the graph and of its agent nodes to `sink`.
    /// Agent nodes run under their own run ids, so order by `seq` only
    /// within one run id. Defaults to a sink that drops events.
    pub fn events(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = Some(sink);
        self
    }

    /// Builds the graph and starts a streamed run on `input`.
    /// Output: the stream once the run id is known, or the first build
    /// or setup error. Keep a `BuiltGraph` to run many times.
    pub async fn stream(
        self,
        input: impl Into<String>,
    ) -> Result<RunStream<GraphReport>, KitError> {
        self.build().await?.stream(input).await
    }
}

impl BuiltGraph {
    /// Starts a graph run on `input`: saves the first checkpoint and
    /// returns the run id, with no node run yet. Continue it with
    /// `resume` or `resume_for`. Needs durable storage.
    pub async fn start(&self, input: impl Into<String>) -> Result<RunId, KitError> {
        let inner = &self.inner;
        let store = self.durable("start")?;
        let state = input_state(&input.into());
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
    /// saving after every step. A node in flight finishes, so leave one
    /// model call of slack. Returns the last node's output as text when
    /// done, whatever the budget; a retry wait that would pass the budget
    /// is `Pending`.
    pub async fn resume_for(&self, run_id: RunId, budget: Duration) -> Result<Progress, KitError> {
        let budget_ms = i64::try_from(budget.as_millis()).unwrap_or(i64::MAX);
        let deadline_ms = self.inner.io.agent.clock().now_ms().saturating_add(budget_ms);
        let run = self.load("resume_for", run_id).await?;
        let store = self.durable("resume_for")?;
        let graph = self.clone();
        detached(run_id, move |stop| async move {
            graph.window(run, store, deadline_ms, &stop).await
        })
        .await
    }

    /// Steps `run` until it ends, the io clock reaches `deadline_ms`,
    /// `MAX_STEPS_PER_WINDOW` steps ran or `cancel` is set after a step,
    /// saving after each step. Input: the restored run, its store, the
    /// deadline and the stop flag. Output: the progress or the error.
    async fn window(
        &self,
        mut run: GraphRun,
        store: Arc<dyn CheckpointStore>,
        deadline_ms: i64,
        cancel: &Cancel,
    ) -> Result<Progress, KitError> {
        let inner = &self.inner;
        let run_id = run.run_id();
        let clock = inner.io.agent.clock();
        let settled = !matches!(
            run.status(),
            GraphStatus::Queued | GraphStatus::Checkpointed
        );
        let mut steps = 0u32;
        while steps < MAX_STEPS_PER_WINDOW && (settled || clock.now_ms() < deadline_ms) {
            if cancel.is_set() {
                return Err(KitError::Cancelled { run_id });
            }
            let before = run.steps();
            let outcome = run.step(&inner.io).await;
            if run.steps() != before {
                assert_eq!(run.steps(), before + 1);
                store
                    .save(run.checkpoint())
                    .await
                    .map_err(|e| KitError::in_run(run_id, e.into()))?;
            }
            steps += 1;
            if cancel.is_set() {
                return Err(KitError::Cancelled { run_id });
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
                    return Err(KitError::failed(run_id, reason, run.host_failed()))
                }
                GraphOutcome::Done(state) => {
                    let Some(output) = inner.lasts.iter().find_map(|l| state.get(l)) else {
                        assert!(inner.flow.is_some(), "a finished chain run wrote its last node");
                        return Err(KitError::Failed {
                            run_id,
                            reason: "the run ended before its last node: an approval was declined".into(),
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
    /// and its agent nodes' events, with the default buffer. Fails at the
    /// call on a bad setup. Needs no durable storage.
    pub async fn stream(
        &self,
        input: impl Into<String>,
    ) -> Result<RunStream<GraphReport>, KitError> {
        self.stream_with(input, StreamSettings::default()).await
    }

    /// Starts a streamed graph run on `input` with `settings`. Events also
    /// reach the graph's own `.events(..)` sink. Fails with `Config` when
    /// the capacity is out of range, else as `stream`.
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
                base: inner.io.agent.clone(),
                queue: queue.clone(),
            },
        };
        let state = input_state(&input.into());
        let mut run = start(&inner.workflow, inner.flow.as_ref(), state, inner.limits.clone(), &io).await?;
        let run_id = run.run_id();
        let store: Arc<dyn CheckpointStore> = match &inner.store {
            Some(store) => store.clone(),
            None => Arc::new(InMemCheckpoints::default()),
        };
        store.save(run.checkpoint()).await?;
        let graph = self.clone();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        let task = async move { graph.finish(&io, &mut run, store.as_ref(), &stop).await };
        assert_eq!(queue.dropped(), 0);
        Ok(RunStream::spawn(run_id, queue, cancel, task))
    }

    /// Loads run `run_id` for `what` from the kept checkpoints, checks
    /// this graph's workflow started it and tightens its limits to the
    /// stricter of the run's and this graph's. Returns the run, or a
    /// config error naming `what` when there are no kept checkpoints.
    pub(super) async fn load(&self, what: &str, run_id: RunId) -> Result<GraphRun, KitError> {
        let inner = &self.inner;
        let store = self.durable(what)?;
        let Some(checkpoint) = store.latest(run_id).await? else {
            return Err(KitError::config(
                &inner.owner,
                format!("no checkpoint for run {run_id}"),
            ));
        };
        let mut run = GraphRun::from_checkpoint(&checkpoint)?;
        if run.workflow() != &inner.workflow {
            return Err(KitError::config(
                &inner.owner,
                format!(
                    "run {run_id} was started by a different workflow; resume it with the graph that started it"
                ),
            ));
        }
        run.tighten(&self.inner.limits);
        assert_eq!(run.run_id(), run_id);
        Ok(run)
    }

    pub(super) fn durable(&self, what: &str) -> Result<Arc<dyn CheckpointStore>, KitError> {
        match &self.inner.store {
            Some(store) => Ok(store.clone()),
            None => Err(KitError::config(
                &self.inner.owner,
                format!("{what} needs Storage::sqlite(..) or Storage::custom(..) checkpoints"),
            )),
        }
    }
}

fn text_of(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

struct StreamGraphIo {
    graph: BuiltGraph,
    agent: StreamIo<Arc<dyn AgentIo>>,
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
        self.graph.inner.io.checkpoints()
    }

    fn allow_model(&self, node: &str, persona: &Persona, selector: &str) -> Result<(), String> {
        self.graph.inner.io.allow_model(node, persona, selector)
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        self.graph.inner.io.flow(name).await
    }
}
