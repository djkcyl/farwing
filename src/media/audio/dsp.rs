//! Fixed-rate stereo resampling (quality 5). Playback uses 48 kHz input;
//! microphone capture converts the device's native rate to 48 kHz.
//!
//! Rust adaptation of SpeexDSP 1.2.1 resample.c by Jean-Marc Valin (2007).
//! Filter design and coefficients retain the Speex BSD license; see
//! COPYING.SpeexDSP. This is not an implementation of Speex echo cancellation,
//! jitter buffering, or its unused variable-rate/quality APIs.

use anyhow::{Result, ensure};

const INPUT_RATE: usize = 48_000;
const INPUT_CHUNK: usize = 160;
const BASE_TAPS: usize = 80;

pub(crate) struct Resampler {
    taps: usize,
    denominator: usize,
    integer_step: usize,
    fraction_step: usize,
    position: usize,
    phase: usize,
    history: Vec<[f32; 2]>,
    filter: Filter,
}

enum Filter {
    Direct(Vec<f32>),
    Interpolated { table: Vec<f32>, oversample: usize },
}

impl Resampler {
    pub fn new(output_rate: u32) -> Result<Self> {
        Self::with_rates(INPUT_RATE as u32, output_rate)
    }

    pub(crate) fn with_rates(input_rate: u32, output_rate: u32) -> Result<Self> {
        ensure!(
            (8_000..=384_000).contains(&output_rate) && (8_000..=384_000).contains(&input_rate),
            "不支持采样率转换：{input_rate} → {output_rate}"
        );
        let input_rate = input_rate as usize;
        let output_rate = output_rate as usize;
        let divisor = gcd(input_rate, output_rate);
        let numerator = input_rate / divisor;
        let denominator = output_rate / divisor;
        let mut taps = BASE_TAPS;
        let mut oversample = 16;
        let cutoff = if numerator > denominator {
            // The reference truncates the rational tap count before aligning it.
            taps = (BASE_TAPS * numerator / denominator).next_multiple_of(8);
            for factor in [2, 4, 8, 16] {
                if factor * denominator < numerator {
                    oversample >>= 1;
                }
            }
            0.922_f32 * denominator as f32 / numerator as f32
        } else {
            0.940_f32
        };
        let filter = if taps * denominator <= taps * oversample + 8 {
            let mut table = Vec::with_capacity(taps * denominator);
            for phase in 0..denominator {
                for tap in 0..taps {
                    let x = (tap as i32 - taps as i32 / 2 + 1) as f32
                        - phase as f32 / denominator as f32;
                    table.push(sinc(cutoff, x, taps));
                }
            }
            Filter::Direct(table)
        } else {
            let table = (0..taps * oversample + 8)
                .map(|index| {
                    sinc(
                        cutoff,
                        (index as i32 - 4) as f32 / oversample as f32 - (taps / 2) as f32,
                        taps,
                    )
                })
                .collect();
            Filter::Interpolated { table, oversample }
        };
        Ok(Self {
            taps,
            denominator,
            integer_step: numerator / denominator,
            fraction_step: numerator % denominator,
            position: 0,
            phase: 0,
            // Preserve the original zero history and group delay. No skip_zeros.
            history: vec![[0.0; 2]; taps - 1 + INPUT_CHUNK],
            filter,
        })
    }

    /// Returns interleaved samples consumed/produced. No allocation or locking
    /// occurs here. A short output buffer leaves the remaining input to caller.
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<(usize, usize)> {
        ensure!(
            input.len().is_multiple_of(2) && output.len().is_multiple_of(2),
            "音频重采样声道不完整"
        );
        let mut consumed = 0;
        let mut produced = 0;
        let history_len = self.taps - 1;
        #[cfg(target_arch = "x86_64")]
        let use_avx2_fma = std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("fma");
        #[cfg(not(target_arch = "x86_64"))]
        let use_avx2_fma = false;
        while consumed < input.len() / 2 && produced < output.len() / 2 {
            let frames = (input.len() / 2 - consumed).min(INPUT_CHUNK);
            for (frame, sample) in self.history[history_len..history_len + frames]
                .iter_mut()
                .zip(input[consumed * 2..].chunks_exact(2))
            {
                *frame = [sample[0], sample[1]];
            }
            while self.position < frames && produced < output.len() / 2 {
                let samples = &self.history[self.position..self.position + self.taps];
                let result = match &self.filter {
                    Filter::Direct(table) => {
                        let coefficients =
                            &table[self.phase * self.taps..(self.phase + 1) * self.taps];
                        dot_direct(coefficients, samples, use_avx2_fma)
                    }
                    Filter::Interpolated { table, oversample } => {
                        let fraction = self.phase * oversample;
                        let offset = fraction / self.denominator;
                        let fraction =
                            (fraction % self.denominator) as f32 / self.denominator as f32;
                        let start = 2 + oversample - offset;
                        let sums =
                            dot_interpolated(table, start, *oversample, samples, use_avx2_fma);
                        let weights = cubic(fraction);
                        sums.map(|sum| {
                            weights[0] * sum[0]
                                + weights[1] * sum[1]
                                + weights[2] * sum[2]
                                + weights[3] * sum[3]
                        })
                    }
                };
                output[produced * 2..produced * 2 + 2].copy_from_slice(&result);
                produced += 1;
                self.position += self.integer_step;
                self.phase += self.fraction_step;
                if self.phase >= self.denominator {
                    self.phase -= self.denominator;
                    self.position += 1;
                }
            }
            let used = self.position.min(frames);
            self.position -= used;
            self.history.copy_within(used..used + history_len, 0);
            consumed += used;
        }
        Ok((consumed * 2, produced * 2))
    }
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn cubic(fraction: f32) -> [f32; 4] {
    let first = -0.16667_f32 * fraction + 0.16667_f32 * fraction * fraction * fraction;
    let second =
        fraction + 0.5_f32 * fraction * fraction - 0.5_f32 * fraction * fraction * fraction;
    let fourth = -0.33333_f32 * fraction + 0.5_f32 * fraction * fraction
        - 0.16667_f32 * fraction * fraction * fraction;
    let third = (1.0_f64 - first as f64 - second as f64 - fourth as f64) as f32;
    [first, second, third, fourth]
}

fn sinc(cutoff: f32, x: f32, taps: usize) -> f32 {
    if (x as f64).abs() < 1e-6 {
        return cutoff;
    }
    if (x as f64).abs() > 0.5 * taps as f64 {
        return 0.0;
    }
    let angle = std::f64::consts::PI * (x * cutoff) as f64;
    (cutoff as f64 * angle.sin() / angle * window((2.0 * x as f64 / taps as f64).abs() as f32))
        as f32
}

fn window(x: f32) -> f64 {
    let position = x * 32.0;
    let index = position.floor() as usize;
    let fraction = position - index as f32;
    let square = (fraction * fraction) as f64;
    let cube = (fraction * fraction * fraction) as f64;
    let fraction = fraction as f64;
    let d = -0.1666666667 * fraction + 0.1666666667 * cube;
    let c = fraction + 0.5 * square - 0.5 * cube;
    let a = -0.3333333333 * fraction + 0.5 * square - 0.1666666667 * cube;
    let b = 1.0 - d - c - a;
    a * KAISER10[index]
        + b * KAISER10[index + 1]
        + c * KAISER10[index + 2]
        + d * KAISER10[index + 3]
}

const KAISER10: [f64; 36] = [
    0.99537781, 1.0, 0.99537781, 0.98162644, 0.95908712, 0.92831446, 0.89005583, 0.84522401,
    0.79486424, 0.74011713, 0.68217934, 0.62226347, 0.56155915, 0.50119680, 0.44221549, 0.38553619,
    0.33194107, 0.28205962, 0.23636152, 0.19515633, 0.15859932, 0.12670280, 0.09935205, 0.07632451,
    0.05731132, 0.04193980, 0.02979584, 0.02044510, 0.01345224, 0.00839739, 0.00488951, 0.00257636,
    0.00115101, 0.00035515, 0.0, 0.0,
];

#[inline]
fn dot_direct(coefficients: &[f32], samples: &[[f32; 2]], use_avx2_fma: bool) -> [f32; 2] {
    #[cfg(target_arch = "x86_64")]
    if use_avx2_fma && coefficients.len() >= 4 {
        return unsafe { dot_direct_avx2(coefficients, samples) };
    }
    #[cfg(target_arch = "x86_64")]
    if coefficients.len() >= 4 {
        return unsafe { dot_direct_sse2(coefficients, samples) };
    }
    let mut sum = [0.0f32; 2];
    for (&coefficient, sample) in coefficients.iter().zip(samples) {
        sum[0] += coefficient * sample[0];
        sum[1] += coefficient * sample[1];
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_direct_avx2(coefficients: &[f32], samples: &[[f32; 2]]) -> [f32; 2] {
    use std::arch::x86_64::*;
    let n = coefficients.len().min(samples.len());
    let mut i = 0usize;
    unsafe {
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let samp_ptr = samples.as_ptr().cast::<f32>();
        let coef_ptr = coefficients.as_ptr();
        while i + 8 <= n {
            let c128_0 = _mm_loadu_ps(coef_ptr.add(i));
            let c256_0 = _mm256_insertf128_ps(
                _mm256_castps128_ps256(_mm_unpacklo_ps(c128_0, c128_0)),
                _mm_unpackhi_ps(c128_0, c128_0),
                1,
            );
            let s256_0 = _mm256_loadu_ps(samp_ptr.add(i * 2));
            acc0 = _mm256_fmadd_ps(c256_0, s256_0, acc0);

            let c128_1 = _mm_loadu_ps(coef_ptr.add(i + 4));
            let c256_1 = _mm256_insertf128_ps(
                _mm256_castps128_ps256(_mm_unpacklo_ps(c128_1, c128_1)),
                _mm_unpackhi_ps(c128_1, c128_1),
                1,
            );
            let s256_1 = _mm256_loadu_ps(samp_ptr.add((i + 4) * 2));
            acc1 = _mm256_fmadd_ps(c256_1, s256_1, acc1);
            i += 8;
        }
        let mut acc = _mm256_add_ps(acc0, acc1);
        while i + 4 <= n {
            let c128 = _mm_loadu_ps(coef_ptr.add(i));
            let c256 = _mm256_insertf128_ps(
                _mm256_castps128_ps256(_mm_unpacklo_ps(c128, c128)),
                _mm_unpackhi_ps(c128, c128),
                1,
            );
            let s256 = _mm256_loadu_ps(samp_ptr.add(i * 2));
            acc = _mm256_fmadd_ps(c256, s256, acc);
            i += 4;
        }
        let hi = _mm256_extractf128_ps(acc, 1);
        let lo = _mm256_castps256_ps128(acc);
        let sum4 = _mm_add_ps(lo, hi); // [L0+L2, R0+R2, L1+L3, R1+R3]
        let sum2 = _mm_add_ps(sum4, _mm_movehl_ps(sum4, sum4));
        let mut out = [0.0f32; 4];
        _mm_storeu_ps(out.as_mut_ptr(), sum2);
        let mut sum = [out[0], out[1]];
        while i < n {
            let c = *coefficients.get_unchecked(i);
            let s = *samples.get_unchecked(i);
            sum[0] += c * s[0];
            sum[1] += c * s[1];
            i += 1;
        }
        sum
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn dot_direct_sse2(coefficients: &[f32], samples: &[[f32; 2]]) -> [f32; 2] {
    use std::arch::x86_64::*;
    let n = coefficients.len().min(samples.len());
    let mut i = 0usize;
    unsafe {
        let mut acc = _mm_setzero_ps();
        let samp_ptr = samples.as_ptr().cast::<f32>();
        let coef_ptr = coefficients.as_ptr();
        while i + 2 <= n {
            let c0 = *coef_ptr.add(i);
            let c1 = *coef_ptr.add(i + 1);
            let c = _mm_set_ps(c1, c1, c0, c0);
            let s = _mm_loadu_ps(samp_ptr.add(i * 2));
            acc = _mm_add_ps(acc, _mm_mul_ps(c, s));
            i += 2;
        }
        let sum2 = _mm_add_ps(acc, _mm_movehl_ps(acc, acc));
        let mut out = [0.0f32; 4];
        _mm_storeu_ps(out.as_mut_ptr(), sum2);
        let mut sum = [out[0], out[1]];
        while i < n {
            let c = *coefficients.get_unchecked(i);
            let s = *samples.get_unchecked(i);
            sum[0] += c * s[0];
            sum[1] += c * s[1];
            i += 1;
        }
        sum
    }
}

#[inline]
fn dot_interpolated(
    table: &[f32],
    start: usize,
    oversample: usize,
    samples: &[[f32; 2]],
    use_avx2_fma: bool,
) -> [[f32; 4]; 2] {
    #[cfg(target_arch = "x86_64")]
    if use_avx2_fma {
        return unsafe { dot_interpolated_avx2(table, start, oversample, samples) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        return unsafe { dot_interpolated_sse2(table, start, oversample, samples) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut sums = [[0.0f32; 4]; 2];
        for (index, sample) in samples.iter().enumerate() {
            let index = start + index * oversample;
            let coefficients = &table[index..index + 4];
            sums[0][0] += sample[0] * coefficients[0];
            sums[0][1] += sample[0] * coefficients[1];
            sums[0][2] += sample[0] * coefficients[2];
            sums[0][3] += sample[0] * coefficients[3];
            sums[1][0] += sample[1] * coefficients[0];
            sums[1][1] += sample[1] * coefficients[1];
            sums[1][2] += sample[1] * coefficients[2];
            sums[1][3] += sample[1] * coefficients[3];
        }
        sums
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_interpolated_avx2(
    table: &[f32],
    start: usize,
    oversample: usize,
    samples: &[[f32; 2]],
) -> [[f32; 4]; 2] {
    use std::arch::x86_64::*;
    let n = samples.len();
    let max_idx = start + (n.saturating_sub(1)) * oversample + 4;
    assert!(max_idx <= table.len());
    unsafe {
        // 4 independent 256-bit accumulators break the 4-cycle FMA dependency
        // chain across 80 taps, with direct memory `vbroadcastf128`.
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        let tbl_ptr = table.as_ptr();
        let mut offset = start;
        let mut i = 0usize;
        while i + 4 <= n {
            macro_rules! step {
                ($acc:ident, $k:expr) => {{
                    let s = *samples.get_unchecked(i + $k);
                    let c128 = _mm_loadu_ps(tbl_ptr.add(offset));
                    let c256 = _mm256_set_m128(c128, c128);
                    let s256 = _mm256_set_m128(_mm_set1_ps(s[1]), _mm_set1_ps(s[0]));
                    $acc = _mm256_fmadd_ps(s256, c256, $acc);
                    offset += oversample;
                }};
            }
            step!(acc0, 0);
            step!(acc1, 1);
            step!(acc2, 2);
            step!(acc3, 3);
            i += 4;
        }
        let mut acc = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
        while i < n {
            let s = *samples.get_unchecked(i);
            let c128 = _mm_loadu_ps(tbl_ptr.add(offset));
            let c256 = _mm256_set_m128(c128, c128);
            let s256 = _mm256_set_m128(_mm_set1_ps(s[1]), _mm_set1_ps(s[0]));
            acc = _mm256_fmadd_ps(s256, c256, acc);
            offset += oversample;
            i += 1;
        }
        let mut out = [[0.0f32; 4]; 2];
        _mm256_storeu_ps(out.as_mut_ptr().cast::<f32>(), acc);
        out
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn dot_interpolated_sse2(
    table: &[f32],
    start: usize,
    oversample: usize,
    samples: &[[f32; 2]],
) -> [[f32; 4]; 2] {
    use std::arch::x86_64::*;
    let max_idx = start + (samples.len().saturating_sub(1)) * oversample + 4;
    assert!(max_idx <= table.len());
    unsafe {
        let mut acc_l = _mm_setzero_ps();
        let mut acc_r = _mm_setzero_ps();
        let tbl_ptr = table.as_ptr();
        let mut offset = start;
        for sample in samples {
            let c = _mm_loadu_ps(tbl_ptr.add(offset));
            acc_l = _mm_add_ps(acc_l, _mm_mul_ps(_mm_set1_ps(sample[0]), c));
            acc_r = _mm_add_ps(acc_r, _mm_mul_ps(_mm_set1_ps(sample[1]), c));
            offset += oversample;
        }
        let mut out = [[0.0f32; 4]; 2];
        _mm_storeu_ps(out[0].as_mut_ptr(), acc_l);
        _mm_storeu_ps(out[1].as_mut_ptr(), acc_r);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simd_resampler_matches_scalar_reference() {
        let coeffs: Vec<f32> = (0..80).map(|i| ((i as f32) * 0.17).sin() * 0.05).collect();
        let samples: Vec<[f32; 2]> = (0..80)
            .map(|i| [((i as f32) * 0.31).cos(), ((i as f32) * 0.23).sin()])
            .collect();
        let mut scalar = [0.0f32; 2];
        for (&c, s) in coeffs.iter().zip(&samples) {
            scalar[0] += c * s[0];
            scalar[1] += c * s[1];
        }
        let simd = dot_direct(&coeffs, &samples, true);
        assert!((simd[0] - scalar[0]).abs() < 1e-5);
        assert!((simd[1] - scalar[1]).abs() < 1e-5);

        let table: Vec<f32> = (0..80 * 16 + 16)
            .map(|i| ((i as f32) * 0.07).cos() * 0.03)
            .collect();
        let mut scalar_i = [[0.0f32; 4]; 2];
        for (idx, s) in samples.iter().enumerate() {
            let off = 5 + idx * 16;
            for k in 0..4 {
                scalar_i[0][k] += s[0] * table[off + k];
                scalar_i[1][k] += s[1] * table[off + k];
            }
        }
        let simd_i = dot_interpolated(&table, 5, 16, &samples, true);
        for ch in 0..2 {
            for k in 0..4 {
                assert!((simd_i[ch][k] - scalar_i[ch][k]).abs() < 1e-5);
            }
        }
    }
}
