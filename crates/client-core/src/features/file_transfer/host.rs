//! FILE v2 dispatch, transfer credit and cancellation for an authorized user.
mod channels;
mod local;
pub mod notices;
mod transfer;
pub use channels::{Access, Executor, Receiver, Status, run};
pub use local::{BATCH, Local};

use super::{
    model::{FileEntry, FileInfo, PartialFile},
    storage::LocalFiles,
    wire::{self, Body, Failure, Frame, code},
};
use crate::i18n::t;
use crate::transport::transfer::{Chunk, Credit, INITIAL_WINDOW, Window};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// Largest frame the executor accepts or emits.
pub const MAX_FRAME: usize = farwing_protocol::limits::MAX_PEER_FRAME;

/// What the controller declared about file transfer in its `HELLO`.
#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct Capabilities {
    #[prost(bool, tag = "1")]
    pub files: bool,
}
impl Capabilities {
    /// Capabilities of a peer that declared (or not) the `files` feature.
    pub fn from_feature(files: bool) -> Self {
        Self { files }
    }
}

/// A permission change retires queued frames. Updating HELLO only wakes
/// the executor, without changing the current transfer generation.
#[derive(Clone, Copy, Default)]
pub struct Policy {
    pub revision: u64,
    pub enabled: bool,
    pub capabilities: Capabilities,
}

impl Policy {
    pub fn update(&mut self, enabled: bool, capabilities: Capabilities) -> bool {
        let changed = self.enabled != enabled || self.capabilities != capabilities;
        if self.enabled != enabled {
            self.revision = self.revision.wrapping_add(1);
            self.enabled = enabled;
        }
        self.capabilities = capabilities;
        changed
    }
}

/// A complete outgoing frame of the executor.
#[derive(Clone, prost::Message)]
pub struct Packet {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
    /// Sent on the bulk channel (`TRANSFER`, `FLOW`) instead of the session channel.
    #[prost(bool, tag = "2")]
    pub bulk: bool,
}
impl Packet {
    fn session(data: Vec<u8>) -> Self {
        Self { data, bulk: false }
    }
    fn bulk(data: Vec<u8>) -> Self {
        Self { data, bulk: true }
    }
}

/// Whether an outgoing packet reports a failure; those still reach a
/// controller whose permission was just revoked.
pub fn is_failure(packet: &Packet) -> bool {
    use crate::protocol::peer::FrameType;
    let Ok((header, body)) = crate::protocol::peer::decode(&packet.data) else {
        return false;
    };
    if header.kind != FrameType::File as u16 {
        return false;
    }
    use prost::Message as _;
    header.is_error()
        || matches!(
            wire::FileMessage::decode(body).map(|m| m.body),
            Ok(Some(Body::ItemDone(done))) if !done.error.is_empty()
        )
}

/// A refusal for a request frame the executor cannot take (permission
/// gone, no user session, malformed); nothing for other frames.
pub fn reject(bytes: &[u8], failure: &Failure) -> Vec<Packet> {
    let Ok(Some(Frame::File(header, _))) = wire::classify(bytes) else {
        return Vec::new();
    };
    // A fragmented request is answered once, at its last fragment.
    if header.request_id == 0
        || header.is_response()
        || header.flags & crate::protocol::peer::flags::MORE != 0
    {
        return Vec::new();
    }
    wire::failed(header.request_id, failure)
        .into_iter()
        .map(Packet::session)
        .collect()
}

/// Sends of one transfer task.
#[derive(Clone)]
struct Output {
    output: mpsc::Sender<Packet>,
    failure: fn(&anyhow::Error) -> Failure,
}
impl Output {
    async fn send(&self, packet: Packet) -> Result<()> {
        ensure!(
            packet.data.len() <= MAX_FRAME,
            "{}",
            t().features.transfer_response_too_large
        );
        self.output
            .send(packet)
            .await
            .map_err(|_| anyhow::anyhow!("{}", t().features.transfer_connection_ended))
    }
    /// Answer request `request_id`; fragments are never interleaved with a
    /// cancellation.
    async fn respond(&self, request_id: u32, body: Body) -> Result<()> {
        for frame in wire::response(request_id, body) {
            self.send(Packet::session(frame)).await?;
        }
        Ok(())
    }
    async fn fail(&self, request_id: u32, error: &anyhow::Error) -> Result<()> {
        let failure = (self.failure)(error);
        for frame in wire::failed(request_id, &failure) {
            self.send(Packet::session(frame)).await?;
        }
        Ok(())
    }
}

/// What the dispatcher hands a running transfer.
enum Event {
    /// `UploadStart` (offsets) or `DownloadStart` (plans) with its request ID.
    Start(u32, Body),
    Chunk(Chunk),
}

/// Shared state of one running transfer.
struct Shared {
    /// Download: what the controller allows us to send.
    credit: Mutex<Credit>,
    /// Upload: what we allowed the controller to send.
    window: Mutex<Window>,
    changed: Notify,
    /// Pause/cancel request (`Cancel`), answered once the task stopped.
    cancel: Mutex<Option<(u32, bool)>>,
    /// Why the dispatcher stopped the transfer (a protocol violation).
    fault: Mutex<Option<String>>,
    stop: CancellationToken,
}

struct Active {
    generation: u64,
    key: String,
    /// The entry being transferred, for a revocation notice.
    entry: Arc<std::sync::atomic::AtomicU32>,
    events: mpsc::UnboundedSender<Event>,
    shared: Arc<Shared>,
}

/// Receiving state of one upload task, keyed by the controller's task key.
#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub key: String,
    pub remote_key: String,
    pub destination: PathBuf,
    pub root: PathBuf,
    pub folder: String,
    pub policy: i32,
    pub files: Vec<FileInfo>,
    pub partial: Vec<PartialFile>,
}

/// File operations run with the logged-in user's privileges. Each store
/// belongs to one controller scope. Reservations protect records and
/// destinations, including while partial data is being flushed.
pub trait Store: Sized + Send + Sync + 'static {
    type Local: LocalFiles<DownloadRoot = PathBuf>;
    type Reservation: Send + 'static;

    fn failure(error: &anyhow::Error) -> Failure;
    fn directory(path: &str) -> Result<PathBuf>;
    fn receiving_root(destination: &Path, folder: &str, policy: i32) -> Result<PathBuf>;
    fn scan(path: &str, stop: &CancellationToken) -> Result<(PathBuf, String, Vec<FileInfo>)>;
    fn reserve_record(self: &Arc<Self>, key: &str) -> Result<Self::Reservation>;
    fn reserve(self: &Arc<Self>, target: &Path) -> Result<Self::Reservation>;
    fn load(&self, key: &str) -> Result<Option<Record>>;
    fn save(&self, record: &Record) -> Result<()>;
    fn clear(&self, key: &str) -> Result<()>;
    fn finish(&self, key: &str) -> Result<()>;

    /// The empty path lists the platform's available roots.
    fn list(&self, path: &str) -> Result<(String, Vec<FileEntry>)>;
    fn exists(&self, directory: &str, names: Vec<String>) -> Result<(Vec<String>, Vec<String>)>;
    fn make_directory(self: &Arc<Self>, parent: &str, name: &str) -> Result<String>;
    fn rename(self: &Arc<Self>, path: &str, name: &str) -> Result<String>;
    fn remove(
        self: &Arc<Self>,
        path: &str,
        recursive: bool,
        stop: &CancellationToken,
    ) -> Result<()>;
}

fn operation<S: Store>(body: Body, store: &Arc<S>, stop: &CancellationToken) -> Result<Body> {
    ensure!(
        !stop.is_cancelled(),
        "{}",
        t().features.transfer_operation_revoked
    );
    Ok(match body {
        Body::List(v) => {
            let roots = v.path.is_empty();
            let (path, entries) = store.list(&v.path)?;
            Body::Listing(wire::Listing {
                path: if roots { String::new() } else { path },
                entries: entries.iter().map(|e| wire::entry_of(e, roots)).collect(),
            })
        }
        Body::Exists(v) => {
            ensure!(
                v.names.len() <= super::plan::MAX_FILES,
                "{}",
                t().features.transfer_too_many_name_checks
            );
            let (present, writing) = store.exists(&v.dir, v.names)?;
            Body::Existing(wire::Existing { present, writing })
        }
        Body::MakeDir(v) => Body::Done(wire::Done {
            path: store.make_directory(&v.parent, &v.name)?,
        }),
        Body::Rename(v) => Body::Done(wire::Done {
            path: store.rename(&v.path, &v.name)?,
        }),
        Body::Remove(v) => {
            store.remove(&v.path, v.recursive, stop)?;
            Body::Done(wire::Done { path: v.path })
        }
        other => anyhow::bail!((t().features.transfer_not_management_operation)(
            other.name()
        )),
    })
}

pub struct Engine<S: Store> {
    journal: notices::Journal,
    store: Arc<S>,
    output: mpsc::Sender<Packet>,
    transfers: HashMap<u32, Active>,
    work: tokio::task::JoinSet<Option<(u32, u64)>>,
    generation: u64,
    fragments: wire::Reassembly,
    stop: CancellationToken,
}

impl<S: Store> Engine<S> {
    pub fn new(store: S, output: mpsc::Sender<Packet>, journal: notices::Journal) -> Self {
        Self {
            journal,
            store: Arc::new(store),
            output,
            transfers: HashMap::new(),
            work: tokio::task::JoinSet::new(),
            generation: 0,
            fragments: Default::default(),
            stop: CancellationToken::new(),
        }
    }

    fn reap(&mut self) {
        while let Some(done) = self.work.try_join_next() {
            if let Ok(Some((id, generation))) = done
                && self
                    .transfers
                    .get(&id)
                    .is_some_and(|t| t.generation == generation)
            {
                self.transfers.remove(&id);
            }
        }
        self.transfers.retain(|_, t| !t.events.is_closed());
    }

    /// Handle one frame from the controller. Never waits for disk work.
    pub async fn receive(&mut self, bytes: &[u8]) -> Result<()> {
        self.reap();
        let Some(frame) = wire::classify(bytes)? else {
            return Ok(());
        };
        match frame {
            Frame::Chunk(chunk) => {
                let Some(active) = self.transfers.get(&chunk.stream) else {
                    // In flight after a cancel or a failure; dropped.
                    return Ok(());
                };
                let accounted = {
                    let mut window = super::lock(&active.shared.window);
                    let received = window.received();
                    window.receive(received, chunk.data.len())
                };
                if let Err(error) = accounted {
                    *super::lock(&active.shared.fault) =
                        Some((t().features.transfer_controller_exceeded_window)(
                            &error.to_string(),
                        ));
                    active.shared.stop.cancel();
                    return Ok(());
                }
                let _ = active.events.send(Event::Chunk(chunk));
            }
            Frame::Flow(flow) => {
                if let Some(active) = self.transfers.get(&flow.stream)
                    && super::lock(&active.shared.credit).grant(flow.credit)
                {
                    active.shared.changed.notify_waiters();
                }
            }
            Frame::File(header, body) => {
                if header.is_response() {
                    return Ok(());
                }
                let Some(received) = self.fragments.push(&header, body)? else {
                    return Ok(());
                };
                ensure!(
                    received.request_id != 0,
                    "{}",
                    t().features.transfer_controller_sent_push
                );
                let Ok(body) = received.body else {
                    return Ok(());
                };
                self.request(received.request_id, body)?;
            }
        }
        Ok(())
    }

    fn request(&mut self, id: u32, body: Body) -> Result<()> {
        let output = Output {
            output: self.output.clone(),
            failure: S::failure,
        };
        match body {
            Body::List(_)
            | Body::MakeDir(_)
            | Body::Rename(_)
            | Body::Remove(_)
            | Body::Exists(_) => {
                ensure!(
                    self.work.len() < 32,
                    "{}",
                    t().features.transfer_too_many_operations
                );
                let store = self.store.clone();
                let stop = self.stop.child_token();
                self.work.spawn(async move {
                    let name = body.name();
                    let blocking = stop.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        operation(body, &store, &blocking)
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.into()));
                    let sent = match result {
                        Ok(reply) => output.respond(id, reply).await,
                        Err(error) => {
                            tracing::warn!(request = name, error = %format!("{error:#}"), "host file operation failed");
                            output.fail(id, &error).await
                        }
                    };
                    if let Err(error) = sent {
                        tracing::debug!(%error, "host file reply not sent");
                    }
                    None
                });
            }
            Body::Upload(upload) => {
                let transfer = upload.transfer;
                let key = upload.key.clone();
                let (task, run) = self.admit(transfer, key)?;
                let store = self.store.clone();
                let journal = self.journal.clone();
                self.work.spawn(async move {
                    transfer::upload(id, upload, run, output, store, journal).await;
                    Some(task)
                });
            }
            Body::Download(download) => {
                let transfer = download.transfer;
                let key = download.key.clone();
                let (task, run) = self.admit(transfer, key)?;
                let journal = self.journal.clone();
                self.work.spawn(async move {
                    transfer::download::<S>(id, download, run, output, journal).await;
                    Some(task)
                });
            }
            Body::UploadStart(start) => self.start(start.transfer, id, Body::UploadStart(start))?,
            Body::DownloadStart(start) => {
                self.start(start.transfer, id, Body::DownloadStart(start))?
            }
            Body::Cancel(cancel) => {
                if let Some(active) = self
                    .transfers
                    .get(&cancel.transfer)
                    .filter(|_| cancel.transfer != 0)
                    .or_else(|| {
                        self.transfers
                            .values()
                            .find(|t| !cancel.key.is_empty() && t.key == cancel.key)
                    })
                {
                    // The task answers once it stopped and saved its state;
                    // one that already released its queue left it to us.
                    *super::lock(&active.shared.cancel) = Some((id, cancel.discard));
                    active.shared.stop.cancel();
                    active.shared.changed.notify_waiters();
                    if !active.events.is_closed()
                        || super::lock(&active.shared.cancel).take().is_none()
                    {
                        return Ok(());
                    }
                }
                let store = self.store.clone();
                self.work.spawn(async move {
                    let result = if cancel.discard {
                        tokio::task::spawn_blocking(move || store.clear(&cancel.key))
                            .await
                            .unwrap_or_else(|e| Err(e.into()))
                    } else {
                        Ok(())
                    };
                    let _ = match result {
                        Ok(()) => output.respond(id, Body::Done(wire::Done::default())).await,
                        Err(error) => output.fail(id, &error).await,
                    };
                    None
                });
            }
            other => {
                return Err(Failure::new(
                    code::PROTOCOL,
                    (t().features.transfer_unsupported_request)(other.name()),
                )
                .into());
            }
        }
        Ok(())
    }

    /// Admit a new transfer `id`.
    fn admit(&mut self, id: u32, key: String) -> Result<((u32, u64), transfer::Run)> {
        ensure!(
            self.transfers.len() < 8,
            Failure::new(code::BUSY, t().features.transfer_too_many_transfers)
        );
        ensure!(
            id != 0 && !self.transfers.contains_key(&id),
            Failure::new(code::PROTOCOL, t().features.transfer_duplicate_id)
        );
        ensure!(
            key.is_empty() || !self.transfers.values().any(|t| t.key == key),
            Failure::new(code::BUSY, t().features.transfer_task_in_progress)
        );
        self.generation = self
            .generation
            .checked_add(1)
            .context(t().features.transfer_generations_exhausted)?;
        let (events, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            credit: Mutex::new(Credit::new(INITIAL_WINDOW)),
            window: Mutex::new(Window::new()),
            changed: Notify::new(),
            cancel: Mutex::new(None),
            fault: Mutex::new(None),
            stop: self.stop.child_token(),
        });
        let entry = Arc::new(std::sync::atomic::AtomicU32::new(wire::WHOLE_TRANSFER));
        self.transfers.insert(
            id,
            Active {
                generation: self.generation,
                key,
                entry: entry.clone(),
                events,
                shared: shared.clone(),
            },
        );
        Ok((
            (id, self.generation),
            transfer::Run {
                id,
                events: receiver,
                shared,
                entry,
            },
        ))
    }

    fn start(&mut self, transfer: u32, id: u32, body: Body) -> Result<()> {
        let active = self
            .transfers
            .get(&transfer)
            .ok_or_else(|| Failure::new(code::CANCELLED, t().features.transfer_ended))?;
        active
            .events
            .send(Event::Start(id, body))
            .map_err(|_| Failure::new(code::CANCELLED, t().features.transfer_ended))?;
        Ok(())
    }

    pub async fn close(mut self) {
        self.stop.cancel();
        self.transfers.clear();
        while self.work.join_next().await.is_some() {}
    }

    /// Notices for the controller that every running transfer lost its
    /// permission.
    pub fn revoked(&self) -> Vec<Packet> {
        self.transfers
            .iter()
            .map(|(&transfer, active)| {
                Packet::session(wire::item_done(wire::ItemDone::new(
                    transfer,
                    active.entry.load(std::sync::atomic::Ordering::Acquire),
                    code::DENIED,
                )))
            })
            .collect()
    }
}

impl<S: Store> Drop for Engine<S> {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
mod tests;
