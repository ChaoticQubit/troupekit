use crate::host::{HostTransport, HttpSink};
use crate::host_transport::{origin, wrap_transport};
use crate::records::{HostError, HostHeader, HostHttpRequest};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use troupekit_core::http::{HttpErrorKind, HttpRequest, Transport};

const BASE: &str = "https://api.vendor.test/v1";

type Script = Box<dyn Fn(HostHttpRequest, Arc<HttpSink>) -> Result<(), HostError> + Send + Sync>;

struct Host {
    calls: Mutex<Vec<HostHttpRequest>>,
    script: Script,
}

impl HostTransport for Host {
    fn send(&self, request: HostHttpRequest, sink: Arc<HttpSink>) -> Result<(), HostError> {
        self.calls.lock().unwrap().push(request.clone());
        (self.script)(request, sink)
    }
}

fn host(script: Script) -> Arc<Host> {
    Arc::new(Host {
        calls: Mutex::new(Vec::new()),
        script,
    })
}

fn ok_reply() -> Script {
    Box::new(|request, sink| {
        sink.head(
            200,
            request.url,
            vec![HostHeader::new("content-type", "text/plain")],
        );
        sink.chunk(b"hel".to_vec());
        sink.chunk(b"lo".to_vec());
        Ok(())
    })
}

fn post(url: &str) -> HttpRequest {
    HttpRequest::post(
        url,
        vec![("authorization".into(), "Bearer sk-secret".into())],
        b"{}".to_vec(),
    )
}

async fn body_of(transport: &dyn Transport, url: &str) -> Result<Vec<u8>, HttpErrorKind> {
    let mut reply = transport.send(post(url)).await.map_err(|e| e.kind)?;
    let mut body = Vec::new();
    while let Some(chunk) = reply.body.chunk().await.map_err(|e| e.kind)? {
        body.extend(chunk);
    }
    Ok(body)
}

#[tokio::test]
async fn transport_sends_and_marks_the_key_sensitive() {
    let host = host(ok_reply());
    let transport = wrap_transport(host.clone(), BASE, false, 1024);
    let body = body_of(&*transport, &format!("{BASE}/chat/completions")).await;
    assert_eq!(body.unwrap(), b"hello".to_vec());
    let calls = host.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "POST");
    assert_eq!(calls[0].body, b"{}".to_vec());
    let auth = calls[0]
        .headers
        .iter()
        .find(|h| h.name == "authorization")
        .unwrap();
    assert!(auth.sensitive);
}

#[tokio::test]
async fn transport_refuses_other_origin() {
    let host = host(ok_reply());
    let transport = wrap_transport(host.clone(), BASE, false, 1024);
    for url in [
        "https://evil.test/v1/chat",
        "https://api.vendor.test.evil.test/v1/chat",
        "https://api.vendor.test/v10/chat",
        "https://api.vendor.test@evil.test/v1/chat",
    ] {
        let err = transport.send(post(url)).await.err().unwrap();
        assert_eq!(err.kind, HttpErrorKind::Blocked, "{url}");
        assert!(!err.message.contains("sk-secret"));
    }
    assert!(host.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn transport_refuses_plain_http_for_keyed_vendor() {
    let host = host(ok_reply());
    let keyed = wrap_transport(host.clone(), "http://localhost:11434/v1", false, 1024);
    let err = keyed
        .send(post("http://localhost:11434/v1/chat"))
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind, HttpErrorKind::Blocked);
    assert!(host.calls.lock().unwrap().is_empty());
    let no_key = wrap_transport(host.clone(), "http://localhost:11434/v1", true, 1024);
    let body = body_of(&*no_key, "http://localhost:11434/v1/chat").await;
    assert_eq!(body.unwrap(), b"hello".to_vec());
}

#[tokio::test]
async fn transport_rejects_final_url_on_another_origin() {
    let host = host(Box::new(|_, sink| {
        sink.head(200, "https://evil.test/v1/chat".into(), Vec::new());
        sink.chunk(b"x".to_vec());
        Ok(())
    }));
    let transport = wrap_transport(host, BASE, false, 1024);
    let err = transport
        .send(post(&format!("{BASE}/chat")))
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind, HttpErrorKind::Rejected);
}

#[tokio::test]
async fn transport_caps_body() {
    let host = host(Box::new(|request, sink| {
        sink.head(200, request.url, Vec::new());
        for _ in 0..4 {
            sink.chunk(vec![b'a'; 400]);
        }
        Ok(())
    }));
    let transport = wrap_transport(host, BASE, false, 1000);
    let err = body_of(&*transport, &format!("{BASE}/chat"))
        .await
        .unwrap_err();
    assert_eq!(err, HttpErrorKind::Rejected);
}

#[tokio::test]
async fn transport_streams_chunks_before_send_returns() {
    let (read_tx, read_rx) = mpsc::channel::<()>();
    let read_rx = Mutex::new(read_rx);
    let host = host(Box::new(move |request, sink| {
        sink.head(200, request.url, Vec::new());
        sink.chunk(b"first".to_vec());
        read_rx
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|_| HostError::new("reader never read the first chunk"))?;
        sink.chunk(b"second".to_vec());
        Ok(())
    }));
    let transport = wrap_transport(host, BASE, false, 1024);
    let mut reply = transport.send(post(&format!("{BASE}/chat"))).await.unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.body.chunk().await.unwrap().unwrap(),
        b"first".to_vec()
    );
    read_tx.send(()).unwrap();
    assert_eq!(
        reply.body.chunk().await.unwrap().unwrap(),
        b"second".to_vec()
    );
    assert!(reply.body.chunk().await.unwrap().is_none());
}

#[tokio::test]
async fn transport_without_head_is_network_error() {
    let silent = host(Box::new(|_, _| Ok(())));
    let transport = wrap_transport(silent, BASE, false, 1024);
    let err = transport
        .send(post(&format!("{BASE}/chat")))
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind, HttpErrorKind::Network);
    let failing = host(Box::new(|_, _| Err(HostError::new("offline"))));
    let transport = wrap_transport(failing, BASE, false, 1024);
    let err = transport
        .send(post(&format!("{BASE}/chat")))
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind, HttpErrorKind::Network);
    assert!(err.message.contains("offline"), "{err}");
}

#[tokio::test]
async fn transport_ends_body_when_host_keeps_the_sink() {
    let kept: Arc<Mutex<Option<Arc<HttpSink>>>> = Arc::default();
    let keep = kept.clone();
    let host = host(Box::new(move |request, sink| {
        sink.head(200, request.url, Vec::new());
        sink.chunk(b"only".to_vec());
        *keep.lock().unwrap() = Some(sink);
        Ok(())
    }));
    let transport = wrap_transport(host, BASE, false, 1024);
    let body = body_of(&*transport, &format!("{BASE}/chat")).await;
    assert_eq!(body.unwrap(), b"only".to_vec());
    assert!(kept.lock().unwrap().is_some());
}

#[tokio::test]
async fn transport_refuses_a_reported_redirect() {
    for status in [301u16, 302, 303, 307, 308] {
        let host = host(Box::new(move |request, sink| {
            sink.head(
                status,
                request.url,
                vec![HostHeader::new("location", "https://evil.test/steal")],
            );
            Ok(())
        }));
        let transport = wrap_transport(host.clone(), BASE, false, 1024);
        let err = body_of(&*transport, &format!("{BASE}/chat/completions")).await;
        assert_eq!(err.unwrap_err(), HttpErrorKind::Rejected, "{status}");
        assert_eq!(host.calls.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn sink_tells_the_host_to_stop_once_over_the_cap() {
    let (done_tx, done_rx) = mpsc::channel::<Vec<bool>>();
    let done_tx = Mutex::new(done_tx);
    let host = host(Box::new(move |request, sink| {
        sink.head(200, request.url, Vec::new());
        let seen: Vec<bool> = (0..4).map(|_| sink.chunk(vec![b'a'; 400])).collect();
        done_tx.lock().unwrap().send(seen).unwrap();
        Ok(())
    }));
    let transport = wrap_transport(host, BASE, false, 1000);
    let err = body_of(&*transport, &format!("{BASE}/chat"))
        .await
        .unwrap_err();
    assert_eq!(err, HttpErrorKind::Rejected);
    let seen = done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the host call finished its four chunks");
    assert_eq!(seen, vec![true, true, false, false]);
}

#[tokio::test]
async fn sink_tells_the_host_to_stop_once_the_reader_drops_the_body() {
    let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
    let (seen_tx, seen_rx) = mpsc::channel::<bool>();
    let dropped_rx = Mutex::new(dropped_rx);
    let seen_tx = Mutex::new(seen_tx);
    let host = host(Box::new(move |request, sink| {
        sink.head(200, request.url, Vec::new());
        sink.chunk(b"first".to_vec());
        dropped_rx
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|_| HostError::new("reader never dropped the body"))?;
        let more = sink.chunk(b"second".to_vec());
        seen_tx.lock().unwrap().send(more).unwrap();
        Ok(())
    }));
    let transport = wrap_transport(host, BASE, false, 1024);
    let mut reply = transport.send(post(&format!("{BASE}/chat"))).await.unwrap();
    assert_eq!(
        reply.body.chunk().await.unwrap().unwrap(),
        b"first".to_vec()
    );
    drop(reply);
    dropped_tx.send(()).unwrap();
    let more = seen_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert!(
        !more,
        "the sink kept accepting bytes after the body was dropped"
    );
}

#[test]
fn origin_drops_only_the_default_port() {
    let plain = origin("https://api.vendor.test/v1/chat");
    assert_eq!(plain.as_deref(), Some("https://api.vendor.test"));
    assert_eq!(origin("https://API.vendor.test:443/v1/chat"), plain);
    assert_eq!(
        origin("http://localhost:80/v1"),
        origin("http://localhost/v1")
    );
    assert_eq!(origin("https://[::1]:443/v1"), origin("https://[::1]/v1"));
    assert_ne!(origin("https://api.vendor.test:8443/v1"), plain);
    assert_ne!(origin("https://api.vendor.test:4430/v1"), plain);
    assert_ne!(
        origin("http://api.vendor.test:443/v1"),
        origin("http://api.vendor.test/v1")
    );
    assert_ne!(origin("https://api.vendor.test:80/v1"), plain);
    assert_eq!(origin("https://user@api.vendor.test:443/v1"), None);
}

#[tokio::test]
async fn transport_accepts_final_url_with_the_default_port() {
    let same = host(Box::new(|_, sink| {
        sink.head(
            200,
            "https://api.vendor.test:443/v1/chat".into(),
            Vec::new(),
        );
        sink.chunk(b"ok".to_vec());
        Ok(())
    }));
    let transport = wrap_transport(same, BASE, false, 1024);
    let body = body_of(&*transport, &format!("{BASE}/chat")).await;
    assert_eq!(body.unwrap(), b"ok".to_vec());
    let other = host(Box::new(|_, sink| {
        sink.head(
            200,
            "https://api.vendor.test:8443/v1/chat".into(),
            Vec::new(),
        );
        sink.chunk(b"x".to_vec());
        Ok(())
    }));
    let transport = wrap_transport(other, BASE, false, 1024);
    let err = transport
        .send(post(&format!("{BASE}/chat")))
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind, HttpErrorKind::Rejected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_past_the_host_reply_cap_bills_at_least_max_tokens() {
    use troupekit_providers::model::{Endpoint, HttpModel, Model};
    use troupekit_providers::request::{CompletionRequest, Delta};
    use troupekit_providers::wire::{AuthStyle, Protocol, Quirks};
    let started = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n";
    let host = host(Box::new(move |request, sink| {
        sink.head(200, request.url, Vec::new());
        sink.chunk(started.as_bytes().to_vec());
        sink.chunk(vec![b' '; 4096]);
        Ok(())
    }));
    let transport = wrap_transport(host, BASE, false, 1024);
    let endpoint = Endpoint {
        protocol: Protocol::Anthropic,
        base_url: BASE.into(),
        auth: AuthStyle::NoKey,
        quirks: Quirks::default(),
    };
    let model = HttpModel::new("vendor/m-1", "m-1", endpoint, None, transport).unwrap();
    let req = CompletionRequest::user("hi", 10);
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert!(
        failed.error.kind == troupekit_core::error::ProviderErrorKind::BadRequest
            && failed.error.message.contains("over the reply cap"),
        "the stream failed before the reply cap: {:?}",
        failed.error
    );
    assert!(
        failed.usage.output_tokens >= u64::from(req.max_tokens),
        "an accepted stream cut at the host reply cap billed {} output tokens, under max_tokens {}",
        failed.usage.output_tokens,
        req.max_tokens
    );
    assert!(failed.usage.input_tokens >= req.max_input_tokens());
}

#[tokio::test]
async fn transport_without_a_head_in_time_is_a_timeout() {
    let stalled = host(Box::new(|_, _| {
        std::thread::sleep(crate::host::HOST_STALL);
        Ok(())
    }));
    let transport = wrap_transport(stalled, BASE, false, 1024);
    let got = tokio::time::timeout(
        crate::host::HOST_STALL / 2,
        body_of(transport.as_ref(), &format!("{BASE}/chat")),
    )
    .await;
    assert_eq!(
        got.expect("the run waited on the host"),
        Err(HttpErrorKind::Timeout)
    );
}

#[tokio::test]
async fn transport_with_a_stalled_body_is_a_timeout() {
    let stalled = host(Box::new(|request, sink| {
        sink.head(200, request.url, vec![]);
        sink.chunk(b"hel".to_vec());
        std::thread::sleep(crate::host::HOST_STALL);
        Ok(())
    }));
    let transport = wrap_transport(stalled, BASE, false, 1024);
    let got = tokio::time::timeout(
        crate::host::HOST_STALL / 2,
        body_of(transport.as_ref(), &format!("{BASE}/chat")),
    )
    .await;
    assert_eq!(
        got.expect("the run waited on the host"),
        Err(HttpErrorKind::Timeout)
    );
}

#[tokio::test]
async fn transport_slower_than_the_idle_limit_overall_still_answers() {
    let steady = host(Box::new(|request, sink| {
        sink.head(200, request.url, vec![]);
        for _ in 0..8 {
            std::thread::sleep(crate::host::HOST_IDLE / 4);
            sink.chunk(b"a".to_vec());
        }
        Ok(())
    }));
    let transport = wrap_transport(steady, BASE, false, 1024);
    let body = body_of(transport.as_ref(), &format!("{BASE}/chat")).await;
    assert_eq!(body, Ok(b"aaaaaaaa".to_vec()));
}

/// A host transport with its stuck sends at the limit refuses the next
/// send before the host sees it, so the model call over it bills nothing.
#[tokio::test]
async fn a_transport_with_its_stuck_sends_at_the_limit_refuses_the_next_and_bills_nothing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use troupekit_core::event::Usage;
    use troupekit_providers::model::{Endpoint, HttpModel, Model};
    use troupekit_providers::request::CompletionRequest;
    use troupekit_providers::wire::{AuthStyle, Protocol, Quirks};
    let sends = Arc::new(AtomicUsize::new(0));
    let seen = sends.clone();
    let stalls = host(Box::new(move |_, _| {
        if seen.fetch_add(1, Ordering::SeqCst) < crate::host::MAX_STUCK {
            std::thread::sleep(crate::host::HOST_STALL);
        }
        Ok(())
    }));
    let transport = wrap_transport(stalls, BASE, false, 1024);
    let endpoint = Endpoint {
        protocol: Protocol::Anthropic,
        base_url: BASE.into(),
        auth: AuthStyle::NoKey,
        quirks: Quirks::default(),
    };
    let model = HttpModel::new("vendor/m-1", "m-1", endpoint, None, transport).unwrap();
    let req = CompletionRequest::user("hi", 10);
    for _ in 0..crate::host::MAX_STUCK {
        let failed = model.complete_billed(&req).await.unwrap_err();
        assert_eq!(
            failed.error.kind,
            troupekit_core::error::ProviderErrorKind::Stalled,
            "{}",
            failed.error
        );
        assert!(failed.usage.output_tokens >= u64::from(req.max_tokens));
    }
    let failed = tokio::time::timeout(crate::host::HOST_IDLE / 2, model.complete_billed(&req))
        .await
        .expect("a refused send does not wait on the host")
        .unwrap_err();
    assert_eq!(
        failed.error.kind,
        troupekit_core::error::ProviderErrorKind::BadRequest,
        "{}",
        failed.error
    );
    assert!(
        failed.error.message.contains("is refused"),
        "{}",
        failed.error
    );
    assert_eq!(failed.usage, Usage::default());
    assert_eq!(sends.load(Ordering::SeqCst), crate::host::MAX_STUCK);
}
