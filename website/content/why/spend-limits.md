---
title: Spend limits
description: How troupekit checks a run against the spend limits you set before each model call, in US dollars per call, per run and per period, and what the usage ledger records.
---

# Spend limits

An agent that loops on a tool can burn through a budget in minutes, and a turn cap does not help much: ten turns on a large model with a long context cost far more than ten turns on a small one. Troupekit caps money, not turns.

## How it works

Before every model call, a run estimates the cost of that call and checks it against the limits you set. If the estimate says the call would cross one, the run pauses or fails instead of making the call. With no limits set, an agent's default, nothing is checked. The check lives in [`budget::check`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-agent/src/budget.rs#L273).

- **The estimate never under-counts output.** It counts the input as a quarter of the JSON bytes of the system text, messages and tool specs, rounded up, plus the full `max_tokens` of output and every web search the hosted tools allow. The input count is an approximation, not a bound ([`estimate`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-agent/src/budget.rs#L121-L125)).
- **Four layers.** `Limits` holds a cap for one call, for the whole run, and two period caps that count spend across runs: one for a scope, such as a goal's month, and one for a user. Amounts are in millionths of a US dollar.
- **The ledger.** Period caps read their totals from a usage ledger. The SQLite store has one, so a cap holds across restarts, and agents that share the file see each other's recorded spend. Before each call a run holds the call's estimate under the period keys until its cost is recorded, so runs in one process that share the ledger cannot both take the last room.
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
- The estimate counts the full `max_tokens` of output, so a call that would have fit can be refused near the cap. Its input count is approximate, so a token-dense input can cost more than estimated.
- The cost recorded after a call is what the provider reported, priced by the catalog. A wrong catalog price gives a wrong total. A routed agent estimates each call at the highest price it can reach, then bills the reply at the price of the target that served it, so a call served on the device is not billed the cloud cost.
- A shared period cap is not enforced across processes. Holds live in one process: runs in separate processes, or on two ledgers opened over the same store, do not see each other's holds, so together they can spend past the cap. Use one process per shared cap ([issue #79](https://github.com/ChaoticQubit/troupekit/issues/79)).
- An agent's default ledger lives in memory and is lost on restart. Pass the SQLite store's ledger when a cap must hold across restarts.

## Proof

- Unit tests next to the code, such as `each_layer_pauses_by_name` and `persona_budget_only_tightens` in [`budget.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-agent/src/budget.rs).
- End-to-end tests: [`run_limit_stops_before_the_call`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/spend.rs#L24) and [`scope_limit_on_a_shared_ledger_stops_new_runs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/spend.rs#L46).

## Elsewhere

Some others cap spend too: PydanticAI and Mastra in USD, yoagent in USD on what has been spent so far, ADK-Rust for team runs, AutoGen in tokens. The [comparison](../compare/index.md) lists which framework caps what, and when the check happens.
