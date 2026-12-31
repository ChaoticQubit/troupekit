---
title: Troupekit and anchor-chain
description: anchor-chain 0.4.2 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and anchor-chain

[anchor-chain](https://github.com/emersonmde/anchor-chain) is a statically typed Rust framework for chaining prompts and model calls. We compared release [`v0.4.2`](https://github.com/emersonmde/anchor-chain/tree/17971c70c6379fb17d3d64c64328091e87c61014) from 2024-05-13, checked on 2026-11-28. The repository has had no push since 2024-06-23 and has 6 stars.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In anchor-chain

anchor-chain has no agent loop and no tool calling, so the agent cannot be built. The closest real example is a prompt-and-model chain ([ollama.rs](https://github.com/emersonmde/anchor-chain/blob/17971c70c6379fb17d3d64c64328091e87c61014/examples/ollama.rs#L1-L22)):

```rust
use std::collections::HashMap;

use anchor_chain::models::ollama::Ollama;
use anchor_chain::{ChainBuilder, Prompt};

#[tokio::main]
async fn main() {
    let ollama = Ollama::new_with_defaults("llama3");
    let chain = ChainBuilder::new()
        .link(Prompt::new("{{ input }}"))
        .link(ollama)
        .build();

    let output = chain
        .process(HashMap::from([(
            "input".to_string(),
            "Write a hello world program in Rust".to_string(),
        )]))
        .await
        .expect("Error processing chain");
    println!("{}", output);
}
```

We found no checkpoint, resume or spend cap; `max_tokens` sets generation length only.

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | anchor-chain 0.4.2 | Troupekit 0.4 |
|---|---|---|
| Durability | None found | Checkpoint after every step and resume by run id in a new process, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None found | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | An optional `tracing` feature with spans on chain nodes and model calls ([Cargo.toml](https://github.com/emersonmde/anchor-chain/blob/17971c70c6379fb17d3d64c64328091e87c61014/Cargo.toml#L30)) | Own tracer, JSONL and an HTML viewer |
| Evals | None found | Evals on the persona, checked on every run |
| Offline and on-device | An Ollama client ([ollama.rs](https://github.com/emersonmde/anchor-chain/blob/17971c70c6379fb17d3d64c64328091e87c61014/src/models/ollama.rs#L15)); no in-process model | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Yes, it is a Rust library | Yes, it is a Rust library |

## Where anchor-chain is better

The links between chain steps are checked at compile time, and it ships OpenSearch indexing and retrieval ([opensearch_retriever.rs](https://github.com/emersonmde/anchor-chain/blob/17971c70c6379fb17d3d64c64328091e87c61014/src/vector/opensearch_retriever.rs)). Troupekit has no OpenSearch support.

## Where troupekit is different

It is an agent framework, maintained, with tools, durable runs and money caps. anchor-chain was one of the projects weighed when troupekit started, and its small size and age were part of the reason to build a new one.
