//! Repository tooling for troupekit, run as `cargo xtask <command> [args]`.

use std::process::ExitCode;

mod ci;
mod site;
mod walk;

const USAGE: &str = "usage: cargo xtask <command> [args]
website commands:
  convert <content dir> <out dir>   content pages to mdBook source
  samples [root]                    code blocks match their source files
  contrast [root]                   theme text colours pass WCAG AA
  pdf-front [root]                  cover and contents page for the PDF
  pdf-check [root]                  built PDF has cover, contents, bookmarks
  seo <root> [--check]              sitemap.xml, robots.txt, canonical links, agent skills
  workflow-test [root]              docs.yml deploys only released docs
  versions [root]                   docs pin troupekit at major.minor";

/// Dispatches one command. Input: the arguments after `cargo xtask`.
/// Output: the command's exit code, or an error message.
fn run(args: &[String]) -> Result<u8, String> {
    let Some((cmd, rest)) = args.split_first() else {
        return Err(USAGE.into());
    };
    match cmd.as_str() {
        "convert" => site::convert::main(rest),
        "samples" => site::samples::main(rest),
        "contrast" => site::contrast::main(rest),
        "pdf-front" => site::pdf_front::main(rest),
        "pdf-check" => site::pdf_check::main(rest),
        "seo" => site::seo::main(rest),
        "workflow-test" => site::workflow::main(rest),
        "versions" => site::versions::main(rest),
        other => ci::main(other, rest).unwrap_or_else(|| Err(format!("{USAGE}\n{}", ci::USAGE))),
    }
}

/// Runs the command named on the command line. Output: exit 0 on success,
/// the command's own code on a failed check, 1 with a message on an error.
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(1)
        }
    }
}
