//! Pure-Rust image decoder and Sixel DCS encoder for inline terminal images.
//!
//! Decodes PNG, JPEG, GIF, and WebP payloads with strict size/dimension caps
//! (preventing decompression bombs), downscales large images cleanly, quantizes
//! opaque pixels with median-cut to at most `max_colors`, and emits standard
//! Sixel DCS sequences with RLE compression.

use std::collections::HashMap;
use std::io::Cursor;

use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{ColorType, DynamicImage, ImageEncoder, ImageFormat, ImageReader, Limits};

/// Maximum encoded input payload accepted by [`decode_image_bytes`].
pub const MAX_IMAGE_INPUT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum source image width or height accepted before downscaling.
pub const MAX_SOURCE_DIMENSION: u32 = 8192;
/// Maximum allocator budget granted to the `image` decoder.
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
/// Alpha threshold below which pixels are treated as transparent in Sixel output.
const ALPHA_OPAQUE_THRESHOLD: u8 = 128;
/// Histogram shift (8-bit -> 5-bit per channel) for fast median-cut quantization.
const HIST_SHIFT: u8 = 3;

/// Decoded RGBA8 pixel buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImageData {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Row-major RGBA8 bytes (`width * height * 4`).
    pub rgba: Vec<u8>,
}

/// Decode PNG, JPEG, GIF, or WebP bytes into RGBA8, downscaling to fit `max_dim`.
///
/// Returns `None` for empty, unsupported, corrupt, or oversized inputs.
pub fn decode_image_bytes(bytes: &[u8], max_dim: u32) -> Option<RgbaImageData> {
    if bytes.is_empty() || max_dim == 0 || bytes.len() > MAX_IMAGE_INPUT_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let format = reader.format()?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
    ) {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);

    let decoded = reader.decode().ok()?;
    let img = downscale_if_needed(decoded, max_dim);
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some(RgbaImageData {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// Encode [`RgbaImageData`] back into a PNG byte vector.
pub fn encode_png(img: &RgbaImageData) -> Option<Vec<u8>> {
    if !valid_rgba_buffer(img) {
        return None;
    }
    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(&img.rgba, img.width, img.height, ColorType::Rgba8.into())
        .ok()?;
    Some(out)
}

/// Encode RGBA pixels into a DCS Sixel stream with `<= max_colors` palette entries.
///
/// Alpha below `128` is left transparent (`P2=1`). Semi-transparent pixels at or
/// above `128` are composited over a dark (`#000000`) background. Runs of four
/// or more identical sixel characters are compressed with `!<count><char>`.
pub fn encode_sixel(img: &RgbaImageData, max_colors: usize) -> Option<String> {
    if !valid_rgba_buffer(img) || max_colors == 0 {
        return None;
    }
    let max_colors = max_colors.clamp(1, 256);
    let w = img.width as usize;
    let h = img.height as usize;

    let (palette, indices) = quantize_rgba(img, max_colors);

    let mut out = String::with_capacity((w * h) / 4 + palette.len() * 16 + 64);
    out.push_str(&format!("\x1bP0;1q\"1;1;{};{}", img.width, img.height));

    for (idx, &[r, g, b]) in palette.iter().enumerate() {
        let r_pct = rgb_to_percent(r);
        let g_pct = rgb_to_percent(g);
        let b_pct = rgb_to_percent(b);
        out.push_str(&format!("#{idx};2;{r_pct};{g_pct};{b_pct}"));
    }

    let mut row_bits = vec![0u8; w];
    let mut present = vec![false; palette.len()];

    let mut band_y = 0usize;
    while band_y < h {
        let band_end = (band_y + 6).min(h);
        present.fill(false);
        for y in band_y..band_end {
            let row_start = y * w;
            for &idx_opt in &indices[row_start..row_start + w] {
                if let Some(c) = idx_opt {
                    present[c as usize] = true;
                }
            }
        }

        let mut first_color_in_band = true;
        for (color_idx, &is_present) in present.iter().enumerate() {
            if !is_present {
                continue;
            }
            if !first_color_in_band {
                out.push('$');
            }
            first_color_in_band = false;
            out.push_str(&format!("#{color_idx}"));

            row_bits.fill(0);
            let target = color_idx as u8;
            for (dy, y) in (band_y..band_end).enumerate() {
                let bit = 1u8 << dy;
                let row_start = y * w;
                for (x, bits) in row_bits.iter_mut().enumerate() {
                    if indices[row_start + x] == Some(target) {
                        *bits |= bit;
                    }
                }
            }

            // Trailing zero sixels are transparent under P2=1 and safe to trim.
            let end = row_bits
                .iter()
                .rposition(|&b| b != 0)
                .map_or(0, |pos| pos + 1);
            encode_sixel_rle(&row_bits[..end], &mut out);
        }

        band_y += 6;
        if band_y < h {
            out.push('-');
        }
    }

    out.push_str("$\x1b\\");
    Some(out)
}

/// Wrap a Sixel DCS payload with cursor save, 0-based CUP move, and restore.
pub fn format_sixel_placement(sixel: &str, x: u16, y: u16) -> Vec<u8> {
    let row = y.saturating_add(1);
    let col = x.saturating_add(1);
    let mut bytes = Vec::with_capacity(sixel.len() + 24);
    bytes.extend_from_slice(b"\x1b7");
    bytes.extend_from_slice(format!("\x1b[{row};{col}H").as_bytes());
    bytes.extend_from_slice(sixel.as_bytes());
    bytes.extend_from_slice(b"\x1b8");
    bytes
}

fn valid_rgba_buffer(img: &RgbaImageData) -> bool {
    if img.width == 0 || img.height == 0 {
        return false;
    }
    let Some(expected) = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return false;
    };
    img.rgba.len() == expected
}

fn downscale_if_needed(img: DynamicImage, max_dim: u32) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w <= max_dim && h <= max_dim {
        return img;
    }
    img.resize(max_dim, max_dim, FilterType::Triangle)
}

fn rgb_to_percent(channel: u8) -> u16 {
    ((u16::from(channel) * 100) + 127) / 255
}

fn composite_opaque(r: u8, g: u8, b: u8, a: u8) -> Option<[u8; 3]> {
    if a < ALPHA_OPAQUE_THRESHOLD {
        return None;
    }
    if a == 255 {
        return Some([r, g, b]);
    }
    let scale = u16::from(a);
    let cr = ((u16::from(r) * scale + 127) / 255) as u8;
    let cg = ((u16::from(g) * scale + 127) / 255) as u8;
    let cb = ((u16::from(b) * scale + 127) / 255) as u8;
    Some([cr, cg, cb])
}

fn encode_sixel_rle(bits: &[u8], out: &mut String) {
    let mut i = 0usize;
    while i < bits.len() {
        let value = bits[i];
        let mut run = 1usize;
        while i + run < bits.len() && bits[i + run] == value {
            run += 1;
        }
        let ch = (b'?' + (value & 0x3F)) as char;
        if run >= 4 {
            out.push_str(&format!("!{run}{ch}"));
        } else {
            for _ in 0..run {
                out.push(ch);
            }
        }
        i += run;
    }
}

#[derive(Clone, Copy)]
struct ColorBucket {
    rgb: [u8; 3],
    key: u16,
    count: u64,
}

fn bucket_key(rgb: [u8; 3]) -> u16 {
    let r = u16::from(rgb[0] >> HIST_SHIFT);
    let g = u16::from(rgb[1] >> HIST_SHIFT);
    let b = u16::from(rgb[2] >> HIST_SHIFT);
    (r << 10) | (g << 5) | b
}

fn quantize_rgba(img: &RgbaImageData, max_colors: usize) -> (Vec<[u8; 3]>, Vec<Option<u8>>) {
    let pixel_count = (img.width as usize) * (img.height as usize);
    let mut opaque: Vec<Option<[u8; 3]>> = Vec::with_capacity(pixel_count);
    let mut exact_map: HashMap<[u8; 3], u8> = HashMap::new();
    let mut exact_palette: Vec<[u8; 3]> = Vec::new();
    let mut fits_exact = true;

    for chunk in img.rgba.chunks_exact(4) {
        let rgb = composite_opaque(chunk[0], chunk[1], chunk[2], chunk[3]);
        opaque.push(rgb);
        if let Some(color) = rgb
            && fits_exact
            && !exact_map.contains_key(&color)
        {
            if exact_palette.len() < max_colors {
                let idx = exact_palette.len() as u8;
                exact_map.insert(color, idx);
                exact_palette.push(color);
            } else {
                fits_exact = false;
            }
        }
    }

    if fits_exact {
        let indices = opaque
            .into_iter()
            .map(|c| c.map(|rgb| exact_map[&rgb]))
            .collect();
        return (exact_palette, indices);
    }

    // Build weighted 5-bit histogram so median-cut runs over unique buckets
    // rather than sorting every pixel on large images.
    let mut hist: HashMap<u16, (u64, u64, u64, u64)> = HashMap::new();
    for rgb in opaque.iter().flatten() {
        let k = bucket_key(*rgb);
        let entry = hist.entry(k).or_insert((0, 0, 0, 0));
        entry.0 += u64::from(rgb[0]);
        entry.1 += u64::from(rgb[1]);
        entry.2 += u64::from(rgb[2]);
        entry.3 += 1;
    }

    let buckets: Vec<ColorBucket> = hist
        .into_iter()
        .map(|(key, (sr, sg, sb, count))| {
            let half = count / 2;
            ColorBucket {
                rgb: [
                    ((sr + half) / count) as u8,
                    ((sg + half) / count) as u8,
                    ((sb + half) / count) as u8,
                ],
                key,
                count,
            }
        })
        .collect();

    let mut boxes: Vec<Vec<ColorBucket>> = vec![buckets];
    while boxes.len() < max_colors {
        let Some((split_idx, axis)) = pick_box_to_split(&boxes) else {
            break;
        };
        let mut target = boxes.swap_remove(split_idx);
        target.sort_unstable_by_key(|b| b.rgb[axis]);
        let total: u64 = target.iter().map(|b| b.count).sum();
        let half = total / 2;
        let mut acc = 0u64;
        let mut mid = 1usize;
        for (i, bucket) in target.iter().enumerate() {
            acc += bucket.count;
            if acc >= half {
                mid = (i + 1).clamp(1, target.len() - 1);
                break;
            }
        }
        let right = target.split_off(mid);
        boxes.push(target);
        boxes.push(right);
    }

    let mut palette = Vec::with_capacity(boxes.len());
    let mut key_to_idx: HashMap<u16, u8> = HashMap::new();
    for (idx, b) in boxes.iter().enumerate() {
        let (mut sr, mut sg, mut sb, mut total) = (0u64, 0u64, 0u64, 0u64);
        for item in b {
            sr += u64::from(item.rgb[0]) * item.count;
            sg += u64::from(item.rgb[1]) * item.count;
            sb += u64::from(item.rgb[2]) * item.count;
            total += item.count;
            key_to_idx.insert(item.key, idx as u8);
        }
        let half = total / 2;
        palette.push([
            ((sr + half) / total) as u8,
            ((sg + half) / total) as u8,
            ((sb + half) / total) as u8,
        ]);
    }

    let indices = opaque
        .into_iter()
        .map(|c| c.map(|rgb| key_to_idx[&bucket_key(rgb)]))
        .collect();
    (palette, indices)
}

fn pick_box_to_split(boxes: &[Vec<ColorBucket>]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, u8)> = None;
    for (idx, group) in boxes.iter().enumerate() {
        if group.len() < 2 {
            continue;
        }
        let (mut min_rgb, mut max_rgb) = ([255u8; 3], [0u8; 3]);
        for item in group {
            for ch in 0..3 {
                min_rgb[ch] = min_rgb[ch].min(item.rgb[ch]);
                max_rgb[ch] = max_rgb[ch].max(item.rgb[ch]);
            }
        }
        let mut best_axis = 0usize;
        let mut best_range = 0u8;
        for ch in 0..3 {
            let range = max_rgb[ch] - min_rgb[ch];
            if range > best_range {
                best_range = range;
                best_axis = ch;
            }
        }
        if best_range == 0 {
            continue;
        }
        if best.is_none_or(|(_, _, prev_range)| best_range > prev_range) {
            best = Some((idx, best_axis, best_range));
        }
    }
    best.map(|(idx, axis, _)| (idx, axis))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};

    fn make_solid_image(w: u32, h: u32, rgba: [u8; 4]) -> RgbaImageData {
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            buf.extend_from_slice(&rgba);
        }
        RgbaImageData {
            width: w,
            height: h,
            rgba: buf,
        }
    }

    fn encode_test_image(w: u32, h: u32, format: ImageFormat) -> Vec<u8> {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 255) / w.max(1)) as u8;
                let g = ((y * 255) / h.max(1)) as u8;
                img.put_pixel(x, y, Rgba([r, g, 128, 255]));
            }
        }
        let dyn_img = DynamicImage::ImageRgba8(img);
        let mut out = Cursor::new(Vec::new());
        match format {
            ImageFormat::Jpeg => dyn_img.to_rgb8().write_to(&mut out, format).unwrap(),
            _ => dyn_img.write_to(&mut out, format).unwrap(),
        }
        out.into_inner()
    }

    #[test]
    fn decode_supports_png_jpeg_gif_webp_and_downscales() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::Gif,
            ImageFormat::WebP,
        ] {
            let encoded = encode_test_image(48, 24, format);
            let decoded = decode_image_bytes(&encoded, 16).expect("valid image should decode");
            assert!(decoded.width <= 16 && decoded.height <= 16);
            assert!(decoded.width > decoded.height);
            assert_eq!(
                decoded.rgba.len(),
                (decoded.width * decoded.height * 4) as usize
            );
        }
    }

    #[test]
    fn decode_rejects_empty_corrupt_and_zero_max_dim() {
        assert!(decode_image_bytes(&[], 64).is_none());
        assert!(decode_image_bytes(b"not an image at all", 64).is_none());
        let png = encode_test_image(8, 8, ImageFormat::Png);
        assert!(decode_image_bytes(&png, 0).is_none());
    }

    #[test]
    fn encode_png_round_trips_dimensions() {
        let solid = make_solid_image(4, 3, [10, 200, 30, 255]);
        let png = encode_png(&solid).unwrap();
        let decoded = decode_image_bytes(&png, 64).unwrap();
        assert_eq!(decoded.width, 4);
        assert_eq!(decoded.height, 3);
        assert_eq!(&decoded.rgba[0..4], &[10, 200, 30, 255]);
    }

    #[test]
    fn encode_sixel_emits_valid_dcs_with_rle_compression() {
        let solid = make_solid_image(20, 6, [255, 0, 0, 255]);
        let sixel = encode_sixel(&solid, 64).unwrap();
        assert!(sixel.starts_with("\x1bP0;1q\"1;1;20;6#0;2;100;0;0#0"));
        assert!(sixel.contains("!20~"));
        assert!(sixel.ends_with("$\x1b\\"));
    }

    #[test]
    fn encode_sixel_quantizes_many_colors_within_palette_limit() {
        let mut rgba = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64u32 {
            for x in 0..64u32 {
                rgba.extend_from_slice(&[(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8, 255]);
            }
        }
        let img = RgbaImageData {
            width: 64,
            height: 64,
            rgba,
        };
        let sixel = encode_sixel(&img, 16).unwrap();
        let def_count = sixel.matches(";2;").count();
        assert!(def_count > 0 && def_count <= 16, "got {def_count} colors");
        assert!(sixel.starts_with("\x1bP0;1q\"1;1;64;64#"));
        assert!(sixel.ends_with("$\x1b\\"));
    }

    #[test]
    fn encode_sixel_respects_alpha_threshold_and_multi_band_newlines() {
        let mut rgba = vec![0u8; 4 * 12 * 4];
        // Top band: opaque green pixel at (0, 0).
        rgba[0..4].copy_from_slice(&[0, 255, 0, 255]);
        // Semi-transparent pixel below threshold stays transparent.
        rgba[4..8].copy_from_slice(&[255, 0, 0, 64]);
        // Second band (row 6): opaque blue pixel at (0, 6).
        let idx = (6 * 4) * 4;
        rgba[idx..idx + 4].copy_from_slice(&[0, 0, 255, 255]);
        let img = RgbaImageData {
            width: 4,
            height: 12,
            rgba,
        };
        let sixel = encode_sixel(&img, 64).unwrap();
        assert_eq!(sixel.matches(";2;").count(), 2);
        assert!(sixel.contains('-'));
        assert!(sixel.ends_with("$\x1b\\"));
    }

    #[test]
    fn encode_sixel_rejects_invalid_inputs() {
        assert!(encode_sixel(&make_solid_image(0, 4, [0; 4]), 16).is_none());
        assert!(encode_sixel(&make_solid_image(4, 4, [0; 4]), 0).is_none());
        let bad = RgbaImageData {
            width: 4,
            height: 4,
            rgba: vec![0u8; 10],
        };
        assert!(encode_sixel(&bad, 16).is_none());
    }

    #[test]
    fn format_sixel_placement_uses_save_one_based_cup_and_restore() {
        let bytes = format_sixel_placement("\x1bP0;1q$\x1b\\", 5, 3);
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(text, "\x1b7\x1b[4;6H\x1bP0;1q$\x1b\\\x1b8");
    }
}
