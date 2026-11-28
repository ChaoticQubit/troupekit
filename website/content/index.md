---
title: Introduction
description: What troupekit is, who it is for, what ships in 0.3.1, what comes next, and how it compares with other Rust agent frameworks.
---

# Introduction

Troupekit is a Rust framework for building LLM agents that run inside your own program. You describe an agent in Rust with the `#[agent]` macro, or in a persona TOML file. You give it tools, documents and memory, and run it on a hosted model, on a model on the device, or on whichever of the two a policy picks for each call. The whole stack is one Rust library: there is no Python runtime, no server to deploy and no separate database. Its state lives in memory, or in one SQLite file when you want it to survive a crash.

It is for Rust developers who want an agent as part of an app or a service rather than as a hosted product. A desktop app, a backend worker and a tool on a small Linux board all link the same crate. Phone apps are where the project is heading: version 0.3 builds for iOS and Android, and 0.4 adds the Swift and Kotlin bindings that let an app call it.

## The problem it solves

An agent run is long and fragile. It makes several model calls, each one slow and paid for, and calls tools between them. If the process dies halfway, because a server restarts or a phone OS kills a background app, a naive loop loses everything and pays for the same calls again. Troupekit records each step of a run as a checkpoint. With the SQLite store, a new process can pick up a run by its id and carry on from the last finished step.

The second problem is where the model runs. A hosted model is strong but needs the network and costs money per token. A small local model is free and private but weaker. Troupekit lets one agent use both: a route policy sends each call to the device or the cloud based on the network, a spend budget, and the battery and heat of the device.

## A first agent

Here is the smallest program. We define an agent with a doc comment as its instructions, then run it once:

```rust
use troupekit::prelude::*;

/// Greet the user by name.
#[agent(model = "openai/gpt-6-luna")]
fn greeter() {}

#[tokio::main]
async fn main() -> Result<(), KitError> {
    println!("{}", greeter().run("I am Ada").await?);
    Ok(())
}
```

`#[agent]` turns the empty fn into one that returns a configured `Agent`, named `greeter` after the fn. `run` checks the settings, reads `OPENAI_API_KEY`, makes the model call and returns the answer as a `String`. The [Quick start](quick-start.md) runs this program and then gives the agent a tool.

## What ships in 0.3.1

Version 0.3.1 has the same runtime as 0.3.0; it adds this documentation and the open-source project files. Everything below is in the code today.

| Area | What you get |
|---|---|
| Agents | The `#[agent]` macro, the `Agent` builder and persona TOML files, with tools, typed output, evals and spend limits. See [Agents and personas](concepts/agents-and-personas.md). |
| Tools | Rust fns as tools with `#[tool]`, a guarded web fetch, web search, and HTTP endpoints declared in TOML. See [Tools](concepts/tools.md). |
| Hosted models | Seven vendors in the built-in catalog: Anthropic, OpenAI, Google, OpenRouter, Groq, DeepSeek and Mistral. Any other OpenAI-compatible server works through your own catalog file. See [Models and providers](concepts/models.md). |
| Local models | Ollama and LM Studio as local servers, and GGUF files run in process through llama.cpp with the `llama` feature. See [Local models and routing](concepts/local.md). |
| Routing | A route policy, in Rust or TOML, that picks local or cloud per call and falls back when a target fails. |
| Documents | Search over a folder by keyword (SQLite FTS5), by vector, or both fused. Vector indexes are exact or HNSW, with optional f16 or i8 quantization. See [Knowledge and retrieval](concepts/knowledge.md). |
| Memory | Facts about one user and a summary of one session, kept apart per user. See [Memory and storage](concepts/memory.md). |
| Workflows | The `Graph` builder for a chain of steps, and TOML workflows with agent, tool, human, router, join and end nodes. A workflow run resumes after a crash. See [Workflows and graphs](concepts/workflows.md). |
| Tracing | One call, `.tracing(true)`, records every model call, tool call and graph step as spans in a JSONL file. `troupekit trace` shows them in the terminal or as one HTML page. See [Tracing and budgets](concepts/tracing.md). |
| Storage | Checkpoints, memory, blobs, a job queue and a usage ledger in memory or in one SQLite file, optionally encrypted with SQLCipher. |
| Platforms | CI builds for Linux on x86_64 and aarch64, Windows, macOS, Android and iOS. See [Platform support](reference/platforms.md). |

> [!NOTE]
> Troupekit is not on crates.io yet. [Install](install.md) shows the git dependency line. Laws (`.bend` files) are checked, stored and traced in 0.3, but a run does not prove them yet; that arrives in 0.7.

## What is coming

Version 0.4 brings troupekit into apps. It adds Swift and Kotlin bindings for iOS and Android, Python bindings, and adapters for the on-device models that Apple and Android ship. Version 0.5 is about agents working together: team, crew and handoff patterns in TOML, parallel branches, fan-out over a list, and forking a run from any checkpoint.

The [Roadmap](roadmap.md) lists every planned release.

## How troupekit compares

Rust already has good agent frameworks, and most of them cover more ground than troupekit does today. The table below sums up what each one says about itself in its own README, as of 2026-11-28. A blank cell means the README does not mention it, not that the project lacks it.

| Project | Agents are written in | Its own focus | Local models | Resume a run after a crash | Retrieval |
|---|---|---|---|---|---|
| [Rig](https://github.com/0xPlaygrounds/rig) | Rust | over 20 model providers and a dozen vector stores behind one interface; also ships a terminal coding agent | `rig-candle` | | vector store crates (LanceDB, Qdrant, PostgreSQL and more) |
| [langchain-rust](https://github.com/Abraxas-365/langchain-rust) | Rust | the Rust implementation of LangChain: chains, agents, output parsers | through Ollama | | 12 vector stores, including SQLite and Postgres |
| [Swiftide](https://github.com/bosun-ai/swiftide) | Rust | agents, typed task graphs and streaming RAG pipelines | through Ollama | pause and resume for approval, callbacks or persisted state | Qdrant, Redis, LanceDB, PgVector, DuckDB, Redb |
| [Kalosm](https://github.com/floneum/kalosm) | Rust | a simple interface for local and remote pre-trained models: text, audio, image | Llama, Mistral, Phi, Whisper and more | | semantic search with Bert embeddings |
| [AutoAgents](https://github.com/liquidos-ai/AutoAgents) | Rust | a multi-agent framework with ReAct executors and typed pub/sub between agents | Ollama, mistral.rs, llama.cpp | | a Qdrant vector store crate |
| [Chidori](https://github.com/ThousandBirdsInc/chidori) | TypeScript, on a Rust runtime | every run durable, replayable and resumable by default | through OpenAI-compatible servers such as Ollama or vLLM | yes, by default | |
| Troupekit | Rust, or persona and workflow TOML | durable agents and workflows in one library, local or cloud per call | llama.cpp in process, Ollama, LM Studio | yes, with the SQLite store | keyword, vector and hybrid, built in |

Rig is the largest of these (about 9 300 GitHub stars) and the broadest. If you want many providers and many vector databases, start there. langchain-rust is the natural choice if you already think in LangChain chains. Swiftide is strong on indexing pipelines and typed task graphs. Of the Rust-first libraries here, its pause and resume support is the closest to troupekit's. Kalosm is about running models locally, across text, audio and images. AutoAgents puts its weight on multi-agent orchestration and sandboxed WASM tools, and has an Android example app. Chidori makes durability the default, but you write the agents in TypeScript.

Troupekit makes a different set of trade-offs. Durability is part of its design: every run is a checkpointed state machine, and with the SQLite store it resumes by run id in a new process. TOML workflows that pause for a human resume the same way.

You can also describe agents declaratively. A persona TOML file is a whole agent and a workflow TOML file is a whole graph, and both refuse unknown keys, which makes a typo fail at load instead of at run time. AutoAgents also runs YAML workflows, through its separate CLI.

Everything stays in one process. Retrieval, memory, the job queue and the usage ledger live in one SQLite file, and the price of that is that troupekit does not connect to external vector databases. The route policy, spend limits and usage ledger belong to the core rather than to a wrapper, which is what lets one agent move between a local and a hosted model call by call.

Troupekit is also younger and narrower. It has fewer providers and no MCP support yet (planned for 0.6). It is not published on crates.io, and the mobile bindings arrive only in 0.4.

## The crates

Version 0.3 is a workspace of fifteen crates. You normally depend on `troupekit` only; it re-exports the engines as modules.

| Crate | What it does |
|---|---|
| `troupekit` | Entry crate: one builder that wires the stores, the runner and the engines. |
| `troupekit-kit` | Ergonomic API: one builder or one macro per agent, tool and graph. |
| `troupekit-macros` | The `#[tool]` and `#[agent]` attribute macros. |
| `troupekit-core` | Core types and storage traits. |
| `troupekit-agent` | Persona TOML agents: loader, checkpointable run state machine, typed output, evals and budgets. |
| `troupekit-graph` | Durable TOML workflows of agent, tool, human, router, join and end nodes. |
| `troupekit-host` | A leased job queue, an event log and a runner with worker and serverless step modes. |
| `troupekit-providers` | Model providers: wire protocols, catalog, transports and middleware. |
| `troupekit-tools` | Tool trait, registry, guarded web fetch, web search and declarative HTTP tools. |
| `troupekit-context` | Memory scopes, chunking, embeddings and hybrid retrieval. |
| `troupekit-index` | Vector indexes: exact brute force and HNSW, with f16 and i8 quantization. |
| `troupekit-store-sqlite` | Checkpoints, memory logs, blobs, a job queue and a usage ledger in one SQLite file. |
| `troupekit-local` | On-device models: the `LocalModel` trait, model catalog and llama.cpp. |
| `troupekit-trace` | Zero-dependency trace spans, sinks and viewers. |
| `troupekit-cli` | Command line: ingest a folder into a searchable index, and view traces. |

## License

Licensed under either of MIT or Apache-2.0, at your option.
