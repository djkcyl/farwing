//! What the GPU and this process looked like when a graphics allocation failed.
//!
//! wgpu reports any refused allocation as "out of memory"; the driver's error
//! code does not say whether the GPU's memory was full or the process could
//! not get some other resource it needed. So the report records the memory of
//! every GPU and who holds it, this process's own wgpu allocations, and how
//! many files the process has open against its limit.
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// At most one report per this interval: a failing upload repeats every frame.
const REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// Open file descriptors of this process against its soft limit.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpenFiles {
    pub(crate) count: usize,
    pub(crate) limit: u64,
}

impl OpenFiles {
    /// Within a tenth of the limit: further opens are about to fail.
    pub(crate) fn exhausted(self) -> bool {
        self.count as u64 * 10 >= self.limit * 9
    }
}

pub(crate) fn open_files() -> Option<OpenFiles> {
    let count = std::fs::read_dir("/proc/self/fd").ok()?.count();
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid out-parameter for this call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    Some(OpenFiles {
        count,
        limit: limit.rlim_cur,
    })
}

/// Logs the GPU and process state on a background thread, at most once per
/// [`REPORT_INTERVAL`]. `cause` is the wgpu error being explained.
pub(crate) fn report(device: &wgpu::Device, cause: String) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|at| at.elapsed() < REPORT_INTERVAL) {
            return;
        }
        *last = Some(Instant::now());
    }
    // Taken here: once the thread runs, the failed frame may already be gone.
    let files = open_files();
    let allocator = device.generate_allocator_report();
    let spawned = std::thread::Builder::new()
        .name("gpu-report".into())
        .spawn(move || {
            const MIB: u64 = 1024 * 1024;
            let gpus = gpu_memory();
            tracing::warn!(
                cause,
                open_files = files.map(|f| f.count),
                open_files_limit = files.map(|f| f.limit),
                wgpu_allocated_mib = allocator.as_ref().map(|r| r.total_allocated_bytes / MIB),
                wgpu_reserved_mib = allocator.as_ref().map(|r| r.total_reserved_bytes / MIB),
                wgpu_blocks = allocator.as_ref().map(|r| r.blocks.len()),
                gpus = %if gpus.is_empty() { "无法读取".to_owned() } else { gpus.join("；") },
                "GPU 分配失败时的资源状况"
            );
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, ?files, "无法启动 GPU 资源报告线程");
    }
}

/// One line per GPU: memory in use and the processes holding the most.
fn gpu_memory() -> Vec<String> {
    let mut lines = nvml::describe().unwrap_or_default();
    lines.extend(amdgpu());
    lines
}

/// amdgpu publishes VRAM use in sysfs; NVIDIA cards are covered by NVML.
fn amdgpu() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let device = entry.path().join("device");
        let read = |file: &str| {
            std::fs::read_to_string(device.join(file))
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
        };
        if let (Some(used), Some(total)) = (read("mem_info_vram_used"), read("mem_info_vram_total"))
        {
            lines.push(format!(
                "{name} 显存已用 {}/{} MiB",
                used >> 20,
                total >> 20
            ));
        }
    }
    lines
}

fn process_name(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|name| name.trim().to_owned())
        .unwrap_or_else(|_| "?".to_owned())
}

/// NVML from `libnvidia-ml.so.1`, which ships with the NVIDIA driver; loaded
/// on the first report and kept.
mod nvml {
    use super::*;

    type Return = c_int;
    type Device = *mut c_void;
    const SUCCESS: Return = 0;
    /// `NVML_VALUE_NOT_AVAILABLE`: the driver does not account this process.
    const NOT_AVAILABLE: u64 = u64::MAX;
    const MAX_PROCESSES: usize = 64;
    const SHOWN_PROCESSES: usize = 6;

    #[repr(C)]
    #[derive(Default)]
    struct Memory {
        total: u64,
        free: u64,
        used: u64,
    }

    /// `nvmlMemory_v2_t`: `used` leaves out what the driver reserves, as
    /// `nvidia-smi` shows it; the v1 figure counts that reserve as used.
    #[repr(C)]
    #[derive(Default)]
    struct MemoryV2 {
        version: c_uint,
        total: u64,
        reserved: u64,
        free: u64,
        used: u64,
    }
    const MEMORY_V2: c_uint = std::mem::size_of::<MemoryV2>() as c_uint | (2 << 24);

    /// `nvmlProcessInfo_t` as the `_v3` process queries fill it.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcessInfo {
        pid: c_uint,
        used: u64,
        gpu_instance: c_uint,
        compute_instance: c_uint,
    }

    type Processes = unsafe extern "C" fn(Device, *mut c_uint, *mut ProcessInfo) -> Return;

    struct Api {
        _library: libloading::Library,
        device_count: unsafe extern "C" fn(*mut c_uint) -> Return,
        device_by_index: unsafe extern "C" fn(c_uint, *mut Device) -> Return,
        device_name: unsafe extern "C" fn(Device, *mut c_char, c_uint) -> Return,
        device_memory: unsafe extern "C" fn(Device, *mut Memory) -> Return,
        device_memory_v2: Option<unsafe extern "C" fn(Device, *mut MemoryV2) -> Return>,
        compute_processes: Option<Processes>,
        graphics_processes: Option<Processes>,
    }
    // SAFETY: NVML is thread-safe; the handles are plain function pointers.
    unsafe impl Send for Api {}
    unsafe impl Sync for Api {}

    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| match load() {
            Ok(api) => Some(api),
            Err(error) => {
                tracing::debug!(%error, "NVML unavailable");
                None
            }
        })
        .as_ref()
    }

    fn load() -> anyhow::Result<Api> {
        // SAFETY: loading the driver's NVML runs no initialization of ours;
        // each symbol is read with the signature its header declares.
        unsafe {
            let library = libloading::Library::new("libnvidia-ml.so.1")?;
            let init: libloading::Symbol<unsafe extern "C" fn() -> Return> =
                library.get(b"nvmlInit_v2\0")?;
            let status = init();
            anyhow::ensure!(status == SUCCESS, "nvmlInit_v2 returned {status}");
            let optional = |name: &[u8]| library.get::<Processes>(name).ok().map(|s| *s);
            Ok(Api {
                device_count: *library.get(b"nvmlDeviceGetCount_v2\0")?,
                device_by_index: *library.get(b"nvmlDeviceGetHandleByIndex_v2\0")?,
                device_name: *library.get(b"nvmlDeviceGetName\0")?,
                device_memory: *library.get(b"nvmlDeviceGetMemoryInfo\0")?,
                device_memory_v2: library
                    .get(b"nvmlDeviceGetMemoryInfo_v2\0")
                    .ok()
                    .map(|symbol| *symbol),
                compute_processes: optional(b"nvmlDeviceGetComputeRunningProcesses_v3\0"),
                graphics_processes: optional(b"nvmlDeviceGetGraphicsRunningProcesses_v3\0"),
                _library: library,
            })
        }
    }

    pub(super) fn describe() -> Option<Vec<String>> {
        let api = api()?;
        let mut count = 0;
        // SAFETY: valid out-parameter; NVML was initialized in `load`.
        if unsafe { (api.device_count)(&mut count) } != SUCCESS {
            return None;
        }
        Some((0..count).filter_map(|index| device(api, index)).collect())
    }

    fn device(api: &Api, index: c_uint) -> Option<String> {
        let mut handle: Device = std::ptr::null_mut();
        let mut name = [0 as c_char; 96];
        // SAFETY: every pointer is a live local of the size passed with it.
        let (used, total) = unsafe {
            if (api.device_by_index)(index, &mut handle) != SUCCESS {
                return None;
            }
            if (api.device_name)(handle, name.as_mut_ptr(), name.len() as c_uint) != SUCCESS {
                name[0] = 0;
            }
            let mut v2 = MemoryV2 {
                version: MEMORY_V2,
                ..Default::default()
            };
            let mut v1 = Memory::default();
            if api
                .device_memory_v2
                .is_some_and(|query| query(handle, &mut v2) == SUCCESS)
            {
                (v2.used, v2.total)
            } else if (api.device_memory)(handle, &mut v1) == SUCCESS {
                (v1.used, v1.total)
            } else {
                return None;
            }
        };
        // SAFETY: NVML writes a NUL-terminated name, or we cleared it.
        let name = unsafe { CStr::from_ptr(name.as_ptr()) }.to_string_lossy();
        let mut holders: Vec<(u32, u64)> = Vec::new();
        for query in [api.compute_processes, api.graphics_processes]
            .into_iter()
            .flatten()
        {
            for process in processes(query, handle) {
                match holders.iter_mut().find(|(pid, _)| *pid == process.pid) {
                    Some((_, used)) => *used = (*used).max(process.used),
                    None => holders.push((process.pid, process.used)),
                }
            }
        }
        holders.sort_by_key(|&(_, used)| std::cmp::Reverse(used));
        let shown: Vec<String> = holders
            .iter()
            .take(SHOWN_PROCESSES)
            .map(|&(pid, used)| {
                let used = if used == NOT_AVAILABLE {
                    "?".to_owned()
                } else {
                    format!("{} MiB", used >> 20)
                };
                format!("{}({pid}) {used}", process_name(pid))
            })
            .collect();
        Some(format!(
            "GPU{index} {name} 显存已用 {}/{} MiB：{}",
            used >> 20,
            total >> 20,
            if shown.is_empty() {
                "没有进程信息".to_owned()
            } else {
                shown.join("，")
            }
        ))
    }

    fn processes(query: Processes, device: Device) -> Vec<ProcessInfo> {
        let mut list = [ProcessInfo::default(); MAX_PROCESSES];
        let mut count = MAX_PROCESSES as c_uint;
        // SAFETY: `count` is the capacity of `list`; NVML writes at most that many.
        if unsafe { query(device, &mut count, list.as_mut_ptr()) } != SUCCESS {
            return Vec::new();
        }
        list[..(count as usize).min(MAX_PROCESSES)].to_vec()
    }
}

#[cfg(test)]
mod tests {
    /// Reads whatever GPUs the machine has; one without any reports nothing.
    #[test]
    fn gpu_memory_is_readable() {
        for line in super::gpu_memory() {
            eprintln!("{line}");
            assert!(line.contains("MiB"), "{line}");
        }
    }
}
