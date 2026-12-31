//! The complete egui fonts, compressed at build time and shared by all windows.
use egui::{FontData, FontDefinitions, FontFamily, FontTweak};
use std::{
    path::PathBuf,
    sync::{Arc, LazyLock},
};

/// Where the system keeps a font that covers Chinese, best first.
fn system_cjk_candidates() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let directory = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("Fonts");
        ["msyh.ttc", "msyhbd.ttc", "simhei.ttf", "simsun.ttc"]
            .into_iter()
            .map(|name| directory.join(name))
            .collect()
    }
    // Distributions place CJK fonts under a few well-known names; fontconfig
    // is not linked in, so the list is walked directly.
    #[cfg(not(windows))]
    {
        [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/source-han-sans/SourceHanSans-Regular.otf",
            "/usr/share/fonts/truetype/arphic/uming.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect()
    }
}

pub(crate) fn definitions() -> FontDefinitions {
    static FONTS: LazyLock<FontDefinitions> = LazyLock::new(|| {
        let mut fonts = FontDefinitions::empty();
        // Keep egui 0.36.1's exact font set, fallback order and emoji metrics.
        // Font sources and licenses come from epaint_default_fonts of that version.
        let solid = zstd::stream::decode_all(
            include_bytes!(concat!(env!("OUT_DIR"), "/fonts.zst")).as_slice(),
        )
        .expect("invalid bundled fonts archive");
        let mut offset = 0usize;
        for (name, scale) in [
            ("Hack", 1.0),
            ("Ubuntu-Light", 1.0),
            ("NotoEmoji-Regular", 0.81),
            ("emoji-icon-font", 0.90),
        ] {
            let len = u32::from_le_bytes(solid[offset..offset + 4].try_into().unwrap()) as usize;
            offset += 4;
            let bytes = solid[offset..offset + len].to_vec();
            offset += len;
            fonts.font_data.insert(
                name.into(),
                Arc::new(FontData::from_owned(bytes).tweak(FontTweak {
                    scale,
                    ..Default::default()
                })),
            );
        }
        fonts.families.insert(
            FontFamily::Monospace,
            [
                "Hack",
                "Ubuntu-Light",
                "NotoEmoji-Regular",
                "emoji-icon-font",
            ]
            .map(String::from)
            .into(),
        );
        fonts.families.insert(
            FontFamily::Proportional,
            ["Ubuntu-Light", "NotoEmoji-Regular", "emoji-icon-font"]
                .map(String::from)
                .into(),
        );
        let system = system_cjk_candidates()
            .into_iter()
            .find_map(|path| std::fs::read(&path).ok().map(|bytes| (path, bytes)));
        if let Some((path, bytes)) = system {
            let name = "system-cjk".to_owned();
            fonts
                .font_data
                .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts.families.entry(family).or_default().push(name.clone());
            }
            tracing::debug!(path = %path.display(), "installed system CJK font");
        } else {
            tracing::warn!("no system CJK font found; non-Latin labels may be unavailable");
        }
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
