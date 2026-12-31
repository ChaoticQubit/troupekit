# Troupekit 0.5 for Rust applications

Use this guide when the application depends on `troupekit`. Troupekit runs agents and workflows inside your Rust process. Keep the application's existing build, security and testing rules. Read its `Cargo.toml` and check `cargo tree -p troupekit` before choosing APIs. For a different minor version, consult that version's crate docs.

## Choose the smallest working design

| What the application needs | Start with |
| --- | --- |
| A single model response | `Agent::new` for runtime settings or `#[agent]` for a fixed definition |
| A model that can request an operation | A typed `#[tool]` function registered with `.tool(...)` |
| Code that must execute in a particular order | `Graph::new` with `.step(...)` for tools and `.agent(...)` for model calls |
| Independent work or human review | `.parallel(...)` and `.join(...)`, or an explicit `.approval(...)` or `.question(...)` node |
| Multiple roles | `Team`, `Crew` or `Handoff` when responsibility changes. Use a plain graph for a fixed sequence. |

## Start without a model

In a new Rust binary using Rust 1.89 or newer, add these dependencies. Keep an existing project's edition and runtime unless it needs a change.

```sh
cargo add troupekit@0.5
cargo add tokio@1 --features macros,rt-multi-thread
```

Default features include `kit`, `sqlite` and `reqwest`. Add `knowledge` for document retrieval, `postgres` for Postgres checkpoints or `llama` for on-device GGUF inference only when needed.

Put this in `src/main.rs` in a scratch project. In an existing app, use an example target so you preserve its entry point.

```rust
use troupekit::prelude::*;

/// Normalize whitespace in a support request.
#[tool]
fn clean(input: String) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Turn the normalized request into a ticket title.
#[tool]
fn title(cleaned: String) -> String {
    format!("Support: {cleaned}")
}

#[tokio::main]
async fn main() -> Result<(), KitError> {
    let output = Graph::new("ticket")
        .step("cleaned", clean)
        .step("title", title)
        .run("  parcel   delayed  ")
        .await?;
    assert_eq!(output.as_str(), Some("Support: parcel delayed"));
    println!("{output}");
    Ok(())
}
```

Run `cargo run` in the scratch project. The assertion should pass without a key or model server. The first tool reads the graph's `input`. The second tool’s parameter is named `cleaned` because the first node writes that key. Rename both together.

## Add a model when the task needs judgment

This separate example asks a model to summarize a request. Check the selector against the installed provider catalog. Compile with `cargo check`. Running it uses `OPENAI_API_KEY` and can incur charges. Only run it with permission to spend.

```rust
use troupekit::agent::Limits;
use troupekit::prelude::*;

#[tokio::main]
async fn main() -> Result<(), KitError> {
    let agent = Agent::new("ticket-summary")
        .model("openai/gpt-6-luna")
        .instructions("Summarize the request in one sentence. Do not invent a delivery date.")
        .max_turns(2)
        .max_tokens(128)
        .limits(Limits {
            run: Some(20_000),
            ..Limits::default()
        })
        .build()
        .await?;
    let result = agent.run_with("My parcel is three days late.").await?;
    println!("{}", result.text());
    Ok(())
}
```

Build once and reuse the built agent. Use `.run(...)` for text or `.run_with(...)` for text, usage and the run ID. The Rust limit above is 20,000 millionths of a US dollar ($0.02). Check `KitError::Paused` separately from a permanent error. Never raise a budget just to make a test pass.

## Make retries safe

1. Validate tool arguments and authorize the action in application code. Treat model output, tool results and retrieved documents as untrusted. Keep keys outside source, prompts and logs.
2. For a durable graph, add `.checkpoints(Storage::sqlite(path))` before `.build().await?`. Save the ID from `start(input).await?` before calling `resume(id).await?`. Reopen the same graph and store after a restart. In-memory checkpoints cannot survive process exit.
3. An interrupted tool can run again. Pass `ctx: troupekit::ToolContext` to a side-effecting tool and deduplicate with `ctx.idempotency_key` in the system that applies the effect. If the key is absent or a payment is uncertain, stop and reconcile before retrying.
4. For a human pause, retain the run ID, node and child path. Use `answer_at` when a child is waiting. Re-read the prompt after a state edit. A budget pause needs a budget decision, not a human answer.

## Verify the change

Run `cargo fmt --check`, `cargo check` and the affected tests. Exercise invalid inputs and interrupted retries as well as success. Report which tests actually ran, which providers were skipped, and whether anything incurred cost.

In a Troupekit source checkout, run `cargo run --locked -p troupekit --example kill_resume` for a real SQLite crash and recovery exercise. Look for `same as an uninterrupted run: true` and simulated spend of 3 out of 4 USD micros.

Read the [coding skill](https://troupekit.org/.well-known/agent-skills/troupekit/SKILL.md) for personas, tools and local models. Check signatures in the [0.5 API](https://docs.rs/troupekit/0.5/troupekit/) and see the [workflow guide](https://troupekit.org/concepts/workflows.html) for graph construction.
