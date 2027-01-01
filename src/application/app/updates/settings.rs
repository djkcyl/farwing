use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

fn default_auto_download() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Settings {
    pub allow_prerelease: bool,
    #[serde(default = "default_auto_download")]
    pub auto_download: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            allow_prerelease: false,
            auto_download: true,
        }
    }
}

impl Settings {
    pub fn load() -> Result<Self> {
        crate::storage::load_section("updates").context("读取更新设置失败")
    }

    pub fn save(self) -> Result<()> {
        crate::storage::save_section("updates", &self).context("保存更新设置失败")
    }
}
