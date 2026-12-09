//! Private IOCTL contract of the Farwing Display driver. This adapter never installs drivers,
//! changes certificate trust, or removes devices by a display-name heuristic.
use super::topology::{luid, native_luid};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use std::{mem::size_of, ptr};
use uuid::Uuid;
use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::*,
        Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE},
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::IO::DeviceIoControl,
    },
    core::{GUID, PCWSTR},
};

const INTERFACE: GUID = GUID::from_u128(0x69880c84_6cd7_4d27_af14_a08bad62808c);
const fn ioctl(function: u32) -> u32 {
    (0x22 << 16) | (3 << 14) | (function << 2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Output {
    pub adapter: u64,
    pub target: u32,
}

struct DeviceSet(HDEVINFO);
impl Drop for DeviceSet {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}
pub(crate) const FALLBACK_ID: Uuid = Uuid::from_u128(0x65b02ee1_f206_41c8_8e3f_63b31949534f);
/// The display driver (protocol 1.1) and whether this handle pins the fallback.
pub(crate) struct Driver(HANDLE, std::cell::Cell<bool>);
// A host display owner serializes IOCTLs. The OS handle has no COM apartment.
unsafe impl Send for Driver {}
impl Drop for Driver {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[repr(C)]
#[derive(Default)]
struct Add {
    width: u32,
    height: u32,
    hz: u32,
    monitor: GUID,
    name: [u8; 14],
    serial: [u8; 14],
}
#[repr(C)]
#[derive(Default)]
struct Added {
    adapter: windows::Win32::Foundation::LUID,
    target: u32,
}
#[repr(C)]
#[derive(Default)]
struct Fallback {
    present: u32,
    users: u32,
    adapter: windows::Win32::Foundation::LUID,
    target: u32,
    width: u32,
    height: u32,
    hz: u32,
}
#[repr(C)]
#[derive(Default)]
pub(crate) struct Watchdog {
    pub timeout: u32,
    pub countdown: u32,
}

impl Driver {
    fn interface() -> Result<(Vec<u16>, String)> {
        let devices = DeviceSet(
            unsafe {
                SetupDiGetClassDevsW(
                    Some(&INTERFACE),
                    PCWSTR::null(),
                    None,
                    DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
                )
            }
            .context(t().system.driver_display_not_found)?,
        );
        let mut interface = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        unsafe { SetupDiEnumDeviceInterfaces(devices.0, None, &INTERFACE, 0, &mut interface) }
            .context(t().system.driver_display_not_running)?;
        let mut other = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        match unsafe { SetupDiEnumDeviceInterfaces(devices.0, None, &INTERFACE, 1, &mut other) } {
            Ok(()) => anyhow::bail!("{}", t().system.driver_display_multiple),
            Err(error)
                if error.code()
                    == windows::core::HRESULT::from_win32(
                        windows::Win32::Foundation::ERROR_NO_MORE_ITEMS.0,
                    ) =>
            {
                ()
            }
            Err(error) => return Err(error.into()),
        }
        let mut length = 0;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                devices.0,
                &interface,
                None,
                0,
                Some(&mut length),
                None,
            )
        };
        ensure!(
            (8..=65536).contains(&length),
            "{}",
            t().system.driver_invalid_interface_length
        );
        // u64 storage provides the alignment required by the platform detail structure.
        let mut storage = vec![0u64; (length as usize).div_ceil(8)];
        let detail = storage
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        let mut info = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        unsafe {
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            SetupDiGetDeviceInterfaceDetailW(
                devices.0,
                &interface,
                Some(detail),
                length,
                None,
                Some(&mut info),
            )?;
        }
        let path = unsafe { ptr::addr_of!((*detail).DevicePath).cast::<u16>() };
        let offset = path as usize - storage.as_ptr() as usize;
        let path = unsafe { std::slice::from_raw_parts(path, (length as usize - offset) / 2) };
        let end = path
            .iter()
            .position(|c| *c == 0)
            .context(t().system.driver_invalid_interface_path)?;
        let path = path[..=end].to_vec();
        let mut instance = [0u16; 512];
        unsafe { SetupDiGetDeviceInstanceIdW(devices.0, &info, Some(&mut instance), None) }?;
        let end = instance
            .iter()
            .position(|c| *c == 0)
            .context(t().system.driver_invalid_device_instance)?;
        Ok((
            path,
            String::from_utf16_lossy(&instance[..end]).to_ascii_lowercase(),
        ))
    }
    pub(crate) fn device_instance() -> Result<String> {
        Ok(Self::interface()?.1)
    }
    /// A handle to the driver as this process may open it.
    pub(crate) fn raw() -> Result<crate::platform::windows::host_service::pipe::Handle> {
        let (path, _) = Self::interface()?;
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .context(t().system.driver_display_open_failed)?;
        Ok(crate::platform::windows::host_service::pipe::Handle(handle))
    }
    pub(crate) fn open() -> Result<Self> {
        // DisplayMutation serializes topology/ownership changes across processes.
        // Read-only fallback inventory may coexist with the session's watchdog;
        // the driver also serializes its inventory and exempts only the singleton
        // fallback from expiry. A second handle does not acquire session ownership.
        // The background host gets its handle from the service.
        let handle = if crate::platform::windows::host_service::resident::is_owner() {
            crate::platform::windows::host_service::requests::device(
                crate::platform::windows::host_service::requests::Device::Display,
            )?
        } else {
            Self::raw()?
        };
        let driver = Self(handle.into_raw(), std::cell::Cell::new(false));
        let mut version = [0u8; 4];
        let returned = driver.control(0x8ff, &[], &mut version)?;
        ensure!(
            returned == version.len() && version == [1, 1, 0, 0],
            "{}",
            (t().system.driver_display_protocol_unsupported)(&format!("{version:?}"))
        );
        Ok(driver)
    }
    fn control(&self, command: u32, input: &[u8], output: &mut [u8]) -> Result<usize> {
        let mut returned = 0;
        unsafe {
            DeviceIoControl(
                self.0,
                ioctl(command),
                (!input.is_empty()).then_some(input.as_ptr().cast()),
                input.len() as u32,
                (!output.is_empty()).then_some(output.as_mut_ptr().cast()),
                output.len() as u32,
                Some(&mut returned),
                None,
            )
        }
        .context(t().system.driver_display_request_failed)?;
        ensure!(
            returned as usize <= output.len(),
            "{}",
            t().system.driver_reply_too_long
        );
        Ok(returned as usize)
    }
    pub(crate) fn add(&self, id: Uuid, width: u32, height: u32, hz: u32) -> Result<Output> {
        self.add_command(0x800, id, width, height, hz)
    }
    pub(crate) fn add_fallback(&self, width: u32, height: u32, hz: u32) -> Result<Output> {
        self.add_command(0x805, FALLBACK_ID, width, height, hz)
    }
    pub(crate) fn fallback(&self) -> Result<Option<Output>> {
        Ok(self.fallback_state()?.0)
    }
    pub(crate) fn pin_fallback(&self) -> Result<()> {
        self.control(0x806, &1u32.to_le_bytes(), &mut [])?;
        self.1.set(true);
        Ok(())
    }
    pub(crate) fn owns_fallback_pin(&self) -> bool {
        self.1.get()
    }
    pub(crate) fn fallback_state(&self) -> Result<(Option<Output>, u32)> {
        let mut result = Fallback::default();
        let buffer = unsafe {
            std::slice::from_raw_parts_mut(
                ptr::addr_of_mut!(result).cast::<u8>(),
                size_of::<Fallback>(),
            )
        };
        ensure!(
            self.control(0x804, &[], buffer)? == size_of::<Fallback>(),
            "{}",
            t().system.driver_fallback_state_missing
        );
        ensure!(
            result.present <= 1,
            "{}",
            t().system.driver_fallback_state_invalid
        );
        Ok((
            (result.present == 1).then_some(Output {
                adapter: luid(result.adapter),
                target: result.target,
            }),
            result.users,
        ))
    }
    fn add_command(
        &self,
        command: u32,
        id: Uuid,
        width: u32,
        height: u32,
        hz: u32,
    ) -> Result<Output> {
        // Windows would add it to the console session, out of this one.
        ensure!(
            !crate::platform::windows::host_service::process::remote_session(),
            "{}",
            t().features.screen_virtual_remote_session
        );
        ensure!(
            (2..=16384).contains(&width)
                && (2..=16384).contains(&height)
                && (1..=1000).contains(&hz),
            "{}",
            t().system.driver_invalid_display_mode
        );
        let mut request = Add {
            width,
            height,
            hz: hz * 1000,
            monitor: GUID::from_u128(id.as_u128()),
            ..Default::default()
        };
        request.name[..7].copy_from_slice(b"Farwing");
        let serial = id.simple().to_string();
        request.serial[..13].copy_from_slice(&serial.as_bytes()[..13]);
        // All ABI structures are fully initialized and have no uninitialized padding.
        let input = unsafe {
            std::slice::from_raw_parts(ptr::addr_of!(request).cast::<u8>(), size_of::<Add>())
        };
        let mut output = Added::default();
        let buffer = unsafe {
            std::slice::from_raw_parts_mut(
                ptr::addr_of_mut!(output).cast::<u8>(),
                size_of::<Added>(),
            )
        };
        ensure!(
            self.control(command, input, buffer)? == size_of::<Added>(),
            "{}",
            t().system.driver_display_target_missing
        );
        Ok(Output {
            adapter: luid(output.adapter),
            target: output.target,
        })
    }
    pub(crate) fn remove(&self, id: Uuid) -> Result<()> {
        let id = GUID::from_u128(id.as_u128());
        let input = unsafe {
            std::slice::from_raw_parts(ptr::addr_of!(id).cast::<u8>(), size_of::<GUID>())
        };
        self.control(0x801, input, &mut [])?;
        Ok(())
    }
    pub(crate) fn render_adapter(&self, adapter: u64) -> Result<()> {
        let adapter = native_luid(adapter);
        let input = unsafe {
            std::slice::from_raw_parts(ptr::addr_of!(adapter).cast::<u8>(), size_of_val(&adapter))
        };
        self.control(0x802, input, &mut [])?;
        Ok(())
    }
    pub(crate) fn watchdog(&self) -> Result<Watchdog> {
        let mut output = Watchdog::default();
        let buffer = unsafe {
            std::slice::from_raw_parts_mut(
                ptr::addr_of_mut!(output).cast::<u8>(),
                size_of::<Watchdog>(),
            )
        };
        ensure!(
            self.control(0x803, &[], buffer)? == size_of::<Watchdog>(),
            "{}",
            t().system.driver_watchdog_state_missing
        );
        Ok(output)
    }
    pub(crate) fn ping(&self) -> Result<()> {
        self.control(0x888, &[], &mut [])?;
        Ok(())
    }
}
