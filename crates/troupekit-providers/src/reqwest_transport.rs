use crate::transport::{Body, HttpError, HttpErrorKind, HttpRequest, HttpResponse, Transport};
use async_trait::async_trait;
use std::time::Duration;
use troupekit_core::error::ProviderError;

/// The default HTTP transport for model providers, on reqwest with rustls.
///
/// A connect timeout and a per-read timeout turn a silent server into
/// `Timeout`; other failures are `Network`, with URLs stripped. Redirects
/// are never followed, so a key header never reaches another host; a 3xx
/// comes back as the reply. It does not guard addresses: give tools a
/// guarded transport instead.
///
/// A connect failure is `Connect` (no byte left, so nothing is billed) only
/// on a client this type built itself, which has retries and redirects off.
/// On a client from [`ReqwestTransport::from_client`] it is `Network`.
#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    connect_is_unsent: bool,
}

impl ReqwestTransport {
    /// Builds a transport with a 30 s connect timeout and a 300 s read
    /// timeout, long enough for a slow first token.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] of kind `Network` when the HTTP client
    /// cannot start.
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_timeouts(Duration::from_secs(30), Duration::from_secs(300))
    }

    /// Builds a transport with the given `connect` timeout and per-read
    /// `read` timeout, with redirect following and retries off.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] of kind `Network` when the HTTP client
    /// cannot start.
    pub fn with_timeouts(connect: Duration, read: Duration) -> Result<Self, ProviderError> {
        let client = builder(connect, read)
            .build()
            .map_err(|e| map_error(e, false))?;
        Ok(Self {
            client,
            connect_is_unsent: true,
        })
    }

    /// Wraps an existing `client`, keeping its own settings.
    ///
    /// Timeouts, retries and redirects are whatever the client was built
    /// with, so a connect failure is reported as `Network` (billed).
    pub fn from_client(client: reqwest::Client) -> Self {
        Self {
            client,
            connect_is_unsent: false,
        }
    }
}

/// The client builder behind [`ReqwestTransport::with_timeouts`]: timeouts
/// set, redirects and retries off.
fn builder(connect: Duration, read: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .read_timeout(read)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
}

#[async_trait]
impl Transport for ReqwestTransport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        let method = reqwest::Method::from_bytes(request.method.as_str().as_bytes())
            .map_err(|e| HttpError::new(HttpErrorKind::Invalid, e.to_string()))?;
        let mut builder = self.client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let reply = builder
            .send()
            .await
            .map_err(|e| map_error(e, self.connect_is_unsent))?;
        let status = reply.status().as_u16();
        let url = reply.url().to_string();
        let headers = reply
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (k.as_str().to_owned(), v.to_owned()))
            })
            .collect();
        Ok(HttpResponse {
            status,
            url,
            headers,
            body: Box::new(ReqwestBody(reply)),
            truncated: false,
        })
    }
}

struct ReqwestBody(reqwest::Response);

#[async_trait]
impl Body for ReqwestBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        Ok(self
            .0
            .chunk()
            .await
            .map_err(|e| map_error(e, false))?
            .map(|bytes| bytes.to_vec()))
    }
}

fn map_error(err: reqwest::Error, connect_is_unsent: bool) -> HttpError {
    let kind = if err.is_connect() && connect_is_unsent {
        HttpErrorKind::Connect
    } else if err.is_timeout() {
        HttpErrorKind::Timeout
    } else {
        HttpErrorKind::Network
    };
    let err = err.without_url();
    let mut message = err.to_string();
    let mut source = std::error::Error::source(&err);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    HttpError::new(kind, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const PREFACE_LEN: usize = 24;
    const TYPE_HEADERS: u8 = 0x1;
    const TYPE_RST_STREAM: u8 = 0x3;
    const TYPE_SETTINGS: u8 = 0x4;
    const FLAG_ACK: u8 = 0x1;
    const REFUSED_STREAM: u32 = 0x7;

    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let len = payload.len() as u32;
        assert!(len < 1 << 24);
        assert!(stream < 1 << 31);
        let mut out = Vec::with_capacity(9 + payload.len());
        out.extend_from_slice(&len.to_be_bytes()[1..]);
        out.push(kind);
        out.push(flags);
        out.extend_from_slice(&stream.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    async fn refuse_every_stream(mut socket: TcpStream, headers_seen: Arc<AtomicUsize>) {
        let mut preface = [0u8; PREFACE_LEN];
        socket.read_exact(&mut preface).await.unwrap();
        socket
            .write_all(&frame(TYPE_SETTINGS, 0, 0, &[]))
            .await
            .unwrap();
        loop {
            let mut head = [0u8; 9];
            if socket.read_exact(&mut head).await.is_err() {
                return;
            }
            let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
            let kind = head[3];
            let flags = head[4];
            let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fff_ffff;
            let mut payload = vec![0u8; len];
            if socket.read_exact(&mut payload).await.is_err() {
                return;
            }
            let reply = match kind {
                TYPE_SETTINGS if flags & FLAG_ACK == 0 => {
                    Some(frame(TYPE_SETTINGS, FLAG_ACK, 0, &[]))
                }
                TYPE_HEADERS => {
                    headers_seen.fetch_add(1, Ordering::SeqCst);
                    Some(frame(
                        TYPE_RST_STREAM,
                        0,
                        stream,
                        &REFUSED_STREAM.to_be_bytes(),
                    ))
                }
                _ => None,
            };
            if let Some(reply) = reply
                && socket.write_all(&reply).await.is_err()
            {
                return;
            }
        }
    }

    #[tokio::test]
    async fn a_refused_stream_is_not_resent_nor_reported_as_unsent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let headers_seen = Arc::new(AtomicUsize::new(0));
        let counter = headers_seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                tokio::spawn(refuse_every_stream(socket, counter.clone()));
            }
        });

        let client = builder(Duration::from_secs(5), Duration::from_secs(5))
            .http2_prior_knowledge()
            .build()
            .unwrap();
        let transport = ReqwestTransport {
            client,
            connect_is_unsent: true,
        };
        let request = HttpRequest::get(&format!("http://{addr}/"));
        let outcome = tokio::time::timeout(Duration::from_secs(10), transport.send(request))
            .await
            .expect("the request must finish");
        server.abort();

        let error = outcome.err().expect("a refused stream is an error");
        assert_eq!(headers_seen.load(Ordering::SeqCst), 1);
        assert_ne!(error.kind, HttpErrorKind::Connect);
        assert_eq!(error.kind, HttpErrorKind::Network);
    }
}
