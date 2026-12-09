//! Shared HTTP plumbing: one client, sending a request once, error classification,
//! and the channel-backed event stream every provider returns.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use manifatura_core::{Abort, ErrorKind, ProviderError, Response, StreamEvent};
use tokio::sync::mpsc;

pub(crate) fn client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                // Per read, so long generations are fine; a stalled stream fails.
                .read_timeout(Duration::from_secs(180))
                .build()
                .expect("HTTP client")
        })
        .clone()
}

pub(crate) enum SendError {
    Aborted,
    Failed(ProviderError),
}

/// Sends a request once. Only a successful response is returned; a failure carries the wait
/// the provider asked for (`retry-after`), and retrying is the app's (a `ModelError` hook).
pub(crate) async fn send(
    build: impl Fn() -> reqwest::RequestBuilder,
    abort: &Abort,
) -> Result<reqwest::Response, SendError> {
    let result = tokio::select! {
        r = build().send() => r,
        _ = abort.aborted() => return Err(SendError::Aborted),
    };
    match result {
        Ok(resp) if resp.status().is_success() => Ok(resp),
        Ok(resp) => {
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s >= 0.0)
                .map(Duration::from_secs_f64);
            let body = resp.text().await.unwrap_or_default();
            let mut e = classify(status, &body);
            e.retry_after = retry_after;
            Err(SendError::Failed(e))
        }
        Err(e) => Err(SendError::Failed(ProviderError::new(
            ErrorKind::Network,
            error_chain(&e),
        ))),
    }
}

pub(crate) fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

pub(crate) fn classify(status: u16, body: &str) -> ProviderError {
    let lower = body.to_ascii_lowercase();
    let overflow = [
        "prompt is too long",
        "context_length_exceeded",
        "maximum context length",
        "context window",
        "too many tokens",
        "exceeds the context",
        "request too large",
    ]
    .iter()
    .any(|m| lower.contains(m));
    let kind = match status {
        _ if overflow => ErrorKind::ContextOverflow,
        401 | 403 => ErrorKind::Auth,
        408 => ErrorKind::Network,
        429 => ErrorKind::RateLimited,
        500..=599 => ErrorKind::Server,
        400..=499 => ErrorKind::InvalidRequest,
        _ => ErrorKind::Other,
    };
    let mut body = body.trim().to_string();
    if body.len() > 2000 {
        let cut = body.floor_char_boundary(2000);
        body.truncate(cut);
        body.push('…');
    }
    ProviderError::new(kind, format!("HTTP {status}: {body}"))
}

/// Runs `f` on a task and exposes what it sends as the provider stream. Dropping the stream
/// stops the task at its next send.
pub(crate) fn spawn_stream<F, Fut>(f: F) -> BoxStream<'static, StreamEvent>
where
    F: FnOnce(mpsc::Sender<StreamEvent>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(f(tx));
    futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|e| (e, rx)) })
        .boxed()
}

/// Sends the final response.
pub(crate) async fn finish(tx: &mpsc::Sender<StreamEvent>, r: Response) {
    let _ = tx.send(StreamEvent::Done(r)).await;
}
