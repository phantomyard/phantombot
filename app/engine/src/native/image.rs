//! Images for the `read` tool (pi `utils/mime.ts`, `utils/image-process.ts`,
//! `utils/image-resize-core.ts`).

use std::io::Cursor;

use base64::Engine as _;
use image::{codecs::jpeg::JpegEncoder, imageops::FilterType, DynamicImage, ImageFormat};

const MAX_SIDE: u32 = 2000;
/// Base64 characters; headroom below Anthropic's 5MB limit.
const MAX_ENCODED: usize = 4_718_592;
const JPEG_QUALITIES: [u8; 5] = [80, 85, 70, 55, 40];
/// How much of a file [`sniff`] needs.
pub const SNIFF_BYTES: usize = 4100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// Base64.
    pub data: String,
    pub mime: &'static str,
    /// Lines for the model: converted from what, scaled by how much.
    pub hints: Vec<String>,
}

/// `detectSupportedImageMimeType`: by content, never by name. Animated PNGs
/// are not images here.
pub fn sniff(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0xff, 0xd8, 0xff]) {
        return (b.get(3) != Some(&0xf7)).then_some("image/jpeg");
    }
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        let header = b.len() >= 16 && be32(b, 8) == 13 && &b[12..16] == b"IHDR";
        return (header && !animated_png(b)).then_some("image/png");
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    (b.starts_with(b"BM") && is_bmp(b)).then_some("image/bmp")
}

fn be32(b: &[u8], at: usize) -> usize {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) as usize
}

fn animated_png(b: &[u8]) -> bool {
    let mut at = 8;
    while at + 8 <= b.len() {
        match &b[at + 4..at + 8] {
            b"acTL" => return true,
            b"IDAT" => return false,
            _ => at += be32(b, at) + 12,
        }
    }
    false
}

fn is_bmp(b: &[u8]) -> bool {
    if b.len() < 30 {
        return false;
    }
    let u16_at = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let u32_at = |at: usize| u64::from(u16_at(at)) | u64::from(u16_at(at + 2)) << 16;
    let (file, pixels, header) = (u32_at(2), u32_at(10), u32_at(14));
    if (file != 0 && (file < 26 || pixels >= file)) || pixels < 14 + header {
        return false;
    }
    let (planes, bits) = match header {
        12 => (u16_at(22), u16_at(24)),
        40..=124 => (u16_at(26), u16_at(28)),
        _ => return false,
    };
    planes == 1 && [1, 4, 8, 16, 24, 32].contains(&bits)
}

/// `processImage`: ready to send inline, or the sentence the model gets.
pub fn process(bytes: &[u8], mime: &'static str) -> Result<InlineImage, &'static str> {
    const NOT_CONVERTED: &str =
        "[Image omitted: could not be converted to a supported inline image format.]";
    const TOO_BIG: &str =
        "[Image omitted: could not be resized below the inline image size limit.]";
    let bmp = mime == "image/bmp";
    let decoded = decode(bytes).ok_or(if bmp { NOT_CONVERTED } else { TOO_BIG })?;
    let png;
    let (bytes, sent) = if bmp {
        png = encode(&decoded, None).ok_or(NOT_CONVERTED)?;
        (png.as_slice(), "image/png")
    } else {
        (bytes, mime)
    };
    let mut img = fit(&decoded, bytes, sent).ok_or(TOO_BIG)?;
    if bmp {
        let note = format!("[Image converted from {mime} to {}.]", img.mime);
        img.hints.insert(0, note);
    }
    Ok(img)
}

/// Decoded and turned upright as its EXIF orientation says.
fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    use image::ImageDecoder;
    let mut decoder = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    Some(img)
}

fn encode(img: &DynamicImage, jpeg_quality: Option<u8>) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    match jpeg_quality {
        None => img.write_to(&mut out, ImageFormat::Png).ok()?,
        Some(q) => img
            .to_rgb8()
            .write_with_encoder(JpegEncoder::new_with_quality(&mut out, q))
            .ok()?,
    }
    Some(out.into_inner())
}

fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

/// `resizeImageInProcess`: untouched when within the limits; otherwise scaled
/// down, the smaller of PNG and JPEG, then lower quality, then smaller again.
fn fit(img: &DynamicImage, bytes: &[u8], mime: &'static str) -> Option<InlineImage> {
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let (w0, h0) = (img.width(), img.height());
    if w0 <= MAX_SIDE && h0 <= MAX_SIDE && base64_len(bytes.len()) < MAX_ENCODED {
        return Some(InlineImage {
            data: b64(bytes),
            mime,
            hints: Vec::new(),
        });
    }
    let scaled =
        |a: u32, b: u32| (f64::from(a) * f64::from(MAX_SIDE) / f64::from(b)).round() as u32;
    let (mut w, mut h) = (w0, h0);
    if w > MAX_SIDE {
        (w, h) = (MAX_SIDE, scaled(h, w).max(1));
    }
    if h > MAX_SIDE {
        (w, h) = (scaled(w, h).max(1), MAX_SIDE);
    }
    loop {
        let small = img.resize_exact(w, h, FilterType::Lanczos3);
        let png = encode(&small, None)?;
        let jpeg = encode(&small, Some(JPEG_QUALITIES[0]))?;
        let mut best = if jpeg.len() < png.len() {
            (jpeg, "image/jpeg")
        } else {
            (png, "image/png")
        };
        for q in &JPEG_QUALITIES[1..] {
            if base64_len(best.0.len()) < MAX_ENCODED {
                break;
            }
            best = (encode(&small, Some(*q))?, "image/jpeg");
        }
        if base64_len(best.0.len()) < MAX_ENCODED {
            let scale = f64::from(w0) / f64::from(w);
            return Some(InlineImage {
                data: b64(&best.0),
                mime: best.1,
                hints: vec![format!("[Image: original {w0}x{h0}, displayed at {w}x{h}. Multiply coordinates by {scale:.2} to map to original image.]")],
            });
        }
        if (w, h) == (1, 1) {
            return None;
        }
        (w, h) = ((w * 3 / 4).max(1), (h * 3 / 4).max(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(w: u32, h: u32, format: ImageFormat) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([x as u8, y as u8, 7]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::from(img).write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn a_small_image_is_sent_as_it_is() {
        for (format, mime) in [
            (ImageFormat::Png, "image/png"),
            (ImageFormat::Jpeg, "image/jpeg"),
            (ImageFormat::Gif, "image/gif"),
            (ImageFormat::WebP, "image/webp"),
        ] {
            let bytes = picture(30, 20, format);
            assert_eq!(sniff(&bytes), Some(mime));
            let got = process(&bytes, mime).unwrap();
            assert_eq!((got.mime, got.hints.len()), (mime, 0));
            let back = base64::engine::general_purpose::STANDARD.decode(got.data);
            assert_eq!(back.unwrap(), bytes);
        }
    }

    #[test]
    fn a_large_image_is_scaled_and_says_by_how_much() {
        let got = process(&picture(3000, 1500, ImageFormat::Png), "image/png").unwrap();
        assert_eq!(got.hints, ["[Image: original 3000x1500, displayed at 2000x1000. Multiply coordinates by 1.50 to map to original image.]"]);
    }

    #[test]
    fn a_bitmap_becomes_a_png() {
        let bytes = picture(8, 8, ImageFormat::Bmp);
        assert_eq!(sniff(&bytes), Some("image/bmp"));
        let got = process(&bytes, "image/bmp").unwrap();
        assert_eq!(got.mime, "image/png");
        assert_eq!(
            got.hints,
            ["[Image converted from image/bmp to image/png.]"]
        );
    }

    #[test]
    fn a_broken_image_is_a_sentence_not_an_error() {
        let mut bytes = picture(30, 20, ImageFormat::Png);
        bytes.truncate(60);
        assert!(process(&bytes, "image/png")
            .unwrap_err()
            .starts_with("[Image omitted: "));
        assert_eq!(sniff(b"BM not a bitmap, only text that starts so"), None);
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n"), None);
    }
}
