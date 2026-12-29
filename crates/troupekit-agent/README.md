# troupekit-agent

Validate persona files before loading models or tools. `Persona::parse` accepts a source name for diagnostics and the TOML text to check.

```sh
cargo add troupekit-agent
```

```rust
use troupekit_agent::Persona;

let source = r#"
name = "helper"
display_name = "Helper"
role = "Greets visitors."
goal = "Welcome each visitor."
instructions = "Use a single sentence."
model = "openai/gpt-6-luna"
"#;
let persona = Persona::parse("helper.toml", source).unwrap();
assert_eq!(persona.name, "helper");
```

For a directory of personas, use `PersonaLoader` to resolve names across sources. To run a persona, provide models and tools through `AgentIo` and save the `AgentRun` between steps. Parsing alone makes no model calls.

[API reference](https://docs.rs/troupekit-agent) · [Agents and personas](https://troupekit.org/concepts/agents-and-personas.html)
