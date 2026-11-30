---
title: On-device models
description: Run an agent on a GGUF model inside your own process with llama.cpp, keep private agents on the device, and let a policy pick device or cloud for each call.
---

# On-device models

A hosted model needs the network, costs money per token and sees your text. A small local model is free and private, and much weaker. Most frameworks make you pick one per agent, or run a model server such as Ollama next to your program. Troupekit runs the model inside your process and lets one agent use both.

## What you get

- **llama.cpp in process.** With the `llama` feature, `LlamaModel::load` opens a GGUF file and `LocalChat` makes it the agent's model client. There is no server to start and no port to open. [Local models and routing](../concepts/local.md) shows the code.
- **A checked model cache.** The local catalog names each model by URL and SHA-256. A download is checked against its hash before it gets its final name, so a half-finished or tampered file is never loaded. In 0.4 the catalog has one row, `smollm2-135m-instruct-q2k`; you can also pass any GGUF file by path.
- **A route policy per call.** Give an agent a cloud `.model(..)` and a `.local(..)`, and a TOML route policy picks the target for each call, from the network state, a daily cloud budget, the battery and the device's heat.
- **Private agents.** `.private(true)` keeps an agent's model requests on the device, fallback included, and `build` refuses a private agent that could leak text another way, such as through a cloud embedder or a judge eval on a cloud model. The rule is also one of the [Bend proofs](proofs.md#the-route-planner).
- **Kill and resume on the device.** With `Storage::sqlite` checkpoints, a local model call that is killed halfway resumes from its checkpoint, the same as a cloud call ([guide](../guides/kill-model-call.md)).

## What it does not do

- A 135M-parameter model is good for short, simple tasks, and it is weak at tool calls: the end-to-end test of a local tool call is skipped for now, because the test model answers in prose instead of calling the tool.
- `.private(true)` does not stop tools. `web_fetch`, `web_search` and HTTP tools still use the network. Give a private agent no network tools.
- The adapters for the on-device models that Apple and Android ship live in the Swift and Kotlin bindings, so a Rust program cannot use them.

## Proof

End-to-end tests on a real GGUF model, in review in pull request #54: [`local_agent_answers_offline`](https://github.com/ChaoticQubit/troupekit/blob/a6144a05859c09183415e648680c28460b8364b8/crates/troupekit-e2e/tests/e2e/offline.rs#L44), [`private_agent_stays_on_device_without_a_key`](https://github.com/ChaoticQubit/troupekit/blob/a6144a05859c09183415e648680c28460b8364b8/crates/troupekit-e2e/tests/e2e/offline.rs#L69), [`route_falls_back_to_local_when_offline`](https://github.com/ChaoticQubit/troupekit/blob/a6144a05859c09183415e648680c28460b8364b8/crates/troupekit-e2e/tests/e2e/offline.rs#L119), [`local_knowledge_agent_answers`](https://github.com/ChaoticQubit/troupekit/blob/a6144a05859c09183415e648680c28460b8364b8/crates/troupekit-e2e/tests/e2e/offline.rs#L241) and [`catalog_model_downloads_and_answers`](https://github.com/ChaoticQubit/troupekit/blob/a6144a05859c09183415e648680c28460b8364b8/crates/troupekit-e2e/tests/e2e/offline.rs#L280).
