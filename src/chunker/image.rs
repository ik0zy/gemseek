use std::fs;
use std::io::Cursor;
use std::path::Path;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader};

use crate::chunker::{ChunkOutcome, MAX_INLINE_BYTES, SkipReason, compute_chunk_hash};
use crate::error::{GemseekError, Result};
use crate::types::{ChunkDraft, ChunkPayload, FileKind};

pub const MAX_EDGE: u32 = 2048;
pub const PASSTHROUGH_BYTES: usize = 2 * 1024 * 1024;
const PNG_SOFT_CAP_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
struct PreparedImage {
    mime_type: String,
    data: Vec<u8>,
    orig_width: u32,
    orig_height: u32,
}

/// Loads and transcodes/downscales an image file from disk for multimodal query or indexing.
pub fn prepare_image_bytes(path: &Path) -> Result<(String, Vec<u8>)> {
    let bytes = fs::read(path)?;
    let prepared = prepare_image_from_mem(&bytes).map_err(|reason| match reason {
        SkipReason::TooLarge(m) | SkipReason::ParseError(m) => GemseekError::InvalidConfig(m),
        other => GemseekError::InvalidConfig(other.to_string()),
    })?;
    Ok((prepared.mime_type, prepared.data))
}

/// Prepares an image file into a single normalized inline_data chunk.
pub fn chunk_image(ext: &str, bytes: &[u8], model: &str, dimensions: usize) -> ChunkOutcome {
    if bytes.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let prepared = match prepare_image_from_mem(bytes) {
        Ok(p) => p,
        Err(reason) => return ChunkOutcome::Skipped(reason),
    };

    let locator = format!("{}x{}", prepared.orig_width, prepared.orig_height);
    let ext_label = if ext.is_empty() { "img" } else { ext };
    let fts_content = format!(
        "image {}x{} {}",
        prepared.orig_width, prepared.orig_height, ext_label
    );
    let payload = ChunkPayload::InlineData {
        mime_type: prepared.mime_type,
        data: prepared.data,
    };
    let chunk_hash = compute_chunk_hash(model, dimensions, FileKind::Image, &payload);

    ChunkOutcome::Chunks {
        chunks: vec![ChunkDraft {
            chunk_index: 0,
            chunk_hash,
            locator,
            line_start: None,
            line_end: None,
            page_start: None,
            page_end: None,
            fts_content,
            payload,
            estimated_tokens: 258,
            estimated_visual_tokens: 258,
        }],
        warnings: Vec::new(),
    }
}

fn prepare_image_from_mem(bytes: &[u8]) -> std::result::Result<PreparedImage, SkipReason> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| SkipReason::ParseError(format!("unrecognized image format: {e}")))?;

    let guessed_format = reader.format();

    if bytes.len() <= PASSTHROUGH_BYTES
        && matches!(
            guessed_format,
            Some(ImageFormat::Png) | Some(ImageFormat::Jpeg)
        )
        && let Ok((w, h)) = reader.into_dimensions()
        && w > 0
        && h > 0
        && w <= MAX_EDGE
        && h <= MAX_EDGE
    {
        let mime = match guessed_format {
            Some(ImageFormat::Png) => "image/png",
            _ => "image/jpeg",
        };
        return Ok(PreparedImage {
            mime_type: mime.to_string(),
            data: bytes.to_vec(),
            orig_width: w,
            orig_height: h,
        });
    }

    let decoded = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| SkipReason::ParseError(format!("image reader failed: {e}")))?
        .decode()
        .map_err(|e| SkipReason::ParseError(format!("failed to decode image: {e}")))?;

    let orig_width = decoded.width();
    let orig_height = decoded.height();
    if orig_width == 0 || orig_height == 0 {
        return Err(SkipReason::ParseError("image has zero dimension".to_string()));
    }

    let resized = if orig_width > MAX_EDGE || orig_height > MAX_EDGE {
        decoded.resize(MAX_EDGE, MAX_EDGE, FilterType::Triangle)
    } else {
        decoded
    };

    let prefer_png = matches!(
        guessed_format,
        Some(ImageFormat::Png | ImageFormat::WebP | ImageFormat::Gif)
    ) && resized.color().has_alpha();

    if prefer_png
        && let Ok(png_bytes) = encode_png(&resized)
        && png_bytes.len() <= PNG_SOFT_CAP_BYTES
        && png_bytes.len() <= MAX_INLINE_BYTES
    {
        return Ok(PreparedImage {
            mime_type: "image/png".to_string(),
            data: png_bytes,
            orig_width,
            orig_height,
        });
    }

    let jpeg_bytes = encode_jpeg(&resized, 85)?;
    if jpeg_bytes.len() <= MAX_INLINE_BYTES {
        return Ok(PreparedImage {
            mime_type: "image/jpeg".to_string(),
            data: jpeg_bytes,
            orig_width,
            orig_height,
        });
    }

    let smaller = resized.resize(1024, 1024, FilterType::Triangle);
    let fallback_jpeg = encode_jpeg(&smaller, 75)?;
    if fallback_jpeg.len() <= MAX_INLINE_BYTES {
        return Ok(PreparedImage {
            mime_type: "image/jpeg".to_string(),
            data: fallback_jpeg,
            orig_width,
            orig_height,
        });
    }

    Err(SkipReason::TooLarge(format!(
        "encoded image ({} bytes) exceeds 14 MB inline cap",
        fallback_jpeg.len()
    )))
}

fn encode_png(img: &DynamicImage) -> std::result::Result<Vec<u8>, SkipReason> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|e| SkipReason::ParseError(format!("PNG encode failed: {e}")))?;
    Ok(out)
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> std::result::Result<Vec<u8>, SkipReason> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode_image(&rgb)
        .map_err(|e| SkipReason::ParseError(format!("JPEG encode failed: {e}")))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn small_png_uses_passthrough() {
        let img = RgbaImage::from_pixel(64, 48, Rgba([255, 100, 0, 255]));
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();

        let ChunkOutcome::Chunks { chunks, .. } =
            chunk_image("png", &png_bytes, "gemini-embedding-2", 768)
        else {
            panic!("expected image chunk");
        };
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].locator, "64x48");
        match &chunks[0].payload {
            ChunkPayload::InlineData { mime_type, data } => {
                assert_eq!(mime_type, "image/png");
                assert_eq!(data, &png_bytes);
            }
            _ => panic!("expected inline data"),
        }
    }

    #[test]
    fn webp_with_alpha_transcodes_to_png_or_jpeg() {
        let img = RgbaImage::from_pixel(32, 32, Rgba([10, 200, 30, 128]));
        let mut webp_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut webp_bytes), ImageFormat::WebP)
            .unwrap();

        let ChunkOutcome::Chunks { chunks, .. } =
            chunk_image("webp", &webp_bytes, "gemini-embedding-2", 768)
        else {
            panic!("expected transcoded image chunk");
        };
        match &chunks[0].payload {
            ChunkPayload::InlineData { mime_type, data } => {
                assert!(mime_type == "image/png" || mime_type == "image/jpeg");
                assert!(!data.is_empty());
            }
            _ => panic!("expected inline data"),
        }
    }

    #[test]
    fn oversized_image_downscales_to_max_edge() {
        let img = RgbaImage::from_pixel(2500, 1250, Rgba([40, 80, 160, 255]));
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();

        let ChunkOutcome::Chunks { chunks, .. } =
            chunk_image("png", &png_bytes, "gemini-embedding-2", 768)
        else {
            panic!("expected downscaled chunk");
        };
        assert_eq!(chunks[0].locator, "2500x1250");
        let ChunkPayload::InlineData { data, .. } = &chunks[0].payload else {
            panic!("expected inline data");
        };
        let (w, h) = ImageReader::new(Cursor::new(data))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(w, 2048);
        assert_eq!(h, 1024);
    }
}
