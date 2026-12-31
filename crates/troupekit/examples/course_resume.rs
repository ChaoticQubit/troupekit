use std::error::Error;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use troupekit::ToolContext;
use troupekit::core::ids::RunId;
use troupekit::prelude::*;

const MODE: &str = "COURSE_RESUME_MODE";
const DIR: &str = "COURSE_RESUME_DIR";
const RUN: &str = "COURSE_RESUME_RUN";

/// Returns the folder the parent process made for this run.
/// Input: COURSE_RESUME_DIR. Output: its path.
fn dir() -> PathBuf {
    PathBuf::from(std::env::var_os(DIR).expect("COURSE_RESUME_DIR is set by the parent"))
}

/// Appends the name of a step to steps.log, so the parent can count how
/// often each step ran across both processes. Input: the step name.
fn log(step: &str) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir().join("steps.log"))
        .expect("open steps.log");
    writeln!(file, "{step}").expect("write steps.log");
}

/// Collects notes on the topic. Stands in for a slow, paid step.
#[tool]
fn gather(input: String) -> String {
    log("gather");
    format!("three notes on {input}")
}

/// Condenses the notes. In the crash process it saves the run id and then
/// kills its own process in the middle of the step.
#[tool]
fn condense(notes: String, ctx: ToolContext) -> String {
    log("condense");
    if std::env::var(MODE).as_deref() == Ok("crash") {
        let run_id = ctx.run_id.expect("graph steps carry their run id");
        std::fs::write(dir().join("run-id"), run_id.to_string()).expect("write run-id");
        std::process::abort();
    }
    format!("the gist of {notes}")
}

/// Formats the condensed notes as the final report line.
#[tool]
fn publish(gist: String) -> String {
    log("publish");
    format!("REPORT: {gist}")
}

/// Builds the three-step pipeline with its checkpoints in the SQLite file
/// `db`. Input: the file. Output: the built graph.
async fn pipeline(db: &Path) -> Result<BuiltGraph, KitError> {
    Graph::new("research")
        .step("notes", gather)
        .step("gist", condense)
        .step("report", publish)
        .checkpoints(Storage::sqlite(db))
        .lease_ms(troupekit::MIN_LEASE_MS as i64)
        .build()
        .await
}

/// Runs this program again as a child in `mode`, with the run folder and
/// an optional run id. Input: mode, folder, run id. Output: whether the
/// child exited successfully.
fn child(mode: &str, folder: &Path, run: Option<&str>) -> Result<bool, Box<dyn Error>> {
    let mut command = Command::new(std::env::current_exe()?);
    command.env(MODE, mode).env(DIR, folder);
    if let Some(run) = run {
        command.env(RUN, run);
    }
    Ok(command.status()?.success())
}

/// Parent: starts a child that dies inside the second step, then a second
/// child that resumes the same run, then counts how often each step ran.
/// Children: run or resume the pipeline. Input: none, no key needed.
/// Output: the report and the step counts on stdout; an error exit when
/// a count differs from gather 1, condense 2, publish 1.
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    match std::env::var(MODE).as_deref() {
        Ok("crash") => {
            pipeline(&dir().join("runs.db"))
                .await?
                .run("durable agents")
                .await?;
            Err("the crash child was meant to die in condense".into())
        }
        Ok("resume") => {
            let id = std::env::var(RUN)?;
            let run_id: RunId = serde_json::from_value(serde_json::Value::String(id))?;
            let output = pipeline(&dir().join("runs.db"))
                .await?
                .resume(run_id)
                .await?;
            println!("resumed: {}", output.as_str().unwrap_or_default());
            Ok(())
        }
        _ => {
            let folder = tempfile::tempdir()?;
            let first = child("crash", folder.path(), None)?;
            println!("first process finished cleanly: {first}");
            if first {
                return Err("the crash child exited cleanly instead of dying in condense".into());
            }
            let run = std::fs::read_to_string(folder.path().join("run-id"))?;
            println!("run {run} was left halfway");
            tokio::time::sleep(std::time::Duration::from_millis(troupekit::MIN_LEASE_MS)).await;
            if !child("resume", folder.path(), Some(&run))? {
                return Err("the resume child failed".into());
            }
            let log = std::fs::read_to_string(folder.path().join("steps.log"))?;
            let mut wrong = Vec::new();
            for (step, want) in [("gather", 1), ("condense", 2), ("publish", 1)] {
                let ran = log.lines().filter(|l| *l == step).count();
                println!("{step} ran {ran} time(s)");
                if ran != want {
                    wrong.push(format!("{step} ran {ran} time(s), expected {want}"));
                }
            }
            if !wrong.is_empty() {
                return Err(
                    format!("the resume did not behave as claimed: {}", wrong.join("; ")).into(),
                );
            }
            Ok(())
        }
    }
}
