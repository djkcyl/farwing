//! Add the system CJK font to the shared desktop fonts.
use egui::{FontData, FontFamily};
use std::{
    path::PathBuf,
    sync::{Arc, LazyLock},
};

/// The system CJK font, mapped once per process: its pages belong to the
/// file (shared, read on demand), not to the process's private memory.
fn system_cjk() -> Option<&'static (PathBuf, memmap2::Mmap)> {
    static FONT: LazyLock<Option<(PathBuf, memmap2::Mmap)>> = LazyLock::new(|| {
        crate::ui::fonts::cjk_paths().into_iter().find_map(|path| {
            let file = std::fs::File::open(&path).ok()?;
            // SAFETY: read-only mapping of an installed font for the process lifetime.
            let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
            Some((path, map))
        })
    });
    FONT.as_ref()
}

pub(crate) fn install(ctx: &egui::Context) {
    let mut fonts = farwing_ui::fonts::bundled();
    if let Some((path, bytes)) = system_cjk() {
        let name = "system-cjk".to_owned();
        fonts
            .font_data
            .insert(name.clone(), Arc::new(FontData::from_static(&bytes[..])));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
        tracing::debug!(path = %path.display(), "installed system CJK font");
    } else {
        tracing::warn!("no system CJK font found; non-Latin labels may be unavailable");
    }
    ctx.set_fonts(fonts);
    ctx.request_repaint();
}
