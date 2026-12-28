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
fn toml_local_model_loads_from_the_cache() {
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
    let persona = Agent::from_toml(
        "name = 'toml'\ndisplay_name = 'Greeter'\nrole = 'Greets visitors.'\n\
         goal = 'Say hello.'\ninstructions = 'Be brief.'\nmodel = 'local/smollm2-135m-instruct-q2k'\n",
    );
    let text = runtime.block_on(config_error(persona));
    assert!(text.contains(".download(true)"), "{text}");
}
