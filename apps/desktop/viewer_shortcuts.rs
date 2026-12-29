//! Desktop shortcut profile, notification and settings watcher.
use super::{Action, bound, shortcuts};
use crate::i18n::t;
use anyhow::{Context, Result};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::time::Duration;

pub(super) fn path() -> Result<std::path::PathBuf> {
    let base = crate::product::local_data_dir().context(t().viewer.no_local_settings_dir)?;
    Ok(base.join(shortcuts::FILE_NAME))
}

pub(crate) fn fullscreen_hint() -> String {
    let text = &t().viewer;
    let mut hint = String::from(text.fullscreen_entered);
    if let Some(key) = bound(Action::Fullscreen) {
        hint.push('\n');
        hint.push_str(&(text.fullscreen_exit_key)(&key));
    }
    if let Some(key) = bound(Action::ReleaseMouse) {
        hint.push('\n');
        hint.push_str(&(text.release_control_key)(&key));
    }
    hint
}

pub(crate) struct Watcher {
    _owner: Arc<Owner>,
}
struct Owner {
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Watcher {
    pub fn new() -> Result<Self> {
        static LIVE: OnceLock<Mutex<Weak<Owner>>> = OnceLock::new();
        let mut live = LIVE
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(owner) = live.upgrade() {
            return Ok(Self { _owner: owner });
        }
        // First load happens during window construction, before input is enabled.
        super::RUNTIME.refresh(path);
        let (stop, stopped) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("shortcut-settings".into())
            .spawn(move || {
                while matches!(
                    stopped.recv_timeout(Duration::from_millis(500)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    super::RUNTIME.refresh(path);
                }
            })
            .context(crate::i18n::t().viewer.shortcut_reader_failed)?;
        let owner = Arc::new(Owner {
            stop,
            thread: Some(thread),
        });
        *live = Arc::downgrade(&owner);
        Ok(Self { _owner: owner })
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
