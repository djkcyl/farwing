//! External viewer sharing outputs (Spout2 / NDI / Virtual Camera).
//! Not supported on Linux yet; `SUPPORTED == false` hides the viewer menu entry.

pub(crate) const SUPPORTED: bool = false;

pub(crate) mod ndi {
    pub(crate) fn runtime_available() -> Result<(), &'static str> {
        Err("Linux 暂不支持 NDI 画面共享输出")
    }
}

pub(crate) mod vcam_install {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum VcamBackend {}

    impl VcamBackend {
        pub(crate) fn label(self) -> &'static str {
            match self {}
        }
    }

    pub(crate) fn installed_backend() -> Option<VcamBackend> {
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OutputConfig {
    pub spout_enabled: bool,
    pub spout_name: String,
    pub ndi_enabled: bool,
    pub ndi_name: String,
    pub ndi_audio: bool,
    pub vcam_enabled: bool,
    pub include_effects: bool,
}

impl OutputConfig {
    pub fn any_active(&self) -> bool {
        false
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

#[derive(Clone, Default)]
pub(crate) struct OutputController;

impl OutputController {
    pub fn config(&self) -> OutputConfig {
        OutputConfig::default()
    }

    pub fn update_config(&self, _mutate: impl FnOnce(&mut OutputConfig)) {}

    pub fn status(&self) -> OutputStatusSnapshot {
        OutputStatusSnapshot::default()
    }
}
