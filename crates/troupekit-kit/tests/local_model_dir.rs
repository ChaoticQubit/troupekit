extern crate troupekit_kit as troupekit;

use troupekit::{Agent, KitError};

async fn config_error(agent: Agent) -> String {
    match agent.build().await {
        Err(err @ KitError::Config { .. }) => err.to_string(),
        Err(other) => panic!("expected a Config error, got {other}"),
        Ok(_) => panic!("expected build to fail"),
    }
}

#[test]
fn local_selector_needs_file_or_download() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: this is the only test in its binary, and it sets the variable before it builds the tokio runtime, so no other thread of this binary exists to read the environment.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("TROUPEKIT_MODEL_DIR", dir.path())
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let agent = Agent::new("solo")
        .instructions("Answer.")
        .model("local/smollm2-135m-instruct-q2k");
    let text = runtime.block_on(config_error(agent));
    assert!(text.contains(".download(true)"), "{text}");
    assert!(text.contains("ModelCache::fetch"), "{text}");
}
