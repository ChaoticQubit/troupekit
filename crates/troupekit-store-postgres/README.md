# troupekit-store-postgres

Share checkpoints, a job queue and a usage ledger across workers backed by one Postgres database. Configure the target database and schema before opening a connection.

```sh
cargo add troupekit-store-postgres
```

```rust
use troupekit_store_postgres::{PgStore, Tls};

let store = PgStore::builder()
    .host("db.example.org")
    .database("workflows")
    .schema("troupekit")
    .tls(Tls::Require);
```

Replace the example host and database. Supply the database user with `user` and a `Secret` with `password`, then call `open().await` on the builder. The first open needs permission to create the storage tables.

The example requires TLS. Keep connection credentials outside the source tree.

[API reference](https://docs.rs/troupekit-store-postgres) · [Workflows](https://troupekit.org/concepts/workflows.html)
