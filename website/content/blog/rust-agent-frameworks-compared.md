---
title: Ten Rust agent frameworks, one small agent, read at their releases
description: Rig, ADK-Rust, Swiftide, Kalosm, AutoAgents and five more, each read at its latest release, with the same agent built in each and an honest line on who wins.
---

# Ten Rust agent frameworks, one small agent, read at their releases

2026-11-29

> This post describes troupekit 0.4.

I was building an app with agents in it, in Rust. I wanted a framework that was simple and still complete: agents described as personas, runs that could stop and pick up again from the same point, and local models. Rig and langchain-rust were there, and they were my starting point, but neither let me pause a run and continue it from where it stopped. So I built troupekit inside that app, and later moved it to its own repository.

That started on 2026-11-20. Rust's agent ecosystem moves fast, so this comparison goes back and reads every framework I could find at its latest release, to show where troupekit stands today and where it does not. The full comparison is on the docs site, with one page per framework. This post is the short version.

## How the comparison works

Each framework was read at the commit of its latest release tag on 2026-11-28. Where a project has no tag, its page names the commit that was read. Every claim on the pages links the other project's docs or source at that commit, and every code block on them was checked line by line against that source.

The test agent is small on purpose: a persona, one tool, a run that is killed and resumed, and a spend cap. Where a framework cannot express a part, its page says so and shows its closest real example instead.

The ten: Rig, ADK-Rust, Swiftide, Kalosm, AutoAgents, langchain-rust, llm-chain, anchor-chain, and two that came up in searches for Rust agent frameworks, yoagent and swarms-rs.

## The short answer

**Rig** is the most-starred of them and the broadest. It puts over 20 model providers and a dozen vector stores behind one interface, has MCP tools, record and replay, and builds for browser WASM. Its library gives you a serializable run that you store yourself and resume with `Agent::resume`. Its spend cap lives in the `rig` coding agent, not the library.

**ADK-Rust** has the widest scope: graph agents with SQLite checkpoints, a team budget in tokens and millionths of a dollar, OpenTelemetry, an eval framework and mistral.rs in process. Durable resume is for graph agents, and a crash during a super-step runs every node of that step again.

**Swiftide** is the one to pick for indexing: streaming pipelines, tree-sitter chunking and six vector stores. To continue an agent in a new process you store its message history and rebuild it.

**Kalosm** runs local models well beyond text, Whisper and image models among them, on Candle. It has no tool calling at its 0.4.0 release, so it is not an agent framework yet.

**AutoAgents** ships to Python today, with llama.cpp extras, and has an Android example. Troupekit's middleware ideas came from it.

**langchain-rust** has ready examples for a dozen vector stores. A token-usage hook is on its main branch but not in a release yet.

**yoagent** has a USD budget, MCP and wasm32 for Cloudflare Workers. **swarms-rs** has DAG workflows of agents and MCP. **llm-chain** and **anchor-chain** have not been pushed to since 2024.

## Where troupekit stands

Most of these frameworks cover more ground than troupekit. MCP is the clearest gap: almost every framework here has MCP tools, and troupekit plans them for 0.6. Rig, ADK-Rust and langchain-rust all have more providers and stores.

What troupekit does that none of the ten combine:

- **The framework writes the checkpoint, after every step.** Each model call and each batch of tool calls is committed to SQLite before the next step starts, so a killed run continues in a new process by its run id, with no code of yours. A replayed tool call gets the same idempotency key.
- **The money cap is checked before the call.** Limits are in millionths of a dollar, per call, per run and per period. The check uses a worst-case estimate of the request, so the call that would cross a cap is not sent. yoagent's budget, the closest, stops after the request that crosses it.
- **A route policy picks the device or the cloud per call**, with llama.cpp running in the same process.
- **One core for apps.** Version 0.4 adds Swift and Kotlin bindings, a Python package, Apple's on-device model through the Swift package and LiteRT-LM on Android. The iOS and Android demo apps resume a run after the app is killed.

It also has a short list of things it is careful not to oversell. A small set of Bend proofs runs in CI, checking hand-written models of the run loop and the route policy, not the Rust code itself. Laws you attach to an agent are stored and validated, not enforced: in 0.4 the bindings refuse them with an `Unsupported` error rather than accept them silently.

## Read the pages

Each page has the other framework's own code, troupekit's code for the same agent, a side-by-side table and a section called "Where X is better". Start with the overview and its matrix:

https://chaoticqubit.github.io/troupekit/compare/index.html

If a mark is wrong, or a release has moved on since 2026-11-28, open an issue with the link and the page will be corrected.
