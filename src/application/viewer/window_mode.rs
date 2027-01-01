use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ViewerWindowMode {
    Shared,
    #[default]
    Separate,
}

impl ViewerWindowMode {
    /// Whether this platform offers the shared device window. Linux opens every
    /// device in its own window: hiding and repositioning sibling roots, which
    /// the shared window is made of, has no Wayland equivalent yet.
    pub(crate) const SHARED_AVAILABLE: bool = cfg!(windows);

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Shared => "共享观看窗口",
            Self::Separate => "每台设备独立窗口",
        }
    }

    pub(crate) const fn can_share_with(self, other: Self) -> bool {
        matches!((self, other), (Self::Shared, Self::Shared))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ViewerPreferences {
    pub window_mode: ViewerWindowMode,
    pub clean_window: bool,
}

impl ViewerPreferences {
    pub(crate) fn load() -> Result<Self> {
        let mut prefs: Self =
            crate::storage::load_section("viewer").context("读取观看窗口设置失败")?;
        if !ViewerWindowMode::SHARED_AVAILABLE {
            prefs.window_mode = ViewerWindowMode::Separate;
        }
        Ok(prefs)
    }

    pub(crate) fn save(self) -> Result<()> {
        crate::storage::save_section("viewer", &self).context("保存观看窗口设置失败")
    }
}
