---
title: Troupekit and LangGraph
description: LangGraph 1.2.24 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and LangGraph

[LangGraph](https://github.com/langchain-ai/langgraph) runs agents as stateful graphs with checkpoints, and is the closest Python design to troupekit's durable runs. We compared `langgraph` at [`1.2.24`](https://github.com/langchain-ai/langgraph/tree/58a6e1cc5b7dfc3619fc6e7e7573b040d554649b), checked on 2026-11-28. Its docs live in a separate repository with no release tags, so docs links point at its commit [`ba020fb`](https://github.com/langchain-ai/docs/tree/ba020fb8603ab6480628cad12ef7605a36f89f21) from 2026-11-28.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In LangGraph

The shortest real agent with one tool is in the prebuilt package's README ([README.md](https://github.com/langchain-ai/langgraph/blob/58a6e1cc5b7dfc3619fc6e7e7573b040d554649b/libs/prebuilt/README.md?plain=1#L37-L57)). It sets no persona, and at this tag `create_react_agent` is deprecated in favour of LangChain's `create_agent` ([chat_agent_executor.py](https://github.com/langchain-ai/langgraph/blob/58a6e1cc5b7dfc3619fc6e7e7573b040d554649b/libs/prebuilt/langgraph/prebuilt/chat_agent_executor.py#L274-L278)), shown on the [LangChain page](langchain.md).

```python
from langchain_anthropic import ChatAnthropic
from langgraph.prebuilt import create_react_agent


# Define the tools for the agent to use
def search(query: str):
    """Call to surf the web."""
    # This is a placeholder, but don't tell the LLM that...
    if "sf" in query.lower() or "san francisco" in query.lower():
        return "It's 60 degrees and foggy."
    return "It's 90 degrees and sunny."


tools = [search]
model = ChatAnthropic(model="claude-3-7-sonnet-latest")

app = create_react_agent(model, tools)
# run the agent
app.invoke(
    {"messages": [{"role": "user", "content": "what is the weather in sf"}]},
)
```

For a kill and resume, compile the graph with a persistent saver, such as `SqliteSaver` from the separately installed `langgraph-checkpoint-sqlite` ([interrupts.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/interrupts.mdx?plain=1#L787-L790)):

```python
checkpointer = SqliteSaver(
    sqlite3.connect("tool-approval.db", check_same_thread=False)
)
graph = builder.compile(checkpointer=checkpointer)
```

Then `graph.invoke(None, config)` with the same `thread_id` "loads the latest checkpoint and retries unfinished work" ([checkpointers.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/checkpointers.mdx?plain=1#L66-L71)). Checkpoints are written at super-step boundaries, so the node that was running when the process died runs again ([fault-tolerance.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/fault-tolerance.mdx?plain=1#L286)). The default durability mode is `"async"` ([main.py](https://github.com/langchain-ai/langgraph/blob/58a6e1cc5b7dfc3619fc6e7e7573b040d554649b/libs/langgraph/langgraph/pregel/main.py#L2817)), which has "a small risk that LangGraph does not write checkpoints if the process crashes during execution"; `durability="sync"` writes before the next step ([checkpointers.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/checkpointers.mdx?plain=1#L663-L666)).

There is no cap in money or tokens; the recursion limit, 10,007 super-steps by default, stops a runaway graph ([graph-api.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/graph-api.mdx?plain=1#L646-L649)).

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | LangGraph 1.2.24 | Troupekit 0.4 |
|---|---|---|
| Durability | Super-step checkpoints through a saver package; `"async"` by default, `"sync"` to write before the next step | With `Storage::sqlite` checkpoints, every step's checkpoint is written before the next step starts; the default in-memory store is lost when the process exits |
| Spend limits | None; a recursion limit | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | LangSmith, which needs an account and API key ([observability.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/observability.mdx?plain=1#L17-L18)) | Own tracer, JSONL and an HTML viewer |
| Evals | Separate `agentevals` and `openevals` packages, and LangSmith | Evals on the persona, checked on every run |
| Offline and on-device | Through LangChain chat models: Ollama, and `ChatLlamaCpp` in `langchain-community` | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Needs Python 3.10 or newer ([pyproject.toml](https://github.com/langchain-ai/langgraph/blob/58a6e1cc5b7dfc3619fc6e7e7573b040d554649b/libs/langgraph/pyproject.toml#L10)) | Compiles into your program |

## Where LangGraph is better

Durable-execution controls and storage choice. It has three durability modes, time travel to any checkpoint, pending writes so finished parallel nodes are not run again ([checkpointers.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langgraph/checkpointers.mdx?plain=1#L29)), and savers for Postgres, MongoDB and Azure Cosmos DB with a conformance test kit. Troupekit stores checkpoints in SQLite only and plans forking a run from a checkpoint for 0.5.

## Where troupekit is different

The strict write order is not a mode to pick: with `Storage::sqlite` checkpoints, every step is written before the next one starts. Every call is checked against the money caps you set, and the agent, its checkpoints and its model can all run in one process on the device.
