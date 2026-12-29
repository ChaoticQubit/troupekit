---
title: Troupekit and PydanticAI
description: PydanticAI 2.77.0 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and PydanticAI

[PydanticAI](https://github.com/pydantic/pydantic-ai) is the agent framework from the Pydantic team, for Python. We compared release [`v2.77.0`](https://github.com/pydantic/pydantic-ai/tree/435f94ca8864c5d7dea257b130b10744a64bf3ab), checked on 2026-11-28. Of the Python frameworks we looked at, it comes closest to troupekit on durability and spend limits, so this page is mostly about how the two get there.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In PydanticAI

The shortest agent with instructions and one tool in its docs ([web.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/web.md#L29-L37)); the model name is a placeholder their docs build fills in:

```python
from pydantic_ai import Agent

agent = Agent('{{ openai:medium }}', instructions='You are a helpful assistant.')

@agent.tool_plain
def get_weather(city: str) -> str:
    return f'The weather in {city} is sunny'

app = agent.to_web()
```

For a run that survives a kill, PydanticAI hands the run to a durable execution engine. With DBOS, which runs in process and checkpoints into SQLite or Postgres ([dbos.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/durable_execution/dbos.md#L74-L103)):

```python
from dbos import DBOS, DBOSConfig

from pydantic_ai import Agent
from pydantic_ai.durable_exec.dbos import DBOSDurability

dbos_config: DBOSConfig = {
    'name': 'pydantic_dbos_agent',
    'system_database_url': 'sqlite:///dbostest.sqlite',  # (1)!
}
DBOS(config=dbos_config)

agent = Agent(
    '{{ openai:medium }}',
    instructions="You're an expert in geography.",
    name='geography',  # (2)!
    capabilities=[DBOSDurability()],  # (3)!
)


@DBOS.workflow()  # (4)!
async def answer(question: str) -> str:
    result = await agent.run(question)
    return result.output
```

The cap is `UsageLimits`, which has a `cost_limit` in USD next to token, request and tool-call limits ([usage.py](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/pydantic_ai_slim/pydantic_ai/usage.py#L548-L576)).

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | PydanticAI 2.77.0 | Troupekit 0.4 |
|---|---|---|
| Durability | Through an engine: Temporal, DBOS, Prefect, Restate and five more ([overview.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/durable_execution/overview.md#L7)). DBOS runs in process on SQLite; plain function tools run again on recovery unless wrapped as DBOS steps ([dbos.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/durable_execution/dbos.md#L191-L193)) | Built in, opt-in with `Storage::sqlite`: a checkpoint after every step; tools get an idempotency key for replays |
| Spend limits | USD and tokens. Limits are checked after a response has arrived and been billed, so the response that crosses one is kept ([agent.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/agent.md#L1097)) | USD only, when you set it; checked before each call on an estimate that counts the full `max_tokens` of output and input at one token per byte of the request's JSON, so a call the estimate says would cross the cap is not made |
| Tracing | OpenTelemetry, with Logfire as an option ([logfire.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/logfire.md#L168-L172)) | Built-in tracer, JSONL and an HTML viewer |
| Evals | Pydantic Evals, which grades outputs and trajectories ([evals.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/evals.md#L8)) | Evals on the persona, checked on every run; an eval harness is planned for 0.7 |
| Offline and on-device | Ollama and other servers ([ollama.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/models/ollama.md#L17)); no in-process model, the Outlines integration was removed ([migration.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/migration.md#L47)) | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | No iOS or Android docs found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Needs Python 3.11 or newer ([pyproject.toml](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/pyproject.toml#L48)) | Compiles into your program |

## Where PydanticAI is better

It runs durably on nine engines, including Temporal for teams that already operate it, and it has MCP tools, per-tool approval with `requires_approval=True` and typed structured output today ([deferred-tools.md](https://github.com/pydantic/pydantic-ai/blob/435f94ca8864c5d7dea257b130b10744a64bf3ab/docs/deferred-tools.md#L73)). Its USD cap means money limits are not something only troupekit has.

## Where troupekit is different

Durability needs no engine: the checkpoint store is part of the framework. The spend check runs before the call, not after the response is billed. And the model can run inside the same process, in a core that builds for iOS and Android.
