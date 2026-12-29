//! Bind the shared fullscreen toolbar to the local window and configured shortcuts.
use super::chrome::{PlayerChromeAction, PlayerTitleBar, player_title_bar};
use crate::application::viewer_shortcuts::{bound, fullscreen_hint};
use crate::i18n::t;
pub(super) use farwing_ui::viewer::fullscreen::FullscreenChrome;
use farwing_ui::viewer::fullscreen::Toolbar;

pub(super) fn show(
    chrome: &mut FullscreenChrome,
    ctx: &egui::Context,
    bar: PlayerTitleBar<'_>,
) -> PlayerChromeAction {
    let toolbar = Toolbar {
        relative_mouse: bar.stream_control.mouse().relative_mode(),
        menu_open: bar.stream_control_ui.open || *bar.plugin_menu_open,
        pending: bar.screens.is_pending(),
        handle_label: t().controls.show_fullscreen_toolbar,
    };
    chrome.show(ctx, toolbar, || fullscreen_hint(bound), |ui| player_title_bar(ui, bar))
}
