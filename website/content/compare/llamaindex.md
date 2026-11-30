---
title: Troupekit and LlamaIndex
description: LlamaIndex 0.14.26 agents next to troupekit 0.4, with the same small agent in both, and what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and LlamaIndex

[LlamaIndex](https://github.com/run-llama/llama_index) is a Python framework for building on your own data, with agents built on its Workflows engine. We compared `FunctionAgent` at release [`v0.14.26`](https://github.com/run-llama/llama_index/tree/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b) and the Workflows package at [`llama-index-workflows@2.26.1`](https://github.com/run-llama/workflows-py/tree/6a612d9414971f579b4af7281332ef6d339080bc), checked on 2026-11-28.

## The same agent

The test agent is small on purpose: a persona, one tool, a run that is killed and resumed, and a spend cap.

### In LlamaIndex

From the basic agent workflow example ([agent_workflow_basic.ipynb](https://github.com/run-llama/llama_index/blob/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b/docs/examples/agent/agent_workflow_basic.ipynb)), four cells in a row:

```python
from llama_index.llms.openai import OpenAI

llm = OpenAI(model="gpt-4o-mini", api_key="sk-...")
```

```python
from tavily import AsyncTavilyClient


async def search_web(query: str) -> str:
    """Useful for using the web to answer questions."""
    client = AsyncTavilyClient(api_key="tvly-...")
    return str(await client.search(query))
```

```python
from llama_index.core.agent.workflow import FunctionAgent

agent = FunctionAgent(
    tools=[search_web],
    llm=llm,
    system_prompt="You are a helpful assistant that can search the web for information.",
)
```

```python
response = await agent.run(user_msg="What is the weather in San Francisco?")
```

For a kill and resume, an agent's run state is a `Context` that you snapshot with `ctx.to_dict()` and store yourself. The Workflows docs are clear about the limit: "This survives a restart, but not a crash during the run. You only have the state as of the last `to_dict()`" ([durable_workflows.md](https://github.com/run-llama/workflows-py/blob/6a612d9414971f579b4af7281332ef6d339080bc/docs/src/content/docs/llamaagents/workflows/durable_workflows.md#L36-L37)). Plain workflows can resume automatically on the `llama-agents-dbos` runtime ([dbos.md](https://github.com/run-llama/workflows-py/blob/6a612d9414971f579b4af7281332ef6d339080bc/docs/src/content/docs/llamaagents/workflows/dbos.md#L7)), but in v0.14.26 the agent classes do not pass a `runtime` through to the workflow ([base_agent.py](https://github.com/run-llama/llama_index/blob/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b/llama-index-core/llama_index/core/agent/workflow/base_agent.py#L70-L76)), and the framework docs do not describe it for agents. We read that in the source; we did not run it.

There is no spend cap. `TokenCountingHandler` counts tokens for cost analysis but does not stop a run ([usage_pattern.md](https://github.com/run-llama/llama_index/blob/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b/docs/src/content/docs/framework/understanding/evaluating/cost_analysis/usage_pattern.md#L23-L25)); the agent has a turn cap, `max_iterations`.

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

| | LlamaIndex 0.14.26 | Troupekit 0.4 |
|---|---|---|
| Durability | Agents: manual `Context` snapshots to your own storage. Plain workflows: automatic on `llama-agents-dbos` with SQLite | Checkpoint after every step and resume by run id, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None; token counting only, and a turn cap | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | Built-in instrumentation and OpenTelemetry ([observability](https://github.com/run-llama/llama_index/blob/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b/docs/src/content/docs/framework/module_guides/observability/index.md#L21)) | Built-in tracer, JSONL and an HTML viewer |
| Evals | LLM-based evaluation modules, aimed at retrieval quality ([evaluating](https://github.com/run-llama/llama_index/blob/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b/docs/src/content/docs/framework/module_guides/evaluating/index.md#L20)) | Evals on the persona, checked on every run |
| Offline and on-device | llama.cpp in process through `llama-index-llms-llama-cpp`, plus Ollama, vLLM and Transformers ([local.md](https://github.com/run-llama/llama_index/blob/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b/docs/src/content/docs/framework/module_guides/models/llms/local.md#L7)) | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | No iOS or Android docs found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Needs Python 3.11 or newer ([pyproject.toml](https://github.com/run-llama/llama_index/blob/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b/llama-index-core/pyproject.toml#L40)) | Compiles into your program |

## Where LlamaIndex is better

Breadth: at v0.14.26 its repository holds 101 model packages and 552 integration packages in all, and document ingestion, retrieval and retrieval evaluators come in one stack. It also has MCP tools today ([llamaindex_mcp.md](https://github.com/run-llama/llama_index/blob/3aaab93a2e823b9637ce3c6f0611e5e18a4a7a5b/docs/src/content/docs/framework/module_guides/mcp/llamaindex_mcp.md#L18)).

## Where troupekit is different

With `Storage::sqlite` checkpoints, an agent run is checkpointed after every step without snapshot code, and a run checks the USD caps you set before every model call. Troupekit's own retrieval is smaller, hybrid search over its own index in the same SQLite file, with no external vector database until 2.0.
