//! Host-side direct clipboard RPC (`OUMCP01`), avoiding any modification of the
//! controller machine's local Windows clipboard while strictly honoring Sensitive
//! Window Protection on the remote host.

use crate::features::host::assist::WindowProtection;
use crate::mcp::input_guard::{get_local_clipboard_text, set_local_clipboard_text};
use crate::platform::windows::window_mask;
use anyhow::{Context, Result, bail};

pub(crate) async fn handle_clipboard_get(policy: Option<WindowProtection>) -> Result<String> {
    crate::spawn_blocking_erased(move || {
        if let Some(pol) = policy.as_ref()
            && window_mask::is_clipboard_source_protected(pol)
        {
            bail!("远端剪贴板来源属于受保护的敏感窗口，拒绝读取");
        }
        get_local_clipboard_text()
    })
    .await
    .context("读取远端剪贴板任务中断")?
}

pub(crate) async fn handle_clipboard_set(
    text: String,
    policy: Option<WindowProtection>,
) -> Result<usize> {
    crate::spawn_blocking_erased(move || {
        if let Some(pol) = policy.as_ref()
            && window_mask::is_foreground_protected(pol)
        {
            bail!("远端前台窗口属于受保护的敏感窗口，拒绝写入剪贴板");
        }
        let len = text.chars().count();
        set_local_clipboard_text(&text)?;
        Ok(len)
    })
    .await
    .context("写入远端剪贴板任务中断")?
}
