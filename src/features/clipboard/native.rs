//! Source OLE objects stay on one STA; remote providers are thread-safe COM objects.
//! COM callbacks may pump the calling thread's messages;
//! no RefCell borrow or application mutex is held across a call into OLE/network.
use super::formats::{self, Format};
use super::*;
use std::{
    cell::{Cell, RefCell},
    io::{Read, Seek, SeekFrom},
    mem::ManuallyDrop,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::AtomicUsize,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{Com::*, DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Ole::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{BOOL, HRESULT, Interface, Ref, implement},
};
#[link(name = "ole32")]
unsafe extern "system" {
    #[link_name = "OleIsCurrentClipboard"]
    fn ole_is_current(object: *mut std::ffi::c_void) -> HRESULT;
}
fn is_current(object: &IDataObject) -> bool {
    unsafe { ole_is_current(object.as_raw()) == S_OK }
}
const RETRY_BACKOFF_MS: &[u64] = &[10, 15, 20, 25, 35, 45, 60, 80, 100];
const TIMER_DEBOUNCE: usize = 1;
const TIMER_RETRY_OFFER: usize = 2;
const DEBOUNCE_MS: u32 = 40;
const RETRY_OFFER_MS: u32 = 200;
const MAX_DEFERRED_OFFER_RETRIES: u8 = 3;
const MAX_CONCURRENT_RELAYS: usize = 8;
const INBOUND_ECHO_TTL: Duration = Duration::from_secs(4);
const MAX_TEXT_FINGERPRINT_BYTES: usize = 1024 * 1024;
const MAX_DIB_FINGERPRINT_PREFIX: usize = 64 * 1024;

static RELAY_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static LAST_INBOUND_ECHO: OnceLock<Mutex<Option<ContentFingerprint>>> = OnceLock::new();

#[derive(Clone, Copy)]
struct ContentFingerprint {
    format_id: u32,
    len: usize,
    hash: u64,
    recorded: Instant,
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn fingerprint_bytes(format_id: u32, bytes: &[u8]) -> Option<ContentFingerprint> {
    match format_id {
        13 => {
            if bytes.is_empty() || bytes.len() > MAX_TEXT_FINGERPRINT_BYTES {
                return None;
            }
            let mut end = bytes.len() & !1;
            while end >= 2 && bytes[end - 2] == 0 && bytes[end - 1] == 0 {
                end -= 2;
            }
            if end == 0 {
                return None;
            }
            Some(ContentFingerprint {
                format_id,
                len: end,
                hash: fnv1a64(&bytes[..end]),
                recorded: Instant::now(),
            })
        }
        8 | 17 => {
            if bytes.is_empty() {
                return None;
            }
            let prefix = &bytes[..bytes.len().min(MAX_DIB_FINGERPRINT_PREFIX)];
            Some(ContentFingerprint {
                format_id,
                len: bytes.len(),
                hash: fnv1a64(prefix),
                recorded: Instant::now(),
            })
        }
        _ => None,
    }
}

fn record_inbound_echo(format_id: u32, bytes: &[u8]) {
    if let Some(fp) = fingerprint_bytes(format_id, bytes) {
        *lock(LAST_INBOUND_ECHO.get_or_init(|| Mutex::new(None))) = Some(fp);
    }
}

fn clear_inbound_echo() {
    *lock(LAST_INBOUND_ECHO.get_or_init(|| Mutex::new(None))) = None;
}

fn current_inbound_echo() -> Option<ContentFingerprint> {
    let mut slot = lock(LAST_INBOUND_ECHO.get_or_init(|| Mutex::new(None)));
    if slot
        .as_ref()
        .is_some_and(|fp| fp.recorded.elapsed() <= INBOUND_ECHO_TTL)
    {
        *slot
    } else {
        *slot = None;
        None
    }
}

struct BurstGuard {
    window_start: Instant,
    count: u32,
    cooldown_until: Option<Instant>,
}
impl BurstGuard {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
            cooldown_until: None,
        }
    }
    fn allow(&mut self, limit: u32, window: Duration, cooldown: Duration) -> bool {
        let now = Instant::now();
        if self.cooldown_until.is_some_and(|until| now < until) {
            return false;
        }
        self.cooldown_until = None;
        if now.duration_since(self.window_start) > window {
            self.window_start = now;
            self.count = 0;
        }
        self.count += 1;
        if self.count > limit {
            self.cooldown_until = Some(now + cooldown);
            self.count = 0;
            return false;
        }
        true
    }
}

fn is_transient_hresult(code: HRESULT) -> bool {
    matches!(
        code.0 as u32,
        0x8004_01D0 // CLIPBRD_E_CANT_OPEN
            | 0x8004_01D1 // CLIPBRD_E_CANT_EMPTY
            | 0x8004_01D2 // CLIPBRD_E_CANT_SET
            | 0x8007_000E // E_OUTOFMEMORY (frequent transient OLE/clipboard proxy error)
            | 0x8001_0001 // RPC_E_CALL_REJECTED
            | 0x8001_010A // RPC_E_SERVERCALL_RETRYLATER
    )
}

fn clipboard_retry<T>(
    mut action: impl FnMut() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    for &delay_ms in RETRY_BACKOFF_MS {
        match action() {
            Err(error) if is_transient_hresult(error.code()) => {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    action()
}

struct ClipboardLock;
impl Drop for ClipboardLock {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn open_clipboard_retry(hwnd: Option<HWND>) -> Result<ClipboardLock> {
    for &delay_ms in RETRY_BACKOFF_MS {
        if unsafe { OpenClipboard(hwnd) }.is_ok() {
            return Ok(ClipboardLock);
        }
        std::thread::sleep(Duration::from_millis(delay_ms));
    }
    match unsafe { OpenClipboard(hwnd) } {
        Ok(()) => Ok(ClipboardLock),
        Err(error) => Err(anyhow!("剪贴板正在被其他程序占用：{error}")),
    }
}

fn sta_hwnd() -> Option<HWND> {
    WORKER
        .get()
        .and_then(|w| w.as_ref().ok())
        .map(|w| HWND(w.hwnd as _))
}

fn arm_timer(hwnd: HWND, id: usize, ms: u32) {
    unsafe {
        let _ = SetTimer(Some(hwnd), id, ms, None);
    }
}

fn disarm_timer(hwnd: HWND, id: usize) {
    unsafe {
        let _ = KillTimer(Some(hwnd), id);
    }
}

const REMOTE_MARKER: &str = "OpenUUYC.Clipboard.Remote";
const OFFICIAL_INBOUND_MARKER: &str = "UURemote.InboundClipboard.v1";
const OFFICIAL_INBOUND_PAYLOAD: &[u8] = b"uuyc-inbound-v1\0";
const WAKE: u32 = WM_APP + 73;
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
    RelayFilesReady {
        session: Weak<Inner>,
        epoch: u64,
        id: i64,
        task_id: u32,
        offer: Arc<RemoteOffer>,
        result: Result<Vec<ClipboardFileDescriptor>, String>,
    },
}
struct Worker {
    sender: SyncSender<Command>,
    hwnd: isize,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}
static WORKER: OnceLock<std::result::Result<Worker, String>> = OnceLock::new();
thread_local! {
    static IS_STA: Cell<bool> = const { Cell::new(false) };
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static WRITING: Cell<bool> = const { Cell::new(false) };
    static RENDER_DEPTH: Cell<u32> = const { Cell::new(0) };
    static DEFERRED_WAKE: Cell<bool> = const { Cell::new(false) };
    static DEFERRED_CHANGE: Cell<bool> = const { Cell::new(false) };
    static DEFERRED_RETRY_OFFER: Cell<bool> = const { Cell::new(false) };
}
struct Writing(bool);
impl Writing {
    fn new() -> Self {
        Self(WRITING.with(|w| w.replace(true)))
    }
}
impl Drop for Writing {
    fn drop(&mut self) {
        WRITING.with(|w| w.set(self.0));
    }
}
struct RenderGuard(bool);
impl RenderGuard {
    fn new() -> Self {
        let active = IS_STA.with(Cell::get);
        if active {
            RENDER_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        }
        Self(active)
    }
}
impl Drop for RenderGuard {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        let remaining = RENDER_DEPTH.with(|d| {
            let next = d.get().saturating_sub(1);
            d.set(next);
            next
        });
        if remaining == 0
            && let Some(hwnd) = sta_hwnd()
        {
            if DEFERRED_WAKE.with(|f| f.replace(false)) {
                let _ = unsafe { PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0)) };
            }
            if DEFERRED_CHANGE.with(|f| f.replace(false)) {
                arm_timer(hwnd, TIMER_DEBOUNCE, DEBOUNCE_MS);
            }
            if DEFERRED_RETRY_OFFER.with(|f| f.replace(false)) {
                arm_timer(hwnd, TIMER_RETRY_OFFER, 20);
            }
        }
    }
}
/// 这张表里那份清单是哪条路发出去的，决定本地剪贴板变了之后它还能不能用。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Clipboard,
    Drag,
}
struct State {
    receiver: Receiver<Command>,
    sessions: HashMap<u64, Weak<Inner>>,
    published: HashMap<u64, (Arc<LocalSource>, Vec<Format>)>,
    /// 每个会话、每个任务号发出去的那份文件清单。
    ///
    /// 剪贴板和拖放共用这张表，但换的是两种东西：剪贴板那条是**缓存**，本地剪贴板
    /// 一换就必须作废——剪贴板这条路上对方用的任务号是固定一个（官方客户端写死的
    /// 0），缓存不清的话，第二次复制再来问还是第一份清单，粘出来就是上一次复制的
    /// 东西。拖放那条是某一次拖放的凭据，只能等那次拖放自己结束，所以两种要分开记。
    tasks: HashMap<(u64, u32), (Origin, Arc<LocalFiles>)>,
    drag_sources: HashMap<u64, (Arc<LocalFiles>, Arc<super::drag::Submission>)>,
    owner: Option<(IDataObject, Arc<RemoteOffer>)>,
    pending_offer: Option<(IDataObject, Arc<RemoteOffer>, u8)>,
    sequence: u32,
    relay_burst: BurstGuard,
    local_burst: BurstGuard,
}
pub(super) fn start() -> Result<()> {
    WORKER
        .get_or_init(|| {
            let (sender, receiver) = sync_channel(256);
            let (ready, wait) = sync_channel(1);
            let thread = std::thread::Builder::new()
                .name("UU clipboard STA".into())
                .spawn(move || unsafe {
                    IS_STA.with(|f| f.set(true));
                    let result = (|| -> windows::core::Result<HWND> {
                        OleInitialize(None)?;
                        let module = GetModuleHandleW(None)?;
                        let class = windows::core::w!("OpenUUYC.Clipboard.STA");
                        let wc = WNDCLASSW {
                            lpfnWndProc: Some(window_proc),
                            hInstance: module.into(),
                            lpszClassName: class,
                            ..Default::default()
                        };
                        if RegisterClassW(&wc) == 0 {
                            return Err(windows::core::Error::from_thread());
                        }
                        STATE.with(|s| {
                            *s.borrow_mut() = Some(State {
                                receiver,
                                sessions: HashMap::new(),
                                published: HashMap::new(),
                                tasks: HashMap::new(),
                                drag_sources: HashMap::new(),
                                owner: None,
                                pending_offer: None,
                                sequence: 0,
                                relay_burst: BurstGuard::new(),
                                local_burst: BurstGuard::new(),
                            })
                        });
                        let hwnd = CreateWindowExW(
                            WINDOW_EX_STYLE(0),
                            class,
                            windows::core::w!(""),
                            WINDOW_STYLE(0),
                            0,
                            0,
                            0,
                            0,
                            Some(HWND_MESSAGE),
                            None,
                            Some(module.into()),
                            None,
                        )?;
                        AddClipboardFormatListener(hwnd)?;
                        Ok(hwnd)
                    })();
                    match result {
                        Ok(hwnd) => {
                            let _ = ready.send(Ok(hwnd.0 as isize));
                            let mut msg = MSG::default();
                            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            let _ = RemoveClipboardFormatListener(hwnd);
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => {
                            let _ = ready.send(Err(e.to_string()));
                        }
                    }
                    STATE.with(|s| {
                        s.borrow_mut().take();
                    });
                    IS_STA.with(|f| f.set(false));
                    OleUninitialize();
                })
                .map_err(|e| e.to_string())?;
            let hwnd = wait.recv().map_err(|e| e.to_string())??;
            Ok(Worker {
                sender,
                hwnd,
                thread: Mutex::new(Some(thread)),
            })
        })
        .as_ref()
        .map(|_| ())
        .map_err(|e| anyhow!(e.clone()))
}
pub(super) fn post(command: Command) -> Result<()> {
    let Some(worker) = WORKER.get() else {
        return if matches!(command, Command::Remove(_)) {
            Ok(())
        } else {
            Err(anyhow!("剪贴板服务尚未启动"))
        };
    };
    let worker = worker.as_ref().map_err(|e| anyhow!(e.clone()))?;
    worker
        .sender
        .try_send(command)
        .map_err(|_| anyhow!("剪贴板工作队列繁忙"))?;
    unsafe {
        PostMessageW(Some(HWND(worker.hwnd as _)), WAKE, WPARAM(0), LPARAM(0))?;
    }
    Ok(())
}
pub(super) fn pump() {
    if !IS_STA.with(Cell::get) {
        return;
    }
    unsafe {
        let mut msg = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            if msg.message == WM_QUIT {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
pub(super) fn shutdown() {
    if let Some(Ok(worker)) = WORKER.get() {
        let _ =
            unsafe { PostMessageW(Some(HWND(worker.hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = lock(&worker.thread).take() {
            let _ = thread.join();
        }
    }
}
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_CLOSE => {
            disarm_timer(hwnd, TIMER_DEBOUNCE);
            disarm_timer(hwnd, TIMER_RETRY_OFFER);
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.pending_offer = None;
                }
            });
            for s in sessions() {
                s.active.store(false, Ordering::Release);
                s.cancel_pending();
            }
            retire_owner(true);
            unsafe { PostQuitMessage(0) };
            true
        }
        WM_CLIPBOARDUPDATE => {
            if WRITING.with(Cell::get) {
                return true;
            }
            if RENDER_DEPTH.with(Cell::get) > 0 {
                DEFERRED_CHANGE.with(|f| f.set(true));
            } else {
                arm_timer(hwnd, TIMER_DEBOUNCE, DEBOUNCE_MS);
            }
            true
        }
        WM_TIMER => {
            match w.0 {
                TIMER_DEBOUNCE => {
                    disarm_timer(hwnd, TIMER_DEBOUNCE);
                    if RENDER_DEPTH.with(Cell::get) > 0 {
                        DEFERRED_CHANGE.with(|f| f.set(true));
                    } else if let Err(e) = local_change() {
                        tracing::warn!(error = %e, "local clipboard change sync failed");
                        set_error_all(e.to_string());
                    }
                    true
                }
                TIMER_RETRY_OFFER => {
                    disarm_timer(hwnd, TIMER_RETRY_OFFER);
                    if RENDER_DEPTH.with(Cell::get) > 0 {
                        DEFERRED_RETRY_OFFER.with(|f| f.set(true));
                    } else {
                        retry_pending_offer();
                    }
                    true
                }
                _ => false,
            }
        }
        WAKE => {
            if RENDER_DEPTH.with(Cell::get) > 0 {
                DEFERRED_WAKE.with(|f| f.set(true));
                return true;
            }
            for _ in 0..64 {
                if RENDER_DEPTH.with(Cell::get) > 0 {
                    DEFERRED_WAKE.with(|f| f.set(true));
                    break;
                }
                let command =
                    STATE.with(|s| s.borrow().as_ref().and_then(|s| s.receiver.try_recv().ok()));
                let Some(command) = command else {
                    break;
                };
                process(command);
            }
            true
        }
        _ => false,
    }));
    if matches!(result, Ok(true)) {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }
}
fn sessions() -> Vec<Arc<Inner>> {
    STATE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| {
                s.sessions
                    .values()
                    .filter_map(Weak::upgrade)
                    .filter(|s| s.valid(s.epoch.load(Ordering::Acquire)))
                    .collect()
            })
            .unwrap_or_default()
    })
}
fn set_error_all(error: String) {
    for s in sessions().into_iter().filter(|s| s.file_offers.is_none()) {
        s.fail(error.clone());
    }
}
fn retire_owner(clear: bool) {
    let owner = STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.owner.take()));
    if let Some((object, offer)) = owner {
        offer.cancel();
        offer.session.cancel_pending();
        if clear && is_current(&object) {
            let _writing = Writing::new();
            if let Err(error) = retain_rendered(&offer) {
                tracing::warn!(%error, "retaining rendered clipboard on disconnect failed");
                offer.session.fail(error.to_string());
            }
        }
    }
}
fn retain_rendered(offer: &RemoteOffer) -> Result<()> {
    let hwnd = sta_hwnd().ok_or_else(|| anyhow!("剪贴板窗口已关闭"))?;
    let cache = lock(&offer.cached).clone();
    let _clip = open_clipboard_retry(Some(hwnd))?;
    unsafe {
        EmptyClipboard()?;
    }
    // Preserve both OpenUUYC and official 4.51 inbound origin markers while
    // retaining rendered data so neither process rebroadcasts this cleanup.
    for (marker_name, payload) in [
        (REMOTE_MARKER, &[1u8][..]),
        (OFFICIAL_INBOUND_MARKER, OFFICIAL_INBOUND_PAYLOAD),
    ] {
        let marker = memory_medium(payload)?;
        if unsafe {
            SetClipboardData(
                formats::register(marker_name),
                Some(HANDLE(marker.u.hGlobal.0)),
            )
        }
        .is_err()
        {
            let mut marker = marker;
            unsafe {
                ReleaseStgMedium(&mut marker);
            }
        }
    }
    for (id, bytes) in cache {
        if matches!(id, 14 | 0x8e) {
            unsafe {
                let h = SetEnhMetaFileBits(&bytes);
                if !h.is_invalid() && SetClipboardData(id, Some(HANDLE(h.0))).is_err() {
                    let _ = DeleteEnhMetaFile(Some(h));
                }
            }
        } else {
            let mut medium = memory_medium(&bytes)?;
            if unsafe { SetClipboardData(id, Some(HANDLE(medium.u.hGlobal.0))) }.is_err() {
                unsafe {
                    ReleaseStgMedium(&mut medium);
                }
            }
        }
    }
    Ok(())
}
fn process(command: Command) {
    STATE.with(|v| {
        if let Some(v) = v.borrow_mut().as_mut() {
            for (files, ticket) in v.drag_sources.values_mut() {
                if !ticket.valid() && !files.items.is_empty() {
                    ticket.fail("拖放等待超时或权限已撤销".into());
                    // Keep the rejected publication until its descriptor
                    // request arrives; never substitute ordinary copied files.
                    *files = Arc::new(LocalFiles {
                        items: Vec::new(),
                        object: None,
                        relay: None,
                    });
                }
            }
        }
    });
    match command {
        Command::DropFiles(ticket, files, action) => {
            let result = (|| -> Result<()> {
                ensure!(ticket.valid(), "文件拖放已过期");
                let s = ticket
                    .session
                    .upgrade()
                    .ok_or_else(|| anyhow!("连接已结束"))?;
                let ids = vec![
                    (
                        formats::register("FileGroupDescriptorW"),
                        "FileGroupDescriptorW".into(),
                    ),
                    (formats::register("FileContents"), "FileContents".into()),
                ];
                let links = formats::outgoing(&ids, s.platform.load(Ordering::Acquire), true);
                STATE.with(|v| {
                    if let Some(v) = v.borrow_mut().as_mut() {
                        v.drag_sources.insert(
                            s.id,
                            (
                                Arc::new(LocalFiles {
                                    items: files.items,
                                    object: None,
                                    relay: None,
                                }),
                                ticket.clone(),
                            ),
                        );
                    }
                });
                let sent = s.emit(
                    ticket.epoch,
                    request(
                        s.next(),
                        ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
                            formats: links.into_iter().map(|f| f.wire).collect(),
                            has_action: 1,
                            drag_drop_action: Some(action),
                        }),
                    ),
                );
                if sent.is_ok() {
                    ticket.published.store(true, Ordering::Release);
                }
                sent
            })();
            if let Err(error) = result {
                ticket.fail(error.to_string());
            }
        }
        Command::PublishFiles(weak, epoch, files, reply) => {
            if reply.is_closed() {
                return;
            }
            let result = (|| -> Result<()> {
                let s = weak
                    .upgrade()
                    .filter(|s| s.valid(epoch) && s.file_allowed())
                    .ok_or_else(|| anyhow!("文件发布已取消"))?;
                let ids = vec![
                    (
                        formats::register("FileGroupDescriptorW"),
                        "FileGroupDescriptorW".into(),
                    ),
                    (formats::register("FileContents"), "FileContents".into()),
                ];
                let links = formats::outgoing(&ids, s.platform.load(Ordering::Acquire), true);
                let source = Arc::new(LocalSource::Prepared(Arc::new(LocalFiles {
                    items: files.items,
                    object: None,
                    relay: None,
                })));
                STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.published.insert(s.id, (source, links.clone()));
                    }
                });
                s.emit(
                    epoch,
                    request(
                        s.next(),
                        ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
                            formats: links.into_iter().map(|v| v.wire).collect(),
                            has_action: 0,
                            drag_drop_action: None,
                        }),
                    ),
                )
            })();
            let _ = reply.send(result.map_err(|e| e.to_string()));
        }
        Command::Activate(weak) => {
            if let Some(s) = weak.upgrade() {
                STATE.with(|v| {
                    if let Some(v) = v.borrow_mut().as_mut() {
                        v.sessions.insert(s.id, Arc::downgrade(&s));
                    }
                });
            }
        }
        Command::Remove(id) => {
            let clear = STATE.with(|v| {
                let mut v = v.borrow_mut();
                let Some(v) = v.as_mut() else {
                    return false;
                };
                v.sessions.remove(&id);
                v.published.remove(&id);
                v.published.retain(|_, (src, _)| !src.relays_from(id));
                v.drag_sources.remove(&id);
                v.tasks.retain(|(s, _), (_, f)| {
                    *s != id && !f.relay.as_ref().is_some_and(|o| o.session.id == id)
                });
                if v.pending_offer
                    .as_ref()
                    .is_some_and(|(_, o, _)| o.session.id == id)
                {
                    v.pending_offer = None;
                    if let Some(hwnd) = sta_hwnd() {
                        disarm_timer(hwnd, TIMER_RETRY_OFFER);
                    }
                }
                v.owner.as_ref().is_some_and(|(_, o)| o.session.id == id)
            });
            if clear {
                retire_owner(true);
            }
        }
        Command::Offer(weak, epoch, formats, action) => {
            if let Some(s) = weak.upgrade().filter(|s| s.valid(epoch)) {
                if let Err(e) = set_offer(s.clone(), epoch, formats, None, action) {
                    tracing::warn!(session = s.id, error = %e, "applying remote clipboard offer failed");
                    s.fail(e.to_string());
                }
            }
        }
        Command::RelayFilesReady {
            session,
            epoch,
            id,
            task_id,
            offer,
            result,
        } => {
            let Some(s) = session.upgrade() else {
                return;
            };
            if !s.valid(epoch) {
                let _ = s.enqueue(Outbound::Cleanup(response(
                    id,
                    ClipboardResponseKind::FileDescListResponse(
                        ClipboardFileDescriptorListResponse {
                            task_id,
                            segment_count: 0,
                            err: 2,
                        },
                    ),
                )));
                return;
            }
            let files_result = result
                .map(|list| {
                    (
                        Origin::Clipboard,
                        Arc::new(LocalFiles {
                            items: list
                                .into_iter()
                                .map(|desc| LocalFile {
                                    desc,
                                    path: None,
                                    root: None,
                                })
                                .collect(),
                            object: None,
                            relay: Some(offer),
                        }),
                    )
                })
                .map_err(anyhow::Error::msg);
            if let Err(e) = finish_file_desc_list(&s, epoch, id, task_id, files_result) {
                tracing::warn!(session = s.id, error = %e, "sending relayed file descriptor list failed");
                s.fail(e.to_string());
            }
        }
        Command::Text(weak, epoch, id, text) => {
            if let Some(s) = weak.upgrade() {
                if !s.valid(epoch) {
                    let _ = s.enqueue(Outbound::Cleanup(Envelope {
                        seq: 0,
                        timestamp: 0,
                        request: None,
                        response: Some(Response {
                            header: Some(Header { id }),
                            clip: None,
                            text: Some(ClipboardTextChangeResponse { err: 2 }),
                        }),
                    }));
                    return;
                }
                let result = if text.is_empty() {
                    Err(anyhow!("空文本"))
                } else {
                    // Always publish as CF_UNICODETEXT (13) so Windows auto-synthesizes
                    // CP_ACP CF_TEXT accurately and `offer.cached[13]` hits cleanly.
                    // For macOS peers (platform == 4), provide its UTI so `formats::incoming`
                    // maps it to local CF_UNICODETEXT instead of filtering it out.
                    let platform = s.platform.load(Ordering::Acquire);
                    let wire_format = if platform == 4 {
                        ClipboardFormat {
                            id: 13,
                            name: "public.utf8-plain-text".into(),
                        }
                    } else {
                        ClipboardFormat {
                            id: 13,
                            name: String::new(),
                        }
                    };
                    set_offer(
                        s.clone(),
                        epoch,
                        vec![wire_format],
                        Some(formats::unicode(&text)),
                        None,
                    )
                };
                let _ = s.emit(
                    epoch,
                    Envelope {
                        seq: 0,
                        timestamp: 0,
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
        Command::Request(weak, epoch, id, kind) => {
            if let Some(s) = weak.upgrade() {
                let refused = unavailable(Request {
                    header: Some(Header { id }),
                    clip: Some(ClipboardRequest {
                        which: Some(kind.clone()),
                    }),
                    text: None,
                });
                if !s.valid(epoch) {
                    if let Some(reply) = refused {
                        let _ = s.enqueue(Outbound::Cleanup(reply));
                    }
                } else if let Err(e) = serve(&s, epoch, id, kind) {
                    if !s.valid(epoch) {
                        if let Some(reply) = refused {
                            let _ = s.enqueue(Outbound::Cleanup(reply));
                        }
                    } else {
                        s.fail(e.to_string());
                    }
                }
            }
        }
    }
}
fn set_offer(
    s: Arc<Inner>,
    epoch: u64,
    formats: Vec<ClipboardFormat>,
    text: Option<Vec<u8>>,
    action: Option<ClipboardFormatListRequestKind>,
) -> Result<()> {
    ensure!(
        s.file_offers.is_none() || !formats.is_empty(),
        "独立文件提议为空"
    );
    if formats.is_empty() {
        retire_owner(false);
        clear_pending_offer();
        clear_inbound_echo();
        let _writing = Writing::new();
        if let Err(error) = clipboard_retry(|| unsafe { OleSetClipboard(None::<&IDataObject>) }) {
            tracing::debug!(%error, "clearing clipboard on empty remote offer failed");
            if !is_transient_hresult(error.code()) {
                return Err(error.into());
            }
        }
        *lock(&s.error) = None;
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = unsafe { GetClipboardSequenceNumber() };
            }
        });
        return Ok(());
    }
    let platform = s.platform.load(Ordering::Acquire);
    let mut links: Vec<Format> = formats
        .into_iter()
        .filter_map(|f| formats::incoming(f, platform, s.file_allowed()))
        .collect();
    let descriptor = formats::register("FileGroupDescriptorW");
    let is_files = links.iter().any(|f| f.local == descriptor);
    if is_files && s.file_allowed() {
        let contents = formats::register("FileContents");
        if !links.iter().any(|f| f.local == contents) {
            links.push(Format {
                wire: ClipboardFormat {
                    id: contents,
                    name: "FileContents".into(),
                },
                local: contents,
            });
        }
    }
    if links.is_empty() {
        ensure!(s.file_offers.is_none(), "未提供可接收的文件格式");
        return Ok(());
    }
    if s.file_offers.is_some() || action.is_some() {
        ensure!(
            is_files
                && s.file_allowed()
                && links
                    .iter()
                    .all(|f| f.local == descriptor || f.local == formats::register("FileContents")),
            "独立会话只接受文件格式"
        );
    } else {
        retire_owner(false);
        clear_pending_offer();
    }
    let offer = Arc::new(RemoteOffer {
        file_operation: s.file_offers.is_some() || action.is_some(),
        failure: Mutex::new(None),
        session: s,
        epoch,
        alive: AtomicBool::new(true),
        formats: links,
        task: AtomicU32::new(0),
        descriptors: Mutex::new(None),
        reading: Mutex::new(()),
        read_owner: Mutex::new(None),
        cached: Mutex::new(HashMap::new()),
        in_flight: Mutex::new(HashMap::new()),
        dragging: AtomicBool::new(false),
        objects: AtomicU32::new(0),
        streams: AtomicU32::new(0),
        had_object: AtomicBool::new(false),
        async_started: AtomicBool::new(false),
        async_done: AtomicBool::new(false),
        async_result: AtomicI32::new(0),
        bytes_read: AtomicU64::new(0),
    });
    if let Some(text) = text {
        record_inbound_echo(13, &text);
        lock(&offer.cached).insert(13, text);
    } else {
        clear_inbound_echo();
    }
    if let Some(action) = action {
        return super::drag::receive(FileOffer(offer), action);
    }
    if let Some(sender) = &offer.session.file_offers {
        sender
            .try_send(FileOffer(offer.clone()))
            .map_err(|_| anyhow!("文件提议接收方已关闭或繁忙"))?;
        return Ok(());
    }
    let object = data_object(offer.clone());
    let set_result = {
        let _writing = Writing::new();
        clipboard_retry(|| unsafe { OleSetClipboard(&object) })
    };
    match set_result {
        Ok(()) => {
            *lock(&offer.session.error) = None;
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.owner = Some((object, offer.clone()));
                    s.sequence = unsafe { GetClipboardSequenceNumber() };
                }
            });
        }
        Err(error) if is_transient_hresult(error.code()) => {
            tracing::warn!(
                session = offer.session.id,
                %error,
                "OleSetClipboard hit transient contention; scheduling deferred retry"
            );
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.pending_offer = Some((object, offer.clone(), 0));
                }
            });
            if let Some(hwnd) = sta_hwnd() {
                arm_timer(hwnd, TIMER_RETRY_OFFER, RETRY_OFFER_MS);
            }
        }
        Err(error) => {
            relay_offer_to_peers(&offer, is_files);
            return Err(error.into());
        }
    }
    // Relay the remote offer lazily to all other active ordinary sessions on
    // this machine (e.g., A connected to B & C: copy on B -> paste on C).
    relay_offer_to_peers(&offer, is_files);
    Ok(())
}

fn clear_pending_offer() {
    STATE.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            s.pending_offer = None;
        }
    });
    if let Some(hwnd) = sta_hwnd() {
        disarm_timer(hwnd, TIMER_RETRY_OFFER);
    }
}

fn retry_pending_offer() {
    let pending = STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.pending_offer.take()));
    let Some((object, offer, attempt)) = pending else {
        return;
    };
    if offer.valid().is_err() {
        return;
    }
    let result = {
        let _writing = Writing::new();
        clipboard_retry(|| unsafe { OleSetClipboard(&object) })
    };
    match result {
        Ok(()) => {
            tracing::info!(
                session = offer.session.id,
                attempt = attempt + 1,
                "deferred OleSetClipboard succeeded"
            );
            *lock(&offer.session.error) = None;
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.owner = Some((object, offer));
                    s.sequence = unsafe { GetClipboardSequenceNumber() };
                }
            });
        }
        Err(error)
            if is_transient_hresult(error.code()) && attempt + 1 < MAX_DEFERRED_OFFER_RETRIES =>
        {
            tracing::warn!(
                session = offer.session.id,
                attempt = attempt + 1,
                %error,
                "deferred OleSetClipboard still contended; retrying"
            );
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.pending_offer = Some((object, offer, attempt + 1));
                }
            });
            if let Some(hwnd) = sta_hwnd() {
                arm_timer(hwnd, TIMER_RETRY_OFFER, RETRY_OFFER_MS + 50);
            }
        }
        Err(error) => {
            tracing::warn!(
                session = offer.session.id,
                %error,
                "deferred OleSetClipboard failed permanently"
            );
            offer.session.fail(error.to_string());
        }
    }
}

fn relay_offer_to_peers(offer: &Arc<RemoteOffer>, is_files: bool) {
    let peers: Vec<Arc<Inner>> = sessions()
        .into_iter()
        .filter(|p| p.id != offer.session.id && p.file_offers.is_none())
        .collect();
    if peers.is_empty() {
        return;
    }
    let allowed = STATE.with(|s| {
        s.borrow_mut().as_mut().is_some_and(|s| {
            s.relay_burst
                .allow(8, Duration::from_secs(2), Duration::from_secs(2))
        })
    });
    if !allowed {
        tracing::warn!(
            source_session = offer.session.id,
            "clipboard multi-peer relay rate-limited to prevent echo storm"
        );
        return;
    }
    let relay_ids: Vec<(u32, String)> = if is_files {
        vec![
            (
                formats::register("FileGroupDescriptorW"),
                "FileGroupDescriptorW".into(),
            ),
            (formats::register("FileContents"), "FileContents".into()),
        ]
    } else {
        let mut ids = Vec::new();
        for f in &offer.formats {
            if !ids.iter().any(|(id, _)| *id == f.local) {
                let name = if f.local >= 0xc000 {
                    formats::name(f.local)
                } else {
                    String::new()
                };
                ids.push((f.local, name));
            }
        }
        ids
    };
    if relay_ids.is_empty() {
        return;
    }
    let source = Arc::new(LocalSource::Relay {
        offer: offer.clone(),
        files: is_files,
    });
    for peer in peers {
        if is_files && (!peer.file_allowed() || !offer.session.file_allowed()) {
            continue;
        }
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.tasks.retain(|(owner, task_id), (origin, files)| {
                    *owner != peer.id
                        || (*origin != Origin::Clipboard
                            && *task_id != 0
                            && !files.items.is_empty())
                });
            }
        });
        let links = formats::outgoing(
            &relay_ids,
            peer.platform.load(Ordering::Acquire),
            peer.file_allowed() && offer.session.file_allowed(),
        );
        if links.is_empty() {
            continue;
        }
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.published
                    .insert(peer.id, (source.clone(), links.clone()));
            }
        });
        if let Err(error) = peer.emit(
            peer.epoch.load(Ordering::Acquire),
            request(
                peer.next(),
                ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
                    formats: links.into_iter().map(|f| f.wire).collect(),
                    has_action: 0,
                    drag_drop_action: None,
                }),
            ),
        ) {
            tracing::debug!(
                source_session = offer.session.id,
                target_session = peer.id,
                %error,
                "relaying clipboard format list to peer failed"
            );
        } else {
            *lock(&peer.error) = None;
        }
    }
}

fn clipboard_matches_inbound_echo(fp: ContentFingerprint) -> bool {
    unsafe {
        if IsClipboardFormatAvailable(fp.format_id).is_err() {
            return false;
        }
        let Ok(handle) = GetClipboardData(fp.format_id) else {
            return false;
        };
        let h = HGLOBAL(handle.0);
        let size = GlobalSize(h);
        if size == 0 {
            return false;
        }
        if fp.format_id == 13 && size > MAX_TEXT_FINGERPRINT_BYTES {
            return false;
        }
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            return false;
        }
        let matched = match fp.format_id {
            13 => {
                let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), size);
                fingerprint_bytes(13, slice)
                    .is_some_and(|cur| cur.len == fp.len && cur.hash == fp.hash)
            }
            8 | 17 => {
                let prefix_len = size.min(MAX_DIB_FINGERPRINT_PREFIX);
                let prefix = std::slice::from_raw_parts(ptr.cast::<u8>(), prefix_len);
                size == fp.len && fnv1a64(prefix) == fp.hash
            }
            _ => false,
        };
        let _ = GlobalUnlock(h);
        matched
    }
}

fn local_change() -> Result<()> {
    if WRITING.with(Cell::get) {
        return Ok(());
    }
    let Some(hwnd) = sta_hwnd() else {
        return Ok(());
    };
    if unsafe { GetClipboardOwner() }.is_ok_and(|h| h == hwnd) {
        return Ok(());
    }
    let sessions = sessions()
        .into_iter()
        .filter(|s| s.file_offers.is_none())
        .collect::<Vec<_>>();
    if sessions.is_empty() {
        return Ok(());
    }
    let (owner, sequence) = STATE.with(|s| {
        let s = s.borrow();
        let s = s.as_ref().unwrap();
        (s.owner.as_ref().map(|(o, _)| o.clone()), s.sequence)
    });
    let now = unsafe { GetClipboardSequenceNumber() };
    if now == sequence {
        return Ok(());
    }
    if owner.as_ref().is_some_and(is_current) {
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        return Ok(());
    }
    // Empty clipboard (e.g., transient EmptyClipboard() before SetClipboardData,
    // or password manager auto-clear): avoid hitting empty-clipboard OLE bugs or
    // wiping remote clipboards mid-copy.
    if unsafe { CountClipboardFormats() } == 0 {
        retire_owner(false);
        clear_pending_offer();
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        return Ok(());
    }
    let remote_marker = formats::register(REMOTE_MARKER);
    let official_marker = formats::register(OFFICIAL_INBOUND_MARKER);
    let mut ids = Vec::new();
    let mut has_files = false;
    let mut has_bitmap = false;
    let mut has_dib = false;
    let mut is_remote_or_echo = false;
    {
        let _clip = match open_clipboard_retry(Some(hwnd)) {
            Ok(clip) => clip,
            Err(error) => {
                if unsafe { GetClipboardSequenceNumber() } != now {
                    arm_timer(hwnd, TIMER_DEBOUNCE, 20);
                    return Ok(());
                }
                return Err(error);
            }
        };
        if unsafe {
            IsClipboardFormatAvailable(remote_marker).is_ok()
                || IsClipboardFormatAvailable(official_marker).is_ok()
        } {
            is_remote_or_echo = true;
        } else {
            let mut id = 0u32;
            for _ in 0..256 {
                id = unsafe { EnumClipboardFormats(id) };
                if id == 0 {
                    break;
                }
                let name = if id >= 0xc000 {
                    formats::name(id)
                } else {
                    String::new()
                };
                if id == 15 || name == "FileGroupDescriptorW" {
                    has_files = true;
                }
                if id == 2 {
                    has_bitmap = true;
                }
                if matches!(id, 8 | 17) {
                    has_dib = true;
                }
                if formats::supported(id, &name, false) && !ids.iter().any(|(i, _)| *i == id) {
                    ids.push((id, name));
                }
            }
            if !has_files && has_bitmap && !has_dib {
                // Windows synthesizes CF_DIB (8) on demand from CF_BITMAP (2).
                ids.push((8, String::new()));
            }
            if !has_files
                && let Some(fp) = current_inbound_echo()
                && clipboard_matches_inbound_echo(fp)
            {
                tracing::debug!(
                    format_id = fp.format_id,
                    len = fp.len,
                    "suppressing echoed inbound clipboard rewrite from third-party clipboard sync"
                );
                is_remote_or_echo = true;
            }
        }
    }
    if is_remote_or_echo {
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        return Ok(());
    }
    if unsafe { GetClipboardSequenceNumber() } != now {
        arm_timer(hwnd, TIMER_DEBOUNCE, 20);
        return Ok(());
    }
    if has_files {
        ids = vec![
            (
                formats::register("FileGroupDescriptorW"),
                "FileGroupDescriptorW".into(),
            ),
            (formats::register("FileContents"), "FileContents".into()),
        ];
    }
    if ids.is_empty() {
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        return Ok(());
    }
    let burst_ok = STATE.with(|v| {
        v.borrow_mut().as_mut().is_some_and(|v| {
            v.local_burst
                .allow(10, Duration::from_secs(2), Duration::from_millis(1500))
        })
    });
    if !burst_ok {
        tracing::warn!("local clipboard broadcast rate-limited to prevent echo loop");
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                v.sequence = now;
            }
        });
        return Ok(());
    }
    clear_inbound_echo();
    retire_owner(false);
    clear_pending_offer();
    let source = Arc::new(LocalSource::Local {
        sequence: now,
        files: has_files,
    });
    STATE.with(|v| {
        if let Some(v) = v.borrow_mut().as_mut() {
            v.sequence = now;
        }
    });
    for session in sessions {
        // 本地剪贴板换了，之前按剪贴板发出去的那份文件清单就此作废（见 `tasks` 上的
        // 说明：不清的话对方第二次来问还是第一份，粘出来就是上一次复制的东西）。
        // 作废了几条要记下来：下一次「粘出来还是旧的」时才分得清是这里没作废，
        // 还是作废了但对方仍拿着旧的那份。
        let dropped = STATE.with(|v| {
            let mut v = v.borrow_mut();
            let Some(v) = v.as_mut() else {
                return 0;
            };
            let before = v.tasks.len();
            v.tasks.retain(|(owner, task_id), (origin, files)| {
                *owner != session.id
                    || (*origin != Origin::Clipboard
                        && *task_id != 0
                        && !files.items.is_empty())
            });
            before - v.tasks.len()
        });
        if dropped != 0 {
            tracing::info!(
                session = session.id,
                dropped,
                "本地剪贴板已换，作废发出去的文件清单"
            );
        }
        if session.outbound_blocked() {
            STATE.with(|v| {
                if let Some(v) = v.borrow_mut().as_mut() {
                    v.published.remove(&session.id);
                }
            });
            tracing::debug!(
                session = session.id,
                "skipping outbound clipboard publish from protected process"
            );
            continue;
        }
        let links = formats::outgoing(
            &ids,
            session.platform.load(Ordering::Acquire),
            session.file_allowed(),
        );
        if links.is_empty() && !ids.is_empty() {
            STATE.with(|v| {
                if let Some(v) = v.borrow_mut().as_mut() {
                    v.published.remove(&session.id);
                }
            });
            continue;
        }
        STATE.with(|v| {
            if let Some(v) = v.borrow_mut().as_mut() {
                if v.drag_sources
                    .get(&session.id)
                    .is_some_and(|(_, ticket)| !ticket.valid())
                {
                    v.drag_sources.remove(&session.id);
                }
                v.published
                    .insert(session.id, (source.clone(), links.clone()));
            }
        });
        if let Err(error) = session.emit(
            session.epoch.load(Ordering::Acquire),
            request(
                session.next(),
                ClipboardRequestKind::FormatList(ClipboardFormatListRequest {
                    formats: links.into_iter().map(|f| f.wire).collect(),
                    has_action: 0,
                    drag_drop_action: None,
                }),
            ),
        ) {
            tracing::warn!(session = session.id, %error, "sending local clipboard format list failed");
            session.fail(format!("发送本机剪贴板失败：{error:#}"));
        } else {
            *lock(&session.error) = None;
        }
    }
    Ok(())
}
struct Medium(STGMEDIUM);
impl Drop for Medium {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) }
    }
}
fn format_etc(id: u32, index: i32, tymed: u32) -> FORMATETC {
    FORMATETC {
        cfFormat: id as u16,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: index,
        tymed,
    }
}
fn get_medium(o: &IDataObject, id: u32, index: i32, tymed: u32) -> Result<Medium> {
    Ok(Medium(clipboard_retry(|| unsafe {
        o.GetData(&format_etc(id, index, tymed))
    })?))
}
fn global_bytes(h: HGLOBAL) -> Result<Vec<u8>> {
    unsafe {
        let size = GlobalSize(h);
        ensure!(size <= MAX_DATA, "剪贴板内容超过内存预算");
        if size == 0 {
            return Ok(Vec::new());
        }
        let ptr = GlobalLock(h);
        ensure!(!ptr.is_null(), "无法锁定剪贴板内容");
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(h);
        Ok(bytes)
    }
}
fn memory_medium(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1))?;
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            let _ = GlobalFree(Some(h));
            return Err(E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
        let _ = GlobalUnlock(h);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: h },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}
enum LocalSource {
    Local { sequence: u32, files: bool },
    Prepared(Arc<LocalFiles>),
    Relay { offer: Arc<RemoteOffer>, files: bool },
}
impl LocalSource {
    fn relays_from(&self, session_id: u64) -> bool {
        matches!(self, Self::Relay { offer, .. } if offer.session.id == session_id)
    }
    fn data(&self, format: &Format, platform: i32) -> Result<Vec<u8>> {
        let (sequence, files) = match self {
            Self::Local { sequence, files } => (*sequence, *files),
            Self::Prepared(_) => bail!("文件来源不含文本"),
            Self::Relay { offer, files } => {
                ensure!(!files, "文件数据必须通过文件请求获取");
                let data = offer.fetch_local(format.local)?;
                return formats::convert(data, format, platform, true);
            }
        };
        ensure!(!files, "文件数据必须通过文件请求获取");
        ensure!(
            unsafe { GetClipboardSequenceNumber() } == sequence,
            "原剪贴板已更新"
        );
        let hwnd = sta_hwnd();
        let data = {
            let _clip = open_clipboard_retry(hwnd)?;
            ensure!(
                unsafe { GetClipboardSequenceNumber() } == sequence,
                "原剪贴板已更新"
            );
            let handle = unsafe { GetClipboardData(format.local) }?;
            if matches!(format.local, 14 | 0x8e) {
                unsafe {
                    let h = HENHMETAFILE(handle.0);
                    let n = GetEnhMetaFileBits(h, None);
                    ensure!(n > 0 && n as usize <= MAX_DATA, "图元文件过大或无效");
                    let mut data = vec![0; n as usize];
                    ensure!(
                        GetEnhMetaFileBits(h, Some(&mut data)) == n,
                        "无法读取图元文件"
                    );
                    data
                }
            } else {
                global_bytes(HGLOBAL(handle.0))?
            }
        };
        formats::convert(data, format, platform, true)
    }
    fn files(&self) -> Result<Arc<LocalFiles>> {
        match self {
            Self::Prepared(prepared) => Ok(prepared.clone()),
            Self::Relay { offer, files } => {
                ensure!(*files, "本次剪贴板不含文件");
                let list = offer.list()?;
                Ok(Arc::new(LocalFiles {
                    items: list
                        .into_iter()
                        .map(|desc| LocalFile {
                            desc,
                            path: None,
                            root: None,
                        })
                        .collect(),
                    object: None,
                    relay: Some(offer.clone()),
                }))
            }
            Self::Local { sequence, files } => {
                ensure!(*files, "本次剪贴板不含文件");
                ensure!(
                    unsafe { GetClipboardSequenceNumber() } == *sequence,
                    "原文件剪贴板已更新"
                );
                let drop_paths = {
                    let _clip = open_clipboard_retry(sta_hwnd())?;
                    ensure!(
                        unsafe { GetClipboardSequenceNumber() } == *sequence,
                        "原文件剪贴板已更新"
                    );
                    if unsafe { IsClipboardFormatAvailable(15) }.is_ok() {
                        let handle = unsafe { GetClipboardData(15) }?;
                        let drop = HDROP(handle.0);
                        let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
                        ensure!(count as usize <= MAX_FILES, "文件数量过多");
                        let mut paths = Vec::with_capacity(count as usize);
                        for i in 0..count {
                            let size = unsafe { DragQueryFileW(drop, i, None) };
                            ensure!(size > 0 && size < 32768, "无效的文件路径");
                            let mut buf = vec![0u16; size as usize + 1];
                            unsafe {
                                DragQueryFileW(drop, i, Some(&mut buf));
                            }
                            paths.push(PathBuf::from(String::from_utf16(&buf[..size as usize])?));
                        }
                        Some(paths)
                    } else {
                        None
                    }
                };
                if let Some(paths) = drop_paths {
                    let mut items = Vec::new();
                    for path in paths {
                        ensure!(
                            std::fs::symlink_metadata(&path)?.file_attributes() & 0x400 == 0,
                            "不传输重解析点或链接"
                        );
                        let root = dunce::canonicalize(&path)?;
                        let name = path
                            .file_name()
                            .ok_or_else(|| anyhow!("不能复制磁盘根目录"))?
                            .to_string_lossy()
                            .into_owned();
                        collect_file(&root, &root, &name, &mut items)?;
                    }
                    return Ok(Arc::new(LocalFiles {
                        items,
                        object: None,
                        relay: None,
                    }));
                }
                // Virtual shell files (e.g., copied from inside a ZIP folder):
                // acquire OLE IDataObject transiently only when needed.
                let object = clipboard_retry(|| unsafe { OleGetClipboard() })?;
                let medium = get_medium(
                    &object,
                    formats::register("FileGroupDescriptorW"),
                    -1,
                    TYMED_HGLOBAL.0 as u32,
                )?;
                let data = global_bytes(unsafe { medium.0.u.hGlobal })?;
                let mut desc = parse_descriptors(&data)?;
                for (index, desc) in desc.iter_mut().enumerate() {
                    let start = 4 + index * 592;
                    let flags = u32::from_le_bytes(data[start..start + 4].try_into().unwrap());
                    if flags & 0x40 == 0 && desc.file_attributes & 0x10 == 0 {
                        let content = get_medium(
                            &object,
                            formats::register("FileContents"),
                            index as i32,
                            (TYMED_ISTREAM.0 | TYMED_HGLOBAL.0) as u32,
                        )?;
                        desc.file_size = if content.0.tymed == TYMED_HGLOBAL.0 as u32 {
                            unsafe { GlobalSize(content.0.u.hGlobal) as u64 }
                        } else {
                            let stream = unsafe { content.0.u.pstm.as_ref().cloned() }
                                .ok_or_else(|| anyhow!("文件流不可用"))?;
                            let mut stat = STATSTG::default();
                            unsafe {
                                stream.Stat(&mut stat, STATFLAG_NONAME)?;
                            }
                            stat.cbSize
                        };
                    }
                }
                Ok(Arc::new(LocalFiles {
                    items: desc
                        .into_iter()
                        .map(|desc| LocalFile {
                            desc,
                            path: None,
                            root: None,
                        })
                        .collect(),
                    object: Some(object),
                    relay: None,
                }))
            }
        }
    }
}
struct LocalFile {
    desc: ClipboardFileDescriptor,
    path: Option<PathBuf>,
    root: Option<PathBuf>,
}
pub(super) struct PreparedFiles {
    items: Vec<LocalFile>,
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
    paths: Vec<PathBuf>,
    allowed: impl Fn() -> bool,
) -> Result<PreparedFiles> {
    ensure!(
        !paths.is_empty() && paths.len() <= MAX_FILES,
        "拖放文件数量无效"
    );
    let mut items = Vec::new();
    for path in paths {
        ensure!(allowed(), "文件准备已取消");
        ensure!(
            std::fs::symlink_metadata(&path)?.file_attributes() & 0x400 == 0,
            "不传输重解析点或链接"
        );
        let root = dunce::canonicalize(&path)?;
        let name = path
            .file_name()
            .ok_or_else(|| anyhow!("不能拖放磁盘根目录"))?
            .to_string_lossy();
        collect_file_guarded(&root, &root, &name, &mut items, &allowed)?;
    }
    let summary = file_summary(items.iter().map(|v| &v.desc))?;
    Ok(PreparedFiles { items, summary })
}
fn file_summary<'a>(
    items: impl Iterator<Item = &'a ClipboardFileDescriptor>,
) -> Result<FileSummary> {
    let mut summary = FileSummary {
        count: 0,
        bytes: 0,
        first_name: String::new(),
    };
    for item in items {
        if summary.first_name.is_empty() {
            summary.first_name = item.file_name.clone();
        }
        ensure!(safe_name(&item.file_name), "文件名称不安全");
        summary.count += 1;
        summary.bytes = summary
            .bytes
            .checked_add(item.file_size)
            .ok_or_else(|| anyhow!("文件总大小溢出"))?;
    }
    ensure!(
        summary.count > 0 && summary.count as usize <= MAX_FILES,
        "文件清单为空或过大"
    );
    Ok(summary)
}
struct LocalFiles {
    items: Vec<LocalFile>,
    object: Option<IDataObject>,
    relay: Option<Arc<RemoteOffer>>,
}
pub(super) fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.encode_utf16().count() < 260
        && !s.contains(['\0', ':'])
        && !s.starts_with(['\\', '/'])
        && s.split(['\\', '/']).all(|p| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && !p.ends_with(['.', ' '])
                && !p.chars().any(|c| c < ' ' || "<>\"|?*".contains(c))
                && !matches!(
                    p.split('.')
                        .next()
                        .unwrap_or("")
                        .to_ascii_uppercase()
                        .as_str(),
                    "CON"
                        | "PRN"
                        | "AUX"
                        | "NUL"
                        | "COM1"
                        | "COM2"
                        | "COM3"
                        | "COM4"
                        | "COM5"
                        | "COM6"
                        | "COM7"
                        | "COM8"
                        | "COM9"
                        | "LPT1"
                        | "LPT2"
                        | "LPT3"
                        | "LPT4"
                        | "LPT5"
                        | "LPT6"
                        | "LPT7"
                        | "LPT8"
                        | "LPT9"
                )
        })
}
fn collect_file(path: &Path, root: &Path, name: &str, items: &mut Vec<LocalFile>) -> Result<()> {
    collect_file_guarded(path, root, name, items, &|| true)
}
fn collect_file_guarded(
    path: &Path,
    root: &Path,
    name: &str,
    items: &mut Vec<LocalFile>,
    allowed: &dyn Fn() -> bool,
) -> Result<()> {
    ensure!(allowed(), "文件准备已取消");
    ensure!(
        items.len() < MAX_FILES && safe_name(name),
        "文件数量或名称不支持"
    );
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(meta.file_attributes() & 0x400 == 0, "不传输重解析点或链接");
    let canonical = dunce::canonicalize(path)?;
    ensure!(canonical.starts_with(root), "文件超出复制范围");
    items.push(LocalFile {
        desc: ClipboardFileDescriptor {
            file_name: name.replace('/', "\\"),
            file_attributes: meta.file_attributes(),
            last_write_time: meta.last_write_time(),
            file_size: if meta.is_dir() { 0 } else { meta.file_size() },
        },
        path: Some(canonical.clone()),
        root: Some(root.into()),
    });
    if meta.is_dir() {
        for entry in std::fs::read_dir(canonical)? {
            let e = entry?;
            collect_file_guarded(
                &e.path(),
                root,
                &format!("{}\\{}", name, e.file_name().to_string_lossy()),
                items,
                allowed,
            )?;
        }
    }
    Ok(())
}
impl LocalFiles {
    fn read(&self, r: &ClipboardFileContentsRequest) -> Result<Vec<u8>> {
        let f = self
            .items
            .get(r.list_index as usize)
            .ok_or_else(|| anyhow!("无效的文件索引"))?;
        ensure!(r.requested_len as usize <= FILE_BLOCK, "文件读取请求过大");
        if r.flags == 1 {
            return Ok(f.desc.file_size.to_le_bytes().to_vec());
        }
        ensure!(
            r.flags == 2 && f.desc.file_attributes & 0x10 == 0,
            "无效的文件读取类型"
        );
        let n =
            (r.requested_len as u64).min(f.desc.file_size.saturating_sub(r.pos_offset)) as usize;
        if let Some(path) = &f.path {
            ensure!(
                dunce::canonicalize(path)?.starts_with(f.root.as_ref().unwrap()),
                "文件超出原始复制范围"
            );
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(7)
                .custom_flags(0x00200000)
                .open(path)?;
            ensure!(
                file.metadata()?.file_attributes() & 0x400 == 0,
                "文件已变为链接"
            );
            // Validate the opened handle, not just the path before opening (junction races).
            let mut final_name = vec![0u16; 32768];
            let size = unsafe {
                windows::Win32::Storage::FileSystem::GetFinalPathNameByHandleW(
                    HANDLE(file.as_raw_handle()),
                    &mut final_name,
                    windows::Win32::Storage::FileSystem::FILE_NAME_NORMALIZED,
                )
            } as usize;
            ensure!(
                size > 0 && size < final_name.len(),
                "无法确认复制文件的实际路径"
            );
            let final_path =
                dunce::simplified(Path::new(&String::from_utf16(&final_name[..size])?))
                    .to_path_buf();
            ensure!(
                final_path.starts_with(f.root.as_ref().unwrap()),
                "打开的文件超出原始复制范围"
            );
            file.seek(SeekFrom::Start(r.pos_offset))?;
            let mut data = vec![0; n];
            let mut done = 0;
            while done < n {
                let got = file.read(&mut data[done..])?;
                if got == 0 {
                    break;
                }
                done += got;
            }
            data.truncate(done);
            return Ok(data);
        }
        if let Some(offer) = &self.relay {
            let _busy = offer.enter_read()?;
            return offer.session.read_file(
                offer.epoch,
                offer.task(),
                r.list_index,
                r.pos_offset,
                n,
                2,
                || offer.valid().is_ok(),
            );
        }
        let source = self
            .object
            .as_ref()
            .ok_or_else(|| anyhow!("文件来源已关闭"))?;
        let medium = get_medium(
            source,
            formats::register("FileContents"),
            r.list_index as i32,
            (TYMED_ISTREAM.0 | TYMED_HGLOBAL.0) as u32,
        )?;
        if medium.0.tymed == TYMED_HGLOBAL.0 as u32 {
            let bytes = global_bytes(unsafe { medium.0.u.hGlobal })?;
            let start = usize::try_from(r.pos_offset)?.min(bytes.len());
            return Ok(bytes[start..(start + n).min(bytes.len())].to_vec());
        }
        let stream =
            unsafe { medium.0.u.pstm.as_ref().cloned() }.ok_or_else(|| anyhow!("没有文件流"))?;
        unsafe {
            stream.Seek(i64::try_from(r.pos_offset)?, STREAM_SEEK_SET, None)?;
            let mut bytes = vec![0; n];
            let mut got = 0;
            stream
                .Read(bytes.as_mut_ptr().cast(), n as u32, Some(&mut got))
                .ok()?;
            bytes.truncate(got as usize);
            Ok(bytes)
        }
    }
}
fn spawn_relay_work(f: impl FnOnce() + Send + 'static) -> bool {
    if RELAY_IN_FLIGHT
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < MAX_CONCURRENT_RELAYS).then_some(n + 1)
        })
        .is_err()
    {
        return false;
    }
    struct RelaySlot;
    impl Drop for RelaySlot {
        fn drop(&mut self) {
            RELAY_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let spawned = std::thread::Builder::new()
        .name("UU clipboard relay".into())
        .spawn(move || {
            let _slot = RelaySlot;
            f();
        });
    if spawned.is_err() {
        RELAY_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        return false;
    }
    true
}

fn finish_file_desc_list(
    s: &Arc<Inner>,
    epoch: u64,
    id: i64,
    task_id: u32,
    result: Result<(Origin, Arc<LocalFiles>)>,
) -> Result<()> {
    match result {
        Ok((origin, files)) => {
            if files.items.is_empty() {
                return s.emit(
                    epoch,
                    response(
                        id,
                        ClipboardResponseKind::FileDescListResponse(
                            ClipboardFileDescriptorListResponse {
                                task_id,
                                segment_count: 0,
                                err: 2,
                            },
                        ),
                    ),
                );
            }
            let inserted = STATE.with(|v| {
                let mut v = v.borrow_mut();
                let Some(v) = v.as_mut() else {
                    return false;
                };
                if v.tasks.len() >= 32 {
                    return false;
                }
                v.tasks.insert((s.id, task_id), (origin, files.clone()));
                true
            });
            if !inserted {
                return s.emit(
                    epoch,
                    response(
                        id,
                        ClipboardResponseKind::FileDescListResponse(
                            ClipboardFileDescriptorListResponse {
                                task_id,
                                segment_count: 0,
                                err: 2,
                            },
                        ),
                    ),
                );
            }
            // Stay below the SDK's 512 KiB message ceiling even with long UTF-8 names.
            let mut segments = Vec::<Vec<ClipboardFileDescriptor>>::new();
            let mut current = Vec::new();
            let mut bytes = 0;
            for item in &files.items {
                let size = item.desc.encoded_len() + 8;
                if current.len() == 1500 || bytes + size > 450000 {
                    segments.push(std::mem::take(&mut current));
                    bytes = 0;
                }
                // 线上发 Unix 秒（见 `wire_seconds`）：官方客户端按秒读，
                // 而我们内部、以及给 Windows 的 FILEDESCRIPTORW 里都是 ticks。
                let mut wire = item.desc.clone();
                wire.last_write_time = wire_seconds(wire.last_write_time);
                current.push(wire);
                bytes += size;
            }
            if !current.is_empty() {
                segments.push(current);
            }
            let mut messages = std::collections::VecDeque::new();
            messages.push_back(response(
                id,
                ClipboardResponseKind::FileDescListResponse(ClipboardFileDescriptorListResponse {
                    task_id,
                    segment_count: segments.len() as u32,
                    err: 1,
                }),
            ));
            for (i, items) in segments.into_iter().enumerate() {
                messages.push_back(request(
                    s.next(),
                    ClipboardRequestKind::DescSegment(ClipboardFileDescriptorSegment {
                        task_id,
                        segment_id: i as u32 + 1,
                        file_descs: items,
                    }),
                ));
            }
            s.enqueue(Outbound::Packets(epoch, messages))?;
            Ok(())
        }
        Err(error) => {
            tracing::debug!(session = s.id, task_id, %error, "clipboard file desc list rejected");
            s.emit(
                epoch,
                response(
                    id,
                    ClipboardResponseKind::FileDescListResponse(
                        ClipboardFileDescriptorListResponse {
                            task_id,
                            segment_count: 0,
                            err: 2,
                        },
                    ),
                ),
            )
        }
    }
}

fn serve(s: &Arc<Inner>, epoch: u64, id: i64, kind: ClipboardRequestKind) -> Result<()> {
    match kind {
        ClipboardRequestKind::FormatDataAsk(ask) => {
            let published = STATE.with(|v| {
                v.borrow()
                    .as_ref()
                    .and_then(|v| v.published.get(&s.id).cloned())
            });
            let resolved = (|| -> Result<(Arc<LocalSource>, Format)> {
                let (source, formats) = published.ok_or_else(|| anyhow!("原剪贴板已失效"))?;
                if matches!(*source, LocalSource::Local { .. }) && s.outbound_blocked() {
                    bail!("受保护窗口剪贴板已拦截");
                }
                let format = formats
                    .iter()
                    .find(|f| {
                        f.wire.id == ask.format_id
                            && (ask.format_name.is_empty()
                                || f.wire.name.eq_ignore_ascii_case(&ask.format_name))
                    })
                    .or_else(|| {
                        (!ask.format_name.is_empty()).then(|| {
                            formats
                                .iter()
                                .find(|f| f.wire.name.eq_ignore_ascii_case(&ask.format_name))
                        })?
                    })
                    .cloned()
                    .ok_or_else(|| anyhow!("未发布该剪贴板格式"))?;
                Ok((source, format))
            })();
            match resolved {
                Ok((source, format)) if matches!(*source, LocalSource::Relay { .. }) => {
                    let LocalSource::Relay { offer, files } = source.as_ref() else {
                        unreachable!();
                    };
                    let offer = offer.clone();
                    let files = *files;
                    let target = s.clone();
                    let platform = s.platform.load(Ordering::Acquire);
                    let block_key = ask.block_key.clone();
                    let started = spawn_relay_work(move || {
                        let result = (|| -> Result<Vec<u8>> {
                            ensure!(!files, "文件数据必须通过文件请求获取");
                            let data = offer.fetch_local(format.local)?;
                            formats::convert(data, &format, platform, true)
                        })();
                        match result {
                            Ok(data) if !data.is_empty() => {
                                if let Err(error) = target.enqueue(Outbound::Blocks(
                                    epoch,
                                    id,
                                    block_key.clone(),
                                    data,
                                )) {
                                    tracing::debug!(
                                        session = target.id,
                                        %error,
                                        "enqueueing relayed clipboard blocks failed"
                                    );
                                }
                            }
                            other => {
                                if let Err(error) = other {
                                    tracing::debug!(
                                        session = target.id,
                                        format_id = format.wire.id,
                                        format_name = %format.wire.name,
                                        %error,
                                        "relayed clipboard format fetch failed"
                                    );
                                }
                                let _ = target.emit(
                                    epoch,
                                    response(
                                        id,
                                        ClipboardResponseKind::FormatDataConfirm(
                                            ClipboardFormatDataConfirm {
                                                err: 2,
                                                block_key,
                                                block_count: 0,
                                            },
                                        ),
                                    ),
                                );
                            }
                        }
                    });
                    if started {
                        Ok(())
                    } else {
                        tracing::warn!(session = s.id, "clipboard relay worker pool saturated");
                        s.emit(
                            epoch,
                            response(
                                id,
                                ClipboardResponseKind::FormatDataConfirm(
                                    ClipboardFormatDataConfirm {
                                        err: 2,
                                        block_key: ask.block_key,
                                        block_count: 0,
                                    },
                                ),
                            ),
                        )
                    }
                }
                Ok((source, format)) => {
                    let result = source.data(&format, s.platform.load(Ordering::Acquire));
                    match result {
                        Ok(data) if !data.is_empty() => {
                            s.enqueue(Outbound::Blocks(epoch, id, ask.block_key, data))
                        }
                        other => {
                            if let Err(error) = other {
                                tracing::debug!(
                                    session = s.id,
                                    format_id = ask.format_id,
                                    format_name = %ask.format_name,
                                    %error,
                                    "local clipboard format read failed"
                                );
                            }
                            s.emit(
                                epoch,
                                response(
                                    id,
                                    ClipboardResponseKind::FormatDataConfirm(
                                        ClipboardFormatDataConfirm {
                                            err: 2,
                                            block_key: ask.block_key,
                                            block_count: 0,
                                        },
                                    ),
                                ),
                            )
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        session = s.id,
                        format_id = ask.format_id,
                        format_name = %ask.format_name,
                        %error,
                        "clipboard format ask rejected"
                    );
                    s.emit(
                        epoch,
                        response(
                            id,
                            ClipboardResponseKind::FormatDataConfirm(ClipboardFormatDataConfirm {
                                err: 2,
                                block_key: ask.block_key,
                                block_count: 0,
                            }),
                        ),
                    )
                }
            }
        }
        ClipboardRequestKind::FileDescListRequest(r) => {
            let source = STATE.with(|v| {
                v.borrow()
                    .as_ref()
                    .and_then(|v| v.published.get(&s.id).map(|p| p.0.clone()))
            });
            let explicit = STATE.with(|v| {
                let mut v = v.borrow_mut();
                let v = v.as_mut().unwrap();
                if let Some((origin, files)) = v.tasks.get(&(s.id, r.task_id)) {
                    return Some(Ok((*origin, files.clone())));
                }
                v.drag_sources.remove(&s.id).map(|(files, ticket)| {
                    if !ticket.valid() {
                        if r.task_id != 0 && v.tasks.len() < 32 {
                            v.tasks.insert(
                                (s.id, r.task_id),
                                (
                                    Origin::Drag,
                                    Arc::new(LocalFiles {
                                        items: Vec::new(),
                                        object: None,
                                        relay: None,
                                    }),
                                ),
                            );
                        } else if r.task_id != 0 {
                            v.drag_sources.insert(s.id, (files, ticket));
                        }
                        bail!("拖放文件提议已失效");
                    }
                    ticket.handed_off();
                    Ok((Origin::Drag, files))
                })
            });
            if explicit.is_none()
                && s.file_allowed()
                && let Some(src) = &source
                && let LocalSource::Relay { offer, files: true } = src.as_ref()
            {
                let offer = offer.clone();
                let weak = Arc::downgrade(s);
                let task_id = r.task_id;
                let started = spawn_relay_work(move || {
                    let result = offer.list().map_err(|e| e.to_string());
                    let _ = post(Command::RelayFilesReady {
                        session: weak,
                        epoch,
                        id,
                        task_id,
                        offer,
                        result,
                    });
                });
                if started {
                    return Ok(());
                }
                return finish_file_desc_list(
                    s,
                    epoch,
                    id,
                    r.task_id,
                    Err(anyhow!("剪贴板中继队列繁忙")),
                );
            }
            let result = (|| -> Result<(Origin, Arc<LocalFiles>)> {
                ensure!(s.file_allowed(), "文件剪贴板已关闭");
                let (origin, files) = match explicit {
                    Some(files) => files?,
                    None => {
                        let src = source.ok_or_else(|| anyhow!("原文件剪贴板已失效"))?;
                        if matches!(*src, LocalSource::Local { .. }) && s.outbound_blocked() {
                            bail!("受保护窗口文件剪贴板已拦截");
                        }
                        (Origin::Clipboard, src.files()?)
                    }
                };
                ensure!(!files.items.is_empty(), "文件列表为空");
                Ok((origin, files))
            })();
            finish_file_desc_list(s, epoch, id, r.task_id, result)
        }
        ClipboardRequestKind::FileContentsRequest(r) => {
            let entry = STATE.with(|v| {
                v.borrow()
                    .as_ref()
                    .and_then(|v| v.tasks.get(&(s.id, r.task_id)).cloned())
            });
            if let Some((_, files)) = &entry
                && let Some(offer) = &files.relay
                && s.file_allowed()
            {
                let item = files.items.get(r.list_index as usize).map(|f| {
                    (f.desc.file_size, f.desc.file_attributes)
                });
                let offer = offer.clone();
                let target = s.clone();
                let started = spawn_relay_work(move || {
                    let result = (|| -> Result<Vec<u8>> {
                        ensure!(target.file_allowed(), "文件剪贴板已关闭");
                        let (file_size, file_attributes) =
                            item.ok_or_else(|| anyhow!("无效的文件索引"))?;
                        ensure!(r.requested_len as usize <= FILE_BLOCK, "文件读取请求过大");
                        if r.flags == 1 {
                            return Ok(file_size.to_le_bytes().to_vec());
                        }
                        ensure!(
                            r.flags == 2 && file_attributes & 0x10 == 0,
                            "无效的文件读取类型"
                        );
                        let n = (r.requested_len as u64)
                            .min(file_size.saturating_sub(r.pos_offset))
                            as usize;
                        let _busy = offer.enter_read()?;
                        offer.session.read_file(
                            offer.epoch,
                            offer.task(),
                            r.list_index,
                            r.pos_offset,
                            n,
                            2,
                            || offer.valid().is_ok(),
                        )
                    })();
                    let (err, data) = match result {
                        Ok(data) => (1, data),
                        Err(error) => {
                            tracing::debug!(%error, "relayed clipboard file read rejected");
                            (2, Vec::new())
                        }
                    };
                    let _ = target.emit(
                        epoch,
                        response(
                            id,
                            ClipboardResponseKind::FileContentsResponse(
                                ClipboardFileContentsResponse {
                                    task_id: r.task_id,
                                    err,
                                    data,
                                    pos_offset: r.pos_offset,
                                    list_index: r.list_index,
                                },
                            ),
                        ),
                    );
                });
                if started {
                    return Ok(());
                }
                return s.emit(
                    epoch,
                    response(
                        id,
                        ClipboardResponseKind::FileContentsResponse(
                            ClipboardFileContentsResponse {
                                task_id: r.task_id,
                                err: 2,
                                data: Vec::new(),
                                pos_offset: r.pos_offset,
                                list_index: r.list_index,
                            },
                        ),
                    ),
                );
            }
            let result = if !s.file_allowed() {
                Err(anyhow!("文件剪贴板已关闭"))
            } else if let Some((origin, files)) = entry {
                if origin == Origin::Clipboard && s.outbound_blocked() {
                    Err(anyhow!("受保护窗口文件剪贴板已拦截"))
                } else {
                    files.read(&r)
                }
            } else {
                Err(anyhow!("文件任务已失效"))
            };
            let (err, data) = match result {
                Ok(data) => (1, data),
                Err(error) => {
                    tracing::debug!(%error, "clipboard file read rejected");
                    (2, Vec::new())
                }
            };
            s.emit(
                epoch,
                response(
                    id,
                    ClipboardResponseKind::FileContentsResponse(ClipboardFileContentsResponse {
                        task_id: r.task_id,
                        err,
                        data,
                        pos_offset: r.pos_offset,
                        list_index: r.list_index,
                    }),
                ),
            )
        }
        ClipboardRequestKind::CancelRequest(r) => {
            let cancelled_drag = STATE.with(|v| {
                v.borrow_mut()
                    .as_mut()
                    .and_then(|v| v.tasks.remove(&(s.id, r.task_id)))
                    .is_some_and(|(origin, _)| origin == Origin::Drag)
            });
            if cancelled_drag {
                s.cancel_auto_save("对端取消了文件发送".into());
            }
            s.emit(
                epoch,
                response(
                    id,
                    ClipboardResponseKind::CancelResponse(ClipboardFileCancelResponse {
                        task_id: r.task_id,
                        err: 1,
                    }),
                ),
            )
        }
        _ => Ok(()),
    }
}
fn parse_descriptors(bytes: &[u8]) -> Result<Vec<ClipboardFileDescriptor>> {
    ensure!(bytes.len() >= 4, "无效文件描述");
    let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    ensure!(
        count <= MAX_FILES && 4 + count * 592 <= bytes.len(),
        "无效文件描述长度"
    );
    let mut out = Vec::with_capacity(count);
    for b in bytes[4..4 + count * 592].chunks_exact(592) {
        let u32at = |i| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let name: Vec<u16> = b[72..592]
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .take_while(|c| *c != 0)
            .collect();
        let name = String::from_utf16(&name)?;
        ensure!(safe_name(&name), "不支持的文件名称");
        out.push(ClipboardFileDescriptor {
            file_name: name,
            file_attributes: u32at(36),
            last_write_time: if u32at(0) & 0x20 != 0 {
                u32at(56) as u64 | ((u32at(60) as u64) << 32)
            } else {
                0
            },
            file_size: u32at(68) as u64 | ((u32at(64) as u64) << 32),
        });
    }
    Ok(out)
}
fn descriptor_bytes(items: &[ClipboardFileDescriptor]) -> Result<Vec<u8>> {
    ensure!(items.len() <= MAX_FILES, "文件数量过多");
    let mut bytes = vec![0; 4 + items.len() * 592];
    bytes[..4].copy_from_slice(&(items.len() as u32).to_le_bytes());
    for (b, f) in bytes[4..].chunks_exact_mut(592).zip(items) {
        ensure!(safe_name(&f.file_name), "不安全的远端文件名称");
        let has_time = f.last_write_time != 0 && f.last_write_time <= i64::MAX as u64;
        let flags = if has_time { 0x4064u32 } else { 0x4044u32 };
        b[..4].copy_from_slice(&flags.to_le_bytes());
        b[36..40].copy_from_slice(&f.file_attributes.to_le_bytes());
        if has_time {
            b[56..64].copy_from_slice(&f.last_write_time.to_le_bytes());
        }
        b[64..68].copy_from_slice(&((f.file_size >> 32) as u32).to_le_bytes());
        b[68..72].copy_from_slice(&(f.file_size as u32).to_le_bytes());
        for (out, c) in b[72..]
            .chunks_exact_mut(2)
            .zip(f.file_name.replace('/', "\\").encode_utf16())
        {
            out.copy_from_slice(&c.to_le_bytes());
        }
    }
    Ok(bytes)
}
type InFlightSlot = (
    std::thread::ThreadId,
    Arc<(Mutex<Option<Result<Vec<u8>, String>>>, Condvar)>,
);

pub(super) struct RemoteOffer {
    file_operation: bool,
    failure: Mutex<Option<String>>,
    pub(super) session: Arc<Inner>,
    pub(super) epoch: u64,
    alive: AtomicBool,
    formats: Vec<Format>,
    task: AtomicU32,
    descriptors: Mutex<Option<Vec<ClipboardFileDescriptor>>>,
    reading: Mutex<()>,
    read_owner: Mutex<Option<std::thread::ThreadId>>,
    cached: Mutex<HashMap<u32, Vec<u8>>>,
    in_flight: Mutex<HashMap<u32, InFlightSlot>>,
    dragging: AtomicBool,
    objects: AtomicU32,
    streams: AtomicU32,
    had_object: AtomicBool,
    async_started: AtomicBool,
    async_done: AtomicBool,
    async_result: AtomicI32,
    bytes_read: AtomicU64,
}
#[derive(Clone)]
pub(crate) struct FileOffer(pub(super) Arc<RemoteOffer>);
pub(crate) struct FileOfferStatus {
    pub bytes_read: u64,
    pub completed: Option<Result<(), String>>,
}
impl FileOffer {
    pub fn prepare(&self) -> Result<FileSummary> {
        file_summary(self.0.list()?.iter())
    }
    pub fn object(&self) -> Result<IDataObject> {
        self.0.valid()?;
        Ok(data_object(self.0.clone()))
    }
    pub fn dragging(&self, value: bool) {
        self.0.dragging.store(value, Ordering::Release);
    }
    pub fn cancel(&self) {
        self.0.cancel();
        self.0.session.cancel_pending();
    }
    pub(super) fn valid(&self) -> bool {
        self.0.valid().is_ok()
    }
    pub(super) fn manifest(&self) -> Result<Vec<ClipboardFileDescriptor>> {
        self.0.list()
    }
    pub(super) fn read(&self, index: usize, offset: u64, length: usize) -> Result<Vec<u8>> {
        self.0.valid()?;
        let _busy = self.0.enter_read()?;
        self.0.session.read_file(
            self.0.epoch,
            self.0.task(),
            index.try_into()?,
            offset,
            length,
            2,
            || self.0.valid().is_ok(),
        )
    }
    pub fn status(&self) -> FileOfferStatus {
        let error = if self.0.file_operation {
            lock(&self.0.failure).clone()
        } else {
            lock(&self.0.session.error).clone()
        };
        let completed = if let Some(error) = error {
            Some(Err(error))
        } else if self.0.async_done.load(Ordering::Acquire) {
            let result = HRESULT(self.0.async_result.load(Ordering::Acquire));
            Some(result.ok().map_err(|e| e.to_string()))
        } else if !self.0.async_started.load(Ordering::Acquire)
            && self.0.had_object.load(Ordering::Acquire)
            && self.0.objects.load(Ordering::Acquire) == 0
            && self.0.streams.load(Ordering::Acquire) == 0
        {
            Some(Ok(()))
        } else {
            None
        };
        FileOfferStatus {
            bytes_read: self.0.bytes_read.load(Ordering::Acquire),
            completed,
        }
    }
}
fn data_object(offer: Arc<RemoteOffer>) -> IDataObject {
    offer.objects.fetch_add(1, Ordering::AcqRel);
    offer.had_object.store(true, Ordering::Release);
    RemoteData {
        offer,
        async_mode: AtomicBool::new(true),
        in_operation: AtomicBool::new(false),
        shell: Mutex::new(HashMap::new()),
    }
    .into()
}
impl RemoteOffer {
    fn cancel(&self) {
        self.alive.store(false, Ordering::Release);
        for (_, (_, slot)) in lock(&self.in_flight).drain() {
            let mut val = lock(&slot.0);
            if val.is_none() {
                *val = Some(Err("剪贴板来源已失效".into()));
            }
            slot.1.notify_all();
        }
        let task = self.task.swap(0, Ordering::AcqRel);
        if task != 0 {
            let _ = self.session.enqueue(Outbound::Cleanup(request(
                self.session.next(),
                ClipboardRequestKind::CancelRequest(ClipboardFileCancelRequest { task_id: task }),
            )));
        }
    }
    fn valid(&self) -> Result<()> {
        ensure!(
            self.alive.load(Ordering::Acquire) && self.session.valid(self.epoch),
            "剪贴板来源已失效"
        );
        Ok(())
    }
    fn task(&self) -> u32 {
        let existing = self.task.load(Ordering::Acquire);
        if existing != 0 {
            return existing;
        }
        let task = self.session.next() as u32;
        let _ = self
            .task
            .compare_exchange(0, task, Ordering::AcqRel, Ordering::Acquire);
        self.task.load(Ordering::Acquire)
    }
    fn fetch_local(&self, local_id: u32) -> Result<Vec<u8>> {
        self.valid()?;
        if let Some(v) = lock(&self.cached).get(&local_id).cloned() {
            record_inbound_echo(local_id, &v);
            return Ok(v);
        }
        let current_thread = std::thread::current().id();
        let existing = {
            let mut map = lock(&self.in_flight);
            if let Some((owner, slot)) = map.get(&local_id) {
                if *owner == current_thread {
                    bail!("剪贴板格式正在当前线程读取中");
                }
                Some(slot.clone())
            } else {
                let slot = Arc::new((Mutex::new(None), Condvar::new()));
                map.insert(local_id, (current_thread, slot));
                None
            }
        };
        if let Some(slot) = existing {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(result) = lock(&slot.0).clone() {
                    return result.map_err(anyhow::Error::msg);
                }
                self.valid()?;
                ensure!(Instant::now() < deadline, "等待远端剪贴板内容超时");
                pump();
                let guard = lock(&slot.0);
                if guard.is_none() {
                    drop(slot.1.wait_timeout(guard, Duration::from_millis(5)));
                }
            }
        }
        struct InFlightGuard<'a> {
            offer: &'a RemoteOffer,
            local_id: u32,
            completed: bool,
        }
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                if !self.completed
                    && let Some((_, slot)) = lock(&self.offer.in_flight).remove(&self.local_id)
                {
                    let mut val = lock(&slot.0);
                    if val.is_none() {
                        *val = Some(Err("剪贴板获取中断".into()));
                    }
                    slot.1.notify_all();
                }
            }
        }
        let mut guard = InFlightGuard {
            offer: self,
            local_id,
            completed: false,
        };
        let result = (|| -> Result<Vec<u8>> {
            let f = self
                .formats
                .iter()
                .find(|f| f.local == local_id)
                .ok_or_else(|| anyhow!("远端未提供该剪贴板格式"))?;
            let data = self
                .session
                .data(self.epoch, &f.wire)
                .and_then(|d| {
                    formats::convert(d, f, self.session.platform.load(Ordering::Acquire), false)
                })?;
            self.valid()?;
            {
                let mut cache = lock(&self.cached);
                if cache.values().map(Vec::len).sum::<usize>() + data.len() <= MAX_DATA {
                    cache.insert(local_id, data.clone());
                }
            }
            record_inbound_echo(local_id, &data);
            Ok(data)
        })();
        guard.completed = true;
        if let Some((_, slot)) = lock(&self.in_flight).remove(&local_id) {
            *lock(&slot.0) = Some(result.as_ref().cloned().map_err(|e| e.to_string()));
            slot.1.notify_all();
        }
        result
    }
    fn list(&self) -> Result<Vec<ClipboardFileDescriptor>> {
        self.valid()?;
        let existing = lock(&self.descriptors).clone();
        if let Some(v) = existing {
            return Ok(v);
        }
        let _busy = self.enter_read()?;
        let list = self.session.descriptors(self.epoch, self.task())?;
        self.valid()?;
        *lock(&self.descriptors) = Some(list.clone());
        Ok(list)
    }
    fn enter_read(&self) -> Result<RemoteReadGuard<'_>> {
        // Reject only same-thread STA re-entry (e.g. when a COM consumer
        // re-enters GetData/Read while Inner::wait pumps messages). Concurrent
        // Explorer/shell async worker threads must serialize rather than fail.
        let current = std::thread::current().id();
        if *lock(&self.read_owner) == Some(current) {
            bail!("文件剪贴板正在当前线程读取中，请稍候重试");
        }
        let guard = lock(&self.reading);
        *lock(&self.read_owner) = Some(current);
        let read_guard = RemoteReadGuard {
            _guard: guard,
            owner: &self.read_owner,
        };
        self.valid()?;
        Ok(read_guard)
    }
}
struct RemoteReadGuard<'a> {
    _guard: std::sync::MutexGuard<'a, ()>,
    owner: &'a Mutex<Option<std::thread::ThreadId>>,
}
impl Drop for RemoteReadGuard<'_> {
    fn drop(&mut self) {
        *lock(self.owner) = None;
    }
}
impl Drop for RemoteOffer {
    fn drop(&mut self) {
        self.cancel();
    }
}
fn com_error(e: anyhow::Error) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, e.to_string())
}
enum ShellMedium {
    Memory(Vec<u8>),
    Stream(windows::core::AgileReference<IStream>, usize),
}
impl ShellMedium {
    fn kind(&self) -> TYMED {
        match self {
            Self::Memory(_) => TYMED_HGLOBAL,
            Self::Stream(_, _) => TYMED_ISTREAM,
        }
    }
    fn size(&self) -> usize {
        match self {
            Self::Memory(v) => v.len(),
            Self::Stream(_, n) => *n,
        }
    }
}
#[implement(IDataObject, IDataObjectAsyncCapability)]
struct RemoteData {
    offer: Arc<RemoteOffer>,
    async_mode: AtomicBool,
    in_operation: AtomicBool,
    shell: Mutex<HashMap<u32, Arc<ShellMedium>>>,
}
impl Drop for RemoteData {
    fn drop(&mut self) {
        self.offer.objects.fetch_sub(1, Ordering::AcqRel);
    }
}
impl IDataObjectAsyncCapability_Impl for RemoteData_Impl {
    fn SetAsyncMode(&self, value: BOOL) -> windows::core::Result<()> {
        self.async_mode.store(value.as_bool(), Ordering::Release);
        Ok(())
    }
    fn GetAsyncMode(&self) -> windows::core::Result<BOOL> {
        Ok(self.async_mode.load(Ordering::Acquire).into())
    }
    fn StartOperation(&self, _: Ref<IBindCtx>) -> windows::core::Result<()> {
        self.offer.valid().map_err(com_error)?;
        self.in_operation.store(true, Ordering::Release);
        self.offer.async_started.store(true, Ordering::Release);
        Ok(())
    }
    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok(self.in_operation.load(Ordering::Acquire).into())
    }
    fn EndOperation(&self, result: HRESULT, _: Ref<IBindCtx>, _: u32) -> windows::core::Result<()> {
        self.in_operation.store(false, Ordering::Release);
        self.offer.async_result.store(result.0, Ordering::Release);
        self.offer.async_done.store(true, Ordering::Release);
        if result.is_err() {
            self.offer.session.cancel_pending();
            let task = self.offer.task.swap(0, Ordering::AcqRel);
            *lock(&self.offer.descriptors) = None;
            if task != 0 {
                let _ = self.offer.session.enqueue(Outbound::Cleanup(request(
                    self.offer.session.next(),
                    ClipboardRequestKind::CancelRequest(ClipboardFileCancelRequest {
                        task_id: task,
                    }),
                )));
            }
        }
        Ok(())
    }
}
impl IDataObject_Impl for RemoteData_Impl {
    fn GetData(&self, p: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        let _render = RenderGuard::new();
        self.QueryGetData(p).ok()?;
        let f = unsafe { &*p };
        self.offer.valid().map_err(com_error)?;
        let id = f.cfFormat as u32;
        let private = lock(&self.shell).get(&id).cloned();
        if let Some(private) = private {
            return match private.as_ref() {
                ShellMedium::Memory(bytes) => memory_medium(&bytes),
                ShellMedium::Stream(reference, _) => {
                    // Resolve in the caller's apartment and give every consumer
                    // its own cursor. Never hold our mutex across COM calls.
                    let stream = unsafe { reference.resolve()?.Clone()? };
                    unsafe {
                        stream.Seek(0, STREAM_SEEK_SET, None)?;
                    }
                    Ok(STGMEDIUM {
                        tymed: TYMED_ISTREAM.0 as u32,
                        u: STGMEDIUM_0 {
                            pstm: ManuallyDrop::new(Some(stream)),
                        },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                }
            };
        }
        if id == formats::register(REMOTE_MARKER) {
            return memory_medium(&[1]);
        }
        if id == formats::register(OFFICIAL_INBOUND_MARKER) {
            return memory_medium(OFFICIAL_INBOUND_PAYLOAD);
        }
        if self.offer.file_operation {
            if id == formats::register("InShellDragLoop") {
                return memory_medium(
                    &u32::from(self.offer.dragging.load(Ordering::Acquire)).to_le_bytes(),
                );
            }
            if id == formats::register("Preferred DropEffect") {
                return memory_medium(&1u32.to_le_bytes());
            }
        }
        if id == formats::register("FileContents") {
            let list = self.offer.list().map_err(com_error)?;
            let d = list
                .get(f.lindex as usize)
                .ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
            self.offer.streams.fetch_add(1, Ordering::AcqRel);
            let stream: IStream = RemoteStream {
                offer: self.offer.clone(),
                index: f.lindex as u32,
                size: d.file_size,
                position: Mutex::new(0),
                cache: Mutex::new(None),
            }
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        let mut data = if id == formats::register("FileGroupDescriptorW") {
            descriptor_bytes(&self.offer.list().map_err(com_error)?).map_err(com_error)?
        } else {
            if !self.offer.formats.iter().any(|f| f.local == id) {
                return Err(DV_E_FORMATETC.into());
            }
            match self.offer.fetch_local(id) {
                Ok(v) => v,
                Err(error) => {
                    tracing::debug!(format_id = id, %error, "remote clipboard GetData failed");
                    return Err(com_error(error));
                }
            }
        };
        if id == 13 {
            if data.len() % 2 == 1 {
                data.push(0);
            }
            if !data.ends_with(&[0, 0]) {
                data.extend_from_slice(&[0, 0]);
            }
        } else if matches!(id, 1 | 7) && !data.ends_with(&[0]) {
            data.push(0);
        }
        if matches!(id, 14 | 0x8e) {
            let metafile = unsafe { SetEnhMetaFileBits(&data) };
            if metafile.is_invalid() {
                return Err(windows::core::Error::from_thread());
            }
            return Ok(STGMEDIUM {
                tymed: TYMED_ENHMF.0 as u32,
                u: STGMEDIUM_0 {
                    hEnhMetaFile: metafile,
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        memory_medium(&data)
    }
    fn QueryGetData(&self, p: *const FORMATETC) -> HRESULT {
        if p.is_null() {
            return E_POINTER;
        }
        let f = unsafe { &*p };
        if self.offer.valid().is_err() {
            return E_FAIL;
        }
        if f.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_DVASPECT;
        }
        let id = f.cfFormat as u32;
        let private = self.offer.file_operation
            && (id == formats::register("InShellDragLoop")
                || id == formats::register("Preferred DropEffect")
                || lock(&self.shell).contains_key(&id));
        if id != formats::register(REMOTE_MARKER)
            && id != formats::register(OFFICIAL_INBOUND_MARKER)
            && !self.offer.formats.iter().any(|v| v.local == id)
            && !private
        {
            return DV_E_FORMATETC;
        }
        let private_kind = lock(&self.shell).get(&id).map(|v| v.kind());
        let kind = if let Some(kind) = private_kind {
            kind
        } else if id == formats::register("FileContents") {
            if f.lindex < 0 {
                return DV_E_LINDEX;
            }
            TYMED_ISTREAM
        } else if matches!(id, 14 | 0x8e) {
            TYMED_ENHMF
        } else {
            TYMED_HGLOBAL
        };
        if f.tymed & kind.0 as u32 == 0 {
            return DV_E_TYMED;
        }
        S_OK
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            unsafe {
                (*out).ptd = std::ptr::null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }
    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> windows::core::Result<()> {
        if !self.offer.file_operation {
            return Err(E_NOTIMPL.into());
        }
        if format.is_null() || medium.is_null() {
            return Err(E_POINTER.into());
        }
        let (format, medium) = unsafe { (&*format, &*medium) };

        // Shell's drag-image helper uses registered private formats through
        // SetData/GetData. Never let them replace the read-only file provider.
        if format.cfFormat < 0xc000
            || format.dwAspect != DVASPECT_CONTENT.0
            || format.lindex != -1
            || !format.ptd.is_null()
            || format.cfFormat as u32 == formats::register(REMOTE_MARKER)
            || format.cfFormat as u32 == formats::register(OFFICIAL_INBOUND_MARKER)
            || self
                .offer
                .formats
                .iter()
                .any(|f| f.local == format.cfFormat as u32)
        {
            return Err(E_NOTIMPL.into());
        }
        if format.tymed & medium.tymed == 0 {
            return Err(DV_E_TYMED.into());
        }
        let data = if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let size = unsafe { GlobalSize(medium.u.hGlobal) };
            if !(1..=1024 * 1024).contains(&size) {
                return Err(E_INVALIDARG.into());
            }
            ShellMedium::Memory(global_bytes(unsafe { medium.u.hGlobal }).map_err(com_error)?)
        } else if medium.tymed == TYMED_ISTREAM.0 as u32 {
            // The Shell helper supplies an owning IStream. Keep an agile COM
            // reference, not an apartment-bound pointer in our thread-safe object.
            if medium.pUnkForRelease.is_some() {
                return Err(E_NOTIMPL.into());
            }
            let stream = unsafe { medium.u.pstm.as_ref() }
                .ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let mut stat = STATSTG::default();
            unsafe {
                stream.Stat(&mut stat, STATFLAG_NONAME)?;
            }
            if stat.cbSize > 1024 * 1024 {
                return Err(E_INVALIDARG.into());
            }
            ShellMedium::Stream(
                windows::core::AgileReference::new(stream)?,
                stat.cbSize as usize,
            )
        } else {
            return Err(DV_E_TYMED.into());
        };
        let retired = {
            let mut cache = lock(&self.shell);
            let old = cache.get(&(format.cfFormat as u32)).map_or(0, |v| v.size());
            if (!cache.contains_key(&(format.cfFormat as u32)) && cache.len() >= 32)
                || cache.values().map(|v| v.size()).sum::<usize>() - old + data.size()
                    > 4 * 1024 * 1024
            {
                return Err(E_OUTOFMEMORY.into());
            }
            cache.insert(format.cfFormat as u32, Arc::new(data))
        };
        drop(retired); // COM references may release outside our application mutex.
        if release.as_bool() {
            unsafe {
                let mut owned = std::ptr::read(medium);
                ReleaseStgMedium(&mut owned);
            }
        }
        Ok(())
    }
    fn EnumFormatEtc(&self, dir: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dir != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let mut formats: Vec<_> = self
            .offer
            .formats
            .iter()
            .map(|f| {
                format_etc(
                    f.local,
                    -1,
                    if f.local == formats::register("FileContents") {
                        TYMED_ISTREAM.0
                    } else if matches!(f.local, 14 | 0x8e) {
                        TYMED_ENHMF.0
                    } else {
                        TYMED_HGLOBAL.0
                    } as u32,
                )
            })
            .collect();
        formats.push(format_etc(
            formats::register(REMOTE_MARKER),
            -1,
            TYMED_HGLOBAL.0 as u32,
        ));
        formats.push(format_etc(
            formats::register(OFFICIAL_INBOUND_MARKER),
            -1,
            TYMED_HGLOBAL.0 as u32,
        ));
        if self.offer.file_operation {
            for name in ["InShellDragLoop", "Preferred DropEffect"] {
                formats.push(format_etc(
                    formats::register(name),
                    -1,
                    TYMED_HGLOBAL.0 as u32,
                ));
            }
            for (id, medium) in lock(&self.shell).iter() {
                if !formats.iter().any(|f| f.cfFormat as u32 == *id) {
                    formats.push(format_etc(*id, -1, medium.kind().0 as u32));
                }
            }
        }
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }
    fn DAdvise(
        &self,
        _: *const FORMATETC,
        _: u32,
        _: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}
#[implement(IStream)]
struct RemoteStream {
    offer: Arc<RemoteOffer>,
    index: u32,
    size: u64,
    position: Mutex<u64>,
    cache: Mutex<Option<ReadCache>>,
}
static READ_CACHE_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct ReadCache {
    offset: u64,
    bytes: Vec<u8>,
}
impl ReadCache {
    fn reserve(offset: u64) -> Option<Self> {
        READ_CACHE_BYTES
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(FILE_BLOCK).filter(|n| *n <= 16 * 1024 * 1024)
            })
            .ok()?;
        Some(Self {
            offset,
            bytes: Vec::new(),
        })
    }
    fn contains(&self, offset: u64) -> bool {
        offset >= self.offset && offset - self.offset < self.bytes.len() as u64
    }
}
impl Drop for ReadCache {
    fn drop(&mut self) {
        READ_CACHE_BYTES.fetch_sub(FILE_BLOCK, Ordering::AcqRel);
    }
}
impl Drop for RemoteStream {
    fn drop(&mut self) {
        self.offer.streams.fetch_sub(1, Ordering::AcqRel);
    }
}
impl ISequentialStream_Impl for RemoteStream_Impl {
    fn Read(&self, p: *mut std::ffi::c_void, length: u32, read: *mut u32) -> HRESULT {
        let _render = RenderGuard::new();
        if !read.is_null() {
            unsafe {
                *read = 0;
            }
        }
        if p.is_null() && length != 0 {
            return E_POINTER;
        }
        let result = (|| -> Result<u32> {
            self.offer.valid()?;
            // Serialize before taking the cursor: another Read may have moved
            // it while this caller waited for the task's current RPC to finish.
            let _busy = self.offer.enter_read()?;
            let pos = *lock(&self.position);
            if pos >= self.size || length == 0 {
                return Ok(0);
            }
            // GetData(FileContents) already established this stream's descriptor.
            // Do not clone the entire directory manifest for every small read.
            let wanted = (length as u64).min(self.size - pos);
            // Shell commonly asks for small reads. Reuse one ordinary protocol
            // block locally, preserving task-only response correlation.
            let mut cache = lock(&self.cache).take();
            let mut done = 0u64;
            while done < wanted {
                let mut uncached = Vec::new();
                let offset = pos + done;
                if !cache.as_ref().is_some_and(|c| c.contains(offset)) {
                    drop(cache.take());
                    cache = ReadCache::reserve(offset);
                    let length = (if cache.is_some() {
                        FILE_BLOCK as u64
                    } else {
                        wanted - done
                    })
                    .min(FILE_BLOCK as u64)
                    .min(self.size - offset) as usize;
                    let data = self.offer.session.read_file(
                        self.offer.epoch,
                        self.offer.task(),
                        self.index,
                        offset,
                        length,
                        2,
                        || self.offer.valid().is_ok(),
                    )?;
                    self.offer.valid()?;
                    if data.is_empty() {
                        break;
                    }
                    if let Some(c) = cache.as_mut() {
                        c.bytes = data;
                    } else {
                        uncached = data;
                    }
                }
                let data = if let Some(cached) = cache.as_ref() {
                    let start = (offset - cached.offset) as usize;
                    &cached.bytes
                        [start..start + ((wanted - done) as usize).min(cached.bytes.len() - start)]
                } else {
                    &uncached[..]
                };
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        p.cast::<u8>().add(done as usize),
                        data.len(),
                    );
                }
                done += data.len() as u64;
                self.offer
                    .bytes_read
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                *lock(&self.position) = pos + done;
                if !read.is_null() {
                    unsafe {
                        *read = done as u32;
                    }
                }
            }
            *lock(&self.cache) = cache;
            Ok(done as u32)
        })();
        match result {
            Ok(done) => {
                if !read.is_null() {
                    unsafe {
                        *read = done;
                    }
                }
                if done == length { S_OK } else { S_FALSE }
            }
            Err(e) => {
                *lock(&self.offer.failure) = Some(e.to_string());
                self.offer.session.fail(e.to_string());
                E_FAIL
            }
        }
    }
    fn Write(&self, _: *const std::ffi::c_void, _: u32, w: *mut u32) -> HRESULT {
        if !w.is_null() {
            unsafe {
                *w = 0;
            }
        }
        STG_E_ACCESSDENIED
    }
}
impl IStream_Impl for RemoteStream_Impl {
    fn Seek(&self, delta: i64, origin: STREAM_SEEK, out: *mut u64) -> windows::core::Result<()> {
        let mut pos = lock(&self.position);
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => *pos,
            STREAM_SEEK_END => self.size,
            _ => return Err(E_INVALIDARG.into()),
        };
        let new = base
            .checked_add_signed(delta)
            .ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
        *pos = new;
        // Keep an adjacent seek inside the cached block, but do not retain an
        // unrelated block when a consumer jumps to another part of the file.
        let mut cache = lock(&self.cache);
        if !cache.as_ref().is_some_and(|c| c.contains(new)) {
            *cache = None;
        }
        if !out.is_null() {
            unsafe {
                *out = new;
            }
        }
        Ok(())
    }
    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn CopyTo(
        &self,
        target: Ref<IStream>,
        count: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> windows::core::Result<()> {
        let target = target.ok()?;
        let mut total = 0;
        let mut bytes = vec![0; FILE_BLOCK];
        while total < count {
            let n = (count - total).min(FILE_BLOCK as u64) as u32;
            let mut got = 0;
            self.Read(bytes.as_mut_ptr().cast(), n, &mut got).ok()?;
            if got == 0 {
                break;
            }
            let mut sent = 0;
            unsafe {
                target
                    .Write(bytes.as_ptr().cast(), got, Some(&mut sent))
                    .ok()?;
            }
            if sent != got {
                return Err(STG_E_WRITEFAULT.into());
            }
            total += got as u64;
        }
        if !read.is_null() {
            unsafe {
                *read = total;
            }
        }
        if !written.is_null() {
            unsafe {
                *written = total;
            }
        }
        Ok(())
    }
    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }
    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn Stat(&self, p: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *p = STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.size,
                grfMode: STGM_READ,
                ..Default::default()
            };
        }
        Ok(())
    }
    fn Clone(&self) -> windows::core::Result<IStream> {
        self.offer.streams.fetch_add(1, Ordering::AcqRel);
        Ok(RemoteStream {
            offer: self.offer.clone(),
            index: self.index,
            size: self.size,
            position: Mutex::new(*lock(&self.position)),
            cache: Mutex::new(None),
        }
        .into())
    }
}
