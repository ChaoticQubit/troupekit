---
title: Troupekit and LangChain.js
description: LangChain.js 1.6.8 and LangGraph.js 1.7.5 next to troupekit 0.4, with the same small agent in both, and what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and LangChain.js

[LangChain.js](https://github.com/langchain-ai/langchainjs) builds agents in TypeScript on top of [LangGraph.js](https://github.com/langchain-ai/langgraphjs), which runs them as stateful graphs. We compared `langchain` at [`1.6.8`](https://github.com/langchain-ai/langchainjs/tree/a22d0d0c4cb8ec345c2650e1a8aaec8a6a751f74) and `@langchain/langgraph` at [`1.7.5`](https://github.com/langchain-ai/langgraphjs/tree/e58f0c6d21882af337bf4b7a652208e5c619b705), checked on 2026-11-28. Their docs live in a separate repository with no release tags, so docs links point at its commit [`ba020fb`](https://github.com/langchain-ai/docs/tree/ba020fb8603ab6480628cad12ef7605a36f89f21) from 2026-11-28.

## The same agent

The test agent is small on purpose: a persona, one tool, a run that is killed and resumed, and a spend cap.

### In LangChain.js

An agent with one tool, from the overview ([overview.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/overview.mdx#L231-L257)):

```ts
// First install: npm install langchain zod @langchain/openai
import { createAgent, tool } from "langchain";
import * as z from "zod";

const getWeather = tool(
  (input) => `It's always sunny in ${input.city}!`,
  {
    name: "get_weather",
    description: "Get the weather for a given city",
    schema: z.object({
      city: z.string().describe("The city to get the weather for"),
    }),
  }
);

const agent = createAgent({
  model: "gpt-6.1-sol",
  tools: [getWeather],
});

console.log(
  await agent.invoke({
    messages: [{ role: "user", content: "What's the weather in San Francisco?" }],
  })
);
```

The persona is a `systemPrompt` ([agents-system-prompt-js.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/snippets/code-samples/agents-system-prompt-js.mdx#L11-L15)):

```ts
var agent = createAgent({
  model: "openai:gpt-6.1-sol",
  tools,
  systemPrompt: "You are a helpful assistant. Be concise and accurate.",
});
```

For a kill and resume you add a persistent checkpointer, such as `@langchain/langgraph-checkpoint-sqlite` or the Postgres one, run with a `thread_id`, and call `graph.invoke(null, config)` to load the latest checkpoint and retry unfinished work ([checkpointers.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/checkpointers.mdx#L80)). The JS docs add a caveat for the `"sync"` durability mode: "a process crash mid-run can still lose recent checkpoints" ([checkpointers.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/checkpointers.mdx#L669-L671)). From the SQLite saver's README ([README.md](https://github.com/langchain-ai/langgraphjs/blob/e58f0c6d21882af337bf4b7a652208e5c619b705/libs/checkpoint-sqlite/README.md#L7-L22)), two of its lines:

```ts
import { SqliteSaver } from "@langchain/langgraph-checkpoint-sqlite";
const checkpointer = SqliteSaver.fromConnString(":memory:");
```

`":memory:"` keeps the checkpoints in memory, so they are gone when the process exits. For a kill and resume, pass a file path instead; `fromConnString` takes a connection string or a local path ([index.ts](https://github.com/langchain-ai/langgraphjs/blob/e58f0c6d21882af337bf4b7a652208e5c619b705/libs/checkpoint-sqlite/src/index.ts#L173-L175)).

There is no cap in money or tokens. The built-in middleware limits the number of model calls per thread or run ([modelCallLimit.ts](https://github.com/langchain-ai/langchainjs/blob/a22d0d0c4cb8ec345c2650e1a8aaec8a6a751f74/libs/langchain/src/agents/middleware/modelCallLimit.ts#L41-L42)), and tool calls the same way.

### In troupekit

The persona is the doc comment and the tool is a `#[tool]` function. This is the `tool_agent` example:

```rust
/// Adds numbers with the add tool.
#[agent(model = "openai/gpt-6-luna", tools = [add])]
fn calc() {}
```

A role, a goal, evals, a spend cap of 5 000 millionths of a dollar per run and the checkpoint store are keys on the same macro. This one is from a test of the kit:

```rust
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
```

In 0.4 the `laws` key is validated at `build` and not enforced by the run ([Proofs and laws](../why/proofs.md#laws-on-your-agents)). With the SQLite store as `checkpoints`, a new process resumes a killed run by its id. This is the `kill_model_call` example, which is killed in the middle of a local model call:

```rust
("resume", Some(id)) => {
    let run_id: RunId = serde_json::from_str(&format!("\"{id}\""))?;
    let text = built.resume(run_id).await?;
    println!("RESUMED {}", text.len());
}
```

Nothing else is needed: no server, no second process to run the engine, no Python. [Durable runs](../why/durable-runs.md) and [Spend limits](../why/spend-limits.md) say what each part guarantees.

## Side by side

| | LangChain.js 1.6.8 and LangGraph.js 1.7.5 | Troupekit 0.4 |
|---|---|---|
| Durability | A checkpointer package (SQLite, Postgres, MongoDB or Redis) and a `thread_id`; in JS, `"sync"` mode can lose recent checkpoints on a crash | With `Storage::sqlite` checkpoints, a checkpoint after every step, committed before the next step starts; the default in-memory store is lost when the process exits |
| Spend limits | Model-call and tool-call count limits | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | LangSmith, which needs an account ([observability.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/observability.mdx#L18-L30)) | Built-in tracer, JSONL and an HTML viewer |
| Evals | The separate `agentevals` package, and LangSmith ([evals.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/test/evals.mdx#L34)) | Evals on the persona, checked on every run |
| Offline and on-device | `ChatOllama`, and `ChatLlamaCpp` on node-llama-cpp in `@langchain/community` ([llama_cpp.ts](https://github.com/langchain-ai/langchainjs-community/blob/7881dd0fddc5b1503c799ead3375cf64e2335765/libs/community/src/chat_models/llama_cpp.ts#L45-L67)) | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found; the README lists Node, Workers, edge runtimes, browsers, Deno and Bun ([README.md](https://github.com/langchain-ai/langchainjs/blob/a22d0d0c4cb8ec345c2650e1a8aaec8a6a751f74/libs/langchain/README.md#L46-L54)) | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Needs Node 20 or newer by the manifest, 22 by the quickstart ([package.json](https://github.com/langchain-ai/langchainjs/blob/a22d0d0c4cb8ec345c2650e1a8aaec8a6a751f74/libs/langchain/package.json#L8-L10)) | Compiles into your program |

## Where LangChain.js is better

Stateful graph control is mature: interrupts, time travel to any checkpoint, five checkpointer back ends, and MCP adapters, with 32 provider packages in the repository at this tag. Troupekit plans forking from a checkpoint for 0.5 and MCP for 0.6.

## Where troupekit is different

A money cap ships with the agent instead of a call count, tracing needs no account, and the run, the checkpoints and the model can all live in one process.
