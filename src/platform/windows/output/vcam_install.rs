//! Virtual camera COM DLL installation, uninstallation, and OS-aware backend selection.
//!
//! Policy:
//! - Windows 11 (Build >= 22000) registers ONLY the Media Foundation virtual camera source
//!   (`MF_SOURCE_CLSID`) AND registers a persistent system-lifetime virtual camera via
//!   `MFCreateVirtualCamera(System, AllUsers)`, deployed under
//!   `C:\Program Files\Common Files\OpenUUYC\vcam\` with explicit `RX` ACLs for
//!   `LOCAL SERVICE` (Windows Camera Frame Server), `ALL APPLICATION PACKAGES`, and `Users`.
//! - Windows 10 (or explicit compatibility mode) registers ONLY the DirectShow source filter
//!   (`DSHOW_FILTER_CLSID`) for both 64-bit and 32-bit applications (native + WOW6432Node).
//! - The two backends are mutually exclusive in the registry so applications never see
//!   duplicate "OpenUUYC Camera" devices.

use crate::platform::windows::components::{Operation, Status};
use anyhow::{Context, Result, ensure};
use core::ffi::c_void;
use openuuyc_vcam_protocol as proto;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HLOCAL, LocalFree, RPC_E_CHANGED_MODE};
use windows::Win32::Media::MediaFoundation::{
    IMFVirtualCamera, MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFVirtualCameraAccess,
    MFVirtualCameraAccess_AllUsers, MFVirtualCameraLifetime, MFVirtualCameraLifetime_System,
    MFVirtualCameraType, MFVirtualCameraType_SoftwareCameraSource,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_DELAY_UNTIL_REBOOT, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Registry::*;
use windows::core::{BOOL, GUID, HRESULT, Interface, PCWSTR, w};

include!(concat!(env!("OUT_DIR"), "/vcam_bundle.rs"));

const CLSID_VIDEO_INPUT_DEVICE_CATEGORY: &str = "{860BB310-5D01-11D0-BD3B-00A0C911CE86}";
const REG_STATE_SUBKEY: &str = r"SOFTWARE\OpenUUYC\VirtualCamera";
const REG_MODE_VALUE: &str = "BackendMode";
const REG_HASH_VALUE: &str = "PackageSha256";

type FnMFCreateVirtualCamera = unsafe extern "system" fn(
    MFVirtualCameraType,
    MFVirtualCameraLifetime,
    MFVirtualCameraAccess,
    PCWSTR,
    PCWSTR,
    *const GUID,
    u32,
    *mut *mut c_void,
) -> HRESULT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VcamBackend {
    /// Windows 11 `MFCreateVirtualCamera` (covers UWP, MF, browsers, DirectShow via FrameServer).
    MediaFoundation,
    /// Legacy DirectShow COM filter (x64 + x86, Windows 10 and compatibility fallback).
    DirectShow,
}

impl VcamBackend {
    pub fn label(self) -> &'static str {
        match self {
            Self::MediaFoundation => "Win11 原生",
            Self::DirectShow => "DirectShow 兼容",
        }
    }

    fn reg_value(self) -> &'static str {
        match self {
            Self::MediaFoundation => "mf",
            Self::DirectShow => "dshow",
        }
    }

    fn from_reg(value: &str) -> Option<Self> {
        match value {
            "mf" => Some(Self::MediaFoundation),
            "dshow" => Some(Self::DirectShow),
            _ => None,
        }
    }
}

pub(crate) fn is_windows_11_or_newer() -> bool {
    // Read `CurrentBuildNumber` from HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion
    // (unaffected by manifest version lies).
    read_reg_string(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        "CurrentBuildNumber",
        REG_SAM_FLAGS(0),
    )
    .and_then(|s| s.trim().parse::<u32>().ok())
    .is_some_and(|build| build >= 22000)
}

pub(crate) fn preferred_backend() -> VcamBackend {
    if is_windows_11_or_newer() {
        VcamBackend::MediaFoundation
    } else {
        VcamBackend::DirectShow
    }
}

fn install_parent_dir() -> PathBuf {
    let base = std::env::var_os("CommonProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files\Common Files"));
    base.join("OpenUUYC")
}

pub(crate) fn install_dir() -> PathBuf {
    install_parent_dir().join("vcam")
}

fn legacy_install_dir() -> PathBuf {
    let base = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    base.join("OpenUUYC").join("vcam")
}

fn bundle_tag() -> String {
    BUNDLE_SHA256
        .chars()
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase()
}

pub(crate) fn dll_paths() -> (PathBuf, PathBuf) {
    let dir = install_dir();
    let tag = bundle_tag();
    (
        dir.join(format!("openuuyc_vcam_x64_{tag}.dll")),
        dir.join(format!("openuuyc_vcam_x86_{tag}.dll")),
    )
}

fn legacy_dll_paths() -> (PathBuf, PathBuf) {
    let dir = legacy_install_dir();
    (
        dir.join("openuuyc_vcam_x64.dll"),
        dir.join("openuuyc_vcam_x86.dll"),
    )
}

fn registered_dll_exists(clsid: &str, wow64: REG_SAM_FLAGS) -> Option<PathBuf> {
    let p = PathBuf::from(clsid_dll_path(clsid, wow64)?);
    p.exists().then_some(p)
}

fn any_vcam_dll_present() -> bool {
    let (x64, _) = dll_paths();
    if x64.exists() {
        return true;
    }
    let dir = install_dir();
    if dir.join("openuuyc_vcam_x64.dll").exists() {
        return true;
    }
    if registered_dll_exists(proto::MF_SOURCE_CLSID_STR, KEY_WOW64_64KEY).is_some()
        || registered_dll_exists(proto::DSHOW_FILTER_CLSID_STR, KEY_WOW64_64KEY).is_some()
    {
        return true;
    }
    legacy_dll_paths().0.exists()
}

pub(crate) fn installed_backend() -> Option<VcamBackend> {
    let any_x64 = any_vcam_dll_present();
    if let Some(mode) = read_reg_string(
        HKEY_LOCAL_MACHINE,
        REG_STATE_SUBKEY,
        REG_MODE_VALUE,
        KEY_WOW64_64KEY,
    )
    .and_then(|v| VcamBackend::from_reg(&v))
    {
        if any_x64 {
            return Some(mode);
        }
    }
    if !any_x64 {
        return None;
    }
    if clsid_registered(proto::MF_SOURCE_CLSID_STR, KEY_WOW64_64KEY) {
        Some(VcamBackend::MediaFoundation)
    } else if clsid_registered(proto::DSHOW_FILTER_CLSID_STR, KEY_WOW64_64KEY) {
        Some(VcamBackend::DirectShow)
    } else {
        None
    }
}

/// Returns `Some(backend)` when the virtual camera is already installed on this machine
/// but needs to be updated to the current bundled DLL/registration layout.
pub(crate) fn needs_package_update() -> Option<VcamBackend> {
    let backend = installed_backend()?;
    let st = status().ok()?;
    if st.installed && !st.ready {
        Some(backend)
    } else {
        None
    }
}

pub(crate) fn status() -> Result<Status> {
    let Some(backend) = installed_backend() else {
        return Ok(Status {
            label: "未安装".to_owned(),
            installed: false,
            removable: false,
            ready: false,
        });
    };
    let (x64, x86) = dll_paths();
    let files_ok = x64.exists() && (backend == VcamBackend::MediaFoundation || x86.exists());
    let expected_x64 = x64.to_string_lossy();
    let reg_path = match backend {
        VcamBackend::MediaFoundation => clsid_dll_path(proto::MF_SOURCE_CLSID_STR, KEY_WOW64_64KEY),
        VcamBackend::DirectShow => clsid_dll_path(proto::DSHOW_FILTER_CLSID_STR, KEY_WOW64_64KEY),
    };
    let reg_ok = reg_path
        .as_deref()
        .is_some_and(|p| p.eq_ignore_ascii_case(&expected_x64));
    let any_existing_reg = reg_path.as_deref().is_some_and(|p| Path::new(p).exists());
    let hash_matches = read_reg_string(
        HKEY_LOCAL_MACHINE,
        REG_STATE_SUBKEY,
        REG_HASH_VALUE,
        KEY_WOW64_64KEY,
    )
    .is_some_and(|h| h == BUNDLE_SHA256);

    if files_ok && reg_ok && hash_matches {
        Ok(Status {
            label: format!("已安装 · {}", backend.label()),
            installed: true,
            removable: true,
            ready: true,
        })
    } else if any_existing_reg {
        Ok(Status {
            label: format!("有可用更新 · {}", backend.label()),
            installed: true,
            removable: true,
            ready: false,
        })
    } else {
        Ok(Status {
            label: "安装不完整，建议重新安装".to_owned(),
            installed: true,
            removable: true,
            ready: false,
        })
    }
}

/// Returns true if the installed virtual camera uses an accessible DLL inside
/// `Common Files\OpenUUYC\vcam` with a matching COM registration.
pub(crate) fn is_runtime_ready(backend: VcamBackend) -> bool {
    let dir = install_dir();
    let reg_x64 = match backend {
        VcamBackend::MediaFoundation => {
            registered_dll_exists(proto::MF_SOURCE_CLSID_STR, KEY_WOW64_64KEY)
        }
        VcamBackend::DirectShow => {
            registered_dll_exists(proto::DSHOW_FILTER_CLSID_STR, KEY_WOW64_64KEY)
        }
    };
    let Some(x64_path) = reg_x64 else {
        return false;
    };
    if !x64_path.starts_with(&dir) {
        return false;
    }
    if backend == VcamBackend::DirectShow {
        let Some(x86_path) = registered_dll_exists(proto::DSHOW_FILTER_CLSID_STR, KEY_WOW64_32KEY)
        else {
            return false;
        };
        if !x86_path.starts_with(&dir) {
            return false;
        }
    }
    true
}

pub(crate) fn execute(operation: Operation) -> Result<bool> {
    match operation {
        Operation::Install => install(preferred_backend()),
        Operation::Uninstall => uninstall(),
    }
}

pub(crate) fn install(backend: VcamBackend) -> Result<bool> {
    if backend == VcamBackend::MediaFoundation {
        ensure!(
            is_windows_11_or_newer(),
            "Media Foundation 虚拟摄像头需要 Windows 11 及以上版本"
        );
    }

    // Stop and remove any previous Win11 system virtual camera first so FrameServer releases
    // its module handle before we update the DLLs.
    remove_mf_system_camera();

    let parent = install_parent_dir();
    let dir = install_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("创建虚拟摄像头目录失败：{}", dir.display()))?;
    apply_vcam_acl(&parent)?;
    apply_vcam_acl(&dir)?;

    let (x64_path, x86_path) = dll_paths();
    let (x64_dll, x86_dll) = vcam_dlls();
    write_dll_atomic(&x64_path, &x64_dll)
        .context("写入 64 位虚拟摄像头 DLL 失败（若有软件正在占用摄像头，请先关闭后重试）")?;
    write_dll_atomic(&x86_path, &x86_dll)
        .context("写入 32 位虚拟摄像头 DLL 失败（若有软件正在占用摄像头，请先关闭后重试）")?;
    apply_vcam_acl(&x64_path)?;
    apply_vcam_acl(&x86_path)?;

    // Always clean both backend registrations first so Win11 never ends up with duplicate cameras.
    unregister_mf()?;
    unregister_dshow()?;

    match backend {
        VcamBackend::MediaFoundation => {
            register_mf(&x64_path)?;
            if let Err(err) = start_mf_system_camera() {
                let _ = unregister_mf();
                return Err(err);
            }
        }
        VcamBackend::DirectShow => {
            register_dshow(&x64_path, KEY_WOW64_64KEY)?;
            register_dshow(&x86_path, KEY_WOW64_32KEY)?;
        }
    }

    write_reg_string(
        HKEY_LOCAL_MACHINE,
        REG_STATE_SUBKEY,
        REG_MODE_VALUE,
        backend.reg_value(),
        KEY_WOW64_64KEY,
    )?;
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        REG_STATE_SUBKEY,
        REG_HASH_VALUE,
        BUNDLE_SHA256,
        KEY_WOW64_64KEY,
    )?;

    cleanup_old_vcam_dlls(&dir, Some((&x64_path, &x86_path)));
    cleanup_legacy_dir();
    tracing::info!(?backend, dir = %dir.display(), "virtual camera installed");
    Ok(false)
}

pub(crate) fn uninstall() -> Result<bool> {
    remove_mf_system_camera();
    unregister_mf()?;
    unregister_dshow()?;
    let _ = delete_reg_tree(HKEY_LOCAL_MACHINE, REG_STATE_SUBKEY, KEY_WOW64_64KEY);
    let dir = install_dir();
    if dir.exists() {
        cleanup_old_vcam_dlls(&dir, None);
        let _ = std::fs::remove_dir(&dir);
    }
    let parent = install_parent_dir();
    if parent.exists() {
        let _ = std::fs::remove_dir(&parent);
    }
    cleanup_legacy_dir();
    tracing::info!("virtual camera uninstalled");
    Ok(false)
}

fn schedule_delete_on_reboot(path: &Path) {
    let wide = to_wide(&path.to_string_lossy());
    let _ = unsafe {
        MoveFileExW(
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    };
}

fn cleanup_old_vcam_dlls(dir: &Path, keep: Option<(&Path, &Path)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("openuuyc_vcam_") {
            continue;
        }
        if let Some((k1, k2)) = keep
            && (path.eq_ignore_ascii_case_path(k1) || path.eq_ignore_ascii_case_path(k2))
        {
            continue;
        }
        if std::fs::remove_file(&path).is_err() {
            schedule_delete_on_reboot(&path);
        }
    }
}

trait PathEqAscii {
    fn eq_ignore_ascii_case_path(&self, other: &Path) -> bool;
}

impl PathEqAscii for Path {
    fn eq_ignore_ascii_case_path(&self, other: &Path) -> bool {
        self.to_string_lossy()
            .eq_ignore_ascii_case(&other.to_string_lossy())
    }
}

fn cleanup_legacy_dir() {
    let (legacy_x64, legacy_x86) = legacy_dll_paths();
    for path in [&legacy_x64, &legacy_x86] {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
    let legacy_dir = legacy_install_dir();
    if legacy_dir.exists() {
        let _ = std::fs::remove_dir(&legacy_dir);
    }
}

/// Apply an explicit read/execute DACL so Windows Camera Frame Server (`LOCAL SERVICE`),
/// UWP / Store apps (`ALL APPLICATION PACKAGES` + `ALL RESTRICTED APPLICATION PACKAGES`),
/// and standard `Users` can load the COM DLL while only `SYSTEM` and `Administrators` can write.
fn apply_vcam_acl(path: &Path) -> Result<()> {
    const SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)(A;OICI;0x1200a9;;;LS)(A;OICI;0x1200a9;;;AC)(A;OICI;0x1200a9;;;S-1-15-2-2)";
    let sddl_w = to_wide(SDDL);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .context("构造虚拟摄像头权限描述符失败")?;

    let mut dacl_present = BOOL(0);
    let mut dacl_defaulted = BOOL(0);
    let mut dacl: *mut ACL = core::ptr::null_mut();
    let dacl_ok =
        unsafe { GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted) };
    let path_w = to_wide(&path.to_string_lossy());
    let set_res = if dacl_ok.is_ok() && dacl_present.as_bool() && !dacl.is_null() {
        unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(path_w.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl),
                None,
            )
        }
        .ok()
    } else {
        Err(windows::core::Error::from_thread())
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    set_res.with_context(|| format!("设置虚拟摄像头目录权限失败：{}", path.display()))
}

struct ComMfGuard {
    com_init: bool,
    mf_init: bool,
}

impl ComMfGuard {
    fn new() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_init = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            hr.ok().context("初始化 COM 失败")?;
            false
        };
        let mut guard = Self {
            com_init,
            mf_init: false,
        };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .context("初始化 Media Foundation 失败")?;
        guard.mf_init = true;
        Ok(guard)
    }
}

impl Drop for ComMfGuard {
    fn drop(&mut self) {
        if self.mf_init {
            let _ = unsafe { MFShutdown() };
        }
        if self.com_init {
            unsafe { CoUninitialize() };
        }
    }
}

fn guid_from_raw(raw: (u32, u16, u16, [u8; 8])) -> GUID {
    GUID::from_values(raw.0, raw.1, raw.2, raw.3)
}

/// Register and start the persistent Win11 `MFVirtualCameraLifetime_System` virtual camera
/// so `OpenUUYC Camera` is immediately visible to OBS, Windows Camera, browsers, and meeting apps.
fn start_mf_system_camera() -> Result<()> {
    let _guard = ComMfGuard::new()?;
    let lib = unsafe { libloading::Library::new("mfsensorgroup.dll") }
        .context("无法加载 Windows 11 虚拟摄像头接口 (mfsensorgroup.dll)")?;
    let create_fn: FnMFCreateVirtualCamera = *unsafe { lib.get(b"MFCreateVirtualCamera\0") }
        .context("当前 Windows 版本不支持 MFCreateVirtualCamera")?;

    let friendly_w = to_wide(proto::FRIENDLY_NAME);
    let source_id_w = to_wide(proto::MF_SOURCE_CLSID_STR);
    let mut raw_vcam: *mut c_void = core::ptr::null_mut();
    let hr = unsafe {
        create_fn(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_System,
            MFVirtualCameraAccess_AllUsers,
            PCWSTR(friendly_w.as_ptr()),
            PCWSTR(source_id_w.as_ptr()),
            core::ptr::null(),
            0,
            &mut raw_vcam,
        )
    };
    hr.ok().context("创建 Windows 11 系统虚拟摄像头失败")?;
    ensure!(!raw_vcam.is_null(), "MFCreateVirtualCamera 返回空指针");
    let vcam: IMFVirtualCamera = unsafe { Interface::from_raw(raw_vcam) };

    let shm_key = guid_from_raw(proto::ATTR_SHM_NAME_RAW);
    let shm_w = to_wide(proto::GLOBAL_SHARED_SHM_NAME);
    unsafe {
        vcam.SetString(&shm_key, PCWSTR(shm_w.as_ptr()))
            .context("设置虚拟摄像头共享内存属性失败")?;
    }
    if let Err(err) = unsafe { vcam.Start(None) } {
        let _ = unsafe { vcam.Remove() };
        return Err(err).context("启动 Windows 11 虚拟摄像头失败（FrameServer 初始化未通过）");
    }
    // Releasing `vcam` WITHOUT calling Stop()/Remove() keeps the System-lifetime
    // virtual camera persistently registered and enabled across reboots.
    drop(vcam);
    tracing::info!("Win11 persistent system virtual camera started");
    Ok(())
}

fn remove_mf_system_camera() {
    if !is_windows_11_or_newer() {
        return;
    }
    let Ok(_guard) = ComMfGuard::new() else {
        return;
    };
    let Ok(lib) = (unsafe { libloading::Library::new("mfsensorgroup.dll") }) else {
        return;
    };
    let Ok(create_fn) = (unsafe { lib.get::<FnMFCreateVirtualCamera>(b"MFCreateVirtualCamera\0") })
    else {
        return;
    };
    let friendly_w = to_wide(proto::FRIENDLY_NAME);
    let source_id_w = to_wide(proto::MF_SOURCE_CLSID_STR);
    let mut raw_vcam: *mut c_void = core::ptr::null_mut();
    let hr = unsafe {
        create_fn(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_System,
            MFVirtualCameraAccess_AllUsers,
            PCWSTR(friendly_w.as_ptr()),
            PCWSTR(source_id_w.as_ptr()),
            core::ptr::null(),
            0,
            &mut raw_vcam,
        )
    };
    if hr.is_ok() && !raw_vcam.is_null() {
        let vcam: IMFVirtualCamera = unsafe { Interface::from_raw(raw_vcam) };
        let _ = unsafe { vcam.Stop() };
        let _ = unsafe { vcam.Remove() };
    }
}

fn write_dll_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    // If the exact versioned DLL is already on disk with identical bytes, keep it in place
    // so reinstalling the same version never fails even if FrameServer has it mapped.
    if let Ok(existing) = std::fs::read(path)
        && existing == bytes
    {
        return Ok(());
    }
    let tmp = path.with_extension("dll.new");
    std::fs::write(&tmp, bytes)?;
    if path.exists() {
        // Windows allows renaming a mapped DLL out of the way even while in use.
        let retired = path.with_extension(format!("retired-{}.dll", std::process::id()));
        let src_w = to_wide(&path.to_string_lossy());
        let dst_w = to_wide(&retired.to_string_lossy());
        if unsafe {
            MoveFileExW(
                PCWSTR(src_w.as_ptr()),
                PCWSTR(dst_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING,
            )
        }
        .is_ok()
        {
            if std::fs::remove_file(&retired).is_err() {
                schedule_delete_on_reboot(&retired);
            }
        }
    }
    let tmp_w = to_wide(&tmp.to_string_lossy());
    let path_w = to_wide(&path.to_string_lossy());
    if let Err(err) = unsafe {
        MoveFileExW(
            PCWSTR(tmp_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
    } {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow::Error::from(err))
            .with_context(|| format!("替换 {} 失败", path.display()));
    }
    Ok(())
}

fn register_mf(dll_path: &Path) -> Result<()> {
    let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{}", proto::MF_SOURCE_CLSID_STR);
    let inproc_key = format!(r"{clsid_key}\InprocServer32");
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        &clsid_key,
        "",
        proto::FRIENDLY_NAME,
        KEY_WOW64_64KEY,
    )?;
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        &inproc_key,
        "",
        &dll_path.to_string_lossy(),
        KEY_WOW64_64KEY,
    )?;
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        &inproc_key,
        "ThreadingModel",
        "Both",
        KEY_WOW64_64KEY,
    )?;
    Ok(())
}

fn unregister_mf() -> Result<()> {
    let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{}", proto::MF_SOURCE_CLSID_STR);
    let _ = delete_reg_tree(HKEY_LOCAL_MACHINE, &clsid_key, KEY_WOW64_64KEY);
    Ok(())
}

fn register_dshow(dll_path: &Path, wow64: REG_SAM_FLAGS) -> Result<()> {
    let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{}", proto::DSHOW_FILTER_CLSID_STR);
    let inproc_key = format!(r"{clsid_key}\InprocServer32");
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        &clsid_key,
        "",
        proto::FRIENDLY_NAME,
        wow64,
    )?;
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        &inproc_key,
        "",
        &dll_path.to_string_lossy(),
        wow64,
    )?;
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        &inproc_key,
        "ThreadingModel",
        "Both",
        wow64,
    )?;

    // Register under CLSID_VideoInputDeviceCategory (`{860BB310-5D01-11D0-BD3B-00A0C911CE86}`)
    // with standard DirectShow FilterData binary blob so OBS, browsers, Zoom, WeChat, etc. discover it.
    let instance_key = format!(
        r"SOFTWARE\Classes\CLSID\{}\Instance\{}",
        CLSID_VIDEO_INPUT_DEVICE_CATEGORY,
        proto::DSHOW_FILTER_CLSID_STR
    );
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        &instance_key,
        "CLSID",
        proto::DSHOW_FILTER_CLSID_STR,
        wow64,
    )?;
    write_reg_string(
        HKEY_LOCAL_MACHINE,
        &instance_key,
        "FriendlyName",
        proto::FRIENDLY_NAME,
        wow64,
    )?;
    let filter_data = build_dshow_filter_data();
    write_reg_binary(
        HKEY_LOCAL_MACHINE,
        &instance_key,
        "FilterData",
        &filter_data,
        wow64,
    )?;
    Ok(())
}

fn unregister_dshow() -> Result<()> {
    for wow64 in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
        let instance_key = format!(
            r"SOFTWARE\Classes\CLSID\{}\Instance\{}",
            CLSID_VIDEO_INPUT_DEVICE_CATEGORY,
            proto::DSHOW_FILTER_CLSID_STR
        );
        let _ = delete_reg_tree(HKEY_LOCAL_MACHINE, &instance_key, wow64);
        let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{}", proto::DSHOW_FILTER_CLSID_STR);
        let _ = delete_reg_tree(HKEY_LOCAL_MACHINE, &clsid_key, wow64);
    }
    Ok(())
}

/// Build the standard DirectShow `REGFILTER2` binary `FilterData` blob (version 2,
/// MERIT_DO_NOT_USE = 0x00200000, 1 output video capture pin).
fn build_dshow_filter_data() -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    let push_u32 = |buf: &mut Vec<u8>, v: u32| buf.extend_from_slice(&v.to_le_bytes());
    let push_guid = |buf: &mut Vec<u8>, g: (u32, u16, u16, [u8; 8])| {
        buf.extend_from_slice(&g.0.to_le_bytes());
        buf.extend_from_slice(&g.1.to_le_bytes());
        buf.extend_from_slice(&g.2.to_le_bytes());
        buf.extend_from_slice(&g.3);
    };
    let cat_off = 16u32 + 24 + 16;
    let major_off = cat_off + 16;
    let minor_off = major_off + 16;

    // Header (16 bytes)
    push_u32(&mut out, 2); // dwVersion
    push_u32(&mut out, 0x0020_0000); // MERIT_DO_NOT_USE
    push_u32(&mut out, 1); // cPins
    push_u32(&mut out, 0);

    // Pin 0 (24 bytes)
    out.extend_from_slice(b"0pi3");
    push_u32(&mut out, 0x08); // REG_PINFLAG_B_OUTPUT
    push_u32(&mut out, 0); // cInstances
    push_u32(&mut out, 1); // nMediaTypes
    push_u32(&mut out, 0); // nMediums
    push_u32(&mut out, cat_off); // clsPinCategory offset

    // MediaType 0 (16 bytes)
    out.extend_from_slice(b"0ty3");
    push_u32(&mut out, 0);
    push_u32(&mut out, major_off);
    push_u32(&mut out, minor_off);

    // GUIDs
    // PIN_CATEGORY_CAPTURE
    push_guid(
        &mut out,
        (
            0xFB6C_4281,
            0x0353,
            0x11D1,
            [0x90, 0x5F, 0x00, 0x00, 0xC0, 0xCC, 0x16, 0xBA],
        ),
    );
    // MEDIATYPE_Video
    push_guid(
        &mut out,
        (
            0x7364_6976,
            0x0000,
            0x0010,
            [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        ),
    );
    // GUID_NULL (wildcard subtype)
    push_guid(&mut out, (0, 0, 0, [0; 8]));
    out
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

fn clsid_dll_path(clsid: &str, wow64: REG_SAM_FLAGS) -> Option<String> {
    let key = format!(r"SOFTWARE\Classes\CLSID\{clsid}\InprocServer32");
    read_reg_string(HKEY_LOCAL_MACHINE, &key, "", wow64).filter(|v| !v.is_empty())
}

fn clsid_registered(clsid: &str, wow64: REG_SAM_FLAGS) -> bool {
    clsid_dll_path(clsid, wow64).is_some()
}

fn read_reg_string(root: HKEY, subkey: &str, value: &str, wow64: REG_SAM_FLAGS) -> Option<String> {
    let subkey_w = to_wide(subkey);
    let value_w = to_wide(value);
    let mut hkey = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ | wow64,
            &mut hkey,
        )
    }
    .is_err()
    {
        return None;
    }
    let mut ty = REG_NONE;
    let mut bytes = 0u32;
    let ok = unsafe {
        RegQueryValueExW(
            hkey,
            if value.is_empty() {
                w!("")
            } else {
                PCWSTR(value_w.as_ptr())
            },
            None,
            Some(&mut ty),
            None,
            Some(&mut bytes),
        )
    };
    if ok.is_err() || (ty != REG_SZ && ty != REG_EXPAND_SZ) || bytes < 2 {
        let _ = unsafe { RegCloseKey(hkey) };
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let ok = unsafe {
        RegQueryValueExW(
            hkey,
            if value.is_empty() {
                w!("")
            } else {
                PCWSTR(value_w.as_ptr())
            },
            None,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    let _ = unsafe { RegCloseKey(hkey) };
    if ok.is_err() {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn write_reg_string(
    root: HKEY,
    subkey: &str,
    value: &str,
    data: &str,
    wow64: REG_SAM_FLAGS,
) -> Result<()> {
    let subkey_w = to_wide(subkey);
    let value_w = to_wide(value);
    let data_w = to_wide(data);
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE | wow64,
            None,
            &mut hkey,
            None,
        )
    }
    .ok()
    .with_context(|| format!("创建注册表项失败：{subkey}"))?;
    let bytes =
        unsafe { core::slice::from_raw_parts(data_w.as_ptr().cast::<u8>(), data_w.len() * 2) };
    let res = unsafe {
        RegSetValueExW(
            hkey,
            if value.is_empty() {
                w!("")
            } else {
                PCWSTR(value_w.as_ptr())
            },
            Some(0),
            REG_SZ,
            Some(bytes),
        )
    };
    let _ = unsafe { RegCloseKey(hkey) };
    res.ok()
        .with_context(|| format!("写入注册表值失败：{subkey}\\{value}"))
}

fn write_reg_binary(
    root: HKEY,
    subkey: &str,
    value: &str,
    data: &[u8],
    wow64: REG_SAM_FLAGS,
) -> Result<()> {
    let subkey_w = to_wide(subkey);
    let value_w = to_wide(value);
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE | wow64,
            None,
            &mut hkey,
            None,
        )
    }
    .ok()
    .with_context(|| format!("创建注册表项失败：{subkey}"))?;
    let res = unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            Some(0),
            REG_BINARY,
            Some(data),
        )
    };
    let _ = unsafe { RegCloseKey(hkey) };
    res.ok()
        .with_context(|| format!("写入注册表二进制值失败：{subkey}\\{value}"))
}

fn delete_reg_tree(root: HKEY, subkey: &str, wow64: REG_SAM_FLAGS) -> Result<()> {
    let subkey_w = to_wide(subkey);
    let mut hkey = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_ALL_ACCESS | wow64,
            &mut hkey,
        )
    }
    .is_ok()
    {
        let _ = unsafe { RegDeleteTreeW(hkey, None) };
        let _ = unsafe { RegCloseKey(hkey) };
    }
    let _ = unsafe { RegDeleteKeyExW(root, PCWSTR(subkey_w.as_ptr()), wow64.0, Some(0)) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_vcam_dlls_and_filter_data_valid() {
        let (x64_dll, x86_dll) = vcam_dlls();
        assert!(x64_dll.starts_with(b"MZ"), "x64 DLL must be valid PE");
        assert!(x86_dll.starts_with(b"MZ"), "x86 DLL must be valid PE");
        assert_eq!(BUNDLE_SHA256.len(), 64);
        let blob = build_dshow_filter_data();
        assert_eq!(&blob[0..4], &2u32.to_le_bytes()); // REGFILTER2 v2
        assert_eq!(&blob[16..20], b"0pi3");
        assert_eq!(&blob[40..44], b"0ty3");
        assert_eq!(blob.len(), 16 + 24 + 16 + 48);
    }
}
