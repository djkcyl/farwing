//! Bundled egui faces shared by the windows in one process.
use egui::{FontData, FontDefinitions, FontFamily, FontTweak};
use std::{
    io::Read,
    sync::{Arc, LazyLock},
};

pub fn bundled() -> FontDefinitions {
    static FONTS: LazyLock<FontDefinitions> = LazyLock::new(|| {
        let mut fonts = FontDefinitions::empty();
        // Keep egui 0.36.1's exact font set, fallback order and emoji metrics.
        // Font sources and licenses come from epaint_default_fonts of that version.
        macro_rules! font {
            ($name:literal, $scale:expr) => {{
                let mut bytes = Vec::new();
                flate2::read::ZlibDecoder::new(
                    include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".zlib")).as_slice(),
                )
                .read_to_end(&mut bytes)
                .expect("invalid bundled font");
                // Decompressed once per process and kept for its lifetime.
                let bytes: &'static [u8] = Vec::leak(bytes);
                fonts.font_data.insert(
                    $name.into(),
                    Arc::new(FontData::from_static(bytes).tweak(FontTweak {
                        scale: $scale,
                        ..Default::default()
                    })),
                );
            }};
        }
        font!("Hack", 1.0);
        font!("Ubuntu-Light", 1.0);
        font!("NotoEmoji-Regular", 0.81);
        font!("emoji-icon-font", 0.90);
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
        fonts
    });
    FONTS.clone()
}

#[test]
fn contexts_have_independent_fallback_order_but_share_font_data() {
    let mut first = bundled();
    let second = bundled();
    let face = &first.font_data["Hack"];
    assert!(Arc::ptr_eq(face, &second.font_data["Hack"]));
    first
        .families
        .get_mut(&FontFamily::Monospace)
        .unwrap()
        .clear();
    assert_eq!(second.families[&FontFamily::Monospace][0], "Hack");
    assert_eq!(
        second.families[&FontFamily::Proportional][0],
        "Ubuntu-Light"
    );
}
