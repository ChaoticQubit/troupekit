---
title: Troupekit and llm-chain
description: Compare llm-chain at commit 5d26adf with Troupekit 0.4 for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and llm-chain

[llm-chain](https://github.com/sobelio/llm-chain) is a Rust framework for prompt chains and agents with llama.cpp bindings. On 2026-11-28, we reviewed commit [`5d26adf`](https://github.com/sobelio/llm-chain/tree/5d26adf8fecdbc2ea5e4b233620fdf206bd36446) on the main branch. Its manifest lists 0.13.0. We found no Git tag for the 0.13.0 release published on crates.io on 2023-11-15, so we could not confirm that the source matched the published crate.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits at commit `5d26adf`.

### In llm-chain

The one built-in agent is self-ask with search, with one tool and a fixed prompt, so there is no persona to set ([self_ask_with_search.rs](https://github.com/sobelio/llm-chain/blob/5d26adf8fecdbc2ea5e4b233620fdf206bd36446/crates/llm-chain-openai/examples/self_ask_with_search.rs#L1-L32)):

```rust
use llm_chain::{
    agents::self_ask_with_search::{Agent, EarlyStoppingConfig},
    executor,
    tools::tools::BingSearch,
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let executor = executor!().unwrap();
    let bing_api_key = std::env::var("BING_API_KEY").unwrap();
    let search_tool = BingSearch::new(bing_api_key);
    let agent = Agent::new(
        executor,
        search_tool,
        EarlyStoppingConfig {
            max_iterations: Some(10),
            max_time_elapsed_seconds: Some(30.0),
        },
    );
    let (res, intermediate_steps) = agent
        .run("What is the capital of the birthplace of Levy Mwanawasa?")
        .await
        .unwrap();
    println!(
        "Are followup questions needed here: {}",
        agent.build_agent_scratchpad(&intermediate_steps)
    );
    println!(
        "Agent final answer: {}",
        res.return_values.get("output").unwrap()
    );
}
```

`EarlyStoppingConfig` caps iterations and seconds. We found no cap in money or tokens beyond a per-request `MaxTokens`, and no checkpoint or resume.

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | llm-chain at `5d26adf` | Troupekit 0.4 |
|---|---|---|
| Durability | None found | Checkpoint after every step and resume by run id in a new process, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None; iteration and time caps | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | None found | Own tracer, JSONL and an HTML viewer |
| Evals | None found | Evals on the persona, checked on every run |
| Offline and on-device | llama.cpp bindings, the rustformers `llm` backend and Gemma in process ([llama-sys](https://github.com/sobelio/llm-chain/blob/5d26adf8fecdbc2ea5e4b233620fdf206bd36446/crates/llm-chain-llama-sys/Cargo.toml#L3)), all from 2024 or earlier; no Ollama | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Yes, it is a Rust library | Yes, it is a Rust library |

## Where llm-chain is better

llm-chain includes three in-process model crates in one workspace. At the time of our review, the repository had 1,601 stars and its last push was on 2024-10-31.

## Where troupekit is different

It is maintained, and it has durable runs, money caps, tracing and evals, with a current llama.cpp.
