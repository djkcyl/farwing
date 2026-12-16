//! Tier 1: Native Windows CCD Monitor Specialization (`GET/SET_MONITOR_SPECIALIZATION`).
//!
//! Supported natively without registry edits on Windows 10/11 Enterprise and Pro for
//! Workstations (`isSpecializationAvailableForSystem == 1`). On Home / standard Pro
//! editions, `probe_target` reports `available_for_system == false` and callers fall
//! through cleanly to Tier 2 (if opted in) or Tier 3 (standard CCD disconnect).
use crate::platform::windows::display::topology::{Topology, native_luid};
use anyhow::{Result, ensure};
use std::mem::size_of;
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_MONITOR_SPECIALIZATION,
            DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_DEVICE_INFO_SET_MONITOR_SPECIALIZATION,
            DISPLAYCONFIG_GET_MONITOR_SPECIALIZATION,
            DISPLAYCONFIG_SET_MONITOR_SPECIALIZATION,
            DisplayConfigGetDeviceInfo,
            DisplayConfigSetDeviceInfo,
        },
        Foundation::LUID,
    },
    core::GUID,
};

const SPECIALIZATION_TYPE_GUID: GUID = GUID::from_u128(0x5e7b2c11_4f90_4a31_9b18_8e6201d4c301);
const SPECIALIZATION_SUBTYPE_GUID: GUID = GUID::from_u128(0x5e7b2c11_4f90_4a31_9b18_8e6201d4c302);
const SPECIALIZATION_APP_NAME: &str = "OpenUUYC";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SpecializationStatus {
    pub enabled: bool,
    pub available_for_monitor: bool,
    pub available_for_system: bool,
}

/// Probes whether a specific CCD display target supports Windows Monitor Specialization.
pub(crate) fn probe_target(adapter: u64, target_id: u32) -> Result<SpecializationStatus> {
    let mut info = DISPLAYCONFIG_GET_MONITOR_SPECIALIZATION {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_MONITOR_SPECIALIZATION,
            size: size_of::<DISPLAYCONFIG_GET_MONITOR_SPECIALIZATION>() as u32,
            adapterId: native_luid(adapter),
            id: target_id,
        },
        ..Default::default()
    };
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut info.header) };
    ensure!(status == 0, "读取显示器专用化状态失败：{status}");
    let bits = unsafe { info.Anonymous.value };
    Ok(SpecializationStatus {
        enabled: (bits & 0x1) != 0,
        available_for_monitor: (bits & 0x2) != 0,
        available_for_system: (bits & 0x4) != 0,
    })
}

/// Read-only system-wide capability check: returns true if the current Windows SKU
/// reports `isSpecializationAvailableForSystem == 1` on any physical monitor target.
pub(crate) fn probe_system_support() -> bool {
    let Ok(topology) = Topology::query(false) else {
        return false;
    };
    let Ok(targets) = topology.metadata() else {
        return false;
    };
    targets
        .iter()
        .filter(|t| t.available && t.virtual_provider.is_none())
        .any(|t| {
            probe_target(t.adapter, t.target)
                .map(|s| s.available_for_system)
                .unwrap_or(false)
        })
}

/// Enables or disables OS Monitor Specialization on a specific `(adapter, target_id)`.
pub(crate) fn set_specialization(adapter: u64, target_id: u32, enable: bool) -> Result<()> {
    set_specialization_luid(native_luid(adapter), target_id, enable)
}

fn set_specialization_luid(adapter: LUID, target_id: u32, enable: bool) -> Result<()> {
    let mut app_name = [0u16; 128];
    for (dst, src) in app_name
        .iter_mut()
        .zip(SPECIALIZATION_APP_NAME.encode_utf16())
    {
        *dst = src;
    }
    let mut info = DISPLAYCONFIG_SET_MONITOR_SPECIALIZATION {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_SET_MONITOR_SPECIALIZATION,
            size: size_of::<DISPLAYCONFIG_SET_MONITOR_SPECIALIZATION>() as u32,
            adapterId: adapter,
            id: target_id,
        },
        specializationType: SPECIALIZATION_TYPE_GUID,
        specializationSubType: SPECIALIZATION_SUBTYPE_GUID,
        specializationApplicationName: app_name,
        ..Default::default()
    };
    info.Anonymous.value = u32::from(enable);
    let status = unsafe { DisplayConfigSetDeviceInfo(&info.header) };
    ensure!(
        status == 0,
        "{}显示器专用化失败：{status}",
        if enable { "启用" } else { "关闭" }
    );
    Ok(())
}

/// Re-resolves a monitor by its stable `monitorDevicePath` identity (surviving adapter
/// LUID changes across reboots) and clears specialization if currently enabled.
pub(crate) fn disable_by_identity(identity: &str, fallback_adapter: u64, fallback_target: u32) -> Result<bool> {
    let normalized = identity.to_ascii_lowercase();
    if let Ok(targets) = Topology::query(false).and_then(|t| t.metadata())
        && let Some(found) = targets.into_iter().find(|t| t.identity == normalized)
    {
        if let Ok(status) = probe_target(found.adapter, found.target)
            && !status.enabled
        {
            return Ok(false);
        }
        set_specialization(found.adapter, found.target, false)?;
        return Ok(true);
    }
    // Fallback to last known `(adapter, target)` if target disappeared from QDC_ALL_PATHS.
    if fallback_adapter != 0
        && let Ok(status) = probe_target(fallback_adapter, fallback_target)
        && status.enabled
    {
        set_specialization(fallback_adapter, fallback_target, false)?;
        return Ok(true);
    }
    Ok(false)
}
