use crate::host::{HOST_IDLE, HOST_STALL, HostTool, MAX_STUCK, MAX_TOOL_OUTPUT_BYTES, wrap_tool};
use crate::records::HostError;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use troupekit_tools::ToolContext;

struct Echo {
    seen: Mutex<Vec<String>>,
    reply: Result<String, String>,
}

impl HostTool for Echo {
    fn name(&self) -> String {
        "echo".into()
    }

    fn description(&self) -> String {
        "Echoes its arguments.".into()
    }

    fn schema_json(&self) -> String {
        r#"{"type":"object","properties":{"text":{"type":"string"}}}"#.into()
    }

    fn call(&self, args_json: String) -> Result<String, HostError> {
        self.seen.lock().unwrap().push(args_json);
        self.reply.clone().map_err(HostError::new)
    }
}

fn echo(reply: Result<String, String>) -> Arc<Echo> {
    Arc::new(Echo {
        seen: Mutex::new(Vec::new()),
        reply,
    })
}

#[test]
fn one_host_tool_wraps_to_one_kit_tool() {
    let host = echo(Ok("done".into()));
    let first = wrap_tool(host.clone()).unwrap();
    let again = wrap_tool(host).unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    let other = wrap_tool(echo(Ok("done".into()))).unwrap();
    assert!(!Arc::ptr_eq(&first, &other));
}

#[tokio::test]
async fn host_tool_called_with_json_args() {
    let host = echo(Ok("done".into()));
    let tool = wrap_tool(host.clone()).unwrap();
    assert_eq!(tool.spec().name, "echo");
    assert_eq!(tool.spec().schema["type"], "object");
    let out = tool
        .call(json!({"text": "hi"}), &ToolContext::default())
        .await
        .unwrap();
    assert_eq!(out.content, "done");
    assert!(!out.is_error);
    let seen = host.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let args: serde_json::Value = serde_json::from_str(&seen[0]).unwrap();
    assert_eq!(args, json!({"text": "hi"}));
}

#[tokio::test]
async fn host_tool_error_reaches_model_as_error_output() {
    let tool = wrap_tool(echo(Err("order not found".into()))).unwrap();
    let out = tool.call(json!({}), &ToolContext::default()).await.unwrap();
    assert!(out.is_error);
    assert_eq!(out.content, "order not found");
}

#[tokio::test]
async fn host_tool_output_over_cap_is_error() {
    let big = "x".repeat(MAX_TOOL_OUTPUT_BYTES + 1);
    let tool = wrap_tool(echo(Ok(big))).unwrap();
    let out = tool.call(json!({}), &ToolContext::default()).await.unwrap();
    assert!(out.is_error);
    assert_eq!(out.content, "tool output over 1 MiB");
    let at_cap = "x".repeat(MAX_TOOL_OUTPUT_BYTES);
    let tool = wrap_tool(echo(Ok(at_cap))).unwrap();
    let out = tool.call(json!({}), &ToolContext::default()).await.unwrap();
    assert!(!out.is_error);
}

struct Panics;

impl HostTool for Panics {
    fn name(&self) -> String {
        "boom".into()
    }

    fn description(&self) -> String {
        "Panics.".into()
    }

    fn schema_json(&self) -> String {
        r#"{"type":"object"}"#.into()
    }

    fn call(&self, _args_json: String) -> Result<String, HostError> {
        panic!("adapter bug");
    }
}

#[tokio::test]
async fn host_tool_panic_reaches_model_as_error_output() {
    let tool = wrap_tool(Arc::new(Panics)).unwrap();
    let out = tool.call(json!({}), &ToolContext::default()).await.unwrap();
    assert!(out.is_error);
    assert_eq!(out.content, "host tool `boom` panicked");
}

struct Stalled;

impl HostTool for Stalled {
    fn name(&self) -> String {
        "stalled".into()
    }

    fn description(&self) -> String {
        "Never answers in time.".into()
    }

    fn schema_json(&self) -> String {
        r#"{"type":"object"}"#.into()
    }

    fn call(&self, _args_json: String) -> Result<String, HostError> {
        std::thread::sleep(crate::host::HOST_STALL);
        Ok("late".into())
    }
}

#[tokio::test]
async fn host_tool_that_never_answers_is_an_error_output() {
    let tool = wrap_tool(Arc::new(Stalled)).unwrap();
    let out = tokio::time::timeout(
        crate::host::HOST_STALL / 2,
        tool.call(json!({}), &ToolContext::default()),
    )
    .await
    .expect("the run waited on the host tool")
    .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("did not answer"), "{}", out.content);
}

#[derive(Default)]
struct StallsFirst {
    calls: AtomicUsize,
}

impl HostTool for StallsFirst {
    fn name(&self) -> String {
        "stalls_first".into()
    }

    fn description(&self) -> String {
        "Stalls on its first calls, then answers.".into()
    }

    fn schema_json(&self) -> String {
        r#"{"type":"object"}"#.into()
    }

    fn call(&self, _args_json: String) -> Result<String, HostError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < MAX_STUCK {
            std::thread::sleep(HOST_STALL);
        }
        Ok("answered".into())
    }
}

#[tokio::test]
async fn a_host_tool_with_its_stuck_calls_at_the_limit_is_refused_until_they_return() {
    let host = Arc::new(StallsFirst::default());
    let tool = wrap_tool(host.clone()).unwrap();
    for _ in 0..MAX_STUCK {
        let out = tool.call(json!({}), &ToolContext::default()).await.unwrap();
        assert!(out.content.contains("did not answer"), "{}", out.content);
    }
    let out = tokio::time::timeout(HOST_IDLE / 2, tool.call(json!({}), &ToolContext::default()))
        .await
        .expect("a refused call does not wait on the host")
        .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("is refused"), "{}", out.content);
    assert_eq!(host.calls.load(Ordering::SeqCst), MAX_STUCK);
    tokio::time::sleep(HOST_STALL + 2 * HOST_IDLE).await;
    let out = tool.call(json!({}), &ToolContext::default()).await.unwrap();
    assert_eq!(out.content, "answered");
    assert_eq!(host.calls.load(Ordering::SeqCst), MAX_STUCK + 1);
}

#[cfg(feature = "knowledge")]
mod embedder {
    use crate::ErrorCode;
    use crate::host::{HostEmbedder, MAX_EMBED_BATCH, wrap_embedder};
    use crate::records::HostError;
    use std::sync::{Arc, Mutex};
    use troupekit_context::embed::embed_checked;

    struct Shaped {
        dims: u32,
        batches: Mutex<Vec<usize>>,
        shape: fn(usize, u32) -> Vec<Vec<f32>>,
    }

    impl HostEmbedder for Shaped {
        fn dims(&self) -> u32 {
            self.dims
        }

        fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, HostError> {
            self.batches.lock().unwrap().push(texts.len());
            Ok((self.shape)(texts.len(), self.dims))
        }
    }

    fn shaped(dims: u32, shape: fn(usize, u32) -> Vec<Vec<f32>>) -> Arc<Shaped> {
        Arc::new(Shaped {
            dims,
            batches: Mutex::new(Vec::new()),
            shape,
        })
    }

    fn good(count: usize, dims: u32) -> Vec<Vec<f32>> {
        vec![vec![0.5; dims as usize]; count]
    }

    fn texts(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("text {i}")).collect()
    }

    struct Stalled;

    impl HostEmbedder for Stalled {
        fn dims(&self) -> u32 {
            2
        }

        fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, HostError> {
            std::thread::sleep(crate::host::HOST_STALL);
            Ok(good(texts.len(), 2))
        }
    }

    #[tokio::test]
    async fn embedder_that_never_answers_fails() {
        let embedder = wrap_embedder(Arc::new(Stalled)).unwrap();
        let got = tokio::time::timeout(crate::host::HOST_STALL / 2, embedder.embed(&texts(1)))
            .await
            .expect("the run waited on the host embedder");
        let error = got.unwrap_err().to_string();
        assert!(error.contains("did not answer"), "{error}");
    }

    #[derive(Default)]
    struct StallsFirst {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl HostEmbedder for StallsFirst {
        fn dims(&self) -> u32 {
            2
        }

        fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, HostError> {
            let seen = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if seen < crate::host::MAX_STUCK {
                std::thread::sleep(crate::host::HOST_STALL);
            }
            Ok(good(texts.len(), 2))
        }
    }

    #[tokio::test]
    async fn an_embedder_with_its_stuck_batches_at_the_limit_refuses_the_next_unrun() {
        let host = Arc::new(StallsFirst::default());
        let embedder = wrap_embedder(host.clone()).unwrap();
        for _ in 0..crate::host::MAX_STUCK {
            let error = embedder.embed(&texts(1)).await.unwrap_err().to_string();
            assert!(error.contains("did not answer"), "{error}");
        }
        let got = tokio::time::timeout(crate::host::HOST_IDLE / 2, embedder.embed(&texts(1)))
            .await
            .expect("a refused batch does not wait on the host");
        let error = got.unwrap_err().to_string();
        assert!(error.contains("is refused"), "{error}");
        assert_eq!(
            host.calls.load(std::sync::atomic::Ordering::SeqCst),
            crate::host::MAX_STUCK
        );
    }

    #[tokio::test]
    async fn embedder_batches_at_256() {
        let host = shaped(3, good);
        let embedder = wrap_embedder(host.clone()).unwrap();
        assert_eq!(embedder.dims(), 3);
        let vectors = embed_checked(&*embedder, &texts(600)).await.unwrap();
        assert_eq!(vectors.len(), 600);
        assert_eq!(MAX_EMBED_BATCH, 256);
        assert_eq!(*host.batches.lock().unwrap(), vec![256, 256, 88]);
    }

    #[tokio::test]
    async fn embedder_shape_checked() {
        let short = wrap_embedder(shaped(3, |count, dims| good(count - 1, dims))).unwrap();
        assert!(embed_checked(&*short, &texts(2)).await.is_err());
        let narrow = wrap_embedder(shaped(3, |count, _| good(count, 2))).unwrap();
        assert!(embed_checked(&*narrow, &texts(2)).await.is_err());
        let nan = wrap_embedder(shaped(2, |count, _| vec![vec![f32::NAN, 0.0]; count])).unwrap();
        assert!(embed_checked(&*nan, &texts(1)).await.is_err());
    }

    #[test]
    fn embedder_zero_dims_refused() {
        let err = wrap_embedder(shaped(0, good)).err().unwrap();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
    }
}
