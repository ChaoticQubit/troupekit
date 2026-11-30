---
title: Roadmap
description: What each troupekit release adds, from 0.1 to the 1.0.0 on-device core and beyond.
---

# Roadmap

Troupekit is heading towards one Rust core that runs agents, durable workflows, retrieval, memory, evals and proofs on the device, whether that device is a phone, a desktop, a server or a dev board, and that switches between local and cloud models by policy. Each release adds one capability you can try, and ships with an example that shows it.

## Releases

| Release | Theme | A user can |
|---|---|---|
| 0.1 | Survives a restart | Kill the app mid-run and resume from SQLite. Shipped. |
| 0.2 | Knows your docs | Search local docs by keyword, vector or hybrid, and remember facts. Shipped. |
| 0.3 | Thinks offline | Run on a local GGUF model, or switch to cloud by policy, and trace everything with one flag. Shipped. |
| 0.4 | In your app | Call troupekit from Swift, Kotlin and Python, and use Apple and Android on-device models. This release; the bindings are built from source; no SPM, Maven or PyPI package is published yet. |
| 0.5 | Works in teams | Use team, crew and handoff patterns in TOML, parallel branches with declared reducers, fan-out over lists, and forking a run from any checkpoint. |
| 0.6 | Plugs in anywhere | Use MCP tools, and expose troupekit as an MCP server. |
| 0.7 | Proven | Prove workflow properties with Bend, replay runs deterministically, run evals. |
| 1.0.0 | On-device core | The V1 acceptance criteria met on all six tier-1 targets. |

## After 1.0

The major versions after 1.0 each widen where troupekit reaches:

| Version | Theme | Adds |
|---|---|---|
| 2.0.0 | Breadth | any major provider, server vector store or language, plus A2A and planners |
| 3.0.0 | Edge and embedded | microcontrollers, browsers and NPUs, voice and vision on the device, device and server sync |
| 4.0.0 | Platform | a hosted agent server, a visual studio, a registry, distributed graphs and on-device LoRA |

## Versions

A major version marks one of the 1.0.0 to 4.0.0 milestones, and nothing else. A minor release adds a feature, and a patch release fixes bugs. Until 1.0, the API can change between minor versions.
