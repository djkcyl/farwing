//! Windows display inventory. Protocol screen IDs and virtual-device ownership
//! belong to the host; Windows source/target IDs never stand in for either.
use anyhow::{Context, Result, bail, ensure};
use crate::i18n::t;
use serde::{Deserialize, Serialize};
use std::mem::size_of;
use windows::{
    Win32::{
        Devices::Display::*,
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID},
        Graphics::Gdi::*,
    },
    core::PCWSTR,
};

/// CDS_TEST rejected the requested mode before any change was applied. Initial
/// preferences may retain the current mode; explicit runtime requests still fail.
#[derive(Debug)]
pub(crate) struct ModeTestRejected(pub i32);
impl std::fmt::Display for ModeTestRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&(t().system.display_mode_rejected)(self.0))
    }
}
impl std::error::Error for ModeTestRejected {}

pub(crate) const DPI_VALUES: [u32; 12] =
    [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mode {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Dpi {
    pub current: u32,
    pub recommended: u32,
    pub supported: Vec<u32>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VirtualProvider {
    /// Another product's virtual display: a software-enumerated adapter
    /// (`ROOT\` or `SWD\`, not a PCI, USB or VM device). Never owned,
    /// managed or counted as a display someone sees.
    Foreign,
    /// Reuse an attached OpenUUYC desktop without claiming its outputs.
    OpenUuyc,
    /// This client's own Farwing Display adapter.
    Farwing,
}

impl VirtualProvider {
    fn from_adapter_name(name: &str) -> Option<Self> {
        match name {
            "Farwing Virtual Display Adapter" => Some(Self::Farwing),
            "OpenUUYC Virtual Display Adapter" => Some(Self::OpenUuyc),
            _ => None,
        }
    }

    fn identify(
        identity: &str,
        adapter: &str,
        source: Option<&Self>,
        remote: bool,
    ) -> Option<Self> {
        // The monitor ID follows an indirect target even when Windows routes
        // it through a physical render adapter or reuses a GDI source.
        if identity.contains("#fwg0001#") {
            return Some(Self::Farwing);
        }
        if identity.contains("#ouy0001#") {
            return Some(Self::OpenUuyc);
        }
        if remote || remote_desktop_adapter(adapter) {
            return None;
        }
        let instance = adapter.trim_start_matches(r"\\?\").trim_start_matches(r"\??\");
        if instance.starts_with("root#openuuycdisplay#") {
            return Some(Self::OpenUuyc);
        }
        if instance.starts_with("root#farwingdisplay#") {
            return Some(Self::Farwing);
        }
        if adapter.is_empty() {
            return source.cloned();
        }
        software_adapter(adapter).then(|| source.cloned().unwrap_or(Self::Foreign))
    }
}

/// Whether the adapter at `path` (`DISPLAYCONFIG_ADAPTER_NAME`, lowercase)
/// is software-enumerated: a virtual display driver, not a graphics card,
/// USB display or a virtual machine's display.
fn software_adapter(path: &str) -> bool {
    let instance = path.trim_start_matches(r"\\?\").trim_start_matches(r"\??\");
    instance.starts_with("root#") || instance.starts_with("swd#")
}

/// Whether the adapter at `path` is Remote Desktop's own display: the
/// screen the remote user sees, never another product's virtual display.
fn remote_desktop_adapter(path: &str) -> bool {
    path.trim_start_matches(r"\\?\")
        .trim_start_matches(r"\??\")
        .starts_with("swd#remotedisplayenum#")
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct Target {
    pub identity: String,
    pub name: String,
    pub source: String,
    pub adapter: u64,
    pub adapter_path: String,
    pub target: u32,
    pub source_adapter: u64,
    pub source_id: u32,
    pub active: bool,
    pub available: bool,
    /// Native operations and session cleanup verify the actual driver/owner.
    pub virtual_provider: Option<VirtualProvider>,
    pub modes: Vec<Mode>,
    /// Driver-reported monitor preferred mode, oriented like the active desktop.
    /// Independent of the current source mode and supported-mode maximum.
    pub preferred_mode: Option<(u32, u32)>,
    pub dpi: Option<Dpi>,
    /// Windows can show HDR on it (read for this client's own virtual
    /// screens, the only ones the host switches).
    pub hdr_supported: bool,
}
pub(crate) struct Topology {
    pub paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    pub modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

/// Reading monitor names and every display mode is slow (one driver call per
/// mode), and the host reads its display inventory every second. While the
/// display configuration (`QueryDisplayConfig`, cheap) is unchanged, those
/// results are reused for at most this long.
pub(crate) const INVENTORY_REUSE: std::time::Duration = std::time::Duration::from_secs(10);
/// Results are kept this long for a session that starts while the
/// configuration is unchanged: it starts from them and its first periodic
/// read (within a second) replaces anything older than `INVENTORY_REUSE`.
pub(crate) const INVENTORY_KEEP: std::time::Duration = std::time::Duration::from_secs(600);

struct Reused<T> {
    signature: u64,
    at: std::time::Instant,
    value: T,
}
static METADATA_REUSE: std::sync::Mutex<Vec<Reused<Vec<Target>>>> =
    std::sync::Mutex::new(Vec::new());
static MODES_REUSE: std::sync::Mutex<Vec<Reused<(String, Vec<Mode>)>>> =
    std::sync::Mutex::new(Vec::new());

/// The cached value for `signature` that `matches`, if read within
/// `max_age`; otherwise `read` it and keep it.
fn reuse<T: Clone>(
    cache: &std::sync::Mutex<Vec<Reused<T>>>,
    signature: u64,
    now: std::time::Instant,
    max_age: std::time::Duration,
    matches: impl Fn(&T) -> bool,
    read: impl FnOnce() -> Result<T>,
) -> Result<T> {
    {
        let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|entry| now.saturating_duration_since(entry.at) < INVENTORY_KEEP);
        if let Some(entry) = entries.iter().find(|entry| {
            entry.signature == signature
                && now.saturating_duration_since(entry.at) < max_age
                && matches(&entry.value)
        }) {
            return Ok(entry.value.clone());
        }
    }
    let value = read()?;
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    entries.retain(|entry| !(entry.signature == signature && matches(&entry.value)));
    if entries.len() >= 8 {
        entries.remove(0);
    }
    entries.push(Reused {
        signature,
        at: now,
        value: value.clone(),
    });
    Ok(value)
}

#[cfg(feature = "host")]
pub(crate) use farwing_client_core::features::host::displays::{SavedTarget, SavedTopology};

pub(crate) fn luid(value: LUID) -> u64 {
    (u64::from(value.HighPart as u32) << 32) | u64::from(value.LowPart)
}
pub(crate) fn native_luid(value: u64) -> LUID {
    LUID {
        LowPart: value as u32,
        HighPart: (value >> 32) as i32,
    }
}
fn text(value: &[u16]) -> String {
    String::from_utf16_lossy(&value[..value.iter().position(|c| *c == 0).unwrap_or(value.len())])
}
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn virtual_sources() -> Vec<(String, VirtualProvider)> {
    // Identify only the known adapters by name, not EDID model names, arbitrary
    // "Virtual" names or other indirect-display providers.
    let mut sources = Vec::new();
    for index in 0.. {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(None, index, &mut device, 0) }.as_bool() {
            break;
        }
        if let Some(provider) = VirtualProvider::from_adapter_name(&text(&device.DeviceString)) {
            sources.push((text(&device.DeviceName), provider));
        }
    }
    sources
}

impl Topology {
    /// The monitor identity of a target the display driver reported. Windows
    /// may present an indirect display through its render adapter, under
    /// another adapter and target ID; every path has the same identity.
    pub(crate) fn identity_of(&self, adapter: u64, target: u32) -> Option<String> {
        self.paths
            .iter()
            .filter(|p| luid(p.targetInfo.adapterId) == adapter && p.targetInfo.id == target)
            .find_map(|p| target_identity(p).ok())
    }

    #[cfg(feature = "host")]
    pub(crate) fn snapshot(&self) -> Result<SavedTopology> {
        let mut result = SavedTopology::default();
        for path in &self.paths {
            if path.flags & DISPLAYCONFIG_PATH_ACTIVE == 0
                || !path.targetInfo.targetAvailable.as_bool()
            {
                continue;
            }
            let identity = target_identity(path)?;
            let mode = self
                .modes
                .get(unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize)
                .context(t().system.display_source_mode_missing)?;
            ensure!(
                mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
                "{}",
                t().system.display_source_mode_invalid
            );
            let source = unsafe { mode.Anonymous.sourceMode };
            let scan = self
                .modes
                .get(unsafe { path.targetInfo.Anonymous.modeInfoIdx } as usize)
                .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
                .map_or(path.targetInfo.scanLineOrdering.0, |m| unsafe {
                    m.Anonymous
                        .targetMode
                        .targetVideoSignalInfo
                        .scanLineOrdering
                        .0
                });
            ensure!((1..=3).contains(&scan), "{}", t().system.display_scan_order_missing);
            result.targets.push(SavedTarget {
                identity,
                source_group: format!(
                    "{:016X}/{}",
                    luid(path.sourceInfo.adapterId),
                    path.sourceInfo.id
                ),
                left: source.position.x,
                top: source.position.y,
                width: source.width,
                height: source.height,
                rotation: path.targetInfo.rotation.0,
                refresh_numerator: path.targetInfo.refreshRate.Numerator,
                refresh_denominator: path.targetInfo.refreshRate.Denominator,
                scan_line_ordering: scan,
            });
        }
        Ok(result)
    }
    pub(crate) fn query(active_only: bool) -> Result<Self> {
        let flags = if active_only {
            QDC_ONLY_ACTIVE_PATHS
        } else {
            QDC_ALL_PATHS
        };
        for _ in 0..3 {
            let (mut paths, mut modes) = (0, 0);
            let status = unsafe { GetDisplayConfigBufferSizes(flags, &mut paths, &mut modes) };
            ensure!(
                status == ERROR_SUCCESS,
                "{}",
                (t().system.display_topology_size_failed)(&status.0.to_string())
            );
            ensure!(
                paths <= 4096 && modes <= 16384,
                "{}",
                t().system.display_topology_too_large
            );
            let mut result = Self {
                paths: vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize],
                modes: vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize],
            };
            let status = unsafe {
                QueryDisplayConfig(
                    flags,
                    &mut paths,
                    result.paths.as_mut_ptr(),
                    &mut modes,
                    result.modes.as_mut_ptr(),
                    None,
                )
            };
            if status == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            ensure!(status != windows::Win32::Foundation::ERROR_ACCESS_DENIED, "{}", t().system.display_desktop_unavailable);
            ensure!(
                status == ERROR_SUCCESS,
                "{}",
                (t().system.display_topology_failed)(&status.0.to_string())
            );
            result.paths.truncate(paths as usize);
            result.modes.truncate(modes as usize);
            return Ok(result);
        }
        bail!("{}", t().system.display_topology_changing)
    }

    /// Identifies this display configuration: paths, sources, targets, their
    /// modes and availability.
    fn signature(&self) -> u64 {
        use std::hash::Hasher;
        fn bytes<T>(items: &[T]) -> &[u8] {
            // SAFETY: plain Win32 structs written by QueryDisplayConfig (or
            // zero-initialized); their bytes are only hashed.
            unsafe {
                std::slice::from_raw_parts(
                    items.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(items),
                )
            }
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hasher.write(bytes(&self.paths));
        hasher.write(bytes(&self.modes));
        hasher.finish()
    }

    pub(crate) fn targets(&self) -> Result<Vec<Target>> {
        self.targets_within(INVENTORY_REUSE)
    }

    /// [`Self::targets`] from results read within `max_age`.
    pub(crate) fn targets_within(&self, max_age: std::time::Duration) -> Result<Vec<Target>> {
        let signature = self.signature();
        let now = std::time::Instant::now();
        let mut targets = self.metadata_within(max_age)?;
        for target in &mut targets {
            if !target.source.is_empty() {
                let source = target.source.clone();
                target.modes = reuse(
                    &MODES_REUSE,
                    signature,
                    now,
                    max_age,
                    |(cached, _)| *cached == source,
                    || Ok((source.clone(), modes(&source)?)),
                )?
                .1;
            }
        }
        Ok(targets)
    }

    pub(crate) fn metadata(&self) -> Result<Vec<Target>> {
        self.metadata_within(INVENTORY_REUSE)
    }

    fn metadata_within(&self, max_age: std::time::Duration) -> Result<Vec<Target>> {
        let mut targets = reuse(
            &METADATA_REUSE,
            self.signature(),
            std::time::Instant::now(),
            max_age,
            |_| true,
            || self.read_metadata(),
        )?;
        // The scale can change without the configuration: read it each time.
        for target in &mut targets {
            if target.active {
                target.dpi = dpi(native_luid(target.source_adapter), target.source_id).ok();
            }
        }
        Ok(targets)
    }

    fn read_metadata(&self) -> Result<Vec<Target>> {
        let started = std::time::Instant::now();
        let mut targets: Vec<Target> = Vec::new();
        let virtual_sources = virtual_sources();
        // In a Remote Desktop session every screen is one the remote user sees.
        let remote = crate::platform::windows::desktop_state::remote_session();
        // All paths list every target once per source it could show: ask the
        // driver once per target (hundreds of paths, a few targets).
        let mut names = std::collections::HashMap::new();
        for path in &self.paths {
            // No monitor: nothing to name, and a driver can take tens of
            // milliseconds to say so (42 ms here for one empty iGPU port).
            if path.flags & DISPLAYCONFIG_PATH_ACTIVE == 0 && !path.targetInfo.targetAvailable.as_bool() {
                continue;
            }
            let (status, target) = *names
                .entry((luid(path.targetInfo.adapterId), path.targetInfo.id))
                .or_insert_with(|| {
                    let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                            adapterId: path.targetInfo.adapterId,
                            id: path.targetInfo.id,
                        },
                        ..Default::default()
                    };
                    let status = unsafe { DisplayConfigGetDeviceInfo(&mut target.header) };
                    (status, target)
                });
            if status != 0 {
                // Inactive QDC_ALL_PATHS candidates can have no monitor attached.
                ensure!(
                    path.flags & DISPLAYCONFIG_PATH_ACTIVE == 0,
                    "{}",
                    (t().system.display_monitor_identity_failed)(&status.to_string())
                );
                continue;
            }
            let identity = text(&target.monitorDevicePath).to_ascii_lowercase();
            if identity.is_empty() {
                continue;
            }
            let active = path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
            let available = path.targetInfo.targetAvailable.as_bool();
            if let Some(previous) = targets.iter().position(|t| t.identity == identity) {
                // One monitor, several paths: keep the active, else an available one.
                if (active, available) <= (targets[previous].active, targets[previous].available) {
                    continue;
                }
                targets.remove(previous);
            }
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            let source = if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } == 0 {
                text(&source.viewGdiDeviceName)
            } else {
                String::new()
            };
            let mut adapter = DISPLAYCONFIG_ADAPTER_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
                    size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: 0,
                },
                ..Default::default()
            };
            let adapter_path = if unsafe { DisplayConfigGetDeviceInfo(&mut adapter.header) } == 0 {
                text(&adapter.adapterDevicePath).to_ascii_lowercase()
            } else {
                String::new()
            };
            let virtual_provider = VirtualProvider::identify(
                &identity,
                &adapter_path,
                virtual_sources.iter().find(|(name, _)| name == &source).map(|(_, p)| p),
                remote,
            );
            targets.push(Target {
                identity,
                name: text(&target.monitorFriendlyDeviceName),
                modes: Vec::new(),
                preferred_mode: active.then(|| preferred_mode(path)).flatten(),
                dpi: if active {
                    dpi(path.sourceInfo.adapterId, path.sourceInfo.id).ok()
                } else {
                    None
                },
                source,
                adapter: luid(path.targetInfo.adapterId),
                adapter_path,
                target: path.targetInfo.id,
                source_adapter: luid(path.sourceInfo.adapterId),
                source_id: path.sourceInfo.id,
                active,
                available,
                hdr_supported: active
                    && virtual_provider == Some(VirtualProvider::Farwing)
                    && hdr_supported(path.targetInfo.adapterId, path.targetInfo.id),
                virtual_provider,
            });
        }
        tracing::debug!(
            paths = self.paths.len(),
            targets = names.len(),
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "display metadata read"
        );
        Ok(targets)
    }
}

fn preferred_mode(path: &DISPLAYCONFIG_PATH_INFO) -> Option<(u32, u32)> {
    let mut preferred = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
            size: size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut preferred.header) } != 0
        || !(1..=16384).contains(&preferred.width)
        || !(1..=16384).contains(&preferred.height)
    {
        return None;
    }
    Some(
        if matches!(
            path.targetInfo.rotation,
            DISPLAYCONFIG_ROTATION_ROTATE90 | DISPLAYCONFIG_ROTATION_ROTATE270
        ) {
            (preferred.height, preferred.width)
        } else {
            (preferred.width, preferred.height)
        },
    )
}

fn target_identity(path: &DISPLAYCONFIG_PATH_INFO) -> Result<String> {
    let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut target.header) };
    ensure!(
        status == 0,
        "{}",
        (t().system.display_target_identity_failed)(&status.to_string())
    );
    let identity = text(&target.monitorDevicePath).to_ascii_lowercase();
    ensure!(!identity.is_empty(), "{}", t().system.display_target_identity_empty);
    Ok(identity)
}

#[cfg(feature = "host")]
impl Topology {
    /// Rebind saved monitor identities to current Windows IDs. Removed monitors
    /// are returned to the caller; their old integer target IDs are never reused.
    pub(crate) fn apply(layout: &SavedTopology) -> Result<Vec<String>> {
        use std::collections::{HashMap, HashSet};
        ensure!(
            !layout.targets.is_empty() && layout.targets.len() <= 64,
            "{}",
            t().system.display_layout_invalid
        );
        let inventory = Topology::query(false)?;
        let current = Topology::query(true)?;
        let mut candidates = Vec::new();
        for path in current.paths.iter().copied().chain(inventory.paths) {
            if path.targetInfo.targetAvailable.as_bool() {
                if let Ok(identity) = target_identity(&path) {
                    candidates.push((identity, path));
                }
            }
        }
        let mut paths = Vec::new();
        let mut modes = Vec::new();
        let mut groups = HashMap::new();
        let mut used_sources = HashSet::new();
        let mut seen_targets = HashSet::new();
        let mut missing = Vec::new();
        for saved in &layout.targets {
            ensure!(
                seen_targets.insert(&saved.identity),
                "{}",
                t().system.display_layout_duplicate_target
            );
            ensure!(
                (1..=16384).contains(&saved.width)
                    && (1..=16384).contains(&saved.height)
                    && (1..=4).contains(&saved.rotation)
                    && (1..=3).contains(&saved.scan_line_ordering)
                    && saved.refresh_denominator != 0,
                "{}",
                t().system.display_saved_mode_invalid
            );
            let group = groups.get(&saved.source_group).copied();
            let candidate = candidates
                .iter()
                .filter(|(identity, _)| identity == &saved.identity)
                .filter(|(_, p)| {
                    let key = (luid(p.sourceInfo.adapterId), p.sourceInfo.id);
                    group.map_or(!used_sources.contains(&key), |(g, _)| g == key)
                })
                .min_by_key(|(_, p)| p.flags & DISPLAYCONFIG_PATH_ACTIVE == 0);
            let Some((_, candidate)) = candidate else {
                missing.push(saved.identity.clone());
                continue;
            };
            let mut path = *candidate;
            let source_key = (luid(path.sourceInfo.adapterId), path.sourceInfo.id);
            let index = if let Some((_, index)) = group {
                index
            } else {
                let index = modes.len() as u32;
                modes.push(DISPLAYCONFIG_MODE_INFO {
                    infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
                    id: path.sourceInfo.id,
                    adapterId: path.sourceInfo.adapterId,
                    Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
                        sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                            width: saved.width,
                            height: saved.height,
                            pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                            position: windows::Win32::Foundation::POINTL {
                                x: saved.left,
                                y: saved.top,
                            },
                        },
                    },
                });
                groups.insert(saved.source_group.clone(), (source_key, index));
                used_sources.insert(source_key);
                index
            };
            path.flags = DISPLAYCONFIG_PATH_ACTIVE;
            path.sourceInfo.Anonymous.modeInfoIdx = index;
            path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            // Preserve complete timings for unchanged active targets. Inactive
            // possibilities returned by QDC_ALL_PATHS are not a substitute for
            // the active path's target-mode/scan/scaling metadata.
            if let Some(active) = current.paths.iter().find(|active| {
                active.targetInfo.adapterId == path.targetInfo.adapterId
                    && active.targetInfo.id == path.targetInfo.id
                    && active.sourceInfo.adapterId == path.sourceInfo.adapterId
                    && active.sourceInfo.id == path.sourceInfo.id
            }) {
                path.targetInfo.scaling = active.targetInfo.scaling;
                path.targetInfo.scanLineOrdering = active.targetInfo.scanLineOrdering;
                if let Some(source) = current
                    .modes
                    .get(unsafe { active.sourceInfo.Anonymous.modeInfoIdx } as usize)
                    && source.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                {
                    let source = unsafe { source.Anonymous.sourceMode };
                    let rate = active.targetInfo.refreshRate;
                    if source.width == saved.width
                        && source.height == saved.height
                        && active.targetInfo.rotation.0 == saved.rotation
                        && u64::from(rate.Numerator) * u64::from(saved.refresh_denominator)
                            == u64::from(saved.refresh_numerator) * u64::from(rate.Denominator)
                    {
                        if let Some(target) = current
                            .modes
                            .get(unsafe { active.targetInfo.Anonymous.modeInfoIdx } as usize)
                            && target.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
                        {
                            path.targetInfo.Anonymous.modeInfoIdx = modes.len() as u32;
                            modes.push(*target);
                        }
                    }
                }
            }
            if path.targetInfo.scaling.0 == 0 {
                path.targetInfo.scaling = DISPLAYCONFIG_SCALING_PREFERRED;
            }
            path.targetInfo.rotation = DISPLAYCONFIG_ROTATION(saved.rotation);
            path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
                Numerator: saved.refresh_numerator,
                Denominator: saved.refresh_denominator,
            };
            // UNSPECIFIED is valid only together with a zero/zero refresh rate.
            // Restoring an explicit refresh rate also restores its scan order.
            path.targetInfo.scanLineOrdering =
                DISPLAYCONFIG_SCANLINE_ORDERING(saved.scan_line_ordering);
            paths.push(path);
        }
        ensure!(!paths.is_empty(), "{}", t().system.display_targets_unavailable);
        let flags = SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
        let status = unsafe { SetDisplayConfig(Some(&paths), Some(&modes), flags | SDC_VALIDATE) };
        // Windows refuses display changes from a desktop that isn't shown:
        // the background host has its service make them there.
        if status == windows::Win32::Foundation::ERROR_ACCESS_DENIED.0 as i32
            && super::secure::delegate(super::secure::Job::Layout(layout.clone()))?
        {
            return Ok(missing);
        }
        ensure!(
            status != windows::Win32::Foundation::ERROR_ACCESS_DENIED.0 as i32,
            "{}",
            t().system.display_desktop_unavailable
        );
        ensure!(
            status == 0,
            "{}",
            (t().system.display_layout_rejected)(&status.to_string())
        );
        let status = unsafe {
            SetDisplayConfig(
                Some(&paths),
                Some(&modes),
                flags | SDC_APPLY | SDC_SAVE_TO_DATABASE,
            )
        };
        ensure!(
            status == 0,
            "{}",
            (t().system.display_layout_apply_failed)(&status.to_string())
        );
        Ok(missing)
    }
}

pub(crate) fn modes(source: &str) -> Result<Vec<Mode>> {
    let source = wide(source);
    let mut result = Vec::new();
    for index in 0..16384 {
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(source.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool()
        {
            return Ok(result);
        }
        if mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 || mode.dmDisplayFrequency <= 1 {
            continue;
        }
        let mode = Mode {
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            hz: mode.dmDisplayFrequency,
        };
        if !result.contains(&mode) {
            result.push(mode);
        }
    }
    bail!("{}", t().system.display_mode_list_too_large)
}

#[repr(C)]
#[derive(Default)]
struct GetDpi {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    minimum: i32,
    current: i32,
    maximum: i32,
}
#[repr(C)]
#[derive(Default)]
struct SetDpi {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    relative: i32,
}

fn dpi_raw(adapter: LUID, id: u32) -> Result<GetDpi> {
    let mut value = GetDpi {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-3),
            size: size_of::<GetDpi>() as u32,
            adapterId: adapter,
            id,
        },
        ..Default::default()
    };
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut value.header) };
    ensure!(
        status == 0,
        "{}",
        (t().system.display_dpi_range_failed)(&status.to_string())
    );
    ensure!(
        value.minimum <= 0
            && value.maximum >= 0
            && (value.minimum..=value.maximum).contains(&value.current),
        "{}",
        t().system.display_dpi_range_invalid
    );
    Ok(value)
}
fn dpi(adapter: LUID, id: u32) -> Result<Dpi> {
    let value = dpi_raw(adapter, id)?;
    let base = value
        .minimum
        .checked_neg()
        .context(t().system.display_dpi_recommended_index_invalid)?;
    let current = base
        .checked_add(value.current)
        .context(t().system.display_dpi_current_index_invalid)?;
    let last = base
        .checked_add(value.maximum)
        .context(t().system.display_dpi_maximum_index_invalid)?;
    let recommended = *DPI_VALUES
        .get(base as usize)
        .context(t().system.display_dpi_recommended_unknown)?;
    let current = *DPI_VALUES
        .get(current as usize)
        .context(t().system.display_dpi_current_unknown)?;
    ensure!(last >= 0, "{}", t().system.display_dpi_maximum_invalid);
    Ok(Dpi {
        current,
        recommended,
        supported: DPI_VALUES[..=(last as usize).min(DPI_VALUES.len() - 1)].to_vec(),
    })
}

// Display configuration requests for HDR. Windows 11 24H2 tells HDR apart
// from wide colour (types 15 and 16, not in the bindings yet); before it,
// advanced colour (types 9 and 10) is HDR.
const GET_ADVANCED_COLOR_INFO: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(9);
const SET_ADVANCED_COLOR_STATE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(10);
const GET_ADVANCED_COLOR_INFO_2: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(15);
const SET_HDR_STATE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(16);

/// `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO(_2)`: flags, encoding, bits and
/// (type 15) the active colour mode.
#[repr(C)]
struct ColorInfo {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    flags: u32,
    encoding: i32,
    bits: u32,
    mode: i32,
}
/// `DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE` / `DISPLAYCONFIG_SET_HDR_STATE`.
#[repr(C)]
struct ColorState {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    enable: u32,
}

fn color_header<T>(kind: DISPLAYCONFIG_DEVICE_INFO_TYPE, adapter: LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: std::mem::size_of::<T>() as u32,
        adapterId: adapter,
        id,
    }
}

fn hdr_supported(adapter: LUID, id: u32) -> bool {
    let mut info = ColorInfo {
        header: color_header::<ColorInfo>(GET_ADVANCED_COLOR_INFO_2, adapter, id),
        flags: 0,
        encoding: 0,
        bits: 0,
        mode: 0,
    };
    // highDynamicRangeSupported (bit 4).
    if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } == 0 {
        return info.flags & (1 << 4) != 0;
    }
    info.header = color_header::<ColorInfo>(GET_ADVANCED_COLOR_INFO, adapter, id);
    info.header.size -= std::mem::size_of::<i32>() as u32;
    // advancedColorSupported (bit 0).
    unsafe { DisplayConfigGetDeviceInfo(&mut info.header) == 0 && info.flags & 1 != 0 }
}

/// Turns HDR on or off on this client's own virtual screen `identity`.
/// `false` when it isn't one, or Windows can't show HDR on it.
#[cfg(feature = "host")]
pub(crate) fn set_virtual_hdr(identity: &str, enable: bool) -> Result<bool> {
    let Some(target) = Topology::query(false)?
        .metadata()?
        .into_iter()
        .find(|t| t.identity == identity && t.available && t.active)
    else {
        return Ok(false);
    };
    if target.virtual_provider != Some(VirtualProvider::Farwing) || (enable && !target.hdr_supported) {
        return Ok(false);
    }
    let adapter = native_luid(target.adapter);
    let mut state = ColorState {
        header: color_header::<ColorState>(SET_HDR_STATE, adapter, target.target),
        enable: u32::from(enable),
    };
    let mut status = unsafe { DisplayConfigSetDeviceInfo(&state.header) };
    if status != 0 {
        state.header.r#type = SET_ADVANCED_COLOR_STATE;
        status = unsafe { DisplayConfigSetDeviceInfo(&state.header) };
    }
    if status == windows::Win32::Foundation::ERROR_ACCESS_DENIED.0 as i32
        && super::secure::delegate(super::secure::Job::Hdr {
            identity: identity.to_owned(),
            enable,
        })?
    {
        return Ok(true);
    }
    ensure!(
        status != windows::Win32::Foundation::ERROR_ACCESS_DENIED.0 as i32,
        "{}",
        t().system.display_desktop_unavailable
    );
    ensure!(status == 0, "{}", (t().system.display_hdr_failed)(&status.to_string()));
    Ok(true)
}

#[cfg(feature = "host")]
impl Target {
    pub(crate) fn revalidate(&self) -> Result<Self> {
        Topology::query(false)?
            .metadata()?
            .into_iter()
            .find(|t| t.identity == self.identity && t.available)
            .context(t().system.display_target_disconnected)
    }
    pub(crate) fn set_dpi(&self, requested: u32, active: impl Fn() -> bool) -> Result<()> {
        let target = self.revalidate()?;
        ensure!(target.active, "{}", t().system.display_target_inactive);
        let adapter = native_luid(target.source_adapter);
        let value = dpi_raw(adapter, target.source_id)?;
        let index = DPI_VALUES
            .iter()
            .position(|v| *v == requested)
            .context(t().system.display_dpi_unsupported)? as i32;
        let relative = index
            .checked_add(value.minimum)
            .context(t().system.display_dpi_offset_invalid)?;
        ensure!(
            (value.minimum..=value.maximum).contains(&relative),
            "{}",
            t().system.display_dpi_out_of_range
        );
        if value.current == relative {
            return Ok(());
        }
        let value = SetDpi {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-4),
                size: size_of::<SetDpi>() as u32,
                adapterId: adapter,
                id: target.source_id,
            },
            relative,
        };
        ensure!(active(), "{}", t().system.display_operation_cancelled);
        let status = unsafe { DisplayConfigSetDeviceInfo(&value.header) };
        if status == windows::Win32::Foundation::ERROR_ACCESS_DENIED.0 as i32 {
            ensure!(
                super::secure::delegate(super::secure::Job::Dpi {
                    identity: self.identity.clone(),
                    dpi: requested,
                })?,
                "{}",
                t().system.display_desktop_unavailable
            );
            return Ok(());
        }
        ensure!(
            status == 0,
            "{}",
            (t().system.display_dpi_apply_failed)(&status.to_string())
        );
        Ok(())
    }
    pub(crate) fn set_resolution(
        &self,
        width: u32,
        height: u32,
        active: impl Fn() -> bool,
    ) -> Result<()> {
        let target = self.revalidate()?;
        ensure!(target.active, "{}", t().system.display_target_inactive);
        let source = wide(&target.source);
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        ensure!(
            unsafe {
                EnumDisplaySettingsExW(
                    PCWSTR(source.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut mode,
                    ENUM_DISPLAY_SETTINGS_FLAGS(0),
                )
            }
            .as_bool(),
            "{}",
            t().system.display_current_mode_failed
        );
        if (mode.dmPelsWidth, mode.dmPelsHeight) == (width, height) {
            return Ok(());
        }
        ensure!(
            modes(&target.source)?
                .iter()
                .any(|m| m.width == width && m.height == height),
            "{}",
            t().system.display_resolution_unsupported
        );
        mode.dmPelsWidth = width;
        mode.dmPelsHeight = height;
        mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
        let status = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(source.as_ptr()), Some(&mode), None, CDS_TEST, None)
        };
        if status != DISP_CHANGE_SUCCESSFUL {
            return Err(ModeTestRejected(status.0).into());
        }
        // Apply once; an ambiguous failure is never automatically replayed.
        ensure!(active(), "{}", t().system.display_operation_cancelled);
        let status = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(source.as_ptr()),
                Some(&mode),
                None,
                CDS_UPDATEREGISTRY,
                None,
            )
        };
        ensure!(
            status == DISP_CHANGE_SUCCESSFUL,
            "{}",
            (t().system.display_resolution_apply_failed)(&status.0.to_string())
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn virtual_monitors_keep_their_owner_on_a_shared_render_adapter() {
        use super::VirtualProvider::{self, Farwing, Foreign, OpenUuyc};
        let pci = r"\\?\pci#ven_10de&dev_2d59#123";
        let root = r"\\?\root#openuuycdisplay#0000#{5b45201d}";
        let panel = r"\\?\display#panel#1";
        let source = VirtualProvider::from_adapter_name("OpenUUYC Virtual Display Adapter");
        assert_eq!(source, Some(OpenUuyc));
        assert_eq!(
            VirtualProvider::identify(r"\\?\display#ouy0001#1", pci, Some(&Farwing), false),
            Some(OpenUuyc)
        );
        assert_eq!(
            VirtualProvider::identify(r"\\?\display#fwg0001#1", pci, source.as_ref(), false),
            Some(Farwing)
        );
        assert_eq!(
            VirtualProvider::identify(panel, pci, source.as_ref(), false),
            None
        );
        assert_eq!(
            VirtualProvider::identify(panel, root, source.as_ref(), false),
            Some(OpenUuyc)
        );
        assert_eq!(
            VirtualProvider::identify(panel, root, None, false),
            Some(OpenUuyc)
        );
        assert_eq!(
            VirtualProvider::identify(panel, r"\\?\root#other#1", None, false),
            Some(Foreign)
        );
        assert_eq!(VirtualProvider::identify(panel, root, None, true), None);
        assert_eq!(
            VirtualProvider::identify(panel, r"\\?\swd#remotedisplayenum#rdpidd", None, false),
            None
        );
    }

    #[test]
    fn software_adapters_are_virtual_displays() {
        // Paths as DisplayConfigGetDeviceInfo reports them, lowercased.
        assert!(super::software_adapter(r"\\?\root#display#0000#{5b45201d-f2f2-4f3b-85bb-30ff1f953599}"));
        assert!(super::software_adapter(r"\\?\swd#remotedisplayenum#rdpidd_indirectdisplay#{5b45201d}"));
        assert!(!super::software_adapter(r"\\?\pci#ven_10de&dev_2d59&subsys_3ac81043&rev_a1#4&1#{5b45201d}"));
        assert!(!super::software_adapter(r"\\?\usb#vid_17e9&pid_6006#0#{5b45201d}"));
        assert!(super::software_adapter(r"\??\root#display#0001#{5b45201d}"));
        assert!(!super::software_adapter(""));
        assert!(super::remote_desktop_adapter(r"\\?\swd#remotedisplayenum#rdpidd_indirectdisplay#{5b45201d}"));
        assert!(!super::remote_desktop_adapter(r"\\?\root#display#0000#{5b45201d}"));
    }
    #[test]
    fn inventory_is_reused_while_the_configuration_is_unchanged() {
        let cache = std::sync::Mutex::new(Vec::new());
        let start = std::time::Instant::now();
        let mut reads = 0;
        let mut read = |value: u32| -> anyhow::Result<u32> {
            reads += 1;
            Ok(value)
        };
        let fresh = super::INVENTORY_REUSE;
        let kept = super::INVENTORY_KEEP;
        assert_eq!(
            super::reuse(&cache, 1, start, fresh, |_| true, || read(10)).unwrap(),
            10
        );
        let later = start + std::time::Duration::from_secs(5);
        assert_eq!(
            super::reuse(&cache, 1, later, fresh, |_| true, || read(11)).unwrap(),
            10
        );
        // A changed configuration is read again.
        assert_eq!(
            super::reuse(&cache, 2, later, fresh, |_| true, || read(12)).unwrap(),
            12
        );
        // Older results: a starting session may use them, the periodic read
        // reads again.
        let old = start + fresh;
        assert_eq!(
            super::reuse(&cache, 1, old, kept, |_| true, || read(13)).unwrap(),
            10
        );
        assert_eq!(
            super::reuse(&cache, 1, old, fresh, |_| true, || read(14)).unwrap(),
            14
        );
        // Nothing is kept longer than `INVENTORY_KEEP`.
        let gone = old + kept;
        assert_eq!(
            super::reuse(&cache, 1, gone, kept, |_| true, || read(15)).unwrap(),
            15
        );
        assert_eq!(reads, 4);
    }
}
