//! Device wallpapers: what a host uploads and the two sizes a server keeps.
//!
//! The host crops its desktop wallpaper to 16:9 and encodes it twice as lossy
//! WebP: [`FULL`] for large views and [`SMALL`] for device cards. One upload
//! carries both, the full image immediately followed by the small one; each
//! is a RIFF file whose header gives its length. Together they stay within
//! [`crate::limits::MAX_WALLPAPER_BYTES`].

/// The full image's largest size (1080p).
pub const FULL: (u32, u32) = (1920, 1080);
/// The small image's largest size (360p).
pub const SMALL: (u32, u32) = (640, 360);
/// The query a wallpaper URL takes for its small image.
pub const SMALL_QUERY: &str = "size=small";

/// Whether `data` is one WebP file, exactly.
pub fn is_webp(data: &[u8]) -> bool {
    riff_length(data) == Some(data.len())
}

/// The length of the WebP file at the start of `data`.
fn riff_length(data: &[u8]) -> Option<usize> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    let size = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    // RIFF chunks are padded to an even size.
    let total = size.checked_add(8)? + (size & 1);
    (total >= 12 && total <= data.len()).then_some(total)
}

/// An upload: the full image followed by the small one.
pub fn join(full: &[u8], small: &[u8]) -> Vec<u8> {
    [full, small].concat()
}

/// The full and small images of an upload; `None` unless it is exactly two
/// WebP files.
pub fn split(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let first = riff_length(body)?;
    let (full, small) = body.split_at(first);
    is_webp(small).then_some((full, small))
}

/// The small image's URL for a device's wallpaper URL (empty: none).
pub fn small_url(url: &str) -> String {
    if url.is_empty() {
        String::new()
    } else if url.contains('?') {
        format!("{url}&{SMALL_QUERY}")
    } else {
        format!("{url}?{SMALL_QUERY}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn webp(payload: &[u8]) -> Vec<u8> {
        let mut file = b"RIFF".to_vec();
        file.extend(((payload.len() + 4) as u32).to_le_bytes());
        file.extend(b"WEBP");
        file.extend(payload);
        if payload.len() % 2 == 1 {
            file.push(0);
        }
        file
    }

    #[test]
    fn an_upload_splits_into_its_two_images() {
        let (full, small) = (webp(b"VP8 full-image"), webp(b"VP8 small"));
        let body = join(&full, &small);
        assert_eq!(split(&body), Some((&full[..], &small[..])));
        assert!(split(&full).is_none());
        assert!(split(&[full.clone(), small.clone(), b"x".to_vec()].concat()).is_none());
        assert!(split(b"\x89PNG\r\n\x1a\n0000").is_none());
        assert!(is_webp(&small) && !is_webp(&body));
    }

    #[test]
    fn the_small_url_extends_the_versioned_one() {
        assert_eq!(small_url("/api/v2/devices/a/wallpaper?v=1"), "/api/v2/devices/a/wallpaper?v=1&size=small");
        assert_eq!(small_url(""), "");
    }
}
