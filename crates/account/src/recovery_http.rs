//! Buffered HTTP/1.1 request and response helpers for [`crate::recovery`].

use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderMap, HeaderName, HeaderValue, HOST};
use http::{Method, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;

/// Buffered HTTP request that can be safely replayed while in `PreWrite` or
/// when the method is idempotent.
#[derive(Clone, Debug)]
pub(crate) struct BufferedRequest {
    pub(crate) method: Method,
    pub(crate) url: reqwest::Url,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Option<Bytes>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) is_sse: bool,
}

impl BufferedRequest {
    /// Returns `true` for requests safe to replay even after HTTP bytes were
    /// written (`GET`, `HEAD`, and SSE connection establishment).
    pub(crate) fn is_idempotent(&self) -> bool {
        self.is_sse || self.method == Method::GET || self.method == Method::HEAD
    }

    pub(crate) fn from_reqwest(
        request: &reqwest::Request,
        timeout: Option<Duration>,
        is_sse: bool,
    ) -> Option<Self> {
        let body = match request.body() {
            None => None,
            Some(body) => Some(Bytes::copy_from_slice(body.as_bytes()?)),
        };
        Some(Self {
            method: request.method().clone(),
            url: request.url().clone(),
            headers: request.headers().clone(),
            body,
            timeout,
            is_sse,
        })
    }
}

/// Response returned from [`crate::recovery::RecoveryOrigin`]'s hyper HTTP/1.1 transport.
pub(crate) enum RecoveryBody {
    Buffered(Bytes),
    Stream(Incoming),
}

pub(crate) struct RecoveryResponse {
    pub(crate) url: reqwest::Url,
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: RecoveryBody,
}

/// Structured failure from a recovery transport attempt, distinguishing errors
/// before any HTTP bytes were sent from errors after sending began.
#[derive(Debug, Clone)]
pub(crate) enum RecoveryError {
    /// Failed before sending any HTTP request bytes (DNS, TCP connect, TLS).
    /// Safe to retry for every method including `POST`.
    PreWrite(String),
    /// Peer presented an invalid or untrusted certificate; never downgrade TLS.
    Certificate(String),
    /// Failed after TLS succeeded and HTTP request writing started.
    /// Non-idempotent requests must not replay after this error.
    PostWrite(String),
}

impl RecoveryError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::PreWrite(msg) | Self::Certificate(msg) | Self::PostWrite(msg) => msg,
        }
    }

    pub(crate) fn may_retry(&self, request: &BufferedRequest) -> bool {
        match self {
            Self::PreWrite(_) | Self::Certificate(_) => true,
            Self::PostWrite(_) => request.is_idempotent(),
        }
    }
}

pub(crate) async fn send_http1<S>(
    stream: S,
    request: &BufferedRequest,
) -> Result<RecoveryResponse, RecoveryError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| RecoveryError::PreWrite(format!("HTTP/1.1 handshake: {e}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let host = request
        .url
        .host_str()
        .ok_or_else(|| RecoveryError::PreWrite("request URL missing host".into()))?;
    let host_header = match request.url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let path_and_query = match request.url.query() {
        Some(q) => format!("{}?{q}", request.url.path()),
        None => request.url.path().to_string(),
    };
    let mut builder = hyper::Request::builder()
        .method(request.method.clone())
        .uri(&path_and_query);
    for (name, value) in &request.headers {
        if name == HOST || name == http::header::CONTENT_LENGTH {
            continue;
        }
        builder = builder.header(name, value);
    }
    if let Ok(host_val) = HeaderValue::from_str(&host_header) {
        builder = builder.header(HOST, host_val);
    }
    let body_bytes = request.body.clone().unwrap_or_default();
    if !body_bytes.is_empty() {
        builder = builder.header(
            HeaderName::from_static("content-length"),
            HeaderValue::from_str(&body_bytes.len().to_string()).expect("decimal digits"),
        );
    }
    let req = builder
        .body(Full::new(body_bytes))
        .map_err(|e| RecoveryError::PreWrite(format!("HTTP request build: {e}")))?;

    // From this point HTTP request bytes may leave the socket.
    let deadline = request.timeout.map(|t| tokio::time::Instant::now() + t);
    let send_fut = sender.send_request(req);
    let resp = match deadline {
        Some(until) => tokio::time::timeout_at(until, send_fut)
            .await
            .map_err(|_| RecoveryError::PostWrite("HTTP response header timed out".into()))?
            .map_err(|e| RecoveryError::PostWrite(format!("HTTP request failed: {e}")))?,
        None => send_fut
            .await
            .map_err(|e| RecoveryError::PostWrite(format!("HTTP request failed: {e}")))?,
    };
    let status = resp.status();
    let headers = resp.headers().clone();
    if request.is_sse {
        return Ok(RecoveryResponse {
            url: request.url.clone(),
            status,
            headers,
            body: RecoveryBody::Stream(resp.into_body()),
        });
    }
    let collect_fut = resp.into_body().collect();
    let collected = match deadline {
        Some(until) => tokio::time::timeout_at(until, collect_fut)
            .await
            .map_err(|_| RecoveryError::PostWrite("HTTP response body timed out".into()))?
            .map_err(|e| RecoveryError::PostWrite(format!("HTTP response body failed: {e}")))?,
        None => collect_fut
            .await
            .map_err(|e| RecoveryError::PostWrite(format!("HTTP response body failed: {e}")))?,
    };
    Ok(RecoveryResponse {
        url: request.url.clone(),
        status,
        headers,
        body: RecoveryBody::Buffered(collected.to_bytes()),
    })
}
