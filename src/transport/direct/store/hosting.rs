//! Incoming direct access grants, scoped to the device accepting the connection.
use super::{
    FRIEND_DEVICES, TRUSTED_READ, cached, device_id_of, dir, file, guard, keep, keyed, now, read,
    write,
};
use crate::i18n::t;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A device that may connect to this one without an access code
/// (`docs/access-model.md` §2.2), over the server or directly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct TrustedDevice {
    pub device_id: String,
    pub public_key: String,
    pub name: String,
    /// What the device may do here (always includes viewing).
    #[serde(default)]
    pub grants: Vec<String>,
    #[serde(default)]
    pub trusted_at: i64,
    #[serde(default)]
    pub last_seen: i64,
    /// Both users agreed to pair: it trusts this device too.
    #[serde(default)]
    pub paired: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Trusted {
    #[serde(default)]
    devices: Vec<TrustedDevice>,
}

const TRUSTED: &str = "trusted_devices.json";

fn load_trusted_in(dir: &Path) -> Result<(PathBuf, Trusted)> {
    let path = dir.join(TRUSTED);
    let mut trusted: Trusted = read(&path)?;
    trusted
        .devices
        .retain(|device| keyed(&device.device_id, &device.public_key));
    Ok((path, trusted))
}

fn save_trusted_in(dir: &Path, device: TrustedDevice) -> Result<()> {
    anyhow::ensure!(
        keyed(&device.device_id, &device.public_key),
        "{}",
        t().session.device_key_mismatch
    );
    let (path, mut trusted) = load_trusted_in(dir)?;
    trusted.devices.retain(|d| d.device_id != device.device_id);
    trusted.devices.push(device);
    write(&path, &trusted)
}

fn remove_trusted_in(dir: &Path, device_id: &str) -> Result<usize> {
    let (path, mut trusted) = load_trusted_in(dir)?;
    let before = trusted.devices.len();
    trusted.devices.retain(|d| d.device_id != device_id);
    let removed = before - trusted.devices.len();
    if removed > 0 {
        write(&path, &trusted)?;
    }
    Ok(removed)
}

fn set_trusted_grants_in(dir: &Path, device_id: &str, grants: &[String]) -> Result<bool> {
    let (path, mut trusted) = load_trusted_in(dir)?;
    let mut changed = false;
    for device in trusted.devices.iter_mut().filter(|d| d.device_id == device_id) {
        device.grants = with_view(grants);
        changed = true;
    }
    if changed {
        write(&path, &trusted)?;
    }
    Ok(changed)
}

/// `grants` with viewing, normalised.
pub(crate) fn with_view(grants: &[String]) -> Vec<String> {
    let mut grants = grants.to_vec();
    grants.push(farwing_protocol::caps::VIEW.to_owned());
    farwing_protocol::caps::normalize(&grants)
}

/// The devices this one trusts.
pub(crate) fn trusted() -> Vec<TrustedDevice> {
    if let Some(devices) = cached(&TRUSTED_READ) {
        return devices;
    }
    let _guard = guard();
    let devices = dir()
        .and_then(|dir| load_trusted_in(&dir))
        .map(|(_, t)| t.devices)
        .unwrap_or_else(|error| {
            tracing::warn!(error = %format!("{error:#}"), "trusted devices unavailable");
            Vec::new()
        });
    keep(&TRUSTED_READ, devices.clone());
    devices
}

/// Whether this device trusts any other. A change shows at once: the read
/// is kept for a moment and dropped by every write.
pub(crate) fn has_trusted() -> bool {
    !trusted().is_empty()
}

/// Whether the device holding `public_key` is no longer trusted. A failed
/// read (which lists nobody) does not count.
pub(crate) fn no_longer_trusted(public_key: &str) -> bool {
    let Some(id) = device_id_of(public_key) else {
        return false;
    };
    if trusted().iter().any(|d| d.device_id == id) {
        return false;
    }
    let _guard = guard();
    dir()
        .and_then(|dir| load_trusted_in(&dir))
        .is_ok_and(|(_, t)| !t.devices.iter().any(|d| d.device_id == id))
}

/// The trusted device holding `public_key`.
pub(crate) fn find_trusted(public_key: &str) -> Option<TrustedDevice> {
    let id = device_id_of(public_key)?;
    trusted().into_iter().find(|d| d.device_id == id)
}

/// Trust a device (or replace what it may do).
pub(crate) fn save_trusted(device: TrustedDevice) -> Result<()> {
    let _guard = guard();
    save_trusted_in(&dir()?, device)
}

/// Replace the whole list (the background service's, on uninstallation).
pub(crate) fn replace_trusted(devices: Vec<TrustedDevice>) -> Result<()> {
    let _guard = guard();
    let (path, mut trusted) = load_trusted_in(&dir()?)?;
    trusted.devices = devices
        .into_iter()
        .filter(|device| keyed(&device.device_id, &device.public_key))
        .collect();
    write(&path, &trusted)
}

/// Stop trusting `device_id`. Returns how many records were removed.
pub(crate) fn remove_trusted(device_id: &str) -> Result<usize> {
    let _guard = guard();
    remove_trusted_in(&dir()?, device_id)
}

/// Replace what a trusted device may do.
pub(crate) fn set_trusted_grants(device_id: &str, grants: Vec<String>) -> Result<bool> {
    let _guard = guard();
    set_trusted_grants_in(&dir()?, device_id, &grants)
}

/// Record a connection of a trusted device.
pub(crate) fn touch_trusted(public_key: &str) {
    let Some(id) = device_id_of(public_key) else {
        return;
    };
    let _guard = guard();
    let result = (|| -> Result<()> {
        let (path, mut trusted) = load_trusted_in(&dir()?)?;
        let Some(device) = trusted.devices.iter_mut().find(|d| d.device_id == id) else {
            return Ok(());
        };
        device.last_seen = now();
        write(&path, &trusted)
    })();
    if let Err(error) = result {
        tracing::warn!(error = %format!("{error:#}"), "trusted device record not updated");
    }
}

// ---------------------------------------------------------- friend devices

/// A friend's device that may control this one, as the server last said
/// (`docs/access-model.md` §2.2: friends over direct connections).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct FriendDevice {
    pub device_id: String,
    pub public_key: String,
    pub alias: String,
    pub user_id: String,
    pub nickname: String,
    /// What the friend may do on this device.
    pub grants: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct FriendDevices {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    host_device_id: String,
    #[serde(default)]
    updated_at: i64,
    #[serde(default)]
    devices: Vec<FriendDevice>,
}

/// How long a cached friend grant stays usable without the server.
const FRIEND_CACHE_TTL_S: i64 = 7 * 24 * 3600;

/// Cache who among the account's friends may control this device.
pub(crate) fn save_friend_devices(user_id: &str, host_device_id: &str, devices: Vec<FriendDevice>) {
    let devices = devices
        .into_iter()
        .filter(|d| keyed(&d.device_id, &d.public_key))
        .filter_map(|mut d| {
            d.grants = farwing_protocol::caps::normalize(&d.grants);
            (!d.grants.is_empty()).then_some(d)
        })
        .collect::<Vec<_>>();
    let _guard = guard();
    let result = file(FRIEND_DEVICES).and_then(|path| {
        write(
            &path,
            &FriendDevices {
                user_id: user_id.to_owned(),
                host_device_id: host_device_id.to_owned(),
                updated_at: now(),
                devices,
            },
        )
    });
    if let Err(error) = result {
        tracing::warn!(error = %format!("{error:#}"), "friend device cache not saved");
    }
}

/// The cached friend devices that may control `host_device_id` of
/// `user_id`; empty when the cache is for another account or too old.
pub(crate) fn friend_devices(user_id: &str, host_device_id: &str) -> Vec<FriendDevice> {
    if user_id.is_empty() {
        return Vec::new();
    }
    let _guard = guard();
    file(FRIEND_DEVICES)
        .and_then(|path| read::<FriendDevices>(&path))
        .ok()
        .filter(|cache| {
            cache.user_id == user_id
                && cache.host_device_id == host_device_id
                && now() - cache.updated_at < FRIEND_CACHE_TTL_S
        })
        .map(|cache| cache.devices)
        .unwrap_or_default()
}

/// The cached friend device holding `public_key`.
pub(crate) fn friend_device(
    user_id: &str,
    host_device_id: &str,
    public_key: &str,
) -> Option<FriendDevice> {
    friend_devices(user_id, host_device_id)
        .into_iter()
        .find(|d| d.public_key == public_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> String {
        farwing_protocol::crypto::b64(&[n; 32])
    }

    fn trusted_device(n: u8) -> TrustedDevice {
        TrustedDevice {
            device_id: device_id_of(&key(n)).unwrap(),
            public_key: key(n),
            name: format!("PC{n}"),
            grants: vec!["view".into()],
            trusted_at: 1,
            last_seen: 0,
            paired: false,
        }
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("farwing-store-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn trusted_devices_are_keyed_by_the_derived_id() {
        let dir = scratch();
        let mut stale = trusted_device(1);
        stale.device_id = "stale0000000000x".into();
        assert!(save_trusted_in(&dir, stale).is_err());
        save_trusted_in(&dir, trusted_device(1)).unwrap();
        let devices = load_trusted_in(&dir).unwrap().1.devices;
        assert_eq!(devices[0].device_id, device_id_of(&key(1)).unwrap());
        let id = devices[0].device_id.clone();
        assert!(set_trusted_grants_in(&dir, &id, &["control".into(), "bogus".into()]).unwrap());
        assert_eq!(
            load_trusted_in(&dir).unwrap().1.devices[0].grants,
            vec!["view".to_owned(), "control".to_owned()]
        );
        assert_eq!(remove_trusted_in(&dir, &id).unwrap(), 1);
        assert!(load_trusted_in(&dir).unwrap().1.devices.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
