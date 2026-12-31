use std::path::Path;
use troupekit_ffi::{ErrorCode, HostHeader, HostHttpRequest, HostReply, TroupekitError};
use troupekit_ffi_core as neutral;

const RENAMES: &[(&str, &str)] = &[
    ("FfiError", "TroupekitError"),
    ("FfiEvent", "Event"),
    ("FfiEventKind", "EventKind"),
    ("FfiUsage", "Usage"),
    ("FfiPause", "Pause"),
    ("FfiTeamMode", "TeamMode"),
    ("FfiReducer", "Reducer"),
    ("FfiCheckpoint", "Checkpoint"),
    ("FfiForkLink", "ForkLink"),
    ("FfiQuestionRoute", "QuestionRoute"),
];
const FREEZE_NAMES_MIN: usize = 50;

/// Every UniFFI error code has the number of the neutral code of the same name.
/// Input: the 19 code pairs of plan section 6.1. Output: passes when each pair
/// has equal numbers and an `FfiError` keeps code, message (as `detail`) and run id.
#[test]
fn error_code_survives_conversion() {
    let pairs = [
        (ErrorCode::Config, neutral::ErrorCode::Config),
        (ErrorCode::MissingKey, neutral::ErrorCode::MissingKey),
        (ErrorCode::Catalog, neutral::ErrorCode::Catalog),
        (ErrorCode::Persona, neutral::ErrorCode::Persona),
        (ErrorCode::Agent, neutral::ErrorCode::Agent),
        (ErrorCode::Tool, neutral::ErrorCode::Tool),
        (ErrorCode::Workflow, neutral::ErrorCode::Workflow),
        (ErrorCode::Graph, neutral::ErrorCode::Graph),
        (ErrorCode::Store, neutral::ErrorCode::Store),
        (ErrorCode::Context, neutral::ErrorCode::Context),
        (ErrorCode::Failed, neutral::ErrorCode::Failed),
        (ErrorCode::Paused, neutral::ErrorCode::Paused),
        (ErrorCode::Retries, neutral::ErrorCode::Retries),
        (ErrorCode::Cancelled, neutral::ErrorCode::Cancelled),
        (ErrorCode::HostCallback, neutral::ErrorCode::HostCallback),
        (
            ErrorCode::InvalidArgument,
            neutral::ErrorCode::InvalidArgument,
        ),
        (ErrorCode::Unsupported, neutral::ErrorCode::Unsupported),
        (ErrorCode::Panic, neutral::ErrorCode::Panic),
        (ErrorCode::Internal, neutral::ErrorCode::Internal),
    ];
    assert_eq!(pairs.len(), 19);
    for (mirror, code) in pairs {
        assert_eq!(mirror as u32, code as u32);
        let mut error = neutral::FfiError::new(code, "boom");
        error.run_id = Some("run-1".to_owned());
        let TroupekitError::Failure {
            code: number,
            detail,
            run_id,
        } = TroupekitError::from(error);
        assert_eq!(number, code as u32);
        assert_eq!(detail, "boom");
        assert_eq!(run_id.as_deref(), Some("run-1"));
    }
}

/// Every name in the freeze list is exported by the UniFFI adapter.
/// Input: `troupekit-ffi-core/contract/freeze.txt` and the adapter sources.
/// Output: passes when each `Type` has a declaration and each `Type::method`
/// a `fn method(` inside an `impl Type` block, after the Q3 renames.
#[test]
fn freeze_names_match_adapters() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let freeze = std::fs::read_to_string(root.join("../troupekit-ffi-core/contract/freeze.txt"))
        .expect("freeze.txt is readable");
    let source = adapter_source(&root.join("src"));
    let names: Vec<&str> = freeze
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert!(names.len() >= FREEZE_NAMES_MIN);
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| !exported(&source, name))
        .collect();
    assert!(
        missing.is_empty(),
        "not exported by troupekit-ffi: {missing:?}"
    );
}

/// Reads every `.rs` file directly under `dir` into one string.
/// Input: the adapter `src` directory. Output: the joined sources, each file
/// starting on a new line; fails the test when a file cannot be read.
fn adapter_source(dir: &Path) -> String {
    let mut out = String::new();
    for entry in std::fs::read_dir(dir).expect("src is readable") {
        let path = entry.expect("entry is readable").path();
        if path.extension().is_some_and(|e| e == "rs") {
            out.push('\n');
            out.push_str(&std::fs::read_to_string(&path).expect("source is readable"));
        }
    }
    assert!(!out.is_empty());
    out
}

/// Tells whether the adapter source declares one freeze name.
/// Input: the joined source and a neutral name, `Type` or `Type::method`.
/// Output: true when the declaration or the method is found.
fn exported(source: &str, name: &str) -> bool {
    match name.split_once("::") {
        Some((ty, method)) => impl_blocks(source, renamed(ty))
            .iter()
            .any(|block| block.contains(&format!("fn {method}("))),
        None => {
            let ty = renamed(name);
            ["struct", "enum", "trait"]
                .iter()
                .any(|kind| declares(source, &format!("{kind} {ty}")))
                || source.contains(&format!("fn {ty}("))
        }
    }
}

/// Tells whether `head` appears followed by a delimiter that ends the name.
/// Input: the source and `kind Name`. Output: true on a whole-name match.
fn declares(source: &str, head: &str) -> bool {
    [" ", "(", ":", "{"]
        .iter()
        .any(|end| source.contains(&format!("{head}{end}")))
}

/// Returns the text of each `impl Type {` block, up to the next `impl`.
/// Input: the source and the adapter type name. Output: the blocks found.
fn impl_blocks<'a>(source: &'a str, ty: &str) -> Vec<&'a str> {
    let head = format!("impl {ty} {{");
    let mut blocks = Vec::new();
    let mut rest = source;
    while let Some(start) = rest.find(&head) {
        let body = &rest[start + head.len()..];
        let end = body.find("\nimpl ").unwrap_or(body.len());
        blocks.push(&body[..end]);
        rest = &body[end..];
    }
    blocks
}

/// Maps a neutral type name to its binding name (freeze open question Q3).
/// Input: a neutral name. Output: the adapter name, unchanged when not renamed.
fn renamed(name: &str) -> &str {
    RENAMES
        .iter()
        .find(|(from, _)| *from == name)
        .map_or(name, |(_, to)| to)
}

/// The text forms Swift and Kotlin print for a request never show the key.
/// Input: a request with an `authorization` and a `content-type` header.
/// Output: passes when `Debug` and `Display` hide the key and keep the rest.
#[test]
fn host_request_text_hides_key() {
    let headers = vec![
        HostHeader {
            name: "Authorization".to_owned(),
            value: "Bearer sk-contract-secret".to_owned(),
            sensitive: false,
        },
        HostHeader {
            name: "x-trace".to_owned(),
            value: "sk-flagged-secret".to_owned(),
            sensitive: true,
        },
        HostHeader {
            name: "content-type".to_owned(),
            value: "application/json".to_owned(),
            sensitive: false,
        },
    ];
    let request = HostHttpRequest {
        method: "POST".to_owned(),
        url: "https://api.stub.test/v1/chat/completions".to_owned(),
        headers: headers.clone(),
        body: Vec::new(),
    };
    let texts = [
        format!("{request:?}"),
        format!("{request}"),
        format!("{:?}", headers[0]),
        format!("{}", headers[1]),
    ];
    for text in &texts {
        assert!(!text.contains("sk-contract-secret"), "{text}");
        assert!(!text.contains("sk-flagged-secret"), "{text}");
    }
    assert!(texts[0].contains("application/json"), "{}", texts[0]);
    assert!(texts[1].contains("application/json"), "{}", texts[1]);
    let flagged = neutral::HostHeader::from(headers[1].clone());
    assert!(flagged.sensitive);
}

/// A host model's native tool calls reach the neutral layer unchanged.
/// Input: a reply with and without `tool_calls_json`. Output: passes when
/// the neutral `HostReply` holds the same text, counts and tool calls.
#[test]
fn host_reply_keeps_tool_calls() {
    let calls = r#"[{"id":"c1","name":"echo","arguments":{"text":"hi"}}]"#;
    for tool_calls_json in [Some(calls.to_owned()), None] {
        let reply = HostReply {
            text: "x".to_owned(),
            input_tokens: 3,
            output_tokens: 1,
            tool_calls_json: tool_calls_json.clone(),
        };
        let out = neutral::HostReply::from(reply);
        assert_eq!(out.text, "x");
        assert_eq!(out.input_tokens, 3);
        assert_eq!(out.output_tokens, 1);
        assert_eq!(out.tool_calls_json, tool_calls_json);
    }
}

/// The binding usage keeps the provider cache counts of the neutral one.
/// Input: a neutral usage with 7 cache-read and 9 cache-write tokens.
/// Output: passes when the UniFFI `Usage` reports both.
#[test]
fn usage_keeps_cache_tokens() {
    let mut usage = neutral::FfiUsage::default();
    usage.input_tokens = 20;
    usage.cache_read_tokens = 7;
    usage.cache_write_tokens = 9;
    let usage = troupekit_ffi::Usage::from(usage);
    assert_eq!(usage.input_tokens, 20);
    assert_eq!(usage.cache_read_tokens, 7);
    assert_eq!(usage.cache_write_tokens, 9);
}

/// The binding usage keeps the one-hour cache writes and local cache hits.
/// Input: a neutral usage with 5 one-hour write tokens and 2 local hits.
/// Output: passes when the UniFFI `Usage` reports both.
#[test]
fn usage_keeps_hour_writes_and_local_hits() {
    let mut usage = neutral::FfiUsage::default();
    usage.cache_write_tokens = 9;
    usage.cache_write_1h_tokens = 5;
    usage.local_cache_hits = 2;
    let usage = troupekit_ffi::Usage::from(usage);
    assert_eq!(usage.cache_write_1h_tokens, 5);
    assert_eq!(usage.local_cache_hits, 2);
}

/// `RunResult` keeps `member_runs` on the wire when the neutral record converts.
/// Input: a neutral result with two member run ids. Output: passes when the
/// exported record carries the same ids and the other fields.
#[test]
fn run_result_keeps_member_runs() {
    let mut neutral = neutral::RunResult::default();
    neutral.text = "done".to_owned();
    neutral.run_id = "run-1".to_owned();
    neutral.member_runs = vec!["m-1".to_owned(), "m-2".to_owned()];
    let exported = troupekit_ffi::RunResult::from(neutral.clone());
    assert_eq!(exported.text, neutral.text);
    assert_eq!(exported.run_id, neutral.run_id);
    assert_eq!(exported.member_runs, neutral.member_runs);
}

/// The checked-in Kotlin and Swift bindings give `member_runs` an empty-list
/// default, so callers built against the earlier `RunResult` still compile.
/// Input: the two generated files. Output: passes when each declares the default.
#[test]
fn run_result_member_runs_defaults_in_bindings() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bindings");
    let kotlin = std::fs::read_to_string(
        root.join("kotlin/troupekit/src/main/kotlin/dev/troupekit/troupekit_ffi.kt"),
    )
    .expect("kotlin binding");
    let swift = std::fs::read_to_string(root.join("swift/Sources/Troupekit/Troupekit.swift"))
        .expect("swift binding");
    assert!(kotlin.contains("`memberRuns`: List<kotlin.String> = listOf()"));
    assert!(swift.contains("memberRuns: [String] = []"));
}
