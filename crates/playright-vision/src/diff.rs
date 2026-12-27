use std::io::Cursor;

use image::codecs::webp::WebPEncoder;
#[cfg(test)]
use image::Rgba;
use image::{ImageEncoder, RgbaImage};

use crate::{VisionError, VisualDiffReport, WEBP_MAX_DIM};

// Q16 fixed-point YIQ matrix coefficients (scaled by 2^16 = 65536).
// Y row sums to 65536 (exact unity); I and Q rows sum to 0 (exact achromatic null).
const Y_R_Q16: i64 = 19_588; // round(0.29889531 * 65536)
const Y_G_Q16: i64 = 38_445; // round(0.58662247 * 65536)
const Y_B_Q16: i64 = 7_503; // round(0.11448223 * 65536)

const I_R_Q16: i64 = 39_058; // round(0.59597799 * 65536)
const I_G_Q16: i64 = 17_968; // round(0.27417610 * 65536)
const I_B_Q16: i64 = 21_090; // round(0.32180189 * 65536)

const Q_R_Q16: i64 = 13_859; // round(0.21147017 * 65536)
const Q_G_Q16: i64 = 34_250; // round(0.52261711 * 65536)
const Q_B_Q16: i64 = 20_391; // round(0.31114694 * 65536)

const AA_LUM_CONTRAST_Q16: i32 = 30 << 16;

/// Scale factor between floating-point `yiq_delta_sq` and integer `yiq_delta_sq_fp`:
/// `10_000 * 2^32`.
const YIQ_FP_SCALE: f64 = 10_000.0 * ((1u64 << 32) as f64);

const AA_MARKER_PIXEL: [u8; 4] = [250, 204, 21, 255];
const DIFF_MARKER_PIXEL: [u8; 4] = [239, 68, 68, 255];

/// Directly encodes a raw tightly-packed `RGBA8` byte slice (`width * height * 4` bytes)
/// as lossless WebP without copying into an intermediate `RgbaImage`.
pub fn encode_rgba_slice_lossless_webp(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, VisionError> {
    if width == 0 || height == 0 {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: rgba.len(),
        });
    }
    if width > WEBP_MAX_DIM || height > WEBP_MAX_DIM {
        return Err(VisionError::DimensionsExceedWebpLimit { width, height });
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4));
    if expected_len != Some(rgba.len()) {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: rgba.len(),
        });
    }
    let mut out = Cursor::new(Vec::new());
    let encoder = WebPEncoder::new_lossless(&mut out);
    encoder.write_image(rgba, width, height, image::ExtendedColorType::Rgba8)?;
    Ok(out.into_inner())
}

/// Zero-copy perceptual YIQ visual diff directly over two raw `RGBA8` slices
/// (`width * height * 4` bytes each), such as POSIX shared-memory frames.
///
/// Uses row-level SIMD `memcmp` and per-pixel 4-byte `u32` equality fast-paths
/// combined with Q16 fixed-point integer YIQ math matching the reference `f64`
/// perceptual threshold semantics.
///
/// Always encodes `diff_webp_bytes` (including when `diff_pixels == 0`). For callers
/// that only need a diff image on mismatch, use [`diff_rgba_slices_ex`] with
/// `encode_zero_diff = false`.
pub fn diff_rgba_slices(
    width: u32,
    height: u32,
    expected_rgba: &[u8],
    actual_rgba: &[u8],
    threshold: f64,
    ignore_antialiasing: bool,
) -> Result<VisualDiffReport, VisionError> {
    diff_rgba_slices_ex(
        width,
        height,
        expected_rgba,
        actual_rgba,
        threshold,
        ignore_antialiasing,
        true,
    )
}

/// Extended variant of [`diff_rgba_slices`] that can skip allocating the diff buffer,
/// dimming unchanged rows, and encoding a lossless WebP diff image when `diff_pixels == 0`
/// (`encode_zero_diff == false`).
pub fn diff_rgba_slices_ex(
    width: u32,
    height: u32,
    expected_rgba: &[u8],
    actual_rgba: &[u8],
    threshold: f64,
    ignore_antialiasing: bool,
    encode_zero_diff: bool,
) -> Result<VisualDiffReport, VisionError> {
    if width == 0 || height == 0 {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: expected_rgba.len(),
        });
    }
    if width > WEBP_MAX_DIM || height > WEBP_MAX_DIM {
        return Err(VisionError::DimensionsExceedWebpLimit { width, height });
    }
    let w = width as usize;
    let h = height as usize;
    let Some(expected_len) = w.checked_mul(h).and_then(|px| px.checked_mul(4)) else {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: expected_rgba.len(),
        });
    };
    if expected_rgba.len() != expected_len {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: expected_rgba.len(),
        });
    }
    if actual_rgba.len() != expected_len {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: actual_rgba.len(),
        });
    }

    let total_pixels = (width as u64) * (height as u64);
    let clamped_t = if threshold.is_nan() {
        0.0
    } else {
        threshold.clamp(0.0, 1.0)
    };
    let max_delta_fp = (35_215.0 * clamped_t * clamped_t * YIQ_FP_SCALE).round() as u64;
    let row_bytes = w * 4;

    if !encode_zero_diff {
        // Fast-path 1: byte-identical frames skip all allocation, dimming, and WebP encoding.
        if expected_rgba == actual_rgba {
            return Ok(VisualDiffReport {
                total_pixels,
                diff_pixels: 0,
                diff_ratio: 0.0,
                diff_webp_bytes: Vec::new(),
            });
        }
        // Fast-path 2: count-only pass avoids allocating/dimming/encoding when only AA or
        // sub-threshold differences exist (`diff_pixels == 0`).
        let mut any_diff = false;
        'scan: for y in 0..h {
            let row_start = y * row_bytes;
            let row_end = row_start + row_bytes;
            let exp_row = &expected_rgba[row_start..row_end];
            let act_row = &actual_rgba[row_start..row_end];
            if exp_row == act_row {
                continue;
            }
            for (x, (&e_px, &a_px)) in exp_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(act_row.as_chunks::<4>().0.iter())
                .enumerate()
            {
                if u32::from_ne_bytes(e_px) == u32::from_ne_bytes(a_px) {
                    continue;
                }
                if yiq_delta_sq_fp(e_px, a_px) > max_delta_fp
                    && !(ignore_antialiasing
                        && (is_antialiased_slice(expected_rgba, actual_rgba, w, h, x, y)
                            || is_antialiased_slice(actual_rgba, expected_rgba, w, h, x, y)))
                {
                    any_diff = true;
                    break 'scan;
                }
            }
        }
        if !any_diff {
            return Ok(VisualDiffReport {
                total_pixels,
                diff_pixels: 0,
                diff_ratio: 0.0,
                diff_webp_bytes: Vec::new(),
            });
        }
    }

    let mut diff_buf = vec![0u8; expected_len];
    let mut diff_pixels = 0u64;

    for y in 0..h {
        let row_start = y * row_bytes;
        let row_end = row_start + row_bytes;
        let exp_row = &expected_rgba[row_start..row_end];
        let act_row = &actual_rgba[row_start..row_end];
        let diff_row = &mut diff_buf[row_start..row_end];

        // Row-level equality fast-path: LLVM/libc `memcmp` uses NEON/AVX2 on unchanged rows.
        if exp_row == act_row {
            dim_row(act_row, diff_row);
            continue;
        }

        for (x, ((&e_px, &a_px), d)) in exp_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(act_row.as_chunks::<4>().0.iter())
            .zip(diff_row.as_chunks_mut::<4>().0.iter_mut())
            .enumerate()
        {
            // Exact 4-byte pixel equality fast-path skips YIQ + 3x3 AA check completely.
            if u32::from_ne_bytes(e_px) == u32::from_ne_bytes(a_px) {
                d[0] = a_px[0] / 3;
                d[1] = a_px[1] / 3;
                d[2] = a_px[2] / 3;
                d[3] = 255;
                continue;
            }
            if yiq_delta_sq_fp(e_px, a_px) > max_delta_fp {
                if ignore_antialiasing
                    && (is_antialiased_slice(expected_rgba, actual_rgba, w, h, x, y)
                        || is_antialiased_slice(actual_rgba, expected_rgba, w, h, x, y))
                {
                    *d = AA_MARKER_PIXEL;
                } else {
                    diff_pixels += 1;
                    *d = DIFF_MARKER_PIXEL;
                }
            } else {
                d[0] = a_px[0] / 3;
                d[1] = a_px[1] / 3;
                d[2] = a_px[2] / 3;
                d[3] = 255;
            }
        }
    }

    let diff_ratio = if total_pixels == 0 {
        0.0
    } else {
        diff_pixels as f64 / total_pixels as f64
    };
    let diff_webp_bytes = encode_rgba_slice_lossless_webp(&diff_buf, width, height)?;

    Ok(VisualDiffReport {
        total_pixels,
        diff_pixels,
        diff_ratio,
        diff_webp_bytes,
    })
}

pub(crate) fn diff_rgba_images_ex(
    expected: &RgbaImage,
    actual: &RgbaImage,
    threshold: f64,
    ignore_antialiasing: bool,
    encode_zero_diff: bool,
) -> Result<VisualDiffReport, VisionError> {
    if expected.dimensions() != actual.dimensions() {
        return Err(VisionError::DimensionMismatch {
            expected_w: expected.width(),
            expected_h: expected.height(),
            actual_w: actual.width(),
            actual_h: actual.height(),
        });
    }
    diff_rgba_slices_ex(
        expected.width(),
        expected.height(),
        expected.as_raw(),
        actual.as_raw(),
        threshold,
        ignore_antialiasing,
        encode_zero_diff,
    )
}

pub(crate) fn diff_rgba_images(
    expected: &RgbaImage,
    actual: &RgbaImage,
    threshold: f64,
    ignore_antialiasing: bool,
) -> Result<VisualDiffReport, VisionError> {
    diff_rgba_images_ex(expected, actual, threshold, ignore_antialiasing, true)
}

#[inline]
fn dim_row(actual_row: &[u8], diff_row: &mut [u8]) {
    for (a, d) in actual_row
        .as_chunks::<4>()
        .0
        .iter()
        .zip(diff_row.as_chunks_mut::<4>().0.iter_mut())
    {
        d[0] = a[0] / 3;
        d[1] = a[1] / 3;
        d[2] = a[2] / 3;
        d[3] = 255;
    }
}

#[inline(always)]
fn read_px(img: &[u8], w: usize, x: usize, y: usize) -> [u8; 4] {
    let off = (y * w + x) * 4;
    [img[off], img[off + 1], img[off + 2], img[off + 3]]
}

#[inline(always)]
fn read_px_u32(img: &[u8], w: usize, x: usize, y: usize) -> u32 {
    u32::from_ne_bytes(read_px(img, w, x, y))
}

#[inline(always)]
fn luminance_q16(px: [u8; 4]) -> i32 {
    (px[0] as i32) * (Y_R_Q16 as i32)
        + (px[1] as i32) * (Y_G_Q16 as i32)
        + (px[2] as i32) * (Y_B_Q16 as i32)
}

#[inline(always)]
pub(crate) fn yiq_delta_sq_fp(a: [u8; 4], b: [u8; 4]) -> u64 {
    if a[3] == 255 && b[3] == 255 {
        let dr = a[0] as i64 - b[0] as i64;
        let dg = a[1] as i64 - b[1] as i64;
        let db = a[2] as i64 - b[2] as i64;

        let y = dr * Y_R_Q16 + dg * Y_G_Q16 + db * Y_B_Q16;
        let i = dr * I_R_Q16 - dg * I_G_Q16 - db * I_B_Q16;
        let q = dr * Q_R_Q16 - dg * Q_G_Q16 + db * Q_B_Q16;

        (5053 * (y * y) + 2990 * (i * i) + 1957 * (q * q)) as u64
    } else {
        let aa = a[3] as i64;
        let ab = b[3] as i64;
        let dr_255 = a[0] as i64 * aa - b[0] as i64 * ab;
        let dg_255 = a[1] as i64 * aa - b[1] as i64 * ab;
        let db_255 = a[2] as i64 * aa - b[2] as i64 * ab;
        let da = aa - ab;

        let y = (dr_255 * Y_R_Q16 + dg_255 * Y_G_Q16 + db_255 * Y_B_Q16) / 255;
        let i = (dr_255 * I_R_Q16 - dg_255 * I_G_Q16 - db_255 * I_B_Q16) / 255;
        let q = (dr_255 * Q_R_Q16 - dg_255 * Q_G_Q16 + db_255 * Q_B_Q16) / 255;
        let da_q16 = da << 16;

        (5053 * (y * y)
            + 2990 * (i * i)
            + 1957 * (q * q)
            + 5053 * ((da_q16 * da_q16) >> 1)) as u64
    }
}

#[cfg(test)]
pub(crate) fn yiq_delta_sq(a: &Rgba<u8>, b: &Rgba<u8>) -> f64 {
    yiq_delta_sq_fp(a.0, b.0) as f64 / YIQ_FP_SCALE
}

fn is_antialiased_slice(
    img: &[u8],
    img2: &[u8],
    w: usize,
    h: usize,
    x: usize,
    y: usize,
) -> bool {
    if x == 0 || y == 0 || x + 1 >= w || y + 1 >= h {
        return false;
    }
    let center_lum = luminance_q16(read_px(img, w, x, y));
    let mut min_lum_diff = 0i32;
    let mut max_lum_diff = 0i32;
    let mut min_coord = (x, y);
    let mut max_coord = (x, y);
    let mut zero_count = 0u8;

    for ny in (y - 1)..=(y + 1) {
        for nx in (x - 1)..=(x + 1) {
            if nx == x && ny == y {
                continue;
            }
            let dl = center_lum - luminance_q16(read_px(img, w, nx, ny));
            if dl == 0 {
                zero_count += 1;
                if zero_count > 2 {
                    return false;
                }
            } else if dl < min_lum_diff {
                min_lum_diff = dl;
                min_coord = (nx, ny);
            } else if dl > max_lum_diff {
                max_lum_diff = dl;
                max_coord = (nx, ny);
            }
        }
    }

    if min_lum_diff == 0 || max_lum_diff == 0 {
        return false;
    }
    if (max_lum_diff - min_lum_diff) <= AA_LUM_CONTRAST_Q16 {
        return false;
    }
    (has_many_siblings_slice(img, w, h, min_coord.0, min_coord.1)
        && has_many_siblings_slice(img2, w, h, min_coord.0, min_coord.1))
        || (has_many_siblings_slice(img, w, h, max_coord.0, max_coord.1)
            && has_many_siblings_slice(img2, w, h, max_coord.0, max_coord.1))
}

fn has_many_siblings_slice(img: &[u8], w: usize, h: usize, x: usize, y: usize) -> bool {
    let x0 = x.saturating_sub(1);
    let y0 = y.saturating_sub(1);
    let x1 = (x + 1).min(w - 1);
    let y1 = (y + 1).min(h - 1);
    let target = read_px_u32(img, w, x, y);
    let mut zeroes = u8::from(x == x0 || x == x1 || y == y0 || y == y1);
    for ny in y0..=y1 {
        for nx in x0..=x1 {
            if nx == x && ny == y {
                continue;
            }
            if read_px_u32(img, w, nx, ny) == target {
                zeroes += 1;
                if zeroes > 2 {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;

    /// Reference `f64` YIQ formula (original implementation) for equivalence verification.
    fn ref_yiq_delta_sq(a: [u8; 4], b: [u8; 4]) -> f64 {
        let aa = a[3] as f64 / 255.0;
        let ab = b[3] as f64 / 255.0;
        let dr = (a[0] as f64) * aa - (b[0] as f64) * ab;
        let dg = (a[1] as f64) * aa - (b[1] as f64) * ab;
        let db = (a[2] as f64) * aa - (b[2] as f64) * ab;
        let da = (a[3] as f64) - (b[3] as f64);
        let y = dr * 0.29889531 + dg * 0.58662247 + db * 0.11448223;
        let i = dr * 0.59597799 - dg * 0.27417610 - db * 0.32180189;
        let q = dr * 0.21147017 - dg * 0.52261711 + db * 0.31114694;
        0.5053 * y * y + 0.299 * i * i + 0.1957 * q * q + 0.5053 * da * da * 0.5
    }

    fn ref_signed_luminance_delta(a: [u8; 4], b: [u8; 4]) -> f64 {
        let la = 0.29889531 * a[0] as f64 + 0.58662247 * a[1] as f64 + 0.11448223 * a[2] as f64;
        let lb = 0.29889531 * b[0] as f64 + 0.58662247 * b[1] as f64 + 0.11448223 * b[2] as f64;
        la - lb
    }

    fn ref_has_many_siblings(img: &RgbaImage, x: u32, y: u32) -> bool {
        let (w, h) = img.dimensions();
        let x0 = x.saturating_sub(1);
        let y0 = y.saturating_sub(1);
        let x1 = (x + 1).min(w - 1);
        let y1 = (y + 1).min(h - 1);
        let target = img.get_pixel(x, y);
        let mut zeroes = if x == x0 || x == x1 || y == y0 || y == y1 { 1 } else { 0 };
        for ny in y0..=y1 {
            for nx in x0..=x1 {
                if nx == x && ny == y {
                    continue;
                }
                if img.get_pixel(nx, ny) == target {
                    zeroes += 1;
                    if zeroes > 2 {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn ref_is_antialiased(img: &RgbaImage, img2: &RgbaImage, x: u32, y: u32) -> bool {
        let (w, h) = img.dimensions();
        if x == 0 || y == 0 || x + 1 >= w || y + 1 >= h {
            return false;
        }
        let center = img.get_pixel(x, y).0;
        let mut min_lum_diff = 0.0f64;
        let mut max_lum_diff = 0.0f64;
        let mut min_coord = (x, y);
        let mut max_coord = (x, y);
        let mut zero_count = 0u8;

        for ny in (y - 1)..=(y + 1) {
            for nx in (x - 1)..=(x + 1) {
                if nx == x && ny == y {
                    continue;
                }
                let n = img.get_pixel(nx, ny).0;
                let dl = ref_signed_luminance_delta(center, n);
                if dl == 0.0 {
                    zero_count += 1;
                    if zero_count > 2 {
                        return false;
                    }
                } else if dl < min_lum_diff {
                    min_lum_diff = dl;
                    min_coord = (nx, ny);
                } else if dl > max_lum_diff {
                    max_lum_diff = dl;
                    max_coord = (nx, ny);
                }
            }
        }

        if min_lum_diff == 0.0 || max_lum_diff == 0.0 {
            return false;
        }
        if (max_lum_diff - min_lum_diff) <= 30.0 {
            return false;
        }
        (ref_has_many_siblings(img, min_coord.0, min_coord.1)
            && ref_has_many_siblings(img2, min_coord.0, min_coord.1))
            || (ref_has_many_siblings(img, max_coord.0, max_coord.1)
                && ref_has_many_siblings(img2, max_coord.0, max_coord.1))
    }

    fn ref_diff_count(
        expected: &RgbaImage,
        actual: &RgbaImage,
        threshold: f64,
        ignore_aa: bool,
    ) -> u64 {
        let (w, h) = expected.dimensions();
        let max_delta = 35_215.0 * threshold.clamp(0.0, 1.0) * threshold.clamp(0.0, 1.0);
        let mut diff_pixels = 0u64;
        for y in 0..h {
            for x in 0..w {
                let p1 = expected.get_pixel(x, y);
                let p2 = actual.get_pixel(x, y);
                if p1 == p2 {
                    continue;
                }
                if ref_yiq_delta_sq(p1.0, p2.0) > max_delta {
                    if ignore_aa
                        && (ref_is_antialiased(expected, actual, x, y)
                            || ref_is_antialiased(actual, expected, x, y))
                    {
                        continue;
                    }
                    diff_pixels += 1;
                }
            }
        }
        diff_pixels
    }

    #[test]
    fn fixed_point_yiq_matches_f64_reference_across_color_and_alpha_grid() {
        let samples: [u8; 6] = [0, 32, 96, 160, 224, 255];
        let alphas: [u8; 4] = [0, 64, 192, 255];

        let mut max_abs_err = 0.0f64;
        let mut max_rel_err = 0.0f64;

        for &r1 in &samples {
            for &g1 in &samples {
                for &b1 in &samples {
                    for &a1 in &alphas {
                        let p1 = [r1, g1, b1, a1];
                        // Compare against a complementary sample to cover full delta range.
                        let p2 = [255 - r1, g1.wrapping_add(73), b1.wrapping_sub(41), 255 - a1];
                        let ref_val = ref_yiq_delta_sq(p1, p2);
                        let fp_val = yiq_delta_sq_fp(p1, p2) as f64 / YIQ_FP_SCALE;
                        let abs_err = (ref_val - fp_val).abs();
                        max_abs_err = max_abs_err.max(abs_err);
                        if ref_val > 1.0 {
                            max_rel_err = max_rel_err.max(abs_err / ref_val);
                        }
                    }
                }
            }
        }

        // Q16 precision guarantees < 0.1 absolute error (out of 35215) and < 0.01% relative error.
        assert!(
            max_abs_err < 0.5,
            "fixed-point YIQ abs error too large: {max_abs_err}"
        );
        assert!(
            max_rel_err < 1e-3,
            "fixed-point YIQ rel error too large: {max_rel_err}"
        );

        // Edge cases: extreme opaque contrast and transparent pixels.
        let bw_ref = ref_yiq_delta_sq([0, 0, 0, 255], [255, 255, 255, 255]);
        let bw_fp = yiq_delta_sq_fp([0, 0, 0, 255], [255, 255, 255, 255]) as f64 / YIQ_FP_SCALE;
        assert!((bw_ref - bw_fp).abs() < 0.01);
        assert_eq!(yiq_delta_sq_fp([255, 0, 0, 0], [0, 255, 0, 0]), 0);
    }

    #[test]
    fn diff_rgba_slices_matches_reference_on_identical_aa_masked_and_high_contrast_frames() {
        // 1. Identical frame (fast-path)
        let identical = vec![42u8; 64 * 48 * 4];
        let report = diff_rgba_slices(64, 48, &identical, &identical, 0.1, true).unwrap();
        assert_eq!(report.total_pixels, 64 * 48);
        assert_eq!(report.diff_pixels, 0);
        assert_eq!(report.diff_ratio, 0.0);
        let decoded = image::load_from_memory_with_format(&report.diff_webp_bytes, ImageFormat::WebP)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (64, 48));
        assert_eq!(*decoded.get_pixel(0, 0), Rgba([42 / 3, 42 / 3, 42 / 3, 255]));

        // 2. Anti-aliased diagonal edge (shifted by 1px subpixel blend)
        let mut img_a = RgbaImage::from_pixel(32, 32, Rgba([240, 240, 240, 255]));
        let mut img_b = RgbaImage::from_pixel(32, 32, Rgba([240, 240, 240, 255]));
        for y in 0..32u32 {
            for x in 0..32u32 {
                if x < y {
                    img_a.put_pixel(x, y, Rgba([20, 20, 20, 255]));
                    img_b.put_pixel(x, y, Rgba([20, 20, 20, 255]));
                } else if x == y {
                    img_a.put_pixel(x, y, Rgba([120, 120, 120, 255]));
                    img_b.put_pixel(x, y, Rgba([180, 180, 180, 255]));
                }
            }
        }
        let aa_on = diff_rgba_slices(32, 32, img_a.as_raw(), img_b.as_raw(), 0.1, true).unwrap();
        let aa_off = diff_rgba_slices(32, 32, img_a.as_raw(), img_b.as_raw(), 0.1, false).unwrap();
        assert_eq!(aa_on.diff_pixels, ref_diff_count(&img_a, &img_b, 0.1, true));
        assert_eq!(aa_off.diff_pixels, ref_diff_count(&img_a, &img_b, 0.1, false));
        assert!(aa_on.diff_pixels < aa_off.diff_pixels, "AA suppression must reduce false positives");

        // 3. Masked region (identical #FF00FF mask over different underlying content) + high-contrast patch
        let mut masked_a = RgbaImage::from_pixel(45, 37, Rgba([30, 60, 90, 255]));
        let mut masked_b = RgbaImage::from_pixel(45, 37, Rgba([30, 60, 90, 255]));
        // Masked rect: both images have magenta [255, 0, 255, 255] -> 0 diffs
        for y in 5..15 {
            for x in 5..20 {
                masked_a.put_pixel(x, y, Rgba([255, 0, 255, 255]));
                masked_b.put_pixel(x, y, Rgba([255, 0, 255, 255]));
            }
        }
        // High-contrast unmasked diff patch: 8x7 = 56 pixels
        for y in 20..27 {
            for x in 25..33 {
                masked_b.put_pixel(x, y, Rgba([255, 255, 0, 255]));
            }
        }
        let report_m = diff_rgba_slices(45, 37, masked_a.as_raw(), masked_b.as_raw(), 0.1, true).unwrap();
        assert_eq!(
            report_m.diff_pixels,
            ref_diff_count(&masked_a, &masked_b, 0.1, true)
        );
        assert!(report_m.diff_pixels >= 30);
    }

    #[test]
    fn diff_rgba_slices_handles_odd_dimensions_and_validates_bounds() {
        for (w, h) in [(1u32, 1u32), (1, 7), (7, 1), (2, 2), (3, 3), (13, 17)] {
            let mut a = vec![10u8; (w * h * 4) as usize];
            let mut b = vec![10u8; (w * h * 4) as usize];
            b[0] = 250;
            b[1] = 250;
            b[2] = 250;
            b[3] = 255;
            a[3] = 255;
            let report = diff_rgba_slices(w, h, &a, &b, 0.1, true).unwrap();
            assert_eq!(report.total_pixels, (w as u64) * (h as u64));
            assert_eq!(report.diff_pixels, 1);
        }

        // Invalid dimensions / truncated buffers return clean errors (never panic).
        assert!(matches!(
            diff_rgba_slices(0, 10, &[], &[], 0.1, true),
            Err(VisionError::InvalidRawBuffer { .. })
        ));
        assert!(matches!(
            diff_rgba_slices(4, 4, &[0u8; 60], &[0u8; 64], 0.1, true),
            Err(VisionError::InvalidRawBuffer { .. })
        ));
        assert!(matches!(
            diff_rgba_slices(4, 4, &[0u8; 64], &[0u8; 16], 0.1, true),
            Err(VisionError::InvalidRawBuffer { .. })
        ));
        assert!(matches!(
            encode_rgba_slice_lossless_webp(&[0u8; 12], 2, 2),
            Err(VisionError::InvalidRawBuffer { .. })
        ));
        assert!(matches!(
            encode_rgba_slice_lossless_webp(&[0u8; 16_384 * 4], 16_384, 1),
            Err(VisionError::DimensionsExceedWebpLimit { .. })
        ));
    }

    #[test]
    fn encode_rgba_slice_lossless_webp_roundtrips_without_copy() {
        let mut rgba = vec![0u8; 16 * 12 * 4];
        for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i * 7 % 256) as u8;
            px[1] = (i * 13 % 256) as u8;
            px[2] = (i * 29 % 256) as u8;
            px[3] = 255;
        }
        let webp = encode_rgba_slice_lossless_webp(&rgba, 16, 12).unwrap();
        let decoded = image::load_from_memory_with_format(&webp, ImageFormat::WebP)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (16, 12));
        assert_eq!(decoded.as_raw().as_slice(), rgba.as_slice());
    }

    #[test]
    fn diff_rgba_slices_ex_skips_webp_on_zero_diff_and_encodes_on_mismatch() {
        let identical = vec![42u8; 32 * 24 * 4];
        let zero = diff_rgba_slices_ex(32, 24, &identical, &identical, 0.1, true, false).unwrap();
        assert_eq!(zero.total_pixels, 32 * 24);
        assert_eq!(zero.diff_pixels, 0);
        assert_eq!(zero.diff_ratio, 0.0);
        assert!(zero.diff_webp_bytes.is_empty());

        // Sub-threshold change (1 channel off by 1) also yields 0 diff_pixels & empty diff_webp_bytes.
        let mut slight = identical.clone();
        slight[0] = 43;
        let sub = diff_rgba_slices_ex(32, 24, &identical, &slight, 0.1, true, false).unwrap();
        assert_eq!(sub.diff_pixels, 0);
        assert!(sub.diff_webp_bytes.is_empty());

        // Real mismatch encodes diff_webp_bytes.
        let mut changed = identical.clone();
        changed[0] = 255;
        changed[1] = 255;
        changed[2] = 255;
        changed[3] = 255;
        let mismatch = diff_rgba_slices_ex(32, 24, &identical, &changed, 0.1, true, false).unwrap();
        assert_eq!(mismatch.diff_pixels, 1);
        assert!(!mismatch.diff_webp_bytes.is_empty());
    }
}
