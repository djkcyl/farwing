//! Host-side zero-shell structured system snapshot & OpenUUYC host diagnostics (`OUMCP01`).

use crate::features::host::Lease;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
    TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::AF_INET;
use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::SystemInformation::{
    GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};

pub(crate) async fn handle_system_snapshot(
    include_processes: bool,
    include_ports: bool,
    lease: Lease,
) -> Result<Value> {
    crate::spawn_blocking_erased(move || {
        let hostname = std::env::var("COMPUTERNAME").unwrap_or_default();
        let username = std::env::var("USERNAME").unwrap_or_default();
        let uptime_secs = unsafe { GetTickCount64() } / 1000;
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        let memory = read_memory_info();
        let disks = read_disks();
        let screens: Vec<Value> = crate::features::host::capture::screens()
            .unwrap_or_default()
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "label": s.label(),
                    "width": s.width,
                    "height": s.height,
                    "fps": s.fps,
                    "dpi_scale": s.dpi_scale,
                    "primary": s.primary,
                })
            })
            .collect();

        let (proc_list, pid_to_name) = if include_processes || include_ports {
            read_processes()
        } else {
            (Vec::new(), HashMap::new())
        };

        let listening_ports = if include_ports {
            read_listening_tcp_ports(&pid_to_name)
        } else {
            Vec::new()
        };

        let mut payload = json!({
            "hostname": hostname,
            "username": username,
            "os": "Windows",
            "arch": std::env::consts::ARCH,
            "uptime_secs": uptime_secs,
            "logical_cpus": logical_cpus,
            "memory": memory,
            "disks": disks,
            "screens": screens,
            "openuuyc": build_openuuyc_info(&lease),
        });
        if include_processes {
            payload["processes"] = json!(proc_list);
        }
        if include_ports {
            payload["listening_tcp_ports"] = json!(listening_ports);
        }
        Ok(payload)
    })
    .await
    .context("系统快照采集线程中断")?
}

pub(crate) async fn handle_openuuyc_info(lease: Lease) -> Result<Value> {
    crate::spawn_blocking_erased(move || Ok(build_openuuyc_info(&lease)))
        .await
        .context("读取 OpenUUYC 宿主信息中断")?
}

fn build_openuuyc_info(lease: &Lease) -> Value {
    let resident_managed = crate::platform::windows::host_service::resident::is_owner()
        || crate::platform::windows::host_service::resident::managed();
    let virtual_display_installed =
        crate::platform::display::virtual_driver::Driver::device_instance().is_ok();
    let adapters: Vec<Value> =
        crate::platform::surface::D3D11SurfaceWriter::hardware_adapter_fingerprints()
            .unwrap_or_default()
            .into_iter()
            .map(|(vendor, device, name, _)| {
                json!({
                    "vendor_id": format!("0x{vendor:04x}"),
                    "device_id": format!("0x{device:04x}"),
                    "name": name,
                })
            })
            .collect();

    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "resident_service_managed": resident_managed,
        "virtual_display_driver_installed": virtual_display_installed,
        "is_assistance": lease.is_assistance(),
        "terminal_allowed": lease.terminal_access(),
        "terminal_admin_allowed": lease.terminal_admin_access(),
        "file_access_allowed": lease.file_access(),
        "clipboard_allowed": lease.clipboard_settings().enabled,
        "window_protection_active": lease.window_protection().is_some(),
        "assist_temp_exec": lease.assist_temp_exec(),
        "assist_temp_files": lease.assist_temp_files(),
        "gpu_adapters": adapters,
    })
}

fn read_memory_info() -> Value {
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() {
        json!({
            "load_pct": mem.dwMemoryLoad,
            "total_mb": mem.ullTotalPhys / (1024 * 1024),
            "available_mb": mem.ullAvailPhys / (1024 * 1024),
        })
    } else {
        json!({})
    }
}

fn read_disks() -> Vec<Value> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for bit in 0..26u32 {
        if (mask & (1 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        let root = format!("{letter}:\\");
        let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
        let dtype = unsafe { GetDriveTypeW(windows::core::PCWSTR(wide.as_ptr())) };
        // 3 = DRIVE_FIXED, 2 = DRIVE_REMOVABLE
        if dtype != 3 && dtype != 2 {
            continue;
        }
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut free_total = 0u64;
        if unsafe {
            GetDiskFreeSpaceExW(
                windows::core::PCWSTR(wide.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total),
                Some(&mut free_total),
            )
        }
        .is_ok()
        {
            out.push(json!({
                "drive": root,
                "kind": if dtype == 3 { "fixed" } else { "removable" },
                "total_gb": ((total as f64) / 1_073_741_824.0 * 10.0).round() / 10.0,
                "free_gb": ((free_avail as f64) / 1_073_741_824.0 * 10.0).round() / 10.0,
            }));
        }
    }
    out
}

fn read_processes() -> (Vec<Value>, HashMap<u32, String>) {
    let mut list = Vec::new();
    let mut map = HashMap::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return (list, map);
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe {
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = OsString::from_wide(&entry.szExeFile[..nul])
                    .to_string_lossy()
                    .into_owned();
                let pid = entry.th32ProcessID;
                map.insert(pid, name.clone());
                if list.len() < 200 {
                    list.push(json!({
                        "pid": pid,
                        "ppid": entry.th32ParentProcessID,
                        "threads": entry.cntThreads,
                        "name": name,
                    }));
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    (list, map)
}

fn read_listening_tcp_ports(pid_to_name: &HashMap<u32, String>) -> Vec<Value> {
    let mut size = 0u32;
    unsafe {
        let _ = GetExtendedTcpTable(
            None,
            &mut size,
            true,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
    }
    if size == 0 || size > 4 * 1024 * 1024 {
        return Vec::new();
    }
    let padded = (size as usize).saturating_add(4096);
    let mut words = vec![0u32; padded.div_ceil(4)];
    let mut buf_len = (words.len() * 4) as u32;
    let rc = unsafe {
        GetExtendedTcpTable(
            Some(words.as_mut_ptr() as *mut _),
            &mut buf_len,
            true,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if rc != 0 {
        return Vec::new();
    }
    let table = unsafe { &*(words.as_ptr() as *const MIB_TCPTABLE_OWNER_PID) };
    let max_fit = (words.len() * 4)
        .saturating_sub(std::mem::size_of::<u32>())
        / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    let count = (table.dwNumEntries as usize).min(max_fit).min(256);
    let rows = unsafe {
        std::slice::from_raw_parts(table.table.as_ptr() as *const MIB_TCPROW_OWNER_PID, count)
    };
    rows.iter()
        .map(|r| {
            let ip = std::net::Ipv4Addr::from(r.dwLocalAddr.to_ne_bytes());
            let port = u16::from_be((r.dwLocalPort & 0xFFFF) as u16);
            let pid = r.dwOwningPid;
            json!({
                "addr": ip.to_string(),
                "port": port,
                "pid": pid,
                "process": pid_to_name.get(&pid).cloned().unwrap_or_default(),
            })
        })
        .collect()
}
