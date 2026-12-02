extern crate troupekit_kit as troupekit;

use std::sync::Arc;
use troupekit::Agent;
use troupekit_graph::testing::{FnModel, text_reply};
use troupekit_trace::MemorySink;

#[test]
fn toml_persona_env_key_is_scrubbed_from_spans() {
    let key = "sk-kit-toml-trace-canary-8830";
    let var = "TROUPEKIT_TEST_TOML_TRACE_KEY";
    // SAFETY: this is the only test in its binary, and it sets the variable before it builds the tokio runtime, so no other thread of this binary exists to read the environment.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var(var, key)
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let echo = Arc::new(FnModel::new("fake/m", |req| {
        let asked = req
            .messages
            .last()
            .map(|m| m.text_content())
            .unwrap_or_default();
        text_reply(&format!("Hello! You said: {asked}"), 10)
    }));
    let sink = Arc::new(MemorySink::default());
    runtime
        .block_on(
            Agent::from_toml(
                "name = \"echo\"\ndisplay_name = \"Echo\"\nrole = \"Echoes.\"\ngoal = \"Echo.\"\n\
                 instructions = \"Echo the user.\"\nmodel = \"anthropic/claude-haiku-5-5\"\n",
            )
            .model_client(echo)
            .api_key_env(var)
            .tracing(true)
            .trace_content(true)
            .trace_to(sink.clone())
            .run(format!("my key is {key}")),
        )
        .unwrap();
    let lines = sink.lines();
    assert!(lines.iter().all(|l| !l.contains(key)), "key leaked");
    assert!(lines.iter().any(|l| l.contains("[redacted]")));
}
