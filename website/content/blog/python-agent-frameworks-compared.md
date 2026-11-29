---
title: LangGraph, CrewAI, Agno, PydanticAI and a Rust framework, built the same way
description: LangChain, LangGraph, CrewAI, Agno, AutoGen, PydanticAI and LlamaIndex at their releases, with the same small agent and what each needs to survive a kill.
---

# LangGraph, CrewAI, Agno, PydanticAI and a Rust framework, built the same way

2026-11-29

> This post describes troupekit 0.4.

Most agent code today is Python. I built troupekit in Rust for an app of my own, and I took many of its ideas from Python frameworks: features from Agno, LangChain and LangGraph. So the fair question for a Python developer is simple. What does each of these need to do the same small job, and where does a Rust framework actually change something?

The job: an agent with a persona and one tool, a run that is killed in the middle and resumed, and a cap on what the run may spend. Seven Python frameworks were read at their latest releases on 2026-11-28: LangChain 1.5.2, LangGraph 1.2.24, CrewAI 1.15.45, Agno 3.2.1, AutoGen 0.7.5, PydanticAI 2.77.0 and LlamaIndex 0.14.26. Every code block on the comparison pages comes from the project's own docs or examples at that release and was checked line by line against the source.

## Surviving a kill

This is where the frameworks differ most, and where the details matter.

- **LangGraph**, and LangChain's agents that run on it, checkpoint at super-step boundaries through a separately installed saver package. `graph.invoke(None, config)` with the same `thread_id` picks up the work. The default durability mode is `"async"`, which the docs say carries a small risk of not writing a checkpoint if the process crashes; `durability="sync"` writes before the next step.
- **CrewAI** writes a JSON checkpoint per finished task with `checkpoint=True`. A restore skips completed tasks, and the task that was running starts again unless you choose per-model-call checkpoints.
- **Agno** checkpoints mid-run after each tool batch when you set `checkpoint="tool-batch"`; by default it writes when a run ends. Its cookbook kills a worker with SIGKILL and continues the run.
- **PydanticAI** gets durability from an engine: DBOS in-process with SQLite, or Temporal, Prefect and others with their own servers.
- **AutoGen** and **LlamaIndex agents** save state when you call `save_state()` or snapshot a `Context`, so a process killed mid-run loses everything since the last save. AutoGen is also archived; Microsoft points new users to Agent Framework.

Troupekit writes a checkpoint after every step, each model call and each batch of tool calls, and commits it before the next step starts. That is the default with the SQLite store, not a mode. A new process resumes the run by its id.

## Capping spend

Only two of the seven have a spend cap, and only one in money. **PydanticAI** has `cost_limit` in USD, next to token limits; its docs say limits are checked after a response has arrived and been billed. **AutoGen** stops a team on a token count. LangChain and LangGraph limit model calls, steps or recursion, CrewAI limits iterations, rate and time, Agno limits tool calls, and LlamaIndex counts tokens without stopping on them.

Troupekit checks a worst-case estimate before each model call, in millionths of a dollar, per call, per run and per period, so the call that would cross the cap is not sent.

## Where the Python frameworks are better

Plenty. LangChain has more than a hundred provider pages and a large middleware set. LangGraph has three durability modes, time travel to any checkpoint and production savers for Postgres, MongoDB and Cosmos DB. CrewAI has role-based crews out of the box. Agno has 54 model providers, more than a dozen storage back ends and richer evals. PydanticAI has nine durable engines and tool approval. All seven have MCP tools today; troupekit plans them for 0.6.

## Where a Rust core changes something

The reason to look at troupekit from Python is not speed. It is where the agent can live.

Version 0.4 adds a Python package, built with maturin over the same Rust core that the Swift and Kotlin bindings use. The agent is a persona TOML file, so the file you run from Python is the one an iOS or Android app runs. On Apple devices the Swift package can use Apple's on-device model, and on Android a LiteRT-LM model file, and the demo apps resume a run after the app is killed. The model can also run in the same process through llama.cpp, with a route policy that picks the device or the cloud per call.

Tracing works the same way everywhere: troupekit's own tracer writes JSONL and an HTML viewer, with no account. LangChain, LangGraph and CrewAI trace through hosted platforms.

## Read the pages

Each page has the other framework's code, troupekit's code for the same agent, a side-by-side table and a section on where the other one is better:

https://chaoticqubit.github.io/troupekit/compare/index.html

The marks are as of 2026-11-28. If a release has moved on, open an issue with the link and the page will be corrected.
