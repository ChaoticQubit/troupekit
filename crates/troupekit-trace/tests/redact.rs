use crate::support::{Collect, lock, num};
use std::sync::Arc;
use troupekit_trace::{Trace, TraceSet, Tracer, content, trace, trace_span, url_for_trace};

const SECRET: &str = "sk-canary-0123456789";

fn tracer(sink: &Arc<Collect>, content: bool) -> Tracer {
    Tracer::builder()
        .categories(TraceSet::all())
        .content(content)
        .scrub(SECRET)
        .scrub("")
        .sink(sink.clone())
        .name(&format!("run-{SECRET}"))
        .build()
        .unwrap()
}

#[test]
fn scrubber_replaces_registered_secret_in_every_field() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, true);
    let inside = format!("Bearer{SECRET}tail");
    t.enter(|| {
        let mut span = trace_span!(Trace::Models, "model.call", url = inside.as_str());
        span.record(&format!("k{SECRET}"), "v");
        span.record("reply", content(format!("echo {SECRET}")));
        span.fail(format!("401 for key {SECRET}"));
        trace!(Trace::Tools, "tool.call", args = content(inside.clone()));
    });
    drop(t);
    let lines = sink.lines();
    assert!(lines.len() >= 5);
    for line in &lines {
        assert!(!line.contains(SECRET), "secret leaked in {line}");
        assert!(!line.contains("canary"), "secret part leaked in {line}");
    }
    let start = sink.named("model.call");
    assert_eq!(start["fields"]["url"], "Bearer[redacted]tail");
    assert!(lines.iter().any(|l| l.contains("\"k[redacted]\"")));
}

#[test]
fn denylisted_field_names_are_redacted() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, true);
    t.enter(|| {
        let mut span = trace_span!(Trace::Models, "model.call", api_key = "abc", tokens = 7u64);
        span.record("Authorization", "Bearer xyz");
        span.record("X-Api-Key", "k1");
        span.record("user_PASSWORD", content("hunter2"));
        span.record("session_cookie", "c=1");
        span.record("client_secret", "s");
        span.record("refresh_token", "r");
        span.record("model", "small");
    });
    drop(t);
    let start = sink.named("model.call");
    assert_eq!(start["fields"]["api_key"], "[redacted]");
    assert_eq!(start["fields"]["tokens"], 7);
    let end = &sink.of("end")[0];
    for key in [
        "Authorization",
        "X-Api-Key",
        "user_PASSWORD",
        "session_cookie",
        "client_secret",
        "refresh_token",
    ] {
        assert_eq!(end["fields"][key], "[redacted]", "{key}");
    }
    assert_eq!(end["fields"]["model"], "small");
}

#[test]
fn content_fields_absent_without_trace_content() {
    let _guard = lock();
    let hidden = Collect::new();
    let t = tracer(&hidden, false);
    t.enter(|| {
        trace!(
            Trace::Memory,
            "memory.remember",
            fact = content("likes tea"),
            n = 1u64
        )
    });
    drop(t);
    let record = hidden.named("memory.remember");
    assert_eq!(record["fields"]["fact"]["bytes"], 9);
    assert!(hidden.lines().iter().all(|l| !l.contains("likes tea")));
    let shown = Collect::new();
    let t = tracer(&shown, true);
    t.enter(|| {
        trace!(
            Trace::Memory,
            "memory.remember",
            fact = content("likes tea")
        )
    });
    drop(t);
    assert_eq!(
        shown.named("memory.remember")["fields"]["fact"],
        "likes tea"
    );
}

#[test]
fn long_strings_are_cut_at_char_boundary() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, true);
    let long = "\u{e9}".repeat(10_000) + "x";
    t.enter(|| trace!(Trace::Knowledge, "knowledge.search", query = long.as_str()));
    drop(t);
    let value = sink.named("knowledge.search")["fields"]["query"]
        .as_str()
        .unwrap()
        .to_owned();
    let (kept, tail) = value.split_once("...[cut ").expect("cut marker");
    assert!(kept.len() <= 16 * 1024);
    assert!(kept.len() > 16 * 1024 - 4);
    assert!(kept.chars().all(|c| c == '\u{e9}'));
    assert_eq!(tail, format!("{} bytes]", long.len() - kept.len()));
    assert_eq!(num(&sink.of("footer")[0], "truncated"), 1);
}

#[test]
fn field_count_and_name_length_are_capped() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, false);
    t.enter(|| {
        let mut span = trace_span!(Trace::Graphs, "graph.step");
        for i in 0..40u64 {
            span.record(&format!("f{i}"), i);
        }
        span.record(&"n".repeat(100), 1u64);
    });
    drop(t);
    let end = &sink.of("end")[0];
    assert_eq!(end["fields"].as_object().unwrap().len(), 32);
    assert_eq!(num(&sink.of("footer")[0], "dropped"), 9);
    let sink = Collect::new();
    let t = tracer(&sink, false);
    t.enter(|| {
        let mut span = trace_span!(Trace::Graphs, "graph.step");
        span.record(&"n".repeat(100), 1u64);
    });
    drop(t);
    let end = &sink.of("end")[0];
    let names: Vec<&String> = end["fields"].as_object().unwrap().keys().collect();
    assert_eq!(names, [&"n".repeat(64)]);
}

#[test]
fn common_secret_field_names_are_redacted() {
    let _guard = lock();
    let sink = Collect::new();
    let tracer = tracer(&sink, true);
    let denied = [
        "passwd",
        "ssh_passphrase",
        "Credentials",
        "private-key",
        "privateKey",
        "aws_access_key_id",
        "accessKey",
        "bearer",
        "id_jwt",
        "x_signature",
        "session_key",
        "sessionKey",
        "pwd",
        "db_passcode",
        "connection-string",
        "ssh_key",
        "Signing-Key",
        "encryption_key",
        "connectionString",
        "ConnectionString",
        "sshKey",
        "signingKey",
        "encryptionKey",
    ];
    let kept = ["session", "session_id", "key", "private", "passed", "owner"];
    tracer.enter(|| {
        let mut span = trace_span!(Trace::Models, "model.call");
        for name in denied.iter().chain(&kept) {
            span.record(name, "planted");
        }
    });
    drop(tracer);
    let end = sink.of("end").remove(0);
    for name in denied {
        assert_eq!(end["fields"][name], "[redacted]", "{name}");
    }
    for name in kept {
        assert_eq!(end["fields"][name], "planted", "{name}");
    }
}

#[test]
fn url_for_trace_withholds_every_form_of_userinfo() {
    let cases = [
        ("https://user:/secret@host/x", "https://[redacted]"),
        ("https://user:\\secret@host/x", "https://[redacted]"),
        ("https:\\user:/secret@host.example/x", "https://[redacted]"),
        ("https://user:/secret%40host/x", "https://[redacted]"),
        ("https://user@host", "https://host"),
        ("https://user%40host.example/x", "https://[redacted]"),
        ("https://user:pw%40host.example/x", "https://[redacted]"),
        ("https://to/ken@host.example/x", "https://[redacted]"),
        ("https://u@pa/ss@host.example/x", "https://[redacted]"),
        ("https://token?x@host.example", "https://[redacted]"),
        ("https://token#x%40host.example", "https://[redacted]"),
        ("alice:/pw@host.example/x", "[redacted]"),
        ("https://user:/pa?ss@host.example", "https://[redacted]"),
        ("https://user:12/pa#ss@host.example", "https://[redacted]"),
        ("https://user/pa?ss@host.example", "https://[redacted]"),
        ("a@b@c@host.example/x", "host.example/x"),
        (
            "https://unpkg.example/react@18/x",
            "https://unpkg.example/react@18/x",
        ),
        ("http://localhost/@scope?e=a@b", "http://localhost/@scope"),
        ("https://example.com?e=a@b", "https://example.com"),
        ("/users/@me", "/users/@me"),
        ("https://[fe80::1%25eth0]/x", "https://[fe80::1%25eth0]/x"),
    ];
    for (input, expected) in cases {
        assert_eq!(url_for_trace(input), expected, "{input}");
    }
}

fn assert_urls(cases: &[(&str, &str)]) {
    for (input, expected) in cases {
        assert_eq!(url_for_trace(input), *expected, "{input}");
    }
}

#[test]
fn url_for_trace_keeps_a_percent_encoded_root_relative_path() {
    assert_urls(&[("/reports%20daily/items?view=all", "/reports%20daily/items")]);
}

#[test]
fn url_for_trace_withholds_a_root_relative_segment_with_an_encoded_at() {
    assert_urls(&[("/alice%3Apw%40example.com/path", "/[redacted]")]);
}

#[test]
fn url_for_trace_withholds_a_backslash_path_with_an_at() {
    assert_urls(&[
        ("postgres://a.b\\u:pw@h.example/db", "postgres://[redacted]"),
        (
            "https://corp.example\\svc:pw@proxy.example:8080/x",
            "https://[redacted]",
        ),
        ("https://a.example\\u%40h.example", "https://[redacted]"),
        ("https://a.example\\v1", "https://a.example\\v1"),
    ]);
}

#[test]
fn url_for_trace_withholds_a_host_with_full_width_marks() {
    assert_urls(&[
        ("https://token\u{ff20}host.example/x", "https://[redacted]"),
        (
            "https://user\u{ff1a}pw\u{ff20}host.example/x",
            "https://[redacted]",
        ),
        ("https://user\u{ff1a}pw.example/x", "https://[redacted]"),
    ]);
}

#[test]
fn url_for_trace_withholds_a_colon_authority_cut_before_an_at() {
    assert_urls(&[
        (
            "https://first.last:2024#Secret@host.example/x",
            "https://[redacted]",
        ),
        (
            "https://first.last:2024?Secret@host.example/x",
            "https://[redacted]",
        ),
        (
            "https://user:x@first.last#pw@host.example",
            "https://[redacted]",
        ),
        (
            "http://127.0.0.1:8888/search?q=bob@x.example",
            "http://127.0.0.1:8888/search",
        ),
        ("https://[::1]?q=bob@x.example", "https://[::1]"),
    ]);
}

#[test]
fn url_for_trace_drops_query_and_userinfo() {
    let cases = [
        (
            "https://user:pw@api.example.com:8443/v1/chat?key=abc#frag",
            "https://api.example.com:8443/v1/chat",
        ),
        ("http://example.com", "http://example.com"),
        ("https://example.com/a/b?x=1", "https://example.com/a/b"),
        ("https://example.com#top", "https://example.com"),
        ("https://a@b@example.com/p", "https://example.com/p"),
        ("/relative/path?token=1", "/relative/path"),
        ("user@host/path?q", "host/path"),
        ("https:///alice:pw@example.com/v1", "https://example.com/v1"),
        ("https:////alice:pw@example.com", "https://example.com"),
        ("https:/alice:pw@example.com/v1", "https://example.com/v1"),
        (
            "https:\\\\alice:pw@example.com\\v1",
            "https://example.com\\v1",
        ),
        ("HTTPS://alice@example.com/p", "HTTPS://example.com/p"),
        (" https://alice:pw@example.com/v1", "https://example.com/v1"),
        (
            "\thttps://alice:pw@example.com/v1",
            "https://example.com/v1",
        ),
        (
            "ht\ttps://alice:pw@example.com/v1",
            "https://example.com/v1",
        ),
        (
            "https:\t//alice:pw@example.com/v1",
            "https://example.com/v1",
        ),
        (
            "https://ali\nce:pw@example.com/v1",
            "https://example.com/v1",
        ),
        ("//alice:pw@example.com/v1", "//example.com/v1"),
        (
            "\u{1}https://alice:pw@example.com/v1 \r\n",
            "https://example.com/v1",
        ),
        ("\nhttps://user:pw@host/", "https://host/"),
        ("user@a:/b@c/d", "[redacted]"),
        ("", ""),
        ("https://user:pa?ss@host/x", "https://[redacted]"),
        ("https://user:pa#ss@host/x", "https://[redacted]"),
        ("https://user:pa/ss@host/x", "https://[redacted]"),
        ("https://user:12/ss@host/x", "https://[redacted]"),
        ("https://[::1]:8080/v1", "https://[::1]:8080/v1"),
        ("https://example.com:/v1", "https://example.com:/v1"),
        (
            "https://registry.example.com/@scope/pkg",
            "https://registry.example.com/@scope/pkg",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(url_for_trace(input), expected, "{input}");
    }
}

#[test]
fn trace_name_is_scrubbed_before_the_cut() {
    let _guard = lock();
    let sink = Collect::new();
    let name = format!("{}{SECRET}", "a".repeat(120));
    let t = Tracer::builder()
        .scrub(SECRET)
        .sink(sink.clone())
        .name(&name)
        .build()
        .unwrap();
    drop(t);
    let header = &sink.of("header")[0];
    let written = header["name"].as_str().unwrap();
    assert!(written.len() <= 128, "{written}");
    assert!(!written.contains("sk-can"), "{written}");
    assert!(written.starts_with(&"a".repeat(120)));
}

#[test]
fn field_names_stay_unique_after_the_cut() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, false);
    let long = "n".repeat(64);
    t.enter(|| {
        let mut span = trace_span!(Trace::Graphs, "graph.step");
        span.record(&format!("{long}a"), 1u64);
        span.record(&format!("{long}b"), 2u64);
        span.record("same", 3u64);
        span.record("same", 4u64);
    });
    drop(t);
    let line = sink
        .lines()
        .into_iter()
        .find(|l| l.contains("\"t\":\"end\""))
        .unwrap();
    let end: serde_json::Value = serde_json::from_str(&line).unwrap();
    let fields = end["fields"].as_object().unwrap();
    assert_eq!(fields.len(), 4, "{line}");
    assert!(fields.keys().all(|k| k.len() <= 64));
    assert_eq!(line.matches("\"same").count(), 2);
    assert_eq!(fields["same"], 3);
    assert_eq!(fields["same~2"], 4);
    assert_eq!(fields[&long], 1);
}
