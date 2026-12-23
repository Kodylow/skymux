//! Makes images small enough for a satellite link and a phone-sized column.

use super::html::Slot;
use base64::Engine;
use bytes::Bytes;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use std::io::Cursor;

pub(super) const MAX_WIDTH: u32 = 640;
const JPEG_QUALITY: u8 = 50;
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

/// `None` when the image cannot be used.
pub(super) fn shrink(content_type: &str, body: Bytes) -> Option<Image> {
    if content_type.starts_with("image/svg") {
        return (body.len() <= MAX_SVG_BYTES).then_some(Image {
            mime: "image/svg+xml",
            body,
            width: None,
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
    let smaller = if body.len() > SMALL_BYTES {
        encode_jpeg(DynamicImage::from_decoder(decoder).ok()?)?
    } else {
        Vec::new()
    };
    let (mime, body) = if smaller.is_empty() || smaller.len() >= body.len() {
        (mime, body)
    } else {
        ("image/jpeg", smaller.into())
    };
    Some(Image {
        mime,
        body,
        width: Some(width),
    })
}

fn encode_jpeg(mut img: DynamicImage) -> Option<Vec<u8>> {
    if img.width() > MAX_WIDTH {
        img = img.resize(MAX_WIDTH, u32::MAX, image::imageops::FilterType::Triangle);
    }
    if img.color().has_alpha() {
        // JPEG has no transparency, and most pages are white.
        let white = image::Rgba([255; 4]);
        let mut page = image::RgbaImage::from_pixel(img.width(), img.height(), white);
        image::imageops::overlay(&mut page, &img.to_rgba8(), 0, 0);
        img = DynamicImage::ImageRgba8(page);
    }
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
        .encode_image(&img.to_rgb8())
        .ok()?;
    Some(out)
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
    fn large_images_become_small_jpegs_that_keep_their_layout_width() {
        let original = png(1200, 300);
        let image = shrink("image/png", original.clone()).unwrap();
        assert_eq!((image.mime, image.width), ("image/jpeg", Some(1200)));
        assert!(image.body.len() * 4 < original.len());
        let sent = image::load_from_memory(&image.body).unwrap();
        assert_eq!((sent.width(), sent.height()), (640, 160));
    }

    #[test]
    fn small_and_broken_images() {
        let icon = png(8, 8);
        assert_eq!(shrink("image/png", icon.clone()).unwrap().body, icon);
        assert!(shrink("image/png", Bytes::from_static(b"not an image")).is_none());
        assert!(shrink("image/png", png(1200, 300).slice(..5000)).is_none());
        assert!(shrink("image/png", png(MAX_SIDE + 1, 1)).is_none());
        assert!(shrink("image/svg+xml", vec![b' '; MAX_SVG_BYTES + 1].into()).is_none());
    }
}
