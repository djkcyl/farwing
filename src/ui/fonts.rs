use std::path::PathBuf;

pub(crate) use crate::desktop::ui::fonts::install;

pub(crate) fn cjk_paths() -> [PathBuf; 4] {
    let directory = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    ["msyh.ttc", "msyhbd.ttc", "simhei.ttf", "simsun.ttc"].map(|name| directory.join(name))
}
