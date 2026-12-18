//! Unix/Linux PTY host process adapter for [`super::store::Store`].
//!
//! Wraps [`crate::platform::posix::terminal::Session`] (atomic `FD_CLOEXEC`
//! master/slave pair, `setsid`, `TIOCSCTTY`, and Linux `/proc` session-tree
//! termination) with the same interface as Windows `ConPtyProcess`.

use crate::features::terminal::protocol::ShellOption;
use crate::platform::posix::terminal as posix;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) struct ConPtyProcess {
    session: Mutex<Option<posix::Session>>,
    killed: AtomicBool,
    shell_label: String,
    shell_display: String,
}

fn shell_meta(path: &str) -> (String, String) {
    let base = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sh");
    let lower = base.to_ascii_lowercase();
    let display = match lower.as_str() {
        "bash" => "Bash".to_owned(),
        "zsh" => "Zsh".to_owned(),
        "fish" => "Fish".to_owned(),
        "sh" => "POSIX sh".to_owned(),
        "pwsh" => "PowerShell".to_owned(),
        _ => base.to_owned(),
    };
    (lower, display)
}

pub(crate) fn discover_shells() -> Vec<ShellOption> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    let mut push = |id: &str, label: &str, path: &str| {
        if Path::new(path).is_file() && !seen.iter().any(|s: &String| s == id) {
            seen.push(id.to_owned());
            out.push(ShellOption {
                id: id.to_owned(),
                label: label.to_owned(),
            });
        }
    };

    // Put the user's default login shell first.
    let default = posix::default_shell();
    let (def_id, def_label) = shell_meta(&default);
    push(&def_id, &format!("{def_label}（默认）"), &default);

    for (id, label, paths) in [
        ("bash", "Bash", &["/bin/bash", "/usr/bin/bash"][..]),
        ("zsh", "Zsh", &["/usr/bin/zsh", "/bin/zsh"][..]),
        ("fish", "Fish", &["/usr/bin/fish", "/bin/fish"][..]),
        (
            "pwsh",
            "PowerShell",
            &["/usr/bin/pwsh", "/usr/local/bin/pwsh"][..],
        ),
        ("sh", "POSIX sh", &["/bin/sh"][..]),
    ] {
        for path in paths {
            if Path::new(path).is_file() {
                push(id, label, path);
                break;
            }
        }
    }
    out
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
        FOut: Fn(Vec<u8>) + Send + Sync + 'static,
        FExit: Fn(i32) + Send + Sync + 'static,
    {
        if let Some(reason) = posix::unavailable() {
            bail!("{reason}");
        }
        if crate::platform::host_service::resident::is_owner() {
            bail!("登录界面被控服务不提供终端");
        }
        let resolved = posix::resolve_shell(shell);
        let (shell_label, shell_display) = shell_meta(&resolved);
        let session = posix::Session::open(&resolved, cols, rows)
            .with_context(|| format!("启动终端 shell 失败: {resolved}"))?;

        let proc_arc = Arc::new(Self {
            session: Mutex::new(Some(session)),
            killed: AtomicBool::new(false),
            shell_label,
            shell_display,
        });

        let reader_arc = Arc::clone(&proc_arc);
        std::thread::Builder::new()
            .name("pty-read".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    let fd = {
                        let guard = reader_arc.session.lock().unwrap_or_else(|e| e.into_inner());
                        match guard.as_ref() {
                            Some(s) => s.master_raw_fd(),
                            None => break,
                        }
                    };

                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // Short timeout so exit/kill is noticed promptly even if a
                    // grandchild holds the slave fd open.
                    let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
                    if ready < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        break;
                    }

                    let mut exit_code: Option<i32> = None;
                    let mut eof = false;
                    {
                        let mut guard =
                            reader_arc.session.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(session) = guard.as_mut() else {
                            break;
                        };
                        if ready > 0 {
                            loop {
                                match session.read(&mut buf) {
                                    Ok(Some(0)) => {
                                        eof = true;
                                        break;
                                    }
                                    Ok(Some(n)) => {
                                        on_output(buf[..n].to_vec());
                                    }
                                    Ok(None) => break,
                                    Err(_) => {
                                        eof = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(code) = session.try_wait_code() {
                            exit_code = Some(code);
                        } else if eof || reader_arc.killed.load(Ordering::Acquire) {
                            exit_code = Some(session.try_wait_code().unwrap_or(0));
                        }
                    }

                    if let Some(code) = exit_code {
                        // Drop/terminate session if still present.
                        let stale = reader_arc
                            .session
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take();
                        if let Some(session) = stale {
                            session.terminate();
                        }
                        on_exit(code);
                        return;
                    }
                }
                on_exit(0);
            })
            .context("创建终端读取线程失败")?;

        Ok(proc_arc)
    }

    pub(crate) fn shell_label(&self) -> &str {
        &self.shell_label
    }

    pub(crate) fn shell_display(&self) -> &str {
        &self.shell_display
    }

    pub(crate) fn write(&self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.as_ref() else {
            bail!("终端已退出");
        };
        let mut offset = 0;
        let mut spins = 0u32;
        while offset < data.len() {
            let n = session.write(&data[offset..])?;
            if n == 0 {
                spins += 1;
                if spins > 200 {
                    bail!("写入终端超时");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            } else {
                offset += n;
                spins = 0;
            }
        }
        Ok(())
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.as_ref() else {
            return Ok(());
        };
        session.resize(cols, rows)
    }

    pub(crate) fn send_signal(&self, sig: &str) -> Result<()> {
        match sig.trim().to_ascii_uppercase().as_str() {
            "SIGINT" | "INT" => self.write(&[0x03]),
            "SIGQUIT" | "QUIT" => self.write(&[0x1C]),
            "SIGTSTP" | "TSTP" => self.write(&[0x1A]),
            "EOF" | "SIGEOF" => self.write(&[0x04]),
            "SIGTERM" | "TERM" | "SIGKILL" | "KILL" => {
                self.kill();
                Ok(())
            }
            other => bail!("不支持的终端信号: {other}"),
        }
    }

    pub(crate) fn kill(&self) {
        self.killed.store(true, Ordering::Release);
        let session = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(session) = session {
            session.terminate();
        }
    }
}

impl Drop for ConPtyProcess {
    fn drop(&mut self) {
        self.kill();
    }
}
