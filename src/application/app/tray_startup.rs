//! Tray presentation is independent of the user-session backend's lifetime.
pub(super) fn show_on_launch(
    background: bool,
    login_startup_enabled: impl FnOnce() -> bool,
) -> bool {
    !background || login_startup_enabled()
}
