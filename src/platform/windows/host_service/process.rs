//! Privileged helper lifecycle. Executable identity and active session are checked
//! before attaching a channel; children belong to a kill-on-close job.
use super::pipe::Handle;
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        Foundation::*,
        Security::*,
        System::{JobObjects::*, RemoteDesktop::*, Threading::*},
    },
    core::{PCWSTR, PWSTR, w},
};

pub(crate) fn session(pid: u32) -> Result<u32> {
    let mut session = 0;
    unsafe {
        ProcessIdToSessionId(pid, &mut session)?;
    }
    Ok(session)
}
pub(crate) fn active_session() -> u32 {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<(std::time::Instant, u32)>>> =
        std::sync::OnceLock::new();
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some((when, session)) = *cache
        && when.elapsed() < std::time::Duration::from_millis(100)
    {
        return session;
    }
    let session = query_active_session();
    *cache = Some((std::time::Instant::now(), session));
    session
}
fn query_active_session() -> u32 {
    unsafe {
        let console = WTSGetActiveConsoleSessionId();
        let mut sessions = std::ptr::null_mut();
        let mut count = 0;
        if WTSEnumerateSessionsW(None, 0, 1, &mut sessions, &mut count).is_err() {
            return console;
        }
        let selected = if !sessions.is_null() && count <= 4096 {
            let rows = std::slice::from_raw_parts(sessions, count as usize);
            rows.iter()
                .find(|s| s.State == WTSActive && s.SessionId == console)
                .or_else(|| rows.iter().find(|s| s.State == WTSActive))
                .map(|s| s.SessionId)
                .unwrap_or(console)
        } else {
            console
        };
        if !sessions.is_null() {
            WTSFreeMemory(sessions.cast());
        }
        selected
    }
}
pub(crate) fn image(pid: u32) -> Result<std::path::PathBuf> {
    let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? });
    let mut path = vec![0u16; 32768];
    let mut size = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut size,
        )?;
    }
    Ok(String::from_utf16(&path[..size as usize])?.into())
}
pub(crate) fn verify_image(pid: u32) -> Result<()> {
    verify_path(image(pid)?)
}
pub(crate) fn verify_path(path: std::path::PathBuf) -> Result<()> {
    ensure!(
        image_hash(&path)? == image_hash(&std::env::current_exe()?)?,
        "被控服务版本或身份不匹配"
    );
    Ok(())
}
pub(crate) fn image_hash(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut bytes = [0; 65536];
    loop {
        let n = file.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        digest.update(&bytes[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}
fn privilege(name: PCWSTR) -> Result<()> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )?;
    }
    let token = Handle(token);
    let mut luid = LUID::default();
    unsafe {
        LookupPrivilegeValueW(None, name, &mut luid)?;
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    unsafe {
        AdjustTokenPrivileges(token.0, false, Some(&privileges), 0, None, None)?;
        ensure!(
            GetLastError() != ERROR_NOT_ALL_ASSIGNED,
            "被控服务缺少系统权限"
        );
    }
    Ok(())
}
pub(crate) struct Agent {
    pub process: Handle,
    pub pid: u32,
    _job: Handle,
    stop: Option<Handle>,
}
impl Agent {
    pub fn start_user(session: u32) -> Result<Self> {
        Self::start_role(session, "", "user-background")
    }
    pub fn start(session: u32, pipe: &str) -> Result<Self> {
        Self::start_role(session, pipe, "input-agent")
    }
    pub fn start_capture(session: u32, pipe: &str) -> Result<Self> {
        Self::start_role(session, pipe, "capture-agent")
    }
    pub fn start_resident(session: u32) -> Result<Self> {
        Self::start_role(session, "", "host-resident")
    }
    pub fn stop_gracefully(self) {
        if let Some(stop) = &self.stop {
            unsafe {
                let _ = SetEvent(stop.0);
                let _ = WaitForSingleObject(self.process.0, 8000);
            }
        }
    }
    fn start_role(session: u32, pipe: &str, role: &str) -> Result<Self> {
        ensure!(session != u32::MAX, "当前没有可用的Windows会话");
        privilege(w!("SeTcbPrivilege"))?;
        privilege(w!("SeAssignPrimaryTokenPrivilege"))?;
        privilege(w!("SeIncreaseQuotaPrivilege"))?;
        let primary = if role == "user-background" {
            let mut token = HANDLE::default();
            unsafe {
                WTSQueryUserToken(session, &mut token)?;
            }
            Handle(token)
        } else {
            let mut token = HANDLE::default();
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE | TOKEN_QUERY,
                    &mut token,
                )?;
            }
            let token = Handle(token);
            let mut primary = HANDLE::default();
            unsafe {
                DuplicateTokenEx(
                    token.0,
                    TOKEN_ALL_ACCESS,
                    None,
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut primary,
                )?;
            }
            let primary = Handle(primary);
            unsafe {
                SetTokenInformation(
                    primary.0,
                    TokenSessionId,
                    (&session as *const u32).cast(),
                    4,
                )?;
                if role == "host-resident" {
                    // Only the already privileged interactive resident draws
                    // host overlays. GUI/files/clipboard keep their user token.
                    let enabled = 1u32;
                    if let Err(error) = SetTokenInformation(
                        primary.0,
                        TokenUIAccess,
                        (&enabled as *const u32).cast(),
                        4,
                    ) {
                        tracing::warn!(%error, "host overlay UIAccess unavailable; fullscreen annotations may be occluded");
                    }
                }
            }
            primary
        };
        let job = Handle(unsafe { CreateJobObjectW(None, None)? });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = if role == "user-background" {
            JOB_OBJECT_LIMIT_BREAKAWAY_OK
        } else {
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        };
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )?;
        }
        let exe = std::env::current_exe()?;
        let exe = exe
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("被控服务路径无效"))?;
        ensure!(
            !exe.contains('"') && !pipe.contains('"'),
            "被控服务参数无效"
        );
        let stop = if role == "host-resident" {
            let name: Vec<u16> = format!(
                "Global\\OpenUUYC.Resident.Stop.{}.{}",
                std::process::id(),
                session
            )
            .encode_utf16()
            .chain(Some(0))
            .collect();
            Some(Handle(unsafe {
                CreateEventW(None, true, false, PCWSTR(name.as_ptr()))?
            }))
        } else {
            None
        };
        let arguments = if role == "host-resident" {
            String::new()
        } else {
            format!(" --pipe \"{pipe}\"")
        };
        let mut command: Vec<u16> = if role == "user-background" {
            // The GUI owns the tray preference in the logged-in user's HKCU.
            // The backend must run even when automatic tray creation is off.
            format!("\"{exe}\" gui --background --service-launched")
        } else {
            format!(
                "\"{exe}\" {role}{arguments} --parent {}",
                std::process::id()
            )
        }
        .encode_utf16()
        .chain(Some(0))
        .collect();
        let path: Vec<u16> = exe.encode_utf16().chain(Some(0)).collect();
        let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        struct Environment(*mut std::ffi::c_void);
        impl Drop for Environment {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        let _ =
                            windows::Win32::System::Environment::DestroyEnvironmentBlock(self.0);
                    }
                }
            }
        }
        let mut environment = Environment(std::ptr::null_mut());
        if role == "user-background" {
            unsafe {
                windows::Win32::System::Environment::CreateEnvironmentBlock(
                    &mut environment.0,
                    Some(primary.0),
                    false,
                )?;
            }
        }
        let mut info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                Some(primary.0),
                PCWSTR(path.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                (!environment.0.is_null()).then_some(environment.0.cast_const()),
                None,
                &startup,
                &mut info,
            )?;
        }
        let process = Handle(info.hProcess);
        let thread = Handle(info.hThread);
        if let Err(error) = unsafe { AssignProcessToJobObject(job.0, process.0) } {
            unsafe {
                let _ = TerminateProcess(process.0, 1);
            }
            return Err(error.into());
        }
        if unsafe { ResumeThread(thread.0) } == u32::MAX {
            anyhow::bail!("无法启动输入会话进程")
        }
        Ok(Self {
            process,
            pid: info.dwProcessId,
            _job: job,
            stop,
        })
    }
    pub fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT }
    }
}

fn token_is_elevated(token: HANDLE) -> Result<bool> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of_val(&elevation) as u32,
            &mut needed,
        )?;
    }
    Ok(elevation.TokenIsElevated != 0)
}

pub(crate) fn is_current_elevated() -> Result<bool> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
    }
    let token = Handle(token);
    token_is_elevated(token.0)
}

pub(crate) fn is_process_elevated(pid: u32) -> Result<bool> {
    let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? });
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(process.0, TOKEN_QUERY, &mut token)?;
    }
    let token = Handle(token);
    token_is_elevated(token.0)
}

pub(crate) fn session_user_sid(session: u32) -> Result<String> {
    ensure!(session != u32::MAX, "当前没有可用的Windows会话");
    let mut token = HANDLE::default();
    unsafe {
        WTSQueryUserToken(session, &mut token)?;
    }
    let token = Handle(token);
    super::vault::token_sid(token.0)
}

fn query_elevated_primary_token(session: u32) -> Result<Handle> {
    ensure!(session != u32::MAX, "当前没有可用的Windows会话");
    let mut raw_user = HANDLE::default();
    unsafe {
        WTSQueryUserToken(session, &mut raw_user)?;
    }
    let user_token = Handle(raw_user);
    let user_sid = super::vault::token_sid(user_token.0)?;
    ensure!(user_sid != "S-1-5-18", "不能使用 SYSTEM 令牌启动终端");

    let mut elevation_type = TOKEN_ELEVATION_TYPE::default();
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(
            user_token.0,
            TokenElevationType,
            Some((&mut elevation_type as *mut TOKEN_ELEVATION_TYPE).cast()),
            std::mem::size_of_val(&elevation_type) as u32,
            &mut needed,
        )?;
    }

    let source = if elevation_type == TokenElevationTypeFull {
        user_token
    } else if elevation_type == TokenElevationTypeLimited {
        let mut linked = TOKEN_LINKED_TOKEN::default();
        let mut linked_needed = 0u32;
        unsafe {
            GetTokenInformation(
                user_token.0,
                TokenLinkedToken,
                Some((&mut linked as *mut TOKEN_LINKED_TOKEN).cast()),
                std::mem::size_of_val(&linked) as u32,
                &mut linked_needed,
            )?;
        }
        let linked_token = Handle(linked.LinkedToken);
        ensure!(
            super::vault::token_sid(linked_token.0)? == user_sid,
            "关联提权令牌与当前用户不匹配"
        );
        ensure!(
            token_is_elevated(linked_token.0)?,
            "关联令牌未具备管理员权限"
        );
        linked_token
    } else if token_is_elevated(user_token.0)? {
        user_token
    } else {
        anyhow::bail!("当前登录的 Windows 账户没有管理员权限");
    };

    let mut primary = HANDLE::default();
    unsafe {
        DuplicateTokenEx(
            source.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )?;
    }
    let primary = Handle(primary);
    unsafe {
        SetTokenInformation(
            primary.0,
            TokenSessionId,
            (&session as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )?;
    }
    Ok(primary)
}

pub(crate) fn can_elevate_session_user(session: u32) -> Result<bool> {
    if session == u32::MAX {
        return Ok(false);
    }
    let mut raw_user = HANDLE::default();
    if unsafe { WTSQueryUserToken(session, &mut raw_user) }.is_err() {
        return Ok(false);
    }
    let user_token = Handle(raw_user);
    let mut elevation_type = TOKEN_ELEVATION_TYPE::default();
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(
            user_token.0,
            TokenElevationType,
            Some((&mut elevation_type as *mut TOKEN_ELEVATION_TYPE).cast()),
            std::mem::size_of_val(&elevation_type) as u32,
            &mut needed,
        )?;
    }
    if elevation_type == TokenElevationTypeFull {
        return Ok(true);
    }
    if elevation_type == TokenElevationTypeLimited {
        let mut linked = TOKEN_LINKED_TOKEN::default();
        let mut linked_needed = 0u32;
        if unsafe {
            GetTokenInformation(
                user_token.0,
                TokenLinkedToken,
                Some((&mut linked as *mut TOKEN_LINKED_TOKEN).cast()),
                std::mem::size_of_val(&linked) as u32,
                &mut linked_needed,
            )
        }
        .is_ok()
        {
            let linked_token = Handle(linked.LinkedToken);
            return token_is_elevated(linked_token.0);
        }
        return Ok(false);
    }
    token_is_elevated(user_token.0)
}

/// Spawns a detached `OpenUUYC.exe terminal-daemon --elevated` in `session`
/// using the active logged-in user's elevated administrator token (never SYSTEM).
pub(crate) fn spawn_elevated_terminal_daemon(session: u32) -> Result<()> {
    privilege(w!("SeTcbPrivilege"))?;
    privilege(w!("SeAssignPrimaryTokenPrivilege"))?;
    privilege(w!("SeIncreaseQuotaPrivilege"))?;
    let primary = query_elevated_primary_token(session)?;
    let exe = std::env::current_exe()?;
    let exe = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("无法定位程序路径以启动管理员终端守护进程"))?;
    ensure!(!exe.contains('"'), "程序路径包含非法引号");
    let path: Vec<u16> = exe.encode_utf16().chain(Some(0)).collect();
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    struct Environment(*mut std::ffi::c_void);
    impl Drop for Environment {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = windows::Win32::System::Environment::DestroyEnvironmentBlock(self.0);
                }
            }
        }
    }
    let mut environment = Environment(std::ptr::null_mut());
    unsafe {
        windows::Win32::System::Environment::CreateEnvironmentBlock(
            &mut environment.0,
            Some(primary.0),
            false,
        )?;
    }
    let base_flags =
        CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT;
    let try_spawn = |flags: PROCESS_CREATION_FLAGS| -> windows::core::Result<()> {
        let mut command: Vec<u16> = format!("\"{exe}\" terminal-daemon --elevated")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                Some(primary.0),
                PCWSTR(path.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                (!environment.0.is_null()).then_some(environment.0.cast_const()),
                None,
                &startup,
                &mut info,
            )?;
        }
        let _proc = Handle(info.hProcess);
        let _thread = Handle(info.hThread);
        Ok(())
    };
    match try_spawn(base_flags | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            try_spawn(base_flags)?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Resolves the `LOCALAPPDATA` folder for `pid` directly from its Windows token
/// rather than trusting any path string supplied over IPC.
pub(crate) fn caller_local_appdata(pid: u32) -> Result<std::path::PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{
            FOLDERID_LocalAppData, KF_FLAG_RETURN_FILTER_REDIRECTION_TARGET, SHGetKnownFolderPath,
        },
    };
    let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? });
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(process.0, TOKEN_QUERY | TOKEN_IMPERSONATE, &mut token)?;
    }
    let token = Handle(token);
    let raw = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_LocalAppData,
            KF_FLAG_RETURN_FILTER_REDIRECTION_TARGET,
            Some(token.0),
        )?
    };
    let text = unsafe { raw.to_string() };
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(std::path::PathBuf::from(text?))
}

/// Spawns a detached LocalSystem updater worker outside the service's job so
/// stopping `OpenUUYCInputService` during replacement cannot terminate it.
pub(crate) fn spawn_detached_system_updater(
    exe: &std::path::Path,
    owner_sid: &str,
    stage_id: &str,
    wait_pid: u32,
    resume: bool,
    relaunch_session: Option<u32>,
) -> Result<()> {
    use std::os::windows::process::CommandExt;
    crate::platform::windows::components::files::reject_reparse(exe)?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("apply-service-update")
        .arg("--owner")
        .arg(owner_sid)
        .arg("--stage")
        .arg(stage_id)
        .arg("--wait-pid")
        .arg(wait_pid.to_string());
    if resume {
        cmd.arg("--resume");
    }
    if let Some(session) = relaunch_session {
        cmd.arg("--relaunch-session").arg(session.to_string());
    }
    if let Some(parent) = exe.parent() {
        cmd.current_dir(parent);
    }
    // DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB
    const FLAGS: u32 = 0x0000_0008 | 0x0800_0000 | 0x0100_0000;
    let spawn = cmd.creation_flags(FLAGS).spawn();
    if spawn.is_err() {
        // Fallback without CREATE_BREAKAWAY_FROM_JOB if SCM job disallows breakaway.
        let mut retry = std::process::Command::new(exe);
        retry
            .arg("apply-service-update")
            .arg("--owner")
            .arg(owner_sid)
            .arg("--stage")
            .arg(stage_id)
            .arg("--wait-pid")
            .arg(wait_pid.to_string());
        if resume {
            retry.arg("--resume");
        }
        if let Some(session) = relaunch_session {
            retry.arg("--relaunch-session").arg(session.to_string());
        }
        if let Some(parent) = exe.parent() {
            retry.current_dir(parent);
        }
        retry.creation_flags(0x0000_0008 | 0x0800_0000).spawn()?;
    }
    Ok(())
}

/// Launches the installed `OpenUUYC.exe gui` in `session` under the logged-in
/// owner's ordinary Medium-IL user token (never elevated).
pub(crate) fn launch_installed_gui_for_owner(session: u32, expected_owner_sid: &str) -> Result<()> {
    ensure!(session != u32::MAX, "目标用户会话不可用");
    let exe = crate::platform::windows::components::application::image()?;
    crate::platform::windows::components::application::verify_directory(
        exe.parent()
            .ok_or_else(|| anyhow::anyhow!("安装路径无效"))?,
    )?;
    ensure!(exe.is_file(), "已安装程序缺失");
    let exe_str = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("已安装程序路径无效"))?;
    ensure!(!exe_str.contains('"'), "已安装程序路径无效");

    privilege(w!("SeTcbPrivilege"))?;
    privilege(w!("SeAssignPrimaryTokenPrivilege"))?;
    privilege(w!("SeIncreaseQuotaPrivilege"))?;

    let mut token = HANDLE::default();
    unsafe {
        WTSQueryUserToken(session, &mut token)?;
    }
    let primary = Handle(token);
    ensure!(
        super::vault::token_sid(primary.0)? == expected_owner_sid,
        "活动会话用户与服务安装者不匹配，跳过自动打开界面"
    );

    struct Environment(*mut std::ffi::c_void);
    impl Drop for Environment {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = windows::Win32::System::Environment::DestroyEnvironmentBlock(self.0);
                }
            }
        }
    }
    let mut environment = Environment(std::ptr::null_mut());
    unsafe {
        windows::Win32::System::Environment::CreateEnvironmentBlock(
            &mut environment.0,
            Some(primary.0),
            false,
        )?;
    }
    let mut command: Vec<u16> = format!("\"{exe_str}\" gui")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let path: Vec<u16> = exe_str.encode_utf16().chain(Some(0)).collect();
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessAsUserW(
            Some(primary.0),
            PCWSTR(path.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            (!environment.0.is_null()).then_some(environment.0.cast_const()),
            None,
            &startup,
            &mut info,
        )?;
    }
    let _process = Handle(info.hProcess);
    let _thread = Handle(info.hThread);
    Ok(())
}

/// Launches the installed `OpenUUYC.exe gui` under the interactive desktop shell's
/// Medium-IL (non-elevated) user token when called from an elevated admin updater.
pub(crate) fn launch_installed_gui_unelevated() -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, GetShellWindow, GetWindowThreadProcessId,
    };
    let exe = crate::platform::windows::components::application::image()?;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("安装路径无效"))?;
    crate::platform::windows::components::application::verify_directory(dir)?;
    ensure!(exe.is_file(), "已安装程序缺失");
    let exe_str = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("已安装程序路径无效"))?;
    let dir_str = dir
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("安装目录路径无效"))?;
    ensure!(
        !exe_str.contains('"') && !dir_str.contains('"'),
        "已安装程序路径无效"
    );

    if !is_current_elevated().unwrap_or(false) {
        return crate::platform::windows::components::application::start_installed([
            std::ffi::OsString::from("gui"),
        ]);
    }

    let _ = privilege(w!("SeImpersonatePrivilege"));
    let shell_hwnd = unsafe { GetShellWindow() };
    ensure!(!shell_hwnd.0.is_null(), "当前桌面 Shell 不可用");
    let mut shell_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(shell_hwnd, Some(&mut shell_pid));
    }
    ensure!(shell_pid != 0, "无法定位桌面 Shell 进程");
    let shell_proc = Handle(unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, shell_pid)?
    });
    let mut shell_token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            shell_proc.0,
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut shell_token,
        )?;
    }
    let shell_token = Handle(shell_token);
    let mut primary = HANDLE::default();
    unsafe {
        DuplicateTokenEx(
            shell_token.0,
            TOKEN_ASSIGN_PRIMARY
                | TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )?;
    }
    let primary = Handle(primary);

    let mut command: Vec<u16> = format!("\"{exe_str}\" gui")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let path: Vec<u16> = exe_str.encode_utf16().chain(Some(0)).collect();
    let cwd: Vec<u16> = dir_str.encode_utf16().chain(Some(0)).collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessWithTokenW(
            primary.0,
            LOGON_WITH_PROFILE,
            PCWSTR(path.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            CREATE_NO_WINDOW,
            None,
            PCWSTR(cwd.as_ptr()),
            &startup,
            &mut info,
        )?;
    }
    let _process = Handle(info.hProcess);
    let _thread = Handle(info.hThread);
    unsafe {
        let _ = AllowSetForegroundWindow(info.dwProcessId);
    }
    Ok(())
}

/// Returns the root directory `Program Files\OpenUUYCComponents` for SYSTEM-only staging.
pub(crate) fn update_staging_root() -> Result<std::path::PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };
    let base = unsafe {
        let raw = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let value = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        std::path::PathBuf::from(value?)
    };
    crate::platform::windows::components::files::reject_reparse(&base)?;
    let root = base.join("OpenUUYCComponents");
    crate::platform::windows::components::files::reject_reparse(&root)?;
    Ok(root)
}

/// Best-effort cleanup of finished `Program Files\OpenUUYCComponents\update-*` staging dirs.
pub(crate) fn cleanup_update_staging() {
    let Ok(root) = update_staging_root() else {
        return;
    };
    if !root.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(id) = name.strip_prefix("update-") else {
            continue;
        };
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let dir = entry.path();
        if crate::platform::windows::components::files::reject_reparse(&dir).is_err() {
            continue;
        }
        if let Ok(files) = std::fs::read_dir(&dir) {
            for f in files.flatten() {
                if crate::platform::windows::components::files::reject_reparse(&f.path()).is_ok() {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
        let _ = std::fs::remove_dir(&dir);
    }
    let _ = std::fs::remove_dir(&root);
}

fn is_running_as_system() -> bool {
    static IS_SYSTEM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS_SYSTEM.get_or_init(|| {
        super::vault::sid(std::process::id()).ok().as_deref() == Some("S-1-5-18")
    })
}

fn windows_dir() -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
}

fn launch_in_active_user_session(
    exe: &std::path::Path,
    args: Option<&str>,
    prefer_elevated: bool,
) -> Result<()> {
    let session = active_session();
    ensure!(session != u32::MAX, "当前没有可用的Windows会话");
    let exe_str = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("系统程序路径无效"))?;
    ensure!(!exe_str.contains('"'), "系统程序路径无效");

    privilege(w!("SeTcbPrivilege"))?;
    privilege(w!("SeAssignPrimaryTokenPrivilege"))?;
    privilege(w!("SeIncreaseQuotaPrivilege"))?;

    let primary = if prefer_elevated {
        match query_elevated_primary_token(session) {
            Ok(token) => token,
            Err(_) => {
                let mut raw = HANDLE::default();
                unsafe {
                    WTSQueryUserToken(session, &mut raw)?;
                }
                Handle(raw)
            }
        }
    } else {
        let mut raw = HANDLE::default();
        unsafe {
            WTSQueryUserToken(session, &mut raw)?;
        }
        Handle(raw)
    };

    struct Environment(*mut std::ffi::c_void);
    impl Drop for Environment {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = windows::Win32::System::Environment::DestroyEnvironmentBlock(self.0);
                }
            }
        }
    }
    let mut environment = Environment(std::ptr::null_mut());
    unsafe {
        let _ = windows::Win32::System::Environment::CreateEnvironmentBlock(
            &mut environment.0,
            Some(primary.0),
            false,
        );
    }

    let path: Vec<u16> = exe_str.encode_utf16().chain(Some(0)).collect();
    let command_text = match args {
        Some(args) if !args.is_empty() => format!("\"{exe_str}\" {args}"),
        _ => format!("\"{exe_str}\""),
    };
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL.0 as u16,
        ..Default::default()
    };
    let base_flags = if environment.0.is_null() {
        PROCESS_CREATION_FLAGS(0)
    } else {
        CREATE_UNICODE_ENVIRONMENT
    };
    let try_spawn = |flags: PROCESS_CREATION_FLAGS| -> windows::core::Result<()> {
        let mut command: Vec<u16> = command_text.encode_utf16().chain(Some(0)).collect();
        let mut info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                Some(primary.0),
                PCWSTR(path.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                (!environment.0.is_null()).then_some(environment.0.cast_const()),
                None,
                &startup,
                &mut info,
            )?;
        }
        let _process = Handle(info.hProcess);
        let _thread = Handle(info.hThread);
        Ok(())
    };
    match try_spawn(base_flags | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            try_spawn(base_flags)?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

fn shell_open_portable(exe: &std::path::Path, args: Option<&str>) -> Result<()> {
    use windows::Win32::{
        System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        },
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    };
    let exe_str = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("系统程序路径无效"))?;
    let file_w: Vec<u16> = exe_str.encode_utf16().chain(Some(0)).collect();
    let args_w: Option<Vec<u16>> = args.map(|a| a.encode_utf16().chain(Some(0)).collect());
    let com_ok =
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(file_w.as_ptr()),
            args_w
                .as_ref()
                .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if com_ok {
        unsafe { CoUninitialize() };
    }
    let code = result.0 as isize;
    ensure!(code > 32, "ShellExecuteW 启动失败 (code={code})");
    Ok(())
}

/// Official `SimpleAction` `2` (`ACTION_TYPE_SHOW_DESKTOP`):
/// toggles desktop via Explorer's native Show Desktop shell CLSID.
pub(crate) fn show_desktop() -> Result<()> {
    const CLSID_SHOW_DESKTOP: &str = "shell:::{3080F90D-D7AD-11D9-BD98-0000947B0257}";
    let explorer = windows_dir().join("explorer.exe");
    if is_running_as_system() {
        launch_in_active_user_session(&explorer, Some(CLSID_SHOW_DESKTOP), false)
    } else {
        std::process::Command::new(&explorer)
            .arg(CLSID_SHOW_DESKTOP)
            .spawn()?;
        Ok(())
    }
}

/// Official `SimpleAction` `3` (`ACTION_TYPE_SHOW_WINDOWS`):
/// opens Windows Task View via Explorer's native Window Switcher shell CLSID.
pub(crate) fn show_task_view() -> Result<()> {
    const CLSID_TASK_VIEW: &str = "shell:::{3080F90E-D7AD-11D9-BD98-0000947B0257}";
    let explorer = windows_dir().join("explorer.exe");
    if is_running_as_system() {
        launch_in_active_user_session(&explorer, Some(CLSID_TASK_VIEW), false)
    } else {
        std::process::Command::new(&explorer)
            .arg(CLSID_TASK_VIEW)
            .spawn()?;
        Ok(())
    }
}

/// Official `SimpleAction` `13` (`ACTION_TYPE_SHOW_TASKMGR`):
/// launches Task Manager in the active interactive user session.
pub(crate) fn show_task_manager() -> Result<()> {
    let taskmgr = windows_dir().join("System32").join("taskmgr.exe");
    if is_running_as_system() {
        launch_in_active_user_session(&taskmgr, None, true)
    } else {
        shell_open_portable(&taskmgr, None)
    }
}

/// Official `SimpleAction` `10` (`ACTION_TYPE_LOCK_SYSTEM`) and disconnect auto-lock:
/// locks the active interactive user session in both portable and SYSTEM service modes.
pub(crate) fn lock_workstation() -> Result<()> {
    use windows::Win32::System::Shutdown::LockWorkStation;
    if !is_running_as_system() {
        unsafe {
            LockWorkStation()?;
        }
        return Ok(());
    }
    let session_id = active_session();
    ensure!(session_id != u32::MAX, "当前没有可用的Windows会话");
    let current_session = session(std::process::id()).ok();
    if current_session == Some(session_id) && current_session != Some(0) {
        let _ = privilege(w!("SeTcbPrivilege"));
        let mut raw = HANDLE::default();
        if unsafe { WTSQueryUserToken(session_id, &mut raw) }.is_ok() {
            let token = Handle(raw);
            struct RevertGuard;
            impl Drop for RevertGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = RevertToSelf();
                    }
                }
            }
            if unsafe { ImpersonateLoggedOnUser(token.0) }.is_ok() {
                let _guard = RevertGuard;
                if unsafe { LockWorkStation() }.is_ok() {
                    return Ok(());
                }
            }
        }
        if unsafe { LockWorkStation() }.is_ok() {
            return Ok(());
        }
    }
    let rundll32 = windows_dir().join("System32").join("rundll32.exe");
    launch_in_active_user_session(&rundll32, Some("user32.dll,LockWorkStation"), false)
}
