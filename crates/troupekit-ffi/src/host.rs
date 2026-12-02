use crate::error::HostError;
use crate::records::{Event, HostHeader, HostHttpRequest, HostModelCaps, HostReply, HostRequest};
use std::sync::Arc;
use troupekit_ffi_core as neutral;

/// Receives every event of a run, implemented in Swift or Kotlin.
/// Called on a Rust worker thread, never on the caller's thread, once per
/// event.
#[uniffi::export(with_foreign)]
pub trait EventListener: Send + Sync {
    fn on_event(&self, event: Event);
}

/// A tool implemented in Swift or Kotlin and called by the agent.
/// `schema_json` is a JSON Schema object; `call` gets the arguments as JSON
/// and returns the output text, or a `HostError` the model sees.
#[uniffi::export(with_foreign)]
pub trait HostTool: Send + Sync {
    fn name(&self) -> String;
    fn description(&self) -> String;
    fn schema_json(&self) -> String;
    fn call(&self, args_json: String) -> Result<String, HostError>;
}

/// A model implemented in Swift or Kotlin, such as an on-device model.
/// `generate` pushes text deltas into `sink` and returns the whole reply;
/// Rust renders the request and parses the reply.
#[uniffi::export(with_foreign)]
pub trait HostModel: Send + Sync {
    fn id(&self) -> String;
    fn capabilities(&self) -> HostModelCaps;
    fn generate(&self, request: HostRequest, sink: Arc<TokenSink>) -> Result<HostReply, HostError>;
}

/// An embedder implemented in Swift or Kotlin, used for knowledge.
/// `embed` returns one vector of `dims` floats per text, in order.
/// Rust checks the shape and the batch size.
#[cfg(feature = "knowledge")]
#[uniffi::export(with_foreign)]
pub trait HostEmbedder: Send + Sync {
    fn dims(&self) -> u32;
    fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, HostError>;
}

/// An HTTP stack implemented in Swift or Kotlin, used for model calls only.
/// `send` calls `sink.head` once, then `sink.chunk` per body chunk, then
/// returns; Rust has already checked the URL against the vendor.
#[uniffi::export(with_foreign)]
pub trait HostTransport: Send + Sync {
    fn send(&self, request: HostHttpRequest, sink: Arc<HttpSink>) -> Result<(), HostError>;
}

/// Where a host model pushes its text deltas in order, wrapping the
/// neutral sink; Rust caps the total bytes. Created by Rust and handed to
/// `HostModel::generate`.
#[derive(Debug, uniffi::Object)]
pub struct TokenSink(Arc<neutral::TokenSink>);

#[uniffi::export]
impl TokenSink {
    /// Pushes one text delta of the reply in progress: the new text only,
    /// not the text so far. Never blocks.
    /// Empty deltas and deltas past the reply cap are dropped; while the
    /// queue is full, deltas are joined and sent as one once it drains.
    pub fn delta(&self, text: String) {
        self.0.delta(text)
    }
}

/// Where a host transport pushes the reply, wrapping the neutral sink:
/// the head once, then body chunks. `chunk` returns false once Rust stops
/// reading (closed, cancelled or over the cap), and the host must then
/// stop reading and cancel the request.
/// Created by Rust and handed to `HostTransport::send`.
#[derive(Debug, uniffi::Object)]
pub struct HttpSink(Arc<neutral::HttpSink>);

#[uniffi::export]
impl HttpSink {
    /// Reports the response head: `status`, the `url` it came from (the
    /// request URL, since redirects are never followed), and `headers`.
    /// Call it once, before any chunk; a second is ignored.
    pub fn head(&self, status: u16, url: String, headers: Vec<HostHeader>) {
        self.0
            .head(status, url, headers.into_iter().map(Into::into).collect())
    }

    /// Reports the next part of the response body. Call it from the
    /// host's own thread, after `head`. It blocks while the reader is
    /// behind, and bytes past the reply cap end the body. Returns true
    /// while the core reads on; false once the sink is closed, the reply
    /// is over the cap or `head` was not sent, and the host must then stop
    /// reading and cancel the request.
    pub fn chunk(&self, bytes: Vec<u8>) -> bool {
        self.0.chunk(bytes)
    }
}

/// Receives every trace record of a traced build or run, implemented in
/// Swift or Kotlin: the callback form of `trace_jsonl`. Called on the
/// thread that writes the record, with one JSON object on one line and no
/// newline; keys are scrubbed before the call.
#[uniffi::export(with_foreign)]
pub trait TraceListener: Send + Sync {
    fn on_record(&self, line: String);
}

/// Presents a foreign `TraceListener` as the neutral trait, forwarding
/// each record unchanged.
pub(crate) struct TraceBridge(pub(crate) Arc<dyn TraceListener>);

impl neutral::TraceListener for TraceBridge {
    fn on_record(&self, line: String) {
        self.0.on_record(line)
    }
}

/// Presents a foreign `EventListener` as the neutral trait, converting
/// each event and forwarding it unchanged.
pub(crate) struct ListenerBridge(pub(crate) Arc<dyn EventListener>);

impl neutral::EventListener for ListenerBridge {
    fn on_event(&self, event: neutral::FfiEvent) {
        self.0.on_event(event.into())
    }
}

/// Presents a foreign `HostTool` as the neutral trait, converting its
/// calls and errors and forwarding them unchanged.
pub(crate) struct ToolBridge(pub(crate) Arc<dyn HostTool>);

impl neutral::HostTool for ToolBridge {
    fn name(&self) -> String {
        self.0.name()
    }

    fn description(&self) -> String {
        self.0.description()
    }

    fn schema_json(&self) -> String {
        self.0.schema_json()
    }

    fn call(&self, args_json: String) -> Result<String, neutral::HostError> {
        self.0.call(args_json).map_err(Into::into)
    }
}

/// Presents a foreign `HostModel` as the neutral trait, converting its
/// requests, sinks, replies and errors and forwarding them unchanged.
pub(crate) struct ModelBridge(pub(crate) Arc<dyn HostModel>);

impl neutral::HostModel for ModelBridge {
    fn id(&self) -> String {
        self.0.id()
    }

    fn capabilities(&self) -> neutral::HostModelCaps {
        self.0.capabilities().into()
    }

    fn generate(
        &self,
        request: neutral::HostRequest,
        sink: Arc<neutral::TokenSink>,
    ) -> Result<neutral::HostReply, neutral::HostError> {
        let sink = Arc::new(TokenSink(sink));
        self.0
            .generate(request.into(), sink)
            .map(Into::into)
            .map_err(Into::into)
    }
}

/// Presents a foreign `HostEmbedder` as the neutral trait, forwarding its
/// results and errors unchanged.
#[cfg(feature = "knowledge")]
pub(crate) struct EmbedderBridge(pub(crate) Arc<dyn HostEmbedder>);

#[cfg(feature = "knowledge")]
impl neutral::HostEmbedder for EmbedderBridge {
    fn dims(&self) -> u32 {
        self.0.dims()
    }

    fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, neutral::HostError> {
        self.0.embed(texts).map_err(Into::into)
    }
}

/// Presents a foreign `HostTransport` as the neutral trait, converting
/// its requests, sinks and errors and forwarding them unchanged.
pub(crate) struct TransportBridge(pub(crate) Arc<dyn HostTransport>);

impl neutral::HostTransport for TransportBridge {
    fn send(
        &self,
        request: neutral::HostHttpRequest,
        sink: Arc<neutral::HttpSink>,
    ) -> Result<(), neutral::HostError> {
        let sink = Arc::new(HttpSink(sink));
        self.0.send(request.into(), sink).map_err(Into::into)
    }
}
