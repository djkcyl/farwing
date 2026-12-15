//! The bandwidth each controller device reached in its last session over
//! each kind of route, so the next session starts near it instead of at a
//! fixed fraction of the tier (`docs/protocol/v2-design.md` §6, start
//! bitrate). A laptop last seen on the local network must not start a
//! session across the internet at the local network's rate: its first
//! keyframe would flood the slower link.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_AGE_SECONDS: i64 = 7 * 24 * 3600;
const ENTRIES: usize = 64;
/// Sessions shorter than this did not converge.
pub(crate) const MIN_SESSION: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    devices: BTreeMap<String, Entry>,
    /// The tier automatic quality settled at with each device.
    #[serde(default)]
    settled: BTreeMap<String, Settled>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Settled {
    tier: crate::media::geometry::Tier,
    saved_at: i64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Entry {
    bps: u32,
    saved_at: i64,
}

static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn path() -> Option<std::path::PathBuf> {
    Some(
        crate::product::local_data_dir()
            .ok()?
            .join("cache")
            .join("bandwidth.json"),
    )
}

fn read() -> Store {
    path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Where `device` was reached over `route` (`LAN`, `P2P`, `relay`).
fn key(device: &str, route: &str) -> String {
    format!("{device}@{route}")
}

/// The last estimate for `device` over `route`, if recent.
pub(crate) fn remembered(device: &str, route: &str) -> Option<u32> {
    if device.is_empty() {
        return None;
    }
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let now = chrono::Utc::now().timestamp();
    read()
        .devices
        .get(&key(device, route))
        .filter(|entry| now - entry.saved_at < MAX_AGE_SECONDS && entry.bps > 0)
        .map(|entry| entry.bps)
}

/// Record the estimate a session with `device` over `route` converged to.
pub(crate) fn remember(device: &str, route: &str, bps: u32) {
    if device.is_empty() || bps == 0 {
        return;
    }
    let Some(path) = path() else {
        return;
    };
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = read();
    let now = chrono::Utc::now().timestamp();
    store
        .devices
        .retain(|_, entry| now - entry.saved_at < MAX_AGE_SECONDS);
    store.devices.insert(
        key(device, route),
        Entry {
            bps,
            saved_at: now,
        },
    );
    while store.devices.len() > ENTRIES {
        let oldest = store
            .devices
            .iter()
            .min_by_key(|(_, entry)| entry.saved_at)
            .map(|(device, _)| device.clone());
        match oldest {
            Some(device) => store.devices.remove(&device),
            None => break,
        };
    }
    let result = (|| -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, serde_json::to_vec(&store)?)?;
        Ok(())
    })();
    if let Err(error) = result {
        tracing::debug!(%error, "bandwidth memory could not be saved");
    }
}

/// The tier automatic quality settled at in the last session with
/// `device`, if recent: the next one starts there.
pub(crate) fn remembered_tier(device: &str) -> Option<crate::media::geometry::Tier> {
    if device.is_empty() {
        return None;
    }
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let now = chrono::Utc::now().timestamp();
    read()
        .settled
        .get(device)
        .filter(|entry| now - entry.saved_at < MAX_AGE_SECONDS)
        .map(|entry| entry.tier)
}

/// Record the tier automatic quality settled at with `device`.
pub(crate) fn remember_tier(device: &str, tier: crate::media::geometry::Tier) {
    if device.is_empty() {
        return;
    }
    let Some(path) = path() else {
        return;
    };
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = read();
    let now = chrono::Utc::now().timestamp();
    store
        .settled
        .retain(|_, entry| now - entry.saved_at < MAX_AGE_SECONDS);
    store.settled.insert(
        device.to_owned(),
        Settled {
            tier,
            saved_at: now,
        },
    );
    while store.settled.len() > ENTRIES {
        let oldest = store
            .settled
            .iter()
            .min_by_key(|(_, entry)| entry.saved_at)
            .map(|(device, _)| device.clone());
        match oldest {
            Some(device) => store.settled.remove(&device),
            None => break,
        };
    }
    let result = (|| -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, serde_json::to_vec(&store)?)?;
        Ok(())
    })();
    if let Err(error) = result {
        tracing::debug!(%error, "automatic tier memory could not be saved");
    }
}
