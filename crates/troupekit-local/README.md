# troupekit-local

Check which on-device model fits a RAM budget before downloading weights. `pick` takes the device class and a budget in bytes.

```sh
cargo add troupekit-local
```

```rust
use troupekit_local::{DeviceClass, LocalCatalog};

let catalog = LocalCatalog::builtin();
let budget = 64 * 1024 * 1024 * 1024;
if let Some(model) = catalog.pick(DeviceClass::Desktop, budget) {
    println!("{}", model.id());
}
```

The lookup reads the built-in catalog. It returns `None` if no model fits. Use `ModelCache` to download and verify weights separately.

Implement `LocalModel` for a blocking inference engine, or enable `llama` to use llama.cpp. For a source build, set `TROUPEKIT_LLAMA_SRC` to a llama.cpp checkout and provide CMake and a C++ compiler. For a prebuilt `libllama` and `tk_llama`, set `TROUPEKIT_LLAMA_LIB_DIR` to their directory.

[API reference](https://docs.rs/troupekit-local) · [Local models](https://troupekit.org/concepts/local.html)
