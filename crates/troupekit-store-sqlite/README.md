# troupekit-store-sqlite

Keep checkpoints, logs, blobs, queued jobs and usage in one SQLite file. Select the durability policy before opening the store.

```sh
cargo add troupekit-store-sqlite
```

```rust
use std::path::Path;
use troupekit_store_sqlite::{Durability, SqliteStore};

let options = SqliteStore::builder("runs.db").durability(Durability::Full);
assert_eq!(options.path(), Path::new("runs.db"));
```

Call `options.open().await` from an async function to open or create the database. `Full` is the default. With `Normal`, a power failure can lose recent commits.

Before upgrading a 0.4 database, stop writers and take a consistent backup. The first 0.5 open migrates the schema. Older versions reject the upgraded file.

[API reference](https://docs.rs/troupekit-store-sqlite) · [Agent memory](https://troupekit.org/concepts/memory.html)
