---
title: Benchmarks
description: The benchmark examples of the engine crates and how to run them.
---

# Benchmarks

Before you trust troupekit on a phone or a busy server, you will want numbers from your own hardware. The engine crates ship small benchmark programs as examples, one per hot path: vector search, checkpoint writes, the agent loop, trace points and local generation.

Run each with `--release`, once on a quiet machine and once under a normal working load, and report both. A number from a quiet machine alone is the best case, and your users will not always get it.

## Vector index

```sh
cargo run --release -p troupekit-index --example recall -- 100000
cargo run --release -p troupekit-index --example latency
```

`recall` checks that HNSW finds the right neighbours. It measures recall@10 against brute force on clustered 384-dimension data and asserts that the default `ef_search` reaches 0.95. `latency` measures query latency and memory for the index alone, at 50 000 vectors of 384 dimensions, and prints p50, p99 and heap bytes per index kind and quantization.

## Hybrid search

Search through SQLite, keyword and vector together, has its own guide: [Hybrid search latency](hybrid-latency.md).

## SQLite checkpoints

```sh
cargo run --release -p troupekit-store-sqlite --example bench_checkpoint -- full
```

Every step of a durable run writes a checkpoint, so its cost adds up. This benchmark times checkpoint writes per state size at one durability level, `full` (the default) or `normal`, and prints p50, p99 and max per size, plus the file size.

## Agent loop overhead

```sh
cargo run --release -p troupekit-kit --example kit_loop
cargo run --release -p troupekit-kit --example kit_loop_traced
cargo run --release -p troupekit-kit --example kit_overhead
```

These measure what troupekit itself costs per run, with the model taken out of the picture. `kit_loop` runs a built agent 10 000 times against a scripted model, after a warm-up, and prints the median and p99 in microseconds. `kit_loop_traced` does the same with tracing on, once into a `JsonlSink` file and once into a `MemorySink`. `kit_overhead` compares a run through the `Agent` builder with a direct `AgentRun` on the same persona and prints the median overhead per run.

## Trace points

```sh
cargo run --release -p troupekit-trace --example point_cost
```

Trace points sit in every hot path, so a disabled one must cost close to nothing. This benchmark measures one disabled `trace!` point in three situations: with no tracer, with a live tracer on another category, and with a live tracer on the same category but outside its scope. It also measures one disabled `trace_span!` with `Span::instrument`, and prints the median and spread in nanoseconds per row.

## Local generation

```sh
cargo run --release -p troupekit-local --features llama --example local_bench -- model.gguf
```

```text
usage: local_bench <model.gguf> [--runs N] [--prompt-tokens N] [--gen-tokens N] [--context N]
```

This one measures how fast a GGUF model generates on your machine. Each run makes a cold call and a call that reuses the prompt prefix, at a fixed length with end of text banned, and the program prints a table of medians.

See it tested: [Examples](../tested.md#examples).
