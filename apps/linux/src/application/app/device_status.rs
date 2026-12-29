use super::{DeviceCenterApp, DeviceInfo};
use crate::application::device_status::{DeviceStatus, resolve};

impl DeviceCenterApp {
    pub(super) fn device_status(&self, device: &DeviceInfo) -> DeviceStatus {
        resolve(
            device,
            self.devices
                .as_ref()
                .map(|list| list.current_device.device_id.as_str()),
            self.viewer_for_device(&device.device_id)
                .map(|s| s.handle.info().is_some_and(|info| info.playing)),
            self.viewer_for_device(&device.device_id)
                .is_some_and(|s| s.closing),
            self.power_progress
                .get(&device.device_id)
                .is_some_and(|p| p.waiting()),
        )
    }
}
