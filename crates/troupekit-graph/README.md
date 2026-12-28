# troupekit-graph

Check the nodes, edges and typed state of a workflow before running it. This graph stores a greeting in `reply` and then stops.

```sh
cargo add troupekit-graph
```

```rust
use troupekit_graph::Workflow;

let source = r#"
name = "greet"
start = "hello"
[state]
reply = "string"

[[nodes]]
id = "hello"
kind = "agent"
persona = "helper"
prompt = "Say hello."
writes = "reply"

[[nodes]]
id = "done"
kind = "end"

[[edges]]
from = "hello"
to = "done"
"#;
let flow = Workflow::parse("greet.toml", source).unwrap();
assert_eq!(flow.start, "hello");
```

Parsing checks the definition without calling a model. To execute it, supply a `GraphIo` that resolves `helper` and checkpoint the `GraphRun` between steps. Make external tool actions idempotent so a retry can safely repeat them.

[API reference](https://docs.rs/troupekit-graph) · [Workflows](https://troupekit.org/concepts/workflows.html)
