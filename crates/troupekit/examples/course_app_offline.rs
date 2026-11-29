use std::error::Error;
use std::path::{Path, PathBuf};
use troupekit::prelude::*;

const CATALOG_MODEL: &str = "smollm2-135m-instruct-q2k";

/// Finds the help article that shares the most words with the question,
/// in plain Rust with no model and no network, and returns the question
/// with that article for the next step.
#[tool]
fn lookup(input: String) -> Result<String, String> {
    let docs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/support/docs");
    let words: Vec<String> = input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 3)
        .map(str::to_lowercase)
        .collect();
    let mut best: Option<(usize, String)> = None;
    for entry in std::fs::read_dir(&docs).map_err(|e| e.to_string())? {
        let text = std::fs::read_to_string(entry.map_err(|e| e.to_string())?.path())
            .map_err(|e| e.to_string())?;
        let lower = text.to_lowercase();
        let score = words.iter().filter(|w| lower.contains(w.as_str())).count();
        if best.as_ref().map_or(true, |(top, _)| score > *top) {
            best = Some((score, text));
        }
    }
    let (_, article) = best.ok_or("the help folder is empty")?;
    Ok(format!("Question: {input}\n\nHelp article:\n{article}"))
}

/// Builds the assistant: a lookup step in plain Rust, then a private
/// agent on a GGUF model on this device. Input: a GGUF file, or none to
/// use the catalog model, downloaded once. Output: the built graph.
async fn assistant(gguf: Option<&Path>) -> Result<BuiltGraph, KitError> {
    let answer = Agent::new("pocket")
        .instructions("Answer the question in two sentences, using only the help article.")
        .private(true)
        .max_turns(2)
        .max_tokens(1024);
    let answer = match gguf {
        Some(file) => answer.local(file.to_path_buf()),
        None => answer.local(CATALOG_MODEL).download(true),
    };
    Graph::new("pocket")
        .step("lookup", lookup)
        .agent("answer", answer)
        .build()
        .await
}

/// Answers one question with the model on this device. With no GGUF file
/// given, the catalog model is downloaded once and then read from the cache.
/// Input: TROUPEKIT_TEST_GGUF or nothing, and an optional question.
/// Output: the answer on stdout.
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let gguf = std::env::var_os("TROUPEKIT_TEST_GGUF").map(PathBuf::from);
    let question = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let question = if question.trim().is_empty() {
        "How long do I have to return an item?".to_string()
    } else {
        question
    };
    let graph = assistant(gguf.as_deref()).await?;
    let output = graph.run(question).await?;
    println!("{}", output.as_str().unwrap_or_default());
    Ok(())
}
