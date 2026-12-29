use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

pub(crate) use crate::desktop::ui::fonts::install;

pub(crate) fn cjk_paths() -> Option<PathBuf> {
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{file}", ":lang=zh-cn"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| PathBuf::from(std::ffi::OsString::from_vec(output.stdout)))
}
