---
name: troupekit
description: "Build LLM agents in Rust with the troupekit crate. Covers adding the crate, writing an agent with the #[agent] macro, the Agent builder or a persona TOML file, giving it #[tool] functions, chaining steps in a Graph, checkpointing runs to SQLite and resuming them after a crash, capping spend per model call and per run, and choosing hosted, Ollama or on-device GGUF models. Use when a Rust project depends on troupekit or the user asks for a Rust agent, tool-calling loop or durable agent workflow."
---

# Build agents with troupekit

Troupekit is a Rust library: agents run inside your own program. This skill matches troupekit {{troupekit_version}}. Guide: https://troupekit.org/. API: https://docs.rs/troupekit.

For a short project guide with a keyless example, see [AGENTS.md](https://troupekit.org/AGENTS.md). Merge the sections you need into existing instructions.

## Add the crate

```sh
cargo add troupekit
cargo add tokio --features rt-multi-thread,macros
```

Default features: `kit` (macros, `Agent`, `Graph`), `sqlite` (durable checkpoints), `reqwest` (hosted models over HTTP). Add `--features llama` only for on-device GGUF models, `--features knowledge` only for document search and memory.

Start every file with `use troupekit::prelude::*;`. It brings `agent`, `tool`, `Agent`, `BuiltAgent`, `BuiltGraph`, `Graph`, `KitError`, `RunOutcome` and `Storage`.

## An agent with #[agent]

The doc comment is the instructions. The fn name, with `_` read as `-`, is the agent name. The fn returns a configured `Agent`.

```rust
use troupekit::prelude::*;

/// Explain the user's topic to a new programmer in three short sentences.
#[agent(model = "anthropic/claude-haiku-5-5", max_turns = 2)]
fn explainer() {}

#[tokio::main]
async fn main() -> Result<(), KitError> {
    let answer = explainer().run("What is a checkpoint?").await?;
    println!("{answer}");
    Ok(())
}
```

Rules:

- `name`, `model` and `instructions` are required. A name is 1 to 64 of `[a-z0-9-]`, not starting with `-`.
- Setters never fail. `build()` checks name, model, key, tools and storage and returns the first problem before any model call.
- `run(input)` returns the answer as a `String`. `run_with(input)` returns a `RunOutcome`: `text()`, `output()`, `usage()`, `model_calls()`, `run_id()`.
- To run an agent many times, call `build().await?` once and keep the `BuiltAgent`.
- Defaults: `max_turns` 8 (2 to 50), `max_tokens` 4096 per call, `retries` 3, no spend limit, checkpoints in memory.

## Tools, the builder and spend limits

`#[tool]` turns a fn into a tool. Its doc comment is the description the model reads; its arguments become a JSON Schema, so a call with the wrong shape is refused before your code runs. An `Err` does not end the run: the model gets the error text as the tool output.

```rust
use troupekit::agent::Limits;
use troupekit::prelude::*;

/// Looks up the status of one order. Order numbers look like A-1001.
#[tool]
fn order_status(order: String) -> Result<String, String> {
    match order.trim() {
        "A-1001" => Ok("shipped on 2026-11-20".to_string()),
        other => Err(format!("no order {other}; the number is on the confirmation email")),
    }
}

#[tokio::main]
async fn main() -> Result<(), KitError> {
    let agent = Agent::new("shop-helper")
        .model("anthropic/claude-haiku-5-5")
        .instructions("Answer order questions. Use order_status for every order.")
        .tool(order_status)
        .max_turns(4)
        .max_tokens(512)
        .limits(Limits {
            call: Some(2_000),
            run: Some(20_000),
            ..Limits::default()
        })
        .build()
        .await?;
    match agent.run_with("Where is order A-1001?").await {
        Ok(outcome) => println!(
            "{} ({} millionths of a dollar)",
            outcome.text(),
            outcome.usage().cost_usd_micros
        ),
        Err(KitError::Paused { run_id, reason }) => println!("run {run_id} paused: {reason:?}"),
        Err(other) => return Err(other),
    }
    Ok(())
}
```

The macro takes the same keys as the builder: `tools = [order_status]`, `max_tokens = 512`, `limits = Limits { .. }`.

Spend limits:

- All money is whole millionths of a US dollar (`u64`). `call` caps one model call, `run` caps the whole run. `None` means no limit.
- Before every model call the run estimates the call's cost at the catalog price: the request's input, counted as one token per byte of its JSON plus a fixed allowance, and `max_tokens` of output. The estimate leaves out the search results a hosted web search adds to the input. If the call could cross a limit, it is not made and the run returns `KitError::Paused { run_id, reason }`.
- Set `max_tokens` to what the answer needs. A large `max_tokens` makes a tight `call` limit pause every run.
- `Limits` also has `scope` and `user` layers that count spend across runs. Read https://troupekit.org/course/shared-budgets.html before you rely on them.

## A persona TOML file

A persona file is a whole agent as data. Unknown keys fail at load.

```toml
name = "shop-helper"
display_name = "Shop helper"
role = "Answers order questions for a small online shop."
goal = "A short, correct answer about the customer's order."
instructions = "Use order_status for every order question."
model = "anthropic/claude-haiku-5-5"
tools = ["order_status"]
max_turns = 4
max_tokens = 512
budget = { call_usd = 0.002, run_usd = 0.02 }
```

```rust
use troupekit::prelude::*;

/// Looks up the status of one order. Order numbers look like A-1001.
#[tool]
fn order_status(order: String) -> Result<String, String> {
    Ok(format!("{order}: shipped"))
}

#[tokio::main]
async fn main() -> Result<(), KitError> {
    let agent = Agent::from_toml_file("agents/shop-helper.toml")
        .tool(order_status)
        .build()
        .await?;
    println!("{}", agent.run("Where is order A-1001?").await?);
    Ok(())
}
```

- Required keys: `name`, `display_name`, `role`, `goal`, `model`, and `instructions` or `instructions_file`.
- `budget` is in dollars, not millionths. If the builder also sets `.limits(..)`, each of `call` and `run` takes the stricter value.
- Every tool the file names must be added in code with `.tool(..)`; the tool name is the fn name.
- `Agent::from_toml(text)` takes the TOML as a string.

## A graph with checkpoints and resume

`Graph` chains nodes. `.step(id, tool_fn)` runs a `#[tool]` fn, `.agent(id, agent)` runs an agent. A fn argument is the wiring: `input` reads the run's input, any other argument reads the output of the node with that id. An agent node reads the output of the node before it. An argument cannot share a name with a `#[tool]` fn, so a node that a later fn reads needs an id that differs from every `#[tool]` fn name.

`Storage::sqlite(path)` makes the run durable. `start(input)` saves the first checkpoint and returns the run id before any node runs. `resume(run_id)` runs it to the end and, after a crash, continues from the last finished step.

```rust
use std::error::Error;
use std::path::Path;
use troupekit::core::ids::RunId;
use troupekit::prelude::*;

/// Collapses runs of spaces in the customer's message.
#[tool]
fn clean(input: String) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn triage(db: &Path) -> Result<BuiltGraph, KitError> {
    let writer = Agent::new("reply")
        .model("anthropic/claude-haiku-5-5")
        .instructions("Write a friendly two-sentence reply to the customer's message.")
        .max_turns(2);
    Graph::new("triage")
        .step("cleaned", clean)
        .agent("reply", writer)
        .checkpoints(Storage::sqlite(db))
        .build()
        .await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let graph = triage(Path::new("runs.db")).await?;
    let run_id: RunId = match std::fs::read_to_string("run-id") {
        Ok(saved) => saved.trim().parse()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let id = graph.start("  my parcel   is late  ").await?;
            std::fs::write("run-id", id.to_string())?;
            id
        }
        Err(e) => return Err(e.into()),
    };
    let output = graph.resume(run_id).await?;
    println!("{}", output.as_str().unwrap_or_default());
    Ok(())
}
```

- Resume needs the same graph on the same file; a graph with different steps is refused.
- An interrupted tool can run again. Accept `ctx: troupekit::ToolContext` and deduplicate the effect using `ctx.idempotency_key` at the destination. If a required key is missing or a payment is uncertain, reconcile the effect before retrying.
- Only one process may resume a run at a time.
- A single agent works the same way: `.checkpoints(Storage::sqlite(path))`, then `BuiltAgent::start(input)` and `resume(run_id)`.
- A built graph keeps its in-memory runs until you drop it. Use durable storage for `start` and recovery across processes. Only start a new run when you know no saved run exists.

## Hosted, Ollama and on-device models

- A model is a `vendor/model` selector from the built-in catalog: vendors `anthropic`, `openai`, `google`, `openrouter`, `groq`, `deepseek`, `mistral`, `ollama`, `lmstudio`.
- The key is read at `build` from `<VENDOR>_API_KEY`, for example `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`. `.api_key(secret)` or `.api_key_env(name)` override it.
- `ollama` and `lmstudio` are servers on your machine: no key, any model id they have pulled, priced at zero, for example `ollama/qwen3:8b`.
- On-device GGUF needs `--features llama`. `.local(choice)` takes a local catalog id, a `PathBuf` to a `.gguf` file, or a loaded model. With `.local(..)` and no `.model(..)` the agent is local only. `.private(true)` keeps every request on the device and `build` refuses cloud parts.

```rust
use troupekit::prelude::*;

#[tokio::main]
async fn main() -> Result<(), KitError> {
    let hosted = Agent::new("hosted")
        .model("openai/gpt-6-luna")
        .instructions("Answer in one sentence.");
    let ollama = Agent::new("ollama")
        .model("ollama/qwen3:8b")
        .instructions("Answer in one sentence.");
    let on_device = Agent::new("pocket")
        .instructions("Answer in one sentence.")
        .local("smollm2-135m-instruct-q2k")
        .download(true)
        .private(true)
        .max_tokens(256);
    for agent in [hosted, ollama, on_device] {
        println!("{}", agent.run("What is a GGUF file?").await?);
    }
    Ok(())
}
```

`smollm2-135m-instruct-q2k` is the one local catalog row: a 135M model for phones, weak but free and offline. `.download(true)` lets `build` fetch it once into `$TROUPEKIT_MODEL_DIR` or `$HOME/.cache/troupekit/models`; without it a missing model fails `build`.

## Check your work

- `cargo check` catches macro and builder misuse; `build().await` catches config errors with no model call.
- To test without a key or network, serve the selector from your own model with `.model_client(Arc<dyn Model>)`.
- Read the pages for depth: agents and personas https://troupekit.org/concepts/agents-and-personas.html, tools https://troupekit.org/concepts/tools.html, workflows https://troupekit.org/concepts/workflows.html, spend limits https://troupekit.org/course/spend-limits.html, resume https://troupekit.org/course/resume.html, local models https://troupekit.org/concepts/local.html.
