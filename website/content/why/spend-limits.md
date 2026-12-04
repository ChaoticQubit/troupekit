---
title: Spend limits
description: How troupekit checks a run against the spend limits you set before each model call, in US dollars per call, per run and per period, and what the usage ledger records.
---

# Spend limits

An agent that loops on a tool can burn through a budget in minutes, and a turn cap does not help much: ten turns on a large model with a long context cost far more than ten turns on a small one. Troupekit caps money, not turns.

## How it works

Before every model call, a run estimates the cost of that call and checks it against the limits you set. If the estimate says the call would cross one, the run pauses or fails instead of making the call. With no limits set, an agent's default, nothing is checked. The check lives in [`budget::check`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-agent/src/budget.rs#L273).

- **The estimate counts every input byte.** It counts one input token per byte of the system text and of the JSON of the messages, tool specs and output schema, since a token covers at least one byte. It adds an allowance of 1 024 tokens for the provider's own framing and tool prompt, 4 096 tokens per image sent by URL, the full `max_tokens` of output and every web search the hosted tools allow. It does not count the search results a hosted search adds to the input ([`estimate`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-agent/src/budget.rs#L121-L125)).
- **Four layers.** `Limits` holds a cap for one call, for the whole run, and two period caps that count spend across runs: one for a scope, such as a goal's month, and one for a user. Amounts are in millionths of a US dollar.
- **The ledger.** Period caps read their totals from a usage ledger. The SQLite store has one, so a cap holds across restarts, and agents that share the file see each other's recorded spend. Before each call a run holds the call's estimate under the period keys until its cost is recorded. The SQLite store keeps that hold in its file, so runs in other processes see it while it is live, which is until the call's cost is recorded or `SqliteStoreBuilder::hold_ms` passes, one hour by default, and two runs cannot both take the last room in that time.
- **Unknown prices stop the run.** If a model's price is not verified and the run has limits, the check reports `unverified_price` and the run pauses, rather than guessing.
- **A held cap can clear.** When only another call's held estimate crosses a scope or user cap, the run pauses with `scope_held` or `user_held` instead of `scope` or `user`. The room can come back once that call's cost is recorded, so you can resume the run with the same limits: `AgentRun::resume`, or `Runner::raise_budget` for a hosted graph run. If the recorded cost used the room up, the resumed run pauses again with `scope` or `user`.
- **Personas only tighten.** A persona's `budget = { call_usd = 0.05, run_usd = 0.5 }` combines with limits set in code, and the stricter of the two wins.
- **Routing respects money too.** A route policy's `[budget] cloud_usd_per_day` caps remote spend per day; at the cap, remote targets are skipped and the agent stays on the device.

Here is an agent with a run cap of 5 000 millionths of a dollar, half a cent, set on the `#[agent]` macro in a test of the kit:

```rust
/// Answer briefly.
/// Never guess.
#[agent(
    model = "fake/m",
    role = "Checks facts.",
    goal = "A short answer.",
    display_name = "Fact Checker",
    evals = ["min_items(items, 1)"],
    limits = Limits { run: Some(5_000), ..Limits::default() },
    checkpoints = Storage::memory(),
    max_turns = 3,
    max_tokens = 256,
    retries = 1,
    laws = "tests/fixtures/rules.bend",
    auto_laws = false,
)]
pub(crate) fn fact_checker() {}
```

A hosted graph run that paused on its budget continues once you raise it with `Runner::raise_budget(run_id, limits)`. [Tracing and budgets](../concepts/tracing.md#spend-limits) has the full API.

## What it does not guarantee

- The caps are in US dollars, not tokens. Token counts are recorded in the usage of every call, but no limit reads them.
- The estimate counts every input byte as a token and the full `max_tokens` of output, so it is well above what most calls cost, and a call that would have fit can be refused near the cap. A call through `RetryModel`, `FallbackModel` or a route policy that falls back on error is estimated for every try and target it can be billed for. A call with a hosted web search can still cost more than estimated, because the search results it reads are input the estimate cannot see.
- The cost recorded after a call is what the provider reported, priced by the catalog. A wrong catalog price gives a wrong total. A call that fails after the provider accepted it is billed too. When its reply was cut off, ended without a stop reason, could not be read, or reported no usage, it is billed the most it can cost: the input bound, the full `max_tokens` of output and, for a model the run prices itself, every search it allowed. A reply in which the provider declares an error, such as an overloaded or rate-limit error, is the exception: it is billed the usage it reported, and nothing when it reported none. A model client of your own that reports no usage is billed the same bound for every failed call except a rate-limit, auth or bad-request refusal; override `complete_billed` and `stream_billed` to bill what your provider reported. The built-in local model, `LocalChat`, bills a failed call nothing. A routed agent estimates each call at the highest price it can reach, then bills the reply at the price of the target that served it, so a call served on the device is not billed the cloud cost.
- A hold lives where the ledger keeps it. The SQLite store keeps it in its file for every process while it is live, which is until the call's cost is recorded or `SqliteStoreBuilder::hold_ms` passes, one hour by default, so a call that runs longer loses its hold and other runs can take that room. A ledger that keeps no holds, such as the default in-memory one, holds it only inside its own process. A route policy's `cloud_usd_per_day` holds each cloud call the same way, so on the SQLite store separate processes cannot both start the last allowed call while its hold is live. A routed cloud call also ends its hold early when it fails with nothing spent or is cancelled; when that release fails, the hold lasts until `hold_ms` passes.
- An agent's default ledger lives in memory and is lost on restart. Pass the SQLite store's ledger when a cap must hold across restarts.

## Proof

- Unit tests next to the code, such as `each_layer_pauses_by_name` and `persona_budget_only_tightens` in [`budget.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-agent/src/budget.rs).
- End-to-end tests: [`run_limit_stops_before_the_call`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/spend.rs#L24) and [`scope_limit_on_a_shared_ledger_stops_new_runs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/spend.rs#L46).

## Elsewhere

Some others cap spend too: PydanticAI and Mastra in USD, yoagent in USD on what has been spent so far, ADK-Rust for team runs, AutoGen in tokens. The [comparison](../compare/index.md) lists which framework caps what, and when the check happens.
