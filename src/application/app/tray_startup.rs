//! Tray presentation is independent of the user-session backend's lifetime.
pub(super) fn show_on_launch(
    background: bool,
    login_startup_enabled: impl FnOnce() -> bool,
) -> bool {
    !background || login_startup_enabled()
}

#[cfg(test)]
mod tests {
    use super::show_on_launch;

    #[test]
    fn background_launch_with_login_startup_off_does_not_show_a_tray() {
        assert!(!show_on_launch(true, || false));
    }

    #[test]
    fn background_launch_with_login_startup_on_keeps_the_tray() {
        assert!(show_on_launch(true, || true));
    }

    #[test]
    fn manual_launch_does_not_depend_on_login_startup() {
        assert!(show_on_launch(false, || panic!(
            "manual launch must not read startup state"
        )));
    }
}
