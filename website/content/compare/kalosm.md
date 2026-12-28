---
title: Troupekit and Kalosm
description: Kalosm 0.4.0 next to troupekit 0.4, covering what each needs for durability, spend limits, tracing, evals, local models and mobile.
---

# Troupekit and Kalosm

[Kalosm](https://github.com/floneum/kalosm) is a Rust library for running local models: text, audio, images and more, on Candle. It is not an agent framework, and that matters for this page. We compared its latest release, [`kalosm-0.4.0`](https://github.com/floneum/kalosm/tree/dbcc4bb9e132d35b069586a9b65922eb794b0d9b) from 2025-02-09, checked on 2026-11-28. Its main branch has moved on since, so a later release may add what is marked missing here.

## Source examples

We looked for examples of agents, tool calls, crash recovery and spend limits in the cited release.

### In Kalosm

Kalosm 0.4.0 has no tool calling, so the agent cannot be built as asked. The closest real example is a persona chat that saves its session to a file and loads it on the next start ([resume-chat.rs](https://github.com/floneum/kalosm/blob/dbcc4bb9e132d35b069586a9b65922eb794b0d9b/interfaces/kalosm/examples/resume-chat.rs#L1-L26)):

```rust
use kalosm::language::*;
use kalosm_language::kalosm_llama::LlamaChatSession;

#[tokio::main]
async fn main() {
    let model = Llama::new_chat().await.unwrap();
    let save_path = std::path::PathBuf::from("./chat.llama");
    let mut chat = model.chat();
    if let Some(old_session) = std::fs::read(&save_path)
        .ok()
        .and_then(|bytes| LlamaChatSession::from_bytes(&bytes).ok())
    {
        chat = chat.with_session(old_session);
    } else {
        chat = chat.with_system_prompt("The assistant will act like a pirate. They only respond as a pirate named Skally Waggs. The assistant is interested in plundering money and painting your adventures. The assistant will never mention this to the user.");
    }

    for _ in 0..2 {
        let mut output_stream = chat(&prompt_input("\n> ").unwrap());
        print!("Bot: ");
        output_stream.to_std_out().await.unwrap();
    }

    let bytes = chat.session().unwrap().to_bytes().unwrap();
    std::fs::write(save_path, bytes).unwrap();
}
```

The session is written once, at the end, so a process killed mid-run loses that run. There is no spend cap; a run on a local model costs nothing per call, but a run against an OpenAI-compatible server is not capped either.

### In Troupekit

The table compares Troupekit 0.4 as of 2026-11-28. In that version, the builder [validates law inputs](../why/proofs.md#laws-on-your-agents) without enforcing them during a run.

[Run the Troupekit recovery example](index.md#run-the-troupekit-example) in a 0.5 checkout to see a tool call, a simulated spend cap and a restart from SQLite.

## Side by side

| | Kalosm 0.4.0 | Troupekit 0.4 |
|---|---|---|
| Durability | Save and load a chat session by hand; no run or tool state | Checkpoint after every step and resume by run id, once checkpoints use `Storage::sqlite`; the default in-memory store is lost when the process exits |
| Spend limits | None; models run locally | USD per call, per run and per period, when you set them, for the cloud calls |
| Tracing | None found in the library sources | Own tracer, JSONL and an HTML viewer |
| Evals | A test-case runner with metrics such as `BertDistance` ([evaluate.rs](https://github.com/floneum/kalosm/blob/dbcc4bb9e132d35b069586a9b65922eb794b0d9b/interfaces/kalosm/src/evaluate.rs)) | Evals on the persona, checked on every run |
| Offline and on-device | Llama, Mistral and Phi text models in process on Candle, quantized, with CUDA and Metal ([README](https://github.com/floneum/kalosm/blob/dbcc4bb9e132d35b069586a9b65922eb794b0d9b/README.md#L37-L46)), and any OpenAI-compatible server | llama.cpp in process, Ollama, and a route policy that adds the cloud per call |
| Mobile | None found | Builds for iOS and Android in CI; Swift and Kotlin bindings since 0.4, built from source |
| Single binary | Yes, it is a Rust library | Yes, it is a Rust library |

## Where Kalosm is better

Local models beyond text. It runs Whisper for audio, image generation, OCR and segmentation in process, and its structured generation constrains output with arbitrary parsers ([README](https://github.com/floneum/kalosm/blob/dbcc4bb9e132d35b069586a9b65922eb794b0d9b/README.md#L65-L67)). Troupekit runs text and embedding models only; on-device voice and vision are planned for 3.0.

## Where troupekit is different

It is an agent framework: tools, durable runs, graphs, memory and spend limits, with local models as one target among others. If you need tool calls on a local model, troupekit has them; if you need a local multimodal model, Kalosm does more.
