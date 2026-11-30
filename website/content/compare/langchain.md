---
title: Troupekit and LangChain
description: LangChain 1.5.2 next to troupekit 0.4, with the same small agent in both, and what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and LangChain

[LangChain](https://github.com/langchain-ai/langchain) is the most widely used Python framework for LLM apps, with 150,118 stars on 2026-11-28. Its agents run on [LangGraph](langgraph.md). We compared `langchain` at [`1.5.2`](https://github.com/langchain-ai/langchain/tree/ced9bdb1a8899516b6c541fc0e19ab5f349aa0ea), checked on 2026-11-28. Its docs live in a separate repository with no release tags, so docs links point at its commit [`ba020fb`](https://github.com/langchain-ai/docs/tree/ba020fb8603ab6480628cad12ef7605a36f89f21) from 2026-11-28.

## The same agent

The test agent is small on purpose: a persona, one tool, a run that is killed and resumed, and a spend cap.

### In LangChain

From the quickstart ([quickstart.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/quickstart.mdx?plain=1#L267-L282)):

```python
from langchain.agents import create_agent

def get_weather(city: str) -> str:
    """Get weather for a given city."""
    return f"It's always sunny in {city}!"

agent = create_agent(
    model="openai:gpt-6.1-sol",
    tools=[get_weather],
    system_prompt="You are a helpful assistant",
)

result = agent.invoke(
    {"messages": [{"role": "user", "content": "What's the weather in San Francisco?"}]}
)
print(result["messages"][-1].content_blocks)
```

For a kill and resume you pass a persistent checkpointer from a separately installed saver package and run with a `thread_id`; LangGraph then resumes the run. From the short-term memory page, with its highlight markers removed ([short-term-memory.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/short-term-memory.mdx?plain=1#L73-L88)):

```python
from langchain.agents import create_agent
from langgraph.checkpoint.postgres import PostgresSaver

def get_user_info() -> str:
    """Look up information about the current user."""
    return "No user profile on file."

DB_URI = "postgresql://postgres:postgres@localhost:5432/postgres?sslmode=disable"
with PostgresSaver.from_conn_string(DB_URI) as checkpointer:
    checkpointer.setup() # auto create tables in PostgreSQL
    agent = create_agent(
        "gpt-6.1-sol",
        tools=[get_user_info],
        checkpointer=checkpointer,
    )
```

There is no cap in money or tokens. `ModelCallLimitMiddleware` limits model calls per thread or run, "to prevent infinite loops or excessive costs" ([built-in.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/middleware/built-in.mdx?plain=1#L1561-L1583)), and token usage is reported by a callback, not enforced ([models.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/models.mdx?plain=1#L1905-L1941)).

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

| | LangChain 1.5.2 | Troupekit 0.4 |
|---|---|---|
| Durability | LangGraph checkpoints through a saver package and a `thread_id` | Checkpoint after every step, built in, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | Model-call and tool-call count limits | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | LangSmith ([observability.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/observability.mdx?plain=1#L2)), which needs an account | Own tracer, JSONL and an HTML viewer |
| Evals | The separate `agentevals` package, and LangSmith ([evals.mdx](https://github.com/langchain-ai/docs/blob/ba020fb8603ab6480628cad12ef7605a36f89f21/src/oss/langchain/test/evals.mdx?plain=1#L3)) | Evals on the persona, checked on every run |
| Offline and on-device | `langchain-ollama`, and `ChatLlamaCpp` in `langchain-community` ([llamacpp.py](https://github.com/langchain-ai/langchain-community/blob/7c10a5fa327f6aaaf7c932822a9e5d144891406e/libs/community/langchain_community/chat_models/llamacpp.py#L61)) | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Needs Python 3.11 or newer ([pyproject.toml](https://github.com/langchain-ai/langchain/blob/ced9bdb1a8899516b6c541fc0e19ab5f349aa0ea/libs/langchain_v1/pyproject.toml#L24)) | Compiles into your program |

## Where LangChain is better

Ecosystem. Its docs have more than 100 Python provider pages and 38 chat-model pages at this commit, a ready middleware set for human review, PII, summarization, fallback and call limits, MCP tools, and LangSmith for hosted tracing and evals. Troupekit's ecosystem is small and new.

## Where troupekit is different

Durability and a money cap are part of the agent rather than extra packages and middleware, tracing needs no account, and the whole thing compiles into one program that can also run on a phone.
