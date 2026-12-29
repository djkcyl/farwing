//! Desktop Duplication ownership and top-down BGRA frames.
use super::display::topology::Target;
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::{
                DEVMODEW, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
                EnumDisplayDevicesW, EnumDisplaySettingsExW,
            },
        },
    },
    core::{Interface, PCWSTR},
};

pub(crate) use crate::media::capture::{Screen, Source, SourceGone};
use duplication::Duplication;
mod duplication;
mod inventory;
mod power;
mod recovery;
#[cfg(feature = "host")]
mod warmup;
#[cfg(feature = "host")]
pub(crate) use warmup::{keep_for_reconnect, warm_up};

fn active_targets(mut targets: Vec<Target>) -> Option<Vec<Target>> {
    targets.retain(|t| t.active && t.available);
    targets
        .iter()
        .all(|t| !t.source.is_empty())
        .then_some(targets)
}

// Duplicated monitors share one DXGI output. Its first GDI monitor can be
// the fallback even after a physical panel has resumed displaying the desktop.
fn capture_target<'a>(targets: &'a [Target], source: &str) -> Option<&'a Target> {
    targets
        .iter()
        .filter(|t| t.source.eq_ignore_ascii_case(source))
        .min_by_key(|t| t.virtual_provider.is_some())
}

fn outputs() -> Result<Vec<(IDXGIAdapter1, IDXGIOutput1, Screen)>> {
    let displays = super::display::active_displays().unwrap_or_default();
    // DXGI can retain a desktop output after the last monitor departs. Only
    // trust a complete DisplayConfig inventory; an unavailable query is not
    // evidence that a remote/session display should be removed.
    let active_sources = super::display::topology::Topology::query(true)
        // Liveness needs source identity only. Enumerating every supported mode
        // here stalls the capture thread on its once-per-second refresh.
        .and_then(|topology| topology.metadata())
        .ok()
        .and_then(active_targets);
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut result = Vec::new();
        let mut adapter_index = 0;
        loop {
            let adapter = match factory.EnumAdapters1(adapter_index) {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.into()),
            };
            adapter_index += 1;
            let mut output_index = 0;
            loop {
                let output = match adapter.EnumOutputs(output_index) {
                    Ok(output) => output,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(error.into()),
                };
                output_index += 1;
                let desc = output.GetDesc()?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let bounds = desc.DesktopCoordinates;
                let width = u32::try_from(bounds.right - bounds.left)?;
                let height = u32::try_from(bounds.bottom - bounds.top)?;
                ensure!(
                    width > 0 && height > 0 && width <= 16384 && height <= 16384,
                    "{}",
                    t().system.capture_invalid_screen_size
                );
                let length = desc
                    .DeviceName
                    .iter()
                    .position(|v| *v == 0)
                    .unwrap_or(desc.DeviceName.len());
                let name = String::from_utf16_lossy(&desc.DeviceName[..length]);
                let identity = if let Some(targets) = &active_sources {
                    let Some(target) = capture_target(targets, &name) else {
                        tracing::debug!(device=%name,"ignoring DXGI output without an active display target");
                        continue;
                    };
                    Some(target.identity.clone())
                } else {
                    display_identities(&name).next()
                };
                let display = displays.iter().find(|d| d.name == name);
                let display_name = display
                    .map(|d| d.friendly_name.trim().to_owned())
                    .unwrap_or_default();
                let dpi_scale = display
                    .map(|d| d.scale_factor)
                    .filter(|scale| scale.is_finite() && (0.5..=10.0).contains(scale))
                    .map(|scale| (scale * 100.0).round() as u32);
                let mut mode = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let fps = if EnumDisplaySettingsExW(
                    PCWSTR(desc.DeviceName.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut mode,
                    ENUM_DISPLAY_SETTINGS_FLAGS(0),
                )
                .as_bool()
                    && mode.dmDisplayFrequency > 1
                {
                    mode.dmDisplayFrequency
                } else {
                    60
                };
                let adapter_luid = adapter.GetDesc1()?.AdapterLuid;
                let adapter_key = (u64::from(adapter_luid.HighPart as u32) << 32)
                    | u64::from(adapter_luid.LowPart);
                let identity_key = identity
                    .clone()
                    .unwrap_or_else(|| format!("{adapter_key:016X}/{name}"));
                result.push((
                    adapter.clone(),
                    output.cast()?,
                    Screen {
                        id: super::display::source_id(&identity_key)?,
                        device_name: name.clone(),
                        display_name,
                        width,
                        height,
                        left: bounds.left,
                        top: bounds.top,
                        primary: bounds.left == 0 && bounds.top == 0,
                        fps,
                        dpi_scale,
                        hdr: output
                            .cast::<IDXGIOutput6>()
                            .ok()
                            .and_then(|o| o.GetDesc1().ok())
                            .is_some_and(|d| {
                                d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                            }),
                        adapter: adapter_key,
                        render_adapter: None,
                        identity,
                    },
                ));
            }
        }
        Ok(result)
    }
}

pub(crate) fn screens() -> Result<Vec<Screen>> {
    Ok(outputs()?
        .into_iter()
        .map(|(_, _, screen)| screen)
        .collect())
}

fn display_identities(name: &str) -> impl Iterator<Item = String> {
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;
    let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    (0..)
        .map_while(move |index| {
            let mut device = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !unsafe {
                EnumDisplayDevicesW(
                    PCWSTR(name.as_ptr()),
                    index,
                    &mut device,
                    EDD_GET_DEVICE_INTERFACE_NAME,
                )
            }
            .as_bool()
            {
                return None;
            }
            let end = device
                .DeviceID
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(device.DeviceID.len());
            Some(String::from_utf16_lossy(&device.DeviceID[..end]).to_ascii_lowercase())
        })
        .filter(|id| !id.is_empty())
}

pub(crate) fn display_matches(name: &str, identity: &str) -> bool {
    display_identities(name).any(|id| id == identity)
}

pub(crate) fn refresh(selected: &Screen) -> Result<Screen> {
    Ok(selected.refreshed(screens()?)?)
}
pub(crate) fn create_device(luid: u64) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    #[cfg(feature = "host")]
    if let Some(device) = warmup::take(luid) {
        let context = unsafe { device.GetImmediateContext() }?;
        return Ok((device, context));
    }
    new_device(luid)
}

fn new_device(luid: u64) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut selected = None;
        for index in 0..64 {
            let adapter = match factory.EnumAdapters1(index) {
                Ok(a) => a,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.into()),
            };
            let id = adapter.GetDesc1()?.AdapterLuid;
            if ((u64::from(id.HighPart as u32) << 32) | u64::from(id.LowPart)) == luid {
                selected = Some(adapter);
                break;
            }
        }
        let adapter = selected.context(t().system.capture_adapter_removed)?;
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.context(t().system.capture_create_device_failed)?;
        super::gpu_scheduling::configure_device(&device);
        Ok((
            device,
            context.context(t().system.capture_create_context_failed)?,
        ))
    }
}

pub(crate) type Frame = crate::media::capture::Frame<ID3D11Texture2D>;

enum Backend {
    Dxgi(Duplication),
    Gdi(super::gdi::Capture),
    #[cfg(feature = "host")]
    Remote(Box<super::capture_service::Client>),
}
pub(crate) struct Desktop {
    pub device: ID3D11Device,
    pub screen: Screen,
    pub generation: u64,
    pub available: bool,
    backend: Backend,
    recovery: recovery::Recovery,
    recovery_probe: Option<Box<RecoveryProbe>>,
    refreshed: std::time::Instant,
    inventory: Option<inventory::Refresh>,
    sampler: super::cursor_shape::Sampler,
    pub cursor: Option<super::cursor_shape::Snapshot>,
    // The privileged capture agent owns this when using the remote backend.
    // Keep it until after the native capture resources have been destroyed.
    _power: Option<power::Request>,
    _gpu_scheduling: Option<super::gpu_scheduling::Lease>,
}
impl Desktop {
    /// The background host, like the portable host, captures through the
    /// service's capture agent: only the agent runs on the secure desktop.
    pub fn open_selected(selected: &Screen) -> Result<Self> {
        #[cfg(feature = "host")]
        if let Some(remote) = super::capture_service::Client::connect(selected)? {
            return Ok(Self {
                device: remote.device.clone(),
                screen: remote.screen.clone(),
                generation: 0,
                available: true,
                backend: Backend::Remote(Box::new(remote)),
                recovery: recovery::Recovery::new(false, std::time::Instant::now()),
                recovery_probe: None,
                refreshed: std::time::Instant::now(),
                inventory: None,
                sampler: Default::default(),
                cursor: None,
                _power: None,
                _gpu_scheduling: Some(super::gpu_scheduling::Lease::new()),
            });
        }
        Self::open_local(selected)
    }
    /// In this process (no capture service): a voice channel share, which
    /// shows what its user sees and not the secure desktop.
    pub(crate) fn open_local(selected: &Screen) -> Result<Self> {
        let power = power::Request::new()?;
        let screen = refresh(selected)?;
        let backend = match Duplication::open(&screen.device_name) {
            Ok(capture) => {
                ensure!(
                    capture.screen.identity == screen.identity
                        && capture.screen.adapter == screen.adapter,
                    "{}",
                    t().system.capture_screen_changed_preparing
                );
                Backend::Dxgi(capture)
            }
            Err(error) => {
                tracing::info!(device=%screen.device_name, error=%format!("{error:#}"),
                    "desktop duplication unavailable; selecting GDI");
                Backend::Gdi(super::gdi::Capture::new(&screen)?)
            }
        };
        let device = match &backend {
            Backend::Dxgi(d) => d.device.clone(),
            Backend::Gdi(g) => g.device.clone(),
            #[cfg(feature = "host")]
            Backend::Remote(_) => unreachable!(),
        };
        let recovery = recovery::Recovery::new(
            matches!(backend, Backend::Dxgi(_)),
            std::time::Instant::now(),
        );
        Ok(Self {
            device,
            screen,
            generation: 0,
            available: true,
            backend,
            recovery,
            recovery_probe: None,
            refreshed: std::time::Instant::now(),
            inventory: None,
            sampler: Default::default(),
            cursor: None,
            _power: Some(power),
            _gpu_scheduling: Some(super::gpu_scheduling::Lease::new()),
        })
    }
    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            Backend::Dxgi(_) => "DXGI",
            Backend::Gdi(_) => "GDI",
            #[cfg(feature = "host")]
            Backend::Remote(r) => r.backend_name(),
        }
    }
    pub(super) fn waits_for_present(&self) -> bool {
        matches!(self.backend, Backend::Dxgi(_))
    }
    pub fn hdr_available(&self) -> bool {
        match &self.backend {
            Backend::Dxgi(d) => d.source_hdr.is_some(),
            Backend::Gdi(_) => false,
            #[cfg(feature = "host")]
            Backend::Remote(r) => r.hdr,
        }
    }
    fn replace(&mut self, backend: Backend) {
        self.recovery_probe = None;
        self.device = match &backend {
            Backend::Dxgi(d) => d.device.clone(),
            Backend::Gdi(g) => g.device.clone(),
            #[cfg(feature = "host")]
            Backend::Remote(r) => r.device.clone(),
        };
        self.backend = backend;
        self.generation = self.generation.wrapping_add(1);
    }
    pub fn next(
        &mut self,
        timeout: u32,
        tier: crate::media::geometry::Tier,
        cursor: bool,
        hdr: bool,
        maximum: (u32, u32),
    ) -> Result<Option<Frame>> {
        #[cfg(feature = "host")]
        if let Backend::Remote(remote) = &mut self.backend {
            let result = remote.next(timeout, tier, cursor, hdr, maximum);
            self.device = remote.device.clone();
            self.screen = remote.screen.clone();
            self.available = remote.available;
            self.generation = remote.generation;
            self.cursor = remote.cursor.clone();
            return result;
        }
        self.cursor = match self.sampler.sample() {
            Ok(pointer) => Some(pointer),
            Err(error) => {
                tracing::debug!(%error,"host cursor sampling failed");
                None
            }
        };
        let request = super::preprocess::Request {
            tier,
            maximum,
            hdr,
        };
        if let Some(current) = self
            .inventory
            .as_mut()
            .map(inventory::Refresh::poll)
            .transpose()?
            .flatten()
        {
            let current = current?;
            if self.screen.needs_reopen(&current) {
                let mut replacement = Self::open_local(&current)?;
                replacement.generation = self.generation.wrapping_add(1);
                *self = replacement;
            }
        }
        if self.refreshed.elapsed() >= std::time::Duration::from_secs(1) {
            if self.inventory.is_none() {
                self.inventory = Some(inventory::start()?);
            }
            self.inventory.as_mut().unwrap().request(&self.screen)?;
            self.refreshed = std::time::Instant::now();
        }
        if matches!(self.backend, Backend::Gdi(_))
            && self.recovery_probe.is_none()
            && self.recovery.due(std::time::Instant::now())
        {
            self.recovery.attempt(std::time::Instant::now());
            if let Ok(preferred) = Duplication::open(&self.screen.device_name) {
                ensure!(
                    preferred.screen.identity == self.screen.identity
                        && preferred.screen.adapter == self.screen.adapter,
                    "{}",
                    t().system.capture_screen_changed_recovering
                );
                self.recovery_probe = Some(Box::new(RecoveryProbe {
                    capture: preferred,
                    expires: std::time::Instant::now() + std::time::Duration::from_secs(1),
                }));
            }
        }
        if let Some(mut probe) = self.recovery_probe.take() {
            // Duplication's first successful acquisition can be pointer-only.
            // Keep the same candidate until a real image arrives; recreating it
            // on every probe can repeatedly discard that initial pointer frame.
            // Zero timeout keeps the GDI stream moving while the candidate waits.
            match probe.capture.next(0, tier, cursor, hdr, maximum) {
                Ok(Some(frame)) => {
                    self.replace(Backend::Dxgi(probe.capture));
                    self.recovery.promoted(std::time::Instant::now());
                    self.available = true;
                    tracing::info!(device=%self.screen.device_name, "DXGI capture resumed after fallback");
                    return Ok(Some(frame));
                }
                Ok(None) if std::time::Instant::now() < probe.expires => {
                    self.recovery_probe = Some(probe);
                }
                Ok(None) => {
                    tracing::debug!(device=%self.screen.device_name, "DXGI recovery candidate did not produce an image before its deadline")
                }
                Err(error) => {
                    tracing::debug!(device=%self.screen.device_name, error=%format!("{error:#}"), "DXGI recovery candidate failed")
                }
            }
        }
        let frame = match &mut self.backend {
            Backend::Dxgi(d) => d.next(timeout, tier, cursor, hdr, maximum),
            Backend::Gdi(g) => g.next(request, cursor).map(Some),
            #[cfg(feature = "host")]
            Backend::Remote(_) => unreachable!(),
        };
        match frame {
            Ok(frame) => {
                if matches!(self.backend, Backend::Dxgi(_)) {
                    self.recovery.healthy(std::time::Instant::now());
                }
                self.available = true;
                Ok(frame)
            }
            Err(error) => {
                self.available = false;
                if error
                    .downcast_ref::<windows::core::Error>()
                    .is_some_and(|e| {
                        e.code() == windows::Win32::Foundation::E_ACCESSDENIED
                            || e.code() == DXGI_ERROR_SESSION_DISCONNECTED
                    })
                {
                    return Ok(None);
                }
                if self.screen.identity.is_none()
                    && error
                        .downcast_ref::<windows::core::Error>()
                        .is_some_and(|e| e.code() == DXGI_ERROR_ACCESS_LOST)
                {
                    return Err(SourceGone.into());
                }
                // Re-establish only the same physical output. Never reselect by
                // a reused enumeration index after unplug/replug or desktop loss.
                let current = refresh(&self.screen)?;
                if self.screen.needs_reopen(&current) {
                    // Do not consume a mode change by merely overwriting the
                    // inventory: the backend still owns the previous geometry.
                    let mut replacement = Self::open_local(&current)?;
                    replacement.generation = self.generation.wrapping_add(1);
                    tracing::info!(device=%current.device_name, width=current.width,
                        height=current.height, backend=replacement.backend_name(),
                        "capture source changed during failure; rebuilt selected source");
                    *self = replacement;
                    return Ok(None);
                }
                // A non-timeout acquisition failure disables that candidate and
                // selects GDI. Creating another duplication successfully does
                // not prove it can acquire frames. The existing delayed probe
                // requires a real frame before switching back, avoiding an
                // endless ACCESS_LOST rebuild loop.
                if self.recovery.failed(std::time::Instant::now()) {
                    tracing::info!("DXGI recovery was short-lived; backing off recovery probes");
                }
                let replacement = Backend::Gdi(super::gdi::Capture::new(&self.screen)?);
                tracing::info!(device=%self.screen.device_name,
                    error = %format!("{error:#}"), "selected capture failed; falling back to GDI");
                self.replace(replacement);
                Ok(None)
            }
        }
    }
}

struct RecoveryProbe {
    capture: Duplication,
    expires: std::time::Instant,
}

#[cfg(test)]
mod tests {
    use super::super::display::topology::VirtualProvider;
    use super::{Target, active_targets, capture_target};

    #[test]
    fn a_cloned_desktop_uses_the_live_panel_in_either_monitor_order() {
        let panel = Target {
            identity: "panel".into(),
            source: r"\\.\DISPLAY5".into(),
            active: true,
            available: true,
            ..Default::default()
        };
        let fallback = Target {
            identity: "fallback".into(),
            virtual_provider: Some(VirtualProvider::Farwing),
            ..panel.clone()
        };
        let shared = Target {
            identity: "shared".into(),
            source: r"\\.\DISPLAY6".into(),
            virtual_provider: Some(VirtualProvider::OpenUuyc),
            ..panel.clone()
        };
        let mut targets =
            active_targets(vec![fallback.clone(), panel.clone(), shared.clone()]).unwrap();
        for _ in 0..2 {
            assert_eq!(capture_target(&targets, r"\\.\display5"), Some(&panel));
            assert_eq!(capture_target(&targets, &shared.source), Some(&shared));
            assert!(capture_target(&targets, r"\\.\DISPLAY7").is_none());
            targets.reverse();
        }
        for missing in [
            Target {
                active: false,
                ..panel.clone()
            },
            Target {
                available: false,
                ..panel.clone()
            },
        ] {
            let targets = active_targets(vec![missing, fallback.clone()]).unwrap();
            assert_eq!(capture_target(&targets, &panel.source), Some(&fallback));
        }
        assert!(
            active_targets(vec![Target {
                source: String::new(),
                ..panel
            }])
            .is_none()
        );
    }
}
