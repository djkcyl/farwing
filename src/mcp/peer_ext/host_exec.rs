//! Host-side structured process execution (`OUMCP01` `ExecProcess`).
//!
//! Spawns the child process directly via `std::process::Command` with
//! `CREATE_NO_WINDOW` and piped `stdout` / `stderr` — zero ConPTY echo, wrapping,
//! ANSI escape, or marker scraping issues.

use super::protocol::ExecProcessResult;
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};

struct ProcessTreeJob(HANDLE);
impl ProcessTreeJob {
    fn create_and_assign(child_handle: HANDLE) -> Option<Self> {
        unsafe {
            let job = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .is_err()
            {
                let _ = CloseHandle(job);
                return None;
            }
            if AssignProcessToJobObject(job, child_handle).is_err() {
                let _ = CloseHandle(job);
                return None;
            }
            Some(Self(job))
        }
    }

    fn terminate(&self) {
        unsafe {
            let _ = TerminateJobObject(self.0, 1);
        }
    }
}
impl Drop for ProcessTreeJob {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DEFAULT_MAX_OUTPUT: usize = 512 * 1024;
const HARD_MAX_OUTPUT: usize = 4 * 1024 * 1024;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_exec(
    program: Option<String>,
    args: Vec<String>,
    command: Option<String>,
    shell: Option<String>,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    timeout_secs: u64,
    max_output_bytes: usize,
    cancel: CancellationToken,
) -> Result<ExecProcessResult> {
    let (resolved_program, resolved_args) = resolve_invocation(program, args, command, shell)?;
    let timeout = Duration::from_secs(timeout_secs.clamp(1, 600));
    let cap = if max_output_bytes == 0 {
        DEFAULT_MAX_OUTPUT
    } else {
        max_output_bytes.clamp(4096, HARD_MAX_OUTPUT)
    };

    crate::spawn_blocking_erased(move || {
        let started = Instant::now();
        let mut cmd = Command::new(&resolved_program);
        cmd.args(&resolved_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);

        if let Some(dir) = cwd.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.current_dir(dir);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("启动进程 `{resolved_program}` 失败"))?;
        let job = ProcessTreeJob::create_and_assign(HANDLE(child.as_raw_handle()));

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let out_thread = std::thread::spawn(move || read_bounded_sync(stdout_pipe, cap));
        let err_thread = std::thread::spawn(move || read_bounded_sync(stderr_pipe, cap));

        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let exit_code = loop {
            if cancel.is_cancelled() {
                if let Some(ref j) = job {
                    j.terminate();
                }
                let _ = child.kill();
                let _ = child.wait();
                drop(job);
                let _ = out_thread.join();
                let _ = err_thread.join();
                bail!("远端进程执行已取消");
            }
            match child.try_wait()? {
                Some(status) => break status.code(),
                None => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        if let Some(ref j) = job {
                            j.terminate();
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        };
        drop(job);

        let (stdout_bytes, out_trunc) = out_thread.join().unwrap_or_default();
        let (stderr_bytes, err_trunc) = err_thread.join().unwrap_or_default();

        Ok(ExecProcessResult {
            program: resolved_program,
            exit_code,
            timed_out,
            stdout: decode_windows_output(&stdout_bytes),
            stderr: decode_windows_output(&stderr_bytes),
            truncated: out_trunc || err_trunc,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    })
    .await
    .context("远端进程执行线程中断")?
}

fn resolve_invocation(
    program: Option<String>,
    args: Vec<String>,
    command: Option<String>,
    shell: Option<String>,
) -> Result<(String, Vec<String>)> {
    if let Some(prog) = program.filter(|s| !s.trim().is_empty()) {
        return Ok((prog, args));
    }
    let command = command
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("缺少 program 或 command 参数"))?;

    let shell_lower = shell.as_deref().unwrap_or("").trim().to_ascii_lowercase();
    match shell_lower.as_str() {
        "cmd" | "cmd.exe" => Ok((
            "cmd.exe".to_owned(),
            vec!["/D".into(), "/S".into(), "/C".into(), command],
        )),
        "pwsh" | "pwsh.exe" => Ok((
            "pwsh.exe".to_owned(),
            vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                format!("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; {command}"),
            ],
        )),
        "bash" | "git-bash" => Ok(("bash".to_owned(), vec!["-lc".into(), command])),
        "wsl" => Ok((
            "wsl.exe".to_owned(),
            vec!["--".into(), "sh".into(), "-lc".into(), command],
        )),
        "" | "powershell" | "powershell.exe" => Ok((
            "powershell.exe".to_owned(),
            vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                format!("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; {command}"),
            ],
        )),
        other => {
            ensure!(!other.contains('\0'), "无效 shell 名称");
            Ok((other.to_owned(), vec!["-c".into(), command]))
        }
    }
}

fn read_bounded_sync<R: Read>(pipe: Option<R>, limit: usize) -> (Vec<u8>, bool) {
    let Some(mut reader) = pipe else {
        return (Vec::new(), false);
    };
    let mut out = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < limit {
                    let take = (limit - out.len()).min(n);
                    out.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (out, truncated)
}

/// Decodes UTF-8 directly, falling back cleanly to Windows ACP (CP_ACP) when legacy
/// Win32 tools (like `cmd.exe` / `ping` on Chinese Windows) emit GBK/CP936 bytes.
fn decode_windows_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    use windows::Win32::Globalization::{CP_ACP, MB_ERR_INVALID_CHARS, MultiByteToWideChar};
    unsafe {
        let len = MultiByteToWideChar(CP_ACP, MB_ERR_INVALID_CHARS, bytes, None);
        let (flags, len) = if len > 0 {
            (MB_ERR_INVALID_CHARS, len)
        } else {
            let fallback_len = MultiByteToWideChar(CP_ACP, Default::default(), bytes, None);
            (Default::default(), fallback_len)
        };
        if len <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; len as usize];
        let written = MultiByteToWideChar(CP_ACP, flags, bytes, Some(&mut wide));
        if written > 0 {
            String::from_utf16_lossy(&wide[..written as usize])
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }
}
