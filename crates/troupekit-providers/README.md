# troupekit-providers

Look up a model’s configured price before creating a client. A selector combines the vendor and model names from the catalog.

```sh
cargo add troupekit-providers
```

```rust
use troupekit_providers::{BUILTIN_CATALOG, Catalog};

let catalog = Catalog::load(BUILTIN_CATALOG).unwrap();
let price = catalog.price("openai/gpt-6-luna").unwrap();
println!("{price:?}");
```

This reads bundled data locally. Check your provider’s rates before relying on it for a budget.

With the default `reqwest` feature, use `Catalog::connect` with provider credentials for live calls. Use `connect_with` to supply your own transport.

[API reference](https://docs.rs/troupekit-providers) · [Model catalog](https://troupekit.org/concepts/models.html)
