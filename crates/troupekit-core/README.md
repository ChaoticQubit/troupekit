# troupekit-core

Use the shared message, event and usage types when writing a model adapter or a store. A plain user turn needs no provider connection.

```sh
cargo add troupekit-core
```

```rust
use troupekit_core::message::{Message, Role};

let question = Message::text(Role::User, "When does the shop open?");
assert_eq!(question.text_content(), "When does the shop open?");
```

Implement `store::CheckpointStore` to save runs outside the process. `inmem::InMemCheckpoints` is useful for tests but loses its contents on restart. The storage traits also cover job queues and usage ledgers.

[API reference](https://docs.rs/troupekit-core) · [Agent memory](https://troupekit.org/concepts/memory.html)
