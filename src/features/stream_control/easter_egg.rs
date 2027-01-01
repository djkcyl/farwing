//! Hidden, per-Windows-user controller preference. Never changes account grants.
use anyhow::{Context, Result};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

fn state() -> &'static AtomicBool {
    static ENABLED: OnceLock<AtomicBool> = OnceLock::new();
    ENABLED.get_or_init(|| {
        AtomicBool::new(
            crate::storage::load_section::<bool>("easter_egg").unwrap_or_else(|error| {
                tracing::warn!(%error, "stream easter egg preference unavailable");
                false
            }),
        )
    })
}

pub(crate) fn enabled() -> bool {
    state().load(Ordering::Relaxed)
}

#[derive(Default)]
pub(crate) struct Unlock {
    clicks: u8,
}

impl Unlock {
    pub(crate) fn click(&mut self) -> Result<()> {
        if enabled() {
            return Ok(());
        }
        self.clicks = self.clicks.saturating_add(1).min(6);
        if self.clicks == 6 {
            crate::storage::save_section("easter_egg", &true).context("保存彩蛋设置失败")?;
            state().store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}
