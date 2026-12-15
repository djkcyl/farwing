//! Runtime device state shared by the foreground host and the installer.
use super::{Kind, Status};
use crate::i18n::t;
use anyhow::{Result, ensure};
use std::mem::size_of;
use windows::{
    Win32::{Devices::DeviceAndDriverInstallation::*, Foundation::*},
    core::GUID,
};

pub(crate) struct Device {
    pub kind: Kind,
    pub class: GUID,
    pub hardware: &'static str,
}

pub(crate) const INPUT: Device = Device {
    kind: Kind::InputDriver,
    class: GUID::from_u128(0x4d36e97d_e325_11ce_bfc1_08002be10318),
    hardware: r"ROOT\FARWING_INPUT",
};
pub(crate) const DISPLAY: Device = Device {
    kind: Kind::DisplayDriver,
    class: GUID::from_u128(0x4D36E968_E325_11CE_BFC1_08002BE10318),
    hardware: r"ROOT\FARWING_DISPLAY",
};
pub(crate) const AUDIO: Device = Device {
    kind: Kind::AudioDriver,
    class: GUID::from_u128(0x4d36e96c_e325_11ce_bfc1_08002be10318),
    hardware: r"ROOT\FARWING_AUDIO",
};

pub(super) struct DeviceSet(pub(super) HDEVINFO);
impl Drop for DeviceSet {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}
fn property(
    set: &DeviceSet,
    device: &SP_DEVINFO_DATA,
    property: SETUP_DI_REGISTRY_PROPERTY,
) -> Result<Vec<String>> {
    let mut bytes = vec![0u8; 65536];
    let mut needed = 0;
    if let Err(error) = unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            set.0,
            device,
            property,
            None,
            Some(&mut bytes),
            Some(&mut needed),
        )
    } {
        if error.code() == ERROR_INVALID_DATA.to_hresult() {
            return Ok(Vec::new());
        }
        return Err(error.into());
    }
    ensure!(
        needed as usize <= bytes.len() && needed % 2 == 0,
        "{}",
        t().system.driver_invalid_device_property
    );
    let chars: Vec<_> = bytes[..needed as usize]
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    Ok(chars
        .split(|c| *c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect())
}
pub(super) fn unavailable_reason(
    flags: CM_DEVNODE_STATUS_FLAGS,
    problem: CM_PROB,
) -> Option<String> {
    if problem == CM_PROB_UNSIGNED_DRIVER {
        Some(t().system.driver_unsigned.into())
    } else if problem == CM_PROB_DISABLED {
        Some(t().system.driver_device_disabled.into())
    } else if problem == CM_PROB_NEED_RESTART {
        Some(t().system.driver_restart_required.into())
    } else if problem.0 != 0 {
        Some((t().system.driver_not_ready)(problem.0))
    } else if !flags.contains(DN_STARTED) {
        Some(t().system.driver_installed_not_started.into())
    } else {
        None
    }
}
impl Device {
    pub(super) fn nodes(&self) -> Result<(DeviceSet, Vec<SP_DEVINFO_DATA>)> {
        let set = DeviceSet(unsafe {
            SetupDiGetClassDevsW(
                Some(&self.class),
                None,
                None,
                SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
            )
        }?);
        let mut nodes = Vec::new();
        for index in 0..16384 {
            let mut info = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if let Err(error) = unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut info) } {
                if error.code() == ERROR_NO_MORE_ITEMS.to_hresult() {
                    return Ok((set, nodes));
                }
                return Err(error.into());
            }
            if property(&set, &info, SPDRP_HARDWAREID)?
                .iter()
                .any(|s| s.eq_ignore_ascii_case(self.hardware))
            {
                nodes.push(info);
            }
        }
        anyhow::bail!("{}", t().system.driver_device_list_too_long)
    }
    /// Only query PnP. An audio request must not scan the driver store.
    pub(crate) fn status(&self) -> Result<Status> {
        let (_set, nodes) = self.nodes()?;
        ensure!(
            nodes.len() <= 1,
            "{}",
            (t().system.driver_multiple_devices)(self.kind.label())
        );
        let Some(device) = nodes.first() else {
            return Ok(Status {
                label: t().system.driver_device_not_installed.into(),
                installed: false,
                removable: false,
                ready: false,
            });
        };
        let (mut flags, mut problem) = (CM_DEVNODE_STATUS_FLAGS(0), CM_PROB(0));
        let result = unsafe { CM_Get_DevNode_Status(&mut flags, &mut problem, device.DevInst, 0) };
        ensure!(
            result == CR_SUCCESS,
            "{}",
            (t().system.driver_status_read_failed)(&format!("{result:?}"))
        );
        let reason = unavailable_reason(flags, problem);
        Ok(Status {
            installed: true,
            removable: false,
            ready: reason.is_none(),
            label: reason.unwrap_or_else(|| t().system.install_ready.into()),
        })
    }
}

pub(crate) fn display_status(mut status: Status) -> Status {
    use super::super::display::virtual_driver::Driver;
    if status.ready && Driver::device_instance().is_err() {
        status.label = t().system.driver_display_interface_not_ready.into();
        status.ready = false;
    }
    status
}
