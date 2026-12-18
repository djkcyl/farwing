//! Sensitive window protection is currently Windows-only.
//!
//! Linux exposes the same types so shared UI code compiles unchanged and
//! honestly disables/explains the control via [`SUPPORTED`].

pub(crate) const SUPPORTED: bool = false;

#[derive(Clone, Debug)]
pub(crate) struct RunningWindow {
    pub process_name: String,
    pub title: String,
}

pub(crate) fn enumerate_running_windows() -> Vec<RunningWindow> {
    Vec::new()
}

pub(crate) fn is_clipboard_source_protected(
    _policy: &crate::features::host::assist::WindowProtection,
) -> bool {
    false
}
