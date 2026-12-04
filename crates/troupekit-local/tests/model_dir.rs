use std::sync::Arc;
use troupekit_local::ModelCache;

#[test]
fn model_dir_variable_sets_the_default_folder() {
    let dir = tempfile::tempdir().expect("tempdir");
    // SAFETY: this is the only test in its binary and it starts no thread, so no other thread of this binary exists to read the environment.
    unsafe { std::env::set_var("TROUPEKIT_MODEL_DIR", dir.path()) };
    let cache = ModelCache::default_dir().expect("default");
    // SAFETY: this is the only test in its binary and it starts no thread, so no other thread of this binary exists to read the environment.
    unsafe { std::env::remove_var("TROUPEKIT_MODEL_DIR") };
    assert_eq!(cache.dir(), dir.path());
    let _shared: Arc<ModelCache> = Arc::new(cache);
}
