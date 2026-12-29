use std::io::Cursor;

use image::{ImageEncoder, ImageFormat, Rgba, RgbaImage};
use playright_engine::{CapturedFrame, InteractiveElementRaw};
use thiserror::Error;

mod diff;
pub use diff::{diff_rgba_slices, diff_rgba_slices_ex, encode_rgba_slice_lossless_webp};

#[derive(Debug, Error)]
pub enum VisionError {
    #[error("failed to decode image frame: {0}")]
    Decode(#[from] image::ImageError),
    #[error("dimension mismatch: expected {expected_w}x{expected_h}, got {actual_w}x{actual_h}")]
    DimensionMismatch {
        expected_w: u32,
        expected_h: u32,
        actual_w: u32,
        actual_h: u32,
    },
    #[error("invalid RGBA frame buffer dimensions {width}x{height} ({len} bytes)")]
    InvalidRawBuffer {
        width: u32,
        height: u32,
        len: usize,
    },
    #[error("image dimensions {width}x{height} exceed WebP limit (16383x16383)")]
    DimensionsExceedWebpLimit { width: u32, height: u32 },
    #[error("invalid CSS color: {0}")]
    InvalidColor(String),
}

#[derive(Debug, Clone)]
pub struct AnnotatedFrame {
    pub webp_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct EncodedScreenshot {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotEncoding {
    Png,
    Jpeg { quality: u8 },
    Webp,
}

/// Default Playwright screenshot mask overlay color (`#FF00FF`).
pub const DEFAULT_MASK_COLOR: Rgba<u8> = Rgba([255, 0, 255, 255]);

#[derive(Debug, Clone)]
pub struct VisualDiffReport {
    pub total_pixels: u64,
    pub diff_pixels: u64,
    pub diff_ratio: f64,
    pub diff_webp_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn intersects(&self, other: &Rect) -> bool {
        let sx0 = self.x as i64;
        let sy0 = self.y as i64;
        let sx1 = sx0 + self.w as i64;
        let sy1 = sy0 + self.h as i64;
        let ox0 = other.x as i64;
        let oy0 = other.y as i64;
        let ox1 = ox0 + other.w as i64;
        let oy1 = oy0 + other.h as i64;
        sx0 < ox1 && sx1 > ox0 && sy0 < oy1 && sy1 > oy0
    }
}

/// 5x7 crisp bitmap font for digits 0-9 (5 columns wide, 7 rows tall).
const DIGITS_5X7: [[u8; 7]; 10] = [
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110], // 0
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // 1
    [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111], // 2
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110], // 3
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010], // 4
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110], // 5
    [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110], // 6
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000], // 7
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110], // 8
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110], // 9
];

fn role_color(role: &str) -> Rgba<u8> {
    match role {
        "textbox" | "searchbox" | "spinbutton" | "input" | "textarea" => Rgba([5, 150, 105, 255]), // Emerald #059669
        "link" | "a" => Rgba([217, 119, 6, 255]), // Amber #D97706
        "checkbox" | "radio" | "combobox" | "switch" | "select" | "option" => {
            Rgba([124, 58, 237, 255]) // Violet #7C3AED
        }
        _ => Rgba([37, 99, 235, 255]), // Cobalt #2563EB (buttons/actions)
    }
}

pub fn annotate_and_encode_webp(
    png_bytes: &[u8],
    elements: &[InteractiveElementRaw],
    draw_som: bool,
) -> Result<AnnotatedFrame, VisionError> {
    let img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)?.to_rgba8();
    let (width, height) = img.dimensions();
    annotate_rgba_and_encode_webp(img, width, height, elements, draw_som)
}

/// Decodes any supported encoded image (PNG, WebP, JPEG, ...) into `(width, height, rgba_bytes)`.
pub fn decode_image_to_rgba(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), VisionError> {
    let img = image::load_from_memory(bytes)?.into_rgba8();
    let (width, height) = img.dimensions();
    Ok((width, height, img.into_raw()))
}

/// Encodes a tightly-packed `RGBA8` byte slice (`width * height * 4` bytes) as PNG.
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, VisionError> {
    if width == 0 || height == 0 {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: rgba.len(),
        });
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
    let mut buf = Cursor::new(Vec::new());
    image::codecs::png::PngEncoder::new(&mut buf).write_image(
        rgba,
        width,
        height,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(buf.into_inner())
}

/// Zero-decode entrypoint for raw `RGBA8` shared-memory frames and PNG captures alike,
/// scaling CSS element boxes automatically onto Retina pixel dimensions.
pub fn annotate_and_encode_webp_frame(
    frame: &CapturedFrame,
    elements: &[InteractiveElementRaw],
    draw_som: bool,
) -> Result<AnnotatedFrame, VisionError> {
    // Fast-path: raw RGBA8 with no SoM overlays encodes directly from the borrowed slice
    // without cloning the 4–8 MB pixel buffer.
    if !draw_som {
        if let CapturedFrame::Rgba8 {
            pixels,
            width,
            height,
            ..
        } = frame
        {
            let webp_bytes = encode_rgba_slice_lossless_webp(pixels, *width, *height)?;
            return Ok(AnnotatedFrame {
                webp_bytes,
                width: *width,
                height: *height,
            });
        }
    }
    let (img, css_w, css_h) = decode_captured_frame(frame)?;
    annotate_rgba_and_encode_webp(img, css_w, css_h, elements, draw_som)
}

/// Owned variant of [`annotate_and_encode_webp_frame`] that moves `CapturedFrame::Rgba8`
/// pixels directly without cloning even when `draw_som == true`.
pub fn annotate_and_encode_webp_frame_owned(
    frame: CapturedFrame,
    elements: &[InteractiveElementRaw],
    draw_som: bool,
) -> Result<AnnotatedFrame, VisionError> {
    let (img, css_w, css_h) = decode_captured_frame_owned(frame)?;
    annotate_rgba_and_encode_webp(img, css_w, css_h, elements, draw_som)
}

/// Annotates (when `draw_som` is true) and encodes a `CapturedFrame` as PNG.
/// Uses a zero-decode pass-through when `draw_som == false` and `frame` is already a valid PNG,
/// and encodes directly from borrowed `Rgba8` bytes without cloning when `draw_som == false`.
pub fn annotate_and_encode_png_frame(
    frame: &CapturedFrame,
    elements: &[InteractiveElementRaw],
    draw_som: bool,
) -> Result<EncodedScreenshot, VisionError> {
    if !draw_som {
        match frame {
            CapturedFrame::Png {
                bytes,
                width,
                height,
                ..
            } if *width > 0 && *height > 0 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") => {
                return Ok(EncodedScreenshot {
                    bytes: bytes.clone(),
                    width: *width,
                    height: *height,
                });
            }
            CapturedFrame::Rgba8 {
                pixels,
                width,
                height,
                ..
            } => {
                let bytes = encode_rgba_to_png(*width, *height, pixels)?;
                return Ok(EncodedScreenshot {
                    bytes,
                    width: *width,
                    height: *height,
                });
            }
            _ => {}
        }
    }
    let (mut img, css_w, css_h) = decode_captured_frame(frame)?;
    if draw_som {
        draw_som_overlays(&mut img, css_w, css_h, elements);
    }
    let (width, height) = img.dimensions();
    let bytes = encode_rgba_to_png(width, height, img.as_raw())?;
    Ok(EncodedScreenshot {
        bytes,
        width,
        height,
    })
}

fn validate_rgba_slice(pixels: &[u8], width: u32, height: u32) -> Result<(), VisionError> {
    if width == 0 || height == 0 {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: pixels.len(),
        });
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4));
    if expected != Some(pixels.len()) {
        return Err(VisionError::InvalidRawBuffer {
            width,
            height,
            len: pixels.len(),
        });
    }
    Ok(())
}

/// Zero-copy entrypoint for borrowed `RGBA8` slices (e.g. locked POSIX SHM slots).
/// Encodes directly from `pixels` with zero copies when `draw_som == false`, and performs a
/// single copy into a mutable `RgbaImage` when `draw_som == true`.
pub fn annotate_and_encode_webp_rgba_slice(
    pixels: &[u8],
    width: u32,
    height: u32,
    css_w: u32,
    css_h: u32,
    elements: &[InteractiveElementRaw],
    draw_som: bool,
) -> Result<AnnotatedFrame, VisionError> {
    validate_rgba_slice(pixels, width, height)?;
    if !draw_som {
        let webp_bytes = encode_rgba_slice_lossless_webp(pixels, width, height)?;
        return Ok(AnnotatedFrame {
            webp_bytes,
            width,
            height,
        });
    }
    let img = rgba_image(pixels.to_vec(), width, height)?;
    annotate_rgba_and_encode_webp(img, css_w, css_h, elements, true)
}

/// Zero-copy dual WebP entrypoint for borrowed `RGBA8` slices (e.g. locked POSIX SHM slots).
/// Encodes the raw WebP directly from `pixels` in parallel with a single-copy SoM-annotated
/// encode, saving a full 8-16 MB Retina pixel buffer allocation and copy.
pub fn annotate_and_encode_dual_webp_rgba_slice(
    pixels: &[u8],
    width: u32,
    height: u32,
    css_w: u32,
    css_h: u32,
    elements: &[InteractiveElementRaw],
) -> Result<(AnnotatedFrame, AnnotatedFrame), VisionError> {
    validate_rgba_slice(pixels, width, height)?;
    let (raw, annotated) = std::thread::scope(|scope| {
        let raw = scope.spawn(|| encode_rgba_slice_lossless_webp(pixels, width, height));
        let annotated = rgba_image(pixels.to_vec(), width, height)
            .and_then(|marked| annotate_rgba_and_encode_webp(marked, css_w, css_h, elements, true));
        (
            raw.join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            annotated,
        )
    });
    let raw = AnnotatedFrame {
        webp_bytes: raw?,
        width,
        height,
    };
    Ok((raw, annotated?))
}

/// Zero-copy PNG entrypoint for borrowed `RGBA8` slices (e.g. locked POSIX SHM slots).
/// Encodes directly from `pixels` with zero copies when `draw_som == false`.
pub fn annotate_and_encode_png_rgba_slice(
    pixels: &[u8],
    width: u32,
    height: u32,
    css_w: u32,
    css_h: u32,
    elements: &[InteractiveElementRaw],
    draw_som: bool,
) -> Result<EncodedScreenshot, VisionError> {
    validate_rgba_slice(pixels, width, height)?;
    if !draw_som {
        let bytes = encode_rgba_to_png(width, height, pixels)?;
        return Ok(EncodedScreenshot {
            bytes,
            width,
            height,
        });
    }
    let mut img = rgba_image(pixels.to_vec(), width, height)?;
    draw_som_overlays(&mut img, css_w, css_h, elements);
    let bytes = encode_rgba_to_png(width, height, img.as_raw())?;
    Ok(EncodedScreenshot {
        bytes,
        width,
        height,
    })
}

/// Decodes the capture once and encodes it twice: untouched pixels, and with Set-of-Mark
/// overlays. Returns `(raw, annotated)` without a second decode or browser capture. The two
/// lossless encodes are most of a snap's time: they run side by side.
pub fn annotate_and_encode_dual_webp_frame(
    frame: CapturedFrame,
    elements: &[InteractiveElementRaw],
) -> Result<(AnnotatedFrame, AnnotatedFrame), VisionError> {
    let (img, css_w, css_h) = decode_captured_frame_owned(frame)?;
    let (width, height) = img.dimensions();
    let marked = img.clone();
    let (raw, annotated) = std::thread::scope(|scope| {
        let raw = scope.spawn(|| encode_lossless_webp(&img));
        let annotated = annotate_rgba_and_encode_webp(marked, css_w, css_h, elements, true);
        (raw.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)), annotated)
    });
    let raw = AnnotatedFrame {
        webp_bytes: raw?,
        width,
        height,
    };
    Ok((raw, annotated?))
}

fn rgba_image(pixels: Vec<u8>, width: u32, height: u32) -> Result<RgbaImage, VisionError> {
    let len = pixels.len();
    if width == 0 || height == 0 {
        return Err(VisionError::InvalidRawBuffer { width, height, len });
    }
    RgbaImage::from_raw(width, height, pixels).ok_or(VisionError::InvalidRawBuffer { width, height, len })
}

fn decode_captured_frame_owned(frame: CapturedFrame) -> Result<(RgbaImage, u32, u32), VisionError> {
    match frame {
        CapturedFrame::Rgba8 {
            pixels,
            width,
            height,
            css_width,
            css_height,
        } => Ok((rgba_image(pixels, width, height)?, css_width, css_height)),
        png @ CapturedFrame::Png { .. } => decode_captured_frame(&png),
    }
}

fn decode_captured_frame(frame: &CapturedFrame) -> Result<(RgbaImage, u32, u32), VisionError> {
    match frame {
        CapturedFrame::Png {
            bytes,
            css_width,
            css_height,
            ..
        } => {
            let img = image::load_from_memory_with_format(bytes, ImageFormat::Png)?.to_rgba8();
            if img.width() == 0 || img.height() == 0 {
                return Err(VisionError::InvalidRawBuffer {
                    width: img.width(),
                    height: img.height(),
                    len: bytes.len(),
                });
            }
            Ok((img, *css_width, *css_height))
        }
        CapturedFrame::Rgba8 {
            pixels,
            width,
            height,
            css_width,
            css_height,
        } => {
            let len = pixels.len();
            if *width == 0 || *height == 0 {
                return Err(VisionError::InvalidRawBuffer {
                    width: *width,
                    height: *height,
                    len,
                });
            }
            let img = RgbaImage::from_raw(*width, *height, pixels.clone()).ok_or(
                VisionError::InvalidRawBuffer {
                    width: *width,
                    height: *height,
                    len,
                },
            )?;
            Ok((img, *css_width, *css_height))
        }
    }
}

fn draw_som_overlays(
    img: &mut RgbaImage,
    css_width: u32,
    css_height: u32,
    elements: &[InteractiveElementRaw],
) {
    let (width, height) = img.dimensions();
    let scale_x = width as f64 / css_width.max(1) as f64;
    let scale_y = height as f64 / css_height.max(1) as f64;

    let mut placed_badges: Vec<Rect> = Vec::with_capacity(elements.len());
    let badge_scale = ((2.0 * scale_x).round() as i32).max(2);
    let digit_w = 5 * badge_scale;
    let digit_h = 7 * badge_scale;
    let gap = (2.0 * scale_x).round().max(2.0) as i32;
    let pad_x = (4.0 * scale_x).round().max(3.0) as i32;
    let pad_y = (2.0 * scale_y).round().max(2.0) as i32;

    let elem_rects: Vec<Rect> = elements
        .iter()
        .map(|e| Rect {
            x: ((e.x * scale_x).round() as i64).clamp(-(width as i64), width as i64 * 2) as i32,
            y: ((e.y * scale_y).round() as i64).clamp(-(height as i64), height as i64 * 2) as i32,
            w: ((e.width * scale_x).round() as i64).clamp(2, width as i64 * 2) as i32,
            h: ((e.height * scale_y).round() as i64).clamp(2, height as i64 * 2) as i32,
        })
        .collect();

    for (idx, elem) in elements.iter().enumerate() {
        let ref_num = idx + 1;
        let color = role_color(&elem.role);

        let ex64 = (elem.x * scale_x).round() as i64;
        let ey64 = (elem.y * scale_y).round() as i64;
        let ew64 = ((elem.width * scale_x).round() as i64).max(2);
        let eh64 = ((elem.height * scale_y).round() as i64).max(2);

        draw_rect_outline(img, ex64, ey64, ew64, eh64, blend_alpha(color, 180));

        let ex = ex64.clamp(-(width as i64), width as i64 * 2) as i32;
        let ey = ey64.clamp(-(height as i64), height as i64 * 2) as i32;
        let ew = ew64.clamp(2, width as i64 * 2) as i32;
        let eh = eh64.clamp(2, height as i64 * 2) as i32;

        // Format ref number into a tiny stack buffer (no heap String per badge).
        let mut label_buf = [0u8; 20];
        let label = format_usize_ascii(ref_num, &mut label_buf);
        let text_w = (label.len() as i32) * digit_w + ((label.len() as i32 - 1).max(0)) * gap;
        let badge_w = text_w + pad_x * 2 + 2; // +2 for 1px outline
        let badge_h = digit_h + pad_y * 2 + 2;

        let badge_rect = choose_badge_rect(
            ex,
            ey,
            ew,
            eh,
            badge_w,
            badge_h,
            width as i32,
            height as i32,
            &placed_badges,
            &elem_rects,
            idx,
        );
        draw_pill_badge(img, badge_rect, label, color, badge_scale, pad_x, pad_y, gap);
        placed_badges.push(badge_rect);
    }
}

#[inline]
fn format_usize_ascii(mut n: usize, buf: &mut [u8; 20]) -> &[u8] {
    if n == 0 {
        buf[19] = b'0';
        return &buf[19..];
    }
    let mut i = 20;
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    &buf[i..]
}

fn annotate_rgba_and_encode_webp(
    mut img: RgbaImage,
    css_width: u32,
    css_height: u32,
    elements: &[InteractiveElementRaw],
    draw_som: bool,
) -> Result<AnnotatedFrame, VisionError> {
    if draw_som {
        draw_som_overlays(&mut img, css_width, css_height, elements);
    }
    let (width, height) = img.dimensions();
    let webp_bytes = encode_lossless_webp(&img)?;
    Ok(AnnotatedFrame {
        webp_bytes,
        width,
        height,
    })
}

pub(crate) const WEBP_MAX_DIM: u32 = 16_383;

fn encode_lossless_webp(img: &RgbaImage) -> Result<Vec<u8>, VisionError> {
    encode_rgba_slice_lossless_webp(img.as_raw(), img.width(), img.height())
}

/// Picks where the numbered badge of element `self_idx` goes.
///
/// Exterior positions are exhausted first so a badge never sits on the control's own label;
/// among them, spots that also stay clear of neighbouring controls win. Interior corners are a
/// last resort (top-right before top-left, since text starts on the left).
#[allow(clippy::too_many_arguments)]
fn choose_badge_rect(
    ex: i32,
    ey: i32,
    ew: i32,
    eh: i32,
    bw: i32,
    bh: i32,
    canvas_w: i32,
    canvas_h: i32,
    placed: &[Rect],
    elem_rects: &[Rect],
    self_idx: usize,
) -> Rect {
    let clamp = |x: i32, y: i32| -> Rect {
        Rect {
            x: x.clamp(0, (canvas_w - bw).max(0)),
            y: y.clamp(0, (canvas_h - bh).max(0)),
            w: bw,
            h: bh,
        }
    };
    let own = Rect { x: ex, y: ey, w: ew, h: eh };
    let mid_y = ey + (eh - bh) / 2;

    let mut outside = [Rect { x: 0, y: 0, w: 0, h: 0 }; 6];
    let mut outside_len = 0usize;
    let mut push_outside = |r: Rect| {
        if !r.intersects(&own) {
            outside[outside_len] = r;
            outside_len += 1;
        }
    };
    push_outside(clamp(ex - 2, ey - bh)); // top-left outside
    push_outside(clamp(ex + ew - bw, ey - bh)); // top-right outside
    if ex >= bw + 2 {
        push_outside(clamp(ex - bw - 2, mid_y)); // left gutter
    }
    push_outside(clamp(ex - 2, ey + eh)); // bottom-left outside
    push_outside(clamp(ex + ew - bw, ey + eh)); // bottom-right outside
    push_outside(clamp(ex + ew + 2, mid_y)); // right outside
    let outside = &outside[..outside_len];

    let free_of_badges = |c: &Rect| !placed.iter().any(|p| p.intersects(c));
    // Neighbouring controls, ignoring containers that wrap this element (a card around a button
    // would otherwise veto every exterior position).
    let covers_neighbour = |c: &Rect| {
        elem_rects.iter().enumerate().any(|(i, r)| {
            if i == self_idx {
                return false;
            }
            let wraps_own = r.x <= own.x
                && r.y <= own.y
                && r.x + r.w >= own.x + own.w
                && r.y + r.h >= own.y + own.h;
            !wraps_own && r.intersects(c)
        })
    };

    if let Some(c) = outside
        .iter()
        .find(|c| free_of_badges(c) && !covers_neighbour(c))
    {
        return *c;
    }
    if let Some(c) = outside.iter().find(|c| free_of_badges(c)) {
        return *c;
    }

    let mut inside = [Rect { x: 0, y: 0, w: 0, h: 0 }; 2];
    let mut inside_len = 0usize;
    if ew >= bw * 3 {
        inside[inside_len] = clamp(ex + ew - bw - 2, ey + 2); // top-right inside, clear of left-aligned text
        inside_len += 1;
    }
    inside[inside_len] = clamp(ex + 2, ey + 2); // top-left inside — last resort
    inside_len += 1;
    let inside = &inside[..inside_len];
    if let Some(c) = inside.iter().find(|c| free_of_badges(c)) {
        return *c;
    }

    // Nudge downward slightly if densely stacked
    for step in 1..=6 {
        let nudged = clamp(ex + 2, ey + 2 + step * (bh + 2));
        if free_of_badges(&nudged) {
            return nudged;
        }
    }

    outside.first().copied().unwrap_or(inside[inside.len() - 1])
}

fn blend_alpha(c: Rgba<u8>, alpha: u8) -> Rgba<u8> {
    Rgba([c.0[0], c.0[1], c.0[2], alpha])
}

fn put_blended_pixel(img: &mut RgbaImage, x: i32, y: i32, src: Rgba<u8>) {
    if x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u32, y as u32);
    if ux >= img.width() || uy >= img.height() {
        return;
    }
    let a = src.0[3] as u32;
    if a == 255 {
        img.put_pixel(ux, uy, src);
        return;
    }
    if a == 0 {
        return;
    }
    let dst = img.get_pixel(ux, uy);
    let inv = 255 - a;
    let r = ((src.0[0] as u32 * a + dst.0[0] as u32 * inv) / 255) as u8;
    let g = ((src.0[1] as u32 * a + dst.0[1] as u32 * inv) / 255) as u8;
    let b = ((src.0[2] as u32 * a + dst.0[2] as u32 * inv) / 255) as u8;
    img.put_pixel(ux, uy, Rgba([r, g, b, 255]));
}

fn draw_rect_outline(img: &mut RgbaImage, x: i64, y: i64, w: i64, h: i64, color: Rgba<u8>) {
    if w <= 0 || h <= 0 {
        return;
    }
    let img_w = img.width() as i64;
    let img_h = img.height() as i64;
    let x0 = x;
    let y0 = y;
    let x1 = x.saturating_add(w);
    let y1 = y.saturating_add(h);

    let vis_x0 = x0.max(0).min(img_w);
    let vis_x1 = x1.max(0).min(img_w);
    let vis_y0 = y0.max(0).min(img_h);
    let vis_y1 = y1.max(0).min(img_h);

    if y0 >= 0 && y0 < img_h {
        for px in vis_x0..vis_x1 {
            put_blended_pixel(img, px as i32, y0 as i32, color);
        }
    }
    let bottom_y = y1 - 1;
    if h > 1 && bottom_y >= 0 && bottom_y < img_h {
        for px in vis_x0..vis_x1 {
            put_blended_pixel(img, px as i32, bottom_y as i32, color);
        }
    }
    if x0 >= 0 && x0 < img_w {
        for py in vis_y0..vis_y1 {
            put_blended_pixel(img, x0 as i32, py as i32, color);
        }
    }
    let right_x = x1 - 1;
    if w > 1 && right_x >= 0 && right_x < img_w {
        for py in vis_y0..vis_y1 {
            put_blended_pixel(img, right_x as i32, py as i32, color);
        }
    }
}

#[inline]
fn fill_opaque_span(raw: &mut [u8], width: usize, x0: usize, x1: usize, y: usize, color: [u8; 4]) {
    if x0 >= x1 {
        return;
    }
    let start = (y * width + x0) * 4;
    let end = (y * width + x1) * 4;
    for px in raw[start..end].as_chunks_mut::<4>().0 {
        *px = color;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_badge(
    img: &mut RgbaImage,
    rect: Rect,
    label: &[u8],
    bg: Rgba<u8>,
    scale: i32,
    pad_x: i32,
    pad_y: i32,
    gap: i32,
) {
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let white = [255u8, 255, 255, 255];
    let bg_px = bg.0;
    let img_w = img.width() as i32;
    let img_h = img.height() as i32;
    let stride = img.width() as usize;
    let raw = img.as_mut();

    // Outer 1px white outline (skip corners for rounded pill feel), opaque span fast-path.
    for dy in 0..rect.h {
        let py = rect.y + dy;
        if py < 0 || py >= img_h {
            continue;
        }
        let uy = py as usize;
        let is_tb = dy == 0 || dy == rect.h - 1;
        let row_x0 = (rect.x + i32::from(is_tb)).max(0).min(img_w);
        let row_x1 = (rect.x + rect.w - i32::from(is_tb)).max(0).min(img_w);
        if is_tb {
            fill_opaque_span(raw, stride, row_x0 as usize, row_x1 as usize, uy, white);
        } else {
            // Left white border pixel
            if rect.x >= 0 && rect.x < img_w {
                let off = (uy * stride + rect.x as usize) * 4;
                raw[off..off + 4].copy_from_slice(&white);
            }
            // Interior bg fill
            let in_x0 = (rect.x + 1).max(0).min(img_w);
            let in_x1 = (rect.x + rect.w - 1).max(0).min(img_w);
            fill_opaque_span(raw, stride, in_x0 as usize, in_x1 as usize, uy, bg_px);
            // Right white border pixel
            let rx = rect.x + rect.w - 1;
            if rect.w > 1 && rx >= 0 && rx < img_w {
                let off = (uy * stride + rx as usize) * 4;
                raw[off..off + 4].copy_from_slice(&white);
            }
        }
    }

    let mut cursor_x = rect.x + 1 + pad_x;
    let cursor_y = rect.y + 1 + pad_y;
    for &ch in label {
        if let Some(digit_idx) = ch.checked_sub(b'0').filter(|&d| d < 10) {
            let glyph = DIGITS_5X7[digit_idx as usize];
            for (row_idx, &row_bits) in glyph.iter().enumerate() {
                let gy = cursor_y + (row_idx as i32) * scale;
                for col_idx in 0..5 {
                    if (row_bits >> (4 - col_idx)) & 1 == 1 {
                        let gx0 = (cursor_x + col_idx * scale).max(0).min(img_w);
                        let gx1 = (cursor_x + (col_idx + 1) * scale).max(0).min(img_w);
                        if gx0 < gx1 {
                            for sy in 0..scale {
                                let py = gy + sy;
                                if py >= 0 && py < img_h {
                                    fill_opaque_span(
                                        raw,
                                        stride,
                                        gx0 as usize,
                                        gx1 as usize,
                                        py as usize,
                                        white,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            cursor_x += 5 * scale + gap;
        }
    }
}

pub fn diff_webp_images(
    expected_webp: &[u8],
    actual_webp: &[u8],
    threshold: f64,
) -> Result<VisualDiffReport, VisionError> {
    diff_webp_images_with_aa(expected_webp, actual_webp, threshold, true)
}

#[derive(Debug, Clone, Copy)]
pub struct CropRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A PNG (a Playwright baseline) as lossless WebP, the format visual diffs compare.
pub fn png_to_webp(png_bytes: &[u8]) -> Result<Vec<u8>, VisionError> {
    let img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)?.to_rgba8();
    encode_lossless_webp(&img)
}

/// Playwright's `enclosingIntRect` (server/helper): floor the start, ceil the end, each with a
/// 1e-3 tolerance so that a float-noise edge does not add a pixel row or column.
pub fn enclosing_int_rect(r: CropRect) -> CropRect {
    let x = (r.x + 1e-3).floor();
    let y = (r.y + 1e-3).floor();
    let x2 = (r.x + r.width - 1e-3).ceil();
    let y2 = (r.y + r.height - 1e-3).ceil();
    CropRect { x, y, width: x2 - x, height: y2 - y }
}

/// Decodes raw PNG screenshot, optionally applies mask rects (#FF00FF), crops to element rect,
/// and encodes lossless WebP.
pub fn prepare_screenshot_webp(
    png_bytes: &[u8],
    crop: Option<CropRect>,
    masks: &[CropRect],
) -> Result<AnnotatedFrame, VisionError> {
    let img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)?.to_rgba8();
    prepare_rgba_screenshot_webp(img, 1.0, 1.0, crop, masks)
}

/// Zero-decode crop/mask/WebP encode from `CapturedFrame` using CSS-pixel rects.
pub fn prepare_screenshot_webp_frame(
    frame: &CapturedFrame,
    crop: Option<CropRect>,
    masks: &[CropRect],
) -> Result<AnnotatedFrame, VisionError> {
    if crop.is_none() && masks.is_empty() {
        if let CapturedFrame::Rgba8 {
            pixels,
            width,
            height,
            ..
        } = frame
        {
            let webp_bytes = encode_rgba_slice_lossless_webp(pixels, *width, *height)?;
            return Ok(AnnotatedFrame {
                webp_bytes,
                width: *width,
                height: *height,
            });
        }
    }
    let (img, css_w, css_h) = decode_captured_frame(frame)?;
    let scale_x = img.width() as f64 / css_w.max(1) as f64;
    let scale_y = img.height() as f64 / css_h.max(1) as f64;
    prepare_rgba_screenshot_webp(img, scale_x, scale_y, crop, masks)
}

fn apply_mask_rects(
    img: &mut RgbaImage,
    scale_x: f64,
    scale_y: f64,
    masks: &[CropRect],
    mask_color: Rgba<u8>,
) {
    if masks.is_empty() || mask_color[3] == 0 {
        return;
    }
    let img_w = img.width();
    let img_h = img.height();
    let stride = img_w as usize;
    let opaque = mask_color[3] == 255;
    let sa = mask_color[3] as u32;
    let inv_sa = 255 - sa;
    let raw = img.as_mut();

    for m in masks {
        let x0 = ((m.x * scale_x).floor() as i32).max(0) as u32;
        let y0 = ((m.y * scale_y).floor() as i32).max(0) as u32;
        let x1 = (((m.x + m.width) * scale_x).ceil() as i32).max(0) as u32;
        let y1 = (((m.y + m.height) * scale_y).ceil() as i32).max(0) as u32;
        let cx0 = x0.min(img_w) as usize;
        let cx1 = x1.min(img_w) as usize;
        let cy0 = y0.min(img_h) as usize;
        let cy1 = y1.min(img_h) as usize;
        if cx0 >= cx1 || cy0 >= cy1 {
            continue;
        }
        for py in cy0..cy1 {
            if opaque {
                fill_opaque_span(raw, stride, cx0, cx1, py, mask_color.0);
            } else {
                let start = (py * stride + cx0) * 4;
                let end = (py * stride + cx1) * 4;
                for dst in raw[start..end].as_chunks_mut::<4>().0 {
                    dst[0] = ((mask_color[0] as u32 * sa + dst[0] as u32 * inv_sa + 127) / 255) as u8;
                    dst[1] = ((mask_color[1] as u32 * sa + dst[1] as u32 * inv_sa + 127) / 255) as u8;
                    dst[2] = ((mask_color[2] as u32 * sa + dst[2] as u32 * inv_sa + 127) / 255) as u8;
                    dst[3] = (sa + (dst[3] as u32 * inv_sa + 127) / 255).min(255) as u8;
                }
            }
        }
    }
}

fn crop_css_rect(img: &RgbaImage, scale_x: f64, scale_y: f64, crop: CropRect) -> RgbaImage {
    // Playwright's `enclosingIntRect`: the CSS-pixel rectangle snapped outwards to whole
    // pixels (with a 1e-3 tolerance), so a box at y = 10.5 with height 28 covers 29 rows.
    let r = enclosing_int_rect(crop);
    let x = ((r.x * scale_x).round() as i64).max(0) as u32;
    let y = ((r.y * scale_y).round() as i64).max(0) as u32;
    let w = ((r.width * scale_x).round() as u32)
        .max(1)
        .min(img.width().saturating_sub(x).max(1));
    let h = ((r.height * scale_y).round() as u32)
        .max(1)
        .min(img.height().saturating_sub(y).max(1));
    image::imageops::crop_imm(
        img,
        x.min(img.width().saturating_sub(1)),
        y.min(img.height().saturating_sub(1)),
        w,
        h,
    )
    .to_image()
}

fn rgba_slice_to_rgb_on_white(rgba: &[u8], width: u32, height: u32) -> image::RgbImage {
    let pixel_count = (width as usize) * (height as usize);
    let mut rgb_raw = vec![0u8; pixel_count * 3];
    for (src, dst) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgb_raw.as_chunks_mut::<3>().0.iter_mut())
    {
        if src[3] == 255 {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        } else {
            let a = src[3] as u32;
            let inv_a = 255 - a;
            dst[0] = ((src[0] as u32 * a + 255 * inv_a + 127) / 255) as u8;
            dst[1] = ((src[1] as u32 * a + 255 * inv_a + 127) / 255) as u8;
            dst[2] = ((src[2] as u32 * a + 255 * inv_a + 127) / 255) as u8;
        }
    }
    image::RgbImage::from_raw(width, height, rgb_raw).expect("exact RGB buffer length")
}

fn encode_rgba_slice_jpeg(
    rgba: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, VisionError> {
    let rgb = rgba_slice_to_rgb_on_white(rgba, width, height);
    let mut buf = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(1, 100));
    encoder.encode_image(&rgb)?;
    Ok(buf)
}

fn prepare_rgba_screenshot_webp(
    mut img: RgbaImage,
    scale_x: f64,
    scale_y: f64,
    crop: Option<CropRect>,
    masks: &[CropRect],
) -> Result<AnnotatedFrame, VisionError> {
    apply_mask_rects(&mut img, scale_x, scale_y, masks, DEFAULT_MASK_COLOR);

    let final_img = if let Some(c) = crop {
        crop_css_rect(&img, scale_x, scale_y, c)
    } else {
        img
    };

    let (width, height) = final_img.dimensions();
    let webp_bytes = encode_lossless_webp(&final_img)?;
    Ok(AnnotatedFrame {
        webp_bytes,
        width,
        height,
    })
}

/// Parses a CSS color string (`#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA`, `rgb(...)`, `rgba(...)`,
/// or common CSS named colors) into an `Rgba<u8>`.
pub fn parse_css_color(input: &str) -> Result<Rgba<u8>, VisionError> {
    let s = input.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.is_ascii() {
            return Err(VisionError::InvalidColor(input.to_string()));
        }
        let parse_hex = |part: &str| u8::from_str_radix(part, 16).ok();
        let rgba = match hex.len() {
            3 => {
                let r = parse_hex(&hex[0..1]).map(|v| v * 17);
                let g = parse_hex(&hex[1..2]).map(|v| v * 17);
                let b = parse_hex(&hex[2..3]).map(|v| v * 17);
                match (r, g, b) {
                    (Some(r), Some(g), Some(b)) => Some(Rgba([r, g, b, 255])),
                    _ => None,
                }
            }
            4 => {
                let r = parse_hex(&hex[0..1]).map(|v| v * 17);
                let g = parse_hex(&hex[1..2]).map(|v| v * 17);
                let b = parse_hex(&hex[2..3]).map(|v| v * 17);
                let a = parse_hex(&hex[3..4]).map(|v| v * 17);
                match (r, g, b, a) {
                    (Some(r), Some(g), Some(b), Some(a)) => Some(Rgba([r, g, b, a])),
                    _ => None,
                }
            }
            6 => match (parse_hex(&hex[0..2]), parse_hex(&hex[2..4]), parse_hex(&hex[4..6])) {
                (Some(r), Some(g), Some(b)) => Some(Rgba([r, g, b, 255])),
                _ => None,
            },
            8 => match (
                parse_hex(&hex[0..2]),
                parse_hex(&hex[2..4]),
                parse_hex(&hex[4..6]),
                parse_hex(&hex[6..8]),
            ) {
                (Some(r), Some(g), Some(b), Some(a)) => Some(Rgba([r, g, b, a])),
                _ => None,
            },
            _ => None,
        };
        return rgba.ok_or_else(|| VisionError::InvalidColor(input.to_string()));
    }

    let lower = s.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let normalized = inner.replace(['/', ','], " ");
        let parts: Vec<&str> = normalized.split_whitespace().collect();
        if parts.len() == 3 || parts.len() == 4 {
            let parse_channel = |tok: &str| -> Option<u8> {
                if let Some(pct) = tok.strip_suffix('%') {
                    let v = pct.parse::<f64>().ok()?;
                    if !v.is_finite() {
                        return None;
                    }
                    Some(((v / 100.0) * 255.0).round().clamp(0.0, 255.0) as u8)
                } else {
                    let v = tok.parse::<f64>().ok()?;
                    if !v.is_finite() {
                        return None;
                    }
                    Some(v.round().clamp(0.0, 255.0) as u8)
                }
            };
            let parse_alpha = |tok: &str| -> Option<u8> {
                if let Some(pct) = tok.strip_suffix('%') {
                    let v = pct.parse::<f64>().ok()?;
                    if !v.is_finite() {
                        return None;
                    }
                    Some(((v / 100.0) * 255.0).round().clamp(0.0, 255.0) as u8)
                } else {
                    let v = tok.parse::<f64>().ok()?;
                    if !v.is_finite() {
                        return None;
                    }
                    Some((v * 255.0).round().clamp(0.0, 255.0) as u8)
                }
            };
            if let (Some(r), Some(g), Some(b)) = (
                parse_channel(parts[0]),
                parse_channel(parts[1]),
                parse_channel(parts[2]),
            ) {
                let a = if parts.len() == 4 {
                    parse_alpha(parts[3]).ok_or_else(|| VisionError::InvalidColor(input.to_string()))?
                } else {
                    255
                };
                return Ok(Rgba([r, g, b, a]));
            }
        }
        return Err(VisionError::InvalidColor(input.to_string()));
    }

    match lower.as_str() {
        "black" => Ok(Rgba([0, 0, 0, 255])),
        "white" => Ok(Rgba([255, 255, 255, 255])),
        "red" => Ok(Rgba([255, 0, 0, 255])),
        "lime" => Ok(Rgba([0, 255, 0, 255])),
        "green" => Ok(Rgba([0, 128, 0, 255])),
        "blue" => Ok(Rgba([0, 0, 255, 255])),
        "yellow" => Ok(Rgba([255, 255, 0, 255])),
        "cyan" | "aqua" => Ok(Rgba([0, 255, 255, 255])),
        "magenta" | "fuchsia" => Ok(Rgba([255, 0, 255, 255])),
        "pink" => Ok(Rgba([255, 192, 203, 255])),
        "purple" => Ok(Rgba([128, 0, 128, 255])),
        "orange" => Ok(Rgba([255, 165, 0, 255])),
        "gray" | "grey" => Ok(Rgba([128, 128, 128, 255])),
        "silver" => Ok(Rgba([192, 192, 192, 255])),
        "maroon" => Ok(Rgba([128, 0, 0, 255])),
        "olive" => Ok(Rgba([128, 128, 0, 255])),
        "navy" => Ok(Rgba([0, 0, 128, 255])),
        "teal" => Ok(Rgba([0, 128, 128, 255])),
        "transparent" => Ok(Rgba([0, 0, 0, 0])),
        _ => Err(VisionError::InvalidColor(input.to_string())),
    }
}

/// Crops, masks, optionally scales to CSS pixel resolution, and encodes a `CapturedFrame`
/// as PNG, JPEG, or lossless WebP for `page.screenshot()`, `locator.screenshot()`, and
/// `expect.toHaveScreenshot()`.
pub fn prepare_screenshot_encoded_frame(
    frame: &CapturedFrame,
    crop: Option<CropRect>,
    masks: &[CropRect],
    mask_color: Rgba<u8>,
    css_scale: bool,
    encoding: ScreenshotEncoding,
) -> Result<EncodedScreenshot, VisionError> {
    let effective_masks = if mask_color[3] == 0 { &[] } else { masks };

    // Zero-decode / zero-copy fast-paths when no masks, no crop, and no CSS scaling apply.
    if effective_masks.is_empty() && crop.is_none() {
        match frame {
            CapturedFrame::Png {
                bytes,
                width,
                height,
                css_width,
                css_height,
            } if encoding == ScreenshotEncoding::Png
                && *width > 0
                && *height > 0
                && (!css_scale || (*width == (*css_width).max(1) && *height == (*css_height).max(1)))
                && bytes.starts_with(b"\x89PNG\r\n\x1a\n") =>
            {
                return Ok(EncodedScreenshot {
                    bytes: bytes.clone(),
                    width: *width,
                    height: *height,
                });
            }
            CapturedFrame::Rgba8 {
                pixels,
                width,
                height,
                css_width,
                css_height,
            } if !css_scale || (*width == (*css_width).max(1) && *height == (*css_height).max(1)) => {
                if *width == 0 || *height == 0 {
                    return Err(VisionError::InvalidRawBuffer {
                        width: *width,
                        height: *height,
                        len: pixels.len(),
                    });
                }
                let expected_len = (*width as usize)
                    .checked_mul(*height as usize)
                    .and_then(|px| px.checked_mul(4));
                if expected_len != Some(pixels.len()) {
                    return Err(VisionError::InvalidRawBuffer {
                        width: *width,
                        height: *height,
                        len: pixels.len(),
                    });
                }
                let bytes = match encoding {
                    ScreenshotEncoding::Png => encode_rgba_to_png(*width, *height, pixels)?,
                    ScreenshotEncoding::Jpeg { quality } => {
                        encode_rgba_slice_jpeg(pixels, *width, *height, quality)?
                    }
                    ScreenshotEncoding::Webp => {
                        encode_rgba_slice_lossless_webp(pixels, *width, *height)?
                    }
                };
                return Ok(EncodedScreenshot {
                    bytes,
                    width: *width,
                    height: *height,
                });
            }
            _ => {}
        }
    }

    let (mut img, css_w, css_h) = decode_captured_frame(frame)?;
    let scale_x = img.width() as f64 / css_w.max(1) as f64;
    let scale_y = img.height() as f64 / css_h.max(1) as f64;

    apply_mask_rects(&mut img, scale_x, scale_y, effective_masks, mask_color);

    let (mut final_img, target_css_w, target_css_h) = if let Some(c) = crop {
        let cropped = crop_css_rect(&img, scale_x, scale_y, c);
        let cw = (cropped.width() as f64 / scale_x).round().max(1.0) as u32;
        let ch = (cropped.height() as f64 / scale_y).round().max(1.0) as u32;
        (cropped, cw, ch)
    } else {
        (img, css_w.max(1), css_h.max(1))
    };

    if css_scale && (final_img.width() != target_css_w || final_img.height() != target_css_h) {
        final_img = image::imageops::resize(
            &final_img,
            target_css_w,
            target_css_h,
            image::imageops::FilterType::Triangle,
        );
    }

    let (width, height) = final_img.dimensions();
    let bytes = match encoding {
        ScreenshotEncoding::Png => encode_rgba_to_png(width, height, final_img.as_raw())?,
        ScreenshotEncoding::Jpeg { quality } => {
            encode_rgba_slice_jpeg(final_img.as_raw(), width, height, quality)?
        }
        ScreenshotEncoding::Webp => {
            encode_rgba_slice_lossless_webp(final_img.as_raw(), width, height)?
        }
    };

    Ok(EncodedScreenshot {
        bytes,
        width,
        height,
    })
}

/// Crops, masks, optionally scales to CSS pixel resolution, and encodes a `CapturedFrame`
/// as PNG or JPEG for `page.screenshot()` / `locator.screenshot()`.
pub fn prepare_screenshot_frame(
    frame: &CapturedFrame,
    crop: Option<CropRect>,
    masks: &[CropRect],
    mask_color: Rgba<u8>,
    css_scale: bool,
    encoding: ScreenshotEncoding,
) -> Result<EncodedScreenshot, VisionError> {
    prepare_screenshot_encoded_frame(frame, crop, masks, mask_color, css_scale, encoding)
}

/// Decodes a `CapturedFrame`, scales it to fit within `max_width x max_height` (preserving aspect
/// ratio when oversized, or keeping native CSS size), and encodes it as JPEG for video recording.
pub fn encode_video_frame_jpeg(
    frame: &CapturedFrame,
    max_width: u32,
    max_height: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32), VisionError> {
    let target_w = max_width.max(1);
    let target_h = max_height.max(1);

    // Zero-copy fast-path when an Rgba8 frame already fits within target_w x target_h.
    if let CapturedFrame::Rgba8 {
        pixels,
        width,
        height,
        ..
    } = frame
    {
        if *width == 0 || *height == 0 {
            return Err(VisionError::InvalidRawBuffer {
                width: *width,
                height: *height,
                len: pixels.len(),
            });
        }
        let expected_len = (*width as usize)
            .checked_mul(*height as usize)
            .and_then(|px| px.checked_mul(4));
        if expected_len != Some(pixels.len()) {
            return Err(VisionError::InvalidRawBuffer {
                width: *width,
                height: *height,
                len: pixels.len(),
            });
        }
        if *width <= target_w && *height <= target_h {
            let buf = encode_rgba_slice_jpeg(pixels, *width, *height, quality)?;
            return Ok((buf, *width, *height));
        }
    }

    let (mut img, _, _) = decode_captured_frame(frame)?;
    let (w, h) = img.dimensions();
    if w > target_w || h > target_h {
        let scale_w = target_w as f64 / w.max(1) as f64;
        let scale_h = target_h as f64 / h.max(1) as f64;
        let scale = scale_w.min(scale_h);
        let new_w = ((w as f64 * scale).round() as u32).max(1);
        let new_h = ((h as f64 * scale).round() as u32).max(1);
        img = image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Triangle);
    }
    let (width, height) = img.dimensions();
    let buf = encode_rgba_slice_jpeg(img.as_raw(), width, height, quality)?;
    Ok((buf, width, height))
}

/// Encodes a solid white JPEG frame of `width x height` as a last-resort fallback when a page
/// closes before any real frame could be captured.
pub fn encode_solid_jpeg(width: u32, height: u32, quality: u8) -> Result<Vec<u8>, VisionError> {
    let w = width.clamp(2, 4096);
    let h = height.clamp(2, 4096);
    let rgb = image::RgbImage::from_pixel(w, h, image::Rgb([255, 255, 255]));
    let mut buf = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(1, 100));
    encoder.encode_image(&rgb)?;
    Ok(buf)
}

/// Cross-engine visual diff that normalizes `actual` onto `expected` dimensions if needed.
pub fn diff_webp_images_normalized(
    expected_webp: &[u8],
    actual_webp: &[u8],
    threshold: f64,
) -> Result<VisualDiffReport, VisionError> {
    let expected = image::load_from_memory_with_format(expected_webp, ImageFormat::WebP)?.to_rgba8();
    let mut actual = image::load_from_memory_with_format(actual_webp, ImageFormat::WebP)?.to_rgba8();
    if expected.dimensions() != actual.dimensions() {
        actual = image::imageops::resize(
            &actual,
            expected.width(),
            expected.height(),
            image::imageops::FilterType::Triangle,
        );
    }
    diff::diff_rgba_images(&expected, &actual, threshold, true)
}

/// Perceptual YIQ color difference between two WebP frames with optional 3x3 anti-aliasing suppression.
pub fn diff_webp_images_with_aa(
    expected_webp: &[u8],
    actual_webp: &[u8],
    threshold: f64,
    ignore_antialiasing: bool,
) -> Result<VisualDiffReport, VisionError> {
    diff_webp_images_ex(expected_webp, actual_webp, threshold, ignore_antialiasing, true)
}

/// Extended variant of [`diff_webp_images_with_aa`] that can skip allocating/encoding
/// `diff_webp_bytes` when `diff_pixels == 0` (`encode_zero_diff == false`).
pub fn diff_webp_images_ex(
    expected_webp: &[u8],
    actual_webp: &[u8],
    threshold: f64,
    ignore_antialiasing: bool,
    encode_zero_diff: bool,
) -> Result<VisualDiffReport, VisionError> {
    let expected = image::load_from_memory_with_format(expected_webp, ImageFormat::WebP)?.to_rgba8();
    let actual = image::load_from_memory_with_format(actual_webp, ImageFormat::WebP)?.to_rgba8();
    if expected.dimensions() != actual.dimensions() {
        return Err(VisionError::DimensionMismatch {
            expected_w: expected.width(),
            expected_h: expected.height(),
            actual_w: actual.width(),
            actual_h: actual.height(),
        });
    }

    diff::diff_rgba_images_ex(
        &expected,
        &actual,
        threshold,
        ignore_antialiasing,
        encode_zero_diff,
    )
}

/// Perceptual YIQ color difference between any two encoded images (PNG or WebP).
pub fn diff_images_ex(
    expected_bytes: &[u8],
    actual_bytes: &[u8],
    threshold: f64,
    ignore_antialiasing: bool,
    encode_zero_diff: bool,
) -> Result<VisualDiffReport, VisionError> {
    let expected = image::load_from_memory(expected_bytes)?.to_rgba8();
    let actual = image::load_from_memory(actual_bytes)?.to_rgba8();
    if expected.dimensions() != actual.dimensions() {
        return Err(VisionError::DimensionMismatch {
            expected_w: expected.width(),
            expected_h: expected.height(),
            actual_w: actual.width(),
            actual_h: actual.height(),
        });
    }

    diff::diff_rgba_images_ex(
        &expected,
        &actual,
        threshold,
        ignore_antialiasing,
        encode_zero_diff,
    )
}

#[cfg(test)]
use diff::yiq_delta_sq;

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::png::PngEncoder;

    fn sample_png(w: u32, h: u32, bg: Rgba<u8>) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, bg);
        let mut bytes = Cursor::new(Vec::new());
        PngEncoder::new(&mut bytes)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn badge_prefers_exterior_and_never_covers_left_aligned_label() {
        let own = Rect { x: 100, y: 100, w: 120, h: 36 };
        let (bw, bh) = (30, 20);
        let place = |placed: &[Rect], rects: &[Rect], e: Rect, canvas: (i32, i32)| {
            choose_badge_rect(e.x, e.y, e.w, e.h, bw, bh, canvas.0, canvas.1, placed, rects, 0)
        };

        // Free canvas: flush above the top-left corner, outside the control.
        let first = place(&[], &[own], own, (800, 600));
        assert_eq!((first.x, first.y), (98, 80));
        assert!(!first.intersects(&own));

        // Every exterior spot taken in turn: still outside until none is left.
        let mut placed = Vec::new();
        for _ in 0..6 {
            let next = place(&placed, &[own], own, (800, 600));
            assert!(!next.intersects(&own), "exterior spots must be exhausted first: {next:?}");
            placed.push(next);
        }
        // Only then an interior corner — the right one, away from left-aligned text.
        let inside = place(&placed, &[own], own, (800, 600));
        assert!(inside.intersects(&own));
        assert!(inside.x >= own.x + own.w / 2, "{inside:?}");

        // A control in the canvas corner cannot use the clamped top positions.
        let corner = Rect { x: 0, y: 0, w: 120, h: 36 };
        let c = place(&[], &[corner], corner, (800, 600));
        assert!(!c.intersects(&corner), "{c:?}");

        // A neighbour sitting right above pushes the badge elsewhere; a wrapping card does not.
        let above = Rect { x: 90, y: 70, w: 140, h: 28 };
        let avoided = place(&[], &[own, above], own, (800, 600));
        assert!(!avoided.intersects(&above) && !avoided.intersects(&own), "{avoided:?}");
        let card = Rect { x: 50, y: 50, w: 400, h: 300 };
        let in_card = place(&[], &[own, card], own, (800, 600));
        assert_eq!((in_card.x, in_card.y), (98, 80));
    }

    #[test]
    fn dual_encode_keeps_raw_pixels_untouched() {
        let frame = CapturedFrame::Png {
            bytes: sample_png(200, 120, Rgba([15, 23, 42, 255])),
            width: 200,
            height: 120,
            css_width: 200,
            css_height: 120,
        };
        let elements = vec![InteractiveElementRaw {
            role: "button".into(),
            name: "Go".into(),
            value: None,
            placeholder: None,
            disabled: false,
            checked: None,
            x: 60.0,
            y: 50.0,
            width: 80.0,
            height: 30.0,
            fallback_css: "button".into(),
            backend_node_id: None,
        }];
        let (raw, som) = annotate_and_encode_dual_webp_frame(frame.clone(), &elements).unwrap();
        let raw_img = image::load_from_memory_with_format(&raw.webp_bytes, ImageFormat::WebP).unwrap().to_rgba8();
        let som_img = image::load_from_memory_with_format(&som.webp_bytes, ImageFormat::WebP).unwrap().to_rgba8();
        assert!(raw_img.pixels().all(|p| *p == Rgba([15, 23, 42, 255])));
        assert!(som_img.pixels().any(|p| *p != Rgba([15, 23, 42, 255])));
        assert_eq!((raw.width, raw.height), (som.width, som.height));
    }

    #[test]
    fn renders_som_badges_and_decodable_webp() {
        let png = sample_png(320, 200, Rgba([15, 23, 42, 255]));
        let elements = vec![
            InteractiveElementRaw {
                role: "button".into(),
                name: "Submit".into(),
                value: None,
                placeholder: None,
                disabled: false,
                checked: None,
                x: 20.0,
                y: 25.0,
                width: 90.0,
                height: 32.0,
                fallback_css: "button".into(),
                backend_node_id: Some(1),
            },
            InteractiveElementRaw {
                role: "textbox".into(),
                name: "Email".into(),
                value: Some("a@b.com".into()),
                placeholder: None,
                disabled: false,
                checked: None,
                x: 22.0,
                y: 26.0, // Stacked tightly near element 1 to verify overlap avoidance
                width: 90.0,
                height: 32.0,
                fallback_css: "input".into(),
                backend_node_id: Some(2),
            },
        ];

        let frame = annotate_and_encode_webp(&png, &elements, true).unwrap();
        assert_eq!(frame.width, 320);
        assert_eq!(frame.height, 200);
        let decoded = image::load_from_memory_with_format(&frame.webp_bytes, ImageFormat::WebP)
            .expect("must decode generated WebP");
        assert_eq!(decoded.width(), 320);
        assert_eq!(decoded.height(), 200);
    }

    #[test]
    fn perceptual_yiq_diff_detects_change() {
        let png_a = sample_png(64, 64, Rgba([20, 20, 20, 255]));
        let frame_a = annotate_and_encode_webp(&png_a, &[], false).unwrap();

        let mut img_b = RgbaImage::from_pixel(64, 64, Rgba([20, 20, 20, 255]));
        for y in 10..20 {
            for x in 10..20 {
                img_b.put_pixel(x, y, Rgba([255, 255, 255, 255]));
            }
        }
        let mut png_b = Cursor::new(Vec::new());
        PngEncoder::new(&mut png_b)
            .write_image(img_b.as_raw(), 64, 64, image::ExtendedColorType::Rgba8)
            .unwrap();
        let frame_b = annotate_and_encode_webp(&png_b.into_inner(), &[], false).unwrap();

        let diff = diff_webp_images(&frame_a.webp_bytes, &frame_b.webp_bytes, 0.1).unwrap();
        assert!(diff.diff_pixels >= 64);
    }

    #[test]
    fn masks_and_crops_screenshot_cleanly() {
        let mut img = RgbaImage::from_pixel(100, 100, Rgba([10, 20, 30, 255]));
        for y in 20..40 {
            for x in 20..40 {
                img.put_pixel(x, y, Rgba([200, 10, 10, 255]));
            }
        }
        let mut png = Cursor::new(Vec::new());
        PngEncoder::new(&mut png)
            .write_image(img.as_raw(), 100, 100, image::ExtendedColorType::Rgba8)
            .unwrap();
        let masked = prepare_screenshot_webp(
            &png.into_inner(),
            Some(CropRect {
                x: 10.0,
                y: 10.0,
                width: 40.0,
                height: 40.0,
            }),
            &[CropRect {
                x: 20.0,
                y: 20.0,
                width: 20.0,
                height: 20.0,
            }],
        )
        .unwrap();
        assert_eq!((masked.width, masked.height), (40, 40));
    }

    #[test]
    fn retina_rgba8_zero_decode_som_encodes_cleanly() {
        let pixels = vec![30u8; 640 * 400 * 4];
        let frame = CapturedFrame::Rgba8 {
            pixels,
            width: 640,
            height: 400,
            css_width: 320,
            css_height: 200,
        };
        let elems = vec![InteractiveElementRaw {
            role: "button".into(),
            name: "Retina".into(),
            value: None,
            placeholder: None,
            disabled: false,
            checked: None,
            x: 40.0,
            y: 30.0,
            width: 100.0,
            height: 36.0,
            fallback_css: "button".into(),
            backend_node_id: None,
        }];
        let out = annotate_and_encode_webp_frame(&frame, &elems, true).unwrap();
        assert_eq!((out.width, out.height), (640, 400));
        assert!(!out.webp_bytes.is_empty());
    }

    #[test]
    fn huge_1e9_rect_outline_and_alpha_yiq_are_safe() {
        let pixels = vec![20u8; 320 * 200 * 4];
        let frame = CapturedFrame::Rgba8 {
            pixels,
            width: 320,
            height: 200,
            css_width: 320,
            css_height: 200,
        };
        let huge = vec![InteractiveElementRaw {
            role: "button".into(),
            name: "Huge".into(),
            value: None,
            placeholder: None,
            disabled: false,
            checked: None,
            x: -50.0,
            y: -50.0,
            width: 1_000_000_000.0,
            height: 1_000_000_000.0,
            fallback_css: "div".into(),
            backend_node_id: None,
        }];
        let out = annotate_and_encode_webp_frame(&frame, &huge, true).unwrap();
        assert_eq!((out.width, out.height), (320, 200));

        let empty = CapturedFrame::Rgba8 {
            pixels: vec![],
            width: 0,
            height: 0,
            css_width: 0,
            css_height: 0,
        };
        assert!(decode_captured_frame(&empty).is_err());

        assert_eq!(yiq_delta_sq(&Rgba([255, 0, 0, 0]), &Rgba([0, 0, 255, 0])), 0.0);
        assert!(yiq_delta_sq(&Rgba([0, 0, 0, 0]), &Rgba([0, 0, 0, 255])) > 1000.0);
        assert!(matches!(
            encode_lossless_webp(&RgbaImage::new(16_384, 1)),
            Err(VisionError::DimensionsExceedWebpLimit { .. })
        ));
    }
}

#[cfg(test)]
mod enclosing_rect_tests {
    use super::*;

    #[test]
    fn snaps_outwards_like_playwright() {
        let r = enclosing_int_rect(CropRect { x: 4.25, y: 10.5, width: 28.0, height: 28.0 });
        assert_eq!((r.x, r.y, r.width, r.height), (4.0, 10.0, 29.0, 29.0));
        // Float noise on an integral box adds nothing.
        let r = enclosing_int_rect(CropRect { x: 3.0000001, y: 7.0, width: 27.9999999, height: 28.0 });
        assert_eq!((r.x, r.y, r.width, r.height), (3.0, 7.0, 28.0, 28.0));
    }

    #[test]
    fn parses_css_colors_for_screenshot_masks() {
        assert_eq!(parse_css_color("#f0f").unwrap(), Rgba([255, 0, 255, 255]));
        assert_eq!(parse_css_color("#0f08").unwrap(), Rgba([0, 255, 0, 136]));
        assert_eq!(parse_css_color("#123456").unwrap(), Rgba([0x12, 0x34, 0x56, 255]));
        assert_eq!(parse_css_color("#12345680").unwrap(), Rgba([0x12, 0x34, 0x56, 0x80]));
        assert_eq!(parse_css_color("rgb(10, 20, 30)").unwrap(), Rgba([10, 20, 30, 255]));
        assert_eq!(parse_css_color("rgba(10, 20, 30, 0.5)").unwrap(), Rgba([10, 20, 30, 128]));
        assert_eq!(parse_css_color("rgb(10 20 30 / 50%)").unwrap(), Rgba([10, 20, 30, 128]));
        assert_eq!(parse_css_color("red").unwrap(), Rgba([255, 0, 0, 255]));
        assert_eq!(parse_css_color("transparent").unwrap(), Rgba([0, 0, 0, 0]));
        assert!(parse_css_color("not-a-color").is_err());
        assert!(parse_css_color("#ééé").is_err());
    }

    #[test]
    fn prepares_png_jpeg_clip_mask_and_css_scale() {
        // 2x Retina frame: 200x100 device pixels for 100x50 CSS pixels.
        let mut img = RgbaImage::from_pixel(200, 100, Rgba([10, 20, 30, 255]));
        for y in 0..100 {
            for x in 0..200 {
                if (x + y) % 3 == 0 {
                    img.put_pixel(x, y, Rgba([200, 150, 100, 255]));
                }
            }
        }
        let frame = CapturedFrame::Rgba8 {
            pixels: img.into_raw(),
            width: 200,
            height: 100,
            css_width: 100,
            css_height: 50,
        };

        let png = prepare_screenshot_frame(
            &frame,
            Some(CropRect { x: 10.0, y: 10.0, width: 40.0, height: 20.0 }),
            &[CropRect { x: 10.0, y: 10.0, width: 20.0, height: 20.0 }],
            Rgba([0, 255, 0, 255]),
            false,
            ScreenshotEncoding::Png,
        )
        .unwrap();
        assert_eq!((png.width, png.height), (80, 40));
        assert!(png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory_with_format(&png.bytes, ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(*decoded.get_pixel(5, 5), Rgba([0, 255, 0, 255]));

        let css_png = prepare_screenshot_frame(
            &frame,
            None,
            &[],
            DEFAULT_MASK_COLOR,
            true,
            ScreenshotEncoding::Png,
        )
        .unwrap();
        assert_eq!((css_png.width, css_png.height), (100, 50));

        let jpeg_high = prepare_screenshot_frame(
            &frame,
            None,
            &[],
            DEFAULT_MASK_COLOR,
            false,
            ScreenshotEncoding::Jpeg { quality: 95 },
        )
        .unwrap();
        let jpeg_low = prepare_screenshot_frame(
            &frame,
            None,
            &[],
            DEFAULT_MASK_COLOR,
            false,
            ScreenshotEncoding::Jpeg { quality: 10 },
        )
        .unwrap();
        assert!(jpeg_high.bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
        assert!(jpeg_low.bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
        assert!(jpeg_low.bytes.len() < jpeg_high.bytes.len());
    }

    #[test]
    fn png_passthrough_and_cli_helpers_work() {
        let rgba = [10, 20, 30, 255].repeat(8 * 6);
        let png_bytes = encode_rgba_to_png(8, 6, &rgba).unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let (dw, dh, decoded_rgba) = decode_image_to_rgba(&png_bytes).unwrap();
        assert_eq!((dw, dh), (8, 6));
        assert_eq!(decoded_rgba, rgba);

        // Pass-through returns identical bytes without re-encoding.
        let frame = CapturedFrame::Png {
            bytes: png_bytes.clone(),
            width: 8,
            height: 6,
            css_width: 8,
            css_height: 6,
        };
        let passthrough = prepare_screenshot_frame(
            &frame,
            None,
            &[],
            DEFAULT_MASK_COLOR,
            false,
            ScreenshotEncoding::Png,
        )
        .unwrap();
        assert_eq!(passthrough.bytes, png_bytes);
        assert_eq!((passthrough.width, passthrough.height), (8, 6));

        let raw_png = annotate_and_encode_png_frame(&frame, &[], false).unwrap();
        assert_eq!(raw_png.bytes, png_bytes);
    }

    #[test]
    fn borrowed_rgba_slice_encoders_produce_valid_webp_dual_and_png() {
        let (w, h) = (16, 12);
        let rgba = [40, 80, 120, 255].repeat((w * h) as usize);
        let elements = vec![InteractiveElementRaw {
            role: "button".to_string(),
            name: "Save".to_string(),
            value: None,
            placeholder: None,
            disabled: false,
            checked: None,
            x: 2.0,
            y: 2.0,
            width: 8.0,
            height: 6.0,
            fallback_css: "#save".to_string(),
            backend_node_id: None,
        }];

        let raw_webp = annotate_and_encode_webp_rgba_slice(&rgba, w, h, w, h, &elements, false).unwrap();
        assert_eq!((raw_webp.width, raw_webp.height), (w, h));
        assert!(raw_webp.webp_bytes.starts_with(b"RIFF"));

        let som_webp = annotate_and_encode_webp_rgba_slice(&rgba, w, h, w, h, &elements, true).unwrap();
        assert_eq!((som_webp.width, som_webp.height), (w, h));
        assert_ne!(raw_webp.webp_bytes, som_webp.webp_bytes);

        let (dual_raw, dual_som) =
            annotate_and_encode_dual_webp_rgba_slice(&rgba, w, h, w, h, &elements).unwrap();
        assert_eq!(dual_raw.webp_bytes, raw_webp.webp_bytes);
        assert_eq!(dual_som.webp_bytes, som_webp.webp_bytes);

        let raw_png = annotate_and_encode_png_rgba_slice(&rgba, w, h, w, h, &elements, false).unwrap();
        assert!(raw_png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let som_png = annotate_and_encode_png_rgba_slice(&rgba, w, h, w, h, &elements, true).unwrap();
        assert!(som_png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_ne!(raw_png.bytes, som_png.bytes);

        // Invalid dimensions / slice length rejected.
        assert!(annotate_and_encode_webp_rgba_slice(&rgba[..4], w, h, w, h, &[], false).is_err());
        assert!(annotate_and_encode_dual_webp_rgba_slice(&rgba, 0, h, 0, h, &[]).is_err());
        assert!(annotate_and_encode_png_rgba_slice(&rgba[..4], w, h, w, h, &[], false).is_err());
    }

    #[test]
    fn prepare_screenshot_encoded_frame_preserves_alpha_png_crops_masks_and_scales() {
        // 2x Retina 40x20 RGBA8 frame representing 20x10 CSS pixels, fully transparent except a red box.
        let mut pixels = vec![0u8; 40 * 20 * 4];
        for y in 4..12 {
            for x in 4..12 {
                let off = (y * 40 + x) * 4;
                pixels[off..off + 4].copy_from_slice(&[220, 20, 60, 255]);
            }
        }
        let frame = CapturedFrame::Rgba8 {
            pixels,
            width: 40,
            height: 20,
            css_width: 20,
            css_height: 10,
        };

        // Cropped CSS-scaled alpha-preserving PNG with custom green mask.
        let shot = prepare_screenshot_encoded_frame(
            &frame,
            Some(CropRect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 8.0,
            }),
            &[CropRect {
                x: 2.0,
                y: 2.0,
                width: 4.0,
                height: 4.0,
            }],
            Rgba([0, 255, 0, 255]),
            true,
            ScreenshotEncoding::Png,
        )
        .unwrap();
        assert!(shot.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!((shot.width, shot.height), (10, 8));
        let (dw, dh, rgba) = decode_image_to_rgba(&shot.bytes).unwrap();
        assert_eq!((dw, dh), (10, 8));
        // Corner pixel (0, 0) remains fully transparent (alpha == 0).
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        // Masked interior pixel (3, 3) is solid green.
        let m_off = (3 * 10 + 3) * 4;
        assert_eq!(&rgba[m_off..m_off + 4], &[0, 255, 0, 255]);

        // Lossless WebP encoding + cross-format diff_images_ex (PNG vs WebP) matches identically.
        let webp_shot = prepare_screenshot_encoded_frame(
            &frame,
            Some(CropRect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 8.0,
            }),
            &[CropRect {
                x: 2.0,
                y: 2.0,
                width: 4.0,
                height: 4.0,
            }],
            Rgba([0, 255, 0, 255]),
            true,
            ScreenshotEncoding::Webp,
        )
        .unwrap();
        assert!(webp_shot.bytes.starts_with(b"RIFF"));
        let report = diff_images_ex(&shot.bytes, &webp_shot.bytes, 0.0, false, false).unwrap();
        assert_eq!(report.diff_pixels, 0);
    }
}
