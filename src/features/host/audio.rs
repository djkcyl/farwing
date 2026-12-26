//! Windows desktop audio devices and their session permissions.
#[cfg(test)]
mod tests;

use super::Lease;
use crate::media::audio::sender::Transmitter;
use crate::platform::windows::{loopback, process_loopback};
use anyhow::{Result, ensure};
#[cfg(feature = "desktop")]
pub(crate) use audio::{Application, AudioApps, AudioMode, Inventory, Selection};
pub(crate) use audio::{DefaultDevices, Device, Status};
use farwing_client_core::features::host::audio::{self, AudioOwner};

pub(crate) type Audio = audio::Audio<Windows>;

pub(crate) fn mode_label(mode: audio::AudioMode) -> &'static str {
    let text = &crate::i18n::t().settings;
    match mode {
        audio::AudioMode::System => text.audio_mode_system,
        audio::AudioMode::Exclude => text.audio_mode_exclude,
        audio::AudioMode::Only => text.audio_mode_only,
    }
}

pub(crate) struct Windows;

impl audio::Backend for Windows {
    type Transmitter = Transmitter;
    type Devices = loopback::Devices;
    type Endpoint = loopback::Endpoint;
    type Capture = loopback::Subscription;
    type Route = loopback::Route;
    const INCLUDE_ALL: Self::Route = loopback::Route::Device;

    fn sent(transmitter: &Self::Transmitter) -> u64 {
        transmitter
            .rtp
            .sent
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    fn devices() -> Result<Self::Devices> {
        loopback::Devices::new()
    }
    fn changes(devices: &Self::Devices, selected: Option<&str>) -> audio::Changes {
        let changes = devices.changes(selected);
        audio::Changes {
            refresh: changes.refresh,
            rebuild: changes.rebuild,
        }
    }
    fn endpoint(devices: &Self::Devices, selected: Option<&str>) -> Result<Option<Self::Endpoint>> {
        devices.endpoint(selected)
    }
    fn id(endpoint: &Self::Endpoint) -> &str {
        &endpoint.id
    }
    fn source_name(endpoint: &Self::Endpoint, route: &Self::Route) -> String {
        use loopback::Route;
        match route {
            Route::Applications { mode, .. } => mode_label(*mode).into(),
            Route::WithoutControlCenter(_) => mode_label(audio::AudioMode::System).into(),
            Route::Device | Route::SuppressCalls => endpoint.name(),
        }
    }
    fn route(selection: &audio::Selection, exclude_calls: bool) -> Result<Self::Route> {
        use loopback::Route;
        if let Some((mode, names)) = selection.app_filter() {
            ensure!(
                process_loopback::supported(),
                "{}",
                crate::i18n::t().system.audio_app_unavailable
            );
            return Ok(Route::Applications {
                mode,
                names: names.iter().map(|name| name.to_ascii_lowercase()).collect(),
                cancel_calls: exclude_calls,
            });
        }
        if !exclude_calls {
            return Ok(Route::Device);
        }
        if selection.endpoint().is_none()
            && process_loopback::supported()
            && let Some(pid) = process_loopback::control_center()
        {
            return Ok(Route::WithoutControlCenter(pid));
        }
        Ok(Route::SuppressCalls)
    }
    fn subscribe(
        endpoint: &Self::Endpoint,
        route: Self::Route,
        samples: audio::Samples,
    ) -> Result<Self::Capture> {
        loopback::subscribe(endpoint, route, samples)
    }
    fn poll(capture: &mut Self::Capture) -> Result<bool> {
        capture.poll()?;
        Ok(capture.producing())
    }
}

impl AudioOwner for Lease {
    fn requested(&self) -> bool {
        self.shared().requested()
    }
    fn granted(&self) -> bool {
        self.shared().granted(farwing_protocol::caps::AUDIO)
    }
    fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        self.shared().audio_quality()
    }
    fn audio_selection_changes(&self) -> tokio::sync::watch::Receiver<audio::Selection> {
        self.shared().audio_selection_changes()
    }
    fn audio_status(&self, status: Status) {
        self.shared().audio_status(status);
    }
    fn exclude_calls(&self) -> bool {
        self.host().exclude_calls()
    }
}

/// The forwarder uplink's sound: the host's device and quality.
pub(crate) struct HostAudio(pub(crate) super::access::Handle);

impl AudioOwner for HostAudio {
    fn requested(&self) -> bool {
        self.0.requested()
    }
    fn granted(&self) -> bool {
        true
    }
    fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        self.0.audio_quality()
    }
    fn audio_selection_changes(&self) -> tokio::sync::watch::Receiver<audio::Selection> {
        self.0.audio_selection_changes()
    }
    fn audio_status(&self, _status: Status) {}
    fn exclude_calls(&self) -> bool {
        self.0.exclude_calls()
    }
}
