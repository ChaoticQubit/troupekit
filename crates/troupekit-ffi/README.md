# troupekit-ffi

Build Swift and Kotlin bindings from the UniFFI exports in this crate. Rust integration tests can read the version of the linked library.

```sh
cargo add troupekit-ffi
```

```rust
let version = troupekit_ffi::version();
assert!(!version.is_empty());
```

For an app, run the command for your platform from a checkout of the [repository](https://github.com/ChaoticQubit/troupekit). Use `cargo xtask build-xcframework` for iOS or `cargo xtask build-aar` for Android. Each build needs its platform toolchain.

The default features enable SQLite, HTTP requests and knowledge retrieval. Enable `bindgen` to build the `uniffi-bindgen` executable when generating wrappers yourself.

[API reference](https://docs.rs/troupekit-ffi) · [Installation](https://troupekit.org/install.html)
