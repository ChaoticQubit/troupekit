---
title: Mastra, the AI SDK and LangGraph.js next to a Rust agent framework
description: The same small agent in Mastra, the Vercel AI SDK, LangChain.js and troupekit, each read at its release, with what it takes to survive a kill and cap spend.
---

# Mastra, the AI SDK and LangGraph.js next to a Rust agent framework

2026-11-29

> This post describes troupekit 0.4.

If you build agents in TypeScript, you probably use one of three things: Mastra, the Vercel AI SDK, or LangChain.js with LangGraph.js. I built troupekit, a Rust framework, for an app of my own. This post puts the three next to it for one small job and says plainly where each is ahead.

The job: an agent with a persona and one tool, a run that is killed and resumed, and a cap on spend. Each project was read at its latest release on 2026-11-28: `@mastra/core` 1.86.0, `ai` 7.0.184, `langchain` 1.6.8 and `@langchain/langgraph` 1.7.5. The code on the comparison pages comes from their own docs at those releases and was checked line by line against the source.

## Mastra: the closest match

Mastra overlaps with troupekit more than anything else in TypeScript. Workflows store snapshots in libSQL by default, the server restarts active runs on boot, and an agent wrapped as a durable agent runs its loop inside a workflow. A restarted run repeats the interrupted step, so its docs ask for idempotent steps. It has a USD cap, `TokenCostControl`, which its docs call "an approximate threshold that fast-running agents may exceed". It has built-in tracing viewed in Studio and built-in scorers for evals.

Where Mastra is ahead: Studio, a local UI for building and testing agents, more than 300 provider pages and five storage back ends.

## The AI SDK: best for web apps

A `ToolLoopAgent` runs in memory, and its docs say plainly that a crash loses all progress. Durability comes from the separate `@ai-sdk/workflow` package on the Workflow DevKit runtime, with each tool marked `'use step'`. There is no spend cap; the docs show a stop condition you write with prices typed in. Tracing is OpenTelemetry through `@ai-sdk/otel`.

Where the AI SDK is ahead: `useChat` and its sibling hooks stream answers into React, Svelte and Vue, and it has more than a hundred provider pages, first-party and community.

## LangChain.js and LangGraph.js: graph control

Agents from `createAgent` run on LangGraph.js. A checkpointer package for SQLite, Postgres, MongoDB or Redis, plus a `thread_id`, lets `invoke(null, config)` pick up unfinished work. The JS docs note that `"sync"` mode can still lose recent checkpoints on a crash. Limits count model calls and tool calls, not money. Tracing and evals go through LangSmith and the `agentevals` package.

Where they are ahead: interrupts, time travel to any checkpoint, five checkpointer back ends and MCP adapters.

## What troupekit does differently

- **Every step is checkpointed before the next one starts.** Each model call and each batch of tool calls is committed to SQLite, and a new process resumes the run by its id. No separate runtime or package.
- **The cap is in money and checked before the call**, on a worst-case estimate, per call, per run and per period, so the call that would cross it is not sent.
- **No Node, no server.** The agent compiles into your program. The model can run in the same process through llama.cpp, and a route policy picks the device or the cloud per call.
- **Apps on phones.** Version 0.4 adds Swift and Kotlin bindings, Apple's on-device model through the Swift package and LiteRT-LM on Android. The demo apps resume a run after the app is killed. Of the three TypeScript projects, only the AI SDK reaches a device, through a community provider for Apple's models on iOS 26.

What troupekit does not have: a TypeScript binding, a web UI toolkit, or MCP, which is planned for 0.6. If your agent lives in a Next.js app, the AI SDK or Mastra is the better fit today.

## Read the pages

https://chaoticqubit.github.io/troupekit/compare/index.html

Each page has both versions of the agent, a side-by-side table and a section on where the other project is better. The marks are as of 2026-11-28; if a release has moved on, open an issue with the link and the page will be corrected.
