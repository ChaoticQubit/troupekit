extern crate troupekit_kit as troupekit;

use std::sync::Arc;
use troupekit::Agent;
use troupekit_core::error::{ProviderError, ProviderErrorKind};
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
    for model in ["anthropic/claude-haiku-5-5", "fast"] {
        runtime.block_on(key_is_removed(model, key, var));
    }
}

async fn key_is_removed(model: &str, key: &'static str, var: &str) {
    let agent = |client: FnModel| {
        Agent::from_toml(format!(
            "name = \"echo\"\ndisplay_name = \"Echo\"\nrole = \"Echoes.\"\ngoal = \"Echo.\"\n\
             instructions = \"Echo the user.\"\nmodel = \"{model}\"\n"
        ))
        .model_client(Arc::new(client))
        .api_key_env(var)
        .retries(0)
    };
    let echo = FnModel::new("fake/m", |req| {
        let asked = req.messages.last().map(|m| m.text_content());
        let asked = asked.unwrap_or_default();
        text_reply(&format!("Hello! You said: {asked}"), 10)
    });
    let sink = Arc::new(MemorySink::default());
    let traced = agent(echo)
        .tracing(true)
        .trace_content(true)
        .trace_to(sink.clone());
    traced.run(format!("my key is {key}")).await.unwrap();
    let lines = sink.lines();
    assert!(
        lines.iter().all(|l| !l.contains(key)),
        "{model}: key leaked"
    );
    assert!(lines.iter().any(|l| l.contains("[redacted]")), "{model}");

    let refusing = FnModel::new("fake/m", move |_| {
        let message = format!("Incorrect API key provided: {key}");
        Err(ProviderError::new(ProviderErrorKind::Auth, message))
    });
    let said = agent(refusing).run("hi").await.unwrap_err().to_string();
    assert!(said.contains("[redacted]"), "{model}: {said}");
}
