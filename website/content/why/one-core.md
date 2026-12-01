---
title: One core
description: One Rust library that builds for servers, desktops, iOS and Android, with Swift, Kotlin and Python bindings over the same core since 0.4.
---

# One core

A Python agent framework needs a Python runtime wherever the agent runs, and a TypeScript one needs Node or a browser. That is fine on a server and hard on a phone. Troupekit is one Rust library: your agent compiles into your program, and its state lives in memory or in one SQLite file. There is no runtime to ship next to it and no server to deploy.

## Where it builds today

CI builds the whole workspace on every pull request for six targets: Linux x86_64 and arm64, macOS, Windows, iOS (`aarch64-apple-ios`) and Android (`aarch64-linux-android`), including a build without the TLS stack and a SQLCipher build for both phones. [Platform support](../reference/platforms.md) lists what each target checks. A build without the TLS stack leaves out `reqwest`, for an app that brings its own HTTP transport.

## Bindings, since 0.4

Since 0.4 an app can call troupekit from Swift and Kotlin, and a script from Python. All three bindings sit over one shared layer, so every language sees the same API:

- [`troupekit-ffi-core`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-ffi-core/Cargo.toml), a binding-neutral API of plain Rust handles, records and host traits;
- [`troupekit-ffi`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-ffi/Cargo.toml), the UniFFI adapter for Swift and Kotlin;
- [`troupekit-py`](https://github.com/ChaoticQubit/troupekit/blob/1ba7709d0c48e78691dcc121e23acc8327c880e7/crates/troupekit-py/Cargo.toml), the PyO3 adapter for Python.

Because there is one core, a fix or a new feature lands once, and the durable runs and a persona's spend limits behave the same from every language. The route policy is Rust only: the bindings have no route API, so a Swift, Kotlin or Python app picks its model when it builds the agent, and plugs in an on-device model through `HostModel`. The bindings are built from source; no SPM, Maven or PyPI package is published yet. Build them from the repository with `cargo xtask build-xcframework`, `cargo xtask build-aar` and `cargo xtask build-wheel`.

## What it does not do

There is no TypeScript, Flutter or React Native binding, and no browser WASM build that CI holds to; those are planned for 2.0 and 3.0 on the [Roadmap](../roadmap.md).
