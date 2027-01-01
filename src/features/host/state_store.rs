//! Unified per-scope host state (`<base>/host/<scope>.json`), replacing
//! separate `host-privacy-screen-<scope>.json` and `host-system-controls-<scope>.json`.
use super::privacy_screen::{PS_ENHANCED, PS_NORMAL, PS_NOT_SET};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

fn default_privacy_type() -> i32 {
    PS_NOT_SET
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct ScopedState {
    #[serde(default = "default_privacy_type")]
    pub privacy_desired_type: i32,
    pub keep_mute: bool,
    pub mute_permanent: bool,
    pub auto_lock: bool,
}

impl Default for ScopedState {
    fn default() -> Self {
        Self {
            privacy_desired_type: PS_NOT_SET,
            keep_mute: false,
            mute_permanent: false,
            auto_lock: false,
        }
    }
}

impl ScopedState {
    fn sanitize(mut self) -> Self {
        if !matches!(self.privacy_desired_type, PS_NOT_SET | PS_NORMAL | PS_ENHANCED) {
            self.privacy_desired_type = PS_NOT_SET;
        }
        self
    }
}

#[derive(Deserialize)]
struct LegacyPrivacy {
    desired_type: i32,
}

#[derive(Deserialize)]
struct LegacySystemControls {
    #[serde(default)]
    keep_mute: bool,
    #[serde(default)]
    mute_permanent: bool,
    #[serde(default)]
    auto_lock: bool,
}

fn io_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(crate) fn is_valid_scope(scope: &str) -> bool {
    scope.len() == 64 && scope.bytes().all(|b| b.is_ascii_hexdigit())
}

fn base_dir() -> Option<PathBuf> {
    if crate::platform::windows::host_service::resident::is_owner() {
        return crate::platform::windows::host_service::vault::root().ok();
    }
    crate::storage::user_dir().ok()
}

fn state_path_in(base: &Path, scope: &str) -> Option<PathBuf> {
    is_valid_scope(scope).then(|| base.join("host").join(format!("{scope}.json")))
}

fn legacy_privacy_path(base: &Path, scope: &str) -> PathBuf {
    base.join(format!("host-privacy-screen-{scope}.json"))
}

fn legacy_sysctrl_path(base: &Path, scope: &str) -> PathBuf {
    base.join(format!("host-system-controls-{scope}.json"))
}

fn read_state_in(base: &Path, scope: &str) -> Option<ScopedState> {
    let path = state_path_in(base, scope)?;
    if let Ok(bytes) = fs::read(&path)
        && let Ok(state) = serde_json::from_slice::<ScopedState>(&bytes)
    {
        return Some(state.sanitize());
    }
    let mut merged = ScopedState::default();
    let mut found_legacy = false;
    let legacy_privacy = legacy_privacy_path(base, scope);
    if let Ok(bytes) = fs::read(&legacy_privacy)
        && let Ok(legacy) = serde_json::from_slice::<LegacyPrivacy>(&bytes)
        && matches!(legacy.desired_type, PS_NOT_SET | PS_NORMAL | PS_ENHANCED)
    {
        merged.privacy_desired_type = legacy.desired_type;
        found_legacy = true;
    }
    let legacy_sysctrl = legacy_sysctrl_path(base, scope);
    if let Ok(bytes) = fs::read(&legacy_sysctrl)
        && let Ok(legacy) = serde_json::from_slice::<LegacySystemControls>(&bytes)
    {
        merged.keep_mute = legacy.keep_mute;
        merged.mute_permanent = legacy.mute_permanent;
        merged.auto_lock = legacy.auto_lock;
        found_legacy = true;
    }
    if found_legacy {
        if save_state_in(base, scope, merged).is_ok() {
            let _ = fs::remove_file(&legacy_privacy);
            let _ = fs::remove_file(&legacy_sysctrl);
        }
        return Some(merged);
    }
    None
}

fn save_state_in(base: &Path, scope: &str, state: ScopedState) -> Result<()> {
    let Some(path) = state_path_in(base, scope) else {
        return Ok(());
    };
    let bytes = serde_json::to_vec_pretty(&state.sanitize())?;
    crate::storage::atomic_write(&path, &bytes)
}

pub(super) fn load(scope: &str) -> ScopedState {
    let _guard = io_lock().lock().unwrap_or_else(|e| e.into_inner());
    base_dir()
        .and_then(|dir| read_state_in(&dir, scope))
        .unwrap_or_default()
}

pub(super) fn update(scope: &str, edit: impl FnOnce(&mut ScopedState)) {
    let _guard = io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let Some(dir) = base_dir() else {
        return;
    };
    let mut state = read_state_in(&dir, scope).unwrap_or_default();
    edit(&mut state);
    if save_state_in(&dir, scope, state).is_ok() {
        let _ = fs::remove_file(legacy_privacy_path(&dir, scope));
        let _ = fs::remove_file(legacy_sysctrl_path(&dir, scope));
    }
}

fn collect_scopes(dir: &Path) -> Result<BTreeSet<String>> {
    use crate::platform::windows::components::files::reject_reparse;
    let mut scopes = BTreeSet::new();
    let host_dir = dir.join("host");
    if host_dir.exists() {
        reject_reparse(&host_dir)?;
        for entry in fs::read_dir(&host_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if let Some(scope) = text.strip_suffix(".json")
                && is_valid_scope(scope)
            {
                reject_reparse(&entry.path())?;
                if entry.file_type()?.is_file() {
                    scopes.insert(scope.to_owned());
                }
            }
        }
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let scope = text
            .strip_prefix("host-privacy-screen-")
            .or_else(|| text.strip_prefix("host-system-controls-"))
            .and_then(|s| s.strip_suffix(".json"));
        if let Some(scope) = scope
            && is_valid_scope(scope)
        {
            reject_reparse(&entry.path())?;
            if entry.file_type()?.is_file() {
                scopes.insert(scope.to_owned());
            }
        }
    }
    Ok(scopes)
}

pub(crate) fn transfer_preferences(to_service: bool) -> Result<()> {
    let _guard = io_lock().lock().unwrap_or_else(|e| e.into_inner());
    let Ok(portable) = crate::storage::user_dir() else {
        return Ok(());
    };
    let service = crate::platform::windows::host_service::vault::root()?;
    let (from, to) = if to_service {
        (portable, service)
    } else {
        (service, portable)
    };
    if !from.exists() {
        return Ok(());
    }
    use crate::platform::windows::components::files::reject_reparse;
    reject_reparse(&from)?;
    let target_host = to.join("host");
    if target_host.exists() {
        reject_reparse(&target_host)?;
    }
    for scope in collect_scopes(&from)? {
        let Some(target) = state_path_in(&to, &scope) else {
            continue;
        };
        if to_service && target.exists() {
            continue;
        }
        if let Some(value) = read_state_in(&from, &scope) {
            let _ = save_state_in(&to, &scope, value);
        }
    }
    Ok(())
}
