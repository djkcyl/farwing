//! `Windows.Devices.Display.Core::DisplayManager` + `IDisplayDeviceInterop` + D3D11
//! direct scanout engine for isolated physical monitors (`SpecialPurpose` / `HeadMounted`).
//!
//! Runs on a dedicated MTA COM worker thread (`direct-display-scanout`) so all WinRT
//! `DisplayManager` / `DisplayDevice` / D3D11 COM objects remain thread-affine and are
//! deterministically torn down (releasing targets and closing `DisplayManager`) on stop.
use super::render::{DirectContent, render_bgra};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    ptr,
    sync::mpsc,
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::{
    Devices::Display::{
        Core::{
            DisplayAdapter, DisplayDevice, DisplayManager, DisplayManagerOptions,
            DisplayManagerPathsFailedOrInvalidatedEventArgs, DisplayManagerResult, DisplayModeInfo,
            DisplayModeQueryOptions, DisplayPrimaryDescription, DisplayScanout, DisplaySource,
            DisplayState, DisplayStateApplyOptions, DisplayStateFunctionalizeOptions,
            DisplayStateOperationStatus, DisplaySurface, DisplayTarget, DisplayTaskPool,
        },
        DisplayMonitorUsageKind,
    },
    Foundation::TypedEventHandler,
    Graphics::DirectX::{
        Direct3D11::Direct3DMultisampleDescription, DirectXColorSpace, DirectXPixelFormat,
    },
    Win32::{
        Foundation::{CloseHandle, GENERIC_ALL, HANDLE, LUID},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
                D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11Device1,
                ID3D11DeviceContext, ID3D11Query, ID3D11Texture2D,
            },
            Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1},
        },
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
            WinRT::Display::IDisplayDeviceInterop,
        },
    },
    core::{HSTRING, IInspectable, Interface},
};
use windows_collections::IIterable;

#[derive(Clone, Debug)]
pub(crate) struct TargetSelector {
    pub identity: String,
    pub adapter: u64,
    pub target: u32,
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct DirectDisplayTargetInfo {
    #[allow(dead_code)]
    pub device_interface_path: String,
    #[allow(dead_code)]
    pub adapter_luid: u64,
    #[allow(dead_code)]
    pub adapter_relative_id: u32,
    #[allow(dead_code)]
    pub connected: bool,
    pub usage_kind: i32,
}

enum ScanoutCmd {
    UpdateContent(DirectContent),
    Reacquire,
    Stop(mpsc::Sender<()>),
}

pub(crate) struct ScanoutHandle {
    tx: mpsc::Sender<ScanoutCmd>,
    worker: Option<JoinHandle<()>>,
    target_count: usize,
}

impl ScanoutHandle {
    pub(crate) fn start(
        selectors: Vec<TargetSelector>,
        initial_content: DirectContent,
        wait_timeout: Duration,
    ) -> Result<Self> {
        ensure!(!selectors.is_empty(), "没有可接管的物理显示目标");
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize>>(1);
        let worker_tx = tx.clone();
        let worker = std::thread::Builder::new()
            .name("direct-display-scanout".into())
            .spawn(move || {
                run_worker(
                    selectors,
                    initial_content,
                    wait_timeout,
                    worker_tx,
                    rx,
                    ready_tx,
                );
            })
            .context("创建直驱显示扫描输出线程失败")?;
        match ready_rx.recv() {
            Ok(Ok(count)) => Ok(Self {
                tx,
                worker: Some(worker),
                target_count: count,
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = worker.join();
                bail!("直驱显示扫描输出线程提前退出")
            }
        }
    }

    pub(crate) fn target_count(&self) -> usize {
        self.target_count
    }

    pub(crate) fn update_content(&self, content: DirectContent) {
        let _ = self.tx.send(ScanoutCmd::UpdateContent(content));
    }

    pub(crate) fn stop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let (ack_tx, ack_rx) = mpsc::channel();
            let _ = self.tx.send(ScanoutCmd::Stop(ack_tx));
            let _ = ack_rx.recv_timeout(Duration::from_secs(3));
            let _ = worker.join();
        }
    }
}

impl Drop for ScanoutHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ComGuard(bool);
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn init_com_mta() -> ComGuard {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // S_OK (0) or S_FALSE (1) both require a matching CoUninitialize; RPC_E_CHANGED_MODE does not.
    ComGuard(hr.is_ok())
}

fn adapter_luid_u64(adapter: &DisplayAdapter) -> Result<u64> {
    let id = adapter.Id()?;
    Ok((u64::from(id.HighPart as u32) << 32) | u64::from(id.LowPart))
}

/// Read-only enumeration of all `Windows.Devices.Display.Core::DisplayTarget` objects
/// visible to the current process, useful for capability probes and diagnostics.
#[cfg(test)]
pub(crate) fn enumerate_targets_readonly() -> Result<Vec<DirectDisplayTargetInfo>> {
    let _com = init_com_mta();
    let manager = DisplayManager::Create(DisplayManagerOptions::None)
        .context("创建 Windows DisplayManager 失败")?;
    let targets = manager
        .GetCurrentTargets()
        .context("枚举 DisplayManager 目标失败")?;
    let mut out = Vec::new();
    for target in targets {
        let path = target
            .DeviceInterfacePath()
            .map(|h| h.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let adapter_luid = target
            .Adapter()
            .and_then(|a| {
                let id = a.Id()?;
                Ok((u64::from(id.HighPart as u32) << 32) | u64::from(id.LowPart))
            })
            .unwrap_or(0);
        let adapter_relative_id = target.AdapterRelativeId().unwrap_or(0);
        let connected = target.IsConnected().unwrap_or(false);
        let usage_kind = target.UsageKind().map(|u| u.0).unwrap_or(-1);
        out.push(DirectDisplayTargetInfo {
            device_interface_path: path,
            adapter_luid,
            adapter_relative_id,
            connected,
            usage_kind,
        });
    }
    let _ = manager.Close();
    Ok(out)
}

struct AdapterRuntime {
    d3d_device1: ID3D11Device1,
    d3d_context: ID3D11DeviceContext,
    display_device: DisplayDevice,
    interop: IDisplayDeviceInterop,
}

struct ActiveTarget {
    target: DisplayTarget,
    adapter_luid: u64,
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    _source: DisplaySource,
    _surface: DisplaySurface,
    scanout: DisplayScanout,
    task_pool: DisplayTaskPool,
}

fn create_d3d11_for_luid(luid_u64: u64) -> Result<(ID3D11Device1, ID3D11DeviceContext)> {
    let target_luid = LUID {
        LowPart: luid_u64 as u32,
        HighPart: (luid_u64 >> 32) as i32,
    };
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("创建 DXGI Factory 失败")?;
    let mut matched: Option<IDXGIAdapter> = None;
    for index in 0..32u32 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        if let Ok(desc) = unsafe { adapter.GetDesc1() }
            && desc.AdapterLuid.LowPart == target_luid.LowPart
            && desc.AdapterLuid.HighPart == target_luid.HighPart
        {
            matched = Some(adapter.cast::<IDXGIAdapter>()?);
            break;
        }
    }
    let adapter = matched.context("未找到与直驱显示目标匹配的 DXGI 显卡适配器")?;
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .context("在目标显卡上创建 D3D11 直驱设备失败")?;
    let device = device.context("D3D11 设备为空")?;
    let context = context.context("D3D11 设备上下文为空")?;
    let device1: ID3D11Device1 = device.cast().context("获取 ID3D11Device1 接口失败")?;
    Ok((device1, context))
}

fn pick_best_mode(
    modes: &windows_collections::IVectorView<DisplayModeInfo>,
) -> Option<DisplayModeInfo> {
    let mut best: Option<(u64, i64, DisplayModeInfo)> = None;
    for mode in modes {
        let Ok(is_stereo) = mode.IsStereo() else {
            continue;
        };
        let Ok(is_interlaced) = mode.IsInterlaced() else {
            continue;
        };
        let Ok(fmt) = mode.SourcePixelFormat() else {
            continue;
        };
        if is_stereo || is_interlaced || fmt != DirectXPixelFormat::B8G8R8A8UIntNormalized {
            continue;
        }
        let Ok(res) = mode.SourceResolution() else {
            continue;
        };
        if res.Width <= 0 || res.Height <= 0 {
            continue;
        }
        let pixels = u64::from(res.Width as u32) * u64::from(res.Height as u32);
        let hz = mode
            .PresentationRate()
            .ok()
            .and_then(|r| {
                (r.VerticalSyncRate.Denominator != 0).then(|| {
                    f64::from(r.VerticalSyncRate.Numerator)
                        / f64::from(r.VerticalSyncRate.Denominator)
                })
            })
            .unwrap_or(60.0);
        // Prefer native resolution with a gentle, stable refresh rate near 60Hz.
        let hz_penalty = ((hz - 60.0).abs() * 100.0).round() as i64;
        let replace = match &best {
            None => true,
            Some((best_px, best_pen, _)) => {
                pixels > *best_px || (pixels == *best_px && hz_penalty < *best_pen)
            }
        };
        if replace {
            best = Some((pixels, hz_penalty, mode));
        }
    }
    best.map(|(_, _, m)| m)
}

fn wait_for_special_targets(
    manager: &DisplayManager,
    selectors: &[TargetSelector],
    timeout: Duration,
) -> Result<Vec<DisplayTarget>> {
    let deadline = Instant::now() + timeout;
    loop {
        let current = manager
            .GetCurrentTargets()
            .context("读取 DisplayManager 当前目标列表失败")?;
        let mut matched: Vec<DisplayTarget> = Vec::new();
        let mut observed_summary: Vec<String> = Vec::new();
        for target in current {
            let connected = target.IsConnected().unwrap_or(false);
            let usage = target
                .UsageKind()
                .unwrap_or(DisplayMonitorUsageKind::Standard);
            let path = target
                .DeviceInterfacePath()
                .map(|h| h.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let adapter_luid = target
                .Adapter()
                .ok()
                .and_then(|a| adapter_luid_u64(&a).ok())
                .unwrap_or(0);
            let rel_id = target.AdapterRelativeId().unwrap_or(0);
            let is_wanted = selectors.iter().any(|sel| {
                (!path.is_empty() && path == sel.identity)
                    || (adapter_luid == sel.adapter && rel_id == sel.target)
            });
            if !is_wanted {
                continue;
            }
            observed_summary.push(format!(
                "target={rel_id} connected={connected} usage={}",
                usage.0
            ));
            if connected
                && matches!(
                    usage,
                    DisplayMonitorUsageKind::SpecialPurpose | DisplayMonitorUsageKind::HeadMounted
                )
            {
                matched.push(target);
            }
        }
        if matched.len() >= selectors.len() {
            return Ok(matched);
        }
        if Instant::now() >= deadline {
            if !matched.is_empty() {
                return Ok(matched);
            }
            let detail = if observed_summary.is_empty() {
                "未发现匹配目标".to_owned()
            } else {
                observed_summary.join("; ")
            };
            bail!(
                "等待独立直驱显示目标超时（期望 {} 台，就绪 0 台；当前观测：{}）",
                selectors.len(),
                detail
            );
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn wait_for_gpu_upload(device: &ID3D11Device1, context: &ID3D11DeviceContext) {
    let desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    let mut query: Option<ID3D11Query> = None;
    if unsafe { device.CreateQuery(&desc, Some(&mut query)) }.is_err() {
        unsafe {
            context.Flush();
        }
        return;
    }
    let Some(query) = query else {
        unsafe {
            context.Flush();
        }
        return;
    };
    unsafe {
        context.End(&query);
        context.Flush();
    }
    let deadline = Instant::now() + Duration::from_millis(50);
    let mut done = 0u32;
    while Instant::now() < deadline {
        let hr = unsafe {
            context.GetData(
                &query,
                Some(&mut done as *mut u32 as *mut core::ffi::c_void),
                std::mem::size_of::<u32>() as u32,
                0,
            )
        };
        if hr.is_ok() && done != 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn present_content(
    adapters: &HashMap<u64, AdapterRuntime>,
    active_targets: &[ActiveTarget],
    content: &DirectContent,
) -> Result<()> {
    // Cache rendered buffers by `(width, height)` so identical dual monitors render once.
    let mut rendered: HashMap<(u32, u32), Vec<u8>> = HashMap::new();
    for item in active_targets {
        let Some(rt) = adapters.get(&item.adapter_luid) else {
            continue;
        };
        let pixels = match rendered.entry((item.width, item.height)) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(render_bgra(item.width, item.height, content)?)
            }
        };
        let row_pitch = item.width * 4;
        unsafe {
            rt.d3d_context.UpdateSubresource(
                &item.texture,
                0,
                None,
                pixels.as_ptr() as *const core::ffi::c_void,
                row_pitch,
                0,
            );
        }
        wait_for_gpu_upload(&rt.d3d_device1, &rt.d3d_context);
        let task = item
            .task_pool
            .CreateTask()
            .context("创建直驱扫描任务失败")?;
        task.SetScanout(&item.scanout)
            .context("绑定直驱扫描表面失败")?;
        let res = item
            .task_pool
            .TryExecuteTask(&task)
            .context("提交直驱扫描输出失败")?;
        tracing::debug!(
            width = item.width,
            height = item.height,
            present_status = ?res.PresentStatus(),
            source_status = ?res.SourceStatus(),
            "direct display scanout presented"
        );
    }
    Ok(())
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn setup_session(
    manager: &DisplayManager,
    selectors: &[TargetSelector],
    initial_content: &DirectContent,
    wait_timeout: Duration,
) -> Result<(
    DisplayState,
    HashMap<u64, AdapterRuntime>,
    Vec<ActiveTarget>,
)> {
    let targets = wait_for_special_targets(manager, selectors, wait_timeout)?;
    let iterable: IIterable<DisplayTarget> =
        targets.iter().cloned().map(Some).collect::<Vec<_>>().into();
    let acquire = manager
        .TryAcquireTargetsAndCreateEmptyState(&iterable)
        .context("请求独占直驱显示目标失败")?;
    let err_code = acquire.ErrorCode()?;
    ensure!(
        err_code == DisplayManagerResult::Success,
        "独占直驱显示目标被拒绝：{err_code:?} (hr={:?})",
        acquire.ExtendedErrorCode()
    );
    let state = acquire.State().context("直驱 DisplayState 为空")?;

    let mut chosen_dims: Vec<(DisplayTarget, u32, u32)> = Vec::with_capacity(targets.len());
    for target in &targets {
        let path = state
            .ConnectTarget(target)
            .context("连接直驱显示路径失败")?;
        let mut modes = path
            .FindModes(DisplayModeQueryOptions::OnlyPreferredResolution)
            .context("查询直驱首选显示模式失败")?;
        let mut picked = pick_best_mode(&modes);
        if picked.is_none() {
            modes = path
                .FindModes(DisplayModeQueryOptions::None)
                .context("查询直驱全部显示模式失败")?;
            picked = pick_best_mode(&modes);
        }
        let mode = picked.context("直驱物理显示器没有兼容的 BGRA 8-bit SDR 模式")?;
        let res = mode.SourceResolution()?;
        path.ApplyPropertiesFromMode(&mode)
            .context("应用直驱显示模式参数失败")?;
        chosen_dims.push((target.clone(), res.Width as u32, res.Height as u32));
    }

    let func = state
        .TryFunctionalize(DisplayStateFunctionalizeOptions::None)
        .context("校验直驱显示拓扑失败")?;
    ensure!(
        func.Status()? == DisplayStateOperationStatus::Success,
        "直驱显示拓扑校验失败：{:?} (hr={:?})",
        func.Status(),
        func.ExtendedErrorCode()
    );
    let apply = state
        .TryApply(DisplayStateApplyOptions::None)
        .context("应用直驱显示拓扑失败")?;
    ensure!(
        apply.Status()? == DisplayStateOperationStatus::Success,
        "应用直驱显示拓扑失败：{:?} (hr={:?})",
        apply.Status(),
        apply.ExtendedErrorCode()
    );

    let mut adapters: HashMap<u64, AdapterRuntime> = HashMap::new();
    let mut active_targets: Vec<ActiveTarget> = Vec::with_capacity(chosen_dims.len());
    for (target, width, height) in chosen_dims {
        let adapter = target.Adapter().context("读取直驱目标适配器失败")?;
        let adapter_luid = adapter_luid_u64(&adapter)?;
        if !adapters.contains_key(&adapter_luid) {
            let (d3d_device1, d3d_context) = create_d3d11_for_luid(adapter_luid)?;
            let display_device = manager
                .CreateDisplayDevice(&adapter)
                .context("创建 WinRT DisplayDevice 失败")?;
            let interop: IDisplayDeviceInterop = display_device
                .cast()
                .context("获取 IDisplayDeviceInterop 失败")?;
            adapters.insert(
                adapter_luid,
                AdapterRuntime {
                    d3d_device1,
                    d3d_context,
                    display_device,
                    interop,
                },
            );
        }
        let rt = adapters.get(&adapter_luid).unwrap();
        let source = rt
            .display_device
            .CreateScanoutSource(&target)
            .context("创建直驱扫描源失败")?;
        let primary_desc = DisplayPrimaryDescription::CreateInstance(
            width,
            height,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXColorSpace::RgbFullG22NoneP709,
            false,
            Direct3DMultisampleDescription {
                Count: 1,
                Quality: 0,
            },
        )
        .context("构造直驱主表面描述失败")?;
        let surface = rt
            .display_device
            .CreatePrimary(&target, &primary_desc)
            .context("创建直驱主扫描表面失败")?;
        let surface_insp: IInspectable = surface.cast()?;
        let shared_handle = HandleGuard(unsafe {
            rt.interop
                .CreateSharedHandle(&surface_insp, ptr::null(), GENERIC_ALL.0, &HSTRING::new())
                .context("导出直驱主表面共享句柄失败")?
        });
        let texture: ID3D11Texture2D = unsafe {
            rt.d3d_device1
                .OpenSharedResource1(shared_handle.0)
                .context("在 D3D11 中打开直驱共享主表面失败")?
        };
        let scanout = rt
            .display_device
            .CreateSimpleScanout(&source, &surface, 0, 1)
            .context("创建直驱 SimpleScanout 失败")?;
        let task_pool = rt
            .display_device
            .CreateTaskPool()
            .context("创建直驱 TaskPool 失败")?;
        active_targets.push(ActiveTarget {
            target,
            adapter_luid,
            width,
            height,
            texture,
            _source: source,
            _surface: surface,
            scanout,
            task_pool,
        });
    }

    present_content(&adapters, &active_targets, initial_content)?;
    Ok((state, adapters, active_targets))
}

fn release_active_session(
    manager: &DisplayManager,
    session: &mut Option<(
        DisplayState,
        HashMap<u64, AdapterRuntime>,
        Vec<ActiveTarget>,
    )>,
) {
    if let Some((state, adapters, active_targets)) = session.take() {
        let targets_to_release: Vec<DisplayTarget> =
            active_targets.iter().map(|t| t.target.clone()).collect();
        drop(active_targets);
        drop(adapters);
        drop(state);
        for target in targets_to_release {
            let _ = manager.ReleaseTarget(&target);
        }
    }
}

fn run_worker(
    selectors: Vec<TargetSelector>,
    initial_content: DirectContent,
    wait_timeout: Duration,
    tx: mpsc::Sender<ScanoutCmd>,
    rx: mpsc::Receiver<ScanoutCmd>,
    ready_tx: mpsc::SyncSender<Result<usize>>,
) {
    let _com = init_com_mta();
    let manager = match DisplayManager::Create(DisplayManagerOptions::None) {
        Ok(m) => m,
        Err(error) => {
            let _ = ready_tx.send(Err(anyhow::anyhow!("创建 DisplayManager 失败：{error}")));
            return;
        }
    };

    let invalidated_tx = tx.clone();
    let event_token = manager
        .PathsFailedOrInvalidated(&TypedEventHandler::<
            DisplayManager,
            DisplayManagerPathsFailedOrInvalidatedEventArgs,
        >::new(move |_, _| {
            let _ = invalidated_tx.send(ScanoutCmd::Reacquire);
            Ok(())
        }))
        .ok();
    let started = manager.Start().is_ok();

    let mut current_content = initial_content;
    let mut session = match setup_session(&manager, &selectors, &current_content, wait_timeout) {
        Ok(s) => Some(s),
        Err(error) => {
            if let Some(token) = event_token {
                let _ = manager.RemovePathsFailedOrInvalidated(token);
            }
            if started {
                let _ = manager.Stop();
            }
            let _ = manager.Close();
            let _ = ready_tx.send(Err(error));
            return;
        }
    };

    let count = session.as_ref().map_or(0, |(_, _, t)| t.len());
    let _ = ready_tx.send(Ok(count));

    let mut stop_ack = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            ScanoutCmd::UpdateContent(content) => {
                current_content = content;
                if let Some((_, adapters, active_targets)) = session.as_ref()
                    && let Err(error) = present_content(adapters, active_targets, &current_content)
                {
                    tracing::warn!(%error, "direct display scanout update failed");
                }
            }
            ScanoutCmd::Reacquire => {
                // Coalesce burst invalidation notifications.
                let mut stop_requested = None;
                while let Ok(next) = rx.try_recv() {
                    match next {
                        ScanoutCmd::UpdateContent(c) => current_content = c,
                        ScanoutCmd::Reacquire => {}
                        ScanoutCmd::Stop(ack) => {
                            stop_requested = Some(ack);
                            break;
                        }
                    }
                }
                if let Some(ack) = stop_requested {
                    stop_ack = Some(ack);
                    break;
                }
                tracing::info!("direct display paths invalidated; reacquiring isolated targets");
                release_active_session(&manager, &mut session);
                std::thread::sleep(Duration::from_millis(300));
                match setup_session(
                    &manager,
                    &selectors,
                    &current_content,
                    Duration::from_millis(2500),
                ) {
                    Ok(rebuilt) => {
                        tracing::info!(
                            targets = rebuilt.2.len(),
                            "direct display scanout reacquired after invalidation"
                        );
                        session = Some(rebuilt);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "direct display scanout reacquire failed");
                    }
                }
            }
            ScanoutCmd::Stop(ack) => {
                stop_ack = Some(ack);
                break;
            }
        }
    }

    // Explicitly release scanout resources, events, targets, and DisplayManager in strict order.
    if let Some(token) = event_token {
        let _ = manager.RemovePathsFailedOrInvalidated(token);
    }
    if started {
        let _ = manager.Stop();
    }
    release_active_session(&manager, &mut session);
    let _ = manager.Close();
    if let Some(ack) = stop_ack {
        let _ = ack.send(());
    }
}
