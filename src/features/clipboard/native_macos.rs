//! macOS clipboard adapter: text and image sync over NSPasteboard (arboard),
//! with `changeCount` polling for local changes — the same shape as the Linux
//! adapter, minus its file/drag machinery, which stays unwired here.
use super::formats::{self, Format};
use super::*;
use anyhow::Context as _;
use objc2_app_kit::NSPasteboard;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::sync::mpsc::sync_channel;
use std::time::Duration;

pub(super) use super::formats::safe_name;

const POLL: Duration = Duration::from_millis(400);
/// Anything larger is a transfer, not a clipboard paste.
const MAX_CLIP: usize = 32 * 1024 * 1024;

pub(super) enum Command {
    Activate(Weak<Inner>),
    DropFiles(
        Arc<super::drag::Submission>,
        PreparedFiles,
        ClipboardFormatListRequestKind,
    ),
    Remove(u64),
    Offer(
        Weak<Inner>,
        u64,
        Vec<ClipboardFormat>,
        Option<ClipboardFormatListRequestKind>,
    ),
    Request(Weak<Inner>, u64, i64, ClipboardRequestKind),
    Text(Weak<Inner>, u64, i64, String),
    PublishFiles(
        Weak<Inner>,
        u64,
        PreparedFiles,
        tokio::sync::oneshot::Sender<Result<(), String>>,
    ),
}

/// Local files picked for a drag or a drop. Never produced here yet.
pub(super) struct PreparedFiles {
    summary: FileSummary,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileSummary {
    pub count: u32,
    pub bytes: u64,
    pub first_name: String,
}
impl PreparedFiles {
    pub fn summary(&self) -> FileSummary {
        self.summary.clone()
    }
}
pub(super) fn prepare_files(
    _paths: Vec<PathBuf>,
    _allowed: impl Fn() -> bool,
) -> Result<PreparedFiles> {
    bail!("macOS clipboard files: not yet wired")
}

/// Files a peer offers; on macOS none are ever received, so the inner state
/// only carries what `drag.rs` reads directly (`session`, `epoch`).
pub(super) struct RemoteOffer {
    pub(super) session: Arc<Inner>,
    pub(super) epoch: u64,
}
#[derive(Clone)]
pub(crate) struct FileOffer(pub(super) Arc<RemoteOffer>);
pub(crate) struct FileOfferStatus {
    pub bytes_read: u64,
    pub completed: Option<Result<(), String>>,
}
impl FileOffer {
    pub fn prepare(&self) -> Result<FileSummary> {
        bail!("macOS clipboard files: not yet wired")
    }
    pub fn object(&self) -> Result<crate::platform::drag_drop::Files> {
        bail!("macOS clipboard files: not yet wired")
    }
    pub fn dragging(&self, _value: bool) {}
    pub fn cancel(&self) {
        self.0.session.cancel_pending();
    }
    pub(super) fn valid(&self) -> bool {
        false
    }
    pub(super) fn manifest(&self) -> Result<Vec<ClipboardFileDescriptor>> {
        bail!("macOS clipboard files: not yet wired")
    }
    pub(super) fn read(&self, _index: usize, _offset: u64, _length: usize) -> Result<Vec<u8>> {
        bail!("macOS clipboard files: not yet wired")
    }
    pub fn status(&self) -> FileOfferStatus {
        FileOfferStatus {
            bytes_read: 0,
            completed: Some(Err("macOS clipboard files: not yet wired".into())),
        }
    }
}

/// What the local clipboard holds right now, in the CF_ forms the wire speaks.
#[derive(Default, Clone, PartialEq, Eq)]
struct LocalSnap {
    text: Option<String>,
    image: Option<Vec<u8>>,
}

struct State {
    sessions: HashMap<u64, Weak<Inner>>,
    published: HashMap<u64, Vec<Format>>,
    clipboard: Option<arboard::Clipboard>,
    local: LocalSnap,
    change: isize,
}

struct Worker {
    sender: std::sync::mpsc::SyncSender<Command>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}
static WORKER: OnceLock<std::result::Result<Worker, String>> = OnceLock::new();

pub(super) fn start() -> Result<()> {
    WORKER
        .get_or_init(|| {
            let (sender, receiver) = sync_channel(64);
            let thread = std::thread::Builder::new()
                .name("UU clipboard".into())
                .spawn(move || run(receiver))
                .map_err(|error| format!("启动剪贴板线程失败：{error}"))?;
            Ok(Worker {
                sender,
                thread: Mutex::new(Some(thread)),
            })
        })
        .as_ref()
        .map(|_| ())
        .map_err(|error| anyhow!(error.clone()))
}
pub(super) fn post(command: Command) -> Result<()> {
    start()?;
    let worker = WORKER
        .get()
        .and_then(|worker| worker.as_ref().ok())
        .context("剪贴板线程不可用")?;
    worker
        .sender
        .try_send(command)
        .map_err(|_| anyhow!("剪贴板队列已满或已关闭"))
}
pub(super) fn pump() {}
pub(super) fn shutdown() {
    let Some(Ok(worker)) = WORKER.get() else {
        return;
    };
    let _ = worker.sender.try_send(Command::Remove(u64::MAX));
    let thread = lock(&worker.thread).take();
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

fn change_count() -> isize {
    NSPasteboard::generalPasteboard().changeCount()
}

fn run(receiver: std::sync::mpsc::Receiver<Command>) {
    let mut state = State {
        sessions: HashMap::new(),
        published: HashMap::new(),
        clipboard: arboard::Clipboard::new().ok(),
        local: LocalSnap::default(),
        // Forces the first poll to publish the clipboard that is already
        // there when a session activates, like the Linux watcher's first
        // event does.
        change: isize::MIN,
    };
    if state.clipboard.is_none() {
        tracing::warn!("系统剪贴板不可用，本地复制不会被同步");
    }
    loop {
        let command = match receiver.recv_timeout(POLL) {
            Ok(Command::Remove(u64::MAX)) => break,
            Ok(command) => Some(command),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some(command) = command {
            process(&mut state, command);
        }
        if let Err(error) = poll_local(&mut state) {
            tracing::warn!(error = format!("{error:#}"), "读取本地剪贴板失败");
        }
    }
}

fn process(state: &mut State, command: Command) {
    match command {
        Command::Activate(weak) => {
            if let Some(session) = weak.upgrade() {
                state.sessions.insert(session.id, Arc::downgrade(&session));
                tracing::debug!(id = session.id, "剪贴板会话已注册");
            }
        }
        Command::Remove(id) => {
            state.sessions.remove(&id);
            state.published.remove(&id);
        }
        Command::Offer(weak, epoch, formats_offered, drop) => {
            if let Some(session) = weak.upgrade().filter(|session| session.valid(epoch)) {
                let result = if drop.is_some() {
                    Err(anyhow!("macOS 暂不支持文件拖放"))
                } else {
                    accept_offer(state, &session, epoch, formats_offered)
                };
                if let Err(error) = result {
                    tracing::warn!(error = format!("{error:#}"), "接受远端剪贴板失败");
                    session.fail(error.to_string());
                }
            }
        }
        Command::Text(weak, epoch, id, text) => {
            if let Some(session) = weak.upgrade().filter(|session| session.valid(epoch)) {
                let result = if text.is_empty() {
                    Err(anyhow!("空文本"))
                } else {
                    write_text(state, &text)
                };
                if let Err(error) = &result {
                    tracing::debug!(%error, "写入本地剪贴板文本失败");
                }
                let _ = session.emit(
                    epoch,
                    Envelope {
                        request: None,
                        response: Some(Response {
                            header: Some(Header { id }),
                            clip: None,
                            text: Some(ClipboardTextChangeResponse {
                                err: if result.is_ok() { 1 } else { 2 },
                            }),
                        }),
                    },
                );
            }
        }
        Command::DropFiles(..) | Command::PublishFiles(..) => {}
        Command::Request(weak, epoch, id, kind) => {
            if let Some(session) = weak.upgrade().filter(|session| session.valid(epoch))
                && let Err(error) = serve(state, &session, epoch, id, kind)
            {
                session.fail(error.to_string());
            }
        }
    }
}

fn sessions(state: &State) -> Vec<Arc<Inner>> {
    state
        .sessions
        .values()
        .filter_map(std::sync::Weak::upgrade)
        .collect()
}

/// Publish a local copy: advertise its formats so the peer can pull them.
fn poll_local(state: &mut State) -> Result<()> {
    if state.sessions.is_empty() {
        return Ok(());
    }
    let change = match state.clipboard.is_some() {
        true => change_count(),
        false => return Ok(()),
    };
    if change == state.change {
        return Ok(());
    }
    state.change = change;
    let snapshot = read_local(state);
    // shortcut: identical content re-copied locally is not re-sent; the peer
    // already holds that copy. Re-sending needs write counting, macos later.
    if snapshot == state.local {
        return Ok(());
    }
    state.local = snapshot.clone();
    let ids: Vec<(u32, String)> = {
        let mut ids = Vec::new();
        if state.local.text.is_some() {
            ids.push((13, String::new()));
            ids.push((1, String::new()));
        }
        if state.local.image.is_some() {
            ids.push((8, String::new()));
        }
        ids
    };
    tracing::debug!(
        text = state.local.text.is_some(),
        image = state.local.image.is_some(),
        "本地剪贴板已变化"
    );
    for session in sessions(state) {
        let links = formats::outgoing(
            &ids,
            session.platform.load(Ordering::Acquire),
            session.file_allowed(),
        );
        if links.is_empty() {
            state.published.remove(&session.id);
            continue;
        }
        state.published.insert(session.id, links.clone());
        session.emit(
            session.epoch.load(Ordering::Acquire),
            request(
                session.next(),
                ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
                    formats: links.into_iter().map(|format| format.wire).collect(),
                    has_action: 0,
                    drag_drop_action: None,
                }),
            ),
        )?;
        *lock(&session.error) = None;
    }
    Ok(())
}

fn read_local(state: &mut State) -> LocalSnap {
    let Some(clipboard) = state.clipboard.as_mut() else {
        return LocalSnap::default();
    };
    if let Ok(text) = clipboard.get_text()
        && !text.is_empty()
    {
        return LocalSnap {
            text: Some(text),
            image: None,
        };
    }
    clipboard
        .get_image()
        .ok()
        .and_then(|image| {
            formats::rgba_to_dib(image.width as u32, image.height as u32, &image.bytes).ok()
        })
        .map(|dib| LocalSnap {
            text: None,
            image: Some(dib),
        })
        .unwrap_or_default()
}

/// Record our own write so the poll reads it back as an echo, not a copy.
fn note_write(state: &mut State, snapshot: LocalSnap) {
    state.change = change_count();
    state.local = snapshot;
}

fn write_text(state: &mut State, text: &str) -> Result<()> {
    let clipboard = state.clipboard.as_mut().context("系统剪贴板不可用")?;
    clipboard
        .set_text(text.to_owned())
        .context("写入系统剪贴板失败")?;
    note_write(
        state,
        LocalSnap {
            text: Some(text.to_owned()),
            image: None,
        },
    );
    Ok(())
}

fn write_image(state: &mut State, dib: &[u8]) -> Result<()> {
    let (width, height, rgba) = formats::dib_to_rgba(dib)?;
    let clipboard = state.clipboard.as_mut().context("系统剪贴板不可用")?;
    clipboard
        .set_image(arboard::ImageData {
            width: width as usize,
            height: height as usize,
            bytes: std::borrow::Cow::Owned(rgba),
        })
        .context("写入系统剪贴板失败")?;
    note_write(
        state,
        LocalSnap {
            text: None,
            image: Some(dib.to_vec()),
        },
    );
    Ok(())
}

/// The peer's clipboard changed: fetch the best format and write it locally.
fn accept_offer(
    state: &mut State,
    session: &Arc<Inner>,
    epoch: u64,
    offered: Vec<ClipboardFormat>,
) -> Result<()> {
    if offered.is_empty() {
        return Ok(());
    }
    let platform = session.platform.load(Ordering::Acquire);
    let links: Vec<Format> = offered
        .into_iter()
        .filter_map(|format| formats::incoming(format, platform, false))
        .collect();
    let Some(format) = [13u32, 1, 8, 17]
        .into_iter()
        .find_map(|id| links.iter().find(|format| format.local == id))
        .cloned()
    else {
        return Ok(());
    };
    let data = session.data(epoch, &format.wire)?;
    ensure!(data.len() <= MAX_CLIP, "剪贴板内容过大");
    let data = formats::convert(data, &format, platform, false)?;
    match format.local {
        13 => {
            let text = utf16_text(&data)?;
            write_text(state, &text)?;
        }
        1 => {
            let text = String::from_utf8_lossy(&data)
                .trim_end_matches('\0')
                .replace("\r\n", "\n");
            write_text(state, &text)?;
        }
        8 | 17 => write_image(state, &data)?,
        _ => return Ok(()),
    }
    *lock(&session.error) = None;
    Ok(())
}

fn serve(
    state: &State,
    session: &Arc<Inner>,
    epoch: u64,
    id: i64,
    kind: ClipboardRequestKind,
) -> Result<()> {
    let ClipboardRequestKind::FormatDataAsk(ask) = kind else {
        bail!("macOS 暂不支持文件剪贴板");
    };
    let result = (|| -> Result<Vec<u8>> {
        let format = state
            .published
            .get(&session.id)
            .context("原剪贴板已失效")?
            .iter()
            .find(|format| {
                format.wire.id == ask.format_id
                    && (ask.format_name.is_empty() || ask.format_name == format.wire.name)
            })
            .context("未发布该剪贴板格式")?
            .clone();
        let data = match format.local {
            13 => state
                .local
                .text
                .as_deref()
                .map(formats::unicode)
                .context("本地剪贴板没有文本")?,
            1 => state
                .local
                .text
                .as_deref()
                .map(|text| {
                    let mut bytes = text.replace('\n', "\r\n").into_bytes();
                    bytes.push(0);
                    bytes
                })
                .context("本地剪贴板没有文本")?,
            8 | 17 => state.local.image.clone().context("本地剪贴板没有图片")?,
            _ => bail!("不支持的本地剪贴板格式 {}", format.wire.name),
        };
        formats::convert(
            data,
            &format,
            session.platform.load(Ordering::Acquire),
            true,
        )
    })()
    .inspect_err(|error| {
        tracing::info!(
            format = %ask.format_name,
            format_id = ask.format_id,
            %error,
            "剪贴板格式答不上"
        );
    });
    match result {
        Ok(data) if !data.is_empty() => {
            session.enqueue(Outbound::Blocks(epoch, id, ask.block_key, data))
        }
        _ => session.emit(
            epoch,
            response(
                id,
                ClipboardResponseKind::FormatDataConfirm(ClipboardFormatDataConfirm {
                    err: 2,
                    block_key: ask.block_key,
                    block_count: 0,
                }),
            ),
        ),
    }
}

fn utf16_text(bytes: &[u8]) -> Result<String> {
    ensure!(bytes.len().is_multiple_of(2), "无效的Unicode剪贴板");
    let mut words: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    while words.last() == Some(&0) {
        words.pop();
    }
    if words.first() == Some(&0xfeff) {
        words.remove(0);
    }
    Ok(String::from_utf16(&words)?.replace("\r\n", "\n"))
}
