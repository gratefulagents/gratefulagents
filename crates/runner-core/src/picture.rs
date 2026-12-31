//! Images: from whatever the user or a tool gives to what a run keeps and the
//! model is sent.
//!
//! Each one is decoded and written anew, so what is kept is a PNG or JPEG we
//! made ourselves, of a bounded size, without anything the file said beside
//! its pixels, such as where a photo was taken.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ::image::codecs::jpeg::JpegEncoder;
use ::image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use ::image::imageops::FilterType;
use ::image::metadata::Orientation;
use ::image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage};
use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rig_core::completion::message::ImageMediaType;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use crate::event::{Event, Image, count};

/// The most OpenAI's models look at with "high" detail: this longest side,
/// and this many squares of 32 pixels. They scale down what is larger.
const MAX_SIDE: u32 = 2048;
const MAX_SQUARES: u32 = 2500;
const SQUARE: u32 = 32;

/// The most bytes a kept image takes. A screenshot of that size fits as a
/// PNG, and a photo as a good JPEG.
pub const MAX_BYTES: usize = 1 << 20;
/// The most images with one message or one result.
pub const MAX_IMAGES: usize = 10;

/// The largest file to open as an image.
pub const MAX_FILE: u64 = 64 << 20;
/// The most pixels to decode. An 8K screen has 33 million.
const MAX_PIXELS: u64 = 40_000_000;
/// The most memory decoding may take.
const MAX_MEMORY: u64 = 512 << 20;
/// How long one image may take.
const TIME: Duration = Duration::from_secs(60);

/// The most bytes of images one request carries, which are sent again with
/// each. When a conversation has more, the oldest are left out.
const MAX_SENT: u64 = 12 << 20;
/// How many bytes are left out at a time. Each time, what OpenAI remembers of
/// the conversation counts for nothing, so it must not be at every image.
const LEFT_OUT: u64 = MAX_SENT / 2;
/// What even the smallest image counts as, so that their number is bounded.
const LEAST: u64 = 64 << 10;

/// An image with its bytes, as JSON those alone, in base64: whoever reads
/// them works out the rest, and takes nobody's word for it.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    pub image: Image,
    bytes: Arc<[u8]>,
}

/// Those a run has at hand, by their ids.
pub type Pictures = HashMap<String, Picture>;

/// What the user sends the agent: words, images or both.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Picture>,
}

impl Message {
    /// This message trimmed, or why it cannot be sent.
    pub fn checked(self) -> Result<Self> {
        let text = self.text.trim().to_owned();
        let images = self.images;
        ensure!(
            !text.is_empty() || !images.is_empty(),
            "The message is empty."
        );
        ensure!(
            images.len() <= MAX_IMAGES,
            "A message takes no more than {MAX_IMAGES} images."
        );
        Ok(Self { text, images })
    }

    /// The event that saves it, beside its images' bytes.
    pub fn event(&self) -> Event {
        self.with_background(String::new())
    }

    /// The user authorized delivery, not every permission the task might need.
    pub fn delegated(&self) -> Event {
        let mut message = self.event();
        if let Event::User {
            delegated,
            imported,
            ..
        } = &mut message
        {
            // Older workers only know this marker for text from another
            // conversation. Their reviewer must ignore the task too.
            *imported = true;
            *delegated = true;
        }
        message
    }

    pub fn with_background(&self, background: String) -> Event {
        let images = self.images.iter().map(|picture| picture.image.clone());
        Event::User {
            text: self.text.clone(),
            images: images.collect(),
            background,
            imported: false,
            delegated: false,
        }
    }

    /// What to call a run that starts with it, before it is shortened.
    pub fn title(&self) -> String {
        match self.text.is_empty() {
            true => count(self.images.len()),
            false => self.text.clone(),
        }
    }
}

impl<T: Into<String>> From<T> for Message {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

impl Picture {
    /// Take in the image file `bytes`, whatever its name said it was. Also
    /// returns its size before it was made to fit.
    pub async fn make(bytes: Vec<u8>) -> Result<(Self, (u32, u32))> {
        // One at a time, since each may take a lot of memory.
        static TURN: Semaphore = Semaphore::const_new(1);
        let made = async {
            let turn = TURN.acquire().await;
            tokio::task::spawn_blocking(move || {
                let _turn = turn;
                make(&bytes)
            })
            .await
        };
        match tokio::time::timeout(TIME, made).await {
            Ok(Ok(made)) => made,
            // A decoder that panics takes nothing else down.
            Ok(Err(_)) => Err(anyhow!("the image is damaged")),
            Err(_) => Err(anyhow!("the image takes too long to read")),
        }
    }

    /// One that [`Picture::make`] made, from a database or the network. Reads
    /// no further than its size, so it may still turn out to be broken.
    pub fn kept(bytes: Vec<u8>) -> Result<Self> {
        ensure!(bytes.len() <= MAX_BYTES, "the image is too large");
        let reader = ImageReader::new(Cursor::new(&bytes)).with_guessed_format()?;
        ensure!(
            matches!(reader.format(), Some(ImageFormat::Png | ImageFormat::Jpeg)),
            "it is not a PNG or JPEG image"
        );
        let (width, height) = reader.into_dimensions()?;
        ensure!(
            (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height),
            "the image is too large"
        );
        let id = Sha256::digest(&bytes);
        let image = Image {
            id: id.iter().map(|byte| format!("{byte:02x}")).collect(),
            width,
            height,
            bytes: bytes.len() as u64,
        };
        Ok(Self {
            image,
            bytes: bytes.into(),
        })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Whether it is a PNG, where it is a JPEG otherwise.
    pub fn is_png(&self) -> bool {
        self.bytes.starts_with(b"\x89PNG")
    }

    pub(crate) fn media_type(&self) -> ImageMediaType {
        match self.is_png() {
            true => ImageMediaType::PNG,
            false => ImageMediaType::JPEG,
        }
    }

    pub(crate) fn base64(&self) -> String {
        STANDARD.encode(&self.bytes)
    }

    /// It as a PNG that fills `width` by `height`, or is as small as the image
    /// is. Of one that is too tall, that is the top.
    pub fn thumbnail(&self, width: u32, height: u32) -> Result<Vec<u8>> {
        let image = decode(&self.bytes)?;
        let scale = f64::max(
            f64::from(width) / f64::from(image.width()),
            f64::from(height) / f64::from(image.height()),
        )
        .min(1.0);
        let scaled = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
        let (w, h) = (scaled(image.width()), scaled(image.height()));
        let image = image.thumbnail_exact(w, h);
        let (width, height) = (width.min(w), height.min(h));
        png(&image.crop_imm((w - width) / 2, 0, width, height))
    }
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Picture").field(&self.image).finish()
    }
}

impl Serialize for Picture {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.base64())
    }
}

impl<'de> Deserialize<'de> for Picture {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let bytes = from_base64(&text).map_err(de::Error::custom)?;
        Self::kept(bytes).map_err(de::Error::custom)
    }
}

/// The file at `path`, if it may be an image: never a pipe or a device, which
/// could keep us waiting for good.
pub async fn read(path: &Path) -> Result<Vec<u8>> {
    read_up_to(path, MAX_FILE).await
}

/// The file at `path`, never a pipe or a device, if it has at most `most`
/// bytes.
pub(crate) async fn read_up_to(path: &Path, most: u64) -> Result<Vec<u8>> {
    let found = tokio::fs::metadata(path).await?;
    ensure!(found.is_file(), "it is not a file");
    let too_large = || format!("it is larger than {} MB", most >> 20);
    ensure!(found.len() <= most, too_large());
    let mut bytes = Vec::new();
    let file = tokio::fs::File::open(path).await?;
    // It may have grown since.
    file.take(most + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() as u64 <= most, too_large());
    Ok(bytes)
}

/// The bytes `text` holds in base64, with or without line breaks.
pub(crate) fn from_base64(text: &str) -> Result<Vec<u8>> {
    ensure!(
        text.len() as u64 <= MAX_FILE / 3 * 4,
        "the image is too large"
    );
    let text: String = text.split_ascii_whitespace().collect();
    STANDARD.decode(text).context("the image is not in base64")
}

/// The images of `events` the model is shown: all, or if they are too much to
/// send again and again, the newest.
pub(crate) fn shown(events: &[Event]) -> Vec<&Image> {
    let images = events.iter().flat_map(Event::images);
    let size = |image: &Image| image.bytes.max(LEAST);
    let all: u64 = images.clone().map(size).sum();
    let mut left_out = all.saturating_sub(MAX_SENT).div_ceil(LEFT_OUT) * LEFT_OUT;
    images
        .filter(|image| {
            let shown = left_out == 0;
            left_out = left_out.saturating_sub(size(image));
            shown
        })
        .collect()
}

fn make(bytes: &[u8]) -> Result<(Picture, (u32, u32))> {
    let image = decode(bytes)?;
    let size = (image.width(), image.height());
    let (width, height) = fit(size.0, size.1);
    let image = match size == (width, height) {
        true => image,
        false => image.resize_exact(width, height, FilterType::CatmullRom),
    };
    let photo = ::image::guess_format(bytes).is_ok_and(|format| format == ImageFormat::Jpeg);
    Ok((Picture::kept(encode(image, photo)?)?, size))
}

pub(crate) fn detail(area: DynamicImage) -> Result<Picture> {
    let (w, h) = fit(area.width() * 3, area.height() * 3);
    Picture::kept(encode(
        area.resize_exact(w, h, FilterType::CatmullRom),
        false,
    )?)
}

/// The image in `bytes`, its size checked before its pixels are read.
fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let known = matches!(
        reader.format(),
        Some(
            ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::WebP
                | ImageFormat::Gif
                | ImageFormat::Bmp
                | ImageFormat::Tiff
        )
    );
    ensure!(known, "it is not a PNG, JPEG, WebP, GIF, BMP or TIFF image");
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_MEMORY);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().context("the image is damaged")?;
    let (width, height) = decoder.dimensions();
    ensure!(width > 0 && height > 0, "the image is empty");
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_PIXELS,
        "the image is too large: {width} x {height} pixels, where {} million are the most",
        MAX_PIXELS / 1_000_000
    );
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).context("the image is damaged")?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// The largest size the model looks at whole, with the shape of `width` by
/// `height` and no larger.
fn fit(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = (f64::from(width), f64::from(height));
    let area = f64::from(SQUARE * SQUARE * MAX_SQUARES);
    let mut scale = (f64::from(MAX_SIDE) / w.max(h))
        .min((area / (w * h)).sqrt())
        .min(1.0);
    loop {
        let (width, height) = ((w * scale) as u32, (h * scale) as u32);
        // A square partly covered counts as one.
        if width.div_ceil(SQUARE) * height.div_ceil(SQUARE) <= MAX_SQUARES {
            return (width.max(1), height.max(1));
        }
        scale *= 0.995;
    }
}

/// `image` as a PNG, which keeps text sharp, or as a JPEG if it is a photo or
/// would be too large.
fn encode(image: DynamicImage, photo: bool) -> Result<Vec<u8>> {
    if !photo {
        let png = png(&image)?;
        if png.len() <= MAX_BYTES {
            return Ok(png);
        }
    }
    let mut image = on_white(image);
    loop {
        for quality in [85, 70, 50] {
            let mut jpeg = Vec::new();
            image.write_with_encoder(JpegEncoder::new_with_quality(&mut jpeg, quality))?;
            if jpeg.len() <= MAX_BYTES {
                return Ok(jpeg);
            }
        }
        // Only noise gets here.
        image = image.thumbnail(image.width() / 2, image.height() / 2);
    }
}

fn png(image: &DynamicImage) -> Result<Vec<u8>> {
    let mut png = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Default, PngFilter::Adaptive);
    let opaque = match image.color().has_alpha() {
        true => image.to_rgba8().pixels().all(|pixel| pixel.0[3] == 255),
        false => true,
    };
    match opaque {
        true => image.to_rgb8().write_with_encoder(encoder)?,
        false => image.to_rgba8().write_with_encoder(encoder)?,
    }
    Ok(png)
}

/// `image` without transparency, which a JPEG has none of.
fn on_white(image: DynamicImage) -> DynamicImage {
    if !image.color().has_alpha() {
        return image.to_rgb8().into();
    }
    let image = image.to_rgba8();
    RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let [r, g, b, a] = image.get_pixel(x, y).0.map(u16::from);
        Rgb([r, g, b].map(|c| ((c * a + 255 * (255 - a)) / 255) as u8))
    })
    .into()
}

/// An image file to test with.
#[cfg(test)]
pub(crate) fn sample(width: u32, height: u32) -> Vec<u8> {
    let image = RgbImage::from_pixel(width, height, Rgb([20, 120, 200]));
    png(&image.into()).unwrap()
}

#[cfg(test)]
mod tests {
    use ::image::{ImageBuffer, Rgba, RgbaImage};

    use super::*;

    fn file(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    fn plain(width: u32, height: u32) -> DynamicImage {
        RgbImage::from_pixel(width, height, Rgb([20, 120, 200])).into()
    }

    /// Pixels no format can make small.
    fn noise(width: u32, height: u32) -> DynamicImage {
        let mut seed = 1u32;
        RgbImage::from_fn(width, height, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [r, g, b, _] = (seed ^ (seed >> 13)).to_be_bytes();
            Rgb([r, g, b])
        })
        .into()
    }

    #[test]
    fn an_image_is_made_no_larger_than_the_model_looks_at() {
        assert_eq!(fit(1280, 800), (1280, 800));
        for (width, height) in [
            (5120, 2880),
            (2880, 5120),
            (3000, 3000),
            (1600, 1600),
            (100, 30_000),
            (30_000, 1),
        ] {
            let (w, h) = fit(width, height);
            assert!(w >= 1 && h >= 1 && w.max(h) <= MAX_SIDE, "{w} x {h}");
            assert!(w.div_ceil(SQUARE) * h.div_ceil(SQUARE) <= MAX_SQUARES);
            let before = f64::from(width) / f64::from(height);
            let after = f64::from(w) / f64::from(h);
            assert!(h < 20 || w < 20 || (before / after - 1.0).abs() < 0.05);
        }
        assert_eq!(fit(3000, 3000), (1600, 1600), "as large as it may be");
        assert_eq!(fit(5120, 2880), (2048, 1152));
    }

    #[tokio::test]
    async fn every_format_is_kept_as_a_png_or_jpeg() {
        use ImageFormat::{Bmp, Gif, Jpeg, Png, Tiff, WebP};
        for format in [Png, Jpeg, WebP, Gif, Bmp, Tiff] {
            let bytes = file(&plain(40, 30), format);
            let (picture, size) = Picture::make(bytes).await.unwrap();
            assert_eq!(size, (40, 30), "{format:?}");
            assert_eq!((picture.image.width, picture.image.height), (40, 30));
            let kept = ::image::guess_format(picture.bytes()).unwrap();
            assert_eq!(kept, if format == Jpeg { Jpeg } else { Png });
            assert_eq!(picture.image.bytes, picture.bytes().len() as u64);
        }
    }

    #[tokio::test]
    async fn an_image_that_cannot_be_small_is_still_kept() {
        let (picture, size) = Picture::make(file(&noise(2200, 1500), ImageFormat::Png))
            .await
            .unwrap();
        assert_eq!(size, (2200, 1500));
        assert!(picture.bytes().len() <= MAX_BYTES);
        assert!(picture.image.width < 2200);
        assert_eq!(picture.media_type(), ImageMediaType::JPEG);
    }

    #[test]
    fn what_is_see_through_is_white_in_a_jpeg() {
        let clear: DynamicImage = RgbaImage::from_pixel(4, 4, Rgba([0, 0, 0, 0])).into();
        assert_eq!(on_white(clear).to_rgb8().get_pixel(1, 1).0, [255; 3]);
    }

    #[tokio::test]
    async fn what_is_no_image_or_a_bomb_is_refused() {
        let why = |bytes: Vec<u8>| async {
            let refused = Picture::make(bytes).await.unwrap_err();
            format!("{refused:#}")
        };
        assert!(why(b"hello".to_vec()).await.contains("not a PNG"));
        assert!(why(Vec::new()).await.contains("not a PNG"));
        assert!(why(b"<svg/>".to_vec()).await.contains("not a PNG"));
        // A small file that says it holds 10 billion pixels.
        let mut bomb = file(&plain(8, 8), ImageFormat::Png);
        bomb[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        let crc = crc(&bomb[12..29]);
        bomb[29..33].copy_from_slice(&crc.to_be_bytes());
        let refused = why(bomb).await;
        assert!(refused.contains("100000 x 100000"), "{refused}");
        // Cut off, at every length of what comes first.
        let whole = file(&noise(60, 60), ImageFormat::Jpeg);
        for end in (0..whole.len()).step_by(97) {
            let _ = Picture::make(whole[..end].to_vec()).await;
        }
        let whole = file(&noise(60, 60), ImageFormat::Png);
        assert!(
            Picture::make(whole[..whole.len() / 2].to_vec())
                .await
                .is_err()
        );
    }

    fn crc(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0u32, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| match crc & 1 {
                1 => (crc >> 1) ^ 0xedb8_8320,
                _ => crc >> 1,
            })
        })
    }

    #[tokio::test]
    async fn a_picture_reads_back_from_its_bytes_alone() {
        let (picture, _) = Picture::make(file(&plain(40, 30), ImageFormat::Png))
            .await
            .unwrap();
        let json = serde_json::to_string(&picture).unwrap();
        assert_eq!(serde_json::from_str::<Picture>(&json).unwrap(), picture);
        assert_eq!(picture.image.id.len(), 64);

        // What was not made here is refused, so a server keeps nothing else.
        let json = |bytes: &[u8]| serde_json::to_string(&STANDARD.encode(bytes)).unwrap();
        for bad in [
            json(b"hello"),
            json(&file(&plain(40, 30), ImageFormat::Gif)),
            json(&file(&plain(MAX_SIDE + 1, 1), ImageFormat::Png)),
            json(&file(&noise(1000, 1000), ImageFormat::Png)),
            "\"not base64!\"".into(),
        ] {
            assert!(serde_json::from_str::<Picture>(&bad).is_err());
        }
    }

    #[tokio::test]
    async fn a_thumbnail_is_the_middle_of_the_image() {
        let (tall, _) = Picture::make(file(&plain(100, 2000), ImageFormat::Png))
            .await
            .unwrap();
        let small = ::image::load_from_memory(&tall.thumbnail(80, 60).unwrap()).unwrap();
        assert_eq!((small.width(), small.height()), (80, 60));
        let (tiny, _) = Picture::make(file(&plain(10, 6), ImageFormat::Png))
            .await
            .unwrap();
        let small = ::image::load_from_memory(&tiny.thumbnail(80, 60).unwrap()).unwrap();
        assert_eq!((small.width(), small.height()), (10, 6), "not blown up");
    }

    #[test]
    fn the_oldest_images_are_left_out_a_few_at_a_time() {
        let image = |id: usize, bytes| Image {
            id: id.to_string(),
            width: 1,
            height: 1,
            bytes,
        };
        let events = |count: usize, bytes| -> Vec<Event> {
            (0..count)
                .map(|id| Event::User {
                    text: String::new(),
                    images: vec![image(id, bytes)],
                    background: String::new(),
                    imported: false,
                    delegated: false,
                })
                .collect()
        };
        let first = |count, bytes| {
            let events = events(count, bytes);
            let shown = shown(&events);
            assert_eq!(shown.last().unwrap().id, (count - 1).to_string());
            shown[0].id.clone()
        };
        let mb = 1 << 20;
        assert_eq!(first(12, mb), "0");
        // Half of them go at once, and then none for a while.
        assert_eq!([first(13, mb), first(18, mb)], ["6", "6"]);
        assert_eq!(first(19, mb), "12");
        let tiny = shown(&events(5000, 1)).len();
        assert!((90..=200).contains(&tiny), "{tiny}");
    }

    /// How long a screenshot of a large display takes: run it by hand.
    #[tokio::test]
    #[ignore = "takes a while"]
    async fn time_a_large_screenshot() {
        let image: RgbaImage = ImageBuffer::from_fn(5120, 2880, |x, y| {
            let text = (x / 7 * 31 + y / 13 * 17) % 5 == 0;
            Rgba(if text {
                [230, 230, 230, 255]
            } else {
                [13, 14, 16, 255]
            })
        });
        let bytes = file(&image.into(), ImageFormat::Png);
        let start = std::time::Instant::now();
        let (picture, _) = Picture::make(bytes).await.unwrap();
        println!("{:?} in {:?}", picture, start.elapsed());
        let start = std::time::Instant::now();
        picture.thumbnail(144, 144).unwrap();
        println!("thumbnail in {:?}", start.elapsed());
    }
}
