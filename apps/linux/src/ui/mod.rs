#[path = "../../../desktop/ui/branding.rs"]
pub(crate) mod branding;
#[path = "../../../desktop/ui/center_icon.rs"]
pub(crate) mod center_icon;
#[path = "../../../desktop/ui/controls/mod.rs"]
pub(crate) mod controls;
#[path = "../../../desktop/ui/device_list.rs"]
pub(crate) mod device_list;
#[path = "../../../desktop/ui/device_visuals.rs"]
pub(crate) mod device_visuals;
pub(crate) mod fonts;
#[path = "../../../desktop/ui/log_settings.rs"]
pub(crate) mod log_settings;
#[path = "../../../desktop/ui/login.rs"]
pub(crate) mod login;
pub(crate) mod remote_input;
#[path = "../../../desktop/ui/shortcuts.rs"]
pub(crate) mod shortcuts;
pub(crate) mod theme;

/// The device center owns each tool; egui may retain its paint callback
/// until the next parent frame after sign-out.
pub(crate) fn show_tool<T: Send + 'static>(
    ctx: &egui::Context,
    id: egui::ViewportId,
    content: &std::sync::Arc<egui::mutex::Mutex<Option<T>>>,
    viewport: impl FnOnce(&T) -> Option<egui::ViewportBuilder>,
    draw: fn(&mut T, &mut egui::Ui),
) -> bool {
    let Some(builder) = content.lock().as_ref().and_then(viewport) else {
        return false;
    };
    let parent = ctx.viewport_id();
    let content = std::sync::Arc::downgrade(content);
    ctx.show_viewport_deferred(id, builder, move |ui, _| {
        let Some(content) = content.upgrade() else {
            return;
        };
        let mut content = content.lock();
        if ui.input(|i| i.viewport().close_requested()) {
            *content = None;
            ui.ctx().request_repaint_of(parent);
        } else if let Some(content) = content.as_mut() {
            draw(content, ui);
            controls::show_notices(ui.ctx());
        }
    });
    true
}
