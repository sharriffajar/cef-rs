//! High-throughput BT.709 TV-range (`Y ∈ [16, 235]`, `U, V ∈ [16, 240]`) BGRA → YUV420p (I420)
//! converter with runtime-dispatched AVX2 SIMD acceleration and portable scalar fallback.
//!
//! Converting directly into the shared-memory slot inside `cef-rs-worker` shrinks IPC/pipe
//! bandwidth by 2.67x (3.11 MB vs 8.29 MB at 1080p) and eliminates FFmpeg `swscale` CPU overhead.

/// Converts tightly packed full-range BGRA (`width * height * 4` bytes) into planar BT.709
/// TV-range YUV420p (`Y: W*H`, `U: (W/2)*(H/2)`, `V: (W/2)*(H/2)`).
///
/// # Panics
/// Panics if `width` or `height` is not even, or if `src`/`dst` lengths do not match.
pub fn bgra_to_yuv420p_bt709_tv(src: &[u8], width: u32, height: u32, dst: &mut [u8]) {
    let w = width as usize;
    let h = height as usize;
    assert!(w.is_multiple_of(2) && h.is_multiple_of(2));
    assert_eq!(src.len(), w * h * 4);
    assert_eq!(dst.len(), w * h * 3 / 2);

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 feature detection succeeded above, and slice lengths/even dimensions
            // were validated before entering the unsafe kernel.
            unsafe {
                bgra_to_yuv420p_bt709_tv_avx2(src, w, h, dst);
            }
            return;
        }
    }

    bgra_to_yuv420p_bt709_tv_scalar(src, w, h, dst);
}

#[inline(always)]
fn eval_y(b: i32, g: i32, r: i32) -> u8 {
    (((8 * b + 79 * g + 23 * r + 64) >> 7) + 16).clamp(0, 255) as u8
}

#[inline(always)]
fn eval_u(b: i32, g: i32, r: i32) -> u8 {
    (((56 * b - 43 * g - 13 * r + 64) >> 7) + 128).clamp(0, 255) as u8
}

#[inline(always)]
fn eval_v(b: i32, g: i32, r: i32) -> u8 {
    (((-5 * b - 51 * g + 56 * r + 64) >> 7) + 128).clamp(0, 255) as u8
}

/// Portable scalar BT.709 TV-range BGRA → YUV420p kernel (also used for tail columns and tests).
pub fn bgra_to_yuv420p_bt709_tv_scalar(src: &[u8], w: usize, h: usize, dst: &mut [u8]) {
    let y_len = w * h;
    let uv_w = w / 2;
    let uv_len = uv_w * (h / 2);
    let (y_plane, uv_planes) = dst.split_at_mut(y_len);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);
    let row_stride = w * 4;

    for row in (0..h).step_by(2) {
        let s0 = &src[row * row_stride..(row + 1) * row_stride];
        let s1 = &src[(row + 1) * row_stride..(row + 2) * row_stride];
        let (y0, y1) = y_plane[row * w..(row + 2) * w].split_at_mut(w);
        let u_row = &mut u_plane[(row / 2) * uv_w..(row / 2 + 1) * uv_w];
        let v_row = &mut v_plane[(row / 2) * uv_w..(row / 2 + 1) * uv_w];

        convert_row_pair_scalar(s0, s1, y0, y1, u_row, v_row, 0, w);
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn convert_row_pair_scalar(
    s0: &[u8],
    s1: &[u8],
    y0: &mut [u8],
    y1: &mut [u8],
    u_row: &mut [u8],
    v_row: &mut [u8],
    start_x: usize,
    width: usize,
) {
    let mut x = start_x;
    while x < width {
        let i0 = x * 4;
        let i1 = i0 + 4;

        let b00 = s0[i0] as i32;
        let g00 = s0[i0 + 1] as i32;
        let r00 = s0[i0 + 2] as i32;

        let b01 = s0[i1] as i32;
        let g01 = s0[i1 + 1] as i32;
        let r01 = s0[i1 + 2] as i32;

        let b10 = s1[i0] as i32;
        let g10 = s1[i0 + 1] as i32;
        let r10 = s1[i0 + 2] as i32;

        let b11 = s1[i1] as i32;
        let g11 = s1[i1 + 1] as i32;
        let r11 = s1[i1 + 2] as i32;

        y0[x] = eval_y(b00, g00, r00);
        y0[x + 1] = eval_y(b01, g01, r01);
        y1[x] = eval_y(b10, g10, r10);
        y1[x + 1] = eval_y(b11, g11, r11);

        // Two-step rounded averaging matches `_mm256_avg_epu8` vertically then horizontally.
        let bv0 = (b00 + b10 + 1) >> 1;
        let bv1 = (b01 + b11 + 1) >> 1;
        let b_avg = (bv0 + bv1 + 1) >> 1;

        let gv0 = (g00 + g10 + 1) >> 1;
        let gv1 = (g01 + g11 + 1) >> 1;
        let g_avg = (gv0 + gv1 + 1) >> 1;

        let rv0 = (r00 + r10 + 1) >> 1;
        let rv1 = (r01 + r11 + 1) >> 1;
        let r_avg = (rv0 + rv1 + 1) >> 1;

        let cx = x / 2;
        u_row[cx] = eval_u(b_avg, g_avg, r_avg);
        v_row[cx] = eval_v(b_avg, g_avg, r_avg);

        x += 2;
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn bgra_to_yuv420p_bt709_tv_avx2(src: &[u8], w: usize, h: usize, dst: &mut [u8]) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    // BT.709 TV-range 7-bit fixed-point weights in packed BGRA order:
    //   Y = (( 8*B + 79*G + 23*R + 64) >> 7) + 16
    //   U = ((56*B - 43*G - 13*R + 64) >> 7) + 128
    //   V = ((-5*B - 51*G + 56*R + 64) >> 7) + 128
    let y_coeff = _mm256_setr_epi8(
        8, 79, 23, 0, 8, 79, 23, 0, 8, 79, 23, 0, 8, 79, 23, 0, 8, 79, 23, 0, 8, 79, 23, 0, 8, 79,
        23, 0, 8, 79, 23, 0,
    );
    let u_coeff = _mm256_setr_epi8(
        56, -43, -13, 0, 56, -43, -13, 0, 56, -43, -13, 0, 56, -43, -13, 0, 56, -43, -13, 0, 56,
        -43, -13, 0, 56, -43, -13, 0, 56, -43, -13, 0,
    );
    let v_coeff = _mm256_setr_epi8(
        -5, -51, 56, 0, -5, -51, 56, 0, -5, -51, 56, 0, -5, -51, 56, 0, -5, -51, 56, 0, -5, -51,
        56, 0, -5, -51, 56, 0, -5, -51, 56, 0,
    );
    let ones_16 = _mm256_set1_epi16(1);
    let round_64 = _mm256_set1_epi32(64);
    let y_bias = _mm256_set1_epi32(16);
    let uv_bias = _mm256_set1_epi32(128);

    let y_len = w * h;
    let uv_w = w / 2;
    let uv_len = uv_w * (h / 2);
    let (y_plane, uv_planes) = dst.split_at_mut(y_len);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);
    let row_stride = w * 4;
    let simd_width = w & !15;

    for row in (0..h).step_by(2) {
        let s0 = &src[row * row_stride..(row + 1) * row_stride];
        let s1 = &src[(row + 1) * row_stride..(row + 2) * row_stride];
        let (y0, y1) = y_plane[row * w..(row + 2) * w].split_at_mut(w);
        let u_row = &mut u_plane[(row / 2) * uv_w..(row / 2 + 1) * uv_w];
        let v_row = &mut v_plane[(row / 2) * uv_w..(row / 2 + 1) * uv_w];

        let mut x = 0usize;
        while x < simd_width {
            let off = x * 4;
            let r0_lo = _mm256_loadu_si256(s0.as_ptr().add(off) as *const __m256i);
            let r0_hi = _mm256_loadu_si256(s0.as_ptr().add(off + 32) as *const __m256i);
            let r1_lo = _mm256_loadu_si256(s1.as_ptr().add(off) as *const __m256i);
            let r1_hi = _mm256_loadu_si256(s1.as_ptr().add(off + 32) as *const __m256i);

            // Row 0 luma (16 pixels -> 16 bytes)
            let y0_a = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(r0_lo, y_coeff), ones_16),
                        round_64,
                    ),
                    7,
                ),
                y_bias,
            );
            let y0_b = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(r0_hi, y_coeff), ones_16),
                        round_64,
                    ),
                    7,
                ),
                y_bias,
            );
            let y0_16 = _mm256_permute4x64_epi64(_mm256_packs_epi32(y0_a, y0_b), 0xD8);
            let y0_8 = _mm_packus_epi16(
                _mm256_castsi256_si128(y0_16),
                _mm256_extracti128_si256(y0_16, 1),
            );
            _mm_storeu_si128(y0.as_mut_ptr().add(x) as *mut __m128i, y0_8);

            // Row 1 luma (16 pixels -> 16 bytes)
            let y1_a = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(r1_lo, y_coeff), ones_16),
                        round_64,
                    ),
                    7,
                ),
                y_bias,
            );
            let y1_b = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(r1_hi, y_coeff), ones_16),
                        round_64,
                    ),
                    7,
                ),
                y_bias,
            );
            let y1_16 = _mm256_permute4x64_epi64(_mm256_packs_epi32(y1_a, y1_b), 0xD8);
            let y1_8 = _mm_packus_epi16(
                _mm256_castsi256_si128(y1_16),
                _mm256_extracti128_si256(y1_16, 1),
            );
            _mm_storeu_si128(y1.as_mut_ptr().add(x) as *mut __m128i, y1_8);

            // 2x2 chroma downsampling: vertical avg then horizontal avg of adjacent BGRA pairs.
            let vavg_lo = _mm256_avg_epu8(r0_lo, r1_lo);
            let vavg_hi = _mm256_avg_epu8(r0_hi, r1_hi);
            let havg_lo = _mm256_avg_epu8(vavg_lo, _mm256_srli_si256(vavg_lo, 4));
            let havg_hi = _mm256_avg_epu8(vavg_hi, _mm256_srli_si256(vavg_hi, 4));

            // Pack the 8 even BGRA dwords [0,2,4,6] from havg_lo and [0,2,4,6] from havg_hi
            // into one contiguous 8-pixel __m256i.
            let even_lo = _mm256_permute4x64_epi64(_mm256_shuffle_epi32(havg_lo, 0x88), 0xD8);
            let even_hi = _mm256_permute4x64_epi64(_mm256_shuffle_epi32(havg_hi, 0x88), 0xD8);
            let chroma_bgra = _mm256_permute2x128_si256(even_lo, even_hi, 0x20);

            let u32 = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(chroma_bgra, u_coeff), ones_16),
                        round_64,
                    ),
                    7,
                ),
                uv_bias,
            );
            let v32 = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_madd_epi16(_mm256_maddubs_epi16(chroma_bgra, v_coeff), ones_16),
                        round_64,
                    ),
                    7,
                ),
                uv_bias,
            );

            // Pack U (8 i32s) and V (8 i32s) together: [u0..u7 | v0..v7] -> 16 u8s in one 128-bit lane!
            let uv16 = _mm256_permute4x64_epi64(_mm256_packs_epi32(u32, v32), 0xD8);
            let uv8 = _mm_packus_epi16(
                _mm256_castsi256_si128(uv16),
                _mm256_extracti128_si256(uv16, 1),
            );
            let cx = x / 2;
            let u_qword = _mm_cvtsi128_si64(uv8) as u64;
            let v_qword = _mm_cvtsi128_si64(_mm_srli_si128(uv8, 8)) as u64;
            std::ptr::copy_nonoverlapping(
                &u_qword as *const u64 as *const u8,
                u_row.as_mut_ptr().add(cx),
                8,
            );
            std::ptr::copy_nonoverlapping(
                &v_qword as *const u64 as *const u8,
                v_row.as_mut_ptr().add(cx),
                8,
            );

            x += 16;
        }

        if simd_width < w {
            convert_row_pair_scalar(s0, s1, y0, y1, u_row, v_row, simd_width, w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avx2_and_scalar_bt709_yuv420p_match_bit_for_bit_across_aligned_and_tail_widths() {
        for (w, h) in [(2u32, 2u32), (16, 4), (34, 18), (1920, 1080)] {
            let mut src = vec![0u8; (w as usize) * (h as usize) * 4];
            let mut state = 0x1234_5678_9ABC_DEF0u64 ^ ((w as u64) << 16) ^ (h as u64);
            for chunk in src.as_chunks_mut::<4>().0 {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                chunk[0] = (state >> 56) as u8;
                chunk[1] = (state >> 48) as u8;
                chunk[2] = (state >> 40) as u8;
                chunk[3] = 255;
            }
            let mut dst_dispatch = vec![0u8; (w as usize) * (h as usize) * 3 / 2];
            let mut dst_scalar = vec![0u8; (w as usize) * (h as usize) * 3 / 2];
            bgra_to_yuv420p_bt709_tv(&src, w, h, &mut dst_dispatch);
            bgra_to_yuv420p_bt709_tv_scalar(&src, w as usize, h as usize, &mut dst_scalar);
            assert_eq!(
                dst_dispatch, dst_scalar,
                "AVX2 and scalar outputs diverged for {w}x{h}"
            );
        }
    }

    #[test]
    fn bt709_tv_range_exact_primaries_and_neutral_grays() {
        let test_colors: [([u8; 4], u8, u8, u8); 5] = [
            // Black: Y=16, U=128, V=128
            ([0, 0, 0, 255], 16, 128, 128),
            // White: Y=235, U=128, V=128
            ([255, 255, 255, 255], 235, 128, 128),
            // Pure Red (B=0, G=0, R=255): Y=63, U=102, V=240
            ([0, 0, 255, 255], 63, 102, 240),
            // Pure Green (B=0, G=255, R=0): Y=173, U=42, V=26
            ([0, 255, 0, 255], 173, 42, 26),
            // Pure Blue (B=255, G=0, R=0): Y=32, U=240, V=118
            ([255, 0, 0, 255], 32, 240, 118),
        ];
        for (bgra, exp_y, exp_u, exp_v) in test_colors {
            let mut src = Vec::with_capacity(16 * 2 * 4);
            for _ in 0..32 {
                src.extend_from_slice(&bgra);
            }
            let mut dst = vec![0u8; 16 * 2 * 3 / 2];
            bgra_to_yuv420p_bt709_tv(&src, 16, 2, &mut dst);
            let y = dst[0];
            let u = dst[32];
            let v = dst[40];
            assert!(
                (y as i32 - exp_y as i32).abs() <= 1,
                "bgra={bgra:?}: Y={y} expected {exp_y}"
            );
            assert!(
                (u as i32 - exp_u as i32).abs() <= 1,
                "bgra={bgra:?}: U={u} expected {exp_u}"
            );
            assert!(
                (v as i32 - exp_v as i32).abs() <= 1,
                "bgra={bgra:?}: V={v} expected {exp_v}"
            );
        }
    }
}
