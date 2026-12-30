//! Makes images small enough for a satellite link and a phone-sized column.

use super::html::Slot;
use super::sources::MAX_WIDTH;
use base64::Engine;
use bytes::Bytes;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use std::io::Cursor;

/// WebP at 45 looks as good as JPEG at 50 and takes about half the bytes.
const QUALITY: f32 = 45.0;
/// Effort from 0 to 6. The default, 4, takes three times as long to save 6% of the bytes, which
/// makes pages later on a fast link.
const METHOD: i32 = 2;
const PREVIEW_WIDTH: u32 = 160;
const PREVIEW_QUALITY: f32 = 30.0;
/// A preview is worth sending only when the image is this many times larger.
const PREVIEW_GAIN: usize = 4;
/// Images already this small are sent untouched.
const SMALL_BYTES: usize = 4 * 1024;
const MAX_SVG_BYTES: usize = 64 * 1024;
/// Bounds what a small file that unpacks to a huge picture can use.
const MAX_SIDE: u32 = 8192;
const MAX_DECODED_BYTES: u64 = 96 * 1024 * 1024;

pub(super) struct Image {
    mime: &'static str,
    body: Bytes,
    /// Width of the original, which the page's layout expects. `None` for SVG.
    width: Option<u32>,
}

impl Image {
    /// What a browser that asked for this image alone gets.
    pub(super) fn into_answer(self) -> Vec<u8> {
        [self.mime.as_bytes(), b"\n", &self.body].concat()
    }

    /// The style that shows this image in the `slot`.
    pub(super) fn into_style(self, slot: &Slot) -> String {
        let data = base64::engine::general_purpose::STANDARD.encode(&self.body);
        let url = format!("url(data:{};base64,{data})", self.mime);
        let id = slot.id();
        let mut style = String::from("<style>");
        if slot.background {
            style += &format!(".skymux-b{id}{{background-image:{url}}}");
        }
        if !slot.content {
            return style + "</style>";
        }
        // `:where` lets any rule of the page's own set the size instead.
        let size = self.width.map_or(String::new(), |w| {
            format!(":where(.skymux-i{id}:not([width])){{width:{w}px}}")
        });
        style + &format!("{size}.skymux-i{id}{{content:{url}}}</style>")
    }
}

/// Whether to also encode a small blurry preview alongside the full image.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Preview {
    Include,
    Skip,
}

pub(super) struct Shrunk {
    pub(super) preview: Option<Image>,
    pub(super) full: Image,
}

/// `None` when the image cannot be used.
pub(super) fn shrink(content_type: &str, body: Bytes, want_preview: Preview) -> Option<Shrunk> {
    if content_type.starts_with("image/svg") {
        let full = Image {
            mime: "image/svg+xml",
            body,
            width: None,
        };
        return (full.body.len() <= MAX_SVG_BYTES).then_some(Shrunk {
            preview: None,
            full,
        });
    }
    let mut reader = ImageReader::new(Cursor::new(body.clone()))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let mime = reader.format()?.to_mime_type();
    let decoder = reader.into_decoder().ok()?;
    let width = decoder.dimensions().0;
    let image = |mime, body| Image {
        mime,
        body,
        width: Some(width),
    };
    if body.len() <= SMALL_BYTES {
        return Some(Shrunk {
            preview: None,
            full: image(mime, body),
        });
    }
    let fitted = fit(DynamicImage::from_decoder(decoder).ok()?, MAX_WIDTH);
    let smaller = encode(&fitted, QUALITY)?;
    let full = if smaller.len() < body.len() {
        image("image/webp", smaller)
    } else {
        image(mime, body)
    };
    let preview = match want_preview {
        Preview::Include => {
            let preview = encode(&fit(fitted, PREVIEW_WIDTH), PREVIEW_QUALITY)?;
            let is_worth_it = preview.len() * PREVIEW_GAIN <= full.body.len();
            is_worth_it.then(|| image("image/webp", preview))
        }
        Preview::Skip => None,
    };
    Some(Shrunk { preview, full })
}

fn fit(img: DynamicImage, max_width: u32) -> DynamicImage {
    if img.width() <= max_width {
        return img;
    }
    img.resize(max_width, u32::MAX, image::imageops::FilterType::Triangle)
}

fn encode(img: &DynamicImage, quality: f32) -> Option<Bytes> {
    let mut config = webp::WebPConfig::new().ok()?;
    config.quality = quality;
    config.method = METHOD;
    let (width, height) = (img.width(), img.height());
    let encoded = if img.color().has_alpha() {
        webp::Encoder::from_rgba(&img.to_rgba8(), width, height).encode_advanced(&config)
    } else {
        webp::Encoder::from_rgb(&img.to_rgb8(), width, height).encode_advanced(&config)
    };
    Some(Bytes::copy_from_slice(&encoded.ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Bytes {
        let img = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x * y) as u8, (x ^ y) as u8, (x + y) as u8])
        });
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner().into()
    }

    #[test]
    fn large_images_become_small_and_keep_their_layout_width() {
        let original = png(1200, 300);
        let sent = shrink("image/png", original.clone(), Preview::Include).unwrap();
        let size = |image: &Image| {
            assert_eq!((image.mime, image.width), ("image/webp", Some(1200)));
            let image = image::load_from_memory(&image.body).unwrap();
            (image.width(), image.height())
        };
        assert!(sent.full.body.len() * 4 < original.len());
        assert_eq!(size(&sent.full), (640, 160));
        assert_eq!(size(&sent.preview.unwrap()), (160, 40));

        let without_preview = shrink("image/png", original, Preview::Skip).unwrap();
        assert!(without_preview.preview.is_none());
        assert_eq!(without_preview.full.body, sent.full.body);
    }

    #[test]
    fn transparent_images_stay_transparent() {
        let img = image::RgbaImage::from_fn(300, 300, |x, y| {
            image::Rgba([
                (x * y) as u8,
                x as u8,
                y as u8,
                if x < 150 { 0 } else { 255 },
            ])
        });
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        let sent = shrink("image/png", out.into_inner().into(), Preview::Include).unwrap();
        let sent = image::load_from_memory(&sent.full.body).unwrap().to_rgba8();
        assert_eq!(
            (sent.get_pixel(20, 20)[3], sent.get_pixel(280, 20)[3]),
            (0, 255)
        );
    }

    #[test]
    fn small_and_broken_images() {
        let icon = png(8, 8);
        let sent = shrink("image/png", icon.clone(), Preview::Include).unwrap();
        assert!(sent.full.body == icon && sent.preview.is_none());
        assert!(shrink(
            "image/png",
            Bytes::from_static(b"not an image"),
            Preview::Include
        )
        .is_none());
        assert!(shrink("image/png", png(1200, 300).slice(..5000), Preview::Include).is_none());
        assert!(shrink("image/png", png(MAX_SIDE + 1, 1), Preview::Include).is_none());
        assert!(shrink(
            "image/svg+xml",
            vec![b' '; MAX_SVG_BYTES + 1].into(),
            Preview::Include
        )
        .is_none());
    }
}
