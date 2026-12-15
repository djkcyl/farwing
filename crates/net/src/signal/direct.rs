//! Framed I/O and heartbeat shared by both ends of an established direct session.
use super::Failure;
use crate::framing::{FrameError, read_frame, write_frame};
use anyhow::Result;
use farwing_protocol::direct::{IDLE_TIMEOUT_MS, PING_INTERVAL_MS};
use farwing_protocol::realtime::{Envelope, Ping, types};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval, sleep_until, timeout};

const IDLE: Duration = Duration::from_millis(IDLE_TIMEOUT_MS);

pub struct DirectStream {
    frames: mpsc::UnboundedReceiver<Result<Option<Envelope>, FrameError>>,
    outgoing: mpsc::UnboundedSender<Envelope>,
    reading: JoinHandle<()>,
    writing: JoinHandle<Result<(), FrameError>>,
    ping: Interval,
    idle_deadline: Instant,
}

impl DirectStream {
    pub fn new<R, W>(mut reader: R, mut writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        // A framed read cannot be cancelled halfway through a length or body.
        let (incoming, frames) = mpsc::unbounded_channel();
        let reading = tokio::spawn(async move {
            loop {
                let frame = read_frame(&mut reader).await;
                let end = !matches!(frame, Ok(Some(_)));
                if incoming.send(frame).is_err() || end {
                    break;
                }
            }
        });
        let (outgoing, mut queued) = mpsc::unbounded_channel();
        let writing = tokio::spawn(async move {
            while let Some(envelope) = queued.recv().await {
                write_frame(&mut writer, &envelope).await?;
            }
            let _ = writer.shutdown().await;
            Ok(())
        });
        let mut ping = interval(Duration::from_millis(PING_INTERVAL_MS));
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            frames,
            outgoing,
            reading,
            writing,
            ping,
            idle_deadline: Instant::now() + IDLE,
        }
    }

    pub fn send(&self, envelope: Envelope) -> Result<()> {
        self.outgoing
            .send(envelope)
            .map_err(|_| Failure::DirectLost.into())
    }

    /// Poll alongside the owner's commands. Each side interprets session end differently.
    pub async fn next(&mut self) -> Result<Option<Envelope>> {
        loop {
            tokio::select! {
                frame = self.frames.recv() => {
                    let Some(envelope) = frame.transpose()?.flatten() else {
                        return Ok(None);
                    };
                    self.idle_deadline = Instant::now() + IDLE;
                    match envelope.kind.as_str() {
                        types::PING => {
                            let _ = self.send(Envelope { kind: types::PONG.into(), ..envelope });
                        }
                        types::PONG => {}
                        _ => return Ok(Some(envelope)),
                    }
                }
                _ = self.ping.tick() => {
                    let _ = self.send(Envelope::new(types::PING, Ping { t: chrono::Utc::now().timestamp_millis() }));
                }
                _ = sleep_until(self.idle_deadline) => {
                    tracing::warn!("direct peer stopped responding");
                    return Err(Failure::DirectTimeout.into());
                }
            }
        }
    }

    pub async fn close(self, drain: Duration) {
        drop(self.outgoing);
        let _ = timeout(drain, self.writing).await;
        self.reading.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::{SignalTransport, SocketState};
    use farwing_protocol::realtime::{SessionEnd, reason};
    use tokio::io::{duplex, split};

    #[tokio::test]
    async fn direct_stream_answers_heartbeat_and_flushes_last_frame() -> Result<()> {
        let (local, mut remote) = duplex(4096);
        let (reader, writer) = split(local);
        let mut stream = DirectStream::new(reader, writer);
        let ping = Envelope::new(types::PING, Ping { t: 42 }).with_id("ping");
        write_frame(&mut remote, &ping).await?;
        write_frame(&mut remote, &Envelope::new(types::PONG, Ping { t: 7 })).await?;
        write_frame(&mut remote, &Envelope::new(types::SESSION_END, ())).await?;
        assert_eq!(stream.next().await?.unwrap().kind, types::SESSION_END);
        stream.send(Envelope::new(types::SESSION_ENDED, ()))?;
        stream.close(Duration::from_secs(1)).await;
        let mut replies = Vec::new();
        while let Some(frame) = read_frame(&mut remote).await? {
            if frame.kind != types::PING {
                replies.push(frame);
            }
        }
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0].kind, types::PONG);
        assert_eq!(replies[0].id, ping.id);
        assert_eq!(replies[0].data, ping.data);
        assert_eq!(replies[1].kind, types::SESSION_ENDED);
        Ok(())
    }

    #[tokio::test]
    async fn direct_session_end_reason_survives_the_transport() -> Result<()> {
        for reason in [reason::HOST_OFFLINE, reason::HOST_CLOSED] {
            let (left, right) = duplex(4096);
            let (reader, writer) = split(left);
            let mut controller = SignalTransport::direct(reader, writer);
            let (reader, writer) = split(right);
            let mut host = DirectStream::new(reader, writer);
            controller
                .send_connected(Envelope::new(types::SESSION_END, ()))
                .await?;
            assert_eq!(host.next().await?.unwrap().kind, types::SESSION_END);
            host.send(Envelope::new(
                types::SESSION_ENDED,
                SessionEnd {
                    reason: reason.into(),
                },
            ))?;
            let error = controller.next().await.err().unwrap();
            match error.downcast_ref::<Failure>() {
                Some(Failure::PublisherDisconnected) => assert_eq!(reason, reason::HOST_OFFLINE),
                Some(Failure::Kicked(why)) => assert_eq!(why, reason::HOST_CLOSED),
                _ => panic!("unexpected failure {error}"),
            }
            controller.close().await?;
            assert_eq!(*controller.state_receiver().borrow(), SocketState::Closed);
            host.close(Duration::from_secs(1)).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn idle_deadline_is_distinct_from_eof() {
        let (local, _silent) = duplex(4096);
        let (reader, writer) = split(local);
        let mut stream = DirectStream::new(reader, writer);
        stream.idle_deadline = Instant::now();
        let error = stream.next().await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Failure>(),
            Some(Failure::DirectTimeout)
        ));
        stream.close(Duration::from_secs(1)).await;
    }
}
