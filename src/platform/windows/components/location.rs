use anyhow::Result;
use std::path::PathBuf;
use windows::{
    Win32::{System::Com::CoTaskMemFree, UI::Shell::*},
    core::GUID,
};

/// Content of `owner.txt`, marking the installation directory as ours.
/// `packaging` (the launcher) checks the same text before using the copy.
pub(crate) const RECEIPT: &str = "Farwing deployment v1\n";

pub(super) fn folder(id: &GUID) -> Result<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let text = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(PathBuf::from(text?))
    }
}

/// `%ProgramFiles%\Farwing`. There is no other installation layout.
pub(crate) fn directory() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_ProgramFiles)?.join(crate::product::PRODUCT_NAME))
}
pub(crate) fn image() -> Result<PathBuf> {
    Ok(directory()?.join(crate::product::EXECUTABLE_NAME))
}
