---
title: Compare
description: A source comparison of 20 agent frameworks with a runnable Troupekit recovery example.
---

# Compare

These pages compare ten Rust, seven Python and three TypeScript frameworks. They use published examples and source code. We did not run a common benchmark.

## How we compared

- **One release each.** Every project was read at its latest release, pinned to the commit of its tag, and every claim links its docs or source at that commit. Where a project has no tag for its release, the page names the commit we read instead.
- **Checked on 2026-11-28.** Projects move fast. A feature marked missing may have landed after that date, and the main branch may already have it; the pages say so where we saw it.
- **Questions.** How does each framework define an agent, call tools, recover after interruption and limit spending? Each page shows what the cited release supports.
- **Only what we can cite.** A mark of ✗ means we searched the project's docs and source at that release and did not find it, not that it is impossible to build on top.

## Run the Troupekit example

From a Troupekit 0.5 checkout, run this command without an API key.

```sh
cargo run --locked -p troupekit --example kill_resume
```

The [recovery example](../guides/kill-resume.md) runs three tools under a simulated spending cap. It kills the first worker inside the second tool, resumes from SQLite and checks the state, steps and reported spend against an uninterrupted run. Expect three of four simulated USD micros. The interrupted tool runs again. An external service must deduplicate any side effects.

## The matrix

✓ means the framework or one of its own first-party packages has it. ✗ means it does not, or only through code you write or a third-party package. "Resume a killed run" is ✓ when the framework saves the run's own state during the run, or lets you save it between its steps, and continues it in a new process; saving only the message history, or state that survives a restart but not a crash mid-run, is ✗. "Pause for a human" counts any durable or in-process pause: troupekit's is a human node in a workflow, where several others approve each tool call. A version after ✗ means troupekit plans it for that release. Each page explains its marks, including the conditions behind a ✓, such as a separate package or a setting you must turn on.

### Rust

| Framework | Resume a killed run | Spend cap in USD or tokens | Tracing with no hosted service | Evals built in | Local model in process | iOS or Android | No language runtime needed | MCP tools | Pause for a human | Graph workflows |
|---|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|
| **Troupekit 0.4** | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗ 0.6</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [Rig 0.47.1](rig.md) | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> |
| [ADK-Rust 2.3.0](adk-rust.md) | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [Swiftide 0.34.0](swiftide.md) | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [Kalosm 0.4.0](kalosm.md) | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> |
| [AutoAgents 0.4.0](autoagents.md) | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> |
| [langchain-rust 8.0.0](langchain-rust.md) | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> |
| [llm-chain 0.13.0](llm-chain.md) | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> |
| [anchor-chain 0.4.2](anchor-chain.md) | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> |
| [yoagent 0.27.9](yoagent.md) | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> |
| [swarms-rs 0.3.0](swarms-rs.md) | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> |

### Python

| Framework | Resume a killed run | Spend cap in USD or tokens | Tracing with no hosted service | Evals built in | Local model in process | iOS or Android | No language runtime needed | MCP tools | Pause for a human | Graph workflows |
|---|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|
| **Troupekit 0.4** | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗ 0.6</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [LangChain 1.5.2](langchain.md) | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [LangGraph 1.2.24](langgraph.md) | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [CrewAI 1.15.45](crewai.md) | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [Agno 3.2.1](agno.md) | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [AutoGen 0.7.5](autogen.md) | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [PydanticAI 2.77.0](pydantic-ai.md) | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [LlamaIndex 0.14.26](llamaindex.md) | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |

### TypeScript

| Framework | Resume a killed run | Spend cap in USD or tokens | Tracing with no hosted service | Evals built in | Local model in process | iOS or Android | No language runtime needed | MCP tools | Pause for a human | Graph workflows |
|---|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|
| **Troupekit 0.4** | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗ 0.6</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [Mastra 1.86.0](mastra.md) | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |
| [AI SDK 7.0.184](ai-sdk.md) | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="no">✗</span> |
| [LangChain.js 1.6.8](langchain-js.md) | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="no">✗</span> | <span class="no">✗</span> | <span class="yes">✓</span> | <span class="yes">✓</span> | <span class="yes">✓</span> |

"No language runtime needed" means the agent compiles into your program; the Python and TypeScript frameworks need Python or Node installed. "iOS or Android" means the agent loop itself runs on the device: troupekit's core builds for both in CI, and AutoAgents has an Android example on llama.cpp. The AI SDK's Expo quickstart is ✗ because its model call runs in a server route.

## What the matrix does not show

The marks are coarse on purpose, so read the page before you choose. Three differences matter most:

- **When the cap is checked.** Troupekit checks an estimate before each model call, so a call the estimate says would cross the cap is not sent. The estimate counts the full `max_tokens` of output, and input at one token per byte of the request's JSON, which is not below the real count; only the results a hosted search adds are left out. A shared period cap on the SQLite ledger holds across processes while each call's hold is live: the hold is kept in the file until the call's cost is recorded or `SqliteStoreBuilder::hold_ms` passes, one hour by default, so a call that runs longer can lose its room to another process. On the default in-memory ledger the cap holds inside one process. Mastra calls its cap approximate, PydanticAI checks after a response has been billed, and yoagent checks the spend so far before each request, so the request that crosses its limit still completes. See [Spend limits](../why/spend-limits.md).
- **What a resume repeats.** Troupekit writes a checkpoint after every step, before the next one starts. LangGraph and ADK-Rust repeat the interrupted super-step, CrewAI the interrupted task by default, and Agno checkpoints mid-run only when you opt in. See [Durable runs](../why/durable-runs.md).
- **Where others lead.** Almost every framework here has MCP tools today, and most have more providers, stores and integrations than troupekit. The pages name these plainly.

The [home page](../index.md#how-troupekit-compares) has a longer feature matrix for the Rust frameworks, including Chidori.

## The pages

Rust: [Rig](rig.md), [ADK-Rust](adk-rust.md), [Swiftide](swiftide.md), [Kalosm](kalosm.md), [AutoAgents](autoagents.md), [langchain-rust](langchain-rust.md), [llm-chain](llm-chain.md), [anchor-chain](anchor-chain.md), [yoagent](yoagent.md), [swarms-rs](swarms-rs.md).

Python: [LangChain](langchain.md), [LangGraph](langgraph.md), [CrewAI](crewai.md), [Agno](agno.md), [AutoGen](autogen.md), [PydanticAI](pydantic-ai.md), [LlamaIndex](llamaindex.md).

TypeScript: [Mastra](mastra.md), [AI SDK](ai-sdk.md), [LangChain.js and LangGraph.js](langchain-js.md).
