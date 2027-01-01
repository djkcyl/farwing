//! Native system fonts shared by all egui windows (zero bundled font payload).
use egui::{FontData, FontDefinitions, FontFamily};
use std::{
    path::PathBuf,
    sync::{Arc, LazyLock},
};

fn load_first_path(candidates: &[PathBuf]) -> Option<(PathBuf, Vec<u8>)> {
    candidates
        .iter()
        .find_map(|path| std::fs::read(path).ok().map(|bytes| (path.clone(), bytes)))
}

#[cfg(windows)]
fn font_candidates() -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let map = |names: &[&str]| names.iter().map(|n| dir.join(n)).collect::<Vec<_>>();
    (
        map(&["segoeui.ttf", "arial.ttf", "tahoma.ttf"]),
        map(&["consola.ttf", "lucon.ttf", "cour.ttf"]),
        map(&["msyh.ttc", "msyhbd.ttc", "simhei.ttf", "simsun.ttc"]),
        map(&["seguisym.ttf"]),
    )
}

#[cfg(not(windows))]
fn font_candidates() -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let map = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();
    (
        map(&[
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        ]),
        map(&[
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
            "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
            "/usr/share/fonts/noto/NotoSansMono-Regular.ttf",
        ]),
        map(&[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/source-han-sans/SourceHanSans-Regular.otf",
            "/usr/share/fonts/truetype/arphic/uming.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        ]),
        map(&[
            "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
            "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]),
    )
}

pub(crate) fn definitions() -> FontDefinitions {
    static FONTS: LazyLock<FontDefinitions> = LazyLock::new(|| {
        let mut fonts = FontDefinitions::empty();
        let (ui_paths, mono_paths, cjk_paths, sym_paths) = font_candidates();

        let mut proportional = Vec::new();
        let mut monospace = Vec::new();

        if let Some((path, bytes)) = load_first_path(&ui_paths) {
            fonts
                .font_data
                .insert("system-ui".into(), Arc::new(FontData::from_owned(bytes)));
            proportional.push("system-ui".to_owned());
            tracing::debug!(path = %path.display(), "installed system UI font");
        }

        if let Some((path, bytes)) = load_first_path(&mono_paths) {
            fonts
                .font_data
                .insert("system-mono".into(), Arc::new(FontData::from_owned(bytes)));
            monospace.push("system-mono".to_owned());
            tracing::debug!(path = %path.display(), "installed system monospace font");
        }

        if let Some((path, bytes)) = load_first_path(&cjk_paths) {
            fonts
                .font_data
                .insert("system-cjk".into(), Arc::new(FontData::from_owned(bytes)));
            proportional.push("system-cjk".to_owned());
            monospace.push("system-cjk".to_owned());
            tracing::debug!(path = %path.display(), "installed system CJK font");
        } else {
            tracing::warn!("no system CJK font found; non-Latin labels may be unavailable");
        }

        if let Some((path, bytes)) = load_first_path(&sym_paths) {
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

        fonts
            .families
            .insert(FontFamily::Proportional, proportional);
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
