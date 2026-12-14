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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ApngLevel {
    Fast,
    Balanced,
    Best,
}

impl ApngLevel {
    pub const ALL: [ApngLevel; 3] = [ApngLevel::Fast, ApngLevel::Balanced, ApngLevel::Best];
    pub fn label(self) -> &'static str {
        match self {
            ApngLevel::Fast => "Fast (larger file)",
            ApngLevel::Balanced => "Balanced",
            ApngLevel::Best => "Best (smallest, slowest)",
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
    /// GIF: store only changed regions and share one palette (much smaller files).
    /// When false, every frame is stored whole with its own palette (the original behaviour).
    pub gif_optimize: bool,
    /// GIF (optimized mode): palette size, 8..=255.
    pub gif_colors: u16,
    /// GIF (optimized mode): pixels that moved less than this colour distance are kept
    /// from the previous frame. 0 = off, up to 100.
    pub gif_lossy: u8,
    pub apng_level: ApngLevel,
    /// WebP encoder effort 0 (fast) ..= 6 (slow, smaller).
    pub webp_method: u8,
}

impl Default for SaveOptions {
    fn default() -> Self {
        Self {
            format: Format::Gif,
            loops: 0,
            gif_speed: 10,
            webp_lossless: false,
            webp_quality: 85.0,
            gif_optimize: true,
            gif_colors: 255,
            gif_lossy: 0,
            apng_level: ApngLevel::Best,
            webp_method: 4,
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

/// Save one frame as a still image; the format comes from the extension
/// (png, webp [lossless], gif, jpg/jpeg). Returns the file size in bytes.
pub fn save_still(path: &Path, img: &RgbaImage) -> Result<u64> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    if ext == "jpg" || ext == "jpeg" {
        // JPEG has no alpha: flatten onto white.
        let mut rgb = image::RgbImage::new(img.width(), img.height());
        for (o, p) in rgb.pixels_mut().zip(img.pixels()) {
            let a = p[3] as u32;
            let mix = |c: u8| ((c as u32 * a + 255 * (255 - a)) / 255) as u8;
            *o = image::Rgb([mix(p[0]), mix(p[1]), mix(p[2])]);
        }
        rgb.save_with_format(path, ImageFormat::Jpeg)?;
    } else {
        img.save(path)?;
    }
    Ok(std::fs::metadata(path)?.len())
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

fn gif_repeat(loops: u16) -> gif::Repeat {
    if loops == 0 {
        gif::Repeat::Infinite
    } else {
        gif::Repeat::Finite(loops)
    }
}

fn save_gif(path: &Path, frames: &[AnimFrame], opts: &SaveOptions) -> Result<()> {
    if opts.gif_optimize {
        save_gif_optimized(path, frames, opts)
    } else {
        save_gif_simple(path, frames, opts)
    }
}

/// Every frame is stored whole with its own palette (best colours, biggest files).
fn save_gif_simple(path: &Path, frames: &[AnimFrame], opts: &SaveOptions) -> Result<()> {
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

/// One shared palette; each frame after the first only stores the rectangle that changed,
/// like a hand-optimised GIF. The transparent index sits right after the real colours so
/// small palettes really do give smaller LZW codes.
fn save_gif_optimized(path: &Path, frames: &[AnimFrame], opts: &SaveOptions) -> Result<()> {
    use rayon::prelude::*;
    let (w, h) = frames[0].img.dimensions();
    let (wu, hu) = (w as usize, h as usize);
    if w > u16::MAX as u32 || h > u16::MAX as u32 {
        bail!("GIF cannot be larger than 65535 px");
    }
    let ncolors = (opts.gif_colors as usize).clamp(8, 255);
    let t = ncolors as u8; // transparent index
    let pal_entries = (ncolors + 1).next_power_of_two().max(2);

    // --- shared palette trained on a sample of every frame ---
    let total_px = wu * hu * frames.len();
    let stride = (total_px / 1_000_000).max(1);
    let mut sample: Vec<u8> = Vec::with_capacity(4_200_000.min(total_px * 4));
    let mut k = 0usize;
    for f in frames {
        for p in f.img.pixels() {
            if p[3] >= 128 {
                if k % stride == 0 {
                    sample.extend_from_slice(&[p[0], p[1], p[2], 255]);
                }
                k += 1;
            }
        }
    }
    if sample.is_empty() {
        sample.extend_from_slice(&[0, 0, 0, 255]);
    }
    let samplefac = ((opts.gif_speed.clamp(1, 30) + 2) / 3).max(1);
    let nq = color_quant::NeuQuant::new(samplefac, ncolors, &sample);
    let pal_rgb = nq.color_map_rgb();
    let pal: Vec<[i32; 3]> = pal_rgb
        .chunks(3)
        .map(|c| [c[0] as i32, c[1] as i32, c[2] as i32])
        .collect();
    let mut palette = pal_rgb.clone();
    palette.resize(pal_entries * 3, 0);

    // --- map every frame to palette indices (parallel) ---
    let indexed: Vec<Vec<u8>> = frames
        .par_iter()
        .map(|f| {
            let mut out = Vec::with_capacity(wu * hu);
            let mut last: Option<([u8; 4], u8)> = None;
            for p in f.img.pixels() {
                let key = p.0;
                let idx = match last {
                    Some((k, i)) if k == key => i,
                    _ => {
                        let i = if key[3] < 128 {
                            t
                        } else {
                            nq.index_of(&[key[0], key[1], key[2], 255]) as u8
                        };
                        last = Some((key, i));
                        i
                    }
                };
                out.push(idx);
            }
            out
        })
        .collect();

    // A frame that turns an opaque pixel transparent needs the canvas cleared first,
    // which GIF can only do through the *previous* frame's disposal.
    let n = frames.len();
    let needs_clear: Vec<bool> = (0..n)
        .map(|i| {
            i > 0
                && indexed[i - 1]
                    .iter()
                    .zip(&indexed[i])
                    .any(|(&a, &b)| a != t && b == t)
        })
        .collect();

    let file = BufWriter::new(std::fs::File::create(path)?);
    let mut enc = gif::Encoder::new(file, w as u16, h as u16, &palette)?;
    enc.set_repeat(gif_repeat(opts.loops))?;

    let l2 = (opts.gif_lossy.min(100) as i32).pow(2);
    let mut canvas = vec![t; wu * hu];
    for i in 0..n {
        let clear_next = i + 1 < n && needs_clear[i + 1];

        // Lossy: keep the previous pixel when the new colour is close enough to it.
        let eff: Vec<u8> = if l2 == 0 {
            indexed[i].clone()
        } else {
            indexed[i]
                .iter()
                .zip(&canvas)
                .map(|(&c, &o)| {
                    if c == t || o == t || c == o {
                        return c;
                    }
                    let (a, b) = (pal[c as usize], pal[o as usize]);
                    let d = (a[0] - b[0]).pow(2) + (a[1] - b[1]).pow(2) + (a[2] - b[2]).pow(2);
                    if d <= l2 {
                        o
                    } else {
                        c
                    }
                })
                .collect()
        };
        let cur = &eff;

        // bounding box of changed pixels
        let (mut x0, mut y0, mut x1, mut y1) = (wu, hu, 0usize, 0usize);
        let mut any = false;
        for y in 0..hu {
            let row = y * wu;
            for x in 0..wu {
                if cur[row + x] != canvas[row + x] {
                    any = true;
                    x0 = x0.min(x);
                    x1 = x1.max(x);
                    y0 = y0.min(y);
                    y1 = y1.max(y);
                }
            }
        }
        let (rx, ry, rw, rh) = if clear_next {
            (0, 0, wu, hu) // whole canvas, so Background disposal wipes everything
        } else if any {
            (x0, y0, x1 - x0 + 1, y1 - y0 + 1)
        } else {
            (0, 0, 1, 1)
        };

        let mut buf = Vec::with_capacity(rw * rh);
        for y in ry..ry + rh {
            for x in rx..rx + rw {
                let p = y * wu + x;
                buf.push(if cur[p] == canvas[p] { t } else { cur[p] });
            }
        }

        let frame = gif::Frame {
            left: rx as u16,
            top: ry as u16,
            width: rw as u16,
            height: rh as u16,
            delay: ((frames[i].delay_ms as f32 / 10.0).round() as u16).max(2),
            dispose: if clear_next {
                gif::DisposalMethod::Background
            } else {
                gif::DisposalMethod::Keep
            },
            transparent: Some(t),
            buffer: std::borrow::Cow::Owned(buf),
            ..gif::Frame::default()
        };
        enc.write_frame(&frame)?;

        if clear_next {
            canvas.iter_mut().for_each(|c| *c = t);
        } else {
            canvas.copy_from_slice(cur);
        }
    }
    Ok(())
}

/// Frames after the first only store the changed rectangle (lossless, no downside).
fn save_apng(path: &Path, frames: &[AnimFrame], opts: &SaveOptions) -> Result<()> {
    let (w, h) = frames[0].img.dimensions();
    let (wu, hu) = (w as usize, h as usize);
    let file = BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(match opts.apng_level {
        ApngLevel::Fast => png::Compression::Fast,
        ApngLevel::Balanced => png::Compression::Default,
        ApngLevel::Best => png::Compression::Best,
    });
    enc.set_adaptive_filter(png::AdaptiveFilterType::Adaptive);
    enc.set_animated(frames.len() as u32, opts.loops as u32)?;
    let mut writer = enc.write_header()?;
    for (i, f) in frames.iter().enumerate() {
        writer.set_frame_delay(f.delay_ms.clamp(1, 65535) as u16, 1000)?;
        let cur = f.img.as_raw();
        if i == 0 {
            writer.write_image_data(cur)?;
            continue;
        }
        let prev = frames[i - 1].img.as_raw();
        let (mut x0, mut y0, mut x1, mut y1) = (wu, hu, 0usize, 0usize);
        let mut any = false;
        for y in 0..hu {
            let row = y * wu * 4;
            for x in 0..wu {
                let o = row + x * 4;
                if cur[o..o + 4] != prev[o..o + 4] {
                    any = true;
                    x0 = x0.min(x);
                    x1 = x1.max(x);
                    y0 = y0.min(y);
                    y1 = y1.max(y);
                }
            }
        }
        let (rx, ry, rw, rh) = if any {
            (x0, y0, x1 - x0 + 1, y1 - y0 + 1)
        } else {
            (0, 0, 1, 1)
        };
        let mut buf = Vec::with_capacity(rw * rh * 4);
        for y in ry..ry + rh {
            let o = (y * wu + rx) * 4;
            buf.extend_from_slice(&cur[o..o + rw * 4]);
        }
        writer.set_frame_dimension(rw as u32, rh as u32)?;
        writer.set_frame_position(rx as u32, ry as u32)?;
        writer.set_blend_op(png::BlendOp::Source)?;
        writer.set_dispose_op(png::DisposeOp::None)?;
        writer.write_image_data(&buf)?;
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
            method: opts.webp_method.min(6) as usize,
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

    /// Static background + a small moving sprite; optionally transparent background and
    /// frames where the sprite vanishes (opaque -> transparent).
    fn sprite(transparent_bg: bool) -> Vec<AnimFrame> {
        (0..24u32)
            .map(|i| {
                let img = RgbaImage::from_fn(96, 64, |x, y| {
                    let sx = 4 + i * 3;
                    let in_sprite = x >= sx && x < sx + 10 && y >= 20 && y < 30;
                    let hidden = transparent_bg && i % 6 == 5;
                    if in_sprite && !hidden {
                        image::Rgba([220, 30, 30, 255])
                    } else if transparent_bg {
                        image::Rgba([0, 0, 0, 0])
                    } else if (x / 16 + y / 16) % 2 == 0 {
                        image::Rgba([30, 120, 200, 255])
                    } else {
                        image::Rgba([240, 240, 240, 255])
                    }
                });
                AnimFrame::new(img, 40)
            })
            .collect()
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join("ff-opt-test");
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    fn assert_same(src: &[AnimFrame], back: &[AnimFrame], tol: i32, what: &str) {
        assert_eq!(src.len(), back.len(), "{what}: frame count");
        for (n, (a, b)) in src.iter().zip(back).enumerate() {
            for (pa, pb) in a.img.pixels().zip(b.img.pixels()) {
                let (ta, tb) = (pa[3] < 128, pb[3] < 128);
                assert_eq!(ta, tb, "{what}: transparency mismatch in frame {n}");
                if !ta {
                    for c in 0..3 {
                        assert!((pa[c] as i32 - pb[c] as i32).abs() <= tol, "{what}: colour mismatch in frame {n}");
                    }
                }
            }
        }
    }

    #[test]
    fn gif_optimized_is_small_and_correct() {
        let src = sprite(false);
        let (a, b) = (tmp("opt.gif"), tmp("simple.gif"));
        save(&a, &src, &SaveOptions { gif_optimize: true, ..Default::default() }).unwrap();
        save(&b, &src, &SaveOptions { gif_optimize: false, ..Default::default() }).unwrap();
        let (sa, sb) = (std::fs::metadata(&a).unwrap().len(), std::fs::metadata(&b).unwrap().len());
        println!("optimized {sa} bytes vs simple {sb} bytes");
        assert!(sa * 3 < sb, "optimized ({sa}) should be far smaller than simple ({sb})");
        assert_same(&src, &load(&a).unwrap(), 12, "gif optimized");
    }

    #[test]
    fn gif_optimized_transparency_and_disposal() {
        let src = sprite(true);
        let p = tmp("trans.gif");
        save(&p, &src, &SaveOptions::default()).unwrap();
        assert_same(&src, &load(&p).unwrap(), 12, "gif transparent");
    }

    #[test]
    fn apng_diff_is_lossless_and_small() {
        for transparent in [false, true] {
            let src = sprite(transparent);
            let p = tmp(&format!("d{transparent}.png"));
            save(&p, &src, &SaveOptions { format: Format::Apng, ..Default::default() }).unwrap();
            let back = load(&p).unwrap();
            assert_eq!(back.len(), src.len());
            for (a, b) in src.iter().zip(&back) {
                assert_eq!(a.img.as_raw(), b.img.as_raw(), "apng must be pixel exact");
            }
            let full: usize = 96 * 64 * 4 * src.len();
            assert!((std::fs::metadata(&p).unwrap().len() as usize) < full / 8);
        }
    }

    /// Static background with per-frame pseudo-random noise of +-3, plus a moving sprite.
    fn noisy() -> Vec<AnimFrame> {
        let mut seed = 12345u32;
        (0..16u32)
            .map(|i| {
                let img = RgbaImage::from_fn(96, 64, |x, y| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let n = ((seed >> 24) % 7) as i32 - 3;
                    let sx = 4 + i * 4;
                    if x >= sx && x < sx + 10 && y >= 20 && y < 30 {
                        image::Rgba([220, 30, 30, 255])
                    } else {
                        let c = |v: i32| (v + n).clamp(0, 255) as u8;
                        image::Rgba([c(60), c(120), c(200), 255])
                    }
                });
                AnimFrame::new(img, 40)
            })
            .collect()
    }

    fn size_of(p: &std::path::Path) -> u64 {
        std::fs::metadata(p).unwrap().len()
    }

    #[test]
    fn gif_lossy_and_colors_shrink_files() {
        let src = noisy();
        let exact = tmp("n_exact.gif");
        let lossy = tmp("n_lossy.gif");
        let few = tmp("n_few.gif");
        save(&exact, &src, &SaveOptions { gif_lossy: 0, ..Default::default() }).unwrap();
        save(&lossy, &src, &SaveOptions { gif_lossy: 20, ..Default::default() }).unwrap();
        save(&few, &src, &SaveOptions { gif_colors: 16, gif_lossy: 0, ..Default::default() }).unwrap();
        let (e, l, f) = (size_of(&exact), size_of(&lossy), size_of(&few));
        println!("exact {e}  lossy {l}  16 colours {f}");
        assert!(l * 2 < e, "lossy ({l}) should be much smaller than exact ({e})");
        assert!(f < e, "16 colours ({f}) should be smaller than 255 ({e})");
        // lossy output must still look like the source
        let back = load(&lossy).unwrap();
        assert_eq!(back.len(), src.len());
        for (a, b) in src.iter().zip(&back) {
            for (pa, pb) in a.img.pixels().zip(b.img.pixels()) {
                for c in 0..3 {
                    assert!((pa[c] as i32 - pb[c] as i32).abs() <= 40, "lossy drifted too far");
                }
            }
        }
        // tiny palettes must still decode
        assert_eq!(load(&few).unwrap().len(), src.len());
    }

    #[test]
    fn gif_classic_mode_still_works() {
        let src = sprite(false);
        let p = tmp("classic.gif");
        save(&p, &src, &SaveOptions { gif_optimize: false, ..Default::default() }).unwrap();
        assert_same(&src, &load(&p).unwrap(), 12, "classic");
    }

    #[test]
    fn apng_levels_roundtrip_and_order() {
        let src = noisy();
        let mut sizes = vec![];
        for lvl in ApngLevel::ALL {
            let p = tmp(&format!("lvl{:?}.png", lvl));
            save(&p, &src, &SaveOptions { format: Format::Apng, apng_level: lvl, ..Default::default() }).unwrap();
            let back = load(&p).unwrap();
            for (a, b) in src.iter().zip(&back) {
                assert_eq!(a.img.as_raw(), b.img.as_raw());
            }
            sizes.push(size_of(&p));
        }
        println!("apng fast/balanced/best: {sizes:?}");
        assert!(sizes[2] <= sizes[0], "Best should not be bigger than Fast");
    }

    #[test]
    fn webp_effort_levels_work() {
        let src = noisy();
        for m in [0u8, 6] {
            let p = tmp(&format!("m{m}.webp"));
            save(&p, &src, &SaveOptions { format: Format::WebP, webp_method: m, ..Default::default() }).unwrap();
            assert_eq!(load(&p).unwrap().len(), src.len());
        }
    }

    #[test]
    fn single_frame_export_formats() {
        let src = sprite(true);
        let img = &src[3].img;
        for ext in ["png", "webp", "gif", "jpg"] {
            let p = tmp(&format!("still.{ext}"));
            let len = save_still(&p, img).unwrap();
            assert!(len > 0, "{ext}");
            let back = image::open(&p).unwrap();
            assert_eq!((back.width(), back.height()), (96, 64), "{ext}");
        }
        // png keeps the pixels exactly, including transparency
        let back = image::open(tmp("still.png")).unwrap().to_rgba8();
        assert_eq!(back.as_raw(), img.as_raw());
    }
}
