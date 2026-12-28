# troupekit-tools

Check tool names when loading your configuration so the registry can accept them later. Letters and digits must be ASCII, and the only punctuation allowed is `_` or `-`.

```sh
cargo add troupekit-tools
```

```rust
use troupekit_tools::valid_tool_name;

assert!(valid_tool_name("order_status"));
assert!(!valid_tool_name("order status"));
```

Use `typed_tool` to turn a Rust handler and its argument type into a tool. `ToolRegistry::register` also checks for duplicate names and compiles the input schema.

The registry validates arguments before dispatch. Your handler still needs to check permissions, such as whether the caller may read the requested order.

[API reference](https://docs.rs/troupekit-tools) · [Tools](https://troupekit.org/concepts/tools.html)
