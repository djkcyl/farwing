use super::*;
use windows::{
    Win32::System::DataExchange::{GetClipboardFormatNameW, RegisterClipboardFormatW},
    core::PCWSTR,
};
#[derive(Clone)]
pub(super) struct Format {
    pub wire: wire::Format,
    pub local: u32,
}
pub(super) fn register(name: &str) -> u32 {
    let s: Vec<u16> = name.encode_utf16().chain([0]).collect();
    unsafe { RegisterClipboardFormatW(PCWSTR(s.as_ptr())) }
}
pub(super) fn name(id: u32) -> String {
    let mut s = [0u16; 1024];
    let n = unsafe { GetClipboardFormatNameW(id, &mut s) };
    String::from_utf16_lossy(&s[..n.max(0) as usize])
}
pub(super) use farwing_client_core::features::clipboard::relay::file_format;

pub(super) const REMOTE_MARKER: &str = "Farwing.Clipboard.Remote";
pub(super) const UU_MARKER: &str = "UURemote.InboundClipboard.v1";
pub(super) const REMOTE_MARKERS: [&str; 3] =
    [REMOTE_MARKER, UU_MARKER, "OpenUUYC.Clipboard.Remote"];

pub(super) fn image(id: u32, name: &str) -> bool {
    matches!(id, 6 | 8 | 17)
        || [
            "PNG",
            "image/png",
            "JFIF",
            "image/jpeg",
            "GIF",
            "image/gif",
            "image/bmp",
        ]
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name))
}

/// A screenshot can have both a bitmap and a temporary file. Explorer also
/// advertises private shell formats; only keep image data alongside the files.
pub(super) fn with_files(ids: &mut Vec<(u32, String)>) {
    ids.retain(|(id, name)| image(*id, name));
    for name in ["FileGroupDescriptorW", "FileContents"] {
        ids.push((register(name), name.to_owned()));
    }
}

pub(super) fn supported(id: u32, name: &str, files: bool) -> bool {
    if REMOTE_MARKERS
        .iter()
        .any(|marker| marker.eq_ignore_ascii_case(name))
        || name.eq_ignore_ascii_case("DataObject")
        || name.eq_ignore_ascii_case("Ole Private Data")
    {
        return false;
    }
    if file_format(id, name) {
        return files
            && matches!(
                name,
                "FileGroupDescriptorW" | "FileContents" | "public.file-url"
            );
    }
    matches!(
        id,
        1 | 4 | 5 | 6 | 7 | 8 | 10 | 11 | 12 | 13 | 14 | 16 | 17 | 0x81 | 0x8e
    ) || (id >= 0xc000 && !name.is_empty())
}
pub(super) fn incoming(f: wire::Format, files: bool) -> Option<Format> {
    let local = if f.name.is_empty() {
        f.id
    } else {
        register(&f.name)
    };
    if local == 0 || !supported(local, &name(local), files) {
        return None;
    }
    Some(Format { wire: f, local })
}
pub(super) fn outgoing(ids: &[(u32, String)], files: bool) -> Vec<Format> {
    ids.iter()
        .filter(|(id, n)| supported(*id, n, files))
        .map(|(id, n)| Format {
            wire: wire::Format {
                id: *id,
                name: n.clone(),
            },
            local: *id,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screenshot_keeps_its_pixels_without_exposing_shell_data() {
        let png = register("PNG");
        let mut ids = vec![
            (register("Shell IDList Array"), "Shell IDList Array".into()),
            (8, String::new()),
            (17, String::new()),
            (png, "PNG".into()),
            (register("FileNameW"), "FileNameW".into()),
            (13, String::new()),
        ];
        with_files(&mut ids);
        let images: Vec<_> = outgoing(&ids, false).into_iter().map(|f| f.local).collect();
        assert_eq!(images, [8, 17, png]);
        let all = outgoing(&ids, true);
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].local, 8);
        assert_eq!(all[3].wire.name, "FileGroupDescriptorW");
        assert_eq!(all[4].wire.name, "FileContents");
    }

    #[test]
    fn a_plain_file_copy_only_exposes_the_virtual_file_pair_with_permission() {
        let mut ids = vec![(15, String::new())];
        with_files(&mut ids);
        assert_eq!(outgoing(&ids, true).len(), 2);
        assert!(outgoing(&ids, false).is_empty());
    }

    #[test]
    fn remote_markers_are_local_only() {
        for name in REMOTE_MARKERS {
            assert!(!supported(register(name), name, true));
            assert!(
                incoming(
                    wire::Format {
                        id: 0,
                        name: name.to_owned()
                    },
                    true
                )
                .is_none()
            );
        }
    }
}
