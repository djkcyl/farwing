//! Explicit full-uninstall data removal, scoped to this product and current user.
use super::*;

fn remove_tree(path: &Path) -> Result<()> {
    use windows::{
        Win32::{Foundation::*, Storage::FileSystem::*},
        core::PCWSTR,
    };
    let text = std::path::absolute(path)?.to_string_lossy().into_owned();
    let text = if text.starts_with(r"\\?\") {
        text
    } else if let Some(unc) = text.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{text}")
    };
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    // Deny DELETE sharing while enumerating. A user-writable directory cannot
    // be swapped for a junction under an elevated cleanup worker.
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    } {
        Ok(handle) => crate::platform::windows::host_service::pipe::Handle(handle),
        Err(error)
            if error.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || error.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
        {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(handle.0, &mut info)?;
    }
    let directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    let link = info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    if directory && !link {
        for entry in std::fs::read_dir(path)? {
            remove_tree(&entry?.path())?;
        }
    }
    drop(handle);
    // Removing a link unlinks only that name, never its target.
    if directory {
        std::fs::remove_dir(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}
fn ensure_recovered(root: &Path) -> Result<()> {
    let directory = root.join("displays/recovery");
    if directory.exists() {
        reject_reparse(&directory)?;
        ensure!(
            std::fs::read_dir(directory)?.next().is_none(),
            "屏幕布局仍有待恢复记录，请先完成恢复再清除数据"
        );
    }
    Ok(())
}
pub(super) fn machine() -> Result<()> {
    let root = crate::platform::windows::host_service::vault::root()?;
    let directory = root.parent().context("本机数据目录无效")?;
    reject_reparse(directory)?;
    reject_reparse(&root)?;
    ensure_recovered(&root)?;
    crate::platform::windows::virtual_audio::Defaults::ensure_recovered()?;
    remove_tree(directory)
}
pub(super) fn user() -> Result<()> {
    let directory = folder(&FOLDERID_LocalAppData)?.join("OpenUUYC");
    reject_reparse(&directory)?;
    ensure_recovered(&directory)?;
    // Enumerate metadata only (scrubbing secret blobs before free) and delete
    // only namespaces owned by OpenUUYC for the current Windows user.
    crate::platform::windows::credentials::delete_all_openuuyc_credentials()?;
    remove_tree(&directory)
}
