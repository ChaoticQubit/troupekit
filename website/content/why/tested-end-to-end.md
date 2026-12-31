---
title: Tested end to end
description: The real end-to-end suite builds agents only through the public API and runs them against a real hosted model and a real GGUF model, with nothing mocked.
---

# Tested end to end

The end-to-end suite exercises the public API with hosted and local models. For example, the tool test asks a model for a code that only a tool can supply.

> [!NOTE]
> The table links to the original 0.4.0 tests. For a particular release, use the results attached to its [workflow run](https://github.com/ChaoticQubit/troupekit/actions/workflows/e2e.yml).

## What it covers

Each row covers one behavior. The Linux job requires Anthropic, GGUF, Ollama and strace. OpenAI and Gemini rows run when their keys are available.

| Feature | Tests |
|---|---|
| Agents, personas and tools | [`agents.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/agents.rs): macro agent, builder persona, tool calls, evals, memory, knowledge, tracing, route policy, inline law, graph pipeline |
| Kill and resume | [`durable.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/durable.rs): a killed worker process, online and on a local model |
| Spend limits | [`spend.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/spend.rs): a run cap and a shared scope cap stop the call before it is made |
| Offline and on-device | [`offline.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/offline.rs): local agent, private agent, fallback to local, local knowledge, catalog download |
| Graphs | [`engine.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/engine.rs): branches, routes, setup errors, persona directories |
| Workflows | [`workflow.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/workflow.rs): an approval that pauses and resumes in a new process, online and on a local model, and a budget pause that finishes after `raise_budget` |
| Local twins | [`twins.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/twins.rs): agents on a local GGUF model: evals, start and resume, inline law, persona file, events, closure tool, memory, tracing, graph stream |
| Search, web tools, encryption | [`retrieval.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/retrieval.rs), [`tools.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/tools.rs), [`cipher.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/cipher.rs) |
| Errors and safety | [`features.rs`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-e2e/tests/e2e/features.rs): turn limit on an endless tool loop, a wrong API key that never shows the key, a trace that never holds the key |

The [workflow](https://github.com/ChaoticQubit/troupekit/blob/main/.github/workflows/e2e.yml) runs the paid suite on release pull requests from this repository into `main` or by manual dispatch. The job requires approval in the `e2e` environment.

## Reading the results

Use the workflow summary and the `e2e-results` artifact to distinguish passes, failures and skips. A missing optional provider key can produce an `ok` line in the Rust test runner because the test returned normally. The corresponding result row says `skip`. Check the commit and provider row before relying on a result.
