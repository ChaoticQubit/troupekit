# Changelog

All notable changes to troupekit are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]
## [0.4.7](https://github.com/ChaoticQubit/troupekit/compare/v0.4.6...v0.4.7) - 2026-12-12

### Changed

- Poll only the woken futures in join_all

### Fixed

- End a run span failed when the run is dropped early
- Record the error kind on a failed job span
## [0.4.6](https://github.com/ChaoticQubit/troupekit/compare/v0.4.4...v0.4.6) - 2026-12-10

### Fixed

- Keep error text out of traces with content off and scrub a value only up to its cut
## [0.4.4](https://github.com/ChaoticQubit/troupekit/compare/v0.4.3...v0.4.4) - 2026-12-09

### Changed

- Encode a declarative path segment without percent-encoding
- Replace futures-util with an own join_all and BoxFuture

### Fixed

- Charge Anthropic cache writes at the write rate
- Price huge Anthropic cache writes without wrapping below the count
- Write the trace spans of streamed agent and graph runs
- Open the root span of a streamed run before its setup
- Restore versioned dev-dependencies and publish them in phases
## [0.4.3](https://github.com/ChaoticQubit/troupekit/compare/v0.4.2...v0.4.3) - 2026-12-02

### Changed

- Make migrate's lock-free path text-identical to 0.5
- Name the parked spend snapshot type

### Fixed

- Open a file that has usage_op without the write lock
- Skip the migration lock on a file at the latest version
- Keep record-once ops for the hold retention, as holds are
- Read parked route spend under the reservation lock again
- Bill a priced host model's failed call at the request bound
- Return the reply's own usage from a plain retry or fallback call
- Write held route spend per hold, at most once
- Park a reused hold id's spend as loose spend
- Bill a request whose send failed after it may have left at its bound
- Mark the llama.cpp extern blocks unsafe for edition 2024
- Run the model-dir env test in its own test binary
- Move the tk_llama shim to the llama_batch_ext API
- List tk_decode_batch's -1 cases in its doc
- Say tk_ctx_n_batch is capped only with causal attention
- Hold a route's cloud call in the spend store across processes
- Bill a failed call of any model at least its bound
- Release a cancelled route call's store hold on drop
- Link every crate to the docs site as its homepage
- Read a route file without blocking on a named pipe (#104)
- Refuse one named local agent with two sampling settings in a graph (#105)
- Refuse a graph agent node whose persona turns on tracing (#151)
- Give each env-setting kit test its own test binary
- Add UsageLedger::record_once with a record default
- Embed unchanged files again after the embedder changes
- Record a call's cost and end its hold as one ledger step
- Take the settle turn on the ledger a kept hold was admitted on
- Assert a run's kept holds share one admission ledger
- Record an op once per key and keep usage_op on a version 3 file
- Refuse a record-once op outside 1 to 512 chars before any write
- Record a hold-less owed cost once per saved step
- Keep an owed entry's index when a step is cut inside its settle
- Take the next step after settle_owed's settle returns
- Build with Swift tools 6.3 on Xcode 26 until Xcode 27 links aws-lc
## [0.4.2](https://github.com/ChaoticQubit/troupekit/compare/v0.4.1...v0.4.2) - 2026-12-02

### Fixed

- End a hold whose caller stopped waiting
- Pass join_failed without a closure
- Claim a run in this process before stepping it (#136)
- Budget a routed call for its targets' extra calls
- Tell a budget pause held by another call from a spent cap
- Bound a capped admission by the ledger's admission timeout (#86)
- Pin a stale read as held and say a held pause can clear
## [0.4.1](https://github.com/ChaoticQubit/troupekit/compare/v0.4.0...v0.4.1) - 2026-12-01

### Fixed

- Start a hold's expiry when its write runs
- Keep reported usage for an error the provider declares
- Bill the search allowance on failed metered and routed calls
- Bill an accepted unary reply with no stop at the bound
- Bill a declared unary error the usage its body reported
- Stop retrying a route refused by the daily cloud cap
- Bound the spend estimate's input at one token per byte
- Bill an accepted reply that is cut off at its bound
- Hold a call's worst case in the store so other processes see it
- Hold a route's daily cloud cap at the input bound
- Keep a call's hold and cost until the ledger records it
## [0.4.0](https://github.com/ChaoticQubit/troupekit/compare/v0.3.2...v0.4.0) - 2026-11-30

### Added

- Load agents from persona TOML
- Start runs early and resume them in bounded windows
- Graph events, start and bounded resume windows
- Stream an agent run's events through a bounded buffer
- Stream graph runs through the same bounded buffer
- Name the catalog vendor of an agent's model for the neutral layer
- Name an agent's model selector for the neutral layer
- Add model_client, transport and events keys to #[agent]
- K24 Knowledge::allow_remove_all forwards to the ingest guard
- Parse a RunId from the text it displays

### Changed

- Share RunStream behind &self for concurrent readers

### Fixed

- Evaluate the category once in trace macros
- Scrub trace names before the cut, refuse tracers built inside a sink, guard sink flushes
- Keep field names unique after redaction and the cut
- Check existing files before appending, keep the marker inside the file limit, stop on a failed write, cap memory sink bytes
- Bound viewer memory, validate JSON numbers and whole headers, mark partial and combined traces, cap rows before formatting, measure labels in columns
- Open an appended trace already over its byte limit stopped
- Redact malformed URL authorities, trace the HTTP tool path as content
- Keep relative URL paths out of the trace url field
- Never lower FTS5 secure-delete for other handles
- B4 B5 B6 B7 CK20 preflight, log length, timeout, history bytes
- Q30 vector open rollback, query checks, combining marks, crash test
- Wait for a concurrent first open instead of failing
- Read the store header in one snapshot
- Keep the later offline start on out-of-order failures
- Reread spend across midnight, recheck the cap before a remote fallback, trace fallback and spend only when real (CR4 CR5 CR6 CR7)
- Redact the API key from HTTP status error text
- Reserve an in-flight remote call's worst-case cost against the daily cap (S8 L1)
- Check the daily cap against the spend total under the reservation lock
- Park a routed charge before waiting on the admission lock
- Read parked and written route spend as one observation
- Finish a route spend write and its removal in one task
- Redact the API key before the error detail is cut
- Redact the API key from every failed HTTP model call
- Redact a key that re-forms a match without panicking
- Leave one waiting route spend write when a read holds the ledger
- Route a private request without reading remote spend
- Read parked route spend after the reservations at admission
- Resolve llama source override, watch the whole checkout, skip empty compiler vars
- Number a local tool call above the highest kept local id
- Refuse a local tool call that repeats a member
- Fix(local): clear lock poison, cap every rendered prompt, keep split UTF-8, honour callback stops
The token stream moves to llama/text.rs so its tests run without the
llama feature.
- Fix(local): bound oneOf checks, share literals behind $ref, validate type lists
- type lists are checked whole before a const or enum literal
- oneOf checks its length first, compares literals by canonical set,
  caps enum at 1024 values and reads anyOf/oneOf children as a union
- a $ref that resolves to a literal becomes one shared rule, and
  required names are a set
- Fix(local): hash a cached model once per process before trusting it
A cache hit needed only the declared size, so any same-size file in
the model folder was loaded into llama.cpp. path() now checks the
SHA-256 on first use and remembers the verified file's identity.
- Fix(local): embed with the pooling the model declares
An embedding load keeps the GGUF's pooling and reads the pooled
sequence vector for mean, CLS and last pooling; a model with no
pooling still averages its token rows, and rank pooling is refused.
Chat-only loads keep pooling off.
- Follow https redirects when downloading a catalog model
- Build tool grammars for the knowledge and memory tools
- Fix(local): read a tool call after a leading think block
A thinking model such as Qwen3 opens every reply with a
<think>...</think> block, empty under /no_think. The Auto tool grammar
let a reply start with '<' on its plain-text branch, so the whole reply,
the call JSON after the block included, was free text, and parse_reply
saw a call only when the reply started with '{'. No local tool ran on
the Qwen3 test model.

The tool grammar now lets every branch follow one optional think block
and the plain-text branch can no longer open with '<', so a call after
the block is still held to its schema. parse_reply drops one closed
leading think block on a tool turn before it looks for a call, and the
stream gate waits while a think block is open, then decides on what
follows it, so a call after the block streams no text and a text answer
streams without the block. A turn without tools is unchanged.

Tests (written to fail before the fix, run on CI):
tools::a_leading_think_block_is_not_the_answer,
tools::every_branch_may_follow_one_think_block,
chat::a_think_block_before_a_call_still_calls_the_tool,
chat::a_think_block_before_text_is_left_out_of_the_answer; the text
branch assertion in tools::required_mode_has_no_text_branch follows the
new rule.
- Fix(local): send tool results as tool_response blocks
On the Qwen3 test model a local tool run never finished: after each tool
result the model called the tool again until max_turns (e2e run
46229694455, three rows). The kit rendered a tool result as a user turn
reading "Tool output, JSON encoded: {call_id, content, is_error}".

The chat template in the pinned GGUF (unsloth/Qwen3-0.6B-GGUF rev
50968a4, tokenizer.chat_template) renders a tool message as a user turn
holding exactly "<tool_response>\n...\n</tool_response>", and it treats
any user turn not wrapped that way as the latest query. So every tool
result reached the model as a new question, not as the answer to its
call.

LocalChat now renders each tool result in that form, one block per
result in one user turn, as the template does for consecutive tool
messages. A failed call's content starts with "error: ", and a closing
tag inside tool output is escaped so a tool cannot end its block early.
The tool prompt says results arrive in that block and to call again only
when the results lack something. In the GGUF vocabulary <tool_response>
and </tool_response> are user-defined tokens (type 4), so the
control-token guard, which refuses only control tokens such as
<|im_start|>, lets them through.

Tests (run on CI): chat::tool_results_render_as_tool_response_blocks;
chat::renders_messages_through_template now asserts the exact tool turn
instead of the old call_id text.
- Fix(local): refuse a reply cut off inside its think block
A local reply that ended inside its <think> block, or that the output
cap cut before any answer text or inside a tool call, became a
successful answer holding the raw reasoning. LocalChat now refuses it
with a non-retryable Decode error naming the tokens used and the cap,
since a seeded run would repeat the same cut. A capped reply with
answer text after a closed think block stays Ok with stop MaxTokens,
like a cloud max_tokens stop.

The leading think block is now stripped on every turn, not only turns
with tools, and the stream gate holds it back on every turn too.

The e2e twins max_turns row runs at max_tokens 512 and its tool result
ends with /no_think, since Qwen3 reads the soft switch from the latest
user turn and a tool result is rendered as one. Local rows without the
switch gain it in their instructions.
- Tell TOML agents apart in graphs and refuse instructions_file
- Read instructions_file beside a persona file instead of panicking
- Key graph agents by their TOML persona name
- Refuse a run whose retries are used up before stepping it
- Type a typed TOML agent's graph state by its [output] table
- Keep the run id on execution errors
- Abort the run when a pending finish future is dropped
- Keep the run id on graph store failures
- Scrub the key of a TOML persona agent from traces
- Explicit client runs a local selector without the local feature, empty name is a config error before a local load (CR10 CR11)
- Keep route spend in the Storage::sqlite file by default (CRR35 S8)
- Private agent refuses network tools at build, tools report uses_network
- Fix(kit): report a finished graph run before the resume_for budget
The window loop checked the budget before the run's state, so a done,
failed or waiting graph run resumed with a spent or zero budget came back
as Pending forever. A settled run now takes its one no-op step whatever
the budget and returns Done, Failed or Paused.
- Fix(kit): read a TOML persona's model when loading the on-device model
load_local read only .model(..), so a TOML persona with
model = "local/<id>" never loaded its on-device model, and a TOML
persona with a cloud model plus .local(..) became local only, its model
overwritten by the local id. load_local now reads the same selector as
the rest of the build: .model(..), else the TOML model.
- K10 law files read once and bounded, drive-relative paths resolved
- Fix(kit): skip the saved retry timer when no wait is left
A successful run on a Tokio runtime built without enable_time() panicked
because finish built tokio::time::sleep(Duration::ZERO) before the first
step. finish now sleeps only when a saved retry wait is left, as
resume_for already does. Test: a run on a current-thread runtime with no
timer finishes.
- Fix(kit,e2e): pin on-device sampling with Agent::local_settings
The on-device e2e rows flipped from run to run because none pinned
sampling: .local(..) built its LocalChat with default settings, so every
local row sampled at temperature 0.7, and the agent sends no temperature
of its own. The sampler itself is sound: temperature 0 builds a greedy
chain and the seed reaches the dist sampler.

Agent::local_settings(LocalChatSettings) now sets the settings of the
.local(..) chat model. Every local e2e row, the durable and workflow
local helpers and the turn-limit row run greedy with a fixed seed and
a 1024-token cap so a think block can close, and each assert prints the
full outcome and the model turns.

Unit tests: the kit passes the settings to the device sampler,
LocalChat passes the default temperature and seed to GenParams, and the
llama backend repeats a reply for the same input and seed, across a
reused prefix and a second load.
- Check a law path without blocking on a named pipe
- Fix(kit): let a cancelled stream finish and bill its step in flight
cancel, a dropped finish future and a dropped RunStream used to abort the
run task inside the model call, so the provider billed a call that never
reached run usage, the ledger or the daily cap, and resume sent it again.
They now set a stop flag that the agent and graph loops check between
steps and during retry waits. The step in flight finishes, is billed and
saved, and the run then ends Cancelled.
- Fix(ffi-core): stop a dropped caller's run without losing its billed step
runtime::spawn detached its task when the caller dropped the future, so
a cancelled Swift Task, Kotlin coroutine or Python wait left the run
calling the model until max_turns or the budget stopped it. It now holds
an abort guard. The kit run, resume and resume_for paths of agents and
graphs run their loop on their own task and turn a dropped caller into a
stop at the next step boundary, so the abort never loses a call the
provider already billed. Python waits check for signals every 100 ms, and
the async agent run goes through a stream that is cancelled when the
awaiting task is.
- Use is_multiple_of for the law file size check
- Mark the tool span failed when the tool returns an error result
- K12 graph resume tightens limits like agent resume
- Keep the store-sqlite dev-dependency in the published manifest
- Q30 fact caps race-free and whole facts in the preamble
- Q41 CK12 no-follow open on Windows, FIFO test on known targets
- K16 memory without knowledge needs no placeholder vector index
- Pass removal overrides through troupekit ingest
- Keyboard-operable viewer, tree walks filtered parents, events stay in view, --only and trailing flags work with --html
- Count retries in the run so the cap holds across windows
- Refuse checkpoint trace paths outside the working folder, require .jsonl trace files
- Keep content in nested and runner scopes only when the host and the spec both allow it
- Fix(kit): save the retry wait so the next resume_for window honors it
resume_for returned Pending when a retry wait would pass the budget, but
the wait lived only in the call, so the next window stepped at once and
ignored the provider's Retry-After. The run now carries retry_at_ms in
its checkpoint; resume_for and resume wait out what is left of it, capped
at the longest retry wait.
- K12 resume keeps the retry budget, checks the agent, tightens limits
- Bill each call at the target that served it, keep and retry a failed spend write (E2E2 CRR36)
- Bill a routed call at the target that served it
- Write parked spend on the next read with one writer, cap a reservation at the daily cap, bill-at-served-target unit test on default features (CRR36 E2E2 S8)
- Saturate usage totals and type the host callback failure
- Bill failed calls that reported usage (S8 L1)
- Bill a retried call as the sum of its priced tries
- Bill a routed target at its declared price per try
- Bill host model failures and budget the emulated-tool repair
- Leave a zero retry count out of the checkpoint again
- Reserve a call's worst case under the period caps at admission
- Hold nothing for a zero cost estimate so its release never panics
- Read in-flight reservations before the ledger total at admission
- Take the admission lock per ledger, not for the whole process
- Refuse a call whose reservation would overflow the cap sum
- Keep the cap reservation inside the agent crate and describe it as the estimate
- Charge a key shared by the scope and user caps once per call
- Re-export the kit run types and the tools crate
- Re-export the tools crate and LocalChoice
- Give the offline course agent room to finish its thinking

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
