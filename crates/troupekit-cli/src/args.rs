use std::path::PathBuf;

use troupekit_trace::{Level, Trace, TraceSet};

/// Usage line printed for any bad call, with exit code 2.
/// Lists every flag; the key is read from the variable named by
/// `--key-env`, never from a flag.
pub const USAGE: &str = "usage: troupekit ingest <dir> [--db FILE] [--index NAME] [--scope NAME] --embedder SELECTOR [--catalog FILE] [--key-env VAR] [--chunk-tokens N] [--overlap-tokens N] [--kind brute|hnsw] [--quant f32|f16|i8] [--max-remove-share PERCENT] [--allow-remove-all]";

/// Usage line of `troupekit trace`, printed after `USAGE` for a bad call.
/// `--html` without a value writes `<file>.html` next to the trace.
pub const TRACE_USAGE: &str =
    "usage: troupekit trace <file> [--html [OUT]] [--only CATS] [--no-color]";

/// Usage line of `troupekit logs`, printed after `TRACE_USAGE` for a bad
/// call. `PATH` is a log folder or file, else `TROUPEKIT_LOG_DIR`, else
/// `./logs`.
pub const LOGS_USAGE: &str =
    "usage: troupekit logs [PATH] [--level error|warn|info|debug] [--follow]";

const MAX_DIMS: usize = 65_536;
const MAX_TOKENS: usize = 1_000_000;

/// Which embedder the ingest uses.
/// `Hashing` is the offline embedder with its dimension; `Catalog`
/// names a `vendor/model` embedding row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedderChoice {
    Hashing(usize),
    Catalog(String),
}

/// Index kind chosen with `--kind`. Default `Brute` (S41).
/// `Hnsw` uses the default HNSW params.
/// Mapped to the index crate's `IndexKind` by the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Brute,
    Hnsw,
}

/// In-memory vector format chosen with `--quant`. Default `F32` (S41).
/// The file always keeps f32; this only changes memory.
/// Mapped to the index crate's `Quantization` by the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quant {
    F32,
    F16,
    I8,
}

/// A parsed `troupekit ingest` call with every default applied.
/// Built only by `parse`; the runner reads the fields.
/// `chunk_tokens`, `overlap_tokens` and `max_remove_share` are `None`
/// for the library default; `allow_remove_all` is off unless given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestArgs {
    pub dir: PathBuf,
    pub db: PathBuf,
    pub index: String,
    pub scope: String,
    pub embedder: EmbedderChoice,
    pub catalog: Option<PathBuf>,
    pub key_env: String,
    pub chunk_tokens: Option<usize>,
    pub overlap_tokens: Option<usize>,
    pub kind: Kind,
    pub quant: Quant,
    pub max_remove_share: Option<u8>,
    pub allow_remove_all: bool,
}

fn number(flag: &str, value: &str, max: usize) -> Result<usize, String> {
    match value.parse::<usize>() {
        Ok(n) if n <= max => Ok(n),
        _ => Err(format!(
            "{flag} needs a whole number up to {max}, got {value:?}"
        )),
    }
}

fn embedder(value: &str) -> Result<EmbedderChoice, String> {
    if let Some(dims) = value.strip_prefix("hashing:") {
        let d = number("--embedder hashing:<dims>", dims, MAX_DIMS)?;
        if d == 0 {
            return Err("--embedder hashing:<dims> needs dims above 0".into());
        }
        return Ok(EmbedderChoice::Hashing(d));
    }
    match value.split_once('/') {
        Some((v, m)) if !v.is_empty() && !m.is_empty() => {
            Ok(EmbedderChoice::Catalog(value.to_owned()))
        }
        _ => Err(format!(
            "--embedder must be vendor/model or hashing:<dims>, got {value:?}"
        )),
    }
}

/// Parses the arguments after the program name, such as
/// `["ingest", "docs", "--embedder", "hashing:256"]`, into the call with
/// defaults, or a message for exit code 2.
pub fn parse(args: &[String]) -> Result<IngestArgs, String> {
    let mut it = args.iter();
    match it.next().map(String::as_str) {
        Some("ingest") => {}
        Some(other) => return Err(format!("unknown command {other:?}")),
        None => return Err("missing command".into()),
    }
    let mut dir = None;
    let mut db = None;
    let mut index = None;
    let mut scope = None;
    let mut chosen = None;
    let mut catalog = None;
    let mut key_env = None;
    let mut chunk_tokens = None;
    let mut overlap_tokens = None;
    let mut kind = None;
    let mut quant = None;
    let mut max_remove_share = None;
    let mut allow_remove_all = false;
    while let Some(arg) = it.next() {
        if !arg.starts_with("--") {
            if dir.replace(PathBuf::from(arg)).is_some() {
                return Err(format!("unexpected argument {arg:?}"));
            }
            continue;
        }
        if arg == "--allow-remove-all" {
            if allow_remove_all {
                return Err(format!("{arg} given twice"));
            }
            allow_remove_all = true;
            continue;
        }
        let value = it.next().ok_or_else(|| format!("{arg} needs a value"))?;
        let repeated = match arg.as_str() {
            "--db" => db.replace(PathBuf::from(value)).is_some(),
            "--index" => index.replace(value.clone()).is_some(),
            "--scope" => scope.replace(value.clone()).is_some(),
            "--embedder" => chosen.replace(embedder(value)?).is_some(),
            "--catalog" => catalog.replace(PathBuf::from(value)).is_some(),
            "--key-env" => key_env.replace(value.clone()).is_some(),
            "--chunk-tokens" => {
                let n = number(arg, value, MAX_TOKENS)?;
                if n == 0 {
                    return Err("--chunk-tokens needs a number above 0".into());
                }
                chunk_tokens.replace(n).is_some()
            }
            "--overlap-tokens" => overlap_tokens
                .replace(number(arg, value, MAX_TOKENS)?)
                .is_some(),
            "--max-remove-share" => {
                let percent = u8::try_from(number(arg, value, 100)?).expect("at most 100");
                max_remove_share.replace(percent).is_some()
            }
            "--kind" => kind
                .replace(match value.as_str() {
                    "brute" => Kind::Brute,
                    "hnsw" => Kind::Hnsw,
                    _ => return Err(format!("--kind must be brute or hnsw, got {value:?}")),
                })
                .is_some(),
            "--quant" => quant
                .replace(match value.as_str() {
                    "f32" => Quant::F32,
                    "f16" => Quant::F16,
                    "i8" => Quant::I8,
                    _ => return Err(format!("--quant must be f32, f16 or i8, got {value:?}")),
                })
                .is_some(),
            _ => return Err(format!("unknown flag {arg}")),
        };
        if repeated {
            return Err(format!("{arg} given twice"));
        }
    }
    let key_env = key_env.unwrap_or_else(|| "TROUPEKIT_EMBED_KEY".into());
    if key_env.is_empty() {
        return Err("--key-env needs a variable name".into());
    }
    Ok(IngestArgs {
        dir: dir.ok_or("missing <dir>")?,
        db: db.unwrap_or_else(|| PathBuf::from("./troupekit.db")),
        index: index.unwrap_or_else(|| "docs".into()),
        scope: scope.unwrap_or_else(|| "docs".into()),
        embedder: chosen.ok_or("missing --embedder")?,
        catalog,
        key_env,
        chunk_tokens,
        overlap_tokens,
        kind: kind.unwrap_or(Kind::Brute),
        quant: quant.unwrap_or(Quant::F32),
        max_remove_share,
        allow_remove_all,
    })
}

/// A parsed `troupekit trace` call. `html` is the page to write, or
/// `None` to print the tree; `color` is false after `--no-color`, and the
/// runner also turns it off when stdout is not a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceArgs {
    pub file: PathBuf,
    pub html: Option<PathBuf>,
    pub only: TraceSet,
    pub color: bool,
}

/// A parsed `troupekit logs` call. `path` is `None` for the default folder;
/// `level` is the least severe level shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsArgs {
    pub path: Option<PathBuf>,
    pub level: Level,
    pub follow: bool,
}

/// One parsed command line: `ingest` exactly as `parse` returns it, `trace`
/// or `logs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Ingest(IngestArgs),
    Trace(TraceArgs),
    Logs(LogsArgs),
}

/// Parses the arguments after the program name, such as
/// `["trace", "run.jsonl", "--html"]`, into a command, or a message for
/// exit code 2. Anything but `trace` goes to `parse`.
pub fn command(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("trace") => trace(&args[1..]).map(Command::Trace),
        Some("logs") => logs(&args[1..]).map(Command::Logs),
        _ => parse(args).map(Command::Ingest),
    }
}

fn logs(args: &[String]) -> Result<LogsArgs, String> {
    let mut it = args.iter();
    let mut path = None;
    let mut level = None;
    let mut follow = false;
    while let Some(arg) = it.next() {
        let repeated = match arg.as_str() {
            "--follow" => std::mem::replace(&mut follow, true),
            "--level" => {
                let value = it.next().ok_or("--level needs a value")?;
                let parsed: Level = value.parse().map_err(|_| {
                    format!("--level must be error, warn, info or debug, got {value:?}")
                })?;
                level.replace(parsed).is_some()
            }
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            _ if path.is_some() => return Err(format!("unexpected argument {arg:?}")),
            _ => path.replace(PathBuf::from(arg)).is_some(),
        };
        if repeated {
            return Err(format!("{arg} given twice"));
        }
    }
    Ok(LogsArgs {
        path,
        level: level.unwrap_or(Level::Info),
        follow,
    })
}

fn categories(value: &str) -> Result<TraceSet, String> {
    let names: Vec<&str> = value.split(',').collect();
    if names.len() > Trace::ALL.len() {
        return Err(format!("--only takes at most {} names", Trace::ALL.len()));
    }
    let mut only = TraceSet::none();
    for name in names {
        only = only.with(name.parse::<Trace>().map_err(|e| format!("--only: {e}"))?);
    }
    assert!(!only.is_empty());
    Ok(only)
}

/// Reports whether an input operand follows `from`: an argument that is
/// not a flag and not the value of `--only`. Lets `--html` know whether
/// the next path is its output or the input file.
/// Scans the trace arguments from index `from`.
fn operand_after(args: &[String], from: usize) -> bool {
    let mut i = from;
    while i < args.len() {
        match args[i].as_str() {
            "--only" => i += 2,
            flag if flag.starts_with("--") => i += 1,
            _ => return true,
        }
    }
    false
}

fn trace(args: &[String]) -> Result<TraceArgs, String> {
    let mut file = None;
    let mut html: Option<Option<PathBuf>> = None;
    let mut only = None;
    let mut color = true;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        let repeated = match arg {
            "--html" => {
                let out = args
                    .get(i)
                    .filter(|next| !next.starts_with("--"))
                    .map(PathBuf::from);
                let takes_value = out.is_some() && (file.is_some() || operand_after(args, i + 1));
                if takes_value {
                    i += 1;
                    html.replace(out).is_some()
                } else {
                    html.replace(None).is_some()
                }
            }
            "--only" => {
                let value = args.get(i).ok_or("--only needs a value")?;
                i += 1;
                only.replace(categories(value)?).is_some()
            }
            "--no-color" => !std::mem::replace(&mut color, false),
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            path => file.replace(PathBuf::from(path)).is_some(),
        };
        if repeated {
            return Err(format!("{arg} given twice"));
        }
    }
    let file: PathBuf = file.ok_or("missing <file>")?;
    let html = html.map(|out| out.unwrap_or_else(|| file.with_extension("html")));
    Ok(TraceArgs {
        file,
        html,
        only: only.unwrap_or(TraceSet::all()),
        color,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_all_flags_and_defaults() {
        let a = parse(&args(&["ingest", "docs", "--embedder", "hashing:256"])).unwrap();
        assert_eq!(
            a,
            IngestArgs {
                dir: "docs".into(),
                db: "./troupekit.db".into(),
                index: "docs".into(),
                scope: "docs".into(),
                embedder: EmbedderChoice::Hashing(256),
                catalog: None,
                key_env: "TROUPEKIT_EMBED_KEY".into(),
                chunk_tokens: None,
                overlap_tokens: None,
                kind: Kind::Brute,
                quant: Quant::F32,
                max_remove_share: None,
                allow_remove_all: false,
            }
        );
        let a = parse(&args(&[
            "ingest",
            "--db",
            "x.db",
            "--index",
            "kb",
            "--scope",
            "s",
            "--embedder",
            "openai/text-embedding-3-small",
            "--catalog",
            "c.toml",
            "--key-env",
            "MY_KEY",
            "--chunk-tokens",
            "300",
            "--overlap-tokens",
            "0",
            "--kind",
            "hnsw",
            "--quant",
            "i8",
            "--max-remove-share",
            "80",
            "--allow-remove-all",
            "folder",
        ]))
        .unwrap();
        assert_eq!(a.dir, PathBuf::from("folder"));
        assert_eq!(a.db, PathBuf::from("x.db"));
        assert_eq!(
            (a.index.as_str(), a.scope.as_str(), a.key_env.as_str()),
            ("kb", "s", "MY_KEY")
        );
        assert_eq!(
            a.embedder,
            EmbedderChoice::Catalog("openai/text-embedding-3-small".into())
        );
        assert_eq!(a.catalog, Some(PathBuf::from("c.toml")));
        assert_eq!((a.chunk_tokens, a.overlap_tokens), (Some(300), Some(0)));
        assert_eq!((a.kind, a.quant), (Kind::Hnsw, Quant::I8));
        assert_eq!((a.max_remove_share, a.allow_remove_all), (Some(80), true));
    }

    #[test]
    fn rejects_unknown_flag_and_bad_numbers() {
        for bad in [
            vec![],
            vec!["serve"],
            vec!["ingest", "--embedder", "hashing:8"],
            vec!["ingest", "d"],
            vec!["ingest", "d", "e", "--embedder", "hashing:8"],
            vec!["ingest", "d", "--embedder", "hashing:8", "--colour", "red"],
            vec!["ingest", "d", "--embedder"],
            vec!["ingest", "d", "--embedder", "hashing:0"],
            vec!["ingest", "d", "--embedder", "hashing:65537"],
            vec!["ingest", "d", "--embedder", "hashing:x"],
            vec!["ingest", "d", "--embedder", "nomodel"],
            vec![
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                "--chunk-tokens",
                "0",
            ],
            vec![
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                "--chunk-tokens",
                "-5",
            ],
            vec![
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                "--overlap-tokens",
                "1.5",
            ],
            vec!["ingest", "d", "--embedder", "hashing:8", "--kind", "flat"],
            vec!["ingest", "d", "--embedder", "hashing:8", "--quant", "f64"],
            vec![
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                "--db",
                "a",
                "--db",
                "b",
            ],
            vec!["ingest", "d", "--embedder", "hashing:8", "--key-env", ""],
            vec![
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                "--max-remove-share",
                "101",
            ],
            vec![
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                "--max-remove-share",
                "-1",
            ],
            vec![
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                "--max-remove-share",
            ],
            vec![
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                "--allow-remove-all",
                "--allow-remove-all",
            ],
        ] {
            assert!(parse(&args(&bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn defaults_are_the_safe_values() {
        let a = parse(&args(&["ingest", "d", "--embedder", "hashing:8"])).unwrap();
        assert_eq!((a.kind, a.quant), (Kind::Brute, Quant::F32));
        assert_eq!(a.catalog, None);
        assert_eq!(a.key_env, "TROUPEKIT_EMBED_KEY");
        assert_eq!((a.chunk_tokens, a.overlap_tokens), (None, None));
        assert_eq!(a.db, PathBuf::from("./troupekit.db"));
        assert_eq!((a.max_remove_share, a.allow_remove_all), (None, false));
        assert!(
            parse(&args(&["ingest", "d"])).is_err(),
            "no default embedder: a run must name one"
        );
    }

    #[test]
    fn trace_unknown_category_exits_2() {
        assert!(command(&args(&["trace", "t.jsonl", "--only", "tools,bogus"])).is_err());
        assert!(command(&args(&["trace"])).is_err());
        assert!(command(&args(&["trace", "a.jsonl", "b.jsonl"])).is_err());
        assert!(command(&args(&["trace", "a.jsonl", "--colour"])).is_err());
        let only = TraceSet::none().with(Trace::Tools).with(Trace::Laws);
        assert_eq!(
            command(&args(&[
                "trace",
                "t.jsonl",
                "--only",
                "tools,laws",
                "--no-color"
            ]))
            .unwrap(),
            Command::Trace(TraceArgs {
                file: "t.jsonl".into(),
                html: None,
                only,
                color: false
            })
        );
        let html = command(&args(&["trace", "dir/t.jsonl", "--html"])).unwrap();
        assert_eq!(
            html,
            Command::Trace(TraceArgs {
                file: "dir/t.jsonl".into(),
                html: Some("dir/t.html".into()),
                only: TraceSet::all(),
                color: true
            })
        );
        for list in [
            &["trace", "--html", "run.jsonl", "--no-color"][..],
            &["trace", "--html", "run.jsonl", "--only", "tools"][..],
        ] {
            let Command::Trace(t) = command(&args(list)).unwrap() else {
                panic!("{list:?}")
            };
            assert_eq!(
                (t.file, t.html),
                ("run.jsonl".into(), Some("run.html".into())),
                "{list:?}"
            );
        }
        let Command::Trace(named) = command(&args(&[
            "trace",
            "--html",
            "o.html",
            "--no-color",
            "run.jsonl",
        ]))
        .unwrap() else {
            panic!("trace")
        };
        assert_eq!(
            (named.file, named.html),
            ("run.jsonl".into(), Some("o.html".into()))
        );
        let ingest = command(&args(&["ingest", "d", "--embedder", "hashing:8"])).unwrap();
        assert_eq!(
            ingest,
            Command::Ingest(parse(&args(&["ingest", "d", "--embedder", "hashing:8"])).unwrap())
        );
    }

    #[test]
    fn key_flag_does_not_exist() {
        for flag in ["--key", "--api-key", "--token"] {
            let r = parse(&args(&[
                "ingest",
                "d",
                "--embedder",
                "hashing:8",
                flag,
                "sk-abc",
            ]));
            let err = r.unwrap_err();
            assert!(err.contains("unknown flag"), "{err}");
            assert!(!err.contains("sk-abc"), "{err}");
        }
        assert!(!USAGE.contains("--key ") && !USAGE.contains("--api-key"));
    }
}
