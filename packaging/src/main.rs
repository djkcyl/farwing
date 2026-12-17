#![windows_subsystem = "windows"]
use anyhow::{Context, Result, bail, ensure};
use openuuyc_bootstrap as boot;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::File,
    io::Read,
    os::windows::{
        ffi::OsStrExt,
        fs::MetadataExt,
        io::AsRawHandle,
        process::CommandExt,
    },
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
            MoveFileExW,
        },
        System::{
            Console::*,
            LibraryLoader::{
                FindResourceW, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadResource, LockResource,
                SetDefaultDllDirectories, SizeofResource,
            },
            Threading::*,
        },
        UI::{
            Shell::FOLDERID_ProgramFiles,
            WindowsAndMessaging::{AllowSetForegroundWindow, MB_ICONERROR, MB_OK, MessageBoxW},
        },
    },
    core::{PCWSTR, w},
};

struct Event(HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct ProcessHandle(HANDLE);
impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn harden_dll_search_path() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
}

fn load_rcdata(id: u16) -> Result<&'static [u8]> {
    const RT_RCDATA_TYPE: PCWSTR = PCWSTR(10usize as *const u16);
    unsafe {
        let resource = FindResourceW(None, PCWSTR(id as usize as *const u16), RT_RCDATA_TYPE);
        ensure!(!resource.is_invalid(), "分发包内嵌资源 {id} 缺失");
        let size = SizeofResource(None, resource) as usize;
        ensure!(size > 0, "分发包内嵌资源 {id} 为空");
        let loaded = LoadResource(None, resource)?;
        let ptr = LockResource(loaded).cast::<u8>();
        ensure!(!ptr.is_null(), "无法读取分发包内嵌资源 {id}");
        Ok(std::slice::from_raw_parts(ptr, size))
    }
}

fn graphical(args: &[OsString]) -> bool {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--log-level" || args[i] == "--log-file" {
            i += 2;
            continue;
        }
        if args[i].to_string_lossy().starts_with("--log-level=")
            || args[i].to_string_lossy().starts_with("--log-file=")
        {
            i += 1;
            continue;
        }
        if args[i] == "--replace-portable" {
            return false;
        }
        return args[i] == "gui" && !args[i + 1..].iter().any(|a| a == "--help" || a == "-h");
    }
    true
}

fn parse_replace_portable(args: &[OsString]) -> Result<Option<(PathBuf, Option<u32>)>> {
    if args.first().is_none_or(|a| a != "--replace-portable") {
        return Ok(None);
    }
    let target = PathBuf::from(args.get(1).context("缺少便携版替换目标路径")?);
    let mut parent = None;
    let mut i = 2;
    while i < args.len() {
        if args[i] == "--parent" {
            let value = args
                .get(i + 1)
                .context("缺少 --parent 进程号")?
                .to_str()
                .context("无效进程号")?
                .parse::<u32>()
                .context("无效进程号")?;
            parent = Some(value);
            i += 2;
        } else {
            bail!("未知便携版更新参数");
        }
    }
    Ok(Some((target, parent)))
}

fn no_reparse(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => ensure!(
            meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "目标路径不可为重解析点：{}",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn file_sha256(path: &Path) -> Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn move_replace(from: &Path, to: &Path) -> Result<()> {
    let from_w: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_w: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from_w.as_ptr()),
            PCWSTR(to_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )?;
    }
    Ok(())
}

fn cleanup_portable_leftovers(exe: &Path) {
    let Some(dir) = exe.parent() else {
        return;
    };
    if no_reparse(dir).is_err() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_leftover = [".openuuyc-retired-", ".openuuyc-staged-"]
            .into_iter()
            .any(|prefix| {
                name.strip_prefix(prefix)
                    .and_then(|s| s.strip_suffix(".exe"))
                    .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            });
        if is_leftover && no_reparse(&entry.path()).is_ok() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn replace_portable(target: PathBuf, parent_pid: Option<u32>) -> Result<i32> {
    let self_exe = std::fs::canonicalize(std::env::current_exe()?)?;
    ensure!(
        target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe")),
        "便携版更新目标必须是可执行文件"
    );
    let parent_dir = target.parent().context("便携版目录无效")?;
    no_reparse(parent_dir)?;
    no_reparse(&target)?;

    if let Some(pid) = parent_pid {
        ensure!(pid != std::process::id(), "无效更新交接进程");
        match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
            Ok(handle) => {
                let handle = ProcessHandle(handle);
                ensure!(
                    unsafe { WaitForSingleObject(handle.0, 30_000) } == WAIT_OBJECT_0,
                    "等待原程序退出超时，便携版更新已取消"
                );
            }
            Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => (),
            Err(error) => return Err(error.into()),
        }
    }

    let expected_hash = file_sha256(&self_exe)?;
    let staged = parent_dir.join(format!(
        ".openuuyc-staged-{}.exe",
        uuid::Uuid::new_v4().simple()
    ));
    let retired = parent_dir.join(format!(
        ".openuuyc-retired-{}.exe",
        uuid::Uuid::new_v4().simple()
    ));
    no_reparse(&staged)?;
    no_reparse(&retired)?;

    let swap_result = (|| -> Result<()> {
        std::fs::copy(&self_exe, &staged).context("复制新版本到便携目录失败")?;
        ensure!(
            file_sha256(&staged)? == expected_hash,
            "复制后的新版本校验失败"
        );
        let mut had_backup = false;
        if target.exists() {
            // Brief retry loop in case antivirus or shell still holds a read handle right after exit.
            let mut moved = false;
            for _ in 0..20 {
                if move_replace(&target, &retired).is_ok() {
                    moved = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            ensure!(moved, "原便携版程序仍被占用，无法替换");
            had_backup = true;
        }
        if let Err(error) = move_replace(&staged, &target) {
            if had_backup {
                let _ = move_replace(&retired, &target);
            }
            return Err(error).context("写入新版本便携程序失败");
        }
        Ok(())
    })();

    if let Err(error) = swap_result {
        let _ = std::fs::remove_file(&staged);
        if target.is_file() {
            let _ = std::process::Command::new(&target)
                .creation_flags(0x08000000)
                .spawn();
        }
        return Err(error);
    }

    let _ = std::fs::remove_file(&retired);
    let mut cmd = std::process::Command::new(&target);
    cmd.current_dir(parent_dir).creation_flags(0x08000000);
    let child = cmd.spawn().context("启动新版本便携程序失败")?;
    unsafe {
        let _ = AllowSetForegroundWindow(child.id());
    }
    Ok(0)
}

fn installed(manifest: &boot::Manifest) -> Option<boot::Image> {
    let dir = boot::known_folder(&FOLDERID_ProgramFiles)
        .ok()?
        .join("OpenUUYC");
    if std::fs::read(dir.join("owner.txt")).ok()?.as_slice()
        != b"OpenUUYC Input Service deployment v1\n"
    {
        return None;
    }
    boot::verify(&dir.join(boot::IMAGE), manifest).ok()
}

fn execute(args: &[OsString], gui: bool) -> Result<i32> {
    if let Some((target, parent)) = parse_replace_portable(args)? {
        return replace_portable(target, parent);
    }
    let manifest_bytes = load_rcdata(boot::release::RESOURCE_MANIFEST_ID)?;
    let payload_bytes = load_rcdata(boot::release::RESOURCE_PAYLOAD_ID)?;
    let manifest: boot::Manifest = serde_json::from_slice(manifest_bytes)?;
    manifest.validate()?;
    let source = std::env::current_exe()?;
    cleanup_portable_leftovers(&source);
    let installed_image = installed(&manifest);
    let reused_installation = installed_image.is_some();
    let image = if let Some(image) = installed_image {
        image
    } else {
        boot::extract(&manifest, payload_bytes)?
    };
    let mut command = std::process::Command::new(&image.path);
    command
        .args(args)
        .env_remove(boot::READY_ENV)
        .env_remove(boot::ORIGIN_ENV);
    // Only an ordinary GUI uses distribution adjacency to find portable plugins.
    // Privileged/internal roles always derive identity from their real image.
    if gui {
        command.env(boot::ORIGIN_ENV, &source);
    }
    let ready = if gui {
        let name = format!(
            "Local\\OpenUUYC.Boot.{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let wide: Vec<_> = std::ffi::OsStr::new(&name)
            .encode_wide()
            .chain(Some(0))
            .collect();
        let event = Event(unsafe { CreateEventW(None, true, false, PCWSTR(wide.as_ptr()))? });
        ensure!(
            unsafe { GetLastError() } != ERROR_ALREADY_EXISTS,
            "启动交接标识冲突"
        );
        command.env(boot::READY_ENV, name);
        Some(event)
    } else {
        None
    };
    command.creation_flags(0x08000000);
    let mut child = command.spawn().context("启动OpenUUYC失败")?;
    if gui {
        unsafe {
            let _ = AllowSetForegroundWindow(child.id());
        }
        let handles = [ready.as_ref().unwrap().0, HANDLE(child.as_raw_handle())];
        match unsafe { WaitForMultipleObjects(&handles, false, 30000) } {
            WAIT_OBJECT_0 => {
                if reused_installation {
                    let _ = boot::collect();
                }
                Ok(0)
            }
            value if value.0 == WAIT_OBJECT_0.0 + 1 => {
                let code = child.wait()?.code().unwrap_or(1);
                ensure!(code == 0, "OpenUUYC启动失败（退出码 {code}），请查看日志");
                Ok(code)
            }
            WAIT_TIMEOUT => {
                anyhow::bail!("OpenUUYC尚未确认启动，程序可能仍在初始化；请查看日志。")
            }
            _ => Err(windows::core::Error::from_thread().into()),
        }
    } else {
        Ok(child.wait()?.code().unwrap_or(1))
    }
}

fn main() {
    harden_dll_search_path();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let gui = graphical(&args);
    if !gui {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    let code = match execute(&args, gui) {
        Ok(code) => code,
        Err(error) => {
            if gui {
                let text: Vec<_> = format!("无法启动 OpenUUYC\n\n{error:#}")
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                unsafe {
                    MessageBoxW(
                        None,
                        PCWSTR(text.as_ptr()),
                        w!("OpenUUYC"),
                        MB_OK | MB_ICONERROR,
                    );
                }
            } else {
                eprintln!("{error:#}");
            }
            1
        }
    };
    std::process::exit(code);
}
