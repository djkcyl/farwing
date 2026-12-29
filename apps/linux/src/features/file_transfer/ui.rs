use super::window::{self, Place};
use crate::account::{api::DeviceInfo, client::AuthenticatedClient};
use crate::media::ConnectionMediaOptions;
use crate::ui::controls;
use anyhow::Result;
use std::sync::Arc;

pub(super) const EDIT_ROOT_SHORTCUTS: bool = false;
pub(super) const MEASURE_LABELS: bool = true;

pub(super) fn default_directory() -> Option<String> {
    super::storage::default_local_directory()?
        .into_os_string()
        .into_string()
        .ok()
}

pub(super) fn places() -> Vec<(Place, String)> {
    Vec::new()
}

pub(crate) struct Window {
    id: egui::ViewportId,
    content: window::Window,
}

impl Window {
    pub(crate) fn open(
        client: Arc<AuthenticatedClient>,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    ) -> Result<Self> {
        crate::account::api::validate_device_id(&device.device_id)?;
        Ok(Self {
            id: egui::ViewportId::from_hash_of(("files", client.device_id(), &device.device_id)),
            content: window::Window::new(client, device, options),
        })
    }

    pub(crate) fn focus(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd_to(self.id, egui::ViewportCommand::Focus);
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context) -> bool {
        if !self.content.client.is_active() {
            return false;
        }
        let viewport = window::viewport(&self.content.alias);
        let open = ctx.show_viewport_immediate(self.id, viewport, |ui, class| {
            if class == egui::ViewportClass::EmbeddedWindow
                || ui.input(|i| i.viewport().close_requested())
            {
                return false;
            }
            self.content.draw(ui);
            controls::show_notices(ui.ctx());
            true
        });
        if !open {
            ctx.request_repaint();
        }
        open
    }
}
