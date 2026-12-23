//! Image validation, decoding, resizing, and base64 budget enforcement.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageEncoder, ImageFormat, ImageReader, Limits};

/// Default maximum raw image file size accepted before decoding (20 MiB).
pub const DEFAULT_READ_MAX_IMAGE_FILE_BYTES: usize = 20 * 1024 * 1024;
/// Default maximum image width or height before proportional downscaling.
pub const DEFAULT_READ_MAX_IMAGE_DIMENSION: u32 = 2048;
/// Default maximum base64-encoded image payload size (5 MiB).
pub const DEFAULT_READ_MAX_IMAGE_BASE64_BYTES: usize = 5 * 1024 * 1024;

/// Maximum decoded pixel allocation guard against decompression bombs (128 MiB).
const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
/// Hard cap on decoded dimensions to guard against header bombs.
const MAX_DECODE_DIMENSION: u32 = 16_384;
/// Minimum edge length during progressive downscaling before failing closed.
const MIN_SCALE_EDGE: u32 = 64;
/// Maximum downscaling iterations to keep processing bounded.
const MAX_SCALE_STEPS: usize = 16;

/// Image budget and downscaling configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageProcessingConfig {
    pub max_file_bytes: usize,
    pub max_dimension: u32,
    pub max_base64_bytes: usize,
}

impl Default for ImageProcessingConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_READ_MAX_IMAGE_FILE_BYTES,
            max_dimension: DEFAULT_READ_MAX_IMAGE_DIMENSION,
            max_base64_bytes: DEFAULT_READ_MAX_IMAGE_BASE64_BYTES,
        }
    }
}

/// Validated (and possibly resized/transcoded) image ready for transport or storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedImage {
    pub bytes: Vec<u8>,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub resized: bool,
    pub transcoded: bool,
}

/// Sniff supported image magic bytes (`image/png`, `image/jpeg`, `image/gif`, `image/webp`).
pub fn detect_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn canonical_media_type(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::Gif => Some("image/gif"),
        ImageFormat::WebP => Some("image/webp"),
        _ => None,
    }
}

fn base64_encoded_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3).saturating_mul(4)
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let rgba = image.to_rgba8();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|err| format!("failed to encode PNG: {err}"))?;
    Ok(out)
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let rgb = image.to_rgb8();
    let encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|err| format!("failed to encode JPEG: {err}"))?;
    Ok(out)
}

fn scale_down_step(image: &DynamicImage) -> Option<DynamicImage> {
    let (w, h) = (image.width(), image.height());
    let max_edge = w.max(h);
    if max_edge <= MIN_SCALE_EDGE {
        return None;
    }
    let next_w = ((w as f64) * 0.75).round().max(1.0) as u32;
    let next_h = ((h as f64) * 0.75).round().max(1.0) as u32;
    if next_w == w && next_h == h {
        return None;
    }
    Some(image.resize(next_w, next_h, FilterType::Triangle))
}

/// Validate, decode, and optionally resize/transcode an image to satisfy
/// `config`. Returns an error for empty, oversized, unsupported, corrupt, or
/// unshrinkable images.
pub fn process_image_bytes(
    bytes: &[u8],
    expected_media_type: Option<&str>,
    config: &ImageProcessingConfig,
) -> Result<ProcessedImage, String> {
    if bytes.is_empty() {
        return Err("image is empty".to_string());
    }
    if bytes.len() > config.max_file_bytes {
        return Err(format!(
            "image exceeds maximum size of {} bytes ({} bytes)",
            config.max_file_bytes,
            bytes.len()
        ));
    }

    let format = image::guess_format(bytes)
        .map_err(|err| format!("unrecognized or invalid image format: {err}"))?;
    let media_type = canonical_media_type(format)
        .ok_or_else(|| format!("unsupported image format: {format:?}"))?;
    if let Some(expected) = expected_media_type
        && expected != media_type
    {
        return Err(format!(
            "image format mismatch: expected {expected}, detected {media_type}"
        ));
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|err| format!("failed to decode {media_type} image: {err}"))?;

    let (orig_w, orig_h) = (decoded.width(), decoded.height());
    let orig_b64_len = base64_encoded_len(bytes.len());
    if orig_w <= config.max_dimension
        && orig_h <= config.max_dimension
        && orig_b64_len <= config.max_base64_bytes
    {
        return Ok(ProcessedImage {
            bytes: bytes.to_vec(),
            media_type: media_type.to_string(),
            width: orig_w,
            height: orig_h,
            resized: false,
            transcoded: false,
        });
    }

    let mut current = if config.max_dimension > 0
        && (orig_w > config.max_dimension || orig_h > config.max_dimension)
    {
        decoded.resize(
            config.max_dimension,
            config.max_dimension,
            FilterType::Triangle,
        )
    } else {
        decoded
    };
    let mut resized = current.width() != orig_w || current.height() != orig_h;
    let has_alpha = current.color().has_alpha();

    if has_alpha {
        for _ in 0..=MAX_SCALE_STEPS {
            let encoded = encode_png(&current)?;
            if base64_encoded_len(encoded.len()) <= config.max_base64_bytes {
                return Ok(ProcessedImage {
                    bytes: encoded,
                    media_type: "image/png".to_string(),
                    width: current.width(),
                    height: current.height(),
                    resized,
                    transcoded: media_type != "image/png",
                });
            }
            let Some(smaller) = scale_down_step(&current) else {
                break;
            };
            current = smaller;
            resized = true;
        }
    } else {
        let initial_qualities: [u8; 3] = [85, 75, 65];
        let step_qualities: [u8; 3] = [80, 70, 60];
        for step in 0..=MAX_SCALE_STEPS {
            let qualities = if step == 0 {
                &initial_qualities
            } else {
                &step_qualities
            };
            for &quality in qualities {
                let encoded = encode_jpeg(&current, quality)?;
                if base64_encoded_len(encoded.len()) <= config.max_base64_bytes {
                    return Ok(ProcessedImage {
                        bytes: encoded,
                        media_type: "image/jpeg".to_string(),
                        width: current.width(),
                        height: current.height(),
                        resized,
                        transcoded: media_type != "image/jpeg",
                    });
                }
            }
            let Some(smaller) = scale_down_step(&current) else {
                break;
            };
            current = smaller;
            resized = true;
        }
    }

    Err(format!(
        "image exceeds maximum base64 budget of {} bytes even after resizing",
        config.max_base64_bytes
    ))
}
