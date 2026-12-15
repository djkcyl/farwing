//! Farwing data-channel endpoints. The WebRTC peer owns each underlying stream.
mod outbox;

use crate::rtc::ConnectionCore;
use anyhow::{Context, Result};
use bytes::Bytes;
use farwing_protocol::peer::channel as label;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Weak};
use webrtc::data_channel::{
    RTCDataChannel, data_channel_init::RTCDataChannelInit, data_channel_state::RTCDataChannelState,
};

pub use outbox::{BULK_QUEUE, SendError};

const DATAGRAM_QUEUE: usize = 1024 * 1024;

#[derive(Clone)]
pub struct Channel(pub(crate) Arc<RTCDataChannel>);

// A remote channel's original binding may be dropped as soon as on_channel returns.
// Weak handles must refer to the stream itself, not another owner around it.
#[derive(Clone, Default)]
pub struct WeakChannel(Weak<RTCDataChannel>);

impl WeakChannel {
    pub fn upgrade(&self) -> Option<Channel> {
        self.0.upgrade().map(Channel)
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Channel {
    pub fn downgrade(&self) -> WeakChannel {
        WeakChannel(Arc::downgrade(&self.0))
    }

    pub fn label(&self) -> &str {
        self.0.label()
    }

    pub fn id(&self) -> u16 {
        self.0.id()
    }

    pub fn is_open(&self) -> bool {
        self.0.ready_state() == RTCDataChannelState::Open
    }

    pub fn is_closed(&self) -> bool {
        self.0.ready_state() == RTCDataChannelState::Closed
    }

    pub fn is_closing_or_closed(&self) -> bool {
        matches!(
            self.0.ready_state(),
            RTCDataChannelState::Closing | RTCDataChannelState::Closed
        )
    }

    pub fn is_reliable_ordered(&self) -> bool {
        self.0.ordered()
            && self.0.max_packet_lifetime().is_none()
            && self.0.max_retransmits().is_none()
    }

    pub async fn buffered_amount(&self) -> usize {
        self.0.buffered_amount().await
    }

    pub fn on_open(&self, handler: Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send + Sync>) {
        self.0.on_open(handler);
    }

    pub fn on_close(&self, handler: Box<dyn FnMut() -> BoxFuture<'static, ()> + Send + Sync>) {
        self.0.on_close(handler);
    }

    pub fn on_message(
        &self,
        mut handler: Box<dyn FnMut(Bytes) -> BoxFuture<'static, ()> + Send + Sync>,
    ) {
        self.0
            .on_message(Box::new(move |message| handler(message.data)));
    }

    pub fn on_error(
        &self,
        mut handler: Box<dyn FnMut(String) -> BoxFuture<'static, ()> + Send + Sync>,
    ) {
        self.0
            .on_error(Box::new(move |error| handler(error.to_string())));
    }

    /// Consecutive fragments share the same writer; cancellation is checked at enqueue.
    pub async fn send_all(
        &self,
        frames: impl IntoIterator<Item = Bytes>,
        alive: impl Fn() -> bool,
    ) -> Result<(), SendError> {
        outbox::send_all(&self.0, frames, alive).await
    }

    /// DGRAM drops excess payload before framing, without waiting behind reliable traffic.
    pub async fn try_send_datagram(
        &self,
        payload_len: usize,
        frame: impl FnOnce() -> Bytes,
    ) -> Result<bool> {
        if self.buffered_amount().await + payload_len > DATAGRAM_QUEUE {
            return Ok(false);
        }
        self.0.send(&frame()).await?;
        Ok(true)
    }
}

impl ConnectionCore {
    pub async fn open_channels(&self) -> Result<Vec<Channel>> {
        let mut channels = Vec::with_capacity(label::ALL.len());
        for label in label::ALL {
            let channel = self
                .connection
                .create_data_channel(label, Some(data_channel_init(label)))
                .await
                .with_context(|| format!("create {label}"))?;
            channels.push(Channel(channel));
        }
        Ok(channels)
    }

    pub fn on_channel(
        &self,
        mut handler: Box<dyn FnMut(Channel) -> BoxFuture<'static, ()> + Send + Sync>,
    ) {
        self.connection
            .on_data_channel(Box::new(move |channel| handler(Channel(channel))));
    }
}

/// Channels open in-band (DCEP). Their order on the wire comes from the
/// outboxes' bounded queues, not from DCEP priorities, which the SCTP
/// scheduler does not use.
fn data_channel_init(label: &str) -> RTCDataChannelInit {
    if label == label::DGRAM {
        // UDP forwarding: a late datagram is useless; never retransmit.
        return RTCDataChannelInit {
            ordered: Some(false),
            max_retransmits: Some(0),
            ..Default::default()
        };
    }
    RTCDataChannelInit {
        ordered: Some(true),
        ..Default::default()
    }
}
