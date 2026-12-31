//! Loopback-only Streamable HTTP transport for MCP (using existing `hyper` dependency).
//!
//! Security invariants:
//! - Strictly binds to loopback (`127.0.0.1` or `::1`). Non-loopback bind addresses are rejected.
//! - Rejects non-loopback `Origin` headers to prevent DNS rebinding / browser CSRF.
//! - Requires `Authorization: Bearer <token>` on every request (random per-launch token unless provided).
//! - Supports `POST /mcp` (JSON-RPC request/notification), `GET /mcp` (SSE notifications),
//!   and `DELETE /mcp` (explicit client session teardown).

use crate::mcp::engine::RequestDispatcher;
use crate::mcp::policy::PolicyConfig;
use crate::mcp::protocol::{
    ERR_INVALID_REQUEST, ERR_PARSE, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use hyper::body::{Body as _, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

pub struct HttpConfig {
    pub bind: SocketAddr,
    pub bearer_token: String,
    pub policy: PolicyConfig,
}

/// Minimal streaming/buffered body implementing `hyper::body::Body` without needing `http-body-util`.
enum HttpBody {
    Full(Option<Bytes>),
    Stream(mpsc::UnboundedReceiver<Bytes>),
}

impl hyper::body::Body for HttpBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<std::result::Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        match &mut *self {
            Self::Full(slot) => match slot.take() {
                Some(bytes) if !bytes.is_empty() => {
                    Poll::Ready(Some(Ok(hyper::body::Frame::data(bytes))))
                }
                _ => Poll::Ready(None),
            },
            Self::Stream(rx) => match rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(hyper::body::Frame::data(chunk)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

async fn read_body_bounded(mut body: Incoming) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let frame = frame.context("read HTTP body frame")?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > MAX_BODY_BYTES {
                bail!("HTTP request body exceeds {MAX_BODY_BYTES} bytes");
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(buf)
}

fn origin_is_safe(req: &Request<Incoming>) -> bool {
    let Some(origin) = req.headers().get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    )
}

fn token_matches(req: &Request<Incoming>, expected: &str) -> bool {
    let Some(auth) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(provided) = auth.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn json_response(status: StatusCode, body: String, session_id: Option<&str>) -> Response<HttpBody> {
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header("Cache-Control", "no-store");
    if let Some(sid) = session_id {
        builder = builder.header("Mcp-Session-Id", sid);
    }
    builder
        .body(HttpBody::Full(Some(Bytes::from(body))))
        .unwrap()
}

fn empty_response(status: StatusCode, session_id: Option<&str>) -> Response<HttpBody> {
    let mut builder = Response::builder()
        .status(status)
        .header("Cache-Control", "no-store");
    if let Some(sid) = session_id {
        builder = builder.header("Mcp-Session-Id", sid);
    }
    builder.body(HttpBody::Full(None)).unwrap()
}

pub async fn run_http(
    dispatcher: Arc<dyn RequestDispatcher>,
    config: HttpConfig,
    shutdown: CancellationToken,
) -> Result<()> {
    ensure!(
        config.bind.ip().is_loopback(),
        "安全限制：MCP Streamable HTTP 仅允许绑定回环地址（127.0.0.1 或 [::1]），拒绝绑定 {}",
        config.bind
    );

    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("绑定 MCP HTTP 监听地址 {} 失败", config.bind))?;
    let actual_addr = listener.local_addr()?;

    // Print startup info strictly to stderr so automated callers can read it safely.
    eprintln!("OpenUUYC MCP Streamable HTTP listening on http://{actual_addr}/mcp");
    eprintln!("Authorization: Bearer {}", config.bearer_token);
    tracing::info!(addr = %actual_addr, "MCP Streamable HTTP server started");

    let token = Arc::new(config.bearer_token);
    let policy = Arc::new(config.policy);

    loop {
        let (stream, _peer) = tokio::select! {
            _ = shutdown.cancelled() => break,
            accepted = listener.accept() => accepted.context("accept MCP HTTP connection")?,
        };

        let disp = Arc::clone(&dispatcher);
        let tok = Arc::clone(&token);
        let pol = Arc::clone(&policy);
        let conn_stop = shutdown.clone();

        crate::spawn_boxed(async move {
            let io = TokioIo(stream);
            let service = service_fn(move |req: Request<Incoming>| {
                let disp = Arc::clone(&disp);
                let tok = Arc::clone(&tok);
                let pol = Arc::clone(&pol);
                let stop = conn_stop.clone();
                async move {
                    Ok::<_, Infallible>(handle_http_request(req, disp, &tok, &pol, stop).await)
                }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .keep_alive(true)
                .serve_connection(io, service);
            if let Err(err) = conn.await {
                tracing::debug!(%err, "MCP HTTP connection ended");
            }
        });
    }

    Ok(())
}

async fn handle_http_request(
    req: Request<Incoming>,
    dispatcher: Arc<dyn RequestDispatcher>,
    expected_token: &str,
    policy: &PolicyConfig,
    shutdown: CancellationToken,
) -> Response<HttpBody> {
    if !origin_is_safe(&req) {
        return json_response(
            StatusCode::FORBIDDEN,
            r#"{"error":"forbidden non-loopback Origin"}"#.into(),
            None,
        );
    }
    if !token_matches(&req, expected_token) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            r#"{"error":"missing or invalid Bearer token"}"#.into(),
            None,
        );
    }
    if req.uri().path() != "/mcp" {
        return json_response(
            StatusCode::NOT_FOUND,
            r#"{"error":"use /mcp endpoint"}"#.into(),
            None,
        );
    }

    let session_id = req
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    match *req.method() {
        Method::POST => {
            let bytes = match read_body_bounded(req.into_body()).await {
                Ok(b) => b,
                Err(err) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        serde_json::to_string(&JsonRpcResponse::err(
                            crate::mcp::protocol::RequestId::Number(0),
                            ERR_PARSE,
                            err.to_string(),
                            None,
                        ))
                        .unwrap(),
                        Some(&session_id),
                    );
                }
            };
            let rpc: JsonRpcRequest = match serde_json::from_slice(&bytes) {
                Ok(r) => r,
                Err(err) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        serde_json::to_string(&JsonRpcResponse::err(
                            crate::mcp::protocol::RequestId::Number(0),
                            ERR_PARSE,
                            format!("JSON parse error: {err}"),
                            None,
                        ))
                        .unwrap(),
                        Some(&session_id),
                    );
                }
            };
            if rpc.jsonrpc != "2.0" {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    serde_json::to_string(&JsonRpcResponse::err(
                        rpc.id.unwrap_or(crate::mcp::protocol::RequestId::Number(0)),
                        ERR_INVALID_REQUEST,
                        "jsonrpc must be \"2.0\"",
                        None,
                    ))
                    .unwrap(),
                    Some(&session_id),
                );
            }
            let noop_progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync> = Arc::new(|_| {});
            match dispatcher
                .handle_request(
                    &session_id,
                    "http",
                    policy,
                    rpc,
                    shutdown.child_token(),
                    noop_progress,
                )
                .await
            {
                Some(resp) => json_response(
                    StatusCode::OK,
                    serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into()),
                    Some(&session_id),
                ),
                None => empty_response(StatusCode::ACCEPTED, Some(&session_id)),
            }
        }
        Method::GET => {
            let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
            let mut notif_rx = dispatcher.subscribe_notifications();
            let stop = shutdown.clone();
            crate::spawn_boxed(async move {
                let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(20));
                keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = keepalive.tick() => {
                            if tx.send(Bytes::from_static(b": keepalive\n\n")).is_err() {
                                break;
                            }
                        }
                        item = notif_rx.recv() => match item {
                            Ok(notif) => {
                                if let Ok(json) = serde_json::to_string(&notif) {
                                    let frame = format!("event: message\ndata: {json}\n\n");
                                    if tx.send(Bytes::from(frame)).is_err() {
                                        break;
                                    }
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            });
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header("Cache-Control", "no-cache")
                .header("Mcp-Session-Id", &session_id)
                .body(HttpBody::Stream(rx))
                .unwrap()
        }
        Method::DELETE => {
            dispatcher.on_client_disconnected(&session_id).await;
            empty_response(StatusCode::NO_CONTENT, Some(&session_id))
        }
        _ => empty_response(StatusCode::METHOD_NOT_ALLOWED, None),
    }
}

/// Minimal `hyper::rt::Read` / `hyper::rt::Write` adapter for `tokio::net::TcpStream`.
struct TokioIo<T>(T);

impl<T: tokio::io::AsyncRead + Unpin> hyper::rt::Read for TokioIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<std::io::Result<()>> {
        let mut read_buf = tokio::io::ReadBuf::uninit(unsafe { buf.as_mut() });
        match Pin::new(&mut self.0).poll_read(cx, &mut read_buf) {
            Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                unsafe { buf.advance(n) };
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> hyper::rt::Write for TokioIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
