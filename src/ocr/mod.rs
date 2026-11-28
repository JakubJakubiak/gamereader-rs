//! OCR using the OS-native engines (free, no models to ship, very fast):
//! - macOS: Apple Vision (VNRecognizeTextRequest)
//! - Windows: Windows.Media.Ocr (WinRT)

use anyhow::Result;
use image::RgbaImage;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as platform;

#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as platform;

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::*;
    pub struct Engine;
    impl Engine {
        pub fn new(_o: &OcrOptions) -> Result<Self> {
            anyhow::bail!("OCR not implemented on this platform yet")
        }
        pub fn recognize(&mut self, _i: &RgbaImage) -> Result<Vec<OcrLine>> {
            unreachable!()
        }
        pub fn describe(&self) -> String {
            String::new()
        }
    }
    pub fn supported_languages() -> Vec<String> {
        vec![]
    }
}

#[derive(Clone, Debug)]
pub struct OcrOptions {
    /// BCP-47 tags in priority order, e.g. ["pl-PL", "en-US"]
    pub langs: Vec<String>,
    /// macOS: Fast recognition level (lower latency, lower quality)
    pub fast: bool,
    /// macOS: language model correction
    pub correction: bool,
    /// upscale factor applied before OCR (helps small game fonts, esp. on Windows)
    pub upscale: f32,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self { langs: vec!["pl-PL".into(), "en-US".into()], fast: false, correction: true, upscale: 1.0 }
    }
}

#[derive(Clone, Debug)]
pub struct OcrLine {
    pub text: String,
    /// normalized 0..1, origin top-left
    pub x: f32,
    pub y: f32,
    pub h: f32,
    pub conf: f32,
}

pub struct Ocr {
    engine: platform::Engine,
    upscale: f32,
}

impl Ocr {
    pub fn new(opts: &OcrOptions) -> Result<Self> {
        Ok(Self { engine: platform::Engine::new(opts)?, upscale: opts.upscale })
    }

    pub fn recognize(&mut self, img: &RgbaImage) -> Result<Vec<OcrLine>> {
        if self.upscale > 1.01 {
            let (w, h) = img.dimensions();
            let up = image::imageops::resize(
                img,
                (w as f32 * self.upscale) as u32,
                (h as f32 * self.upscale) as u32,
                image::imageops::FilterType::Triangle,
            );
            self.engine.recognize(&up)
        } else {
            self.engine.recognize(img)
        }
    }

    pub fn describe(&self) -> String {
        self.engine.describe()
    }
}

pub fn supported_languages() -> Vec<String> {
    platform::supported_languages()
}

/// Sort lines top->bottom, left->right and join into one utterance.
pub fn join_lines(lines: &[OcrLine]) -> String {
    let mut v: Vec<&OcrLine> = lines.iter().filter(|l| !l.text.trim().is_empty()).collect();
    v.sort_by(|a, b| {
        let same_row = (a.y - b.y).abs() < a.h.max(b.h) * 0.5;
        if same_row {
            a.x.partial_cmp(&b.x).unwrap()
        } else {
            a.y.partial_cmp(&b.y).unwrap()
        }
    });
    let mut out = String::new();
    for l in v {
        let t = l.text.trim();
        if out.ends_with('-') {
            // word broken across lines: "prze-\nczytać"
            out.pop();
        } else if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(t);
    }
    out
}

/// Encode RGBA as an uncompressed top-down 32-bit BMP (BGRA). Cheap (~memcpy),
/// and ImageIO/Vision decode it without any compression cost.
#[allow(dead_code)]
pub fn encode_bmp(img: &RgbaImage) -> Vec<u8> {
    let (w, h) = img.dimensions();
    let data_len = (w * h * 4) as usize;
    let mut v = Vec::with_capacity(54 + data_len);
    let file_len = 54 + data_len as u32;
    v.extend_from_slice(b"BM");
    v.extend_from_slice(&file_len.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&54u32.to_le_bytes());
    v.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
    v.extend_from_slice(&(w as i32).to_le_bytes());
    v.extend_from_slice(&(-(h as i32)).to_le_bytes()); // top-down
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&32u16.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    v.extend_from_slice(&(data_len as u32).to_le_bytes());
    v.extend_from_slice(&2835i32.to_le_bytes());
    v.extend_from_slice(&2835i32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    for p in img.pixels() {
        v.extend_from_slice(&[p[2], p[1], p[0], 255]);
    }
    v
}
