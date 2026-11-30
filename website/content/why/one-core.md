---
title: One core
description: One Rust library that builds for servers, desktops, iOS and Android, with Swift, Kotlin and Python bindings over the same core coming in 0.4.
---

# One core

A Python agent framework needs a Python runtime wherever the agent runs, and a TypeScript one needs Node or a browser. That is fine on a server and hard on a phone. Troupekit is one Rust library: your agent compiles into your program, and its state lives in memory or in one SQLite file. There is no runtime to ship next to it and no server to deploy.

## Where it builds today

CI builds the whole workspace on every pull request for six targets: Linux x86_64 and arm64, macOS, Windows, iOS (`aarch64-apple-ios`) and Android (`aarch64-linux-android`), including a build without the TLS stack and a SQLCipher build for both phones. [Platform support](../reference/platforms.md) lists what each target checks. A build without the TLS stack leaves out `reqwest`, for an app that brings its own HTTP transport.

## Bindings, coming in 0.4

In 0.3 an app cannot call troupekit from Swift or Kotlin yet. The bindings are being built on the 0.4 release branch, all over one shared layer so that every language sees the same API:

- [`troupekit-ffi-core`](https://github.com/ChaoticQubit/troupekit/blob/bee50e4e939f4ef296a98d1a946348edb04a717e/crates/troupekit-ffi-core/Cargo.toml), a binding-neutral API of plain Rust handles, records and host traits;
- [`troupekit-ffi`](https://github.com/ChaoticQubit/troupekit/blob/bee50e4e939f4ef296a98d1a946348edb04a717e/crates/troupekit-ffi/Cargo.toml), the UniFFI adapter for Swift and Kotlin;
- [`troupekit-py`](https://github.com/ChaoticQubit/troupekit/blob/bee50e4e939f4ef296a98d1a946348edb04a717e/crates/troupekit-py/Cargo.toml), the PyO3 adapter for Python.

Because there is one core, a fix or a new feature lands once, and the durable runs, spend limits and route policy behave the same from every language. Until 0.4 ships, this section describes work in progress, not a release.

## What it does not do

There is no TypeScript, Flutter or React Native binding, and no browser WASM build that CI holds to; those are planned for 2.0 and 3.0 on the [Roadmap](../roadmap.md).
