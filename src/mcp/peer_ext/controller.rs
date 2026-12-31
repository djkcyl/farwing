//! Controller-side `OUMCP01` multiplexed RPC client over `BINARY_DATA_CHANNEL`.

use super::protocol::{
    HostCapabilities, McpPeerRequest, McpPeerResponse, PROTOCOL_VERSION, Reassembler, WireEnvelope,
    encode_chunks,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};

const BUFFER_LIMIT: usize = 8 * 1024 * 1024;
const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct State {
    capabilities: Option<HostCapabilities>,
    probed: bool,
    pending: HashMap<u64, oneshot::Sender<McpPeerResponse>>,
    reassembler: Reassembler,
}

pub(crate) struct Controller {
    channel: Mutex<Weak<RTCDataChannel>>,
    state: Mutex<State>,
    changed: Notify,
    send_lock: tokio::sync::Mutex<()>,
    probe_lock: tokio::sync::Mutex<()>,
    next_id: AtomicU64,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            channel: Mutex::new(Weak::new()),
            state: Mutex::new(State::default()),
            changed: Notify::new(),
            send_lock: tokio::sync::Mutex::new(()),
            probe_lock: tokio::sync::Mutex::new(()),
            next_id: AtomicU64::new(1),
        }
    }
}

impl Controller {
    pub(crate) fn bind(&self, channel: &Arc<RTCDataChannel>) {
        *lock(&self.channel) = Arc::downgrade(channel);
        self.changed.notify_waiters();
    }

    pub(crate) fn wake(&self) {
        self.changed.notify_waiters();
    }

    pub(crate) fn close(&self) {
        *lock(&self.channel) = Weak::new();
        let mut s = lock(&self.state);
        s.pending.clear();
        s.capabilities = None;
        s.probed = false;
        self.changed.notify_waiters();
    }

    pub(crate) fn ready(&self) -> bool {
        lock(&self.channel)
            .upgrade()
            .is_some_and(|c| c.ready_state() == RTCDataChannelState::Open)
    }

    pub(crate) fn cached_capabilities(&self) -> Option<HostCapabilities> {
        lock(&self.state).capabilities.clone()
    }

    pub(crate) fn receive(&self, data: &[u8]) {
        let parsed = {
            let mut s = lock(&self.state);
            match s.reassembler.push(data) {
                Ok(v) => v,
                Err(err) => {
                    tracing::debug!(%err, "dropping malformed OUMCP01 packet on controller");
                    return;
                }
            }
        };
        let Some((req_id, WireEnvelope::Response(resp))) = parsed else {
            return;
        };
        let waiter = {
            let mut s = lock(&self.state);
            if let McpPeerResponse::HelloAck { ref capabilities } = resp {
                s.capabilities = Some(capabilities.clone());
                s.probed = true;
            }
            s.pending.remove(&req_id)
        };
        if let Some(tx) = waiter {
            let _ = tx.send(resp);
        }
        self.changed.notify_waiters();
    }

    async fn wait_channel_open(&self, timeout: Duration, cancel: &CancellationToken) -> Result<()> {
        tokio::select! {
            _ = cancel.cancelled() => bail!("已取消"),
            res = tokio::time::timeout(timeout, async {
                loop {
                    let wake = self.changed.notified();
                    tokio::pin!(wake);
                    wake.as_mut().enable();
                    if self.ready() {
                        return;
                    }
                    wake.await;
                }
            }) => {
                res.context("BINARY_DATA_CHANNEL 未就绪")?;
                Ok(())
            }
        }
    }

    /// Probes once whether the remote peer supports OpenUUYC `OUMCP01`.
    /// Returns `Some(HostCapabilities)` for OpenUUYC peers, `None` for official UU peers.
    pub(crate) async fn probe(
        &self,
        refresh: bool,
        cancel: &CancellationToken,
    ) -> Option<HostCapabilities> {
        if !refresh {
            let s = lock(&self.state);
            if s.probed {
                return s.capabilities.clone();
            }
        }
        let _guard = self.probe_lock.lock().await;
        if !refresh {
            let s = lock(&self.state);
            if s.probed {
                return s.capabilities.clone();
            }
        }

        if self
            .wait_channel_open(Duration::from_secs(4), cancel)
            .await
            .is_err()
        {
            return None;
        }

        match self
            .call_raw(
                McpPeerRequest::Hello {
                    protocol_version: PROTOCOL_VERSION,
                },
                PROBE_TIMEOUT,
                cancel,
            )
            .await
        {
            Ok(McpPeerResponse::HelloAck { capabilities }) => {
                let mut s = lock(&self.state);
                s.capabilities = Some(capabilities.clone());
                s.probed = true;
                Some(capabilities)
            }
            _ => {
                let mut s = lock(&self.state);
                if !refresh {
                    s.probed = true;
                }
                s.capabilities.clone()
            }
        }
    }

    pub(crate) async fn call(
        &self,
        request: McpPeerRequest,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<McpPeerResponse> {
        self.wait_channel_open(Duration::from_secs(10), cancel)
            .await?;
        let resp = self.call_raw(request, timeout, cancel).await?;
        if let McpPeerResponse::Error { code, message } = resp {
            bail!("[{code}] {message}");
        }
        Ok(resp)
    }

    async fn call_raw(
        &self,
        request: McpPeerRequest,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<McpPeerResponse> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frames = encode_chunks(req_id, &WireEnvelope::Request(request))?;
        let (tx, rx) = oneshot::channel();
        lock(&self.state).pending.insert(req_id, tx);

        if let Err(err) = self.send_frames(frames).await {
            lock(&self.state).pending.remove(&req_id);
            return Err(err);
        }

        let res = tokio::select! {
            _ = cancel.cancelled() => {
                lock(&self.state).pending.remove(&req_id);
                bail!("远端 OUMCP01 请求已取消");
            }
            out = tokio::time::timeout(timeout, rx) => {
                match out {
                    Ok(Ok(resp)) => Ok(resp),
                    Ok(Err(_)) => Err(anyhow!("远端 OUMCP01 通道已关闭")),
                    Err(_) => {
                        lock(&self.state).pending.remove(&req_id);
                        Err(anyhow!("等待远端 OpenUUYC 扩展响应超时"))
                    }
                }
            }
        };
        res
    }

    async fn send_frames(&self, frames: Vec<Vec<u8>>) -> Result<()> {
        let channel = lock(&self.channel)
            .upgrade()
            .context("BINARY_DATA_CHANNEL 已关闭")?;
        tokio::time::timeout(SEND_TIMEOUT, async {
            let _guard = self.send_lock.lock().await;
            for frame in frames {
                loop {
                    let wake = self.changed.notified();
                    tokio::pin!(wake);
                    wake.as_mut().enable();
                    ensure!(
                        channel.ready_state() == RTCDataChannelState::Open,
                        "BINARY_DATA_CHANNEL 已关闭"
                    );
                    if channel.buffered_amount().await + frame.len() <= BUFFER_LIMIT {
                        break;
                    }
                    wake.await;
                }
                channel.send(&Bytes::from(frame)).await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("发送 OUMCP01 消息超时")??;
        Ok(())
    }
}
