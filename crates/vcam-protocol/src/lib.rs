//! Shared memory contract, CLSIDs and pixel/scaling helpers shared between
//! OpenUUYC (producer) and the x64/x86 virtual camera COM DLLs (consumers).
//!
//! All on-wire / shared-memory structures use fixed-width primitives (`u32`, `u64`, `i64`)
//! with `#[repr(C)]` so 32-bit (x86) and 64-bit (x64) processes share the exact same layout.

pub mod standby;
pub use standby::StandbyRenderer;

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const SHM_MAGIC: u32 = u32::from_le_bytes(*b"OUVC");
pub const SHM_VERSION: u32 = 1;

pub const MAX_WIDTH: u32 = 3840;
pub const MAX_HEIGHT: u32 = 2160;
pub const SLOT_COUNT: usize = 2;
pub const HEADER_SIZE: usize = 4096;
/// Maximum packed NV12 bytes for a single frame (3840 * 2160 * 3 / 2).
pub const SLOT_CAPACITY: usize = (MAX_WIDTH as usize) * (MAX_HEIGHT as usize) * 3 / 2;
pub const TOTAL_SHM_SIZE: usize = HEADER_SIZE + SLOT_COUNT * SLOT_CAPACITY;

/// Local session shared memory name used by DirectShow (and same-session fallback).
pub const LOCAL_SHM_NAME: &str = "Local\\OpenUUYC.VirtualCamera.v1";
pub const LOCAL_EVENT_NAME: &str = "Local\\OpenUUYC.VirtualCamera.Event.v1";

/// Prefix for Win11 FrameServer (Session 0 `LOCAL SERVICE`) global shared memory.
pub const GLOBAL_SHM_PREFIX: &str = "Global\\OpenUUYC.VirtualCamera.v1.";
pub const GLOBAL_SHARED_SHM_NAME: &str = "Global\\OpenUUYC.VirtualCamera.v1.Shared";
pub const GLOBAL_EVENT_PREFIX: &str = "Global\\OpenUUYC.VirtualCamera.Event.v1.";

pub const FRIENDLY_NAME: &str = "OpenUUYC Camera";

/// CLSID for DirectShow video capture source filter (`{7B42A9E1-6D38-4F2C-9E51-3A8C4F10D201}`).
pub const DSHOW_FILTER_CLSID_STR: &str = "{7B42A9E1-6D38-4F2C-9E51-3A8C4F10D201}";
pub const DSHOW_FILTER_CLSID_RAW: (u32, u16, u16, [u8; 8]) = (
    0x7B42_A9E1,
    0x6D38,
    0x4F2C,
    [0x9E, 0x51, 0x3A, 0x8C, 0x4F, 0x10, 0xD2, 0x01],
);

/// CLSID for Windows 11 Media Foundation virtual camera source (`{7B42A9E1-6D38-4F2C-9E51-3A8C4F10D202}`).
pub const MF_SOURCE_CLSID_STR: &str = "{7B42A9E1-6D38-4F2C-9E51-3A8C4F10D202}";
pub const MF_SOURCE_CLSID_RAW: (u32, u16, u16, [u8; 8]) = (
    0x7B42_A9E1,
    0x6D38,
    0x4F2C,
    [0x9E, 0x51, 0x3A, 0x8C, 0x4F, 0x10, 0xD2, 0x02],
);

/// Custom IMFAttributes key passing the `Global\...` shared memory name to the MF source.
pub const ATTR_SHM_NAME_RAW: (u32, u16, u16, [u8; 8]) = (
    0x7B42_A9E1,
    0x6D38,
    0x4F2C,
    [0x9E, 0x51, 0x3A, 0x8C, 0x4F, 0x10, 0xD2, 0x10],
);

/// Custom IMFAttributes key passing the owning Windows user SID string to the MF source.
pub const ATTR_USER_SID_RAW: (u32, u16, u16, [u8; 8]) = (
    0x7B42_A9E1,
    0x6D38,
    0x4F2C,
    [0x9E, 0x51, 0x3A, 0x8C, 0x4F, 0x10, 0xD2, 0x11],
);

pub const FORMAT_NV12: u32 = 1;

pub const FLAG_ACTIVE: u32 = 1 << 0;

/// Per-slot frame metadata. Written by producer before publishing `sequence`.
#[repr(C)]
pub struct SlotMeta {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub data_len: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub timestamp_100ns: i64,
    pub frame_seq: u64,
}

/// Shared memory header placed at byte offset 0 of the mapping.
#[repr(C)]
pub struct ShmHeader {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub flags: AtomicU32,
    pub producer_pid: AtomicU32,
    pub active_slot: AtomicU32,
    pub reserved0: AtomicU32,
    pub sequence: AtomicU64,
    pub last_write_ms: AtomicU64,
    pub slots: [SlotMeta; SLOT_COUNT],
}

const _: () = assert!(core::mem::size_of::<ShmHeader>() <= HEADER_SIZE);

pub fn slot_offset(slot: usize) -> usize {
    HEADER_SIZE + (slot % SLOT_COUNT) * SLOT_CAPACITY
}

pub fn nv12_size(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > MAX_WIDTH || height > MAX_HEIGHT {
        return None;
    }
    if width % 2 != 0 || height % 2 != 0 {
        return None;
    }
    let y = (width as usize).checked_mul(height as usize)?;
    let uv = y / 2;
    let total = y.checked_add(uv)?;
    (total <= SLOT_CAPACITY).then_some(total)
}

/// Initialize shared memory header in-place (idempotent if already initialized with matching version).
///
/// # Safety
/// `base` must point to a valid writable mapping of at least `TOTAL_SHM_SIZE` bytes.
pub unsafe fn init_header(base: *mut u8) {
    let header = unsafe { &*(base as *const ShmHeader) };
    if header.magic.load(Ordering::Acquire) == SHM_MAGIC
        && header.version.load(Ordering::Acquire) == SHM_VERSION
    {
        return;
    }
    unsafe {
        core::ptr::write_bytes(base, 0, HEADER_SIZE);
    }
    header.version.store(SHM_VERSION, Ordering::Release);
    header.magic.store(SHM_MAGIC, Ordering::Release);
}

/// Write a tightly packed NV12 frame into the inactive slot and publish it atomically.
///
/// # Safety
/// `base` must point to a valid writable mapping of at least `TOTAL_SHM_SIZE` bytes.
pub unsafe fn write_nv12_frame(
    base: *mut u8,
    producer_pid: u32,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    timestamp_100ns: i64,
    now_ms: u64,
    nv12: &[u8],
) -> bool {
    let Some(expected) = nv12_size(width, height) else {
        return false;
    };
    if nv12.len() < expected {
        return false;
    }
    unsafe { init_header(base) };
    let header = unsafe { &mut *(base as *mut ShmHeader) };
    let next_slot = ((header.active_slot.load(Ordering::Acquire) as usize) + 1) % SLOT_COUNT;
    let dst = unsafe { base.add(slot_offset(next_slot)) };
    unsafe {
        core::ptr::copy_nonoverlapping(nv12.as_ptr(), dst, expected);
    }
    let next_seq = header.sequence.load(Ordering::Acquire).wrapping_add(1).max(1);
    header.slots[next_slot] = SlotMeta {
        width,
        height,
        format: FORMAT_NV12,
        data_len: expected as u32,
        fps_num: fps_num.max(1),
        fps_den: fps_den.max(1),
        timestamp_100ns,
        frame_seq: next_seq,
    };
    header.producer_pid.store(producer_pid, Ordering::Release);
    header.last_write_ms.store(now_ms, Ordering::Release);
    header.flags.store(FLAG_ACTIVE, Ordering::Release);
    header.active_slot.store(next_slot as u32, Ordering::Release);
    header.sequence.store(next_seq, Ordering::Release);
    true
}

/// Mark producer inactive without zeroing existing slot buffers.
///
/// # Safety
/// `base` must point to a valid writable mapping of at least `TOTAL_SHM_SIZE` bytes.
pub unsafe fn clear_active(base: *mut u8, producer_pid: u32) {
    let header = unsafe { &*(base as *const ShmHeader) };
    if header.magic.load(Ordering::Acquire) != SHM_MAGIC
        || header.version.load(Ordering::Acquire) != SHM_VERSION
    {
        return;
    }
    if header.producer_pid.load(Ordering::Acquire) == producer_pid {
        header.flags.store(0, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ReadMeta {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub timestamp_100ns: i64,
    pub sequence: u64,
}

/// Snapshot the latest active NV12 frame into `out` if the producer is active and recent.
///
/// # Safety
/// `base` must point to a valid readable mapping of at least `TOTAL_SHM_SIZE` bytes.
pub unsafe fn read_nv12_frame(
    base: *const u8,
    now_ms: u64,
    stale_after_ms: u64,
    out: &mut Vec<u8>,
) -> Option<ReadMeta> {
    let header = unsafe { &*(base as *const ShmHeader) };
    if header.magic.load(Ordering::Acquire) != SHM_MAGIC
        || header.version.load(Ordering::Acquire) != SHM_VERSION
    {
        return None;
    }
    if (header.flags.load(Ordering::Acquire) & FLAG_ACTIVE) == 0 {
        return None;
    }
    let last_ms = header.last_write_ms.load(Ordering::Acquire);
    if stale_after_ms > 0 && now_ms.saturating_sub(last_ms) > stale_after_ms {
        return None;
    }
    for _ in 0..3 {
        let seq_before = header.sequence.load(Ordering::Acquire);
        if seq_before == 0 {
            return None;
        }
        let slot = (header.active_slot.load(Ordering::Acquire) as usize) % SLOT_COUNT;
        let meta = unsafe { core::ptr::read_volatile(&header.slots[slot]) };
        let expected = nv12_size(meta.width, meta.height)?;
        if meta.format != FORMAT_NV12 || (meta.data_len as usize) < expected {
            return None;
        }
        out.resize(expected, 0);
        let src = unsafe { base.add(slot_offset(slot)) };
        unsafe {
            core::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), expected);
        }
        core::sync::atomic::fence(Ordering::Acquire);
        let seq_after = header.sequence.load(Ordering::Acquire);
        let active_after = (header.active_slot.load(Ordering::Acquire) as usize) % SLOT_COUNT;
        if seq_after == seq_before || active_after != slot {
            // Even if producer advanced to the other slot, `slot` was untouched during copy.
            if seq_after.wrapping_sub(seq_before) <= 1 {
                return Some(ReadMeta {
                    width: meta.width,
                    height: meta.height,
                    fps_num: meta.fps_num.max(1),
                    fps_den: meta.fps_den.max(1),
                    timestamp_100ns: meta.timestamp_100ns,
                    sequence: meta.frame_seq,
                });
            }
        }
    }
    None
}

/// Fill an NV12 buffer with a clean dark standby frame (t=0 snapshot).
/// For animated standby output, prefer reusing a [`StandbyRenderer`] instance across frames.
pub fn fill_standby_nv12(dst: &mut [u8], width: u32, height: u32, dst_stride: usize) {
    let mut renderer = StandbyRenderer::new();
    renderer.render_nv12(dst, width, height, dst_stride, 0.0);
}

/// Scale/letterbox a packed NV12 source frame into an NV12 destination buffer with `dst_stride`.
pub fn scale_letterbox_nv12(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dst_stride: usize,
) {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || dst_stride < dw {
        return;
    }
    let Some(src_len) = nv12_size(src_w, src_h) else {
        return;
    };
    if src.len() < src_len || dst.len() < dst_stride * (dh + dh / 2) {
        return;
    }

    // Fast path: exact size match.
    if sw == dw && sh == dh {
        let src_uv = sw * sh;
        let dst_uv = dst_stride * dh;
        if dst_stride == dw {
            dst[..src_len].copy_from_slice(&src[..src_len]);
        } else {
            for y in 0..dh {
                dst[y * dst_stride..y * dst_stride + dw]
                    .copy_from_slice(&src[y * sw..y * sw + sw]);
            }
            for y in 0..(dh / 2) {
                dst[dst_uv + y * dst_stride..dst_uv + y * dst_stride + dw]
                    .copy_from_slice(&src[src_uv + y * sw..src_uv + y * sw + sw]);
            }
        }
        return;
    }

    // Compute aspect-preserving target rect (even-aligned for 4:2:0 chroma).
    let (fit_w, fit_h) = if sw * dh >= sh * dw {
        let fw = dw;
        let fh = ((sh * dw) / sw).max(2) & !1;
        (fw, fh.min(dh))
    } else {
        let fh = dh;
        let fw = ((sw * dh) / sh).max(2) & !1;
        (fw.min(dw), fh)
    };
    let ox = ((dw - fit_w) / 2) & !1;
    let oy = ((dh - fit_h) / 2) & !1;

    // Clear borders to limited-range black (Y=16, U=128, V=128).
    if fit_w < dw || fit_h < dh {
        for y in 0..dh {
            dst[y * dst_stride..y * dst_stride + dw].fill(16);
        }
        let dst_uv = dst_stride * dh;
        for y in 0..(dh / 2) {
            dst[dst_uv + y * dst_stride..dst_uv + y * dst_stride + dw].fill(128);
        }
    }

    // Scale Y plane.
    for dy in 0..fit_h {
        let sy = (dy * sh) / fit_h;
        let src_row = &src[sy * sw..sy * sw + sw];
        let dst_row = &mut dst[(oy + dy) * dst_stride + ox..(oy + dy) * dst_stride + ox + fit_w];
        for (dx, out_px) in dst_row.iter_mut().enumerate() {
            let sx = (dx * sw) / fit_w;
            *out_px = src_row[sx];
        }
    }

    // Scale UV plane (interleaved pairs).
    let src_uv = sw * sh;
    let dst_uv = dst_stride * dh;
    let s_cw = sw / 2;
    let s_ch = sh / 2;
    let f_cw = fit_w / 2;
    let f_ch = fit_h / 2;
    let o_cx = ox / 2;
    let o_cy = oy / 2;
    for dy in 0..f_ch {
        let sy = (dy * s_ch) / f_ch;
        let src_row = &src[src_uv + sy * sw..src_uv + sy * sw + sw];
        let dst_row = &mut dst
            [dst_uv + (o_cy + dy) * dst_stride + o_cx * 2..dst_uv + (o_cy + dy) * dst_stride + (o_cx + f_cw) * 2];
        for dx in 0..f_cw {
            let sx = ((dx * s_cw) / f_cw) * 2;
            dst_row[dx * 2] = src_row[sx];
            dst_row[dx * 2 + 1] = src_row[sx + 1];
        }
    }
}

/// Convert packed NV12 (tightly packed `width` stride) into YUY2 (`width * 2` bytes/row).
pub fn nv12_to_yuy2(nv12: &[u8], width: u32, height: u32, dst: &mut [u8]) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || nv12.len() < w * h * 3 / 2 || dst.len() < w * h * 2 {
        return;
    }
    let uv_base = w * h;
    for y in 0..h {
        let y_row = &nv12[y * w..y * w + w];
        let uv_row = &nv12[uv_base + (y / 2) * w..uv_base + (y / 2) * w + w];
        let out_row = &mut dst[y * w * 2..y * w * 2 + w * 2];
        for x in (0..w).step_by(2) {
            let i = x * 2;
            out_row[i] = y_row[x];
            out_row[i + 1] = uv_row[x];
            out_row[i + 2] = y_row[x + 1];
            out_row[i + 3] = uv_row[x + 1];
        }
    }
}

/// Convert packed NV12 (BT.709 limited range) into bottom-up RGB32 (BGRA, DirectShow standard).
pub fn nv12_to_rgb32_bottom_up(nv12: &[u8], width: u32, height: u32, dst: &mut [u8]) {
    nv12_to_rgb32_inner(nv12, width, height, dst, true);
}

/// Convert packed NV12 (BT.709 limited range) into top-down RGB32 (BGRA, Media Foundation positive stride).
pub fn nv12_to_rgb32_top_down(nv12: &[u8], width: u32, height: u32, dst: &mut [u8]) {
    nv12_to_rgb32_inner(nv12, width, height, dst, false);
}

fn nv12_to_rgb32_inner(nv12: &[u8], width: u32, height: u32, dst: &mut [u8], bottom_up: bool) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || nv12.len() < w * h * 3 / 2 || dst.len() < w * h * 4 {
        return;
    }
    let uv_base = w * h;
    for y in 0..h {
        let y_row = &nv12[y * w..y * w + w];
        let uv_row = &nv12[uv_base + (y / 2) * w..uv_base + (y / 2) * w + w];
        let dst_y = if bottom_up { h - 1 - y } else { y };
        let out_row = &mut dst[dst_y * w * 4..dst_y * w * 4 + w * 4];
        for x in 0..w {
            let c = (y_row[x] as i32 - 16).max(0) * 298;
            let u = uv_row[x & !1] as i32 - 128;
            let v = uv_row[(x & !1) + 1] as i32 - 128;
            // BT.709 integer approximation (scaled by 256).
            let r = ((c + 459 * v + 128) >> 8).clamp(0, 255) as u8;
            let g = ((c - 55 * u - 136 * v + 128) >> 8).clamp(0, 255) as u8;
            let b = ((c + 541 * u + 128) >> 8).clamp(0, 255) as u8;
            let p = x * 4;
            out_row[p] = b;
            out_row[p + 1] = g;
            out_row[p + 2] = r;
            out_row[p + 3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_roundtrip_and_scaling() {
        let mut backing = vec![0u8; TOTAL_SHM_SIZE];
        let mut src = vec![0u8; nv12_size(320, 180).unwrap()];
        fill_standby_nv12(&mut src, 320, 180, 320);
        assert!(unsafe {
            write_nv12_frame(backing.as_mut_ptr(), 1234, 320, 180, 60, 1, 1000, 500, &src)
        });
        let mut out = Vec::new();
        let meta = unsafe { read_nv12_frame(backing.as_ptr(), 600, 1000, &mut out) }.unwrap();
        assert_eq!((meta.width, meta.height, meta.sequence), (320, 180, 1));
        assert_eq!(out, src);

        let mut scaled = vec![0u8; nv12_size(640, 480).unwrap()];
        scale_letterbox_nv12(&out, 320, 180, &mut scaled, 640, 480, 640);
        // Top border should be black (Y=16) since 16:9 inside 4:3 leaves letterboxing.
        assert_eq!(scaled[0], 16);
        let mut yuy2 = vec![0u8; 640 * 480 * 2];
        nv12_to_yuy2(&scaled, 640, 480, &mut yuy2);
        assert_eq!(yuy2[0], 16);
        let mut rgb32 = vec![0u8; 640 * 480 * 4];
        nv12_to_rgb32_bottom_up(&scaled, 640, 480, &mut rgb32);
        assert_eq!(rgb32[3], 255);
    }
}
