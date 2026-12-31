// SPDX-License-Identifier: LGPL-2.1-or-later
//! BT.601 limited-range BGRA -> planar I420 conversion for H.264 software encoding.

// BT.601 limited-range Q7 coefficients on BGRA bytes [B, G, R, A]:
//   Y = ((13*B + 64*G + 33*R + 64) >> 7) + 16   (13+64+33 = 110 -> 219.14 at 255)
//   U = ((56*B - 37*G - 19*R + 64) >> 7) + 128  (56-37-19 = 0)
//   V = ((-9*B - 47*G + 56*R + 64) >> 7) + 128  (-9-47+56 = 0)
#[inline(always)]
fn scalar_y(b: u8, g: u8, r: u8) -> u8 {
    (((13 * i32::from(b) + 64 * i32::from(g) + 33 * i32::from(r) + 64) >> 7) + 16) as u8
}

#[inline(always)]
fn scalar_uv_pair(r0: &[u8], r1: &[u8]) -> (u8, u8) {
    // Match AVX2 _mm256_avg_epu8 (rounded vertical average) + rounded horizontal sum.
    let avg_v = |a: u8, b: u8| (i32::from(a) + i32::from(b) + 1) >> 1;
    let b0 = avg_v(r0[0], r1[0]);
    let g0 = avg_v(r0[1], r1[1]);
    let rd0 = avg_v(r0[2], r1[2]);
    let b1 = avg_v(r0[4], r1[4]);
    let g1 = avg_v(r0[5], r1[5]);
    let rd1 = avg_v(r0[6], r1[6]);
    let u = (((56 * (b0 + b1) - 37 * (g0 + g1) - 19 * (rd0 + rd1) + 128) >> 8) + 128)
        .clamp(16, 240) as u8;
    let v = (((-9 * (b0 + b1) - 47 * (g0 + g1) + 56 * (rd0 + rd1) + 128) >> 8) + 128)
        .clamp(16, 240) as u8;
    (u, v)
}

#[cfg(all(target_arch = "x86_64", not(feature = "scalar-dsp")))]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn bgra_row_pair_to_i420_avx2(
    src0: *const u8,
    src1: *const u8,
    y0: *mut u8,
    y1: *mut u8,
    u_dst: *mut u8,
    v_dst: *mut u8,
    width: usize,
) {
    use std::arch::x86_64::*;
    let cy = _mm256_setr_epi8(
        13, 64, 33, 0, 13, 64, 33, 0, 13, 64, 33, 0, 13, 64, 33, 0, 13, 64, 33, 0, 13, 64, 33, 0,
        13, 64, 33, 0, 13, 64, 33, 0,
    );
    let cu = _mm256_setr_epi8(
        56, -37, -19, 0, 56, -37, -19, 0, 56, -37, -19, 0, 56, -37, -19, 0, 56, -37, -19, 0, 56,
        -37, -19, 0, 56, -37, -19, 0, 56, -37, -19, 0,
    );
    let cv = _mm256_setr_epi8(
        -9, -47, 56, 0, -9, -47, 56, 0, -9, -47, 56, 0, -9, -47, 56, 0, -9, -47, 56, 0, -9, -47,
        56, 0, -9, -47, 56, 0, -9, -47, 56, 0,
    );
    let ones16 = _mm256_set1_epi16(1);
    let y_round = _mm256_set1_epi32(64);
    let y_bias = _mm256_set1_epi32(16);
    let uv_round = _mm256_set1_epi32(128);
    let uv_bias = _mm256_set1_epi32(128);
    let uv_min = _mm256_set1_epi32(16);
    let uv_max = _mm256_set1_epi32(240);
    let perm_y = _mm256_setr_epi32(0, 1, 4, 5, 2, 3, 6, 7);
    let perm_uv = perm_y;

    let mut x = 0usize;
    while x + 16 <= width {
        unsafe {
            let p0a = _mm256_loadu_si256(src0.add(x * 4).cast());
            let p0b = _mm256_loadu_si256(src0.add((x + 8) * 4).cast());
            let p1a = _mm256_loadu_si256(src1.add(x * 4).cast());
            let p1b = _mm256_loadu_si256(src1.add((x + 8) * 4).cast());

            // Row 0 luma (16 pixels).
            let y0a = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(p0a, cy), ones16),
                        y_round,
                    ),
                    7,
                ),
                y_bias,
            );
            let y0b = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(p0b, cy), ones16),
                        y_round,
                    ),
                    7,
                ),
                y_bias,
            );
            let y0_16 = _mm256_permutevar8x32_epi32(_mm256_packus_epi32(y0a, y0b), perm_y);
            let y0_u8 = _mm256_packus_epi16(y0_16, y0_16);
            _mm_storel_epi64(y0.add(x).cast(), _mm256_castsi256_si128(y0_u8));
            _mm_storel_epi64(y0.add(x + 8).cast(), _mm256_extracti128_si256::<1>(y0_u8));

            // Row 1 luma (16 pixels).
            let y1a = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(p1a, cy), ones16),
                        y_round,
                    ),
                    7,
                ),
                y_bias,
            );
            let y1b = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(p1b, cy), ones16),
                        y_round,
                    ),
                    7,
                ),
                y_bias,
            );
            let y1_16 = _mm256_permutevar8x32_epi32(_mm256_packus_epi32(y1a, y1b), perm_y);
            let y1_u8 = _mm256_packus_epi16(y1_16, y1_16);
            _mm_storel_epi64(y1.add(x).cast(), _mm256_castsi256_si128(y1_u8));
            _mm_storel_epi64(y1.add(x + 8).cast(), _mm256_extracti128_si256::<1>(y1_u8));

            // 2x2 chroma (8 U and 8 V samples).
            let avg_a = _mm256_avg_epu8(p0a, p1a);
            let avg_b = _mm256_avg_epu8(p0b, p1b);

            let ua = _mm256_madd_epi16(_mm256_maddubs_epi16(avg_a, cu), ones16);
            let ub = _mm256_madd_epi16(_mm256_maddubs_epi16(avg_b, cu), ones16);
            let u_ord = _mm256_permutevar8x32_epi32(_mm256_hadd_epi32(ua, ub), perm_uv);
            let u_val = _mm256_min_epi32(
                _mm256_max_epi32(
                    _mm256_add_epi32(
                        _mm256_srai_epi32(_mm256_add_epi32(u_ord, uv_round), 8),
                        uv_bias,
                    ),
                    uv_min,
                ),
                uv_max,
            );
            let u_16 = _mm_packus_epi32(
                _mm256_castsi256_si128(u_val),
                _mm256_extracti128_si256::<1>(u_val),
            );
            _mm_storel_epi64(u_dst.add(x / 2).cast(), _mm_packus_epi16(u_16, u_16));

            let va = _mm256_madd_epi16(_mm256_maddubs_epi16(avg_a, cv), ones16);
            let vb = _mm256_madd_epi16(_mm256_maddubs_epi16(avg_b, cv), ones16);
            let v_ord = _mm256_permutevar8x32_epi32(_mm256_hadd_epi32(va, vb), perm_uv);
            let v_val = _mm256_min_epi32(
                _mm256_max_epi32(
                    _mm256_add_epi32(
                        _mm256_srai_epi32(_mm256_add_epi32(v_ord, uv_round), 8),
                        uv_bias,
                    ),
                    uv_min,
                ),
                uv_max,
            );
            let v_16 = _mm_packus_epi32(
                _mm256_castsi256_si128(v_val),
                _mm256_extracti128_si256::<1>(v_val),
            );
            _mm_storel_epi64(v_dst.add(x / 2).cast(), _mm_packus_epi16(v_16, v_16));
        }
        x += 16;
    }
    while x < width {
        unsafe {
            let r0 = std::slice::from_raw_parts(src0.add(x * 4), 8);
            let r1 = std::slice::from_raw_parts(src1.add(x * 4), 8);
            *y0.add(x) = scalar_y(r0[0], r0[1], r0[2]);
            *y0.add(x + 1) = scalar_y(r0[4], r0[5], r0[6]);
            *y1.add(x) = scalar_y(r1[0], r1[1], r1[2]);
            *y1.add(x + 1) = scalar_y(r1[4], r1[5], r1[6]);
            let (u, v) = scalar_uv_pair(r0, r1);
            *u_dst.add(x / 2) = u;
            *v_dst.add(x / 2) = v;
        }
        x += 2;
    }
}

#[allow(unsafe_code)]
pub fn bgra_to_i420_bt601_limited(
    bgra: &[u8],
    pitch: usize,
    y_plane: &mut [u8],
    u_plane: &mut [u8],
    v_plane: &mut [u8],
    y_stride: usize,
    width: usize,
    height: usize,
) {
    assert!(width.is_multiple_of(2) && height.is_multiple_of(2));
    assert!(pitch >= width * 4 && bgra.len() >= pitch * height);
    assert!(y_stride >= width && y_stride.is_multiple_of(2));
    let uv_stride = y_stride / 2;
    assert!(y_plane.len() >= y_stride * height);
    assert!(u_plane.len() >= uv_stride * (height / 2));
    assert!(v_plane.len() >= uv_stride * (height / 2));

    #[cfg(all(target_arch = "x86_64", not(feature = "scalar-dsp")))]
    let use_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(all(target_arch = "x86_64", not(feature = "scalar-dsp"))))]
    let use_avx2 = false;

    for row in (0..height).step_by(2) {
        let src0 = &bgra[row * pitch..row * pitch + width * 4];
        let src1 = &bgra[(row + 1) * pitch..(row + 1) * pitch + width * 4];
        let (y0, y1) = y_plane[row * y_stride..(row + 2) * y_stride].split_at_mut(y_stride);
        let u_dst = &mut u_plane[(row / 2) * uv_stride..(row / 2) * uv_stride + width / 2];
        let v_dst = &mut v_plane[(row / 2) * uv_stride..(row / 2) * uv_stride + width / 2];
        #[cfg(all(target_arch = "x86_64", not(feature = "scalar-dsp")))]
        if use_avx2 {
            unsafe {
                bgra_row_pair_to_i420_avx2(
                    src0.as_ptr(),
                    src1.as_ptr(),
                    y0.as_mut_ptr(),
                    y1.as_mut_ptr(),
                    u_dst.as_mut_ptr(),
                    v_dst.as_mut_ptr(),
                    width,
                );
            }
            continue;
        }
        let _ = use_avx2;
        for x in (0..width).step_by(2) {
            let r0 = &src0[x * 4..x * 4 + 8];
            let r1 = &src1[x * 4..x * 4 + 8];
            y0[x] = scalar_y(r0[0], r0[1], r0[2]);
            y0[x + 1] = scalar_y(r0[4], r0[5], r0[6]);
            y1[x] = scalar_y(r1[0], r1[1], r1[2]);
            y1[x + 1] = scalar_y(r1[4], r1[5], r1[6]);
            let (u, v) = scalar_uv_pair(r0, r1);
            u_dst[x / 2] = u;
            v_dst[x / 2] = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avx2_bgra_to_i420_matches_scalar_bit_exact() {
        let (w, h) = (36usize, 6usize);
        let pitch = w * 4 + 16;
        let mut bgra = vec![0u8; pitch * h];
        for row in 0..h {
            for col in 0..w {
                let off = row * pitch + col * 4;
                bgra[off] = ((col * 17 + row * 31) & 0xFF) as u8;
                bgra[off + 1] = ((col * 29 + row * 13 + 7) & 0xFF) as u8;
                bgra[off + 2] = ((col * 7 + row * 43 + 19) & 0xFF) as u8;
                bgra[off + 3] = 255;
            }
        }
        let y_stride = 48usize;
        let mut y_simd = vec![0u8; y_stride * h];
        let mut u_simd = vec![0u8; (y_stride / 2) * (h / 2)];
        let mut v_simd = vec![0u8; (y_stride / 2) * (h / 2)];
        bgra_to_i420_bt601_limited(
            &bgra, pitch, &mut y_simd, &mut u_simd, &mut v_simd, y_stride, w, h,
        );

        for row in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                let r0 = &bgra[row * pitch + x * 4..row * pitch + x * 4 + 8];
                let r1 = &bgra[(row + 1) * pitch + x * 4..(row + 1) * pitch + x * 4 + 8];
                assert_eq!(y_simd[row * y_stride + x], scalar_y(r0[0], r0[1], r0[2]));
                assert_eq!(
                    y_simd[row * y_stride + x + 1],
                    scalar_y(r0[4], r0[5], r0[6])
                );
                assert_eq!(
                    y_simd[(row + 1) * y_stride + x],
                    scalar_y(r1[0], r1[1], r1[2])
                );
                assert_eq!(
                    y_simd[(row + 1) * y_stride + x + 1],
                    scalar_y(r1[4], r1[5], r1[6])
                );
                let (u, v) = scalar_uv_pair(r0, r1);
                assert_eq!(u_simd[(row / 2) * (y_stride / 2) + x / 2], u);
                assert_eq!(v_simd[(row / 2) * (y_stride / 2) + x / 2], v);
            }
        }
    }
}
