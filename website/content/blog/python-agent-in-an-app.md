---
title: Your agent works in Python. Now it has to ship inside an app.
description: Keep writing agents from Python and ship the same persona file in iOS and Android apps, with checkpoints that resume a run after the app is killed.
---

# Your agent works in Python. Now it has to ship inside an app.

2026-11-29

> This post describes troupekit 0.4.

There is a point many agent projects reach. You have built the thing in Python. It has instructions, a few tools, a folder of documents to search, and it answers well. Then someone asks for it inside the mobile app, or inside a desktop app, or on a machine that should not run a Python server at all.

That is usually where the rewrite starts. The agent gets described again in Swift for iOS and in Kotlin for Android, the prompts drift apart, and the tool behaviour stops matching. Six months later you have three agents that were meant to be one.

Troupekit takes a different route to the same goal. I built it for an app of my own, written in Rust, and took many of its ideas from Python frameworks: features from Agno, LangChain and LangGraph. This post is for people who build agents in Python or TypeScript today, and for anyone curious about moving to Rust. The agent lives in one place, a persona TOML file, and one Rust core runs it everywhere: from Rust, from Python, from Swift and from Kotlin. Version 0.4 is the release that opened the last three.

## The agent as a file

A persona file is a whole agent in TOML. A small one looks like this:

```toml
name = "helper"
display_name = "Helper"
role = "Plans short trips."
goal = "A day-by-day plan in a few lines."
instructions = "Ask nothing back. Give one line per day."
model = "anthropic/claude-haiku-5-5"
max_turns = 4
```

From Python you load it, point it at a SQLite file and run it:

```python
import troupekit

agent = troupekit.AgentBuilder.from_toml_file("helper.toml").sqlite("runs.db").build()
print(agent.run("Plan a three-day trip to Lisbon."))
```

Calls block with the GIL released, so other Python threads keep running. `agent.stream(...)` yields the answer as it arrives, and `troupekit.aio` has async forms of the same calls.

The iOS and Android demo apps do the same with a bigger persona, `support.toml`, which adds tools to search a folder of support articles and to remember facts about the customer. They load it through the Swift and Kotlin bindings and add the articles and memory on the builder.

## Why the core is Rust

The app I built it for was already in Rust, and a Rust core turns out to suit the places agents now need to go. Inside a phone app, a desktop app or a small board, a Python runtime is a heavy thing to bring along. A Rust library compiles into all of those, and CI builds Troupekit for Linux on x86_64 and aarch64, Windows, macOS, Android and iOS.

The other reason is the thing Troupekit was first built for. An agent run is a loop of slow model calls, and when the process dies halfway, a plain loop starts over and pays again. Troupekit writes each finished step as a checkpoint into the SQLite file, so a new process carries on from the last finished step. From Python that looks like this:

```python
run_id = agent.start("Plan a three-day trip to Lisbon.")
print(agent.resume(run_id))
```

`start` saves the first checkpoint and returns the run id. `resume` carries the run to its end from wherever it stopped, today or after a restart. That is the same pattern the phone apps use when the OS kills them mid-answer.

## Python tools still work

Your own tools can stay in Python. A tool is any object with a name, a description, a JSON Schema for its arguments and a `call` method, and the builder takes it with `.tool(obj)`. The model sees it like any other tool, and the registry checks the arguments against the schema before your method runs.

## What to expect

The Python package needs Python 3.11 or newer. It builds from the repository with maturin and is not on PyPI yet. The API is before 1.0 and will still change. A step that was running when a process died runs again on resume, so a tool that sends or charges something should use the idempotency key each call carries. There is no MCP support until 0.6.

If you already have an agent in Python, the quickest test is to write its persona file and load it from Python. The persona keys are listed at https://chaoticqubit.github.io/troupekit/reference/configuration.html and the code is at https://github.com/ChaoticQubit/troupekit.

I would like to hear from anyone who tries to move a real Python agent across, especially about the first thing that did not fit.
