---
title: Dependencies
description: Every outside crate troupekit depends on, what it does, which feature pulls it in, why it stays, and how many crates it adds to a build.
---

# Dependencies

This page lists every crate from crates.io that troupekit depends on, what each one does for troupekit, which feature pulls it in, why it stays, and what it costs in crates. Code that is not a Rust crate (C libraries and the binding packages) is listed at the end.

How the numbers are counted:

- A **default build** is the `troupekit` crate with its default features (`kit`, `sqlite`, `reqwest`), compiled for `x86_64-unknown-linux-gnu`.
- **All features** is `troupekit` with `--all-features`. That turns on `postgres`, `knowledge`, `local`, `llama`, `sqlcipher` and `sqlcipher-system` together, which no real build does, so it is an upper bound.
- A count is the number of distinct outside crates in the build. It includes build scripts and proc macros, because they are compiled too. It leaves out dev-dependencies and troupekit's own crates.
- **Added** is the number of crates that leave the build if troupekit stops depending on that one crate. A crate that other outside crates also pull in adds 0. For a crate behind a feature, the number is the difference with the feature on and off.
- **Subtree** is the crate itself plus everything it depends on, counted whether or not other crates share them.

The commands that produce every number are at the foot of the page.

## Totals

| Build | Linux x86_64 | macOS arm64 | Windows x86_64 | Every target |
|---|---|---|---|---|
| `troupekit`, no default features | 61 | 61 | 62 | 65 |
| `troupekit`, default features | 120 | 122 | 120 | 155 |
| `troupekit`, all features | 169 | 173 | 169 | 211 |
| Every crate in the workspace except `xtask`, default features | 189 | 192 | 188 | 232 |
| Every crate in the workspace except `xtask`, all features | 223 | 226 | 223 | 265 |

The "every target" column counts crates for all platforms at once, so it is larger than any single build.

Direct dependencies: a default build of `troupekit` has 12 outside crates as direct dependencies, and 19 with all features. The binding crates add `uniffi` and `pyo3`, which makes 21 across the workspace. On top of these, tests use `tempfile`, and the `xtask` tooling uses `flate2`, `icu_normalizer`, `regex` and `walkdir`. That is 26 outside crates named in all of troupekit's `Cargo.toml` files.

## Overview

Linux x86_64. "Default" is a default build of `troupekit`, "all" is `troupekit` with all features. A dash means the crate is not in that build.

| Crate | Used by | Feature | Added, default | Added, all | Subtree, default / all | Why kept |
|---|---|---|---|---|---|---|
| `serde` | 8 engine crates | always | 2 | 2 | 7 / 7 | Derives reading and writing for every config and record type. |
| `serde_json` | 13 crates | always | 3 | 2 | 5 / 5 | JSON is the wire format of every model provider. |
| `thiserror` | 11 crates | always | 2 | 2 | 6 / 6 | Derives the error types; compile time only. |
| `getrandom` 0.4 | `troupekit-core` | always | 2 | 0 | 3 / 4 | Reads the OS random source for run ids. |
| `async-trait` | 14 crates | always | 1 | 0 | 5 / 5 | Async methods on trait objects; compile time only. |
| `tokio` | 13 crates | always | 0 | 0 | 11 / 11 | The async runtime: tasks, timers, sockets. |
| `toml` | 6 crates | always | 6 | 6 | 7 / 7 | Reads personas, workflows and catalogs. |
| `futures-util` | agent, graph, host | always | 0 | 0 | 5 / 6 | `join_all`, `BoxFuture`, `FutureExt`; replacement planned. |
| `url` | `troupekit-tools` | always | 0 | 0 | 33 / 33 | Parses URLs and hosts for the HTTP and search tools. |
| `percent-encoding` | `troupekit-tools` | always | 0 | 0 | 1 / 1 | One encode call; replacement planned. |
| `reqwest` | providers, tools | `reqwest` (default) | 46 | 22 | 97 / 99 | The HTTP client for hosted models and HTTP tools. |
| `rusqlite` | `troupekit-store-sqlite` | `sqlite` (default) | 7 | 10 | 16 / 19 | The SQLite store, with SQLite compiled in. |
| `tokio-postgres` | `troupekit-store-postgres` | `postgres` | - | 0 | - / 59 | The Postgres protocol client. |
| `tokio-postgres-rustls` | `troupekit-store-postgres` | `postgres` | - | 7 | - / 85 | TLS for the Postgres connection. |
| `deadpool-postgres` | `troupekit-store-postgres` | `postgres` | - | 3 | - / 67 | The Postgres connection pool. |
| `rustls` | `troupekit-store-postgres` | `postgres`, and through `reqwest` | 0 | 0 | 18 / 18 | TLS; already in the build through `reqwest`. |
| `rustls-platform-verifier` | `troupekit-store-postgres` | `postgres`, and through `reqwest` | 0 | 0 | 22 / 22 | Checks server certificates against the OS trust store. |
| `rustls-pki-types` | `troupekit-store-postgres` | `postgres`, and through `reqwest` | 0 | 0 | 2 / 2 | Reads custom CA certificates. |
| `unicode-normalization` | `troupekit-store-postgres` | `postgres` | - | 0 | - / 2 | Splits keywords the way the SQLite store does. |

The `postgres` feature as a whole adds 46 crates to a default build, and removing it from an all-features build removes 46.

The two binding crates are counted on their own, since `troupekit` does not depend on them:

| Crate | Used by | Feature | Build total | Added | Subtree | Why kept |
|---|---|---|---|---|---|---|
| `uniffi` | `troupekit-ffi` | always in that crate | 139 | 19 | 43 | Generates the Swift and Kotlin bindings. |
| `uniffi` with `bindgen` | `troupekit-ffi` | `bindgen` | 171 | 51 | 82 | Adds the binding generator command line. |
| `pyo3` | `troupekit-py` | always in that crate | 127 | 7 | 13 | The Python binding. |

## Each dependency

### serde

Derives serialization for config, records, events and tool arguments in the agent, context, core, graph, kit, local, providers and tools crates. Hand-written readers and writers for every type would be a large amount of code that each new field has to keep in step, and serde is what Rust users expect to find on public types. It adds 2 crates; the rest of its subtree is shared with other crates in the build.

### serde_json

Parses and writes JSON: provider requests and replies, tool arguments that come from the model, stored records. Used by the agent, context, core, ffi-core, graph, host, kit, local, providers, store-conformance, store-postgres, store-sqlite and tools crates. Model output and HTTP bodies come from outside, so the JSON parser sits on a trust boundary; a parser of our own would need the same recursion limit and number handling that serde_json already has. It adds 3 crates.

### thiserror

Derives `Display` and `Error` for the error enums of the agent, context, core, ffi-core, graph, host, index, kit, local, providers and tools crates. It is a small library plus the `thiserror-impl` proc macro; the derive writes the same impls a person would write by hand. Hand-written impls would replace it; the cost of keeping it is 2 crates, and the proc-macro helpers it uses are shared with the other derives.

### getrandom

`troupekit-core` reads 16 random bytes from the OS for each new `RunId` (`crates/troupekit-core/src/ids.rs`). Stable Rust at the minimum version troupekit supports (1.85) has no public API for the OS random source, and a hand-made source would be a security risk. It adds 2 crates in a default build and 0 with all features, where the Postgres client pulls it in too.

### async-trait

Lets traits such as stores, providers, tools and `Transport` have async methods and still be used as `dyn` trait objects. Async functions in traits are part of the language since Rust 1.75, but such traits cannot be used as trait objects, and troupekit relies on trait objects to let users plug in their own stores and providers. Used by the agent, context, core, ffi-core, graph, host, kit, local, providers, store-conformance, store-postgres, store-shard, store-sqlite and tools crates. It is a proc macro and adds 1 crate.

### tokio

The async runtime: tasks, timers, sockets and the sync primitives that runs, budgets and stores use, in the agent, cli, context, core, ffi-core, host, kit, local, providers, store-conformance, store-postgres, store-sqlite and tools crates. A runtime of our own would mean writing a task scheduler, timers and non-blocking sockets for every supported OS, where bugs show up as hangs and lost wakeups; tokio is also what users of troupekit already run, so their code and troupekit share one runtime. It adds 0 crates in a default build because the HTTP stack under `reqwest` depends on it as well.

### toml

Reads persona and workflow files, the provider and search catalogs, and declarative tool configs, in the agent, graph, kit, local, providers and tools crates. TOML is the format troupekit's config is written in, and these files are user input, so the parser has to be exact. It adds 6 crates.

### futures-util

Used for `join_all` and `BoxFuture` in the agent, graph and host crates, and for `FutureExt::now_or_never` in one unit test in `crates/troupekit-graph/src/testing.rs`. It adds 0 crates today because `reqwest`'s HTTP stack depends on it too. Issue #190 replaces it with a small helper of our own.

### url

Parses URLs for the HTTP tool, the search tools and declarative tools, and gives the HTTP tool the host it checks against private, loopback and other blocked addresses before it connects. URL parsing that differs from what the HTTP client does is a known way around such checks, so troupekit uses the same parser `reqwest` uses. It adds 0 crates because `reqwest` depends on it.

### percent-encoding

One call, `utf8_percent_encode`, in `crates/troupekit-tools/src/declarative.rs`. It adds 0 crates because `url` and `reqwest` depend on it. Issue #190 replaces it with a small helper of our own.

### reqwest

The HTTP client behind hosted model providers and the HTTP tools, with HTTP/2 and TLS through rustls. It is the largest dependency: 46 of the 120 crates in a default build leave when the `reqwest` feature is turned off. HTTP/1.1, HTTP/2 and TLS are security-sensitive and large to write and maintain, so troupekit does not write its own. Providers send requests through the `Transport` trait in `troupekit-core`, so a build without the `reqwest` feature can supply another transport.

The TLS crypto provider is aws-lc-rs, which offers the hybrid post-quantum key exchange `X25519MLKEM768`.

### rusqlite

The SQLite store behind durable runs, the usage ledger, memory and vector search. The `bundled` feature compiles SQLite from its C source, so no system SQLite is needed. SQLite itself is C code that troupekit could not replace; the alternative to `rusqlite` is hand-written `unsafe` bindings to the SQLite C API, where a mistake in lifetimes or error codes corrupts memory or data. It adds 7 crates; the `sqlcipher` and `sqlcipher-system` features add the SQLCipher source and, for `sqlcipher`, the OpenSSL source.

### tokio-postgres, tokio-postgres-rustls, deadpool-postgres

The Postgres store (`troupekit-store-postgres`), turned on by the `postgres` feature. It works with Postgres and with services that speak the Postgres protocol, such as Supabase, Neon and RDS. `tokio-postgres` speaks the wire protocol and password authentication, `tokio-postgres-rustls` puts the connection under TLS, and `deadpool-postgres` pools connections. The protocol and its authentication are security-sensitive, so troupekit uses these crates instead of its own client. Together with the TLS crates below they add 46 crates, only when the feature is on. `tokio-postgres` shows 0 added on its own because the other two depend on it.

### rustls, rustls-platform-verifier, rustls-pki-types

The Postgres store sets up TLS itself: with `Tls::Require` it checks the certificate chain and the host name and refuses a server without TLS. `rustls-platform-verifier` checks certificates against the operating system's trust store, and `rustls-pki-types` reads custom CA certificates in PEM form. A default build already has all three through `reqwest`, so they add 0 crates.

### unicode-normalization

The Postgres store splits text into keywords the same way the SQLite store's `unicode61 remove_diacritics 2` tokenizer does: decompose, drop combining marks, lowercase. The decomposition step needs the Unicode tables this crate carries. It adds 0 crates because `tokio-postgres` already pulls it in.

### uniffi

Generates the Swift and Kotlin bindings from `troupekit-ffi`. Without it, troupekit would hand-write a C API plus matching Swift and Kotlin wrappers, and keep the memory and error rules of all three in step by hand for every exported type. It is only in that crate; `troupekit` users never build it. The `bindgen` feature adds the generator's command line, which raises the crates it adds from 19 to 51.

### pyo3

The Python binding in `troupekit-py`. Without it, troupekit would write against the CPython C API by hand, including reference counting and the global interpreter lock, where a mistake crashes the Python process. It is only in that crate and adds 7 crates.

## Tests and tooling

These crates are never part of a troupekit build. Counts are for `xtask` with all features on Linux x86_64, a build of 69 crates.

| Crate | Used by | What for | Added | Subtree |
|---|---|---|---|---|
| `tempfile` | tests of 10 crates, `xtask` | Temporary files and folders | 7 | 9 |
| `regex` | `xtask` | Commit, leak and output checks in CI | 4 | 5 |
| `walkdir` | `xtask` | Walking source folders; replacement planned (#190) | 2 | 2 |
| `flate2` | `xtask` | Reading compressed streams in the docs PDF check | 5 | 6 |
| `icu_normalizer` | `xtask` | Normalizing text in the docs PDF check | 25 | 26 |
| `rusqlite` | `xtask` (`ledger` feature) | The end-to-end spend ledger | 12 | 14 |

`xtask` also uses `serde_json` and `toml`, which are listed above.

## Code that is not a Rust crate

- **SQLite**: compiled from C source by `rusqlite` in every build with the `sqlite` feature.
- **AWS-LC**: the C crypto library under aws-lc-rs, compiled from source in every build with the `reqwest` or `postgres` feature.
- **SQLCipher and OpenSSL**: SQLCipher source with `sqlcipher-system`; SQLCipher and OpenSSL source with `sqlcipher`.
- **llama.cpp**: with the `llama` feature, `troupekit-local` builds llama.cpp with the system `cmake`. `cargo xtask fetch-llama` downloads a pinned source archive and checks its SHA-256 first. The `llama` feature adds no crates.
- **Kotlin**: JNA 5.19.1 and kotlinx-coroutines-core 1.11.0; the Android module adds LiteRT-LM (`litertlm-android` 0.20.0). Tests use JUnit 4.13.2 and kotlin-test.
- **Swift**: the package has no outside dependencies.
- **Python**: the wheel is built with maturin and has no Python dependencies.

## Commands

All counts come from `cargo tree`, which reads `Cargo.lock` and builds nothing. Set the target and define two helpers in a POSIX shell:

```sh
T=x86_64-unknown-linux-gnu
count() { cargo tree -e no-dev --target "$T" --prefix none --format '{p}' "$@" | grep -v '(/' | awk 'NF{print $1, $2}' | sort -u | wc -l; }
sub() { d="$1"; shift; cargo tree -e no-dev --target "$T" --prefix depth --format '{p}' --no-dedupe "$@" | awk -v d="$d" 'BEGIN{n=split(d,q,"@")} match($0,/^[0-9]+/){l=substr($0,1,RLENGTH)+0; $0=substr($0,RLENGTH+1)} f&&l<=s{exit} f{print $1,$2} !f&&$1==q[1]&&(n<2||$2=="v"q[2]){f=1;s=l;print $1,$2}' | sort -u | wc -l; }
```

Totals, with `T` set to `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc` or `all`:

```sh
count -p troupekit --no-default-features
count -p troupekit
count -p troupekit --all-features
count --workspace --exclude xtask
count --workspace --exclude xtask --all-features
```

Direct dependencies, as lines whose parent is a troupekit crate:

```sh
cargo tree -p troupekit -e no-dev --target "$T" --prefix depth --format '{p}' | awk 'match($0,/^[0-9]+/){l=substr($0,1,RLENGTH)+0; r=substr($0,RLENGTH+1); w[l]=(r ~ /\(\//); if(l>0 && w[l-1] && r !~ /\(\//){split(r,a," "); print a[1]}}' | sort -u
```

Added, for a crate that is always on. First list who depends on it. If any line other than a troupekit crate shows up, it adds 0. Otherwise it adds the difference of the two counts. Use `getrandom@0.4.3` for `getrandom`, which has two versions in the build. Add `--all-features` to all three commands for the all-features column.

```sh
cargo tree -p troupekit -e no-dev --target "$T" -i serde --depth 1
count -p troupekit
count -p troupekit --prune serde
```

Added, for a crate behind a feature: the difference of the counts with and without the feature.

```sh
count -p troupekit --no-default-features --features kit,sqlite
count -p troupekit --no-default-features --features kit,reqwest
count -p troupekit --features postgres
count -p troupekit --no-default-features --features kit,sqlite,postgres,knowledge,local,llama,sqlcipher,sqlcipher-system
count -p troupekit --no-default-features --features kit,reqwest,postgres,local,llama
count -p troupekit --no-default-features --features kit,reqwest,sqlite,knowledge,local,llama,sqlcipher,sqlcipher-system
```

The first two are a default build without `reqwest` and without `sqlite`. The third is a default build with `postgres`. The last three are an all-features build without `reqwest`, without `sqlite` (which also drops `knowledge` and both `sqlcipher` features, since they need it) and without `postgres`.

Subtree, with the crate as the first argument, written `name` or `name@version`:

```sh
sub reqwest -p troupekit
sub reqwest -p troupekit --all-features
sub getrandom@0.4.3 -p troupekit
```

Binding crates and tooling use the same helpers with another package:

```sh
count -p troupekit-ffi
count -p troupekit-ffi --prune uniffi
count -p troupekit-ffi --all-features
count -p troupekit-ffi --all-features --prune uniffi
sub uniffi -p troupekit-ffi
count -p troupekit-py
count -p troupekit-py --prune pyo3
sub pyo3 -p troupekit-py
count -p xtask --all-features
count -p xtask --all-features --prune icu_normalizer
sub icu_normalizer -p xtask --all-features
```
