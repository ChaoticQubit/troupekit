use crate::host::{HOST_IDLE, HostJob, HostTransport, HttpSink, MAX_STUCK, Stuck};
use crate::records::{HostError, HostHeader, HostHttpRequest};
use async_trait::async_trait;
use std::any::Any;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use troupekit_core::http::{Body, HttpError, HttpErrorKind, HttpRequest, HttpResponse, Transport};

pub(crate) const CHUNK_QUEUE: usize = 64;
const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];

type Sent = Result<Result<(), HostError>, Box<dyn Any + Send>>;

/// The response head a host transport reports first.
#[derive(Debug)]
pub(crate) struct Head {
    pub status: u16,
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// Wraps host transport `host` as a core transport for one vendor: it
/// sends only to URLs under `base`, plain `http` only when `plain_ok`,
/// refuses a reported redirect and a final URL on another origin, and
/// ends a body past `cap` bytes with `Rejected`.
pub(crate) fn wrap_transport(
    host: Arc<dyn HostTransport>,
    base: &str,
    plain_ok: bool,
    cap: usize,
) -> Arc<dyn Transport> {
    let base = base.trim_end_matches('/').to_string();
    assert!(base.starts_with("https://") || base.starts_with("http://"));
    assert!(cap > 0);
    Arc::new(HostTransportAdapter {
        host,
        base,
        plain_ok,
        cap,
        stuck: Stuck::default(),
    })
}

struct HostTransportAdapter {
    host: Arc<dyn HostTransport>,
    base: String,
    plain_ok: bool,
    cap: usize,
    stuck: Stuck,
}

impl HostTransportAdapter {
    fn check(&self, url: &str) -> Result<(), HttpError> {
        if url.starts_with("http://") && !self.plain_ok {
            return Err(HttpError::new(
                HttpErrorKind::Blocked,
                "host transport refuses plain http for a vendor with a key",
            ));
        }
        let under_base = url
            .strip_prefix(&self.base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'));
        if !under_base {
            return Err(HttpError::new(
                HttpErrorKind::Blocked,
                format!("host transport only sends to {}", self.base),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl Transport for HostTransportAdapter {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.check(&req.url)?;
        let asked = origin(&req.url);
        assert!(asked.is_some());
        let request = HostHttpRequest {
            method: req.method.as_str().to_string(),
            url: req.url.clone(),
            headers: req
                .headers
                .iter()
                .map(|(name, value)| HostHeader::new(name.clone(), value.clone()))
                .collect(),
            body: req.body.clone().unwrap_or_default(),
        };
        let (head_tx, mut head_rx) = oneshot::channel();
        let (chunk_tx, chunk_rx) = mpsc::channel(CHUNK_QUEUE);
        let sink = Arc::new(HttpSink::open(head_tx, chunk_tx, self.cap));
        let host = self.host.clone();
        let job_sink = sink.clone();
        let Some(mut job) = self.stuck.spawn(move || host.send(request, job_sink)) else {
            return Err(HttpError::new(
                HttpErrorKind::Blocked,
                format!(
                    "host transport is refused: {MAX_STUCK} earlier sends still run past the {} s timeout",
                    HOST_IDLE.as_secs()
                ),
            ));
        };
        let (head, finished) = tokio::select! {
            head = &mut head_rx => (head.ok(), None),
            sent = &mut job => (head_rx.try_recv().ok(), Some(sent)),
            () = tokio::time::sleep(HOST_IDLE) => {
                sink.close();
                job.abandon();
                return Err(stalled("a response head"));
            }
        };
        let Some(head) = head else {
            sink.close();
            return Err(HttpError::new(HttpErrorKind::Network, no_head(finished)));
        };
        if REDIRECTS.contains(&head.status) {
            sink.close();
            return Err(HttpError::new(
                HttpErrorKind::Rejected,
                format!(
                    "host transport reported redirect {}; troupekit never follows one",
                    head.status
                ),
            ));
        }
        if origin(&head.url) != asked {
            sink.close();
            return Err(HttpError::new(
                HttpErrorKind::Rejected,
                "host transport's final URL is on another origin",
            ));
        }
        let body = HostBody {
            chunks: chunk_rx,
            job: match finished {
                Some(sent) => {
                    sink.close();
                    Done::Finished(failure(sent))
                }
                None => Done::Running(job),
            },
            sink,
        };
        Ok(HttpResponse {
            status: head.status,
            url: head.url,
            headers: head.headers,
            body: Box::new(body),
            truncated: false,
        })
    }
}

fn no_head(finished: Option<Result<Sent, tokio::task::JoinError>>) -> String {
    match finished.map(failure) {
        Some(Some(message)) => message,
        _ => "host transport returned without a response head".into(),
    }
}

fn failure(sent: Result<Sent, tokio::task::JoinError>) -> Option<String> {
    match sent {
        Ok(Ok(Ok(()))) => None,
        Ok(Ok(Err(error))) => Some(format!("host transport: {}", error.message)),
        Ok(Err(_)) | Err(_) => Some("host transport panicked".into()),
    }
}

enum Done {
    Running(HostJob<Result<(), HostError>>),
    Finished(Option<String>),
}

struct HostBody {
    chunks: mpsc::Receiver<Result<Vec<u8>, HttpError>>,
    job: Done,
    sink: Arc<HttpSink>,
}

fn stalled(what: &str) -> HttpError {
    HttpError::new(
        HttpErrorKind::Timeout,
        format!(
            "host transport sent no {what} for {} s",
            HOST_IDLE.as_secs()
        ),
    )
}

#[async_trait]
impl Body for HostBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        if let Ok(next) = tokio::time::timeout(HOST_IDLE, self.next_chunk()).await {
            return next;
        }
        self.sink.close();
        if let Done::Running(job) = &self.job {
            job.abandon();
        }
        Err(stalled("body chunk"))
    }
}

impl HostBody {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        if let Done::Running(job) = &mut self.job {
            tokio::select! {
                got = self.chunks.recv() => {
                    if let Some(got) = got {
                        return got.map(Some);
                    }
                }
                sent = job => {
                    self.sink.close();
                    self.job = Done::Finished(failure(sent));
                }
            }
        }
        match self.chunks.recv().await {
            Some(got) => got.map(Some),
            None => match &mut self.job {
                Done::Finished(failed) => match failed.take() {
                    Some(message) => Err(HttpError::new(HttpErrorKind::Network, message)),
                    None => Ok(None),
                },
                Done::Running(_) => Ok(None),
            },
        }
    }
}

impl Drop for HostBody {
    fn drop(&mut self) {
        self.sink.close();
    }
}

/// Returns `scheme://authority` of `url` in lower case, with the
/// scheme's default port (`https` 443, `http` 80) dropped so both
/// spellings of one origin match; `None` for a URL without a scheme or
/// with user info in its authority.
pub(crate) fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "https" => Some(":443"),
        "http" => Some(":80"),
        _ => None,
    };
    let authority = match default.and_then(|port| authority.strip_suffix(port)) {
        Some(host) if !host.is_empty() && (!host.contains(':') || host.ends_with(']')) => host,
        _ => authority,
    };
    assert!(!authority.is_empty());
    Some(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}
