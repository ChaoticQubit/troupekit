---
title: Platform support
description: Desktop, server and mobile builds tested for Troupekit 0.5.
---

# Platform support

The six targets below use Rust 1.89 or newer and edition 2024. The [CI workflow](https://github.com/ChaoticQubit/troupekit/blob/main/.github/workflows/ci.yml) runs the cross-platform matrix for code changes targeting `main`. Pull requests into a release branch use a smaller set of checks.

The targets, and what CI checks on each beyond the build:

| Target | Runner | Also checked |
|---|---|---|
| `x86_64-unknown-linux-gnu` | `ubuntu-latest` | tests of the changed crates |
| `aarch64-unknown-linux-gnu` | Linux ARM64 | workspace build |
| `aarch64-linux-android` | Linux with the Android NDK | workspace excluding `troupekit-py`, build without the TLS stack and SQLCipher build |
| `x86_64-pc-windows-msvc` | `windows-latest` | the SQLite store smoke tests |
| macOS | macOS | changed-crate tests and the full workspace suite on release PRs |
| `aarch64-apple-ios` | macOS cross build | workspace excluding `troupekit-cli`, `troupekit-py` and `xtask`, build without the TLS stack and SQLCipher build |

A build "without the TLS stack" is `cargo build -p troupekit --no-default-features --features sqlite`. It leaves out `reqwest`, for an app that brings its own HTTP transport.

## Feature-specific jobs

Two features get their own Linux jobs, because they pull in C code. The `llama` job fetches llama.cpp and an embedding GGUF and runs the pooled-embedding test of `troupekit-local`. The `sqlcipher` and `sqlcipher-system` jobs run the SQLite store tests with each feature on.

## Binding jobs

The bindings have their own jobs. The Swift contract tests run on macOS. The Swift package needs Xcode 26.4 or newer (Swift tools version 6.3) and runs on iOS 16 and macOS 13 or newer. The Kotlin contract tests run on the JVM on Linux and macOS, and again on an Android emulator; the Kotlin bindings build with Gradle 9.9.3, Android Gradle plugin 9.5.3 and Kotlin 2.5.0 against Android API 37, need JDK 17 or newer, and run on Android 8.0 (API 26) or newer. An app that uses them needs compileSdk 35 or newer and Kotlin 2.4 or newer. A Python wheel is built and tested with pytest for macOS arm64, Linux x86_64 and aarch64, and Windows x86_64.

> [!NOTE]
> CI builds for iOS and Android, and since 0.4 an app can call troupekit from Swift or Kotlin, and a script from Python. The bindings are built from source; no SPM, Maven or PyPI package is published yet.
