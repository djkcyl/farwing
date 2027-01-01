//! Unified user-local storage, atomic writes, and sectioned `settings.json`.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};
#[cfg(windows)]
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
    Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
};

const SETTINGS_FILE: &str = "settings.json";
const MAX_SETTINGS_BYTES: usize = 256 * 1024;
const SETTINGS_LOCK_TIMEOUT_MS: u32 = 3_000;

fn schema_v1() -> u8 {
    1
}

#[derive(Debug, Serialize, Deserialize)]
struct SettingsDocument {
    #[serde(default = "schema_v1")]
    schema: u8,
    #[serde(flatten)]
    sections: BTreeMap<String, serde_json::Value>,
}

impl Default for SettingsDocument {
    fn default() -> Self {
        Self {
            schema: 1,
            sections: BTreeMap::new(),
        }
    }
}

pub(crate) fn user_dir() -> Result<PathBuf> {
    let base = crate::platform::paths::require_local_app_data()
        .context("无法确定当前用户的本地设置目录")?;
    ensure!(base.is_absolute(), "本地设置目录必须为绝对路径");
    Ok(base.join(crate::APP_NAME))
}

pub(crate) fn cache_dir() -> Result<PathBuf> {
    Ok(user_dir()?.join("cache"))
}

pub(crate) fn locks_dir() -> Result<PathBuf> {
    Ok(user_dir()?.join("locks"))
}

pub(crate) fn devices_dir() -> Result<PathBuf> {
    Ok(user_dir()?.join("devices"))
}

pub(crate) fn settings_path() -> Result<PathBuf> {
    Ok(user_dir()?.join(SETTINGS_FILE))
}

pub(crate) fn read_bounded(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max_bytes, "配置文件过大：{}", path.display());
    Ok(Some(bytes))
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("目标保存目录无效")?;
    fs::create_dir_all(parent)?;
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temporary = parent.join(format!(".{stem}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        replace_file(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    let src: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(src.as_ptr()),
            PCWSTR(dst.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .context("原子替换配置文件失败")
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).context("原子替换配置文件失败")
}

#[cfg(windows)]
pub(crate) struct NamedLock(HANDLE);

#[cfg(windows)]
impl Drop for NamedLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
pub(crate) fn lock_named(name: &str, timeout_ms: u32, busy_message: &str) -> Result<NamedLock> {
    use windows::core::PCWSTR;
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }?;
    let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
    if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
        unsafe {
            let _ = CloseHandle(handle);
        }
        bail!("{busy_message}");
    }
    Ok(NamedLock(handle))
}

#[cfg(not(windows))]
pub(crate) struct NamedLock(#[allow(dead_code)] File);

#[cfg(not(windows))]
pub(crate) fn lock_named(name: &str, timeout_ms: u32, busy_message: &str) -> Result<NamedLock> {
    use std::time::{Duration, Instant};
    let sanitized: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let dir = locks_dir()?;
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{sanitized}.lock"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("打开配置锁文件失败：{}", path.display()))?;
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(NamedLock(file)),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(anyhow::Error::new(error).context("锁定配置文件失败"));
            }
        }
        if Instant::now() >= deadline {
            bail!("{busy_message}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn process_settings_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct SettingsGuard {
    _named: NamedLock,
    _local: std::sync::MutexGuard<'static, ()>,
}

fn lock_settings() -> Result<SettingsGuard> {
    let local = process_settings_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let named = lock_named(
        "Local\\OpenUUYC.UserSettings",
        SETTINGS_LOCK_TIMEOUT_MS,
        "其他窗口正在保存设置，请稍后重试",
    )?;
    Ok(SettingsGuard {
        _named: named,
        _local: local,
    })
}

fn read_document(path: &Path) -> Result<SettingsDocument> {
    let Some(bytes) = read_bounded(path, MAX_SETTINGS_BYTES)? else {
        return Ok(SettingsDocument::default());
    };
    let doc: SettingsDocument = serde_json::from_slice(&bytes).context("读取配置文件失败")?;
    ensure!(doc.schema == 1, "配置文件版本不受支持");
    Ok(doc)
}

fn write_document(path: &Path, doc: &SettingsDocument) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(doc)?;
    atomic_write(path, &bytes)
}

const LEGACY_JSON_FILES: &[(&str, &str)] = &[
    ("viewer-preferences.json", "viewer"),
    ("media-preferences.json", "media"),
    ("shortcuts.json", "shortcuts"),
    ("notifications.json", "notifications"),
    ("updates.json", "updates"),
    ("mcp-settings.json", "mcp"),
    ("stream-easter-egg.json", "easter_egg"),
];

const OBSOLETE_ROOT_FILES: &[&str] = &[
    "live-logging.json",
    "decoder_probe_cache.json",
    "encoder_probe_cache.json",
    "identity.lock",
    "session.lock",
    "assist-codes.lock",
    "registration-generation.lock",
];

fn has_legacy_entries(dir: &Path) -> bool {
    LEGACY_JSON_FILES
        .iter()
        .any(|(file, _)| dir.join(file).is_file())
        || dir.join("resident-install-prompt.seen").is_file()
        || OBSOLETE_ROOT_FILES
            .iter()
            .any(|file| dir.join(file).is_file())
}

fn migrate_legacy_locked(dir: &Path) -> Result<()> {
    if !dir.exists() || !has_legacy_entries(dir) {
        return Ok(());
    }
    let path = dir.join(SETTINGS_FILE);
    let mut doc = read_document(&path)?;
    let mut dirty = false;
    let mut to_remove = Vec::new();

    for &(file_name, section) in LEGACY_JSON_FILES {
        let legacy = dir.join(file_name);
        if !legacy.is_file() {
            continue;
        }
        if doc.sections.contains_key(section) {
            to_remove.push(legacy);
            continue;
        }
        if let Ok(Some(bytes)) = read_bounded(&legacy, MAX_SETTINGS_BYTES)
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            doc.sections.insert(section.to_owned(), value);
            dirty = true;
            to_remove.push(legacy);
        }
    }

    let seen_file = dir.join("resident-install-prompt.seen");
    if seen_file.is_file() {
        if !doc.sections.contains_key("prompts") {
            doc.sections.insert(
                "prompts".to_owned(),
                serde_json::json!({ "resident_install_seen": true }),
            );
            dirty = true;
        }
        to_remove.push(seen_file);
    }

    if dirty {
        write_document(&path, &doc)?;
    }
    for legacy in to_remove {
        let _ = fs::remove_file(legacy);
    }
    for obsolete in OBSOLETE_ROOT_FILES {
        let _ = fs::remove_file(dir.join(obsolete));
    }
    Ok(())
}

fn ensure_migrated() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Ordering::Acquire) {
        return;
    }
    if !cfg!(test) {
        crate::features::viewing_settings::migrate_all_legacy_credentials();
    }
    let Ok(dir) = user_dir() else {
        return;
    };
    if !has_legacy_entries(&dir) {
        DONE.store(true, Ordering::Release);
        return;
    }
    if let Ok(_guard) = lock_settings() {
        if migrate_legacy_locked(&dir).is_ok() {
            DONE.store(true, Ordering::Release);
        }
    }
}

pub(crate) fn settings_fingerprint() -> Option<(SystemTime, u64)> {
    ensure_migrated();
    let path = settings_path().ok()?;
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

pub(crate) fn read_section_value(key: &str) -> Result<Option<serde_json::Value>> {
    ensure_migrated();
    let path = settings_path()?;
    let doc = read_document(&path)?;
    Ok(doc.sections.get(key).cloned())
}

pub(crate) fn load_section<T: DeserializeOwned + Default>(key: &str) -> Result<T> {
    match read_section_value(key)? {
        Some(value) => {
            serde_json::from_value(value).with_context(|| format!("解析配置段 {key} 失败"))
        }
        None => Ok(T::default()),
    }
}

pub(crate) fn save_section<T: Serialize>(key: &str, value: &T) -> Result<()> {
    ensure_migrated();
    let _guard = lock_settings()?;
    let dir = user_dir()?;
    let _ = migrate_legacy_locked(&dir);
    let path = dir.join(SETTINGS_FILE);
    let mut doc = read_document(&path)?;
    doc.sections
        .insert(key.to_owned(), serde_json::to_value(value)?);
    write_document(&path, &doc)
}

pub(crate) fn compare_and_swap_section<T: Serialize>(
    key: &str,
    expected: Option<&serde_json::Value>,
    value: &T,
    conflict_message: &str,
) -> Result<serde_json::Value> {
    ensure_migrated();
    let _guard = lock_settings()?;
    let dir = user_dir()?;
    let _ = migrate_legacy_locked(&dir);
    let path = dir.join(SETTINGS_FILE);
    let mut doc = read_document(&path)?;
    ensure!(doc.sections.get(key) == expected, "{conflict_message}");
    let encoded = serde_json::to_value(value)?;
    doc.sections.insert(key.to_owned(), encoded.clone());
    write_document(&path, &doc)?;
    Ok(encoded)
}
