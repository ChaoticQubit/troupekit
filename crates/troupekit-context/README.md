# troupekit-context

Split source text into chunks before embedding it. This example keeps two paragraphs separate and disables overlap.

```sh
cargo add troupekit-context
```

```rust
use troupekit_context::chunk::{ChunkConfig, chunk};

let config = ChunkConfig { max_tokens: 8, overlap_tokens: 0 };
let parts = chunk("First paragraph.\n\nSecond paragraph.", &config).unwrap();
assert_eq!(parts, ["First paragraph.", "Second paragraph."]);
```

The chunker estimates token counts, so leave room for the model’s tokenizer. Keep `overlap_tokens` below `max_tokens`.

Use `memory::Memory` with an embedder and stores for ingestion and retrieval. `tools::KnowledgeKit` exposes searches to an agent.

[API reference](https://docs.rs/troupekit-context) · [Knowledge guide](https://troupekit.org/concepts/knowledge.html)
