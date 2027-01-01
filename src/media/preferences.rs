//! Persistent defaults for this Windows user's controller; no account secrets.
use super::ConnectionMediaOptions;
use anyhow::{Context, Result};

pub fn load() -> Result<ConnectionMediaOptions> {
    crate::storage::load_section("media").context("读取编解码首选设置失败")
}

pub(crate) fn save(options: ConnectionMediaOptions) -> Result<()> {
    options.validate()?;
    let options = ConnectionMediaOptions {
        audio_only: false,
        muted: false,
        ..options
    };
    crate::storage::save_section("media", &options).context("保存编解码首选设置失败")
}
