//! Session-owned drawing. The rendering thread owns all native resources.
mod model;
mod renderer;
pub use model::{Bitmap, Model};
pub use renderer::Overlay;

use crate::media::capture::Screen;
use crate::protocol::annotation::{self as protocol, Op, reason};
use anyhow::Result;
use farwing_net::channel::{Channel, WeakChannel};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default)]
pub struct Context {
    pub allowed: bool,
    pub images_allowed: bool,
    pub current: i32,
    pub screens: Vec<Screen>,
}

/// Why a request was not applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    SignedOut,
    Locked,
    NotAllowed,
    Off,
    Invalid,
    Failed,
}

impl Refusal {
    fn reason(self) -> (&'static str, &'static str) {
        match self {
            Self::SignedOut => reason::SIGNED_OUT,
            Self::Locked => reason::LOCKED,
            Self::NotAllowed => reason::NOT_ALLOWED,
            Self::Off => reason::OFF,
            Self::Invalid => reason::INVALID,
            Self::Failed => reason::FAILED,
        }
    }
}

pub type Outcome = std::result::Result<(), Refusal>;

/// Requests that may wait for the renderer: as many as a controller keeps
/// in flight (`stream_control::annotation::MAX_PENDING`).
pub const QUEUE: usize = 512;
/// A request that waited this long for the renderer is refused (the
/// controller gives up on an answer after 10 s).
const STALE: Duration = Duration::from_secs(5);

struct Work {
    generation: u64,
    submitted: std::time::Instant,
    op: Op,
    reply: tokio::sync::oneshot::Sender<Outcome>,
}
struct Binding {
    generation: u64,
    channel: WeakChannel,
    viewing: bool,
    /// The overlay was dropped while the controller could not hear it.
    reset: bool,
}
#[derive(Clone)]
pub struct Receiver {
    binding: Arc<Mutex<Binding>>,
    input: mpsc::SyncSender<Work>,
}
impl Receiver {
    pub fn start<O: Overlay>(
        viewing: bool,
        context: impl Fn() -> Context + Send + 'static,
        cancel: CancellationToken,
        activity: impl Send + 'static,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let binding = Arc::new(Mutex::new(Binding {
            generation: 0,
            channel: WeakChannel::default(),
            viewing,
            reset: false,
        }));
        let (input, incoming) = mpsc::sync_channel::<Work>(QUEUE);
        let state = binding.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let _activity = activity;
            let mut backend = renderer::Renderer::<O>::default();
            let mut generation = 0;
            // Requests that came while a run of `Draw`s was taken.
            let mut waiting: std::collections::VecDeque<Work> = std::collections::VecDeque::new();
            while !cancel.is_cancelled() {
                let first = match waiting.pop_front() {
                    Some(work) => Some(work),
                    None => match incoming.recv_timeout(Duration::from_millis(50)) {
                        Ok(work) => Some(work),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    },
                };
                // Points that queued up while drawing are drawn together:
                // one drawing for the run, however long the scene.
                let mut batch: Vec<Work> = first.into_iter().collect();
                if batch.first().is_some_and(|w| matches!(w.op, Op::Draw(_))) {
                    while let Some(next) = waiting.pop_front().or_else(|| incoming.try_recv().ok())
                    {
                        if matches!(next.op, Op::Draw(_)) && batch.len() < 256 {
                            batch.push(next);
                        } else {
                            waiting.push_front(next);
                            break;
                        }
                    }
                }
                let mut context = context();
                let current = {
                    let b = super::lock(&state);
                    context.allowed &= b.viewing && b.channel.upgrade().is_some();
                    b.generation
                };
                if generation != current || !context.allowed {
                    backend = renderer::Renderer::<O>::default();
                    generation = current;
                }
                let refused: Vec<Option<Refusal>> = batch
                    .iter()
                    .map(|w| {
                        if !context.allowed {
                            Some(Refusal::NotAllowed)
                        } else if w.generation != current {
                            Some(Refusal::Off)
                        } else if w.reply.is_closed() || w.submitted.elapsed() >= STALE {
                            Some(Refusal::Failed)
                        } else {
                            None
                        }
                    })
                    .collect();
                let ops: Vec<&Op> = batch
                    .iter()
                    .zip(&refused)
                    .filter(|(_, refused)| refused.is_none())
                    .map(|(w, _)| &w.op)
                    .collect();
                let mut outcomes = match backend.exchange(context, &ops, &cancel) {
                    Ok(outcomes) => outcomes.into_iter(),
                    Err(error) => {
                        tracing::warn!(%error, "host annotation renderer failed; overlay cleared");
                        backend = renderer::Renderer::<O>::default();
                        vec![Err(Refusal::Failed); ops.len()].into_iter()
                    }
                };
                let stale = |work: &Work| {
                    work.generation != super::lock(&state).generation || cancel.is_cancelled()
                };
                for (work, refused) in batch.into_iter().zip(refused) {
                    let reply = match refused {
                        Some(refusal) => Err(refusal),
                        None => {
                            let outcome = outcomes.next().unwrap_or(Err(Refusal::Failed));
                            if stale(&work) {
                                Err(Refusal::Off)
                            } else {
                                outcome
                            }
                        }
                    };
                    let _ = work.reply.send(reply);
                }
            }
            // Session-owned native windows die before this worker completes.
        });
        (Self { binding, input }, worker)
    }
    pub fn bind(&self, channel: &Channel) {
        let mut b = super::lock(&self.binding);
        b.generation = b.generation.wrapping_add(1);
        b.channel = channel.downgrade();
        b.reset = false;
    }
    pub fn close(&self, channel: &Channel) {
        let mut b = super::lock(&self.binding);
        if b.channel.ptr_eq(&channel.downgrade()) {
            b.generation = b.generation.wrapping_add(1);
            b.channel = WeakChannel::default();
        }
    }
    /// Drop the overlay (the transport is gone); [`Self::notify_reset`]
    /// tells the controller once it is back.
    pub fn invalidate(&self) {
        let mut b = super::lock(&self.binding);
        b.generation = b.generation.wrapping_add(1);
        b.reset = true;
    }
    /// Push `Reset` if the overlay was dropped since the controller last
    /// heard.
    pub async fn notify_reset(&self) {
        let channel = {
            let mut b = super::lock(&self.binding);
            if !std::mem::take(&mut b.reset) {
                return;
            }
            b.channel.upgrade()
        };
        if let Some(channel) = channel {
            let _ = crate::transport::outbox::send(&channel, bytes::Bytes::from(protocol::reset()))
                .await;
        }
    }
    /// Whether this participant views the screens; the overlay goes when
    /// it stops. Returns whether that dropped it.
    pub fn viewing(&self, enabled: bool) -> bool {
        let mut b = super::lock(&self.binding);
        if b.viewing == enabled {
            return false;
        }
        b.viewing = enabled;
        b.generation = b.generation.wrapping_add(1);
        b.reset |= !enabled;
        !enabled
    }
    /// An `ANNOTATION` frame on `channel`; a request is answered once applied.
    /// Takes one request, in order. Its answer goes when the renderer has
    /// it: the next request does not wait, so strokes that queued up are
    /// drawn together.
    pub async fn receive(&self, channel: &Channel, bytes: &[u8]) -> Result<bool> {
        let Some(received) = protocol::decode(bytes)? else {
            return Ok(false);
        };
        let id = received.request_id;
        anyhow::ensure!(
            id != 0 && !received.response,
            "annotation frame that is not a request"
        );
        let generation = {
            let b = super::lock(&self.binding);
            if !b.channel.ptr_eq(&channel.downgrade()) {
                return Ok(true);
            }
            b.generation
        };
        let op = match received.body.ok().and_then(|message| message.op) {
            Some(op) if model::valid(&op) => op,
            _ => {
                return self
                    .answer(channel, id, Err(Refusal::Invalid))
                    .await
                    .map(|()| true);
            }
        };
        let show = match op {
            Op::Show(on) => Some(on),
            _ => None,
        };
        let (reply, result) = tokio::sync::oneshot::channel();
        if self
            .input
            .try_send(Work {
                generation,
                submitted: std::time::Instant::now(),
                op,
                reply,
            })
            .is_err()
        {
            tracing::warn!("annotation renderer queue full; request refused");
            return self
                .answer(channel, id, Err(Refusal::Failed))
                .await
                .map(|()| true);
        }
        let this = self.clone();
        let channel = channel.clone();
        tokio::spawn(async move {
            let outcome = result.await.unwrap_or(Err(Refusal::Failed));
            if let Some(enabled) = show {
                tracing::info!(enabled, ?outcome, "host annotation toggle completed");
            }
            if let Err(error) = this.answer(&channel, id, outcome).await {
                tracing::debug!(%error, "annotation answer not sent");
            }
        });
        Ok(true)
    }
    /// Refuses a request that found no room (its answer still goes).
    pub async fn refuse(&self, channel: &Channel, bytes: &[u8]) -> Result<()> {
        if let Some(received) = protocol::decode(bytes)?
            && received.request_id != 0
            && !received.response
        {
            self.answer(channel, received.request_id, Err(Refusal::Failed))
                .await?;
        }
        Ok(())
    }
    async fn answer(&self, channel: &Channel, id: u32, outcome: Outcome) -> Result<()> {
        if super::lock(&self.binding)
            .channel
            .ptr_eq(&channel.downgrade())
        {
            crate::transport::outbox::send(
                channel,
                bytes::Bytes::from(protocol::response(id, outcome.map_err(Refusal::reason))),
            )
            .await?;
        }
        Ok(())
    }
}
