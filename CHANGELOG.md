# Changelog

All notable changes to troupekit are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]
## [0.3.2](https://github.com/ChaoticQubit/troupekit/compare/v0.3.1...v0.3.2) - 2026-11-29

### Fixed

- Clear the warnings the warnings-as-errors gate exposed
- Clear the clippy lints from the second warnings-as-errors run
- Keep FnTool::new returning Arc<dyn Tool> under an expect
- Name the public API break in the FnTool::new expect reason
- Clear the clippy lints from the fourth warnings-as-errors run
## [0.3.1](https://github.com/ChaoticQubit/troupekit/compare/v0.3.0...v0.3.1) - 2026-11-28

### Fixed

- Skip the native llama build on docs.rs
- Publish context without its dev store and pin the tag commit
- Ship the built-in catalog inside the crates that read it

### Added

- Every crate is published on crates.io with a homepage and docs.rs settings.
- Prebuilt `troupekit` command-line archives for Linux (x86_64, arm64), macOS (arm64) and Windows (x86_64), with SHA-256 checksums, build attestations and a CycloneDX SBOM on each GitHub Release; `cargo binstall troupekit-cli` installs them.
- Contributing guide, code of conduct, security policy, issue and pull request templates.

### Fixed

- The built-in provider and search catalogs ship inside the crates that read them, so the published crates build on their own.
- docs.rs builds `troupekit-local` with the `llama` feature without compiling llama.cpp.

## [0.3.0](https://github.com/ChaoticQubit/troupekit/compare/v0.2.0...v0.3.0) - 2026-11-27 - Thinks offline

### Added

- On-device models through llama.cpp: `LocalModel`, `LlamaModel` and `LocalChat` behind the `llama` feature, local embeddings behind `embed`.
- A local model catalog and download cache that checks each file's SHA-256.
- Tool calls and structured output for local models through grammars built from JSON Schema.
- Routing between cloud and on-device models by policy, network and device state, with private routes that never leave the device.
- Seven new `#[agent]` keys for routing, privacy and on-device models.
- Tracing: spans for agent steps, model and tool calls, graph steps, jobs, store, index, knowledge and memory, with secrets redacted before any sink.
- One tracing switch on `Agent` and `Graph`, and trace keys in persona and workflow TOML.
- `troupekit trace` prints a trace as a tree or writes a self-contained HTML timeline.
- The `troupekit` crate re-exports the kit, trace and local modules.

### Changed

- llama.cpp is pinned by commit instead of tag.

### Fixed

- Local models: streamed text is held until the confidence check passes, the end-of-text token is left out of the confidence mean, and a fixed-length run that cannot fit is refused before prefill.
- Local models: a model call from its own token callback is refused instead of deadlocking.
- Local models: embeddings use the width the context writes, and a model whose embedding and output widths differ is refused.
- Local models: template control tokens are refused and local tool calls are numbered.
- Grammars: literals compare by JSON Schema equality, integer bounds are exact, and only single-token `$defs` pointers resolve.
- Cached models are named by id and digest, a failed download leaves no part file, and the built-in local catalog ships inside the crate.
- llama.cpp builds link a C++ runtime on FreeBSD, OpenBSD and NetBSD.
- A route's daily cloud spend is kept in the agent's ledger, and a knowledge embedder file loads with embeddings on.
- Context limits apply on every route target.
- Trace span fields are bounded, and point events get a minimal interval in the timeline.

### Security

- The default HTTP transport no longer follows redirects, so an API key is never sent to another host.
- Trace URLs drop user info, including URLs with extra slashes or leading whitespace.
- Error text and ledger error detail stay out of traces recorded without content.
- Overlapping secrets are all redacted from trace records.
- Private and local-only routes never ask for cloud credentials.

## [0.2.0](https://github.com/ChaoticQubit/troupekit/compare/v0.1.0...v0.2.0) - 2026-11-26 - Knows your docs

### Added

- `troupekit-index`: exact brute-force search with f16 and i8 quantization, and an HNSW index with filtered search, removals and on-disk pages.
- The SQLite store keeps named vector indexes and BM25 keyword search in the store file.
- Embedding models in the provider catalog and `HttpEmbedder` behind the `embeddings` feature.
- Knowledge: a bounded folder walk for text, Markdown and HTML, hybrid retrieval with reciprocal-rank fusion, and session summaries.
- `ingest_dir` and the `knowledge` feature, with a support-agent example.
- `troupekit ingest` loads a folder into a knowledge scope from the command line.
- `troupekit-kit` and `troupekit-macros`: the `Agent` builder, tools as functions or `#[tool]`, `#[agent]`, and the `Graph` builder for agent and function pipelines.
- Memory and knowledge one-liners on `Agent` and `#[agent]`; the knowledge embedder defaults to the agent's vendor.
- `Graph::ledger` sets one spend ledger for a whole graph.

### Changed

- `ingest_dir` moved to `troupekit_kit::knowledge`.
- `Neighbor` is `#[non_exhaustive]` and is built with `Neighbor::new`.
- `BruteForce::new` is crate-private.

### Fixed

- HNSW: removals repair links through inbound neighbours, the removal count is persisted and reset when an index empties, equal-similarity nodes stay linked, and a re-inserted id clears its pending page delete.
- Quantized i8 components stay finite.
- The store reads the index generation and the hits in one snapshot, publishes a rebuilt generation only after commit, and refuses records whose id another source owns.
- Ingest re-reads files when the origin or chunk settings change, removes sources of deleted files, and fails the kit build when knowledge files fail to ingest.
- `troupekit ingest` checks chunk settings before it opens the store.
- Graphs: each agent keeps its own model binding, one agent name with two prices is refused, a tool is shared only when it is the same instance, and a run with a changed workflow is not resumed.
- Graphs: a `RetryAt` deadline is waited out in full, and a step whose argument cannot take text is refused.
- `#[tool]`: parameters no longer bind to the generated unit struct, `Self` works in tool bodies, and the tool name stays callable inside them.

### Security

- API keys are redacted from embedding error text.
- Deleted chunks are overwritten with SQLite secure delete, on by default, and removed HNSW vectors are dropped at once.
- The folder walk skips non-regular files, refuses a file swapped after the check, and cannot hang on a FIFO.
- An ingest that would wipe or mostly empty a scope is refused.
- An agent's spend limits and ledger are no longer dropped inside a graph.
- Cosine scores are computed in f64, so large vectors cannot score NaN and rank first, and the HNSW search no longer panics on a stateful filter.

## [0.1.0](https://github.com/ChaoticQubit/troupekit/releases/tag/v0.1.0) - 2026-11-25 - Survives a restart

### Added

- troupekit: persona agents, graph workflows and tools.
- `troupekit-store-sqlite`: a durable store with checkpoints (history and prune), a memory log, blobs, a usage ledger and a job queue with lease tokens.
- Optional SQLCipher encryption for the store file.
- The `troupekit` facade crate with `Troupe::builder`.
- `StepStarted` events name the persona.
- `reqwest` is an optional default feature, passed up through agent, graph and host.

### Changed

- `Lease`, `JobState`, `JobQueue` and `UsageLedger` moved into `troupekit-core`.

### Fixed

- The store file is created on every platform, Windows included, before it is opened.
- `fullfsync` is set under `Durability::Full`, and `checkpoint_fullfsync` stays on under `Durability::Normal`.
- The lease clock is read after the write lock is held.
- A message or checkpoint state too deep to read back is refused when written.
- A dangling symlink path returns an error instead of a panic.
- An HTTP timeout is reported as a timeout, not a network error.

### Security

- A versioned SQLite file without the troupekit application id is refused before it is opened for writing.
