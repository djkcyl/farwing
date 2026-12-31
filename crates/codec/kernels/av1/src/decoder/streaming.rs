//! Concrete streaming pixel output. Kept in the optimized codec crate so
//! application size optimization cannot scalarize the per-pixel conversions.
use crate::decoder::{Picture, PixelLayout, PlanarImageComponent as Plane};
use std::sync::atomic::{AtomicBool, Ordering};
#[derive(Debug)]
pub enum PackError {
    Cancelled,
    Unsupported,
    Allocation,
}
#[derive(Clone, Copy, Debug)]
pub enum PixelFormat {
    Nv12,
    #[cfg(feature = "bitdepth_16")]
    P010,
    Ayuv,
    #[cfg(feature = "bitdepth_16")]
    Y410,
}
pub struct PackedPicture {
    pub width: u32,
    pub height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub format: PixelFormat,
    pub data: Vec<u8>,
}

#[inline(never)]
pub fn pack_picture(p: &Picture, cancel: &AtomicBool) -> Result<PackedPicture, PackError> {
    #[cfg(target_arch = "x86_64")]
    let use_avx2 = std::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let use_avx2 = false;

    let depth = p.bits_per_component().ok_or(PackError::Unsupported)?.0;
    let half = match p.pixel_layout() {
        PixelLayout::I420 => true,
        PixelLayout::I444 => false,
        _ => return Err(PackError::Unsupported),
    };
    let supported_depth = depth == 8 || (cfg!(feature = "bitdepth_16") && depth == 10);
    if !supported_depth {
        return Err(PackError::Unsupported);
    }
    let (w, h) = (p.width() as usize, p.height() as usize);
    if w == 0 || h == 0 {
        return Err(PackError::Unsupported);
    }
    let (cw, ch) = if half {
        (w.div_ceil(2) * 2, h.div_ceil(2) * 2)
    } else {
        (w, h)
    };
    let bytes = if depth == 8 { 1 } else { 2 };
    let len = if half {
        cw * ch * 3 / 2 * bytes
    } else {
        cw * ch * 4
    };
    // Allocate without zero-filling up to 33 MiB per 4K frame; every byte in
    // `0..len` is initialized below before `set_len(len)` on success.
    let mut data = Vec::<u8>::new();
    data.try_reserve_exact(len)
        .map_err(|_| PackError::Allocation)?;
    let dst_base = data.as_mut_ptr();

    let planes = [p.plane(Plane::Y), p.plane(Plane::U), p.plane(Plane::V)];
    let strides = [
        p.stride(Plane::Y) as usize,
        p.stride(Plane::U) as usize,
        p.stride(Plane::V) as usize,
    ];
    let row = |plane: usize, y: usize, width: usize| {
        let at = y * strides[plane];
        &planes[plane][at..at + width * bytes]
    };
    match (half, depth) {
        (true, 8) => {
            for y in 0..ch {
                if cancel.load(Ordering::Acquire) {
                    return Err(PackError::Cancelled);
                }
                let source = row(0, y.min(h - 1), w);
                unsafe {
                    let out = dst_base.add(y * cw);
                    std::ptr::copy_nonoverlapping(source.as_ptr(), out, w);
                    if cw > w {
                        std::ptr::write_bytes(out.add(w), source[w - 1], cw - w);
                    }
                }
            }
            for y in 0..ch / 2 {
                if cancel.load(Ordering::Acquire) {
                    return Err(PackError::Cancelled);
                }
                let u = row(1, y, cw / 2);
                let v = row(2, y, cw / 2);
                unsafe {
                    let out = dst_base.add(cw * ch + y * cw);
                    pack_nv12_uv_row(u, v, out, use_avx2);
                }
            }
        }
        #[cfg(feature = "bitdepth_16")]
        (true, 10) => {
            for y in 0..ch {
                if cancel.load(Ordering::Acquire) {
                    return Err(PackError::Cancelled);
                }
                let source = row(0, y.min(h - 1), w);
                unsafe {
                    let out = dst_base.add(y * cw * 2);
                    pack_p010_y_row(source, out, w, cw, use_avx2);
                }
            }
            for y in 0..ch / 2 {
                if cancel.load(Ordering::Acquire) {
                    return Err(PackError::Cancelled);
                }
                let u = row(1, y, cw / 2);
                let v = row(2, y, cw / 2);
                unsafe {
                    let out = dst_base.add((cw * ch + y * cw) * 2);
                    pack_p010_uv_row(u, v, out, use_avx2);
                }
            }
        }
        (false, 8) => {
            for y in 0..h {
                if cancel.load(Ordering::Acquire) {
                    return Err(PackError::Cancelled);
                }
                let yy = row(0, y, w);
                let u = row(1, y, w);
                let v = row(2, y, w);
                unsafe {
                    let out = dst_base.add(y * w * 4);
                    pack_ayuv_row(yy, u, v, out, use_avx2);
                }
            }
        }
        #[cfg(feature = "bitdepth_16")]
        (false, 10) => {
            for y in 0..h {
                if cancel.load(Ordering::Acquire) {
                    return Err(PackError::Cancelled);
                }
                let yy = row(0, y, w);
                let u = row(1, y, w);
                let v = row(2, y, w);
                unsafe {
                    let out = dst_base.add(y * w * 4);
                    pack_y410_row(yy, u, v, out, use_avx2);
                }
            }
        }
        _ => return Err(PackError::Unsupported),
    }
    // SAFETY: every byte in `0..len` was written above and capacity >= len.
    unsafe {
        data.set_len(len);
    }
    Ok(PackedPicture {
        width: w as u32,
        height: h as u32,
        coded_width: cw as u32,
        coded_height: ch as u32,
        format: match (half, depth) {
            (true, 8) => PixelFormat::Nv12,
            #[cfg(feature = "bitdepth_16")]
            (true, _) => PixelFormat::P010,
            (false, 8) => PixelFormat::Ayuv,
            #[cfg(feature = "bitdepth_16")]
            (false, _) => PixelFormat::Y410,
            _ => unreachable!(),
        },
        data,
    })
}

#[inline]
unsafe fn pack_nv12_uv_row(u: &[u8], v: &[u8], out: *mut u8, use_avx2: bool) {
    let n = u.len().min(v.len());
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    if use_avx2 && n >= 32 {
        i = unsafe { pack_nv12_uv_avx2(u.as_ptr(), v.as_ptr(), out, n) };
    }
    while i < n {
        unsafe {
            *out.add(i * 2) = *u.get_unchecked(i);
            *out.add(i * 2 + 1) = *v.get_unchecked(i);
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pack_nv12_uv_avx2(u: *const u8, v: *const u8, out: *mut u8, n: usize) -> usize {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    unsafe {
        while i + 32 <= n {
            let vu = _mm256_loadu_si256(u.add(i).cast());
            let vv = _mm256_loadu_si256(v.add(i).cast());
            let lo = _mm256_unpacklo_epi8(vu, vv);
            let hi = _mm256_unpackhi_epi8(vu, vv);
            let o0 = _mm256_permute2x128_si256(lo, hi, 0x20);
            let o1 = _mm256_permute2x128_si256(lo, hi, 0x31);
            _mm256_storeu_si256(out.add(i * 2).cast(), o0);
            _mm256_storeu_si256(out.add(i * 2 + 32).cast(), o1);
            i += 32;
        }
    }
    i
}

#[cfg(feature = "bitdepth_16")]
#[inline]
unsafe fn pack_p010_y_row(source: &[u8], out: *mut u8, w: usize, cw: usize, use_avx2: bool) {
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    if use_avx2 && w >= 16 {
        i = unsafe { pack_p010_y_avx2(source.as_ptr(), out, w) };
    }
    while i < w {
        let val = u16::from_le_bytes([source[i * 2], source[i * 2 + 1]]) << 6;
        let bytes = val.to_le_bytes();
        unsafe {
            *out.add(i * 2) = bytes[0];
            *out.add(i * 2 + 1) = bytes[1];
        }
        i += 1;
    }
    if cw != w {
        let last = (u16::from_le_bytes([source[w * 2 - 2], source[w * 2 - 1]]) << 6).to_le_bytes();
        for x in w..cw {
            unsafe {
                *out.add(x * 2) = last[0];
                *out.add(x * 2 + 1) = last[1];
            }
        }
    }
}

#[cfg(all(feature = "bitdepth_16", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn pack_p010_y_avx2(src: *const u8, out: *mut u8, w: usize) -> usize {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    unsafe {
        while i + 16 <= w {
            let v = _mm256_loadu_si256(src.add(i * 2).cast());
            let shifted = _mm256_slli_epi16(v, 6);
            _mm256_storeu_si256(out.add(i * 2).cast(), shifted);
            i += 16;
        }
    }
    i
}

#[cfg(feature = "bitdepth_16")]
#[inline]
unsafe fn pack_p010_uv_row(u: &[u8], v: &[u8], out: *mut u8, use_avx2: bool) {
    let n = (u.len().min(v.len())) / 2;
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    if use_avx2 && n >= 16 {
        i = unsafe { pack_p010_uv_avx2(u.as_ptr(), v.as_ptr(), out, n) };
    }
    while i < n {
        let uu = (u16::from_le_bytes([u[i * 2], u[i * 2 + 1]]) << 6).to_le_bytes();
        let vv = (u16::from_le_bytes([v[i * 2], v[i * 2 + 1]]) << 6).to_le_bytes();
        unsafe {
            *out.add(i * 4) = uu[0];
            *out.add(i * 4 + 1) = uu[1];
            *out.add(i * 4 + 2) = vv[0];
            *out.add(i * 4 + 3) = vv[1];
        }
        i += 1;
    }
}

#[cfg(all(feature = "bitdepth_16", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn pack_p010_uv_avx2(u: *const u8, v: *const u8, out: *mut u8, n: usize) -> usize {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    unsafe {
        while i + 16 <= n {
            let vu = _mm256_slli_epi16(_mm256_loadu_si256(u.add(i * 2).cast()), 6);
            let vv = _mm256_slli_epi16(_mm256_loadu_si256(v.add(i * 2).cast()), 6);
            let lo = _mm256_unpacklo_epi16(vu, vv);
            let hi = _mm256_unpackhi_epi16(vu, vv);
            let o0 = _mm256_permute2x128_si256(lo, hi, 0x20);
            let o1 = _mm256_permute2x128_si256(lo, hi, 0x31);
            _mm256_storeu_si256(out.add(i * 4).cast(), o0);
            _mm256_storeu_si256(out.add(i * 4 + 32).cast(), o1);
            i += 16;
        }
    }
    i
}

#[inline]
unsafe fn pack_ayuv_row(yy: &[u8], u: &[u8], v: &[u8], out: *mut u8, use_avx2: bool) {
    let n = yy.len().min(u.len()).min(v.len());
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    if use_avx2 && n >= 32 {
        i = unsafe { pack_ayuv_avx2(yy.as_ptr(), u.as_ptr(), v.as_ptr(), out, n) };
    }
    while i < n {
        unsafe {
            *out.add(i * 4) = *v.get_unchecked(i);
            *out.add(i * 4 + 1) = *u.get_unchecked(i);
            *out.add(i * 4 + 2) = *yy.get_unchecked(i);
            *out.add(i * 4 + 3) = 255;
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pack_ayuv_avx2(
    yy: *const u8,
    u: *const u8,
    v: *const u8,
    out: *mut u8,
    n: usize,
) -> usize {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    unsafe {
        let alpha = _mm256_set1_epi8(-1);
        while i + 32 <= n {
            let vy = _mm256_loadu_si256(yy.add(i).cast());
            let vu = _mm256_loadu_si256(u.add(i).cast());
            let vv = _mm256_loadu_si256(v.add(i).cast());
            let vu_lo = _mm256_unpacklo_epi8(vv, vu);
            let vu_hi = _mm256_unpackhi_epi8(vv, vu);
            let ya_lo = _mm256_unpacklo_epi8(vy, alpha);
            let ya_hi = _mm256_unpackhi_epi8(vy, alpha);
            let q0 = _mm256_unpacklo_epi16(vu_lo, ya_lo);
            let q1 = _mm256_unpackhi_epi16(vu_lo, ya_lo);
            let q2 = _mm256_unpacklo_epi16(vu_hi, ya_hi);
            let q3 = _mm256_unpackhi_epi16(vu_hi, ya_hi);
            let o0 = _mm256_permute2x128_si256(q0, q1, 0x20);
            let o1 = _mm256_permute2x128_si256(q2, q3, 0x20);
            let o2 = _mm256_permute2x128_si256(q0, q1, 0x31);
            let o3 = _mm256_permute2x128_si256(q2, q3, 0x31);
            let base = out.add(i * 4);
            _mm256_storeu_si256(base.cast(), o0);
            _mm256_storeu_si256(base.add(32).cast(), o1);
            _mm256_storeu_si256(base.add(64).cast(), o2);
            _mm256_storeu_si256(base.add(96).cast(), o3);
            i += 32;
        }
    }
    i
}

#[cfg(feature = "bitdepth_16")]
#[inline]
unsafe fn pack_y410_row(yy: &[u8], u: &[u8], v: &[u8], out: *mut u8, use_avx2: bool) {
    let n = (yy.len().min(u.len()).min(v.len())) / 2;
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    if use_avx2 && n >= 8 {
        i = unsafe { pack_y410_avx2(yy.as_ptr(), u.as_ptr(), v.as_ptr(), out, n) };
    }
    while i < n {
        let yv = u32::from(u16::from_le_bytes([yy[i * 2], yy[i * 2 + 1]]));
        let uv = u32::from(u16::from_le_bytes([u[i * 2], u[i * 2 + 1]]));
        let vv = u32::from(u16::from_le_bytes([v[i * 2], v[i * 2 + 1]]));
        let packed = (uv | (yv << 10) | (vv << 20) | 0xc000_0000).to_le_bytes();
        unsafe {
            std::ptr::copy_nonoverlapping(packed.as_ptr(), out.add(i * 4), 4);
        }
        i += 1;
    }
}

#[cfg(all(feature = "bitdepth_16", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn pack_y410_avx2(
    yy: *const u8,
    u: *const u8,
    v: *const u8,
    out: *mut u8,
    n: usize,
) -> usize {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    unsafe {
        let alpha = _mm256_set1_epi32(0xc000_0000u32 as i32);
        while i + 8 <= n {
            let vy = _mm256_cvtepu16_epi32(_mm_loadu_si128(yy.add(i * 2).cast()));
            let vu = _mm256_cvtepu16_epi32(_mm_loadu_si128(u.add(i * 2).cast()));
            let vv = _mm256_cvtepu16_epi32(_mm_loadu_si128(v.add(i * 2).cast()));
            let packed = _mm256_or_si256(
                _mm256_or_si256(vu, _mm256_slli_epi32(vy, 10)),
                _mm256_or_si256(_mm256_slli_epi32(vv, 20), alpha),
            );
            _mm256_storeu_si256(out.add(i * 4).cast(), packed);
            i += 8;
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avx2_row_packers_match_scalar_bit_exact() {
        let w = 73usize;
        let y8: Vec<u8> = (0..w).map(|i| (i * 7 + 3) as u8).collect();
        let u8s: Vec<u8> = (0..w).map(|i| (i * 11 + 5) as u8).collect();
        let v8s: Vec<u8> = (0..w).map(|i| (i * 13 + 9) as u8).collect();

        // NV12 UV
        let mut s_nv12 = vec![0u8; w * 2];
        let mut a_nv12 = vec![0u8; w * 2];
        unsafe {
            pack_nv12_uv_row(&u8s, &v8s, s_nv12.as_mut_ptr(), false);
            pack_nv12_uv_row(&u8s, &v8s, a_nv12.as_mut_ptr(), true);
        }
        assert_eq!(s_nv12, a_nv12);

        // AYUV
        let mut s_ayuv = vec![0u8; w * 4];
        let mut a_ayuv = vec![0u8; w * 4];
        unsafe {
            pack_ayuv_row(&y8, &u8s, &v8s, s_ayuv.as_mut_ptr(), false);
            pack_ayuv_row(&y8, &u8s, &v8s, a_ayuv.as_mut_ptr(), true);
        }
        assert_eq!(s_ayuv, a_ayuv);

        // 10-bit inputs
        #[cfg(feature = "bitdepth_16")]
        {
            let mk10 = |mul: usize| -> Vec<u8> {
                (0..w)
                    .flat_map(|i| (((i * mul + 17) & 0x3ff) as u16).to_le_bytes())
                    .collect()
            };
            let y10 = mk10(19);
            let u10 = mk10(23);
            let v10 = mk10(29);

            // P010 Y (including odd width padding)
            let cw = w.div_ceil(2) * 2;
            let mut s_p010y = vec![0u8; cw * 2];
            let mut a_p010y = vec![0u8; cw * 2];
            unsafe {
                pack_p010_y_row(&y10, s_p010y.as_mut_ptr(), w, cw, false);
                pack_p010_y_row(&y10, a_p010y.as_mut_ptr(), w, cw, true);
            }
            assert_eq!(s_p010y, a_p010y);

            // P010 UV
            let mut s_p010uv = vec![0u8; w * 4];
            let mut a_p010uv = vec![0u8; w * 4];
            unsafe {
                pack_p010_uv_row(&u10, &v10, s_p010uv.as_mut_ptr(), false);
                pack_p010_uv_row(&u10, &v10, a_p010uv.as_mut_ptr(), true);
            }
            assert_eq!(s_p010uv, a_p010uv);

            // Y410
            let mut s_y410 = vec![0u8; w * 4];
            let mut a_y410 = vec![0u8; w * 4];
            unsafe {
                pack_y410_row(&y10, &u10, &v10, s_y410.as_mut_ptr(), false);
                pack_y410_row(&y10, &u10, &v10, a_y410.as_mut_ptr(), true);
            }
            assert_eq!(s_y410, a_y410);
        }
    }
}
