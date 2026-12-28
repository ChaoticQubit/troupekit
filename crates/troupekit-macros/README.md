# troupekit-macros

Declare an agent factory with `#[agent]` or expose a function as a tool with `#[tool]`. Install the public `troupekit` crate because both attributes generate paths under `::troupekit`.

```sh
cargo add troupekit
```

```rust
use troupekit::agent;

#[agent(model = "openai/gpt-6-luna", instructions = "Answer in one sentence.")]
fn helper() {}

let draft = helper().max_turns(2);
```

`helper()` returns an agent builder. The example limits the number of turns without sending a request. You can override the builder’s model or attach storage before calling `run`.

[API reference](https://docs.rs/troupekit-macros) · [Tools](https://troupekit.org/concepts/tools.html)
