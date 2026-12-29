pub(crate) use crate::desktop::ui::{
    branding, center_icon, controls, device_list, log_settings, login,
};
pub(crate) mod fonts;
pub(crate) mod remote_input;
pub(crate) mod theme;

pub(crate) const ADAPTIVE_LAYOUT: bool = true;
// Viewer and center windows use a single egui context.
pub(crate) const NOTICES_PER_VIEWPORT: bool = true;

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
