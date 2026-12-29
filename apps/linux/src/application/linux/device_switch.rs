use super::{center, device_status};
use crate::account::api::{DeviceInfo, DeviceList, device_id_text};
use crate::i18n::t;
use crate::ui::{controls, theme};
use farwing_client_core::session::controller::viewing::{SwitchRequest, ViewerTarget};
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct Picker {
    pub current: String,
    pub requests: Option<mpsc::Sender<SwitchRequest>>,
    pub open: Option<ViewerTarget>,
    pub switching: bool,
    pub error: Option<String>,
}

impl Picker {
    fn select(&mut self, device: &DeviceInfo) {
        self.switching = true;
        let target = ViewerTarget {
            device_id: device.device_id.clone(),
            alias: device.alias.clone(),
        };
        if let Some(requests) = &self.requests {
            let request = SwitchRequest {
                from: self.current.clone(),
                target,
            };
            if requests.try_send(request).is_err() {
                self.switching = false;
                self.error = Some(t().session.connection_ended.into());
            }
        } else {
            // A direct owner has no server account. Only the signed-in center
            // can open an account window alongside that direct connection.
            self.open = Some(target);
        }
    }
}

pub(super) fn show(
    ui: &mut egui::Ui,
    devices: &DeviceList,
    picker: &mut Picker,
    refreshing: bool,
    refresh: impl Fn(),
) {
    let ctx = ui.ctx().clone();
    let busy = refreshing || picker.switching;
    let button = controls::viewer_device_button(ui, t().controls.switch_device);
    if button.clicked() && !busy {
        refresh();
    }
    egui::Popup::menu(&button)
        .width(theme::DEVICE_MENU_WIDTH)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(theme::DEVICE_MENU_WIDTH);
            if controls::device_menu_header(ui, busy) {
                refresh();
            }
            let controller = &devices.current_device.device_id;
            let online = devices
                .devices
                .iter()
                .chain(&devices.shared)
                .filter(|device| {
                    &device.device_id != controller
                        && device.is_connected()
                        && center::can_view(device)
                });
            let height = theme::DEVICE_MENU_ROW_HEIGHT;
            let gap = theme::DEVICE_MENU_ROW_GAP;
            let rows = online.clone().count();
            if rows == 0 {
                if !busy {
                    ui.weak(t().viewer.no_other_online_devices);
                }
                return;
            }
            let visible = rows.min(7) as f32;
            let list_height = (visible * height + (visible - 1.0) * gap)
                .min((ctx.content_rect().height() - 120.0).max(height));
            egui::ScrollArea::vertical()
                .min_scrolled_height(list_height)
                .max_height(list_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = gap;
                    for device in online {
                        let current = device.device_id == picker.current;
                        let status = device_status::connection_status(device, controller);
                        let response = ui
                            .push_id(&device.device_id, |ui| {
                                controls::device_menu_row(
                                    ui,
                                    center::alias(device),
                                    &device_id_text(&device.device_id),
                                    status.label(),
                                    status.color(),
                                    current,
                                    !busy && !current,
                                )
                            })
                            .inner;
                        if response.clicked() {
                            picker.select(device);
                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                            ui.close();
                        }
                    }
                });
        });
}
