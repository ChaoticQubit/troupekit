---
title: Assertions
description: Troupekit checks its own internal invariants at run time, in release builds too, so a broken invariant stops the program instead of corrupting a run.
---

# Assertions

Most bugs in an agent framework do not crash. A tool step that ran with no calls, a transaction left open in the store, a list of outputs one shorter than its inputs: each of these lets the program carry on with state that is quietly wrong, and you find out three steps later, or after a resume. Troupekit follows the TigerBeetle style here: state what must be true, and stop the moment it is not.

## What it looks like

These are three of the checks in the code. The run state machine refuses a tool step with no calls, and checks that every call got exactly one output:

- `assert!(!calls.is_empty(), "a tool step has at least one call");` in [`run.rs`](https://github.com/ChaoticQubit/troupekit/blob/d60a81aac3c029f039557ae84d07f0504f246af4/crates/troupekit-agent/src/run.rs#L587)
- `assert_eq!(outputs.len(), calls.len());` in [`run.rs`](https://github.com/ChaoticQubit/troupekit/blob/d60a81aac3c029f039557ae84d07f0504f246af4/crates/troupekit-agent/src/run.rs#L623)

The SQLite store checks that no call starts inside a transaction or leaves one open, which is what keeps a checkpoint either fully written or not written at all:

- `assert!(conn.is_autocommit(), "a store call left a transaction open");` in [`lib.rs`](https://github.com/ChaoticQubit/troupekit/blob/d60a81aac3c029f039557ae84d07f0504f246af4/crates/troupekit-store-sqlite/src/lib.rs#L382)

## What it guarantees

- **They run in release builds.** The crates use `assert!`, not `debug_assert!`; the library code has no `debug_assert!` at all. A broken invariant panics in production too, where silent corruption would cost the most.
- **They check internal invariants, not your input.** Bad input, such as a blank law, a missing model or an over-long tool name, comes back as a named error from `build` or the call. An assertion is for a state that the code itself should make impossible.
- **There are many of them.** Counting `assert!`, `assert_eq!` and `assert_ne!` in the library sources before their test modules, release/0.3 at d60a81a has about 280.

## What it does not guarantee

An assertion turns a silent bug into a loud one; it does not remove the bug. A panic stops the step it happens in. Whether it also ends the process depends on your program; either way the last checkpoint was written before that step, so with `Storage::sqlite` checkpoints the run can resume from it like after any other crash ([Durable runs](durable-runs.md)). The number above is a plain text count, not a measure of coverage.
