---
title: Offline support agent
description: The support agent on a local model with the network off. A stub in 0.3.
---

# Offline support agent

The goal of this example is the support agent with the network switched off: a local chat model, a local embedder, and no model or embedder call leaving the device.

> [!NOTE]
> In 0.3, `support_agent_offline` is a stub. It compiles with the `llama` and `knowledge` features and does nothing yet.

```rust
/// Runs the support agent on a local model with the network off.
/// Input: none yet. Output: none yet.
/// This is a stub until the offline example lands.
fn main() {}
```

## What works today

Every piece you need is already in 0.3. You can run a local chat model through `.local(..)` or `LocalChat`, as [Local models and routing](../concepts/local.md) shows. You can embed on the device with `Knowledge::local_embedder(..)` or `on_device_embedder(..)`. And `.private(true)` makes `build` refuse a cloud model, a cloud embedder or a cloud judge. It does not stop tools, so the offline agent gets no web or HTTP tools.

The [Support agent](support-agent.md) guide shows the online version. With its default `hashing:256` embedder, everything except the chat model already runs offline.

See it tested: [Local models](../tested.md#local-models).
