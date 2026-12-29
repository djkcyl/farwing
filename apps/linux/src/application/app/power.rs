use super::*;
use crate::account::power::PowerAction;
pub(super) use crate::account::power::{AcceptedPower, PendingPower, PowerProgress};
use crate::i18n::t;

impl DeviceCenterApp {
    pub(super) fn power_available(&self, device: &DeviceInfo, action: PowerAction) -> Result<()> {
        if self.mutation_pending || self.logout_pending || self.login_running {
            anyhow::bail!(t().app.power_busy);
        }
        if self
            .power_progress
            .get(&device.device_id)
            .is_some_and(PowerProgress::waiting)
        {
            anyhow::bail!(t().app.power_waiting);
        }
        let catalog = self.catalog.as_ref().context(t().app.devices_not_ready)?;
        if device.device_id == catalog.groups.current_device_id
            || !catalog
                .groups
                .desktop_devices
                .iter()
                .any(|d| d.device_id == device.device_id)
        {
            anyhow::bail!(t().app.power_own_computers_only);
        }
        action.check(device, &catalog.features)
    }

    pub(super) fn accept_power(&mut self, accepted: AcceptedPower) {
        self.power_progress.insert(
            accepted.device.device_id.clone(),
            accepted.track(self.pending_power.take(), Instant::now()),
        );
        if let Some(devices) = &self.devices {
            for progress in self.power_progress.values_mut() {
                progress.observe(devices);
            }
        }
    }

    pub(super) fn observe_power(&mut self, devices: &DeviceList) {
        if let Some(pending) = &mut self.pending_power {
            pending.observe(devices);
        }
        for progress in self.power_progress.values_mut() {
            progress.observe(devices);
        }
    }

    pub(super) fn tick_power(&mut self) {
        let now = Instant::now();
        for progress in self.power_progress.values_mut() {
            progress.tick(now);
        }
    }
}
