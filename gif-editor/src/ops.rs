//! Pixel-level operations applied to every frame.

use image::imageops::{self, FilterType};
use image::RgbaImage;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    Nearest,
    Bilinear,
    CatmullRom,
    Lanczos3,
}

impl Filter {
    pub const ALL: [Filter; 4] = [
        Filter::Nearest,
        Filter::Bilinear,
        Filter::CatmullRom,
        Filter::Lanczos3,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Filter::Nearest => "Nearest (pixel art)",
            Filter::Bilinear => "Bilinear",
            Filter::CatmullRom => "Bicubic",
            Filter::Lanczos3 => "Lanczos3 (sharp)",
        }
    }
    fn to_image(self) -> FilterType {
        match self {
            Filter::Nearest => FilterType::Nearest,
            Filter::Bilinear => FilterType::Triangle,
            Filter::CatmullRom => FilterType::CatmullRom,
            Filter::Lanczos3 => FilterType::Lanczos3,
        }
    }
}

pub fn resize(img: &RgbaImage, w: u32, h: u32, f: Filter) -> RgbaImage {
    imageops::resize(img, w.max(1), h.max(1), f.to_image())
}

pub fn crop(img: &RgbaImage, l: u32, t: u32, r: u32, b: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    let nw = w.saturating_sub(l + r).max(1);
    let nh = h.saturating_sub(t + b).max(1);
    imageops::crop_imm(img, l.min(w - 1), t.min(h - 1), nw, nh).to_image()
}

pub fn rotate_cw(img: &RgbaImage) -> RgbaImage {
    imageops::rotate90(img)
}
pub fn rotate_ccw(img: &RgbaImage) -> RgbaImage {
    imageops::rotate270(img)
}
pub fn rotate_180(img: &RgbaImage) -> RgbaImage {
    imageops::rotate180(img)
}
pub fn flip_h(img: &RgbaImage) -> RgbaImage {
    imageops::flip_horizontal(img)
}
pub fn flip_v(img: &RgbaImage) -> RgbaImage {
    imageops::flip_vertical(img)
}

/// `brightness` and `contrast` are in -100..=100.
pub fn brightness_contrast(img: &RgbaImage, brightness: f32, contrast: f32) -> RgbaImage {
    let c = contrast * 2.55;
    let factor = (259.0 * (c + 255.0)) / (255.0 * (259.0 - c));
    let b = brightness * 2.55;
    let mut out = img.clone();
    for p in out.pixels_mut() {
        for ch in 0..3 {
            let v = (p[ch] as f32 - 128.0) * factor + 128.0 + b;
            p[ch] = v.round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

pub fn grayscale(img: &RgbaImage) -> RgbaImage {
    let mut out = img.clone();
    for p in out.pixels_mut() {
        let y = (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32).round() as u8;
        p[0] = y;
        p[1] = y;
        p[2] = y;
    }
    out
}

pub fn invert(img: &RgbaImage) -> RgbaImage {
    let mut out = img.clone();
    for p in out.pixels_mut() {
        p[0] = 255 - p[0];
        p[1] = 255 - p[1];
        p[2] = 255 - p[2];
    }
    out
}

pub fn sepia(img: &RgbaImage) -> RgbaImage {
    let mut out = img.clone();
    for p in out.pixels_mut() {
        let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
        p[0] = (0.393 * r + 0.769 * g + 0.189 * b).min(255.0) as u8;
        p[1] = (0.349 * r + 0.686 * g + 0.168 * b).min(255.0) as u8;
        p[2] = (0.272 * r + 0.534 * g + 0.131 * b).min(255.0) as u8;
    }
    out
}
