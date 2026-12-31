//! Honest Linux host-side `OUMCP01` responder.
//!
//! Linux hosts do not implement Windows UIA/OCR/host-agent extensions yet.
//! Returning explicit capabilities and `UNSUPPORTED_PLATFORM` lets controllers
//! fall back cleanly to standard video/input/terminal/file channels.

use super::protocol::{
    HostCapabilities, McpPeerRequest, McpPeerResponse, PROTOCOL_VERSION, Reassembler, WireEnvelope,
    encode_chunks,
};
use crate::features::host::Lease;
use crate::features::host::displays::Session as DisplaySession;
use anyhow::Result;
use bytes::Bytes;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};

const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const BUFFER_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct HostBinding {
    incoming: mpsc::UnboundedSender<Vec<u8>>,
    cancel: CancellationToken,
}

impl HostBinding {
    pub(crate) fn receive(&self, data: &[u8]) {
        let _ = self.incoming.send(data.to_vec());
    }

    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }
}

pub(crate) fn bind(
    channel: Arc<RTCDataChannel>,
    lease: Lease,
    _connected: Arc<AtomicBool>,
    _displays: Arc<DisplaySession>,
    parent_cancel: CancellationToken,
) -> HostBinding {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let cancel = parent_cancel.child_token();
    let task_cancel = cancel.clone();

    crate::spawn_boxed(async move {
        let reassembler = Mutex::new(Reassembler::default());
        let send_lock = tokio::sync::Mutex::new(());
        loop {
            let raw = tokio::select! {
                biased;
                _ = task_cancel.cancelled() => break,
                msg = rx.recv() => match msg {
                    Some(m) => m,
                    None => break,
                }
            };
            let parsed = {
                let mut r = reassembler.lock().unwrap_or_else(|e| e.into_inner());
                r.push(&raw)
            };
            let Ok(Some((req_id, WireEnvelope::Request(request)))) = parsed else {
                continue;
            };
            let resp = match request {
                McpPeerRequest::Hello { .. } => McpPeerResponse::HelloAck {
                    capabilities: HostCapabilities {
                        protocol_version: PROTOCOL_VERSION,
                        openuuyc_version: env!("CARGO_PKG_VERSION").to_owned(),
                        is_assistance: lease.is_assistance(),
                        terminal_allowed: lease.terminal_access(),
                        terminal_admin_allowed: false,
                        file_access_allowed: lease.file_access(),
                        clipboard_allowed: lease.clipboard_settings().enabled,
                        display_virtual_allowed: false,
                        window_protection_active: false,
                        assist_temp_exec: lease.assist_temp_exec(),
                        assist_temp_files: lease.assist_temp_files(),
                        features: Vec::new(),
                    },
                },
                _ => McpPeerResponse::Error {
                    code: "UNSUPPORTED_PLATFORM".to_owned(),
                    message: "Linux 被控端暂不支持 OUMCP01 主机扩展接口，请使用标准视频/键鼠/终端/文件通道".to_owned(),
                },
            };
            let _ = send_response(&channel, &send_lock, req_id, resp).await;
        }
    });

    HostBinding {
        incoming: tx,
        cancel,
    }
}

async fn send_response(
    channel: &Arc<RTCDataChannel>,
    send_lock: &tokio::sync::Mutex<()>,
    req_id: u64,
    resp: McpPeerResponse,
) -> Result<()> {
    let frames = encode_chunks(req_id, &WireEnvelope::Response(resp))?;
    tokio::time::timeout(SEND_TIMEOUT, async {
        let _guard = send_lock.lock().await;
        for frame in frames {
            while channel.buffered_amount().await + frame.len() > BUFFER_LIMIT {
                if channel.ready_state() != RTCDataChannelState::Open {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            if channel.ready_state() != RTCDataChannelState::Open {
                return Ok(());
            }
            channel.send(&Bytes::from(frame)).await?;
        }
        Ok(())
    })
    .await??;
    Ok(())
}
