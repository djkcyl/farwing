//! Serialize clipboard replacement on the OLE window. Keep the newest pending
//! offer only, and leave subsequent local copies untouched.
use super::*;
use std::sync::mpsc::{self as std_mpsc, TryRecvError};

pub(super) const ECHO_WINDOW: Duration = Duration::from_secs(4);
pub(super) const LOCAL_CHANGE: usize = 1;
pub(super) const RETRY_OFFER: usize = 2;
pub(super) const DEBOUNCE_MS: u32 = 40;
const RETRIES: &[u64] = &[10, 15, 20, 25, 35, 45, 60, 80, 100];

pub(super) fn sta_hwnd() -> Option<HWND> {
    WORKER
        .get()
        .and_then(|w| w.as_ref().ok())
        .map(|w| HWND(w.hwnd as _))
}

pub(super) fn arm_timer(hwnd: HWND, id: usize, delay: u32) {
    unsafe {
        SetTimer(Some(hwnd), id, delay, None);
    }
}

pub(super) fn disarm_timer(hwnd: HWND, id: usize) {
    let _ = unsafe { KillTimer(Some(hwnd), id) };
}

fn transient(code: HRESULT) -> bool {
    // Clipboard open/empty/set failures, RPC call rejected or retry later.
    matches!(
        code.0 as u32,
        0x8004_01D0..=0x8004_01D2 | 0x8001_0001 | 0x8001_010A
    )
}

pub(in crate::features::clipboard) fn clipboard_retry<T>(
    mut action: impl FnMut() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    for &delay in RETRIES {
        match action() {
            Err(error) if transient(error.code()) => {
                std::thread::sleep(Duration::from_millis(delay))
            }
            result => return result,
        }
    }
    action()
}

pub(super) struct Pending {
    pub offer: Arc<RemoteOffer>,
    sequence: u32,
    pulled: bool,
    retries: u8,
    comparison: Option<std_mpsc::Receiver<Result<bool>>>,
}

pub(super) fn cancel_pending_offer() {
    if let Some(hwnd) = sta_hwnd() {
        disarm_timer(hwnd, RETRY_OFFER);
    }
    STATE.with(|v| v.borrow_mut().as_mut().and_then(|v| v.pending.take()));
}

pub(super) fn retry_offer() {
    let pending = STATE.with(|v| v.borrow_mut().as_mut().and_then(|v| v.pending.take()));
    if let Some(pending) = pending {
        let session = pending.offer.session.clone();
        if let Err(error) = pending.install() {
            session.fail(error.to_string());
        }
    }
}

impl Pending {
    pub fn start(offer: Arc<RemoteOffer>, pulled: bool, files: bool) -> Result<()> {
        let sequence = unsafe { GetClipboardSequenceNumber() };
        let comparison = if files && !pulled {
            compare_screenshot(&offer, sequence)
        } else {
            None
        };
        Self {
            offer,
            sequence,
            pulled,
            retries: 0,
            comparison,
        }
        .install()
    }

    fn defer(self, ms: u32) -> Result<()> {
        let hwnd = sta_hwnd().ok_or_else(|| anyhow!("{}", t().features.clipboard_window_closed))?;
        STATE.with(|v| v.borrow_mut().as_mut().unwrap().pending = Some(self));
        arm_timer(hwnd, RETRY_OFFER, ms);
        Ok(())
    }

    fn install(mut self) -> Result<()> {
        let offer = &self.offer;
        if !self.current(unsafe { GetClipboardSequenceNumber() }) {
            return Ok(());
        }
        if let Some(check) = &self.comparison {
            match check.try_recv() {
                Err(TryRecvError::Empty) => return self.defer(20),
                Ok(Ok(true)) => {
                    tracing::debug!(
                        "kept the original screenshot instead of its returned file offer"
                    );
                    return Ok(());
                }
                Ok(Ok(false)) => self.comparison = None,
                Ok(Err(error)) => return Err(error),
                Err(TryRecvError::Disconnected) => {
                    bail!("{}", t().features.clipboard_source_expired)
                }
            }
        }
        let object = data_object(offer.clone());
        let result = {
            let _writing = Writing::new();
            unsafe { OleSetClipboard(&object) }
        };
        match result {
            Ok(()) => {
                retire_owner(false);
                offer.session.clear_error();
                STATE.with(|v| {
                    let mut slot = v.borrow_mut();
                    let state = slot.as_mut().unwrap();
                    state.owner = Some((object, offer.clone()));
                    state.sequence = unsafe { GetClipboardSequenceNumber() };
                    state.mixed = None;
                });
                if !self.pulled {
                    relay_to_peers(offer);
                }
                Ok(())
            }
            Err(error) if transient(error.code()) && self.retries < 3 => {
                self.retries += 1;
                self.defer(200)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn current(&self, sequence: u32) -> bool {
        self.sequence == sequence
            && self.offer.valid().is_ok()
            && (self.pulled || self.offer.session.auto())
    }
}

/// Rewriting a mixed screenshot as a virtual file loses CF_DIB and breaks
/// image paste. Only compare the original single file, never enumerate folders
/// or fetch file contents for this decision.
fn compare_screenshot(
    offer: &Arc<RemoteOffer>,
    sequence: u32,
) -> Option<std_mpsc::Receiver<Result<bool>>> {
    let local = STATE.with(|slot| {
        let state = slot.borrow();
        let state = state.as_ref()?;
        let (seq, at) = state.mixed?;
        if seq != sequence || at.elapsed() > ECHO_WINDOW {
            return None;
        }
        let (source, formats, _) = state.published.get(&offer.session.id())?;
        if !formats
            .iter()
            .any(|f| formats::image(f.local, &f.wire.name))
        {
            return None;
        }
        Some(source.clone())
    })?;
    let drop = get_medium(local.object.as_ref()?, 15, -1, TYMED_HGLOBAL.0 as u32).ok()?;
    let handle = HDROP(unsafe { drop.0.u.hGlobal.0 });
    if unsafe { DragQueryFileW(handle, u32::MAX, None) } != 1 {
        return None;
    }
    let path = dropped_path(handle, 0).ok()?;
    let (send, recv) = std_mpsc::channel();
    let remote = offer.clone();
    std::thread::Builder::new()
        .name("clipboard-screenshot".into())
        .spawn(move || {
            let echoed = remote.list().map(|items| {
                let ([item], Some(name)) = (items.as_slice(), path.file_name()) else {
                    return false;
                };
                item.attributes & 0x10 == 0
                    && item.path == name.to_string_lossy()
                    && std::fs::symlink_metadata(&path).is_ok_and(|meta| {
                        meta.is_file()
                            && item.size == meta.file_size()
                            && item.mtime == meta.last_write_time()
                    })
            });
            let _ = send.send(echoed);
        })
        .ok()?;
    Some(recv)
}

fn relay_to_peers(offer: &Arc<RemoteOffer>) {
    for peer in sessions()
        .into_iter()
        .filter(|p| p.id() != offer.session.id() && p.auto() && !p.files_only())
    {
        let formats = offer.formats.iter().map(|f| f.wire.clone()).collect();
        match Relay::publish(&offer.session, offer.epoch, offer.clone(), formats, &peer) {
            Ok(Some(relay)) => {
                STATE.with(|slot| {
                    let mut slot = slot.borrow_mut();
                    let state = slot.as_mut().unwrap();
                    state.published.remove(&peer.id());
                    state.relays.insert(peer.id(), relay);
                });
                peer.clear_error();
            }
            Ok(None) => {}
            Err(error) => peer.fail(error.to_string()),
        }
    }
}
