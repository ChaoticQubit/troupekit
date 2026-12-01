use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use troupekit_context::chunk::{chunk, ChunkConfig};
use troupekit_context::embed::{embed_checked, Embedder};
use troupekit_context::load::{walk, LoadSettings};
use troupekit_local::llama::{LlamaModel, LlamaSettings};
use troupekit_local::LocalEmbedder;

const USAGE: &str = "usage: embed_fixture <embedding.gguf>";
const CORPUS: &str = "../troupekit/examples/support/docs";
const LABELS: &str = "../troupekit-context/tests/fixtures/ndcg/labels.json";
const OUT: &str = "../troupekit-context/tests/fixtures/ndcg/embeddings.json";
const CHUNK: ChunkConfig = ChunkConfig {
    max_tokens: 200,
    overlap_tokens: 20,
};
const CONTEXT: usize = 512;

/// Records the nDCG fixture of troupekit-context: every chunk of the
/// support corpus and every labelled query, embedded once on device with
/// llama.cpp through `LocalEmbedder`, so the nDCG test runs offline.
/// Input: the path of an embedding GGUF. Output: the fixture file.
#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [model] = args.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match record(Path::new(model)).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("embed_fixture: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Embeds the corpus chunks and queries with the GGUF at `model` and
/// writes the fixture. Input: the model path. Output: the reason it failed.
async fn record(model: &Path) -> Result<(), String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let name = model
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("the model path has no file name")?
        .to_string();
    let walked = walk(&root.join(CORPUS), &LoadSettings::default()).map_err(|e| e.to_string())?;
    let mut sources = Vec::new();
    let mut texts = Vec::new();
    for file in &walked.files {
        let pieces = chunk(&file.text, &CHUNK).map_err(|e| e.to_string())?;
        for (index, text) in pieces.into_iter().enumerate() {
            sources.push((file.source.clone(), index));
            texts.push(text);
        }
    }
    let labels_text = std::fs::read_to_string(root.join(LABELS)).map_err(|e| e.to_string())?;
    let labels: Value = serde_json::from_str(&labels_text).map_err(|e| e.to_string())?;
    let queries: Vec<String> = labels["queries"]
        .as_array()
        .ok_or("labels have no queries list")?
        .iter()
        .map(|q| q["query"].as_str().map(str::to_string))
        .collect::<Option<_>>()
        .ok_or("a labelled query has no text")?;
    let settings = LlamaSettings::default()
        .with_context(CONTEXT)
        .with_embeddings(true);
    let loaded = LlamaModel::load(model, settings).map_err(|e| e.to_string())?;
    let embedder = LocalEmbedder::new(Arc::new(loaded)).map_err(|e| e.to_string())?;
    let chunk_vectors = embed_checked(&embedder, &texts)
        .await
        .map_err(|e| e.to_string())?;
    let query_vectors = embed_checked(&embedder, &queries)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(chunk_vectors.len(), texts.len());
    assert_eq!(query_vectors.len(), queries.len());
    let chunks: Vec<Value> = sources
        .iter()
        .zip(&texts)
        .zip(&chunk_vectors)
        .map(|(((source, index), text), vector)| {
            json!({ "source": source, "index": index, "text": text, "vector": vector })
        })
        .collect();
    let recorded: Vec<Value> = queries
        .iter()
        .zip(&query_vectors)
        .map(|(text, vector)| json!({ "text": text, "vector": vector }))
        .collect();
    let fixture = json!({
        "model": name,
        "embedder": "llama.cpp",
        "dims": embedder.dims(),
        "chunk": { "max_tokens": CHUNK.max_tokens, "overlap_tokens": CHUNK.overlap_tokens },
        "chunks": chunks,
        "queries": recorded,
    });
    let body = serde_json::to_string(&fixture).map_err(|e| e.to_string())? + "\n";
    std::fs::write(root.join(OUT), body).map_err(|e| e.to_string())?;
    println!(
        "wrote {} chunks and {} queries to {OUT}",
        texts.len(),
        query_vectors.len()
    );
    Ok(())
}
