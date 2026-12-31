# troupekit-index

Find the nearest vector by exact search. Each vector has an integer ID and must match the dimension supplied to `new_index`.

```sh
cargo add troupekit-index
```

```rust
use troupekit_index::{IndexKind, Quantization, new_index};

let mut index = new_index(&IndexKind::BruteForce, 3, Quantization::F32).unwrap();
index.insert(1, &[1.0, 0.0, 0.0]).unwrap();
index.insert(2, &[0.0, 1.0, 0.0]).unwrap();
let hits = index.search(&[0.9, 0.1, 0.0], 1, None).unwrap();
assert_eq!(hits[0].id, 1);
```

Choose HNSW when approximate results are acceptable. Both indexes operate in memory. To reopen one, persist the vectors and the pages from `take_changes`, then pass them back to `restore`. The [SQLite store](https://docs.rs/troupekit-store-sqlite) handles this for named indexes.

[API reference](https://docs.rs/troupekit-index) · [Knowledge guide](https://troupekit.org/concepts/knowledge.html)
