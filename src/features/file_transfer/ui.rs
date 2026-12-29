use super::{
    storage::known_folder,
    window::{self, Place, Window},
};
use crate::account::{api::DeviceInfo, client::AuthenticatedClient};
use crate::media::ConnectionMediaOptions;
use crate::ui::{theme, window_manager};
use anyhow::Result;
use std::sync::Arc;
use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads};

pub(super) const EDIT_ROOT_SHORTCUTS: bool = true;
pub(super) const MEASURE_LABELS: bool = false;

pub(super) fn default_directory() -> Option<String> {
    known_folder(&FOLDERID_Downloads).map(|p| p.to_string_lossy().into_owned())
}

pub(super) fn places() -> Vec<(Place, String)> {
    [
        (Place::Desktop, FOLDERID_Desktop),
        (Place::Downloads, FOLDERID_Downloads),
        (Place::Documents, FOLDERID_Documents),
    ]
    .into_iter()
    .filter_map(|(place, id)| known_folder(&id).map(|p| (place, p.to_string_lossy().into_owned())))
    .collect()
}

pub(crate) fn open(
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    options: ConnectionMediaOptions,
) -> Result<()> {
    crate::account::api::validate_device_id(&device.device_id)?;
    let runtime = tokio::runtime::Handle::current();
    window_manager::send(window_manager::Request::Open {
        key: format!("files:{}:{}", client.device_id(), device.device_id),
        config: crate::ui::WindowConfig {
            viewport: window::viewport(&device.alias),
            centered: true,
            notification: false,
        },
        factory: Box::new(move |ctx, _| {
            theme::configure(ctx);
            let _enter = runtime.enter();
            Box::new(Window::new(client, device, options))
        }),
    })
}

impl crate::ui::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui) {
        if !self.client.is_active() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.draw(ui);
    }
}
