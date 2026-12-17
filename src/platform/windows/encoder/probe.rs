use super::{Encoder, Runtime};
use crate::platform::windows::capture::{EncodingAdapter, create_device};
use crate::platform::windows::format::{
    Backend, Capability, Codec, Color, Format, QualityTarget, Rate,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read as _;
use std::os::windows::io::AsRawHandle as _;
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::{
    Direct3D11::*,
    Dxgi::{Common::*, CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1},
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::core::Interface as _;

const SAMPLE_SIZE: (u32, u32) = (1280, 720);
/// Official 4.51 `StreamerCodecDetector.exe` hard child-process timeout (30s).
const CHILD_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// 1-frame IDR fast-exit (up to 3 frames only for drivers returning NEED_MORE_INPUT).
const MAX_PROBE_FRAMES: i64 = 3;
const PROBE_RESULT_PREFIX: &str = "OPENUUYC_PROBE_RESULT:";
const PROBE_DONE_SENTINEL: &str = "OPENUUYC_PROBE_DONE";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DISK_CACHE_SCHEMA: u32 = 1;

struct JobGuard(HANDLE);
impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn attach_kill_on_close_job(child: &std::process::Child) -> Option<JobGuard> {
    unsafe {
        let job = CreateJobObjectW(None, None).ok()?;
        let guard = JobGuard(job);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            guard.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
        .ok()?;
        let process = HANDLE(child.as_raw_handle());
        AssignProcessToJobObject(guard.0, process).ok()?;
        Some(guard)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct DiskCache {
    schema: u32,
    app_version: String,
    adapters: Vec<DiskAdapterEntry>,
}

#[derive(Serialize, Deserialize)]
struct DiskAdapterEntry {
    vendor: u32,
    name: String,
    driver_umd_version: i64,
    capabilities: Vec<WireCapability>,
}

fn disk_cache_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(local)
            .join("OpenUUYC")
            .join("encoder_probe_cache.json"),
    )
}

fn adapter_driver_version(luid: u64) -> Option<i64> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        for index in 0..64 {
            let Ok(adapter) = factory.EnumAdapters1(index) else {
                break;
            };
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let current = (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
                | u64::from(desc.AdapterLuid.LowPart);
            if current == luid {
                return adapter.CheckInterfaceSupport(&IDXGIDevice::IID).ok();
            }
        }
        None
    }
}

fn load_disk_cache() -> DiskCache {
    let Some(path) = disk_cache_path() else {
        return DiskCache::default();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return DiskCache::default();
    };
    let Ok(cache) = serde_json::from_slice::<DiskCache>(&bytes) else {
        return DiskCache::default();
    };
    if cache.schema != DISK_CACHE_SCHEMA || cache.app_version != env!("CARGO_PKG_VERSION") {
        return DiskCache::default();
    }
    cache
}

fn save_disk_cache(cache: &DiskCache) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let Some(path) = disk_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(cache) {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
        if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn lookup_disk_entry(
    cache: &DiskCache,
    adapter: &EncodingAdapter,
    driver_umd_version: i64,
) -> Option<Vec<Capability>> {
    let expected_backend = backend_for_vendor(adapter.vendor)?;
    let entry = cache.adapters.iter().find(|e| {
        e.vendor == adapter.vendor
            && e.name == adapter.name
            && e.driver_umd_version == driver_umd_version
    })?;
    let caps: Vec<Capability> = entry
        .capabilities
        .iter()
        .filter_map(|w| {
            let mut cap = WireCapability {
                adapter: adapter.luid,
                backend: w.backend,
                codec: w.codec,
                chroma: w.chroma,
                depth: w.depth,
                max_width: w.max_width,
                max_height: w.max_height,
            }
            .into_capability()?;
            if cap.backend != expected_backend {
                return None;
            }
            cap.adapter = adapter.luid;
            Some(cap)
        })
        .collect();
    (!caps.is_empty()).then_some(caps)
}

#[derive(Serialize, Deserialize)]
struct WireCapability {
    adapter: u64,
    backend: u8,
    codec: u8,
    chroma: u8,
    depth: u8,
    max_width: u32,
    max_height: u32,
}

impl WireCapability {
    fn from_capability(cap: &Capability) -> Self {
        Self {
            adapter: cap.adapter,
            backend: match cap.backend {
                Backend::Nvidia => 1,
                Backend::Amd => 2,
                Backend::Intel => 3,
                Backend::Software => 4,
            },
            codec: match cap.format.codec {
                Codec::H264 => 1,
                Codec::H265 => 2,
                Codec::Av1 => 3,
            },
            chroma: cap.format.chroma,
            depth: cap.format.depth,
            max_width: cap.maximum.0,
            max_height: cap.maximum.1,
        }
    }

    fn into_capability(self) -> Option<Capability> {
        let backend = match self.backend {
            1 => Backend::Nvidia,
            2 => Backend::Amd,
            3 => Backend::Intel,
            4 => Backend::Software,
            _ => return None,
        };
        let codec = match self.codec {
            1 => Codec::H264,
            2 => Codec::H265,
            3 => Codec::Av1,
            _ => return None,
        };
        let format = Format {
            codec,
            chroma: self.chroma,
            depth: self.depth,
        };
        if !format.valid()
            || !backend.accepts(format)
            || !(1..=16384).contains(&self.max_width)
            || !(1..=16384).contains(&self.max_height)
        {
            return None;
        }
        Some(Capability {
            adapter: self.adapter,
            backend,
            format,
            maximum: (self.max_width, self.max_height),
        })
    }
}

#[derive(Default)]
pub(crate) struct ProbeCache {
    hardware: HashMap<u64, AdapterProbes>,
    software: Option<Capability>,
}

struct AdapterProbes {
    adapter: EncodingAdapter,
    // Cache only verified output. If an adapter probe fails completely (0 HW caps,
    // crash, or timeout), `completed` stays false so the next connection retries.
    formats: HashMap<Format, Capability>,
    completed: bool,
}

fn formats(backend: Backend) -> impl Iterator<Item = Format> {
    [Codec::H264, Codec::H265, Codec::Av1]
        .into_iter()
        .flat_map(|codec| {
            [1, 3].into_iter().flat_map(move |chroma| {
                [8, 10].into_iter().map(move |depth| Format {
                    codec,
                    chroma,
                    depth,
                })
            })
        })
        .filter(move |&format| backend.accepts(format))
}

fn backend_for_vendor(vendor: u32) -> Option<Backend> {
    match vendor {
        0x10de => Some(Backend::Nvidia),
        0x1002 => Some(Backend::Amd),
        0x8086 => Some(Backend::Intel),
        _ => None,
    }
}

/// Entrypoint for the process-isolated `OpenUUYC probe-encoders` child worker.
pub(crate) fn run_worker(
    adapter: u64,
    vendor: u32,
    gpu_compatibility: bool,
    software: bool,
) -> Result<()> {
    let caps = probe_in_process(adapter, vendor, gpu_compatibility, software, || true)?;
    let wire: Vec<WireCapability> = caps.iter().map(WireCapability::from_capability).collect();
    let json = serde_json::to_string(&wire).context("序列化编码器探测结果")?;
    println!("{PROBE_RESULT_PREFIX}{json}");
    println!("{PROBE_DONE_SENTINEL}");
    Ok(())
}

fn probe_in_process(
    adapter: u64,
    vendor: u32,
    gpu_compatibility: bool,
    software: bool,
    is_active: impl Fn() -> bool,
) -> Result<Vec<Capability>> {
    let _runtime = Runtime::with_gpu_compatibility(gpu_compatibility)?;
    let mut capabilities = Vec::new();
    if software {
        ensure!(is_active(), "被控准备已取消");
        if let Ok((device, _)) = create_device(adapter)
            && let Ok(sample) = sample_texture(&device, false)
            && let Some(cap) = verify(
                &device,
                &sample,
                adapter,
                Backend::Software,
                Format::AVC,
                &is_active,
            )
        {
            capabilities.push(cap);
        }
        return Ok(capabilities);
    }
    let Some(backend) = backend_for_vendor(vendor) else {
        return Ok(capabilities);
    };
    let (device, _) = match create_device(adapter) {
        Ok(pair) => pair,
        Err(error) => {
            tracing::debug!(%error, adapter, "encoder adapter unavailable");
            return Ok(capabilities);
        }
    };
    let mut samples = [None, None];
    for format in formats(backend) {
        ensure!(is_active(), "被控准备已取消");
        let hdr = format.depth == 10;
        let sample = samples[usize::from(hdr)].get_or_insert_with(|| sample_texture(&device, hdr));
        let sample = match sample {
            Ok(sample) => sample,
            Err(error) => {
                tracing::debug!(%error, ?format, adapter, "encoder probe texture unavailable");
                continue;
            }
        };
        let capability = verify(&device, sample, adapter, backend, format, &is_active);
        if let Err(error) = unsafe { device.GetDeviceRemovedReason() } {
            capabilities.clear();
            tracing::warn!(%error, adapter, "encoder probe device lost");
            break;
        }
        if let Some(capability) = capability {
            capabilities.push(capability);
        } else {
            ensure!(is_active(), "被控准备已取消");
        }
    }
    Ok(capabilities)
}

enum ChildOutcome {
    Completed(Vec<Capability>),
    FailedOrCrashed,
    SpawnUnavailable,
}

fn parse_worker_output(stdout: &str) -> Option<Vec<Capability>> {
    let mut done = false;
    let mut result = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed == PROBE_DONE_SENTINEL {
            done = true;
        } else if let Some(json) = trimmed.strip_prefix(PROBE_RESULT_PREFIX) {
            let parsed: Vec<WireCapability> = serde_json::from_str(json).ok()?;
            result = Some(
                parsed
                    .into_iter()
                    .filter_map(WireCapability::into_capability)
                    .collect(),
            );
        }
    }
    if done { result } else { None }
}

fn can_spawn_self_worker() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    // Avoid spawning cargo's test harness binaries (under target/*/deps),
    // while allowing renamed OpenUUYC release/portable executables.
    let in_deps = exe
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n.eq_ignore_ascii_case("deps"));
    if in_deps { None } else { Some(exe) }
}

fn probe_isolated_child(
    adapter: u64,
    vendor: u32,
    gpu_compatibility: bool,
    software: bool,
    is_active: &impl Fn() -> bool,
) -> Result<ChildOutcome> {
    let Some(exe) = can_spawn_self_worker() else {
        return Ok(ChildOutcome::SpawnUnavailable);
    };
    let mut cmd = Command::new(exe);
    cmd.arg("probe-encoders")
        .arg("--adapter")
        .arg(adapter.to_string())
        .arg("--vendor")
        .arg(vendor.to_string());
    if gpu_compatibility {
        cmd.arg("--gpu-compatibility");
    }
    if software {
        cmd.arg("--software");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, adapter, software, "isolated encoder probe spawn failed; falling back to in-process");
            return Ok(ChildOutcome::SpawnUnavailable);
        }
    };
    let mut job = attach_kill_on_close_job(&child);

    let stdout_pipe = child.stdout.take();
    let reader = std::thread::Builder::new()
        .name("encoder-probe-io".into())
        .spawn(move || {
            let mut buf = String::new();
            if let Some(pipe) = stdout_pipe {
                let _ = pipe.take(1024 * 1024).read_to_string(&mut buf);
            }
            buf
        })
        .ok();

    let started = Instant::now();
    loop {
        if !is_active() {
            let _ = child.kill();
            drop(job.take());
            let _ = child.wait();
            if let Some(handle) = reader {
                let _ = handle.join();
            }
            anyhow::bail!("被控准备已取消");
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                drop(job.take());
                let output = reader.and_then(|h| h.join().ok()).unwrap_or_default();
                if status.success()
                    && let Some(caps) = parse_worker_output(&output)
                {
                    tracing::debug!(
                        adapter,
                        software,
                        count = caps.len(),
                        elapsed_ms = started.elapsed().as_millis(),
                        "isolated encoder probe completed"
                    );
                    return Ok(ChildOutcome::Completed(caps));
                }
                tracing::warn!(
                    adapter,
                    vendor,
                    software,
                    code = ?status.code(),
                    elapsed_ms = started.elapsed().as_millis(),
                    "isolated encoder probe exited abnormally; isolating driver fault"
                );
                return Ok(ChildOutcome::FailedOrCrashed);
            }
            Ok(None) => {
                if started.elapsed() >= CHILD_PROBE_TIMEOUT {
                    tracing::warn!(
                        adapter,
                        vendor,
                        software,
                        timeout_s = CHILD_PROBE_TIMEOUT.as_secs(),
                        "isolated encoder probe timed out; terminating worker"
                    );
                    let _ = child.kill();
                    drop(job.take());
                    let _ = child.wait();
                    if let Some(handle) = reader {
                        let _ = handle.join();
                    }
                    return Ok(ChildOutcome::FailedOrCrashed);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                tracing::warn!(%error, adapter, "isolated encoder probe wait failed");
                let _ = child.kill();
                drop(job.take());
                let _ = child.wait();
                if let Some(handle) = reader {
                    let _ = handle.join();
                }
                return Ok(ChildOutcome::FailedOrCrashed);
            }
        }
    }
}

impl ProbeCache {
    /// `_screen` is for Linux, which probes on a frame of the selected desktop;
    /// Windows probes every adapter with a synthetic texture.
    pub(crate) fn prepare(
        &mut self,
        _screen: &crate::platform::windows::capture::Screen,
        source_adapter: u64,
        render_adapter: u64,
        adapters: &[EncodingAdapter],
        gpu_compatibility: bool,
        is_active: impl Fn() -> bool,
    ) -> Result<Vec<Capability>> {
        self.hardware
            .retain(|_, cached| adapters.contains(&cached.adapter));
        let mut sorted = adapters.iter().collect::<Vec<_>>();
        sorted.sort_by_key(|adapter| adapter.luid != render_adapter);
        let mut probed = false;
        let mut disk_cache = load_disk_cache();
        let mut disk_dirty = false;
        let mut capabilities = Vec::new();
        for adapter in sorted {
            ensure!(is_active(), "被控准备已取消");
            let Some(_backend) = backend_for_vendor(adapter.vendor) else {
                continue;
            };
            if let Some(cached) = self.hardware.get(&adapter.luid)
                && cached.completed
            {
                capabilities.extend(cached.formats.values().cloned());
                continue;
            }
            let driver_ver = adapter_driver_version(adapter.luid);
            if let Some(ver) = driver_ver
                && let Some(disk_caps) = lookup_disk_entry(&disk_cache, adapter, ver)
            {
                tracing::info!(
                    adapter = adapter.luid,
                    name = %adapter.name,
                    driver_umd = ver,
                    count = disk_caps.len(),
                    "loaded host hardware encoder capabilities from persistent probe cache"
                );
                let entry = self
                    .hardware
                    .entry(adapter.luid)
                    .or_insert_with(|| AdapterProbes {
                        adapter: adapter.clone(),
                        formats: HashMap::new(),
                        completed: false,
                    });
                entry.formats.clear();
                for cap in &disk_caps {
                    entry.formats.insert(cap.format, cap.clone());
                }
                entry.completed = true;
                capabilities.extend(disk_caps);
                continue;
            }
            probed = true;
            let adapter_caps = match probe_isolated_child(
                adapter.luid,
                adapter.vendor,
                gpu_compatibility,
                false,
                &is_active,
            )? {
                ChildOutcome::Completed(caps) => caps,
                ChildOutcome::FailedOrCrashed => Vec::new(),
                ChildOutcome::SpawnUnavailable => probe_in_process(
                    adapter.luid,
                    adapter.vendor,
                    gpu_compatibility,
                    false,
                    &is_active,
                )?,
            };
            // Official 4.51 cache rule: only persist hardware cache when at least
            // one hardware encoder succeeded; never poison cache on full-HW failure.
            if !adapter_caps.is_empty() {
                let entry = self
                    .hardware
                    .entry(adapter.luid)
                    .or_insert_with(|| AdapterProbes {
                        adapter: adapter.clone(),
                        formats: HashMap::new(),
                        completed: false,
                    });
                entry.formats.clear();
                for cap in &adapter_caps {
                    entry.formats.insert(cap.format, cap.clone());
                }
                entry.completed = true;
                if let Some(ver) = driver_ver {
                    disk_cache.schema = DISK_CACHE_SCHEMA;
                    disk_cache.app_version = env!("CARGO_PKG_VERSION").into();
                    disk_cache
                        .adapters
                        .retain(|e| !(e.vendor == adapter.vendor && e.name == adapter.name));
                    disk_cache.adapters.push(DiskAdapterEntry {
                        vendor: adapter.vendor,
                        name: adapter.name.clone(),
                        driver_umd_version: ver,
                        capabilities: adapter_caps
                            .iter()
                            .map(WireCapability::from_capability)
                            .collect(),
                    });
                    disk_dirty = true;
                }
                capabilities.extend(adapter_caps);
            } else {
                self.hardware.remove(&adapter.luid);
            }
        }
        if disk_dirty {
            save_disk_cache(&disk_cache);
        }
        ensure!(is_active(), "被控准备已取消");
        if self.software.is_none() {
            probed = true;
            let sw_caps =
                match probe_isolated_child(source_adapter, 0, gpu_compatibility, true, &is_active)?
                {
                    ChildOutcome::Completed(caps) => caps,
                    ChildOutcome::FailedOrCrashed => Vec::new(),
                    ChildOutcome::SpawnUnavailable => {
                        probe_in_process(source_adapter, 0, gpu_compatibility, true, &is_active)?
                    }
                };
            self.software = sw_caps.into_iter().next();
        }
        if let Some(capability) = &self.software {
            capabilities.push(Capability {
                adapter: source_adapter,
                ..capability.clone()
            });
        }
        ensure!(!capabilities.is_empty(), "没有可用的视频编码器");
        tracing::info!(
            probed,
            capabilities = capabilities.len(),
            "host encoder capabilities ready"
        );
        Ok(capabilities)
    }
}

// Use the encoder's own device and the same RGB input formats as live capture.
fn sample_texture(device: &ID3D11Device, hdr: bool) -> Result<ID3D11Texture2D> {
    let mut texture = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: SAMPLE_SIZE.0,
                Height: SAMPLE_SIZE.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: if hdr {
                    DXGI_FORMAT_R16G16B16A16_FLOAT
                } else {
                    DXGI_FORMAT_B8G8R8A8_UNORM
                },
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            },
            None,
            Some(&mut texture),
        )?;
        let texture = texture.context("创建编码探测纹理")?;
        let mut target = None;
        device.CreateRenderTargetView(&texture, None, Some(&mut target))?;
        device.GetImmediateContext()?.ClearRenderTargetView(
            &target.context("创建编码探测视图")?,
            &[0.25, 0.5, 0.75, 1.0],
        );
        Ok(texture)
    }
}

fn verify(
    device: &ID3D11Device,
    sample: &ID3D11Texture2D,
    adapter: u64,
    backend: Backend,
    format: Format,
    is_active: impl Fn() -> bool,
) -> Option<Capability> {
    let result = (|| -> Result<Capability> {
        let rate = Rate {
            target: 2_000_000,
            peak: 2_000_000,
            fps: 30,
            observed_fps: 30,
            quality: 1,
            quality_target: QualityTarget {
                bitrate: 2_000_000,
                fps: 30,
            },
        };
        let mut encoder = if backend == Backend::Software {
            Encoder::software_format(device, SAMPLE_SIZE, format, rate)?
        } else {
            Encoder::hardware_format(
                device,
                backend,
                SAMPLE_SIZE,
                format,
                rate,
                if format.depth == 10 {
                    Color::Hdr
                } else {
                    Color::Sdr
                },
            )?
        };
        // Official 4.51 1-frame IDR verification (at most MAX_PROBE_FRAMES for
        // drivers that return NEED_MORE_INPUT on frame 0).
        for i in 0..MAX_PROBE_FRAMES {
            ensure!(is_active(), "被控准备已取消");
            let frames = encoder.encode(sample, i * 333333, true)?;
            if let Some(output) = frames.iter().find_map(|frame| {
                crate::media::video_format::parse_stream_format(format.codec.media(), &frame.data)
            }) {
                ensure!(
                    output.chroma_format_idc == format.chroma
                        && output.bit_depth_luma == format.depth
                        && output.bit_depth_chroma == format.depth
                        && (output.visible_width, output.visible_height) == SAMPLE_SIZE,
                    "编码器实际码流与请求格式不一致"
                );
                return Ok(Capability {
                    adapter,
                    backend,
                    format,
                    maximum: encoder.maximum_size(),
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        anyhow::bail!("编码器未输出可验证的序列头")
    })();
    match result {
        Ok(capability) => {
            tracing::debug!(
                ?capability,
                "host encoder capability verified from sequence header"
            );
            Some(capability)
        }
        Err(error) => {
            tracing::debug!(%error, adapter, ?backend, ?format, "host encoder capability rejected");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_worker_output_requires_done_sentinel() {
        let cap = Capability {
            adapter: 42,
            backend: Backend::Nvidia,
            format: Format {
                codec: Codec::H265,
                chroma: 1,
                depth: 10,
            },
            maximum: (3840, 2160),
        };
        let wire = vec![WireCapability::from_capability(&cap)];
        let json = serde_json::to_string(&wire).unwrap();

        let incomplete = format!("{PROBE_RESULT_PREFIX}{json}\n");
        assert!(parse_worker_output(&incomplete).is_none());

        let complete = format!("noise\n{PROBE_RESULT_PREFIX}{json}\n{PROBE_DONE_SENTINEL}\n");
        let parsed = parse_worker_output(&complete).expect("complete output should parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].adapter, 42);
        assert_eq!(parsed[0].backend, Backend::Nvidia);
        assert_eq!(parsed[0].format, cap.format);
        assert_eq!(parsed[0].maximum, (3840, 2160));
    }

    #[test]
    fn disk_cache_remaps_rebooted_luid_and_invalidates_on_driver_change() {
        let cap = Capability {
            adapter: 100,
            backend: Backend::Nvidia,
            format: Format::AVC,
            maximum: (4096, 4096),
        };
        let cache = DiskCache {
            schema: DISK_CACHE_SCHEMA,
            app_version: env!("CARGO_PKG_VERSION").into(),
            adapters: vec![DiskAdapterEntry {
                vendor: 0x10de,
                name: "RTX 5070 Ti".into(),
                driver_umd_version: 999,
                capabilities: vec![WireCapability::from_capability(&cap)],
            }],
        };
        let rebooted = EncodingAdapter {
            id: None,
            luid: 200,
            vendor: 0x10de,
            name: "RTX 5070 Ti".into(),
        };
        let hit = lookup_disk_entry(&cache, &rebooted, 999).expect("same driver should hit");
        assert_eq!(hit.len(), 1);
        assert_eq!(
            hit[0].adapter, 200,
            "cached LUID must remap to current boot LUID"
        );

        assert!(
            lookup_disk_entry(&cache, &rebooted, 1000).is_none(),
            "driver update must invalidate persistent probe cache"
        );

        let bad = WireCapability {
            adapter: 100,
            backend: 1,
            codec: 2,
            chroma: 2,
            depth: 4,
            max_width: 0,
            max_height: 99999,
        };
        assert!(bad.into_capability().is_none());
    }
}
