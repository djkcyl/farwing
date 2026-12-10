//! Private interface of the Farwing Input driver.
use anyhow::{Result, ensure};
use crate::i18n::t;
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{IO::*, Threading::*},
    },
    core::w,
};

const BEGIN: u32 = 0x22a000;
const SUBMIT: u32 = 0x22a004;
const RESET: u32 = 0x22a008;
const ALIVE: u32 = 0x22a00c;
pub(crate) const MAGIC: u32 = 0x4657494e; // "FWIN"
pub(crate) const VERSION: u32 = 1;

pub(crate) struct Device {
    handle: HANDLE,
    epoch: u64,
    sequence: u64,
    alive: std::time::Instant,
}
impl Device {
    pub fn open() -> Result<Option<Self>> {
        let handle = match unsafe {
            CreateFileW(
                w!(r"\\.\FarwingInput"),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        } {
            Ok(h) => h,
            Err(e)
                if e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                    || e.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        let mut device = Self {
            handle,
            epoch: rand::random::<u64>().max(1),
            sequence: 0,
            alive: std::time::Instant::now(),
        };
        let mut bytes = [0u8; 16];
        bytes[..4].copy_from_slice(&MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&VERSION.to_le_bytes());
        bytes[8..].copy_from_slice(&device.epoch.to_le_bytes());
        device.ioctl(BEGIN, &bytes)?;
        Ok(Some(device))
    }
    fn ioctl(&mut self, code: u32, bytes: &[u8]) -> Result<()> {
        let mut count = 0;
        let event = super::super::host_service::pipe::Handle(unsafe {
            CreateEventW(None, true, false, None)?
        });
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        unsafe {
            let result = DeviceIoControl(
                self.handle,
                code,
                Some(bytes.as_ptr().cast()),
                bytes.len() as u32,
                None,
                0,
                Some(&mut count),
                Some(&mut overlapped),
            );
            match result {
                Ok(()) => {}
                Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                    if WaitForSingleObject(event.0, 500) != WAIT_OBJECT_0 {
                        let _ = CancelIoEx(self.handle, Some(&overlapped));
                        let _ = GetOverlappedResult(self.handle, &overlapped, &mut count, true);
                        anyhow::bail!("{}", t().system.input_driver_timeout);
                    }
                    GetOverlappedResult(self.handle, &overlapped, &mut count, false)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
    pub fn report(&mut self, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() <= 256 && !data.is_empty(),
            "{}",
            t().system.input_hid_report_invalid
        );
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("{}", t().system.input_sequence_exhausted))?;
        let mut bytes = Vec::with_capacity(28 + data.len());
        bytes.extend(MAGIC.to_le_bytes());
        bytes.extend(VERSION.to_le_bytes());
        bytes.extend(self.epoch.to_le_bytes());
        bytes.extend(self.sequence.to_le_bytes());
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(data);
        self.ioctl(SUBMIT, &bytes)
    }
    pub fn reset(&mut self) -> Result<()> {
        self.ioctl(RESET, &self.epoch.to_le_bytes())
    }
    pub fn tick(&mut self) -> Result<()> {
        if self.alive.elapsed() >= std::time::Duration::from_millis(100) {
            self.ioctl(ALIVE, &self.epoch.to_le_bytes())?;
            self.alive = std::time::Instant::now();
        }
        Ok(())
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.reset();
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Whether the Farwing Input device is there, without opening it (it has
/// one owner at a time).
pub(crate) fn present() -> bool {
    let mut target = [0u16; 512];
    unsafe { QueryDosDeviceW(w!("FarwingInput"), Some(&mut target)) != 0 }
}

/// Ctrl+Alt+Del on the virtual keyboard, then every key up. Windows takes
/// it as the secure attention sequence, like a real keyboard's.
pub(crate) fn ctrl_alt_del(device: &mut Device) -> Result<()> {
    let mut report = [0u8; 33];
    report[0] = 1;
    // Left Ctrl, Left Alt, Delete (keyboard page).
    let pressed = (|| -> Result<()> {
        for usage in [0xe0u8, 0xe2, 0x4c] {
            report[1 + usize::from(usage) / 8] |= 1 << (usage % 8);
            device.report(&report)?;
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(())
    })();
    let mut released = [0u8; 33];
    released[0] = 1;
    let release = device.report(&released);
    pressed.and(release)
}

/// Bit of the driver's consumer report for a consumer-page usage.
pub(crate) fn consumer(usage: u32) -> Option<u8> {
    if usage >> 16 != 0x0c {
        return None;
    }
    Some(match usage & 0xffff {
        0xb5 => 0, // Next Track
        0xb6 => 1, // Previous Track
        0xcd => 2, // Play/Pause
        0xb7 => 3, // Stop
        0xe2 => 4, // Mute
        0xe9 => 5, // Volume Up
        0xea => 6, // Volume Down
        _ => return None,
    })
}

/// Bit of the driver's keyboard report (usages 0x04..=0xE7 of page 0x07).
pub(crate) fn keyboard(usage: u32) -> Option<u8> {
    if usage >> 16 != 0x07 {
        return None;
    }
    u8::try_from(usage & 0xffff)
        .ok()
        .filter(|id| (0x04..=0xe7).contains(id))
}
