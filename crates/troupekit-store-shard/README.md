# troupekit-store-shard

Route checkpoints, memory logs, blobs and queued jobs to named stores. A strict directory rejects runs without a tenant and requires a `tenant:<id>:` prefix on log names and blob paths.

```sh
cargo add troupekit-store-shard
```

```rust
use troupekit_store_shard::{Directory, Router};

let directory = Directory::new("directory")
    .tenant("acme", "west")
    .strict();
let router = Router::Directory(directory);
```

Pass shards named `directory` and `west` to `Sharded::open` with the router. Call `assign(run_id, "acme").await` on the store before saving a run for that tenant. Keep the mapping stable while runs are active. Changing a route does not migrate existing data.

Use a separate usage ledger. Shared workers must configure both `Runner::ledger_for(sharded.tenant_ledgers(ledger))` and `Runner::limits_for`. Keep checkpoint writes under host control and keep ledger hold IDs private. Routing alone cannot enforce spending limits.

[API reference](https://docs.rs/troupekit-store-shard) · [Workflows](https://troupekit.org/concepts/workflows.html)
