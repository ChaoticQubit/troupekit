---
title: Troupekit and Swiftide
description: Swiftide 0.34.0 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and Swiftide

[Swiftide](https://github.com/bosun-ai/swiftide) is a Rust library for streaming indexing pipelines, retrieval, agents and typed task graphs. We compared release [`v0.34.0`](https://github.com/bosun-ai/swiftide/tree/e377c4a2e76fe2559629ae0efdae3c6e0fb4d829), checked on 2026-11-28.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In Swiftide

The README quickstart has one tool ([README](https://github.com/bosun-ai/swiftide/blob/e377c4a2e76fe2559629ae0efdae3c6e0fb4d829/README.md#L118-L162)). It sets no persona; the builder takes one with `.system_prompt(..)`, as the examples show ([tasks.rs](https://github.com/bosun-ai/swiftide/blob/e377c4a2e76fe2559629ae0efdae3c6e0fb4d829/examples/tasks.rs#L147)).

```rust
use anyhow::Result;
use swiftide::{
    agents,
    chat_completion::{ToolOutput, errors::ToolError},
    traits::AgentContext,
};

#[swiftide::tool(
    description = "Looks up a Swiftide concept",
    param(name = "concept", description = "Concept to explain")
)]
async fn explain_concept(
    _context: &dyn AgentContext,
    concept: &str,
) -> Result<ToolOutput, ToolError> {
    let explanation = match concept {
        "tasks" => "Tasks compose typed nodes into explicit workflows.",
        "agents" => "Agents run LLM completions, tools, hooks, and stop conditions.",
        "pipelines" => "Pipelines stream data through indexing and retrieval steps.",
        _ => "Swiftide composes agents, task graphs, tools, and RAG pipelines.",
    };

    Ok(explanation.into())
}

#[tokio::main]
async fn main() -> Result<()> {
    let openai = swiftide::integrations::openai::OpenAI::builder()
        .default_prompt_model("gpt-4o-mini")
        .build()?;

    agents::Agent::builder()
        .llm(&openai)
        .tools([explain_concept()])
        .on_new_message(|_, message| {
            println!("{message}");
            Box::pin(async { Ok(()) })
        })
        .limit(8)
        .build()?
        .query("Explain Swiftide tasks and agents in one paragraph.")
        .await?;

    Ok(())
}
```

To continue an agent in a new process, you store its message history and rebuild the agent from it ([agents_resume.rs](https://github.com/bosun-ai/swiftide/blob/e377c4a2e76fe2559629ae0efdae3c6e0fb4d829/examples/agents_resume.rs#L22-L30)):

```rust
// ANCHOR: history
// Let's store the messages in a database, retrieve them back, and start a new agent
let stored_history = serde_json::to_string(&first_agent.history().await?)?;
let retrieved_history: Vec<_> = serde_json::from_str(&stored_history)?;

let restored_context = DefaultContext::default()
    .with_existing_messages(retrieved_history)
    .await?
    .to_owned();
```

That keeps the conversation, not a run in flight: nothing records a tool call that was running when the process died. Task graphs can pause and resume, but only inside the same process; we found no serialization of task state. There is no spend cap; `.limit(8)` above caps the agent's loops, and usage is reported as metrics ([usage_metrics.rs](https://github.com/bosun-ai/swiftide/blob/e377c4a2e76fe2559629ae0efdae3c6e0fb4d829/examples/usage_metrics.rs#L1-L13)).

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | Swiftide 0.34.0 | Troupekit 0.4 |
|---|---|---|
| Durability | Store and reload the message history yourself; task graphs resume in the same process only | Checkpoint after every step and resume by run id in a new process, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None; a loop limit and usage metrics | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | `tracing` spans and a Langfuse layer ([README](https://github.com/bosun-ai/swiftide/blob/e377c4a2e76fe2559629ae0efdae3c6e0fb4d829/README.md#L313)) | Own tracer, JSONL and an HTML viewer |
| Evals | Exports a Ragas dataset for retrieval; scoring happens in Ragas ([ragas.rs](https://github.com/bosun-ai/swiftide/blob/e377c4a2e76fe2559629ae0efdae3c6e0fb4d829/swiftide-query/src/evaluators/ragas.rs#L1-L4)) | Evals on the persona, checked on every run |
| Offline and on-device | Ollama; fastembed runs embeddings and reranking in process, not a chat model | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Yes, it is a Rust library | Yes, it is a Rust library |

## Where Swiftide is better

Indexing. Its streaming pipelines chunk code with tree-sitter and write to Qdrant, Redis, LanceDB, PgVector, DuckDB and Redb ([README](https://github.com/bosun-ai/swiftide/blob/e377c4a2e76fe2559629ae0efdae3c6e0fb4d829/README.md#L310-L312)), and it ships MCP toolboxes and per-tool approval with `ApprovalRequired` today. Troupekit has no external vector store until 2.0, and pauses for a person at a workflow's human node rather than per tool.

## Where troupekit is different

With `Storage::sqlite` checkpoints, a killed run continues in a new process from its last step without code of yours, and a USD cap you set is checked before every model call. The chat model itself can run on the device.
