---
title: Troupekit and Mastra
description: Mastra 1.86.0 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and Mastra

[Mastra](https://github.com/mastra-ai/mastra) is a TypeScript framework for agents and workflows. We compared `@mastra/core` at [`1.86.0`](https://github.com/mastra-ai/mastra/tree/05cad114ab838c3248e21dd8673203c636611cb1), checked on 2026-11-28. Of the TypeScript frameworks we looked at, Mastra overlaps with troupekit the most: durable runs, a USD cap, local tracing and evals are all there.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In Mastra

The agent and its tool, from the tools page ([tools.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/docs/agents/tools.mdx#L29-L76)); `__GATEWAY_OPENAI_MODEL__` is filled in by their docs build:

```typescript
import { createTool } from '@mastra/core/tools'
import { z } from 'zod'

export const weatherTool = createTool({
  id: 'weather-tool',
  description: 'Fetches weather for a location',
  inputSchema: z.object({
    location: z.string(),
  }),
  outputSchema: z.object({
    location: z.string(),
    temperatureCelsius: z.number(),
    conditions: z.string(),
  }),
  execute: async ({ location }, { abortSignal }) => {
    const response = await fetch(`https://wttr.in/${location}?format=j1`, {
      signal: abortSignal,
    })
    const data = await response.json()

    return {
      location,
      temperatureCelsius: Number(data.current_condition[0].temp_C),
      conditions: data.current_condition[0].weatherDesc[0].value,
    }
  },
})
```

```typescript
import { Agent } from '@mastra/core/agent'
import { weatherTool } from '../tools/weather-tool'

export const weatherAgent = new Agent({
  id: 'weather-agent',
  name: 'Weather Agent',
  instructions: `
    You are a helpful weather assistant.
    Use the weatherTool to fetch current weather data.`,
  model: '__GATEWAY_OPENAI_MODEL__',
  tools: { weatherTool },
})
```

Durability lives in workflows. A run's snapshots go to the storage adapter on the `Mastra` instance, libSQL by default ([snapshots.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/docs/workflows/snapshots.mdx#L90)), and "restarting a workflow run will resume execution from the last active step" ([overview.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/docs/workflows/overview.mdx#L505)). An agent gets the same by being wrapped as a durable agent, which runs its loop inside a workflow ([durable-agents.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/docs/harness/durable-agents.mdx#L19)). From the restart reference ([restart.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/reference/workflows/run-methods/restart.mdx#L15-L20)):

```typescript
const run = await workflow.createRun()

const result = await run.start({ inputData: { value: 'initial data' } })

const restartedResult = await run.restart()
```

The cap is the `TokenCostControl` processor, with `maxCost` in US dollars ([token-cost-control.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/reference/processors/token-cost-control.mdx#L106)).

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | Mastra 1.86.0 | Troupekit 0.4 |
|---|---|---|
| Durability | Workflow snapshots in libSQL, PostgreSQL, Upstash or OracleDB; the server restarts active runs on boot, and a restarted run repeats the interrupted step, so steps with side effects must be idempotent ([overview.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/docs/workflows/overview.mdx#L521-L525)) | Checkpoint after every step once checkpoints use `Storage::sqlite`; a replayed tool call carries the same idempotency key |
| Spend limits | `TokenCostControl` in USD; the docs say to "treat `maxCost` as an approximate threshold that fast-running agents may exceed" ([token-cost-control.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/reference/processors/token-cost-control.mdx#L27)) | USD per call, per run and per period, when you set them; checked before each call on an estimate that counts the full `max_tokens` of output and input at one token per byte of the request's JSON |
| Tracing | Built in, stored in Mastra storage and viewed in Studio, with Langfuse, Datadog and OpenTelemetry exporters ([observability](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/docs/observability/overview.mdx#L31)) | Built-in tracer, JSONL and an HTML viewer |
| Evals | Built-in scorers, datasets and experiments ([evals](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/docs/evals/overview.mdx#L13)) | Evals on the persona, checked on every run |
| Offline and on-device | Ollama and LM Studio as servers ([ollama.mdx](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/models/providers/ollama.mdx#L14)); no in-process model found | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | No React Native, iOS or Android docs found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Needs Node 22.13 or newer ([package.json](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/packages/core/package.json#L999-L1001)) | Compiles into your program |

## Where Mastra is better

Studio, a local UI for building, testing and managing agents and workflows ([studio](https://github.com/mastra-ai/mastra/blob/05cad114ab838c3248e21dd8673203c636611cb1/docs/src/content/en/docs/studio/overview.mdx#L10)), and breadth: more than 300 provider pages in its docs at this tag, five storage back ends, and MCP as client and server. Troupekit has no visual tool and plans MCP for 0.6.

## Where troupekit is different

The checkpointing is per step of any agent, not only inside a workflow, and a cap you set is checked before the call rather than as an approximate threshold. It is not exact either: the estimate leaves out what a hosted search adds to the input. A run's hold on a shared period cap is kept in the SQLite ledger, so runs in other processes on the same file see it while it is live, which is until the call's cost is recorded or `SqliteStoreBuilder::hold_ms` passes, one hour by default. The model can run in the same process, and the same core builds for phones.
