//! One device-state model for lists and details. Local ownership is session-based.
use crate::account::api::DeviceInfo;
use crate::i18n::t;
use crate::transport::rtc::NativePeer;
use crate::ui::theme;

use farwing_client_core::account::device_status::{self, Activity, State};
use farwing_client_core::features::remote_input::MouseMode;
use farwing_client_core::session::controller::{connection::ConnectionPeer, shared};

pub(crate) struct DeviceStatus {
    state: State,
}

impl DeviceStatus {
    pub(crate) fn label(&self) -> &'static str {
        let t = t();
        let text = &t.app;
        match self.state {
            State::Online => t.common.online,
            State::Offline => t.common.offline,
            State::Unknown => text.status_unknown,
            State::Restricted => text.status_restricted,
            State::OtherDevice => text.status_other_device,
            State::Connecting => text.status_connecting,
            State::Connected => text.status_connected,
            State::Viewing => text.status_viewing,
            State::Controlling => text.status_controlling,
            State::Forwarding => text.status_forwarding,
            State::Closing => text.status_closing,
            State::PowerPending => text.status_power_pending,
        }
    }

    pub(crate) fn color(&self) -> egui::Color32 {
        match self.state {
            State::Online => theme::GREEN,
            State::OtherDevice | State::Restricted | State::PowerPending => theme::AMBER,
            State::Offline | State::Unknown => theme::MUTED,
            _ => theme::ACCENT,
        }
    }
}

pub(crate) fn connection_status(device: &DeviceInfo, controller: &str) -> DeviceStatus {
    resolve(device, Some(controller), None, false, false)
}

pub(super) fn resolve(
    device: &DeviceInfo,
    controller: Option<&str>,
    viewer: Option<bool>,
    closing: bool,
    power_pending: bool,
) -> DeviceStatus {
    let activity = controller
        .and_then(|id| NativePeer::sessions().get(&shared::key(id, &device.device_id)))
        .map(|session| Activity {
            viewing: session.is_viewing(),
            controlling: session.peer.stream_control_handle().mouse().mode() != MouseMode::View,
        });
    let mapping = controller
        .and_then(|id| crate::features::port_mapping::service::status(id, &device.device_id));
    let state = device_status::resolve(
        device,
        activity,
        mapping.as_ref(),
        viewer,
        closing,
        power_pending,
    );
    DeviceStatus { state }
}
