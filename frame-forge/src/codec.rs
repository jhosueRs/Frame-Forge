//! Reading and writing animated GIF / APNG / WebP files.

use anyhow::{anyhow, bail, Context, Result};
use image::codecs::gif::{GifDecoder, GifEncoder, Repeat};
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, Delay, ImageFormat, RgbaImage};
use std::io::{BufWriter, Cursor};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// One frame of an animation. Pixel data is shared (`Arc`) so undo snapshots are cheap.
#[derive(Clone)]
pub struct AnimFrame {
    /// Identifies the pixel data (used for texture caching). Clones share the id.
    pub id: u64,
    pub img: Arc<RgbaImage>,
    pub delay_ms: u32,
}

impl AnimFrame {
    pub fn new(img: RgbaImage, delay_ms: u32) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            img: Arc::new(img),
            delay_ms,
        }
    }

    /// Same timing, new pixels.
    pub fn with_image(&self, img: RgbaImage) -> Self {
        Self::new(img, self.delay_ms)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Gif,
    Apng,
    WebP,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Gif => "GIF",
            Format::Apng => "APNG",
            Format::WebP => "WebP",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Format::Gif => "gif",
            Format::Apng => "png",
            Format::WebP => "webp",
        }
    }
    pub fn from_path(path: &Path) -> Option<Format> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "gif" => Some(Format::Gif),
            "png" | "apng" => Some(Format::Apng),
            "webp" => Some(Format::WebP),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct SaveOptions {
    pub format: Format,
    /// 0 = loop forever.
    pub loops: u16,
    /// GIF palette quantiser speed, 1 (best quality) ..= 30 (fastest).
    pub gif_speed: i32,
    pub webp_lossless: bool,
    /// 0..=100
    pub webp_quality: f32,
}

impl Default for SaveOptions {
    fn default() -> Self {
        Self {
            format: Format::Gif,
            loops: 0,
            gif_speed: 10,
            webp_lossless: false,
            webp_quality: 85.0,
        }
    }
}

fn delay_to_ms(d: Delay) -> u32 {
    let (n, den) = d.numer_denom_ms();
    let ms = (n as f64 / den.max(1) as f64).round() as u32;
    // Browsers treat very small delays as 100 ms; mirror that so preview matches reality.
    if ms <= 10 {
        100
    } else {
        ms
    }
}

fn from_raw(frames: Vec<image::Frame>) -> Vec<AnimFrame> {
    frames
        .into_iter()
        .map(|f| {
            let ms = delay_to_ms(f.delay());
            AnimFrame::new(f.into_buffer(), ms)
        })
        .collect()
}

fn single(bytes: &[u8]) -> Result<Vec<AnimFrame>> {
    let img = image::load_from_memory(bytes)?.to_rgba8();
    Ok(vec![AnimFrame::new(img, 100)])
}

pub fn load(path: &Path) -> Result<Vec<AnimFrame>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let fmt = image::guess_format(&bytes).context("unrecognised image format")?;
    let raw = match fmt {
        ImageFormat::Gif => GifDecoder::new(Cursor::new(&bytes[..]))?
            .into_frames()
            .collect_frames()?,
        ImageFormat::Png => {
            let dec = PngDecoder::new(Cursor::new(&bytes[..]))?;
            if dec.is_apng()? {
                dec.apng()?.into_frames().collect_frames()?
            } else {
                return single(&bytes);
            }
        }
        ImageFormat::WebP => {
            let dec = WebPDecoder::new(Cursor::new(&bytes[..]))?;
            if dec.has_animation() {
                dec.into_frames().collect_frames()?
            } else {
                return single(&bytes);
            }
        }
        _ => return single(&bytes),
    };
    let mut frames = from_raw(raw);
    if frames.is_empty() {
        bail!("file contains no frames");
    }
    // Every format we write requires a uniform canvas.
    let (w, h) = frames[0].img.dimensions();
    for f in frames.iter_mut() {
        if f.img.dimensions() != (w, h) {
            let r = image::imageops::resize(&*f.img, w, h, image::imageops::FilterType::Triangle);
            *f = f.with_image(r);
        }
    }
    Ok(frames)
}

pub fn save(path: &Path, frames: &[AnimFrame], opts: &SaveOptions) -> Result<()> {
    if frames.is_empty() {
        bail!("nothing to save");
    }
    match opts.format {
        Format::Gif => save_gif(path, frames, opts),
        Format::Apng => save_apng(path, frames, opts),
        Format::WebP => save_webp(path, frames, opts),
    }
}

fn save_gif(path: &Path, frames: &[AnimFrame], opts: &SaveOptions) -> Result<()> {
    let file = BufWriter::new(std::fs::File::create(path)?);
    let mut enc = GifEncoder::new_with_speed(file, opts.gif_speed.clamp(1, 30));
    enc.set_repeat(if opts.loops == 0 {
        Repeat::Infinite
    } else {
        Repeat::Finite(opts.loops)
    })?;
    let iter = frames.iter().map(|f| {
        image::Frame::from_parts(
            (*f.img).clone(),
            0,
            0,
            Delay::from_numer_denom_ms(f.delay_ms.max(10), 1),
        )
    });
    enc.encode_frames(iter)?;
    Ok(())
}

fn save_apng(path: &Path, frames: &[AnimFrame], opts: &SaveOptions) -> Result<()> {
    let (w, h) = frames[0].img.dimensions();
    let file = BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Best);
    enc.set_animated(frames.len() as u32, opts.loops as u32)?;
    let mut writer = enc.write_header()?;
    for f in frames {
        writer.set_frame_delay(f.delay_ms.clamp(1, 65535) as u16, 1000)?;
        writer.write_image_data(f.img.as_raw())?;
    }
    writer.finish()?;
    Ok(())
}

fn save_webp(path: &Path, frames: &[AnimFrame], opts: &SaveOptions) -> Result<()> {
    use webp_animation::prelude::*;
    use webp_animation::AnimParams;
    let (w, h) = frames[0].img.dimensions();
    let encoding_type = if opts.webp_lossless {
        EncodingType::Lossless
    } else {
        EncodingType::Lossy(LossyEncodingConfig::default())
    };
    let options = EncoderOptions {
        anim_params: AnimParams {
            loop_count: opts.loops as i32,
        },
        encoding_config: Some(EncodingConfig {
            encoding_type,
            quality: opts.webp_quality.clamp(0.0, 100.0),
            method: 4,
        }),
        ..Default::default()
    };
    let mut enc =
        Encoder::new_with_options((w, h), options).map_err(|e| anyhow!("webp encoder: {e}"))?;
    let mut t: i32 = 0;
    for f in frames {
        enc.add_frame(f.img.as_raw(), t)
            .map_err(|e| anyhow!("webp frame: {e}"))?;
        t += f.delay_ms.max(1) as i32;
    }
    let data = enc.finalize(t).map_err(|e| anyhow!("webp finalize: {e}"))?;
    std::fs::write(path, &*data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<AnimFrame> {
        (0..5u8)
            .map(|i| {
                let img = RgbaImage::from_fn(32, 24, |x, y| {
                    image::Rgba([(x as u8).wrapping_mul(8), (y as u8).wrapping_mul(10), i * 50, 255])
                });
                AnimFrame::new(img, 50 + i as u32 * 20)
            })
            .collect()
    }

    fn roundtrip(format: Format, lossless: bool) {
        let dir = std::env::temp_dir().join(format!("ff-test-{:?}-{lossless}", format));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("a.{}", format.extension()));
        let src = sample();
        let opts = SaveOptions { format, webp_lossless: lossless, ..Default::default() };
        save(&path, &src, &opts).unwrap();
        let back = load(&path).unwrap();
        assert_eq!(back.len(), src.len(), "{format:?} frame count");
        assert_eq!(back[0].img.dimensions(), (32, 24));
        for (a, b) in src.iter().zip(&back) {
            assert!((a.delay_ms as i64 - b.delay_ms as i64).abs() <= 10, "{format:?} delay {} vs {}", a.delay_ms, b.delay_ms);
        }
        if format == Format::Apng || (format == Format::WebP && lossless) {
            assert_eq!(src[2].img.as_raw(), back[2].img.as_raw(), "{format:?} must be lossless");
        }
    }

    #[test]
    fn gif_roundtrip() { roundtrip(Format::Gif, false); }
    #[test]
    fn apng_roundtrip() { roundtrip(Format::Apng, false); }
    #[test]
    fn webp_lossless_roundtrip() { roundtrip(Format::WebP, true); }
    #[test]
    fn webp_lossy_roundtrip() { roundtrip(Format::WebP, false); }
}
