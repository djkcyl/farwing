//! Registered-device publication owned by the active account, never a viewer.
use super::*;
use crate::{
    account::reporting,
    platform::windows::{device_profile, host_service::resident},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

#[derive(Default)]
pub(super) struct Sync {
    identity: Option<String>,
    pub(super) task: Option<JoinHandle<()>>,
}
impl Drop for Sync {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Receipt {
    image_sha256: String,
    url_sha256: String,
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// How often a published wallpaper is checked against the server (one that
/// lost it, or holds another, gets it again).
const VERIFY_EVERY: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// When a failed publication is tried again: 1, 2, 5, 10, then every 30
/// minutes (a server that refused it may have been updated meanwhile).
fn retry_after(failures: u32) -> std::time::Duration {
    const MINUTES: [u64; 5] = [1, 2, 5, 10, 30];
    let index = (failures.max(1) as usize - 1).min(MINUTES.len() - 1);
    std::time::Duration::from_secs(MINUTES[index] * 60)
}

impl AuthenticatedClient {
    pub(super) fn schedule_publication(&self) {
        if resident::managed() {
            return;
        }
        let Ok(identity) = self.device.identity().client_identity() else {
            return;
        };
        if identity.device_id.is_empty() || !self.is_active() {
            return;
        }
        let key = digest(
            serde_json::to_string(&[
                self.session.user_id(),
                &identity.client_id,
                &identity.public_key(),
                &identity.device_id,
            ])
            .expect("identity strings serialize")
            .as_bytes(),
        );
        let mut sync = self.publication.lock().unwrap_or_else(|e| e.into_inner());
        if sync.identity.as_ref() == Some(&key) {
            return;
        }
        let Some(api) = self.api.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        if let Some(task) = sync.task.take() {
            task.abort();
        }
        sync.identity = Some(key.clone());
        let device = self.device.clone();
        let session = self.session.clone();
        let ended = self.ended.clone();
        sync.task = Some(tokio::spawn(async move {
            let job = async {
                let mut source_seen = None;
                let mut source_error = None;
                // The image made of the current source, and when it is next
                // checked against the server (at once, after a failure, or
                // `VERIFY_EVERY`).
                let mut prepared: Option<bytes::Bytes> = None;
                let mut due = std::time::Instant::now();
                let mut failures = 0u32;
                let mut explicit = false;
                let mut readback_needed = true;
                loop {
                    verify_owner(&device, &identity, &session).await?;
                    // Native collection has no network traffic. Only changed
                    // facts or an explicit refresh submit another init request.
                    let hardware =
                        tokio::task::spawn_blocking(device_profile::Hardware::read).await?;
                    match hardware {
                        Ok(hardware)
                            if explicit
                                || reporting::snapshot().hardware.as_ref() != Some(&hardware) =>
                        {
                            readback_needed = true;
                            if let Err(error) = device.ensure(true).await {
                                reporting::update(|s| {
                                    s.registration = (crate::i18n::t().session.report_failed)(&format!("{error:#}"))
                                });
                            }
                        }
                        Err(error) => reporting::update(|s| {
                            s.registration = (crate::i18n::t().session.report_read_failed)(&format!("{error:#}"))
                        }),
                        _ => {}
                    }
                    if readback_needed {
                        readback_needed = false;
                        verify_owner(&device, &identity, &session).await?;
                        match api.device_detail(&identity.device_id).await {
                            Ok(detail) => reporting::update(|s| {
                                s.server_details = detail.details;
                                s.readback = crate::i18n::t().session.report_readback_done.into();
                                s.readback_at = Some(chrono::Utc::now().timestamp());
                            }),
                            Err(error) => {
                                reporting::update(|s| s.readback = (crate::i18n::t().session.report_readback_failed)(&format!("{error:#}")))
                            }
                        }
                    }
                    let source =
                        tokio::task::spawn_blocking(device_profile::wallpaper_source).await?;
                    if source.is_ok() {
                        source_error = None;
                    }
                    match source {
                        Ok(source) => {
                            // A new source (or a refresh): its image, made once.
                            if explicit || source_seen.as_ref() != Some(&source) {
                                tracing::info!(
                                    cached = source.cached(),
                                    "device wallpaper source resolved"
                                );
                                reporting::update(|s| {
                                    s.wallpaper_file = source.path.display().to_string()
                                });
                                let capture = source.clone();
                                source_seen = Some(source);
                                match tokio::task::spawn_blocking(move || {
                                    device_profile::wallpaper_image(&capture)
                                })
                                .await?
                                {
                                    Ok(image) => {
                                        prepared = Some(bytes::Bytes::from(image));
                                        due = std::time::Instant::now();
                                        failures = 0;
                                    }
                                    Err(error) => {
                                        prepared = None;
                                        reporting::update(|s| {
                                            s.wallpaper = (crate::i18n::t().session.wallpaper_unconfirmed)(&format!("{error:#}"))
                                        });
                                        tracing::warn!(error = %format!("{error:#}"), "device wallpaper image not made");
                                    }
                                }
                            }
                            // Published, checked again, or tried again after a
                            // failure: the server's copy is compared with this
                            // image (`synchronize` uploads only what differs).
                            if let Some(image) = prepared.clone()
                                && (explicit || std::time::Instant::now() >= due)
                            {
                                reporting::update(|s| {
                                    s.wallpaper = crate::i18n::t().session.wallpaper_checking.into();
                                });
                                let result = async {
                                    let current = api.list_devices().await?;
                                    anyhow::ensure!(
                                        current.current_device.device_id == identity.device_id,
                                        "{}",
                                        crate::i18n::t().session.report_device_mismatch
                                    );
                                    synchronize(
                                        api.clone(),
                                        device.clone(),
                                        identity.clone(),
                                        session.clone(),
                                        key.clone(),
                                        current.current_device.wallpaper_url,
                                        image,
                                    )
                                    .await
                                }
                                .await;
                                match result {
                                    Ok(_) => {
                                        failures = 0;
                                        due = std::time::Instant::now() + VERIFY_EVERY;
                                    }
                                    Err(error) => {
                                        failures = failures.saturating_add(1);
                                        let wait = retry_after(failures);
                                        due = std::time::Instant::now() + wait;
                                        reporting::update(|s| {
                                            s.wallpaper = (crate::i18n::t().session.wallpaper_unconfirmed)(&format!("{error:#}"))
                                        });
                                        tracing::warn!(
                                            error = %format!("{error:#}"),
                                            retry_seconds = wait.as_secs(),
                                            "device wallpaper publication not confirmed"
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            source_seen = None;
                            prepared = None;
                            let error = format!("{error:#}");
                            if source_error.as_ref() != Some(&error) {
                                tracing::warn!(%error, "device wallpaper source unavailable");
                                source_error = Some(error.clone());
                            }
                            reporting::update(|s| s.wallpaper = (crate::i18n::t().session.wallpaper_unavailable)(&error.to_string()));
                        }
                    }
                    explicit = tokio::select! {
                        _=reporting::REFRESH.notified()=>true,
                        _=tokio::time::sleep(std::time::Duration::from_secs(30))=>false,
                    };
                }
                #[allow(unreachable_code)]
                anyhow::Ok(())
            };
            tokio::select! {
                biased;
                _=ended.cancelled()=>{},
                result=job=>if let Err(error)=result {reporting::update(|s|s.wallpaper=(crate::i18n::t().session.report_stopped)(&format!("{error:#}")));},
            }
        }));
    }
}
async fn verify_owner(
    device: &DeviceHandle,
    expected: &crate::account::api::ClientIdentity,
    session: &LoginSession,
) -> Result<()> {
    let live = device.identity().client_identity()?;
    if live.device_id != expected.device_id
        || live.client_id != expected.client_id
        || live.public_key() != expected.public_key()
    {
        bail!("wallpaper identity changed");
    }
    let expected = expected.clone();
    let session = session.clone();
    tokio::task::spawn_blocking(move || {
        let saved = crate::account::auth::KeyringIdentityStore::new()?
            .load_existing()?
            .context("wallpaper identity no longer exists")?
            .client_identity()?;
        let account = KeyringSessionStore::new()?
            .load()?
            .context("wallpaper account ended")?;
        if saved.device_id != expected.device_id
            || saved.client_id != expected.client_id
            || saved.public_key() != expected.public_key()
            || account.user_id() != session.user_id()
            || account.token() != session.token()
        {
            bail!("wallpaper owner changed");
        }
        Ok(())
    })
    .await
    .context("wallpaper identity check interrupted")?
}

async fn synchronize(
    api: ServerApi,
    device: DeviceHandle,
    identity: crate::account::api::ClientIdentity,
    session: LoginSession,
    key: String,
    current_url: String,
    image: bytes::Bytes,
) -> Result<bool> {
    verify_owner(&device, &identity, &session).await?;
    let image_sha256 = digest(&image);
    // What this device last uploaded, by identity (no secret).
    let path = crate::storage::path(format!("cache/wallpaper/{key}.json"))?;
    let reader = path.clone();
    let receipt = tokio::task::spawn_blocking(move || crate::storage::read::<Receipt>(&reader).ok().flatten())
        .await
        .context("wallpaper receipt read interrupted")?;
    if !current_url.is_empty()
        && receipt.as_ref().is_some_and(|r| {
            r.image_sha256 == image_sha256 && r.url_sha256 == digest(current_url.as_bytes())
        })
    {
        reporting::update(|s| {
            s.wallpaper = crate::i18n::t().session.wallpaper_synced.into();
            s.wallpaper_url = current_url;
            s.wallpaper_at = Some(chrono::Utc::now().timestamp());
        });
        return Ok(false);
    }

    // The account snapshot and verify_owner bind this job to this application's
    // current registered identity. Hardware descriptions are not identity proofs.
    anyhow::ensure!(
        farwing_protocol::wallpaper::split(&image).is_some(),
        "{}",
        crate::i18n::t().session.wallpaper_format_unsupported
    );
    reporting::update(|s| s.wallpaper = crate::i18n::t().session.wallpaper_uploading.into());
    verify_owner(&device, &identity, &session).await?;
    let binding = api.upload_wallpaper(image).await;
    verify_owner(&device, &identity, &session).await?;
    let uploaded_url = match &binding {
        Ok(url) => url.clone(),
        Err(_) => String::new(),
    };
    if !uploaded_url.is_empty() {
        // Records the desired uploaded image, not a claim that the server kept
        // it. On restart it counts as success only if the server returns the
        // same URL.
        let record = Receipt {
            image_sha256,
            url_sha256: digest(uploaded_url.as_bytes()),
        };
        tokio::task::spawn_blocking(move || crate::storage::write(&path, &record))
            .await
            .context("wallpaper receipt write interrupted")??;
    }
    let list = api
        .list_devices()
        .await
        .map_err(|_| anyhow::anyhow!("wallpaper readback failed"))?;
    if list.current_device.device_id == identity.device_id
        && !uploaded_url.is_empty()
        && list.current_device.wallpaper_url == uploaded_url
    {
        reporting::update(|s| {
            s.wallpaper = crate::i18n::t().session.wallpaper_uploaded.into();
            s.wallpaper_url = uploaded_url;
            s.wallpaper_at = Some(chrono::Utc::now().timestamp());
        });
        return Ok(true);
    }
    if let Err(error) = binding {
        return Err(error.context("wallpaper upload failed or unconfirmed"));
    }
    bail!("wallpaper upload accepted but readback differs")
}


#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_publication_is_tried_again_later_and_later() {
        let minutes: Vec<u64> = (1..=7).map(|n| super::retry_after(n).as_secs() / 60).collect();
        assert_eq!(minutes, [1, 2, 5, 10, 30, 30, 30]);
    }
}
