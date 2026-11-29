---
title: The run that started from zero
description: Troupekit is an open-source Rust framework for LLM agents that checkpoint every step to SQLite, pick a local or cloud model per call, and run inside apps.
---

# The run that started from zero

2026-11-29

> This post describes troupekit 0.4.

You start an agent on a long job and go and do something else. It reads the task and asks for a tool. The tool answers, the model reads the answer and asks for the next one. Every turn of that loop is a model call, and every model call is slow and costs money. Somewhere around step twenty the process dies. Maybe a deploy restarted the server. Maybe it crashed. Maybe it was a phone, and the OS decided your app had been in the background long enough.

When you come back, the run is gone. Everything it had worked out lived in the memory of one process, and that process is not there anymore. The only way forward is to start again from step one and pay for the same calls a second time.

It is an ordinary failure, and that is what makes it annoying. On a server you can make it rare. You keep the process alive, you add retries, you schedule deploys around long jobs. On a phone you cannot make it rare at all. The OS decides when your app stops, and it does not ask.

I hit this while building an app with agents in Rust. Its first agent layer was Rig, and Rig was a good place to start. What I needed was agents described as personas, runs that could stop and pick up from the same point, and models that run on the device. I could not find a Rust framework that had all three, so I built one inside the app, in its own workspace with no app code in it, and gave it its own repository once it stood on its own. That framework is Troupekit. It borrows openly: the provider layer follows Rig's design, and other ideas came from AutoAgents, Agno, LangChain and LangGraph.

The idea I kept coming back to is old and a little dull. Databases have done it for decades. Before you start the next step, write down the one you just finished. If the process dies, the next process reads what was written and continues from there.

So in Troupekit every step of a run is a checkpoint. You turn it on with one line:

```rust
Troupe::builder().sqlite(path)
```

From then on the run lives in one SQLite file. A fresh process opens the file, finds the run by its id and picks up after the last step that finished. To be sure it holds, the repository has an example that kills a worker with SIGKILL in the middle of a step and finishes the run in a second process:

```sh
cargo run -p troupekit --example kill_resume
```

It ends by comparing the result with a run that was never interrupted, and prints `same as an uninterrupted run: true`.

There is one honest catch, and it shaped a lot of the design. A step that was running at the moment of the kill has no checkpoint yet, so it runs again. For a model call that costs one call. For a tool that sends an email, it could mean the email goes out twice. The rest of this post is about living with that, about where the model runs, and about what 0.4 changes.

## Living with the step that runs twice

You cannot checkpoint the inside of a model call. The tokens are being generated somewhere you do not control, and until the reply is complete there is nothing whole to save. So the rule is simple to state: every finished step is kept, and the step in flight is tried again.

For most steps that is fine. A model call that runs twice costs you one more call. A search that runs twice returns the same results. The steps that need care are the ones that change the world: sending a message, charging a card, writing to someone else's system.

For those, every tool call carries an idempotency key in its context. The key is the same when a resumed run replays a call and new for every other call. Your tool can store the keys it has acted on and skip the side effect when it sees one again. Troupekit cannot know what your tool does, so this part stays yours, and the key is what makes it possible.

I also wanted the kill test to be harder than killing a process between tools. A second example, `kill_model_call`, runs an agent on a small local GGUF model, kills the process while the model is in the middle of generating text, and resumes the run from a second process. That is what a phone OS does to an app, and it is the case a mobile app actually meets.

## Where the model runs

Durability was version 0.1. The next question was where the model should live.

A hosted model is strong, and it needs the network and costs money per token. A small model on the device is free and private, and it is much weaker. Most apps want both, and the right choice changes from one call to the next. On a train with no signal, the device has to answer. With a good connection and a hard question, the cloud should. When the daily cloud budget is spent, the device should take over again.

So an agent can have both models, plus a route policy that picks one per call. The policy is a small TOML file. It can look at the network state, a daily cap on cloud spend, the battery level and the thermal state of the device, the kind of task, and how much context each model can take. When a target fails, the request falls back to the next one. There is one exception, made on purpose: once part of a streamed answer has reached the user, it never switches. Half an answer from one model followed by half from another is worse than an error.

Some data should never leave the device at all. `.private(true)` makes the route skip every cloud target, even on fallback, and the build step refuses a private agent that would leak text another way, such as a cloud embedder for its documents. Tools are the one thing it cannot police. A web fetch is a network request whatever the model puts in it, so a private agent should get no network tools.

## Into your app

Version 0.4 is about where the agent lives. Until now you needed Rust to use Troupekit. Now there are Swift and Kotlin bindings and a Python package, over the same core, so the same persona TOML file, the same tools and the same checkpoints work from all of them.

From Python, starting a run and resuming it later looks like this:

```python
import troupekit

agent = troupekit.AgentBuilder.from_toml_file("helper.toml").sqlite("runs.db").build()
run_id = agent.start("Plan a three-day trip to Lisbon.")
print(agent.resume(run_id))
```

`helper.toml` is a persona file: a name, a role, a goal, instructions and a model, the same file a Rust or Swift app would load. `start` saves the first checkpoint and gives you the run id. `resume` carries the run to its end from wherever it stopped, in this process or in one started tomorrow.

On the phone side, 0.4 adds an adapter for Apple's Foundation Models, the on-device model behind Apple Intelligence on iOS 26 and newer, and one for LiteRT-LM on Android, which runs a `.litertlm` model file your app supplies. In both cases the tool loop and every checkpoint stay in Troupekit, so an on-device model gets the same durability as a hosted one.

The repository has two demo apps, one for iOS and one for Android. Each is a support agent that answers from a folder of bundled articles and streams its answer. Each saves the run id the moment a run starts. Force-quit the app mid-answer, open it again, and it resumes the same run and shows the answer once. If the OS gives the app a background window, a job resumes an unfinished run for up to 25 seconds and then saves and stops.

## What is not done

Troupekit is before 1.0, and the API will still change between minor versions.

Apple's on-device model has a 4096-token window shared by the instructions, the documents and the answer. That is tight for an agent that reads documents, and the iOS demo keeps the number of articles per question low on that path. Android ships no on-device text embedder, so the Android demo uses a simple word-hash embedder to stay offline.

The Python package and the mobile libraries build from the repository today. They are not on PyPI, the Swift Package Index or Maven yet.

There is no MCP support yet; MCP tools and serving Troupekit as an MCP server are planned for 0.6. Deterministic replay of a run is planned for 0.7. Team, crew and handoff patterns, parallel branches and forking a run are next, in 0.5.

## Who it is for

I built Troupekit for developers who already write agents and GenAI applications in Rust and want personas, durable runs and local models in one place. It is also for people moving to Rust from Python or TypeScript, or curious about it, and for people who build agents in Python or TypeScript today and need the same agent inside an app. And it is for application, backend and mobile developers, including those who reach native code through JNI, who need an agent to live inside their program and survive it being killed.

## Try it

If you have Rust 1.89 or newer and an OpenAI key, the smallest agent is one command from a clone:

```sh
git clone https://github.com/ChaoticQubit/troupekit
cd troupekit
cargo run -p troupekit --example hello
```

Or add it to your own project with `cargo add troupekit`. The guide and concepts are at https://chaoticqubit.github.io/troupekit/, the crate is at https://crates.io/crates/troupekit, and the code is at https://github.com/ChaoticQubit/troupekit, under MIT or Apache-2.0.

If you build something with it, I would like to hear where the API got in your way. And if a run has ever died on you in a way this would not have saved, tell me about that too. Those are the cases I want to work on next.
