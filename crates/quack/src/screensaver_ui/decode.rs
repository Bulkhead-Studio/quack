// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Fast off-UI-thread photo decoding and fixed-point RGB/RGBA downscaling for the screensaver.
//! Matches cached album `1600px` long edges with zero software resize on single slides and uses
//! iterative 2×2 box pre-halving + integer bilinear resampling for diptychs and >1600px photos.

use std::path::Path;

use quack_agent::screensaver::SlidePresentation;
use slint::{Rgba8Pixel, SharedPixelBuffer};

pub(super) const SINGLE_MAX_EDGE: u32 = 1600;
pub(super) const DIPTYCH_MAX_EDGE: u32 = 960;

pub(super) fn decode_max_edge(pres: &SlidePresentation) -> u32 {
    if pres.layout == "diptych" {
        DIPTYCH_MAX_EDGE
    } else {
        SINGLE_MAX_EDGE
    }
}

pub fn decode_slide_off_thread(
    pres: &SlidePresentation,
) -> (
    Option<SharedPixelBuffer<Rgba8Pixel>>,
    Option<SharedPixelBuffer<Rgba8Pixel>>,
) {
    let max_edge = decode_max_edge(pres);
    match pres.secondary.as_ref() {
        Some(sec) => std::thread::scope(|s| {
            let p_handle = s.spawn(|| decode_photo_path(&pres.primary.asset_path, max_edge));
            let secondary = decode_photo_path(&sec.asset_path, max_edge);
            let primary = p_handle.join().ok().flatten();
            (primary, secondary)
        }),
        None => (decode_photo_path(&pres.primary.asset_path, max_edge), None),
    }
}

pub(super) fn fit_within_max_edge(src_w: u32, src_h: u32, max_edge: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_edge == 0 || (src_w <= max_edge && src_h <= max_edge) {
        return (src_w, src_h);
    }
    if src_w >= src_h {
        let scaled_h = ((u64::from(src_h) * u64::from(max_edge) + u64::from(src_w) / 2)
            / u64::from(src_w)) as u32;
        (max_edge, scaled_h.clamp(1, max_edge))
    } else {
        let scaled_w = ((u64::from(src_w) * u64::from(max_edge) + u64::from(src_h) / 2)
            / u64::from(src_h)) as u32;
        (scaled_w.clamp(1, max_edge), max_edge)
    }
}

fn halve_box_2x2<const CH: usize>(src: &[u8], src_w: u32, src_h: u32) -> (Vec<u8>, u32, u32) {
    let dst_w = (src_w / 2).max(1);
    let dst_h = (src_h / 2).max(1);
    let stride = src_w as usize * CH;
    let mut dst = vec![0u8; dst_w as usize * dst_h as usize * CH];
    for y in 0..dst_h as usize {
        let row0 = (y * 2) * stride;
        let row1 = ((y * 2 + 1).min(src_h as usize - 1)) * stride;
        let out_row = &mut dst[y * dst_w as usize * CH..(y + 1) * dst_w as usize * CH];
        for x in 0..dst_w as usize {
            let x0 = (x * 2) * CH;
            let x1 = ((x * 2 + 1).min(src_w as usize - 1)) * CH;
            let base_out = x * CH;
            for c in 0..CH {
                let sum = u32::from(src[row0 + x0 + c])
                    + u32::from(src[row0 + x1 + c])
                    + u32::from(src[row1 + x0 + c])
                    + u32::from(src[row1 + x1 + c]);
                out_row[base_out + c] = ((sum + 2) >> 2) as u8;
            }
        }
    }
    (dst, dst_w, dst_h)
}

fn bilinear_to_rgba_buffer<const CH: usize>(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(dst_w, dst_h);
    let out_pixels = out.make_mut_slice();
    let max_x = (src_w - 1) as usize;
    let max_y = (src_h - 1) as usize;
    let stride = src_w as usize * CH;

    let mut x_lut = Vec::with_capacity(dst_w as usize);
    for dx in 0..dst_w as usize {
        let pos = ((dx as f64 + 0.5) * f64::from(src_w) / f64::from(dst_w) - 0.5)
            .clamp(0.0, max_x as f64);
        let x0 = pos.floor() as usize;
        let x1 = (x0 + 1).min(max_x);
        let wx = ((pos - x0 as f64) * 256.0).round() as u32;
        x_lut.push((x0 * CH, x1 * CH, wx));
    }

    for dy in 0..dst_h as usize {
        let pos = ((dy as f64 + 0.5) * f64::from(src_h) / f64::from(dst_h) - 0.5)
            .clamp(0.0, max_y as f64);
        let y0 = pos.floor() as usize;
        let y1 = (y0 + 1).min(max_y);
        let wy = ((pos - y0 as f64) * 256.0).round() as u32;
        let inv_wy = 256 - wy;
        let row0 = &src[y0 * stride..(y0 + 1) * stride];
        let row1 = &src[y1 * stride..(y1 + 1) * stride];
        let dst_row = &mut out_pixels[dy * dst_w as usize..(dy + 1) * dst_w as usize];

        for (pixel, &(x0, x1, wx)) in dst_row.iter_mut().zip(&x_lut) {
            let inv_wx = 256 - wx;
            let w00 = inv_wx * inv_wy;
            let w01 = wx * inv_wy;
            let w10 = inv_wx * wy;
            let w11 = wx * wy;
            let interp = |c: usize| -> u8 {
                let sum = u32::from(row0[x0 + c]) * w00
                    + u32::from(row0[x1 + c]) * w01
                    + u32::from(row1[x0 + c]) * w10
                    + u32::from(row1[x1 + c]) * w11;
                ((sum + 32_768) >> 16) as u8
            };
            *pixel = Rgba8Pixel {
                r: interp(0),
                g: interp(1),
                b: interp(2),
                a: if CH == 4 { interp(3) } else { 255 },
            };
        }
    }
    out
}

fn fast_downscale_to_rgba_buffer<const CH: usize>(
    raw: &[u8],
    src_w: u32,
    src_h: u32,
    max_edge: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let (dst_w, dst_h) = fit_within_max_edge(src_w, src_h, max_edge);
    if dst_w == src_w && dst_h == src_h {
        let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(src_w, src_h);
        if CH == 3 {
            for (dst, src) in out.make_mut_slice().iter_mut().zip(raw.chunks_exact(3)) {
                *dst = Rgba8Pixel {
                    r: src[0],
                    g: src[1],
                    b: src[2],
                    a: 255,
                };
            }
        } else {
            for (dst, src) in out.make_mut_slice().iter_mut().zip(raw.chunks_exact(4)) {
                *dst = Rgba8Pixel {
                    r: src[0],
                    g: src[1],
                    b: src[2],
                    a: src[3],
                };
            }
        }
        return out;
    }

    let mut owned: Option<Vec<u8>> = None;
    let mut cur_w = src_w;
    let mut cur_h = src_h;
    while cur_w >= dst_w.saturating_mul(2) && cur_h >= dst_h.saturating_mul(2) {
        let slice = owned.as_deref().unwrap_or(raw);
        let (halved, next_w, next_h) = halve_box_2x2::<CH>(slice, cur_w, cur_h);
        owned = Some(halved);
        cur_w = next_w;
        cur_h = next_h;
    }
    let slice = owned.as_deref().unwrap_or(raw);
    bilinear_to_rgba_buffer::<CH>(slice, cur_w, cur_h, dst_w, dst_h)
}

pub(super) fn dynamic_image_to_rgba_buffer(
    img: image::DynamicImage,
    max_edge: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    match img {
        image::DynamicImage::ImageRgb8(rgb) => {
            let (w, h) = rgb.dimensions();
            fast_downscale_to_rgba_buffer::<3>(rgb.as_raw(), w, h, max_edge)
        }
        image::DynamicImage::ImageRgba8(rgba) => {
            let (w, h) = rgba.dimensions();
            fast_downscale_to_rgba_buffer::<4>(rgba.as_raw(), w, h, max_edge)
        }
        other => {
            let rgba = other.to_rgba8();
            let (w, h) = rgba.dimensions();
            fast_downscale_to_rgba_buffer::<4>(rgba.as_raw(), w, h, max_edge)
        }
    }
}

pub(super) fn decode_photo_path(
    path: &Path,
    max_edge: u32,
) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let img = crate::ui::camera::decode_bounded_image(path).ok()?;
    Some(dynamic_image_to_rgba_buffer(img, max_edge))
}
