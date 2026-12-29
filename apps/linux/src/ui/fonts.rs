use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

#[path = "../../../desktop/ui/fonts.rs"]
mod desktop;
pub(crate) use desktop::install;

fn cjk_paths() -> Option<PathBuf> {
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{file}", ":lang=zh-cn"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| PathBuf::from(std::ffi::OsString::from_vec(output.stdout)))
}
