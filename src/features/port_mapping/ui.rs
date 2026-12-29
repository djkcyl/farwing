use super::window::{self, PortWindow};
use crate::account::{api::DeviceInfo, client::AuthenticatedClient};
use crate::media::ConnectionMediaOptions;
use crate::ui::{theme, window_manager};
use anyhow::Result;
use std::sync::Arc;

pub(crate) fn open(
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    options: ConnectionMediaOptions,
) -> Result<()> {
    crate::account::api::validate_device_id(&device.device_id)?;
    let runtime = tokio::runtime::Handle::current();
    window_manager::send(window_manager::Request::Open {
        key: format!("ports:{}:{}", client.device_id(), device.device_id),
        config: crate::ui::WindowConfig {
            viewport: window::viewport(&device.alias),
            centered: true,
            notification: false,
        },
        factory: Box::new(move |ctx, _| {
            theme::configure(ctx);
            let _enter = runtime.enter();
            Box::new(PortWindow::new(client, device, options))
        }),
    })
}

impl crate::ui::App for PortWindow {
    fn ui(&mut self, ui: &mut egui::Ui) {
        if !self.client.is_active() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.draw(ui);
    }
}
