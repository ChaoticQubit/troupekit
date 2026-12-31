# troupekit-ffi-core

Implement a language binding using shared agent and graph handles, plain records and stable error codes. Clone a cancellation token before handing work to the runtime.

```sh
cargo add troupekit-ffi-core
```

```rust
use troupekit_ffi_core::CancelToken;

let caller = CancelToken::new();
let worker = caller.clone();
caller.cancel();
assert!(worker.is_cancelled());
```

Both handles observe the same cancellation request. Pass the token to the operation that should stop. Map `FfiError` by `ErrorCode` at the language boundary so callers can handle failures without parsing messages.

For Swift or Kotlin, use the wrappers in [`troupekit-ffi`](https://docs.rs/troupekit-ffi).

[API reference](https://docs.rs/troupekit-ffi-core) · [Installation](https://troupekit.org/install.html)
