use super::window::{self, Place};
use crate::account::{api::DeviceInfo, client::AuthenticatedClient};
use crate::media::ConnectionMediaOptions;
use crate::ui::show_tool;
use anyhow::Result;
use std::sync::Arc;

pub(super) const EDIT_ROOT_SHORTCUTS: bool = false;
pub(super) const MEASURE_LABELS: bool = true;

pub(super) fn default_directory() -> Option<String> {
    super::native::default_local_directory()?
        .into_os_string()
        .into_string()
        .ok()
}

pub(super) fn places() -> Vec<(Place, String)> {
    Vec::new()
}

pub(crate) struct Window {
    id: egui::ViewportId,
    content: Arc<egui::mutex::Mutex<Option<window::Window>>>,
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
            content: Arc::new(egui::mutex::Mutex::new(Some(window::Window::new(
                client, device, options,
            )))),
        })
    }

    pub(crate) fn focus(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd_to(self.id, egui::ViewportCommand::Focus);
    }

    pub(crate) fn show(&self, ctx: &egui::Context) -> bool {
        show_tool(
            ctx,
            self.id,
            &self.content,
            |w| w.client.is_active().then(|| window::viewport(&w.alias)),
            window::Window::draw,
        )
    }
}
