//! The installing user's handover of credentials, settings and direct connections.
use super::super::credentials::{portable_host_settings, resident_host_settings};
use super::super::host_service::vault;
use crate::account::auth::{CredentialStores, SessionStore};
use crate::account::server::copy_setting;
use crate::features::host::SettingsStore;
use crate::storage;
use anyhow::Result;

pub(super) fn enroll_resident() -> Result<()> {
    if vault::applies()? {
        return Ok(());
    }
    ensure_resident_owner()?;
    let stores = CredentialStores::for_profile();
    let identity = stores.identities()?.load_or_create()?;
    // Signed out, the service hosts without an account (access codes,
    // trusted devices, direct connections); signing in later moves it over.
    let session = stores.sessions()?.load()?;
    stores.identity_entry()?.enroll()?;
    stores.session_entry()?.enroll()?;
    let device = identity.client_identity()?;
    if let Some(session) = &session {
        enroll_settings(SettingsStore::new(session.user_id(), &device.device_id)?)?;
    }
    enroll_settings(SettingsStore::guest(&device.client_id)?)?;
    crate::transport::direct::managed::hand_over()?;
    crate::features::host::displays::transfer_preferences(true)?;
    // The resident (SYSTEM) needs the server setting too.
    copy_setting(&crate::product::local_data_dir()?, &vault::root()?)?;
    std::fs::write(vault::root()?.join("enabled"), b"Farwing unattended v1\n")?;
    stores.session_entry()?.clear_portable()?;
    Ok(())
}

fn ensure_resident_owner() -> Result<()> {
    anyhow::ensure!(
        vault::owner()? == Some(vault::sid(std::process::id())?),
        "{}",
        crate::i18n::t().session.resident_owner_mismatch
    );
    Ok(())
}

pub(super) fn restore_portable() -> Result<()> {
    if !vault::applies()? {
        return Ok(());
    }
    ensure_resident_owner()?;
    let stores = CredentialStores::for_profile();
    let identity = stores.identities()?.load_existing()?;
    let session = stores.sessions()?.load()?;
    if let Some(identity) = identity {
        let device = identity.client_identity()?;
        restore_settings(SettingsStore::guest(&device.client_id)?)?;
        if let Some(session) = session {
            restore_settings(SettingsStore::new(session.user_id(), &device.device_id)?)?;
        }
    }
    stores.identity_entry()?.restore_portable()?;
    stores.session_entry()?.restore_portable()?;
    crate::features::host::displays::transfer_preferences(false)?;
    copy_setting(&vault::root()?, &crate::product::local_data_dir()?)?;
    crate::transport::direct::managed::take_back();
    Ok(())
}

fn enroll_settings(store: SettingsStore) -> Result<()> {
    store.code.enroll()?;
    let vault = resident_host_settings(&store.name)?;
    if let Some(bytes) = storage::read_bytes(&portable_host_settings(&store.name)?)? {
        storage::write_bytes(&vault, &bytes)?;
    }
    Ok(())
}

fn restore_settings(store: SettingsStore) -> Result<()> {
    store.code.restore_portable()?;
    let vault = resident_host_settings(&store.name)?;
    let portable = portable_host_settings(&store.name)?;
    match storage::read_bytes(&vault)? {
        Some(bytes) => storage::write_bytes(&portable, &bytes),
        None => storage::remove(&portable),
    }
}
