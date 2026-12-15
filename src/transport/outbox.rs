//! Localized failures for the network library's reliable channel writer.
use anyhow::Result;
use bytes::Bytes;
use farwing_net::channel::{Channel, SendError};

/// Send one frame once the channel has room for it.
pub(crate) async fn send(channel: &Channel, frame: Bytes) -> Result<()> {
    send_all(channel, [frame], || true).await
}

/// [`send`], failing (the frame dropped) once `alive` turns false.
pub(crate) async fn send_while(
    channel: &Channel,
    frame: Bytes,
    alive: impl Fn() -> bool,
) -> Result<()> {
    send_all(channel, [frame], alive).await
}

/// Send `frames` back to back (the fragments of one message), no other
/// writer in between.
pub(crate) async fn send_all(
    channel: &Channel,
    frames: impl IntoIterator<Item = Bytes>,
    alive: impl Fn() -> bool,
) -> Result<()> {
    channel.send_all(frames, alive).await.map_err(|error| {
        let text = &crate::i18n::t().session;
        match error {
            SendError::Closed => anyhow::anyhow!("{}", text.data_channel_closed),
            SendError::Timeout(e) => anyhow::Error::new(e).context(text.data_channel_send_timeout),
            SendError::Transport(e) => anyhow::Error::new(e),
        }
    })
}
