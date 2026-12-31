//! Reliable BINARY_DATA_CHANNEL transport adapter for Remote Terminal.
//!
//! Coexists with `diagnostics::remote` (`OUDIAG01`) on `BINARY_DATA_CHANNEL`.
//! Both `TERM` v1 frames and terminal `gv_pb::Message` envelopes travel here.

use super::protocol::Packet;
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};

const BUFFER_LIMIT: usize = 8 * 1024 * 1024;
const WIRE_LIMIT: usize = 1024 * 1024 + 64;
const TIMEOUT: Duration = Duration::from_secs(30);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) struct Transport {
    channel: Mutex<Weak<RTCDataChannel>>,
    subscriber: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    changed: Notify,
    send_lock: tokio::sync::Mutex<()>,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            channel: Mutex::new(Weak::new()),
            subscriber: Mutex::new(None),
            changed: Notify::new(),
            send_lock: tokio::sync::Mutex::new(()),
        }
    }
}

impl Transport {
    pub(crate) fn bind(&self, channel: &Arc<RTCDataChannel>) {
        *lock(&self.channel) = Arc::downgrade(channel);
        self.changed.notify_waiters();
    }

    pub(crate) fn wake(&self) {
        self.changed.notify_waiters();
    }

    pub(crate) fn close(&self) {
        *lock(&self.channel) = Weak::new();
        lock(&self.subscriber).take();
        self.changed.notify_waiters();
    }

    pub(crate) fn ready(&self) -> bool {
        lock(&self.channel)
            .upgrade()
            .is_some_and(|c| c.ready_state() == RTCDataChannelState::Open)
    }

    pub(crate) async fn wait_ready(&self) -> Result<()> {
        tokio::time::timeout(TIMEOUT, async {
            loop {
                let wake = self.changed.notified();
                tokio::pin!(wake);
                wake.as_mut().enable();
                if self.ready() {
                    return;
                }
                wake.await;
            }
        })
        .await
        .context("远程终端数据通道未就绪")
    }

    /// Registers a single receiver for incoming terminal packets on this channel.
    /// Replaces any previous receiver (closing the old one).
    pub(crate) fn subscribe(&self) -> mpsc::UnboundedReceiver<Vec<u8>> {
        let (tx, rx) = mpsc::unbounded_channel();
        *lock(&self.subscriber) = Some(tx);
        rx
    }

    pub(crate) fn unsubscribe(&self) {
        lock(&self.subscriber).take();
    }

    pub(crate) fn receive(&self, data: &[u8]) {
        if crate::diagnostics::remote::is_packet(data) || crate::mcp::peer_ext::is_packet(data) {
            return;
        }
        if data.len() > WIRE_LIMIT {
            tracing::warn!(bytes = data.len(), "dropping oversized terminal packet");
            return;
        }
        let sender = lock(&self.subscriber).clone();
        if let Some(tx) = sender {
            if tx.send(data.to_vec()).is_err() {
                lock(&self.subscriber).take();
            }
        }
    }

    pub(crate) async fn send_packet(&self, packet: &Packet) -> Result<()> {
        let bytes = Bytes::from(packet.encode()?);
        self.send_raw(bytes).await
    }

    pub(crate) async fn send_raw(&self, bytes: Bytes) -> Result<()> {
        ensure!(bytes.len() <= WIRE_LIMIT, "终端消息过大");
        let channel = lock(&self.channel)
            .upgrade()
            .context("远程终端连接已关闭")?;
        tokio::time::timeout(TIMEOUT, async {
            let _guard = self.send_lock.lock().await;
            loop {
                let wake = self.changed.notified();
                tokio::pin!(wake);
                wake.as_mut().enable();
                ensure!(
                    channel.ready_state() == RTCDataChannelState::Open,
                    "远程终端连接已关闭"
                );
                if channel.buffered_amount().await + bytes.len() <= BUFFER_LIMIT {
                    break;
                }
                wake.await;
            }
            channel.send(&bytes).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("远程终端发送超时")??;
        Ok(())
    }
}
