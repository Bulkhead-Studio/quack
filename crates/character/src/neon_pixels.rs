// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Hand-tuned ARM64 NEON pixel format kernels for character rig frame decoding.

/// Scalar reference implementation converting packed RGB24 (`3 * N` bytes) into
/// RGBA32 (`4 * N` bytes) with opaque alpha (`0xFF`).
#[inline]
#[allow(dead_code)] // WHY: scalar reference used on non-aarch64 targets and parity tests; aarch64 dispatches to NEON.
pub(crate) fn rgb24_to_rgba32_scalar(src: &[u8], dst: &mut [u8]) {
    for (rgb, rgba) in src.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
        rgba[0] = rgb[0];
        rgba[1] = rgb[1];
        rgba[2] = rgb[2];
        rgba[3] = 255;
    }
}

/// Converts packed RGB24 pixels into RGBA32 with opaque alpha (`255`).
///
/// On `aarch64`, processes 16 pixels (48 RGB bytes -> 64 RGBA bytes) per
/// iteration using NEON `vld3q_u8` / `vst4q_u8` de-interleave/interleave
/// vector instructions, then handles any `< 16` pixel tail via scalar loop.
#[inline]
pub(crate) fn rgb24_to_rgba32(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    {
        // AArch64 ABI mandates NEON (`asimd`), so this runs on every ARM64 target.
        // SAFETY: `rgb24_to_rgba32_neon` bounds all pointer arithmetic to
        // `min(src.len() / 3, dst.len() / 4)`.
        unsafe { rgb24_to_rgba32_neon(src, dst) };
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        rgb24_to_rgba32_scalar(src, dst);
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn rgb24_to_rgba32_neon(src: &[u8], dst: &mut [u8]) {
    use std::arch::aarch64::{uint8x16x4_t, vdupq_n_u8, vld3q_u8, vst4q_u8};

    let pixels = (src.len() / 3).min(dst.len() / 4);
    let simd_chunks = pixels / 16;
    let simd_pixels = simd_chunks * 16;

    let alpha = vdupq_n_u8(255);
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();

    for i in 0..simd_chunks {
        // SAFETY: `i < simd_chunks` implies `(i + 1) * 48 <= simd_pixels * 3 <= src.len()`
        // and `(i + 1) * 64 <= simd_pixels * 4 <= dst.len()`. `vld3q_u8` and `vst4q_u8`
        // operate on byte lanes with 1-byte alignment requirements.
        unsafe {
            let rgb = vld3q_u8(src_ptr.add(i * 48));
            let rgba = uint8x16x4_t(rgb.0, rgb.1, rgb.2, alpha);
            vst4q_u8(dst_ptr.add(i * 64), rgba);
        }
    }

    if simd_pixels < pixels {
        rgb24_to_rgba32_scalar(&src[simd_pixels * 3..], &mut dst[simd_pixels * 4..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    fn make_rgb_pattern(pixels: usize) -> Vec<u8> {
        let mut src = Vec::with_capacity(pixels * 3);
        for i in 0..pixels {
            src.push(((i * 37 + 11) & 0xff) as u8);
            src.push(((i * 73 + 29) & 0xff) as u8);
            src.push(((i * 131 + 53) & 0xff) as u8);
        }
        src
    }

    #[test]
    fn rgb24_to_rgba32_matches_scalar_all_sizes() {
        let sizes = [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 63, 1024, 1024 * 1024];
        for pixels in sizes {
            let src = make_rgb_pattern(pixels);
            let mut expected = vec![0xAAu8; pixels * 4];
            let mut actual = vec![0x55u8; pixels * 4];

            rgb24_to_rgba32_scalar(&src, &mut expected);
            rgb24_to_rgba32(&src, &mut actual);

            assert_eq!(actual, expected, "mismatch at pixel count {pixels}");
        }

        // Verify unaligned / trailing-byte handling matches `chunks_exact` semantics.
        let src_extra = make_rgb_pattern(17);
        let mut dst_extra = vec![0xEEu8; 17 * 4 + 3];
        let mut expected_extra = vec![0xEEu8; 17 * 4 + 3];
        rgb24_to_rgba32_scalar(&src_extra[..17 * 3 - 1], &mut expected_extra);
        rgb24_to_rgba32(&src_extra[..17 * 3 - 1], &mut dst_extra);
        assert_eq!(dst_extra, expected_extra);
    }

    #[test]
    fn rgb24_to_rgba32_bench_smoke() {
        const PIXELS: usize = 1024 * 1024;
        const ITERS: usize = 32;

        let src = make_rgb_pattern(PIXELS);
        let mut dst_scalar = vec![0u8; PIXELS * 4];
        let mut dst_neon = vec![0u8; PIXELS * 4];

        // Warm caches
        rgb24_to_rgba32_scalar(black_box(&src), black_box(&mut dst_scalar));
        rgb24_to_rgba32(black_box(&src), black_box(&mut dst_neon));

        let t0 = Instant::now();
        for _ in 0..ITERS {
            rgb24_to_rgba32_scalar(black_box(&src), black_box(&mut dst_scalar));
        }
        let scalar_dur = t0.elapsed();

        let t1 = Instant::now();
        for _ in 0..ITERS {
            rgb24_to_rgba32(black_box(&src), black_box(&mut dst_neon));
        }
        let neon_dur = t1.elapsed();

        assert_eq!(dst_neon, dst_scalar);

        let scalar_ms = scalar_dur.as_secs_f64() * 1000.0 / ITERS as f64;
        let neon_ms = neon_dur.as_secs_f64() * 1000.0 / ITERS as f64;
        let speedup = scalar_dur.as_secs_f64() / neon_dur.as_secs_f64().max(1e-9);
        eprintln!(
            "rgb24_to_rgba32 1024x1024 ({ITERS} iters): scalar={scalar_ms:.3} ms/frame, neon={neon_ms:.3} ms/frame, speedup={speedup:.2}x (arch={})",
            std::env::consts::ARCH
        );
    }
}
