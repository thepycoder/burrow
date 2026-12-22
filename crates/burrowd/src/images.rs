//! Attached images: read from disk and shrunk to what the model takes
//! ([`prepare`]), and thumbnails of the images in a transcript
//! ([`thumbnail`], kept for a while in an [`ImageCache`]).

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::Path;

use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader};

/// Largest image sent to the model, in bytes: 5 MB once in base64, the
/// API's limit per image.
pub const MAX_IMAGE_BYTES: usize = 3_750_000;

/// Longest edge sent to the model, in pixels. The API takes up to 8000, but
/// scales anything over ~1568 down itself, and allows only 2000 when a
/// request carries more than 20 images.
pub const MAX_EDGE: u32 = 2000;

/// Most images one message may carry.
pub const MAX_IMAGES: usize = 20;

/// Smallest and largest thumbnail edge a client may ask for.
const THUMB_RANGE: (u32, u32) = (16, 2048);

/// An image ready to send: one of [`burrow_protocol::IMAGE_TYPES`], in
/// standard base64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Encoded {
    pub media_type: String,
    pub data: String,
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The media type the model takes for `format`, if it takes it as is.
fn sendable(format: ImageFormat) -> Option<&'static str> {
    Some(match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::WebP => "image/webp",
        _ => return None,
    })
}

/// Reads the image at `path` for the model: as it is when the model takes
/// it (PNG, JPEG, GIF or WebP within [`MAX_EDGE`] and [`MAX_IMAGE_BYTES`]),
/// else scaled down and re-encoded (PNG when it has transparency, else
/// JPEG).
pub fn prepare(path: &Path) -> Result<Encoded, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    prepare_bytes(&bytes)
}

pub fn prepare_bytes(bytes: &[u8]) -> Result<Encoded, String> {
    let format = image::guess_format(bytes).map_err(|_| "not an image Burrow can read")?;
    let (w, h) = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|e| format!("can't read the image: {e}"))?;
    if let Some(media_type) = sendable(format)
        && bytes.len() <= MAX_IMAGE_BYTES
        && w.max(h) <= MAX_EDGE
    {
        return Ok(Encoded {
            media_type: media_type.into(),
            data: b64(bytes),
        });
    }
    let img = image::load_from_memory_with_format(bytes, format)
        .map_err(|e| format!("can't read the image: {e}"))?;
    let img = if w.max(h) > MAX_EDGE {
        img.resize(MAX_EDGE, MAX_EDGE, FilterType::Triangle)
    } else {
        img
    };
    encode_within(img, MAX_IMAGE_BYTES)
}

/// `img` as PNG (transparency) or JPEG, made smaller until it fits `limit`.
fn encode_within(mut img: DynamicImage, limit: usize) -> Result<Encoded, String> {
    loop {
        if img.color().has_alpha() {
            let png = encode_png(&img)?;
            if png.len() <= limit {
                return Ok(Encoded {
                    media_type: "image/png".into(),
                    data: b64(&png),
                });
            }
        }
        for quality in [85, 70, 55] {
            let jpeg = encode_jpeg(&img, quality)?;
            if jpeg.len() <= limit {
                return Ok(Encoded {
                    media_type: "image/jpeg".into(),
                    data: b64(&jpeg),
                });
            }
        }
        let edge = img.width().max(img.height()) * 3 / 4;
        if edge < 64 {
            return Err("the image is too large to send".into());
        }
        img = img.resize(edge, edge, FilterType::Triangle);
    }
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|e| format!("can't encode the image: {e}"))?;
    Ok(out)
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(&img.to_rgb8())
        .map_err(|e| format!("can't encode the image: {e}"))?;
    Ok(out)
}

/// A copy of an image (base64 `data` of `media_type`) that fits `max_px`
/// square: the image itself when it already fits, else a scaled-down PNG
/// (transparency) or JPEG.
pub fn thumbnail(media_type: &str, data: &str, max_px: u32) -> Result<Encoded, String> {
    let max_px = max_px.clamp(THUMB_RANGE.0, THUMB_RANGE.1);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("the image is not base64: {e}"))?;
    let format = image::guess_format(&bytes).map_err(|_| "not an image Burrow can read")?;
    let (w, h) = ImageReader::with_format(Cursor::new(&bytes), format)
        .into_dimensions()
        .map_err(|e| format!("can't read the image: {e}"))?;
    if w.max(h) <= max_px {
        return Ok(Encoded {
            media_type: media_type.into(),
            data: data.into(),
        });
    }
    let img = image::load_from_memory_with_format(&bytes, format)
        .map_err(|e| format!("can't read the image: {e}"))?
        .thumbnail(max_px, max_px);
    let (media_type, out) = if img.color().has_alpha() {
        ("image/png", encode_png(&img)?)
    } else {
        ("image/jpeg", encode_jpeg(&img, 80)?)
    };
    Ok(Encoded {
        media_type: media_type.into(),
        data: b64(&out),
    })
}

/// The image file at `path`, which a message shows, for a client: scaled
/// down to fit `max_px` square if given, else as [`prepare`] has it.
pub fn linked(path: &Path, max_px: Option<u32>) -> Result<Encoded, String> {
    let len = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if len > burrow_protocol::MAX_UPLOAD_BYTES as u64 {
        return Err(format!("{} is too large to show", path.display()));
    }
    let image = prepare(path)?;
    match max_px {
        Some(px) => thumbnail(&image.media_type, &image.data, px),
        None => Ok(image),
    }
}

/// Which image: thread, message uuid, index in the message, thumbnail size
/// (`None`: as sent).
pub type ImageKey = (String, String, u32, Option<u32>);

/// Images recently sent to clients, so scrolling back and forth over a
/// transcript doesn't re-read its session file. Bounded by total size;
/// the oldest go first.
#[derive(Default)]
pub struct ImageCache {
    map: HashMap<ImageKey, Encoded>,
    order: VecDeque<ImageKey>,
    bytes: usize,
}

impl ImageCache {
    /// Total base64 kept, at most.
    const LIMIT: usize = 24 * 1024 * 1024;

    pub fn get(&self, key: &ImageKey) -> Option<Encoded> {
        self.map.get(key).cloned()
    }

    pub fn put(&mut self, key: ImageKey, image: Encoded) {
        if image.data.len() > Self::LIMIT / 4 || self.map.contains_key(&key) {
            return;
        }
        self.bytes += image.data.len();
        self.order.push_back(key.clone());
        self.map.insert(key, image);
        while self.bytes > Self::LIMIT {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(e) = self.map.remove(&old) {
                self.bytes -= e.data.len();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage, Rgba, RgbaImage};

    fn png(w: u32, h: u32, alpha: bool) -> Vec<u8> {
        let img = if alpha {
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(w, h, Rgba([10, 20, 30, 128])))
        } else {
            DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| {
                Rgb([(x % 256) as u8, (y % 256) as u8, 7])
            }))
        };
        encode_png(&img).unwrap()
    }

    fn dims(e: &Encoded) -> (u32, u32) {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&e.data)
            .unwrap();
        image::load_from_memory(&bytes)
            .unwrap()
            .into_rgba8()
            .dimensions()
    }

    #[test]
    fn small_images_go_as_they_are() {
        let bytes = png(40, 30, false);
        let e = prepare_bytes(&bytes).unwrap();
        assert_eq!(e.media_type, "image/png");
        assert_eq!(e.data, b64(&bytes));
    }

    #[test]
    fn large_images_are_scaled_down() {
        let e = prepare_bytes(&png(4000, 1000, false)).unwrap();
        assert_eq!(e.media_type, "image/jpeg");
        assert_eq!(dims(&e), (2000, 500));
        // Transparency stays: PNG.
        let e = prepare_bytes(&png(2500, 100, true)).unwrap();
        assert_eq!(e.media_type, "image/png");
        assert_eq!(dims(&e), (2000, 80));
    }

    #[test]
    fn other_formats_are_converted() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, Rgb([1, 2, 3])));
        let mut bmp = Vec::new();
        img.write_to(&mut Cursor::new(&mut bmp), ImageFormat::Bmp)
            .unwrap();
        let e = prepare_bytes(&bmp).unwrap();
        assert_eq!(e.media_type, "image/jpeg");
        assert_eq!(dims(&e), (8, 8));
        assert!(prepare_bytes(b"not an image").is_err());
    }

    #[test]
    fn thumbnails_fit_the_box() {
        let data = b64(&png(300, 150, false));
        let t = thumbnail("image/png", &data, 120).unwrap();
        assert_eq!(t.media_type, "image/jpeg");
        assert_eq!(dims(&t), (120, 60));
        // Already small enough: the image itself.
        let t = thumbnail("image/png", &data, 400).unwrap();
        assert_eq!(t.data, data);
    }

    #[test]
    fn cache_drops_the_oldest() {
        let mut c = ImageCache::default();
        let big = "x".repeat(ImageCache::LIMIT / 5);
        for i in 0..6 {
            c.put(
                ("t".into(), format!("m{i}"), 0, None),
                Encoded {
                    media_type: "image/png".into(),
                    data: big.clone(),
                },
            );
        }
        assert!(c.get(&("t".into(), "m0".into(), 0, None)).is_none());
        assert!(c.get(&("t".into(), "m5".into(), 0, None)).is_some());
        assert!(c.bytes <= ImageCache::LIMIT);
    }
}
