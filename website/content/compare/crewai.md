---
title: Troupekit and CrewAI
description: CrewAI 1.15.45 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and CrewAI

[CrewAI](https://github.com/crewAIInc/crewAI) is a Python framework for role-based crews of agents and event-driven flows. We compared `crewai` at [`1.15.45`](https://github.com/crewAIInc/crewAI/tree/29311aeb08c5ec0079d95d1fad05f3b227518f52), checked on 2026-11-28, with the docs versioned inside its repository at that tag.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In CrewAI

The persona is `role`, `goal` and `backstory`; this example from the agents page sets the first two ([agents.mdx](https://github.com/crewAIInc/crewAI/blob/29311aeb08c5ec0079d95d1fad05f3b227518f52/docs/v1.15.45/en/concepts/agents.mdx?plain=1#L557-L572)):

```python
from crewai import Agent
from crewai_tools import SerperDevTool

# Create an agent
researcher = Agent(
    role="AI Technology Researcher",
    goal="Research the latest AI developments",
    tools=[SerperDevTool()],
    verbose=True
)

# Use kickoff() to interact directly with the agent
result = researcher.kickoff("What are the latest developments in language models?")

# Access the raw response
print(result.raw)
```

For a kill and resume, `checkpoint=True` on a crew writes a JSON checkpoint per finished task, and a restore skips completed tasks ([checkpointing.mdx](https://github.com/crewAIInc/crewAI/blob/29311aeb08c5ec0079d95d1fad05f3b227518f52/docs/v1.15.45/en/concepts/checkpointing.mdx?plain=1#L31-L42)). The task that was running starts again, unless you choose the finer `llm_call_completed` setting. From the tutorial ([checkpointing.mdx](https://github.com/crewAIInc/crewAI/blob/29311aeb08c5ec0079d95d1fad05f3b227518f52/docs/v1.15.45/en/concepts/checkpointing.mdx?plain=1#L91-L122)):

```python
from crewai import Agent, Crew, Task

researcher = Agent(role="Researcher", goal="Research", backstory="Expert")
writer = Agent(role="Writer", goal="Write", backstory="Expert")

crew = Crew(
    agents=[researcher, writer],
    tasks=[
        Task(description="Research AI trends", agent=researcher, expected_output="bullets"),
        Task(description="Write a summary", agent=writer, expected_output="paragraph"),
    ],
    checkpoint=True,
)
```

```python
from crewai import CheckpointConfig

result = crew.kickoff(
    from_checkpoint=CheckpointConfig(
        restore_from="./.checkpoints/<timestamp>_<uuid>.json",
    ),
)
```

There is no cap in money or tokens. An agent has `max_iter` (20 by default), `max_rpm` and `max_execution_time` ([agents.mdx](https://github.com/crewAIInc/crewAI/blob/29311aeb08c5ec0079d95d1fad05f3b227518f52/docs/v1.15.45/en/concepts/agents.mdx?plain=1#L49-L51)), and token usage is reported after the run.

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | CrewAI 1.15.45 | Troupekit 0.4 |
|---|---|---|
| Durability | A JSON or SQLite checkpoint per finished task by default, or per model call | Checkpoint after every step, each model call and each batch of tool calls, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None; iteration, rate and time caps | USD per call, per run and per period, when you set them; checked before each call |
| Tracing | CrewAI AMP, which needs an account and `crewai login` ([tracing.mdx](https://github.com/crewAIInc/crewAI/blob/29311aeb08c5ec0079d95d1fad05f3b227518f52/docs/v1.15.45/en/observability/tracing.mdx?plain=1#L12-L24)) | Own tracer, JSONL and an HTML viewer |
| Evals | `crewai test` runs a crew and scores it; "For now, the only provider available is OpenAI" ([testing.mdx](https://github.com/crewAIInc/crewAI/blob/29311aeb08c5ec0079d95d1fad05f3b227518f52/docs/v1.15.45/en/concepts/testing.mdx?plain=1#L14)) | Evals on the persona, checked on every run |
| Offline and on-device | Ollama ([llms.mdx](https://github.com/crewAIInc/crewAI/blob/29311aeb08c5ec0079d95d1fad05f3b227518f52/docs/v1.15.45/en/concepts/llms.mdx?plain=1#L966-L975)); no in-process model found | llama.cpp in process, Ollama, and a route policy per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Needs Python 3.10 to 3.13 ([pyproject.toml](https://github.com/crewAIInc/crewAI/blob/29311aeb08c5ec0079d95d1fad05f3b227518f52/lib/crewai/pyproject.toml#L9)) | Compiles into your program |

## Where CrewAI is better

Role-based crews out of the box, with delegation, sequential and hierarchical processes, MCP tools and 86 tool pages in its docs at this tag, and crash resume with no database to set up. Troupekit's crew and team patterns come in 0.5.

## Where troupekit is different

With `Storage::sqlite` checkpoints, the checkpoint is per step rather than per task, so less work repeats after a kill, and a money cap you set is checked before every call. Tracing needs no account, and the model can run in the same process.
