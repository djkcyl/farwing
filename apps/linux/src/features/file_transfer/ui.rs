use super::window;
use crate::account::{api::DeviceInfo, client::AuthenticatedClient};
use crate::media::ConnectionMediaOptions;
use crate::ui::show_tool;
use anyhow::Result;
use std::sync::Arc;

const BROWSER: window::BrowserOptions = window::BrowserOptions {
    default_directory,
    places: Vec::new,
    edit_root_shortcuts: false,
    measure_labels: true,
};

fn default_directory() -> Option<String> {
    super::native::default_local_directory()?
        .into_os_string()
        .into_string()
        .ok()
}

pub(crate) struct Window {
    pub(crate) id: egui::ViewportId,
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
            // A pending native drop must not reach a reopened window of the same device.
            id: egui::ViewportId::from_hash_of(("files", uuid::Uuid::new_v4())),
            content: Arc::new(egui::mutex::Mutex::new(Some(window::Window::new(
                client, device, options, BROWSER,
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
            |window, ui| {
                let dropped = ui.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
                window.draw(ui, &dropped);
            },
        )
    }
}
