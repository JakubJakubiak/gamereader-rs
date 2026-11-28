use super::{OcrLine, OcrOptions};
use anyhow::{anyhow, Result};
use image::RgbaImage;
use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;

pub struct Engine {
    engine: OcrEngine,
    lang: String,
    max_dim: u32,
}

fn init_winrt() {
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
    }
}

impl Engine {
    pub fn new(o: &OcrOptions) -> Result<Self> {
        init_winrt();
        let mut engine = None;
        for tag in &o.langs {
            let lang = Language::CreateLanguage(&HSTRING::from(tag.as_str()))?;
            if OcrEngine::IsLanguageSupported(&lang).unwrap_or(false) {
                engine = Some((OcrEngine::TryCreateFromLanguage(&lang)?, tag.clone()));
                break;
            }
            // try just the primary subtag, e.g. "pl"
            let primary = tag.split('-').next().unwrap_or(tag);
            let lang = Language::CreateLanguage(&HSTRING::from(primary))?;
            if OcrEngine::IsLanguageSupported(&lang).unwrap_or(false) {
                engine = Some((OcrEngine::TryCreateFromLanguage(&lang)?, primary.to_string()));
                break;
            }
            eprintln!(
                "[ocr] uwaga: brak pakietu OCR dla {tag}. Zainstaluj: Ustawienia > Czas i język > Język > dodaj język (OCR), \
                 albo PowerShell (admin): Add-WindowsCapability -Online -Name \"Language.OCR~~~{tag}~0.0.1.0\""
            );
        }
        let (engine, lang) = match engine {
            Some(e) => e,
            None => (
                OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| anyhow!("OCR engine: {e}"))?,
                "profil-użytkownika".into(),
            ),
        };
        let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600);
        Ok(Self { engine, lang, max_dim })
    }

    pub fn describe(&self) -> String {
        format!("Windows.Media.Ocr (język: {}, max {}px)", self.lang, self.max_dim)
    }

    pub fn recognize(&mut self, img: &RgbaImage) -> Result<Vec<OcrLine>> {
        let img = if img.width() > self.max_dim || img.height() > self.max_dim {
            let s = self.max_dim as f32 / img.width().max(img.height()) as f32;
            image::imageops::resize(
                img,
                (img.width() as f32 * s) as u32,
                (img.height() as f32 * s) as u32,
                image::imageops::FilterType::Triangle,
            )
        } else {
            img.clone()
        };
        let (w, h) = img.dimensions();
        let mut bgra = img.into_raw();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let writer = DataWriter::new()?;
        writer.WriteBytes(&bgra)?;
        let buf = writer.DetachBuffer()?;
        let bmp = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
            &buf,
            BitmapPixelFormat::Bgra8,
            w as i32,
            h as i32,
            BitmapAlphaMode::Premultiplied,
        )?;
        let res = self.engine.RecognizeAsync(&bmp)?.get()?;
        let mut out = Vec::new();
        for line in res.Lines()? {
            let text = line.Text()?.to_string_lossy();
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, 0f32, 0f32);
            for word in line.Words()? {
                let r = word.BoundingRect()?;
                x0 = x0.min(r.X);
                y0 = y0.min(r.Y);
                x1 = x1.max(r.X + r.Width);
                y1 = y1.max(r.Y + r.Height);
            }
            if x0 == f32::MAX {
                x0 = 0.0;
                y0 = 0.0;
            }
            out.push(OcrLine {
                text,
                x: x0 / w as f32,
                y: y0 / h as f32,
                h: (y1 - y0).max(0.0) / h as f32,
                conf: 1.0,
            });
        }
        Ok(out)
    }
}

pub fn supported_languages() -> Vec<String> {
    init_winrt();
    match OcrEngine::AvailableRecognizerLanguages() {
        Ok(v) => v.into_iter().filter_map(|l| l.LanguageTag().ok().map(|t| t.to_string_lossy())).collect(),
        Err(_) => vec![],
    }
}
