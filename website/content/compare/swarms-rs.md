---
title: Troupekit and swarms-rs
description: swarms-rs 0.3.0 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and swarms-rs

[swarms-rs](https://github.com/The-Swarm-Corporation/swarms-rs) is a Rust framework for multi-agent swarms and DAG workflows. It came up in our searches for Rust agent frameworks on 2026-11-28. Its crates.io release 0.3.0 from 2026-09-29 has no git tag, so we read the main branch at [`1ccbfbf`](https://github.com/The-Swarm-Corporation/swarms-rs/tree/1ccbfbfb4c08b877d58a3a584cc841037b7e49c9), whose manifest reads 0.3.0. Checked on 2026-11-28.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In swarms-rs

From the README ([README](https://github.com/The-Swarm-Corporation/swarms-rs/blob/1ccbfbfb4c08b877d58a3a584cc841037b7e49c9/README.md#L220-L254)):

```rust
use swarms_macro::tool;
use swarms_rs::llm::provider::openrouter::OpenRouter;
use swarms_rs::structs::agent::Agent;

#[derive(Debug, thiserror::Error)]
#[error("unknown unit '{0}'")]
pub struct UnknownUnit(String);

#[tool(
    description = "Convert a temperature between Celsius and Fahrenheit",
    arg(value, description = "The temperature to convert"),
    arg(to, description = "Target unit: 'celsius' or 'fahrenheit'")
)]
fn convert_temperature(value: f64, to: String) -> Result<f64, UnknownUnit> {
    match to.as_str() {
        "celsius" => Ok((value - 32.0) * 5.0 / 9.0),
        "fahrenheit" => Ok(value * 9.0 / 5.0 + 32.0),
        other => Err(UnknownUnit(other.to_string())),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let agent = OpenRouter::from_env_with_model("openai/gpt-5.5")
        .agent_builder()
        .system_prompt("Use the tools for unit conversions instead of guessing.")
        .add_tool(ConvertTemperature)
        .max_loops(2)
        .build();

    println!("{}", agent.run("What is 98.6°F in Celsius?".to_string()).await?);
    Ok(())
}
```

With `.enable_autosave()` the agent writes its state to a JSON file during and after each run; reading it back is your code ([persistence.md](https://github.com/The-Swarm-Corporation/swarms-rs/blob/1ccbfbfb4c08b877d58a3a584cc841037b7e49c9/docs/persistence.md#L95-L109)). We found no spend cap; `.max_loops(2)` above caps the loop.

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | swarms-rs 0.3.0 | Troupekit 0.4 |
|---|---|---|
| Durability | Autosave writes state files; loading them is your code | Checkpoint after every step and resume by run id in a new process, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None found; a loop cap | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | Debug log lines; no spans found | Own tracer, JSONL and an HTML viewer |
| Evals | None found | Evals on the persona, checked on every run |
| Offline and on-device | An OpenAI-compatible base URL ([openai.rs](https://github.com/The-Swarm-Corporation/swarms-rs/blob/1ccbfbfb4c08b877d58a3a584cc841037b7e49c9/swarms-rs/src/llm/provider/openai.rs#L51)); no Ollama docs and no in-process model | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Yes, it is a Rust library | Yes, it is a Rust library |

## Where swarms-rs is better

Multi-agent shapes ready to use: a DAG of agents with conditional edges and cycle detection ([graph_workflow.rs](https://github.com/The-Swarm-Corporation/swarms-rs/blob/1ccbfbfb4c08b877d58a3a584cc841037b7e49c9/swarms-rs/src/structs/graph_workflow.rs#L21)), sequential, concurrent and router swarms, and MCP tools over STDIO and SSE. Troupekit's team and crew patterns are planned for 0.5.

## Where troupekit is different

With `Storage::sqlite` checkpoints runs are durable, and with limits set each model call is checked against a USD cap before it is sent, using an upper estimate of the call's cost. Tracing and evals are built in, and the model can run on the device.
