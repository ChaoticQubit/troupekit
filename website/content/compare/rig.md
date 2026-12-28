---
title: Troupekit and Rig
description: Rig 0.47.1 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and Rig

[Rig](https://github.com/0xPlaygrounds/rig) is the most-starred Rust framework for LLM apps that we compared, with 9,308 stars on 2026-11-28, and it was troupekit's starting point: the app troupekit grew out of began on Rig, and troupekit's provider layer follows the design of Rig 0.47. We compared the `rig-core` library at [`v0.47.1`](https://github.com/0xPlaygrounds/rig/tree/f4d73dacdfabb3d9daa3f1de091efa490a84c601), checked on 2026-11-28. The repository also ships `rig`, a terminal coding agent built on the library; where a feature exists only in that agent, we say so.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In Rig

Rig's examples have no agent with exactly one tool. The shortest with a persona and tools is `agent_with_tools`, which registers two calculator tools; its agent part ([main.rs](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/examples/agent_with_tools/src/main.rs#L60-L76)):

```rust
#[tokio::main]
async fn main() -> Result<()> {
    let agent = AgentBuilder::new(OpenAI::from_env()?.completion(openai::GPT_4O))
        .preamble(
            "You are a calculator here to help the user perform arithmetic operations. \
             You must use the provided tools before answering.",
        )
        .dynamic_tools(runtime_tools()?)
        .max_tokens(1024)
        .default_max_turns(2)
        .build();

    let response = agent.prompt("Calculate 2 - 5.").await?.output();
    println!("{response}");

    Ok(())
}
```

For a kill and resume, Rig's `AgentRun` is a "Serializable, sans-I/O state machine" ([run/mod.rs](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/crates/rig-agent/src/run/mod.rs#L1)). The library writes nothing to disk; you serialize the run where you choose and continue it with `Agent::resume`. From the durable approval example ([main.rs](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/examples/agent_with_durable_approval/src/main.rs#L187-L192)), without the comment above it:

```rust
std::fs::write(&state_path, serde_json::to_vec_pretty(&run)?)?;
println!("\n💾 run suspended to {}", state_path.display());

// ----- imagine the process exits here and resumes later -----

let mut resumed: AgentRun = serde_json::from_slice(&std::fs::read(&state_path)?)?;
```

The library has no built-in spend cap; an example shows how to write a token cap as a hook ([run_budget.rs](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/crates/rig-agent/examples/run_budget.rs#L1-L9)). The `rig` coding agent has a `BudgetPlugin` that caps a session in USD or tokens ([agent.md](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/docs/agent.md#L262-L273)).

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | Rig 0.47.1 | Troupekit 0.4 |
|---|---|---|
| Durability | A serializable `AgentRun` and `Agent::resume`; you store the state. The `rig` coding agent resumes sessions after a crash on its own ([agent.md](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/docs/agent.md#L369-L370)) | The framework writes a checkpoint after every step, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | Library: a token-cap hook you write. Coding agent: `BudgetPlugin` in USD or tokens | USD per call, per run and per period, when you set them; checked before each call, in the library |
| Tracing | `tracing` spans following the OpenTelemetry GenAI conventions ([README](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/README.md#L72-L73)) | Own tracer with no third-party dependencies, JSONL and an HTML viewer |
| Evals | None found; `rig-typesafeai` is experimental typed judgments | Evals on the persona, checked on every run |
| Offline and on-device | Candle in process through `rig-candle` ([README](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/crates/rig-candle/README.md#L3-L4)), and Ollama and llama.cpp-server providers | llama.cpp in process, Ollama, and a route policy that picks device or cloud per call |
| Mobile | None found; browser WASM is supported instead ([README](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/README.md#L73-L74)) | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Yes, it is a Rust library | Yes, it is a Rust library |

## Where Rig is better

Breadth and maturity. Rig "puts over 20 model providers and a dozen vector stores behind one interface" ([README](https://github.com/0xPlaygrounds/rig/blob/f4d73dacdfabb3d9daa3f1de091efa490a84c601/README.md#L70-L71)), has MCP tools, record and replay with `rig-cassette`, builds for browser WASM, and has a much larger community. Troupekit has none of those four yet.

## Where troupekit is different

Persistence and the money cap are the framework's job, not yours: once you set `Storage::sqlite` checkpoints, every step is checkpointed for you, and every call is checked against the USD limits you set. Agents can be persona TOML files as well as code, graph workflows are built in, and a route policy can move each call between the device and the cloud.
