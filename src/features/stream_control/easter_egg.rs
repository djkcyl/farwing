//! Hidden, per-Windows-user controller preference. Never changes account grants.
use anyhow::{Context, Result};
use std::path::Path;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

fn path() -> Result<std::path::PathBuf> {
    Ok(std::path::PathBuf::from(
        std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA unavailable")?,
    )
    .join("OpenUUYC")
    .join("stream-easter-egg.json"))
}

fn load_from(path: &Path) -> Result<bool> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn state() -> &'static AtomicBool {
    static ENABLED: OnceLock<AtomicBool> = OnceLock::new();
    ENABLED.get_or_init(|| {
        AtomicBool::new(path().and_then(|p| load_from(&p)).unwrap_or_else(|error| {
            tracing::warn!(%error, "stream easter egg preference unavailable");
            false
        }))
    })
}

pub(crate) fn enabled() -> bool {
    state().load(Ordering::Relaxed)
}

fn save_to(path: &Path) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("彩蛋设置目录无效")?;
    std::fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".stream-easter-egg-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(b"true\n")?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.context("保存彩蛋设置失败")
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
            save_to(&path()?)?;
            state().store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}
