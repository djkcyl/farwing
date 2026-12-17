//! Windows ConPTY pseudo-console process wrapper with Job Object cleanup.

use anyhow::{Context, Result, ensure};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, STILL_ACTIVE,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

#[derive(Debug)]
struct OwnedHandle(HANDLE);

unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedHpcon(HPCON);
unsafe impl Send for OwnedHpcon {}
unsafe impl Sync for OwnedHpcon {}

impl Drop for OwnedHpcon {
    fn drop(&mut self) {
        if self.0.0 != 0 {
            unsafe {
                ClosePseudoConsole(self.0);
            }
        }
    }
}

struct ControlInner {
    hpcon: Option<OwnedHpcon>,
    job: Option<OwnedHandle>,
    process_kill: Option<OwnedHandle>,
}

pub(crate) struct ConPtyProcess {
    /// Separate mutex for stdin writes so a stalled WriteFile never deadlocks kill/resize.
    pty_in: Mutex<Option<OwnedHandle>>,
    control: Mutex<ControlInner>,
    shell_id: String,
    shell_display: String,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn resolve_shell(requested: &str) -> (String, String, String) {
    let trimmed = requested.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "cmd" || lower == "cmd.exe" {
        let comspec = std::env::var("ComSpec")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".to_owned());
        return (
            "cmd".to_owned(),
            "CMD".to_owned(),
            format!("\"{comspec}\""),
        );
    }
    if lower == "pwsh" || lower == "pwsh.exe" {
        if let Some(found) = find_pwsh() {
            return (
                "pwsh".to_owned(),
                "PowerShell 7".to_owned(),
                format!("\"{}\" -NoLogo", found.display()),
            );
        }
    }
    if lower == "git-bash" || lower == "bash" {
        if let Some(found) = find_git_bash() {
            return (
                "git-bash".to_owned(),
                "Git Bash".to_owned(),
                format!("\"{}\" --login -i", found.display()),
            );
        }
    }
    if let Some(distro) = trimmed
        .strip_prefix("wsl:")
        .or_else(|| trimmed.strip_prefix("WSL:"))
    {
        if is_valid_wsl_distro(distro) {
            let wsl = PathBuf::from(r"C:\Windows\System32\wsl.exe");
            if wsl.is_file() {
                return (
                    format!("wsl:{distro}"),
                    format!("WSL · {distro}"),
                    format!("\"{}\" -d {distro}", wsl.display()),
                );
            }
        }
    }
    // Default to Windows PowerShell (present on every supported Windows system).
    let ps = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
    if ps.is_file() {
        (
            "powershell".to_owned(),
            "PowerShell".to_owned(),
            format!("\"{}\" -NoLogo", ps.display()),
        )
    } else {
        (
            "powershell".to_owned(),
            "PowerShell".to_owned(),
            "powershell.exe -NoLogo".to_owned(),
        )
    }
}

fn find_pwsh() -> Option<PathBuf> {
    if let Some(found) = find_in_path("pwsh.exe") {
        return Some(found);
    }
    let candidates = [
        PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        PathBuf::from(r"C:\Program Files\PowerShell\7-preview\pwsh.exe"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn find_git_bash() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Git\bin\bash.exe"),
    ];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join(r"Programs\Git\bin\bash.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn is_valid_wsl_distro(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn discover_wsl_distros() -> Vec<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let wsl = PathBuf::from(r"C:\Windows\System32\wsl.exe");
    if !wsl.is_file() {
        return Vec::new();
    }
    let Ok(mut child) = std::process::Command::new(&wsl)
        .args(["-l", "-q"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1200);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Vec::new();
                }
                break;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    }
    let Some(mut stdout) = child.stdout.take() else {
        return Vec::new();
    };
    let mut raw = Vec::new();
    if std::io::Read::read_to_end(&mut stdout, &mut raw).is_err() || raw.is_empty() {
        return Vec::new();
    }
    let text = if raw.len() >= 2 && (raw.starts_with(&[0xFF, 0xFE]) || raw.contains(&0)) {
        let start = if raw.starts_with(&[0xFF, 0xFE]) { 2 } else { 0 };
        let units: Vec<u16> = raw[start..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&raw).into_owned()
    };
    let mut distros = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim().trim_matches('\u{feff}').trim_matches('\0');
        if is_valid_wsl_distro(trimmed) && !distros.iter().any(|d: &String| d.eq_ignore_ascii_case(trimmed)) {
            distros.push(trimmed.to_owned());
            if distros.len() >= 8 {
                break;
            }
        }
    }
    distros
}

pub(crate) fn discover_shells() -> Vec<crate::features::terminal::protocol::ShellOption> {
    use crate::features::terminal::protocol::ShellOption;
    let mut out = Vec::new();
    if find_pwsh().is_some() {
        out.push(ShellOption {
            id: "pwsh".into(),
            label: "PowerShell 7".into(),
        });
    }
    out.push(ShellOption {
        id: "powershell".into(),
        label: "Windows PowerShell".into(),
    });
    out.push(ShellOption {
        id: "cmd".into(),
        label: "命令提示符 (CMD)".into(),
    });
    if find_git_bash().is_some() {
        out.push(ShellOption {
            id: "git-bash".into(),
            label: "Git Bash".into(),
        });
    }
    for distro in discover_wsl_distros() {
        out.push(ShellOption {
            id: format!("wsl:{distro}"),
            label: format!("WSL · {distro}"),
        });
    }
    out
}

fn find_in_path(exe: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn default_working_dir() -> String {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.trim().is_empty() && PathBuf::from(&profile).is_dir() {
            return profile;
        }
    }
    r"C:\".to_owned()
}

impl ConPtyProcess {
    pub(crate) fn spawn<FOut, FExit>(
        shell: &str,
        cols: u16,
        rows: u16,
        on_output: FOut,
        on_exit: FExit,
    ) -> Result<Arc<Self>>
    where
        FOut: Fn(Vec<u8>) + Send + 'static,
        FExit: FnOnce(i32) + Send + 'static,
    {
        // Defense-in-depth: never spawn an interactive shell as SYSTEM.
        ensure!(
            !crate::platform::windows::host_service::resident::is_owner()
                && crate::platform::windows::host_service::vault::sid(std::process::id())
                    .context("无法验证当前进程身份")?
                    != "S-1-5-18",
            "禁止以 SYSTEM 身份启动终端进程"
        );
        let (shell_id, shell_display, cmdline) = resolve_shell(shell);
        let thread_tag = shell_id.clone();
        let (cols, rows) = super::super::protocol::clamp_grid(cols, rows);

        // Create input/output pipe pairs for ConPTY.
        let (pty_in_read, pty_in_write) = create_pipe()?;
        let (pty_out_read, pty_out_write) = create_pipe()?;

        let size = COORD {
            X: cols as i16,
            Y: rows as i16,
        };
        let hpcon = unsafe {
            CreatePseudoConsole(size, pty_in_read.raw(), pty_out_write.raw(), 0)
                .context("CreatePseudoConsole 失败")?
        };
        let hpcon = OwnedHpcon(hpcon);

        // ConPTY owns duplicates of pty_in_read & pty_out_write; close ours now so EOF propagates.
        drop(pty_in_read);
        drop(pty_out_write);

        // Build PROC_THREAD_ATTRIBUTE_LIST carrying PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE.
        let mut attr_size: usize = 0;
        unsafe {
            let _ = InitializeProcThreadAttributeList(None, 1, Some(0), &mut attr_size);
        }
        ensure!(attr_size > 0, "InitializeProcThreadAttributeList 返回空大小");
        let word_len = attr_size.div_ceil(std::mem::size_of::<usize>());
        let mut attr_buf = vec![0usize; word_len];
        let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr().cast::<c_void>());
        unsafe {
            InitializeProcThreadAttributeList(Some(attr_list), 1, Some(0), &mut attr_size)
                .context("InitializeProcThreadAttributeList 失败")?;
        }
        struct AttrListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
        impl Drop for AttrListGuard {
            fn drop(&mut self) {
                unsafe { DeleteProcThreadAttributeList(self.0) };
            }
        }
        let _attr_guard = AttrListGuard(attr_list);

        unsafe {
            // Microsoft ConPTY contract: lpValue IS the HPCON handle value itself.
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                Some(hpcon.0.0 as *const c_void),
                std::mem::size_of::<HPCON>(),
                None,
                None,
            )
            .context("UpdateProcThreadAttribute(PSEUDOCONSOLE) 失败")?;
        }

        let mut startup = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
                // Setting STARTF_USESTDHANDLES with null std handles prevents inheriting
                // any parent stdout/stderr pipes so the child binds strictly to ConPTY.
                dwFlags: STARTF_USESTDHANDLES,
                ..Default::default()
            },
            lpAttributeList: attr_list,
        };

        let mut cmd_wide = to_wide(&cmdline);
        let cwd_wide = to_wide(&default_working_dir());
        let mut proc_info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                None,
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT,
                None,
                PCWSTR(cwd_wide.as_ptr()),
                &mut startup.StartupInfo,
                &mut proc_info,
            )
            .with_context(|| format!("启动终端进程失败: {cmdline}"))?;
        }

        let child_process = OwnedHandle(proc_info.hProcess);
        let _child_thread = OwnedHandle(proc_info.hThread);

        // Duplicate child process handle so kill() can always TerminateProcess
        // even if Job Object assignment fails on nested-job environments.
        let process_kill = duplicate_handle(child_process.raw()).ok();

        // Attach child to a KILL_ON_JOB_CLOSE Job Object so process trees never orphan.
        let job = create_kill_on_close_job(child_process.raw()).ok();

        let process = Arc::new(Self {
            pty_in: Mutex::new(Some(pty_in_write)),
            control: Mutex::new(ControlInner {
                hpcon: Some(hpcon),
                job,
                process_kill,
            }),
            shell_id,
            shell_display,
        });

        let weak_proc_wait = Arc::downgrade(&process);
        let exit_code_slot = Arc::new(Mutex::new(None::<i32>));
        let exit_code_writer = Arc::clone(&exit_code_slot);

        // Watcher thread: detects natural shell exit and closes HPCON so conhost
        // flushes any remaining buffered output and delivers EOF to the reader.
        let watcher = std::thread::Builder::new()
            .name(format!("conpty-wait-{thread_tag}"))
            .spawn(move || {
                unsafe {
                    let _ = WaitForSingleObject(child_process.raw(), INFINITE);
                }
                let mut exit_code: u32 = 0;
                let code = unsafe {
                    if GetExitCodeProcess(child_process.raw(), &mut exit_code).is_ok()
                        && exit_code != STILL_ACTIVE.0 as u32
                    {
                        exit_code as i32
                    } else {
                        -1
                    }
                };
                *exit_code_writer.lock().unwrap_or_else(|e| e.into_inner()) = Some(code);
                if let Some(proc) = weak_proc_wait.upgrade() {
                    {
                        let mut ctrl = proc.control.lock().unwrap_or_else(|e| e.into_inner());
                        ctrl.hpcon.take();
                        ctrl.job.take();
                        ctrl.process_kill.take();
                    }
                    if let Ok(mut guard) = proc.pty_in.try_lock() {
                        guard.take();
                    }
                }
            })
            .context("创建 ConPTY 进程退出监听线程失败")?;

        let weak_proc = Arc::downgrade(&process);
        std::thread::Builder::new()
            .name(format!("conpty-read-{thread_tag}"))
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    let mut read: u32 = 0;
                    let ok = unsafe {
                        ReadFile(pty_out_read.raw(), Some(&mut buf), Some(&mut read), None)
                    };
                    match ok {
                        Ok(()) if read > 0 => {
                            on_output(buf[..read as usize].to_vec());
                        }
                        Ok(()) => break,
                        Err(_) => break,
                    }
                }
                drop(pty_out_read);

                // Ensure process handle cleanup and obtain exact exit code.
                if let Some(proc) = weak_proc.upgrade() {
                    proc.kill();
                }
                let _ = watcher.join();
                let code = exit_code_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unwrap_or(-1);
                on_exit(code);
            })
            .context("创建 ConPTY 输出读取线程失败")?;

        Ok(process)
    }

    pub(crate) fn shell_label(&self) -> &str {
        &self.shell_id
    }

    pub(crate) fn shell_display(&self) -> &str {
        &self.shell_display
    }

    pub(crate) fn write(&self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let guard = self.pty_in.lock().unwrap_or_else(|e| e.into_inner());
        let handle = guard
            .as_ref()
            .context("终端输入管道已关闭")?
            .raw();
        let mut offset = 0;
        while offset < data.len() {
            let mut written: u32 = 0;
            unsafe {
                WriteFile(handle, Some(&data[offset..]), Some(&mut written), None)
                    .context("写入终端输入失败")?;
            }
            if written == 0 {
                anyhow::bail!("终端输入写入 0 字节");
            }
            offset += written as usize;
        }
        Ok(())
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let (cols, rows) = super::super::protocol::clamp_grid(cols, rows);
        let guard = self.control.lock().unwrap_or_else(|e| e.into_inner());
        let hpcon = guard.hpcon.as_ref().context("终端已关闭")?.0;
        unsafe {
            ResizePseudoConsole(
                hpcon,
                COORD {
                    X: cols as i16,
                    Y: rows as i16,
                },
            )
            .context("ResizePseudoConsole 失败")?;
        }
        Ok(())
    }

    pub(crate) fn send_signal(&self, sig: &str) -> Result<()> {
        match sig.trim().to_ascii_uppercase().as_str() {
            "SIGINT" | "INT" => self.write(&[0x03]),
            "SIGQUIT" | "QUIT" => self.write(&[0x1C]),
            "EOF" | "SIGEOF" => self.write(&[0x04]),
            "SIGTERM" | "TERM" | "SIGKILL" | "KILL" => {
                self.kill();
                Ok(())
            }
            other => anyhow::bail!("不支持的终端信号: {other}"),
        }
    }

    pub(crate) fn kill(&self) {
        let mut guard = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = guard.job.take() {
            unsafe {
                let _ = TerminateJobObject(job.raw(), 1);
            }
            drop(job);
        }
        if let Some(proc) = guard.process_kill.take() {
            unsafe {
                let _ = TerminateProcess(proc.raw(), 1);
            }
            drop(proc);
        }
        // Closing HPCON immediately unblocks any pending WriteFile/ReadFile.
        guard.hpcon.take();
        drop(guard);
        if let Ok(mut pty_in) = self.pty_in.try_lock() {
            pty_in.take();
        }
    }
}

impl Drop for ConPtyProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

fn duplicate_handle(handle: HANDLE) -> Result<OwnedHandle> {
    let mut dup = INVALID_HANDLE_VALUE;
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle,
            GetCurrentProcess(),
            &mut dup,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
        .context("DuplicateHandle 失败")?;
    }
    Ok(OwnedHandle(dup))
}

fn create_pipe() -> Result<(OwnedHandle, OwnedHandle)> {
    let mut read = INVALID_HANDLE_VALUE;
    let mut write = INVALID_HANDLE_VALUE;
    unsafe {
        CreatePipe(&mut read, &mut write, None, 0).with_context(|| {
            format!("CreatePipe 失败: {:?}", GetLastError())
        })?;
    }
    Ok((OwnedHandle(read), OwnedHandle(write)))
}

fn create_kill_on_close_job(process: HANDLE) -> Result<OwnedHandle> {
    let job = unsafe { CreateJobObjectW(None, None).context("CreateJobObjectW 失败")? };
    let job = OwnedHandle(job);
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .context("SetInformationJobObject 失败")?;
        AssignProcessToJobObject(job.raw(), process).context("AssignProcessToJobObject 失败")?;
    }
    Ok(job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn conpty_spawns_cmd_echoes_and_exits() {
        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
        let (exit_tx, exit_rx) = mpsc::channel::<i32>();
        let proc = ConPtyProcess::spawn(
            "cmd",
            100,
            30,
            move |bytes| {
                let _ = out_tx.send(bytes);
            },
            move |code| {
                let _ = exit_tx.send(code);
            },
        )
        .expect("spawn cmd under ConPTY");

        proc.resize(120, 35).expect("resize ConPTY");
        proc.write(b"echo OPENUUYC_TERM_OK\r\nexit 0\r\n")
            .expect("write stdin");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut collected = Vec::new();
        while Instant::now() < deadline {
            if let Ok(chunk) = out_rx.recv_timeout(Duration::from_millis(100)) {
                collected.extend_from_slice(&chunk);
                if String::from_utf8_lossy(&collected).contains("OPENUUYC_TERM_OK") {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&collected);
        assert!(
            text.contains("OPENUUYC_TERM_OK"),
            "expected echo output, got: {text:?}"
        );
        let code = exit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("process should exit cleanly");
        assert_eq!(code, 0);
    }
}
