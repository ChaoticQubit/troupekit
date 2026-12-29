---
title: Troupekit and langchain-rust
description: langchain-rust 8.0.0 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and langchain-rust

[langchain-rust](https://github.com/Abraxas-365/langchain-rust) brings LangChain's chains, agents, memory and vector stores to Rust. We compared release [`v8.0.0`](https://github.com/Abraxas-365/langchain-rust/tree/5fc3f5aca4380da48829f95d6e2fd0217b1f2013) from 2026-11-03, checked on 2026-11-28.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In langchain-rust

The agent example has one tool ([agent.rs](https://github.com/Abraxas-365/langchain-rust/blob/5fc3f5aca4380da48829f95d6e2fd0217b1f2013/examples/agent.rs#L1-L35)). A persona goes in the builder's `prefix` ([builder.rs](https://github.com/Abraxas-365/langchain-rust/blob/5fc3f5aca4380da48829f95d6e2fd0217b1f2013/src/agent/chat/builder.rs#L38)), which no example sets.

```rust
use std::sync::Arc;

use langchain_rust::{
    agent::{AgentExecutor, ConversationalAgentBuilder},
    chain::{options::ChainCallOptions, Chain},
    llm::openai::{OpenAI, OpenAIModel},
    memory::SimpleMemory,
    prompt_args,
    tools::CommandExecutor,
};

#[tokio::main]
async fn main() {
    let llm = OpenAI::default().with_model(OpenAIModel::Gpt4Turbo);
    let memory = SimpleMemory::new();
    let command_executor = CommandExecutor::default();
    let agent = ConversationalAgentBuilder::new()
        .tools(&[Arc::new(command_executor)])
        .options(ChainCallOptions::new().with_max_tokens(1000))
        .build(llm)
        .unwrap();

    let executor = AgentExecutor::from_agent(agent).with_memory(memory.into());

    let input_variables = prompt_args! {
        "input" => "What is the name of the current dir",
    };

    match executor.invoke(input_variables).await {
        Ok(result) => {
            println!("Result: {:?}", result);
        }
        Err(e) => panic!("Error invoking LLMChain: {:?}", e),
    }
}
```

Chat history can live in SQLite or Postgres ([sql_history.rs](https://github.com/Abraxas-365/langchain-rust/blob/5fc3f5aca4380da48829f95d6e2fd0217b1f2013/src/memory/sql_history.rs#L51)), but a run is not checkpointed, so a killed run starts over. At this release nothing stops a run on cost: token usage is summed into the output ([executor.rs](https://github.com/Abraxas-365/langchain-rust/blob/5fc3f5aca4380da48829f95d6e2fd0217b1f2013/src/agent/executor.rs#L335-L336)) and the executor caps iterations at 10 by default. A token-usage hook, `with_usage_limit`, is on the main branch ([executor.rs](https://github.com/Abraxas-365/langchain-rust/blob/a61005c0dc370252d460f6828dd13d0b972a58eb/src/agent/executor.rs#L207)) and not yet released.

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | langchain-rust 8.0.0 | Troupekit 0.4 |
|---|---|---|
| Durability | Chat history in SQLite or Postgres; no run checkpoints | Checkpoint after every step and resume by run id in a new process, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None released; an iteration cap. A token hook is on main | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | `tracing` spans for model and tool calls ([observability.rs](https://github.com/Abraxas-365/langchain-rust/blob/5fc3f5aca4380da48829f95d6e2fd0217b1f2013/src/observability.rs#L28-L30)) | Own tracer, JSONL and an HTML viewer |
| Evals | None found | Evals on the persona, checked on every run |
| Offline and on-device | Ollama ([Cargo.toml](https://github.com/Abraxas-365/langchain-rust/blob/5fc3f5aca4380da48829f95d6e2fd0217b1f2013/Cargo.toml#L119)); no in-process chat model | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Yes, it is a Rust library | Yes, it is a Rust library |

## Where langchain-rust is better

Ready-made integrations. Its examples cover Qdrant, pgvector, Milvus, Pinecone, Chroma, Weaviate, OpenSearch, SurrealDB, Redis, MongoDB, MariaDB and sqlite-vec ([examples](https://github.com/Abraxas-365/langchain-rust/tree/5fc3f5aca4380da48829f95d6e2fd0217b1f2013/examples)), with many providers and document loaders. Troupekit keeps its index in SQLite and adds server vector stores in 2.0.

## Where troupekit is different

With `Storage::sqlite` checkpoints a killed run continues from its last step, a cap in money you set is checked before each call, and the model can run in the same process. Graph workflows are built in, where langchain-rust has sequential and router chains.
