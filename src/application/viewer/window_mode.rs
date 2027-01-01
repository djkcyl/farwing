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
        crate::storage::load_section("viewer").context("读取观看窗口设置失败")
    }

    pub(crate) fn save(self) -> Result<()> {
        crate::storage::save_section("viewer", &self).context("保存观看窗口设置失败")
    }
}
