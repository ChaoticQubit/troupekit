//! The `troupekit` binary: `ingest` a folder into a SQLite vector index,
//! view a `trace` file as a tree and timeline or an HTML page, or read the
//! process-wide log with `logs`.
//!
//! Install it with `cargo install troupekit-cli`; programs use the
//! `troupekit` crate instead. The binary has no features.
//!
//! Exit codes: 0 success, 1 a failed run or failed files, 2 bad usage.
//!
//! # Examples
//!
//! ```text
//! troupekit ingest docs --embedder hashing:256
//! troupekit trace run.jsonl --html
//! troupekit logs --level warn --follow
//! ```

mod args;
mod logs;
mod trace;

use std::io::IsTerminal;
use std::process::ExitCode;

use args::{Command, EmbedderChoice, IngestArgs, Kind, Quant};
use troupekit::context::chunk::ChunkConfig;
use troupekit::context::embed::{Embedder, HashingEmbedder};
use troupekit::core::secret::Secret;
use troupekit::knowledge::{IngestReport, IngestSettings, ingest_dir};
use troupekit::{HnswParams, IndexKind, Quantization, SqliteStore, VectorSettings};
use troupekit_providers::{BUILTIN_CATALOG, Catalog, CatalogError};

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let call = match args::command(&argv) {
        Ok(Command::Ingest(call)) => call,
        Ok(Command::Trace(call)) => return trace_main(&call),
        Ok(Command::Logs(call)) => return logs_main(&call),
        Err(message) => {
            eprintln!("troupekit: {message}");
            eprintln!("{}", args::USAGE);
            eprintln!("{}", args::TRACE_USAGE);
            eprintln!("{}", args::LOGS_USAGE);
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("troupekit: cannot start the async runtime: {e}");
            return ExitCode::from(1);
        }
    };
    match runtime.block_on(run(&call)) {
        Ok(report) => {
            println!("{}", summary(&call, &report));
            for (path, why) in &report.failed {
                eprintln!("failed: {path}: {why}");
            }
            if report.failed.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(message) => {
            eprintln!("troupekit: {message}");
            ExitCode::from(1)
        }
    }
}

/// Runs `troupekit trace` and maps the result to an exit code:
/// 0 after printing the tree or writing the page, 1 on a read or write error.
fn trace_main(call: &args::TraceArgs) -> ExitCode {
    match trace::run(call, std::io::stdout().is_terminal()) {
        Ok(text) => {
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("troupekit: {message}");
            ExitCode::from(1)
        }
    }
}

/// Runs `troupekit logs` and maps the result to an exit code:
/// 0 after printing, 1 when there is no log or it cannot be read.
fn logs_main(call: &args::LogsArgs) -> ExitCode {
    match logs::run(call) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("troupekit: {message}");
            ExitCode::from(1)
        }
    }
}

/// Formats the one summary line printed to stdout after an ingest, with
/// every count in a fixed order so scripts and tests can match it.
fn summary(call: &IngestArgs, r: &IngestReport) -> String {
    format!(
        "ingested {} into {} index {}: {} added, {} replaced, {} unchanged, {} failed, {} chunks, {} unsupported, {} symlinks skipped, {} removed",
        call.dir.display(),
        call.db.display(),
        call.index,
        r.added,
        r.replaced,
        r.skipped,
        r.failed.len(),
        r.chunks,
        r.unsupported,
        r.symlinks,
        r.removed
    )
}

/// Builds the embedder the call names. `hashing:<dims>` needs nothing;
/// a `vendor/model` row reads its key from the variable named by
/// `--key-env`. An error message never holds the key.
fn embedder(call: &IngestArgs) -> Result<Box<dyn Embedder>, String> {
    let selector = match &call.embedder {
        EmbedderChoice::Hashing(dims) => return Ok(Box::new(HashingEmbedder::new(*dims))),
        EmbedderChoice::Catalog(selector) => selector,
    };
    let text = match &call.catalog {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read catalog {}: {e}", path.display()))?,
        None => BUILTIN_CATALOG.to_owned(),
    };
    let catalog = Catalog::load(&text).map_err(|e| format!("catalog: {e}"))?;
    let key = match std::env::var(&call.key_env) {
        Ok(value) if !value.is_empty() => Some(Secret::new(value).map_err(|_| {
            format!(
                "environment variable {} does not hold a usable key",
                call.key_env
            )
        })?),
        _ => None,
    };
    match catalog.embedder(selector, key) {
        Ok(e) => Ok(Box::new(e)),
        Err(e @ CatalogError::MissingKey(_)) => Err(format!(
            "{e}: set the environment variable {}",
            call.key_env
        )),
        Err(e) => Err(e.to_string()),
    }
}

/// Runs one ingest: builds the embedder and checks the chunk settings
/// before touching the store, opens the store and the named index, then
/// ingests the folder. Fails with a message for a run that could not
/// start.
async fn run(call: &IngestArgs) -> Result<IngestReport, String> {
    let embedder = embedder(call)?;
    let kind = match call.kind {
        Kind::Brute => IndexKind::BruteForce,
        Kind::Hnsw => IndexKind::Hnsw(HnswParams::default()),
    };
    let quantization = match call.quant {
        Quant::F32 => Quantization::F32,
        Quant::F16 => Quantization::F16,
        Quant::I8 => Quantization::I8,
    };
    let mut ingest = IngestSettings::default()
        .with_scope(call.scope.clone())
        .with_allow_remove_all(call.allow_remove_all);
    if let Some(percent) = call.max_remove_share {
        ingest = ingest.with_max_remove_share(percent);
    }
    if call.chunk_tokens.is_some() || call.overlap_tokens.is_some() {
        let base = ingest.chunk();
        let chunk = ChunkConfig {
            max_tokens: call.chunk_tokens.unwrap_or(base.max_tokens),
            overlap_tokens: call.overlap_tokens.unwrap_or(base.overlap_tokens),
        };
        if chunk.overlap_tokens >= chunk.max_tokens {
            return Err(format!(
                "--overlap-tokens {} must be below the chunk size {}",
                chunk.overlap_tokens, chunk.max_tokens
            ));
        }
        ingest = ingest.with_chunk(chunk);
    }
    let store = SqliteStore::open(&call.db)
        .await
        .map_err(|e| format!("cannot open {}: {e}", call.db.display()))?;
    let mut settings = VectorSettings::new(embedder.dims())
        .with_kind(kind)
        .with_quantization(quantization);
    if let Some(id) = embedder.id() {
        settings = settings.with_embedder(id);
    }
    let vectors = store
        .vectors(&call.index, settings)
        .await
        .map_err(|e| format!("index {}: {e}", call.index))?;
    let report = ingest_dir(&vectors, embedder.as_ref(), &call.dir, &ingest)
        .await
        .map_err(|e| format!("ingest of {}: {e}", call.dir.display()))?;
    Ok(report)
}
