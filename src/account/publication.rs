//! Native sampling, owner credentials and the device centre's diagnostic view.
use super::{
    api::ServerApi,
    auth::{CredentialStores, LoginSession, NativeIdentity, SessionStore},
    client::ProfileDevice,
};
use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;
use crate::{account::reporting, platform::device_profile};
use farwing_client_core::account::DeviceProfile;
pub(super) use farwing_client_core::account::client::publication::Publisher as Sync;
use farwing_client_core::account::client::publication::{Backend, Report};

impl ProfileDevice {
    pub(super) async fn stop_publication(&self) {
        let task = self.publication.lock().unwrap_or_else(|e| e.into_inner()).take_task();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    pub(super) fn schedule_publication(
        &self,
        session: &LoginSession,
        api: ServerApi,
        ended: CancellationToken,
    ) {
        if self.device.publishes_locally() {
            self.publication
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .schedule(
                    &self.device,
                    session,
                    api,
                    ended,
                    Windows(self.device.stores.clone()),
                );
        }
    }
}

#[derive(Clone)]
struct Windows(CredentialStores);

impl Backend for Windows {
    type Source = device_profile::WallpaperSource;

    fn saved_owner(&self) -> Result<(NativeIdentity, LoginSession)> {
        let identity = self
            .0
            .identities()?
            .load_existing()?
            .context("wallpaper identity no longer exists")?;
        let account = self
            .0
            .sessions()?
            .load()?
            .context("wallpaper account ended")?;
        Ok((identity, account))
    }

    fn data_dir(&self) -> Result<std::path::PathBuf> {
        crate::product::local_data_dir()
    }

    fn profile(&self) -> Result<DeviceProfile> {
        Ok(device_profile::Hardware::read()?.profile())
    }

    fn reported_profile(&self) -> Option<DeviceProfile> {
        reporting::snapshot().hardware.map(|h| h.profile())
    }

    fn wallpaper_source(&self) -> Result<Self::Source> {
        device_profile::wallpaper_source()
    }

    fn wallpaper_image(&self, source: &Self::Source) -> Result<Vec<u8>> {
        tracing::info!(cached = source.cached(), "device wallpaper source resolved");
        reporting::update(|s| s.wallpaper_file = source.path.display().to_string());
        device_profile::wallpaper_image(source)
    }

    async fn refresh(&self) {
        reporting::REFRESH.notified().await;
    }

    fn report(&self, report: Report) {
        reporting::update(|s| match report {
            Report::Registration(message) => s.registration = message,
            Report::Readback(message, detail) => {
                s.readback = message;
                if let Some(detail) = detail {
                    s.server_details = detail.details;
                    s.readback_at = Some(chrono::Utc::now().timestamp());
                }
            }
            Report::Wallpaper(message, url) => {
                s.wallpaper = message;
                if let Some(url) = url {
                    s.wallpaper_url = url;
                    s.wallpaper_at = Some(chrono::Utc::now().timestamp());
                }
            }
        });
    }
}
