/// The keys this crate's manifest sets at the start of a line, such as
/// dependency and feature names. Output: the trimmed key of each line.
fn manifest_keys() -> Vec<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let text = std::fs::read_to_string(path).expect("Cargo.toml reads");
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, _)| key.trim().to_string())
        .collect()
}

#[test]
fn context_pulls_in_no_onnx_runtime() {
    let keys = manifest_keys();
    assert!(!keys.is_empty(), "the manifest has keys");
    for gone in ["fastembed", "tokenizers", "ort", "onnx"] {
        assert!(
            !keys.iter().any(|k| k == gone),
            "Cargo.toml sets `{gone}`; embed with troupekit-local's LocalEmbedder or HttpEmbedder"
        );
    }
}
