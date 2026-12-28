---
title: Tracing and budgets
description: Trace every model call, tool call and graph step with one setting, and cap spend per call, run, scope and user.
---

# Tracing and budgets

An agent that answers wrongly, or spends more than you expected, is hard to debug from its final answer alone. A trace records what happened on the way: each model call, tool call, search and graph step, as spans in a JSONL file you can read in the terminal or open as an HTML page. Budgets are the other half of keeping a run under control: they stop a run before it spends more than you allow.

## The log

Every program that runs a troupekit agent or graph keeps a log, without any setting. It answers the first question after something went wrong: what ran, and what failed.

The log is a set of JSONL files in the folder `logs`, in the folder your program runs in. Warnings and errors also go to stderr. Read the newest log with the command line tool:

```sh
cargo install troupekit-cli
troupekit logs
troupekit logs --level warn
troupekit logs --follow
```

It records names, run ids, model and tool hosts, token counts, costs and the reason of each failure. It never records prompts, replies, or tool arguments and results, and the API keys you give to an agent are removed. If you write your own `trace!` events, wrap your users' text in `content(..)`: plain fields go to the log as they are.

| Level | What it adds |
|---|---|
| `error` | runs, steps, model calls and tool calls that failed, and a cost that could not be saved |
| `warn` | what went wrong without stopping the run, such as a retry or a fallback to another model |
| `info`, the default | each run, step, model call and tool call |
| `debug` | details such as each checkpoint that is saved or loaded |

Set the level with the variable `TROUPEKIT_LOG`, or in code with `.log_level(LogLevel::Warn)`; the code wins over the variable. There are two ways to turn the log off:

- For all agents and graphs, set `TROUPEKIT_LOG=off`, which wins over their settings in code. Only a tracer you build yourself does not read the variable.
- For one agent or graph, call `.logging(false)` on the one you run. Its members and nodes follow it, and none of them can be turned off alone. An agent that a tool runs inside a logged run is logged too.

`TROUPEKIT_LOG_DIR` names another folder. Three things to know about the folder:

- A `logs` folder that the log creates keeps itself out of git. One that already exists does not, so add it to your `.gitignore`.
- If a web server serves the folder your program runs in, it serves `logs` too. Name a folder outside it.
- On iOS and Android nothing is written unless the app names a folder with `setLogDir` before it builds its first agent or graph, or `TROUPEKIT_LOG_DIR` names one.

A file holds at most 16 MiB, and the oldest files are deleted to keep the folder near 128 MiB. A log that cannot be written does not stop a run, with one exception: under a process file size limit, such as `ulimit -f`, a write past the limit can end the program. `TROUPEKIT_LOG=off` avoids that.

## Turn tracing on

The log says that a step failed; a trace shows everything around it. Tracing is off by default. Call `.tracing(true)` on an agent or a graph, and `build` and every run write spans for every category to `./traces/<name>-<trace id>.jsonl`. Set `$TROUPEKIT_TRACE_DIR` to write them somewhere else.

| Method | Meaning | Default |
|---|---|---|
| `tracing(on)` | every category, or off | off |
| `trace(categories)` | only the listed categories; an empty list turns tracing off | off |
| `trace_content(on)` | keep prompt, reply, tool argument, query and document text in spans | off: spans hold only byte counts |
| `trace_to(sink)` | send records to a `TraceSink` instead of a file | none |
| `trace_file(path)` | write records to the new file `path`; an existing file is refused at `build` | none |

By default a span records sizes, not text, so a trace does not write your users' prompts to disk unless you ask for it. Turn on `trace_content` when you need the text itself. The model's API key is scrubbed either way when `.api_key(..)`, `.api_key_env(..)` or the vendor's environment variable supplies it. A key that only a custom `.model_client(..)` holds is not scrubbed, and no other secret in the text is either: with `trace_content` on, a password a user types into a message is written to the trace as is. Treat a content trace as sensitive data.

There are eleven categories: `Agents`, `Models`, `Tools`, `Memory`, `Knowledge`, `Graphs`, `Laws`, `Evals`, `Budget`, `Store` and `Routing`. Pick a few with `trace(..)` when the full trace is more than you need.

## Tracing from the macro

The `#[agent]` macro takes `trace` and `trace_content` as keys; `trace_to` and `trace_file` have no macro key. The first agent here traces two categories; the second traces everything:

```rust
/// Echo the user.
#[agent(
    model = "fake/m",
    trace = [Agents, troupekit::prelude::Trace::Models],
    trace_content = false,
    private = false,
    route = office(),
    tier = "large",
)]
fn routed_echo() {}

/// Echo the user.
#[agent(model = "fake/m", trace = all)]
fn traced_echo() {}
```

Persona and workflow TOML files take the same three keys. `trace` is a list of lowercase category names, such as `['graphs', 'tools']`, and `trace_content` and `trace_file` work as on the builder.

## Read a trace

```text
usage: troupekit trace <file> [--html [OUT]] [--only CATS] [--no-color]
```

`troupekit trace` prints the span tree in the terminal, or writes one HTML page with `--html`. A damaged trace file still opens. When the reader meets a line that is malformed, longer than 1 MiB or nested more than 32 levels deep, it skips the line, counts it and keeps going. It reads at most 1 000 000 records.

## Spend limits

A run checks the spend limits you set before every model call, on an estimate of that call's cost: the full `max_tokens` of output, one input token per byte of the request's JSON plus an allowance for the provider's framing and for images sent by URL, and the fee of every hosted web search the call allows. It pauses or fails instead of making a call the estimate says would cross a limit. A call with a hosted web search can still cost more than estimated, because the search results it reads are input the estimate cannot see. `Limits` holds four layers of them. Amounts are in millionths of a US dollar, and `None` means no limit.

| Field | Limits |
|---|---|
| `call` | one model call |
| `run` | the whole run |
| `scope` | a `PeriodLimit` for a scope's period, such as a goal's month |
| `user` | a `PeriodLimit` for the user's period |

The two period limits count spend across runs, which needs a record of what was spent before. That record is the usage ledger. A `PeriodLimit` names the ledger total it reads with `key`, such as `goal:42`, and the cap with `max_usd_micros`; the ledger decides how long the period is.

In this test, the ledger already holds spend for `user-1`. We cap that user below it and run a graph, and the run pauses or fails without making the call:

```rust
let capped = troupekit_agent::Limits {
    user: Some(troupekit_agent::PeriodLimit {
        key: "user-1".into(),
        max_usd_micros: 10,
    }),
    ..Default::default()
};
let result = Graph::new("g")
    .agent("draft", drafter())
    .limits(capped)
    .ledger(ledger.clone())
    .run("hi")
    .await;
assert!(
    matches!(
        result,
        Err(KitError::Paused { .. } | KitError::Failed { .. })
    ),
    "{result:?}"
);
```

> [!WARNING]
> An agent's default ledger lives in memory and is lost on restart. If several agents share a cap, or the cap must hold across restarts, pass them one durable ledger, such as the SQLite store's.
>
> Before each call a run holds the call's estimate under the scope and user keys until the call's cost is recorded, and admissions on one ledger take turns, so runs that share a ledger cannot both take the last room under a cap. The SQLite store keeps the hold in its file, so this also holds across processes on one file while the hold is live, which is until the call's cost is recorded or `SqliteStoreBuilder::hold_ms` passes, one hour by default. A ledger that keeps no holds, such as the default in-memory one, holds it only inside its own process. The estimate leaves out the results a hosted web search adds, so a call that uses one can cost more.

Limits can also come from other places. A persona's `budget = { call_usd = 0.05, run_usd = 0.5 }` is combined with the limits set in code, and for `call` and `run` the stricter of the two wins. A route policy's `[budget] cloud_usd_per_day` caps remote spend per day: once it is reached, the policy skips the remote targets and stays local. And a hosted graph run that paused on its budget continues once you call `Runner::raise_budget(run_id, limits)`.
