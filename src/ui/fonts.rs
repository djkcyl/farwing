//! Windows native system fonts shared by all egui windows (zero bundled font payload).
use egui::{FontData, FontDefinitions, FontFamily};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

fn load_first_font(dir: &Path, candidates: &[&str]) -> Option<(PathBuf, Vec<u8>)> {
    candidates.iter().find_map(|name| {
        let path = dir.join(name);
        std::fs::read(&path).ok().map(|bytes| (path, bytes))
    })
}

pub(crate) fn definitions() -> FontDefinitions {
    static FONTS: LazyLock<FontDefinitions> = LazyLock::new(|| {
        let mut fonts = FontDefinitions::empty();
        let directory = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("Fonts");

        let mut proportional = Vec::new();
        let mut monospace = Vec::new();

        if let Some((path, bytes)) =
            load_first_font(&directory, &["segoeui.ttf", "arial.ttf", "tahoma.ttf"])
        {
            fonts
                .font_data
                .insert("system-ui".into(), Arc::new(FontData::from_owned(bytes)));
            proportional.push("system-ui".to_owned());
            tracing::debug!(path = %path.display(), "installed system UI font");
        }

        if let Some((path, bytes)) =
            load_first_font(&directory, &["consola.ttf", "lucon.ttf", "cour.ttf"])
        {
            fonts
                .font_data
                .insert("system-mono".into(), Arc::new(FontData::from_owned(bytes)));
            monospace.push("system-mono".to_owned());
            tracing::debug!(path = %path.display(), "installed system monospace font");
        }

        if let Some((path, bytes)) = load_first_font(
            &directory,
            &["msyh.ttc", "msyhbd.ttc", "simhei.ttf", "simsun.ttc"],
        ) {
            fonts
                .font_data
                .insert("system-cjk".into(), Arc::new(FontData::from_owned(bytes)));
            proportional.push("system-cjk".to_owned());
            monospace.push("system-cjk".to_owned());
            tracing::debug!(path = %path.display(), "installed system CJK font");
        } else {
            tracing::warn!("no system CJK font found; non-Latin labels may be unavailable");
        }

        if let Some((path, bytes)) = load_first_font(&directory, &["seguisym.ttf"]) {
            fonts
                .font_data
                .insert("system-sym".into(), Arc::new(FontData::from_owned(bytes)));
            proportional.push("system-sym".to_owned());
            monospace.push("system-sym".to_owned());
            tracing::debug!(path = %path.display(), "installed system symbol font");
        }

        if monospace.is_empty() {
            monospace.clone_from(&proportional);
        }
        if proportional.is_empty() {
            proportional.clone_from(&monospace);
        }

        fonts.families.insert(FontFamily::Proportional, proportional);
        fonts.families.insert(FontFamily::Monospace, monospace);
        fonts
    });
    FONTS.clone()
}

pub(crate) fn prewarm() {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("ui-asset-prewarm".into())
            .spawn(|| {
                let _ = super::branding::icon(false);
                let _ = definitions();
            });
    });
}

pub(crate) fn install(ctx: &egui::Context) {
    ctx.set_fonts(definitions());
    ctx.request_repaint();
}
