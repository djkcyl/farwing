//! Pure stdin/stdout NDJSON transport for MCP.
//!
//! Never touches console attachment or logs to stdout — stdout carries strictly
//! newline-delimited JSON-RPC 2.0 frames. Supports concurrent in-flight requests,
//! `notifications/cancelled`, `notifications/progress`, and resource update notifications.

use crate::mcp::engine::RequestDispatcher;
use crate::mcp::policy::PolicyConfig;
use crate::mcp::protocol::{
    ERR_INVALID_REQUEST, ERR_PARSE, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    OutgoingMessage, RequestId,
};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub async fn run_stdio(
    dispatcher: Arc<dyn RequestDispatcher>,
    policy: PolicyConfig,
    client_label: String,
    shutdown: CancellationToken,
) -> Result<()> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutgoingMessage>();
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<String>();

    // Dedicated blocking stdin reader thread (Windows pipe handles work cleanly on blocking IO).
    let reader_stop = shutdown.clone();
    std::thread::Builder::new()
        .name("mcp-stdio-in".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            let mut line = String::new();
            loop {
                if reader_stop.is_cancelled() {
                    break;
                }
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break, // EOF
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if in_tx.send(trimmed.to_owned()).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::debug!(%err, "mcp stdio stdin closed");
                        break;
                    }
                }
            }
        })
        .context("spawn mcp stdin reader")?;

    // Dedicated stdout writer task (serialized writes, flushed per frame).
    let writer_handle = crate::spawn_blocking_boxed(move || {
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        while let Some(msg) = out_rx.blocking_recv() {
            match serde_json::to_string(&msg) {
                Ok(line) => {
                    if handle.write_all(line.as_bytes()).is_err()
                        || handle.write_all(b"\n").is_err()
                        || handle.flush().is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    tracing::error!(%err, "failed to serialize outgoing MCP message");
                }
            }
        }
    });

    // Subscribe to backend notifications (resource updates, etc.).
    let mut notif_rx = dispatcher.subscribe_notifications();
    let notif_out = out_tx.clone();
    let notif_stop = shutdown.clone();
    let notif_task = crate::spawn_boxed(async move {
        loop {
            tokio::select! {
                _ = notif_stop.cancelled() => break,
                item = notif_rx.recv() => match item {
                    Ok(notif) => {
                        if notif_out.send(OutgoingMessage::Notification(notif)).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });

    let inflight: Arc<Mutex<HashMap<RequestId, CancellationToken>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let tasks = tokio_util::task::TaskTracker::new();
    let client_id = uuid::Uuid::new_v4().to_string();

    loop {
        let line = tokio::select! {
            _ = shutdown.cancelled() => break,
            next = in_rx.recv() => match next {
                Some(line) => line,
                None => break,
            }
        };

        let request: JsonRpcRequest = match serde_json::from_slice(line.as_bytes()) {
            Ok(req) => req,
            Err(err) => {
                let _ = out_tx.send(OutgoingMessage::Response(JsonRpcResponse::err(
                    RequestId::Number(0),
                    ERR_PARSE,
                    format!("JSON parse error: {err}"),
                    None,
                )));
                continue;
            }
        };

        if request.jsonrpc != "2.0" {
            if let Some(id) = request.id {
                let _ = out_tx.send(OutgoingMessage::Response(JsonRpcResponse::err(
                    id,
                    ERR_INVALID_REQUEST,
                    "jsonrpc must be \"2.0\"",
                    None,
                )));
            }
            continue;
        }

        // Handle cancellation notifications immediately without blocking.
        if request.method == "notifications/cancelled" {
            if let Some(target_id) = request
                .params
                .as_ref()
                .and_then(|p| p.get("requestId"))
                .and_then(|v| serde_json::from_value::<RequestId>(v.clone()).ok())
            {
                if let Some(tok) = inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&target_id)
                {
                    tok.cancel();
                }
            }
            continue;
        }

        let req_cancel = shutdown.child_token();
        let req_id_for_cleanup = request.id.clone();
        if let Some(id) = &req_id_for_cleanup {
            inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone(), req_cancel.clone());
        }

        let disp = Arc::clone(&dispatcher);
        let pol = policy.clone();
        let out = out_tx.clone();
        let inflight_ref = Arc::clone(&inflight);
        let cid = client_id.clone();
        let clabel = client_label.clone();

        tasks.spawn(crate::box_fut(async move {
            let progress_tx = out.clone();
            let progress_cb: Arc<dyn Fn(JsonRpcNotification) + Send + Sync> =
                Arc::new(move |n| {
                    let _ = progress_tx.send(OutgoingMessage::Notification(n));
                });

            let response = disp
                .handle_request(&cid, &clabel, &pol, request, req_cancel, progress_cb)
                .await;

            if let Some(id) = &req_id_for_cleanup {
                inflight_ref
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(id);
            }

            if let Some(resp) = response {
                let _ = out.send(OutgoingMessage::Response(resp));
            }
        }));
    }

    // If shutdown was triggered (e.g. Ctrl+C), cancel in-flight requests;
    // on normal stdin EOF, allow already-queued requests to finish and flush cleanly.
    if shutdown.is_cancelled() {
        for (_, tok) in inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            tok.cancel();
        }
    }
    tasks.close();
    tasks.wait().await;
    dispatcher.on_client_disconnected(&client_id).await;
    notif_task.abort();
    drop(out_tx);
    let _ = writer_handle.await;
    Ok(())
}
