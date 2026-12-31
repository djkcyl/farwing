//! Local player navigation. Device selection never changes the UU control contract.
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use winit::window::WindowId;

use crate::account::api::DeviceInfo;
use crate::account::client::AuthenticatedClient;

pub(crate) struct SwitchRequest {
    pub from: String,
    pub device: DeviceInfo,
    pub window: WindowId,
    pub takeover: Option<crate::session::controller::takeover::Approval>,
}

#[derive(Clone)]
pub(crate) struct DeviceSwitcher {
    client: Arc<AuthenticatedClient>,
    current: String,
    sender: mpsc::Sender<SwitchRequest>,
    runtime: tokio::runtime::Handle,
    cancel: CancellationToken,
    state: Arc<Mutex<PickerState>>,
}

#[derive(Clone, Default)]
struct PickerState {
    devices: Vec<DeviceInfo>,
    loading: bool,
    switching: bool,
    error: Option<String>,
    takeover: Option<(WindowId, DeviceInfo)>,
    notice_window: Option<WindowId>,
}

impl DeviceSwitcher {
    pub(crate) fn new(
        client: Arc<AuthenticatedClient>,
        current: String,
        sender: mpsc::Sender<SwitchRequest>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            client,
            current,
            sender,
            runtime: tokio::runtime::Handle::current(),
            cancel,
            state: Arc::new(Mutex::new(PickerState::default())),
        }
    }

    pub(crate) fn failed(&self, message: String) {
        let mut state = super::mutex_lock(&self.state);
        state.switching = false;
        state.error = Some(message);
    }

    pub(crate) fn focused_existing(&self) {
        let mut state = super::mutex_lock(&self.state);
        state.switching = false;
        state.error = None;
        state.takeover = None;
    }

    pub(crate) fn require_takeover(&self, device: DeviceInfo, window: WindowId) {
        let mut state = super::mutex_lock(&self.state);
        state.switching = false;
        state.error = None;
        state.takeover = Some((window, device));
    }

    pub(super) fn cancel_takeover(&self, window: WindowId) {
        let mut state = super::mutex_lock(&self.state);
        if state
            .takeover
            .as_ref()
            .is_some_and(|(owner, _)| *owner == window)
        {
            state.takeover = None;
        }
        if state.notice_window == Some(window) {
            state.notice_window = None;
        }
    }

    fn request_switch(
        &self,
        device: DeviceInfo,
        window: WindowId,
        takeover: Option<crate::session::controller::takeover::Approval>,
    ) {
        let mut state = super::mutex_lock(&self.state);
        if state.switching || self.cancel.is_cancelled() {
            return;
        }
        state.switching = true;
        state.error = None;
        state.notice_window = Some(window);
        if self
            .sender
            .try_send(SwitchRequest {
                from: self.current.clone(),
                device,
                window,
                takeover,
            })
            .is_err()
        {
            state.switching = false;
            state.error = Some("连接已结束，请重新打开观看窗口".into());
        }
    }

    pub(super) fn is_switching(&self) -> bool {
        let state = super::mutex_lock(&self.state);
        state.switching || state.takeover.is_some()
    }

    fn refresh(&self, ctx: &egui::Context, window: WindowId) {
        {
            let mut state = super::mutex_lock(&self.state);
            if state.loading || state.switching {
                return;
            }
            state.loading = true;
            state.error = None;
            state.notice_window = Some(window);
        }
        let this = self.clone();
        let ctx = ctx.clone();
        self.runtime.spawn(crate::box_fut(async move {
            let result = tokio::select! {
                _ = this.cancel.cancelled() => return,
                result = tokio::time::timeout(std::time::Duration::from_secs(15), this.client.list_devices()) => result,
            };
            let mut state = super::mutex_lock(&this.state);
            state.loading = false;
            match result {
                Ok(Ok(list)) => {
                    state.devices = list.my_binded_devices.into_iter().filter(|device| {
                        device.is_connected()
                            && matches!(device.platform, 1 | 4 | 8)
                            && device.device_id != list.current_device.device_id
                            && device.validated_device_id().is_ok()
                    }).collect();
                    state.devices.sort_by(|a, b| {
                        (a.device_id != this.current, &a.alias, &a.device_id)
                            .cmp(&(b.device_id != this.current, &b.alias, &b.device_id))
                    });
                    state.devices.dedup_by(|a, b| a.device_id == b.device_id);
                }
                Ok(Err(error)) => state.error = Some(format!("获取设备失败：{error}")),
                Err(_) => state.error = Some("获取设备超时，请重试".into()),
            }
            ctx.request_repaint();
        }));
    }

    pub(super) fn menu(&self, response: &egui::Response, window: WindowId) {
        let snapshot = super::mutex_lock(&self.state).clone();
        if let Some((owner, device)) = snapshot.takeover
            && owner == window
            && let Some(confirmed) =
                crate::session::controller::takeover::confirmation(&response.ctx, &device)
        {
            super::mutex_lock(&self.state).takeover = None;
            if confirmed {
                let approval = crate::session::controller::takeover::Approval::confirmed(&device);
                self.request_switch(device, window, Some(approval));
            }
        }
        if snapshot
            .notice_window
            .is_none_or(|owner| owner == window)
        {
            crate::ui::controls::observe_notice(
                &response.ctx,
                "viewer-device-switch",
                "切换设备失败",
                crate::ui::controls::DialogIcon::Error,
                snapshot.error.as_deref(),
            );
            crate::ui::controls::progress_notice(
                &response.ctx,
                "switch-device-progress",
                "切换设备",
                snapshot.switching.then_some("正在检查目标设备…"),
            );
        }
        if response.clicked() {
            self.refresh(&response.ctx, window);
        }
        egui::Popup::menu(response)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .gap(6.0)
            .width(crate::ui::theme::DEVICE_MENU_WIDTH)
            .show(|ui| {
                super::stream_menu::menu_style(ui);
                ui.set_width(crate::ui::theme::DEVICE_MENU_WIDTH);
                let state = super::mutex_lock(&self.state).clone();
                if crate::ui::controls::device_menu_header(ui, state.loading || state.switching) {
                    self.refresh(ui.ctx(), window);
                }
                ui.add_space(4.0);
                if state.devices.is_empty() {
                    if state.loading {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Spinner::new()
                                    .size(14.0)
                                    .color(crate::ui::theme::ACCENT),
                            );
                            ui.weak("正在加载在线设备…");
                        });
                    } else if let Some(error) = &state.error {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(error)
                                    .size(crate::ui::theme::SMALL)
                                    .color(crate::ui::theme::RED),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.weak("没有其他在线电脑");
                    }
                }
                // Reserve the actual row height after an asynchronous refresh.
                // Otherwise the popup's previous loading size constrains the scroll
                // viewport to its 64px minimum and clips even a three-device list.
                let row_height = crate::ui::theme::DEVICE_MENU_ROW_HEIGHT;
                let row_gap = crate::ui::theme::DEVICE_MENU_ROW_GAP;
                let list_height = (state.devices.len() as f32 * (row_height + row_gap) - row_gap)
                    .max(0.0)
                    .min(7.0 * (row_height + row_gap) - row_gap)
                    .min((ui.ctx().content_rect().height() - 120.0).max(row_height));
                if !state.devices.is_empty() {
                    egui::ScrollArea::vertical()
                        .min_scrolled_height(list_height)
                        .max_height(list_height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = row_gap;
                            for device in &state.devices {
                                let selected = device.device_id == self.current;
                                let already_viewing =
                                    crate::session::controller::gui_connection_activity(
                                        &self.client.device_id(),
                                        &device.device_id,
                                    )
                                    .is_some_and(|activity| activity.viewing);
                                let unavailable = if !already_viewing
                                    && (!device.controlled_support || !device.controllable)
                                {
                                    Some("暂不可连接")
                                } else {
                                    None
                                };
                                let alias = if device.alias.is_empty() {
                                    &device.device_id
                                } else {
                                    &device.alias
                                };
                                let duplicate = state
                                    .devices
                                    .iter()
                                    .filter(|d| d.alias == device.alias)
                                    .count()
                                    > 1;
                                let label = if duplicate {
                                    format!(
                                        "{} · {}",
                                        alias,
                                        &device.device_id[device.device_id.len() - 4..]
                                    )
                                } else {
                                    alias.to_owned()
                                };
                                let device_status =
                                    crate::application::app::device_status::connection_status(
                                        device,
                                        &self.client.device_id(),
                                    );
                                let detail = device_status.label();
                                let row_enabled = !selected
                                    && unavailable.is_none()
                                    && !state.loading
                                    && !state.switching;
                                let disabled_reason = if selected {
                                    Some("当前正在观看此设备")
                                } else if let Some(reason) = unavailable {
                                    Some(reason)
                                } else if state.switching {
                                    Some("正在切换设备…")
                                } else if state.loading {
                                    Some("正在刷新设备列表…")
                                } else {
                                    None
                                };
                                let response = ui
                                    .push_id(&device.device_id, |ui| {
                                        crate::ui::controls::device_menu_row(
                                            ui,
                                            &label,
                                            detail,
                                            device_status.color(),
                                            selected,
                                            row_enabled,
                                            disabled_reason,
                                        )
                                    })
                                    .inner;
                                if response.clicked() {
                                    // The connection owner first checks existing local
                                    // viewers, then revalidates takeover for a new target.
                                    self.request_switch(device.clone(), window, None);
                                    ui.close();
                                }
                            }
                        });
                }
            });
    }
}
