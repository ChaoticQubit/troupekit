---
title: Troupekit and AutoAgents
description: AutoAgents 0.4.0 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and AutoAgents

[AutoAgents](https://github.com/liquidos-ai/AutoAgents) is a Rust multi-agent framework with an actor runtime, local models and Python bindings. We compared release [`v0.4.0`](https://github.com/liquidos-ai/AutoAgents/tree/83e58ded37152028a572d99677882aecf33c27aa) from 2026-07-08, checked on 2026-11-28. Troupekit's middleware ideas came from AutoAgents.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In AutoAgents

From the basic example ([toolkit.rs](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/examples/basic/src/toolkit.rs#L1-L34)):

```rust
use autoagents::core::agent::memory::SlidingWindowMemory;
use autoagents::core::agent::prebuilt::executor::ReActAgent;
use autoagents::core::agent::task::Task;
use autoagents::core::agent::{AgentBuilder, DirectAgent};
use autoagents::core::error::Error;
use autoagents::llm::LLMProvider;
use autoagents_derive::{AgentHooks, agent};
use autoagents_toolkit::tools::search::BraveSearch;
use std::sync::Arc;

#[agent(
    name = "agent",
    description = "You are a helpful agent who can search the internet for information",
    tools = [BraveSearch::new()],
)]
#[derive(Clone, AgentHooks)]
pub struct SearchAgent {}

pub async fn run_agent(llm: Arc<dyn LLMProvider>) -> Result<(), Error> {
    let sliding_window_memory = Box::new(SlidingWindowMemory::new(10));

    let agent_handle = AgentBuilder::<_, DirectAgent>::new(ReActAgent::new(SearchAgent {}))
        .llm(llm)
        .memory(sliding_window_memory)
        .build()
        .await?;

    let result = agent_handle
        .agent
        .run(Task::new("What is the current news related to AI in 2025?"))
        .await?;
    println!("Result: {:?}", result);
    Ok(())
}
```

The other two parts have no counterpart at this release. We found no checkpoint or resume of a run; the memory provider is in-memory ([sliding_window.rs](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/crates/autoagents-core/src/agent/memory/sliding_window.rs#L131)). There is no spend cap; the ReAct executor stops after `max_turns`, 10 by default ([react.rs](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/crates/autoagents-core/src/agent/prebuilt/executor/react.rs#L148-L164)).

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | AutoAgents 0.4.0 | Troupekit 0.4 |
|---|---|---|
| Durability | None found; memory is in-process | Checkpoint after every step and resume by run id in a new process, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None; a turn cap | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | Optional OpenTelemetry crate with tool-call events, and Langfuse ([telemetry.md](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/docs/content/core-concepts/telemetry.md#L1-L9)) | Own tracer, JSONL and an HTML viewer |
| Evals | Runs one prompt through several models and scores them with your function ([evaluator](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/crates/autoagents-llm/src/evaluator/mod.rs#L1-L4)) | Evals on the persona, checked on every run |
| Offline and on-device | llama.cpp and mistral.rs in process, and Ollama ([README](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/README.md#L71-L73)) | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | An Android example app on llama.cpp ([README](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/README.md#L344-L346)); no iOS found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Yes, it is a Rust library | Yes, it is a Rust library |

## Where AutoAgents is better

It ships to Python today: `pip install autoagents-py`, with llama.cpp CPU, CUDA and Metal extras ([README](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/README.md#L141-L144)), and it has MCP tools ([adapter.rs](https://github.com/liquidos-ai/AutoAgents/blob/83e58ded37152028a572d99677882aecf33c27aa/crates/autoagents-toolkit/src/mcp/adapter.rs#L18)) and a published Android example. Troupekit's Python binding shipped in 0.4, built from source with no PyPI package yet, and MCP comes in 0.6.

## Where troupekit is different

With `Storage::sqlite` checkpoints a run survives a kill, and with limits set each model call is checked against a USD cap before it is sent. The check uses an upper estimate: input at one token per byte and the full `max_tokens` of output. Both are built in, alongside graph workflows, which AutoAgents builds as pub/sub actor topologies instead.
