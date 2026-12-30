//! Viewer external video/audio sharing outputs: Spout2, NDI, and Virtual Camera.

pub(crate) mod ndi;
pub(crate) mod pipeline;
pub(crate) mod spout;
pub(crate) mod vcam;
pub(crate) mod vcam_install;

use crate::media::audio::{AudioPlayback, tap::AudioTapReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutputConfig {
    pub spout_enabled: bool,
    pub spout_name: String,
    pub ndi_enabled: bool,
    pub ndi_name: String,
    pub ndi_audio: bool,
    pub vcam_enabled: bool,
    pub include_effects: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            spout_enabled: false,
            spout_name: "OpenUUYC".to_owned(),
            ndi_enabled: false,
            ndi_name: "OpenUUYC".to_owned(),
            ndi_audio: true,
            vcam_enabled: false,
            include_effects: false,
        }
    }
}

impl OutputConfig {
    pub fn any_active(&self) -> bool {
        self.spout_enabled || self.ndi_enabled || self.vcam_enabled
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct OutputStatusSnapshot {
    pub spout_active: bool,
    pub spout_error: Option<String>,
    pub ndi_active: bool,
    pub ndi_connections: i32,
    pub ndi_error: Option<String>,
    pub vcam_active: bool,
    pub vcam_backend: Option<vcam_install::VcamBackend>,
    pub vcam_error: Option<String>,
}

struct OutputShared {
    owner_id: u64,
    any_active: AtomicBool,
    revision: AtomicU64,
    config: Mutex<OutputConfig>,
    status: Mutex<OutputStatusSnapshot>,
    audio: Mutex<Option<AudioPlayback>>,
    wake: Mutex<Option<std::thread::Thread>>,
}

#[derive(Clone)]
pub(crate) struct OutputController {
    shared: Arc<OutputShared>,
}

impl OutputController {
    pub fn new(default_name: String, audio: Option<AudioPlayback>) -> Self {
        let stripped = default_name
            .trim()
            .trim_start_matches(crate::VIEWER_TITLE_PREFIX)
            .trim();
        let clean = if stripped.is_empty() {
            "OpenUUYC".to_owned()
        } else {
            format!("OpenUUYC - {stripped}")
        };
        let config = OutputConfig {
            spout_name: clean.clone(),
            ndi_name: clean,
            ..OutputConfig::default()
        };
        Self {
            shared: Arc::new(OutputShared {
                owner_id: vcam::allocate_owner_id(),
                any_active: AtomicBool::new(false),
                revision: AtomicU64::new(1),
                config: Mutex::new(config),
                status: Mutex::new(OutputStatusSnapshot::default()),
                audio: Mutex::new(audio),
                wake: Mutex::new(None),
            }),
        }
    }

    pub fn install_wake(&self, thread: std::thread::Thread) {
        *self
            .shared
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(thread);
    }

    pub fn clear_wake(&self) {
        *self
            .shared
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn notify(&self) {
        if let Some(t) = self
            .shared
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            t.unpark();
        }
    }

    pub fn vcam_owner_id(&self) -> u64 {
        self.shared.owner_id
    }

    pub fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    pub fn any_active(&self) -> bool {
        self.shared.any_active.load(Ordering::Acquire)
    }

    pub fn config(&self) -> OutputConfig {
        self.shared
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn update_config(&self, mutate: impl FnOnce(&mut OutputConfig)) {
        let mut cfg = self
            .shared
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        mutate(&mut cfg);
        let active = cfg.any_active();
        drop(cfg);
        self.shared.any_active.store(active, Ordering::Release);
        self.shared.revision.fetch_add(1, Ordering::AcqRel);
        self.notify();
    }

    pub fn status(&self) -> OutputStatusSnapshot {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn subscribe_audio_tap(&self) -> Option<AudioTapReader> {
        self.shared
            .audio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(AudioPlayback::subscribe_pcm_tap)
    }

    pub(crate) fn set_spout_status(&self, active: bool, error: Option<String>) {
        let mut st = self
            .shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.spout_active = active;
        st.spout_error = error;
    }

    pub(crate) fn set_ndi_status(&self, active: bool, connections: i32, error: Option<String>) {
        let mut st = self
            .shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.ndi_active = active;
        st.ndi_connections = connections;
        st.ndi_error = error;
    }

    pub(crate) fn set_vcam_status(
        &self,
        active: bool,
        backend: Option<vcam_install::VcamBackend>,
        error: Option<String>,
    ) {
        let mut st = self
            .shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.vcam_active = active;
        st.vcam_backend = backend;
        st.vcam_error = error;
    }

    pub(crate) fn disable_ndi_after_error(&self) {
        let mut cfg = self
            .shared
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cfg.ndi_enabled = false;
        let active = cfg.any_active();
        drop(cfg);
        self.shared.any_active.store(active, Ordering::Release);
        self.shared.revision.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn disable_vcam_after_error(&self) {
        let mut cfg = self
            .shared
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cfg.vcam_enabled = false;
        let active = cfg.any_active();
        drop(cfg);
        self.shared.any_active.store(active, Ordering::Release);
        self.shared.revision.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn on_vcam_preempted(&self) {
        self.disable_vcam_after_error();
        self.set_vcam_status(false, None, Some("虚拟摄像头已被其他观看窗口接管".to_owned()));
    }
}
