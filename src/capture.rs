//! Screen capture of a fixed region (global coordinates, like the old GameReader's `monitor` preset).
//!
//! Coordinates: macOS = points (logical), Windows = physical pixels.

use anyhow::{anyhow, Context, Result};
use image::RgbaImage;
use xcap::Monitor;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl std::str::FromStr for Region {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let p: Vec<i64> = s
            .split(|c| c == ',' || c == 'x' || c == ' ')
            .filter(|t| !t.is_empty())
            .map(|t| t.trim().parse::<i64>())
            .collect::<Result<_, _>>()
            .context("region must be x,y,w,h")?;
        if p.len() != 4 || p[2] <= 0 || p[3] <= 0 {
            return Err(anyhow!("region must be x,y,w,h (w,h > 0)"));
        }
        Ok(Region { x: p[0] as i32, y: p[1] as i32, w: p[2] as u32, h: p[3] as u32 })
    }
}

impl std::fmt::Display for Region {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{},{},{}", self.x, self.y, self.w, self.h)
    }
}

pub struct Capturer {
    monitor: Monitor,
    /// region relative to the monitor; None = whole monitor
    rel: Option<(u32, u32, u32, u32)>,
}

impl Capturer {
    pub fn new(region: Option<Region>) -> Result<Self> {
        match region {
            None => {
                let monitor = Monitor::all()?
                    .into_iter()
                    .find(|m| m.is_primary().unwrap_or(false))
                    .ok_or_else(|| anyhow!("no primary monitor"))?;
                Ok(Self { monitor, rel: None })
            }
            Some(r) => {
                let monitor = Monitor::from_point(r.x, r.y)
                    .with_context(|| format!("no monitor contains point {},{}", r.x, r.y))?;
                let mx = monitor.x()?;
                let my = monitor.y()?;
                let mw = monitor.width()?;
                let mh = monitor.height()?;
                let rx = (r.x - mx).max(0) as u32;
                let ry = (r.y - my).max(0) as u32;
                let w = r.w.min(mw.saturating_sub(rx));
                let h = r.h.min(mh.saturating_sub(ry));
                Ok(Self { monitor, rel: Some((rx, ry, w, h)) })
            }
        }
    }

    pub fn grab(&self) -> Result<RgbaImage> {
        let img = match self.rel {
            Some((x, y, w, h)) => self.monitor.capture_region(x, y, w, h)?,
            None => self.monitor.capture_image()?,
        };
        Ok(img)
    }

    /// GPU capture: a compositor-fed frame stream (macOS ScreenCaptureKit, Windows DXGI
    /// Desktop Duplication). Frames only arrive when the screen changes, already cropped.
    pub fn stream(&self, fps: u32) -> Result<GpuStream> {
        let mut opts = xcap::VideoRecorderOptions::default().fps(fps).captures_cursor(false);
        if let Some((x, y, w, h)) = self.rel {
            opts = opts.region(xcap::CaptureRegion { x, y, width: w, height: h });
        }
        let started = std::time::Instant::now();
        let (rec, rx) = self.monitor.video_recorder_with_options(opts)?;
        rec.start()?;
        Ok(GpuStream { _rec: rec, rx, started })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize)]
pub enum CaptureMode {
    /// zrzut przez GPU/kompozytor (ScreenCaptureKit / DXGI) — mniej CPU, klatki tylko przy zmianie
    Gpu,
    /// klasyczny zrzut na żądanie (CGWindowList / GDI) co interwał
    Cpu,
}

pub struct GpuStream {
    _rec: xcap::VideoRecorder,
    rx: std::sync::mpsc::Receiver<xcap::Frame>,
    started: std::time::Instant,
}

pub enum StreamRecv {
    /// image + age of the frame (from compositor timestamp to now)
    Frame(RgbaImage, std::time::Duration),
    Timeout,
    Closed,
}

impl GpuStream {
    pub fn recv(&self, timeout: std::time::Duration) -> StreamRecv {
        use std::sync::mpsc::RecvTimeoutError;
        match self.rx.recv_timeout(timeout) {
            Ok(mut f) => {
                // keep only the newest frame if several queued up
                while let Ok(n) = self.rx.try_recv() {
                    f = n;
                }
                let age = self.started.elapsed().saturating_sub(f.timestamp);
                match RgbaImage::from_raw(f.width, f.height, f.raw) {
                    Some(img) => StreamRecv::Frame(img, age),
                    None => StreamRecv::Timeout,
                }
            }
            Err(RecvTimeoutError::Timeout) => StreamRecv::Timeout,
            Err(RecvTimeoutError::Disconnected) => StreamRecv::Closed,
        }
    }
}

/// Capture one application window (even when covered by other windows on macOS).
/// `crop` is relative to the window, in the same units as window coordinates.
pub struct WindowCapturer {
    window: xcap::Window,
    crop: Option<Region>,
    pub title: String,
}

impl WindowCapturer {
    pub fn find(query: &str, crop: Option<Region>) -> Result<Self> {
        let q = query.to_lowercase();
        let w = xcap::Window::all()?
            .into_iter()
            .filter(|w| !w.is_minimized().unwrap_or(true))
            .find(|w| {
                w.title().unwrap_or_default().to_lowercase().contains(&q)
                    || w.app_name().unwrap_or_default().to_lowercase().contains(&q)
            })
            .ok_or_else(|| anyhow!("nie znaleziono okna pasującego do «{query}» (lista: `gamereader-rs windows`)"))?;
        let title = format!("{} — {}", w.app_name().unwrap_or_default(), w.title().unwrap_or_default());
        Ok(Self { window: w, crop, title })
    }

    pub fn grab(&self) -> Result<RgbaImage> {
        let img = self.window.capture_image()?;
        let Some(c) = self.crop else { return Ok(img) };
        // window image is in pixels; crop is in window units (points on macOS)
        let scale = img.width() as f32 / self.window.width()?.max(1) as f32;
        let x = ((c.x.max(0) as f32) * scale) as u32;
        let y = ((c.y.max(0) as f32) * scale) as u32;
        let x = x.min(img.width().saturating_sub(1));
        let y = y.min(img.height().saturating_sub(1));
        let w = ((c.w as f32 * scale) as u32).min(img.width() - x).max(1);
        let h = ((c.h as f32 * scale) as u32).min(img.height() - y).max(1);
        Ok(image::imageops::crop_imm(&img, x, y, w, h).to_image())
    }
}

pub fn list_windows() -> Result<()> {
    for w in xcap::Window::all()? {
        if w.is_minimized().unwrap_or(false) {
            continue;
        }
        println!(
            "{:<24} {:<40} pos={},{} size={}x{}",
            w.app_name().unwrap_or_default(),
            w.title().unwrap_or_default(),
            w.x().unwrap_or(0),
            w.y().unwrap_or(0),
            w.width().unwrap_or(0),
            w.height().unwrap_or(0)
        );
    }
    Ok(())
}

pub fn list_monitors() -> Result<()> {
    for (i, m) in Monitor::all()?.iter().enumerate() {
        println!(
            "#{i} {:<28} pos={},{} size={}x{} scale={} primary={}",
            m.name().unwrap_or_default(),
            m.x()?,
            m.y()?,
            m.width()?,
            m.height()?,
            m.scale_factor().unwrap_or(1.0),
            m.is_primary().unwrap_or(false)
        );
    }
    Ok(())
}

/// Small grayscale thumbnail (block-averaged, so thin glyph strokes still count) used for
/// cheap frame diffing: skip OCR when nothing changed.
pub fn thumbnail(img: &RgbaImage) -> Vec<u8> {
    const TW: u32 = 160;
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return vec![];
    }
    let tw = TW.min(w);
    let th = ((h as u64 * tw as u64) / w as u64).clamp(1, 160) as u32;
    let mut sum = vec![0u32; (tw * th) as usize];
    let mut cnt = vec![0u32; (tw * th) as usize];
    let raw = img.as_raw();
    // every 2nd pixel in both axes: 4x less work, glyph strokes (>= 2 px) still contribute
    for y in (0..h).step_by(2) {
        let ty = (y * th / h) as usize;
        let row = (y * w * 4) as usize;
        for x in (0..w).step_by(2) {
            let tx = (x * tw / w) as usize;
            let i = row + (x * 4) as usize;
            let l = (raw[i] as u32 * 77 + raw[i + 1] as u32 * 150 + raw[i + 2] as u32 * 29) >> 8;
            let k = ty * tw as usize + tx;
            sum[k] += l;
            cnt[k] += 1;
        }
    }
    sum.iter().zip(&cnt).map(|(s, c)| (s / (*c).max(1)) as u8).collect()
}

/// Mean absolute difference of two thumbnails (0..255).
pub fn thumb_diff(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 255.0;
    }
    let s: u64 = a.iter().zip(b).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64).sum();
    s as f32 / a.len() as f32
}

/// Interactive region picker: hover the mouse over corners and press Enter.
pub fn pick_region() -> Result<Region> {
    use mouse_position::mouse_position::Mouse;
    let read = |label: &str| -> Result<(i32, i32)> {
        println!("Najedź kursorem na {label} róg obszaru z tekstem i naciśnij Enter...");
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        match Mouse::get_mouse_position() {
            Mouse::Position { x, y } => Ok((x, y)),
            Mouse::Error => Err(anyhow!("nie udało się odczytać pozycji myszy")),
        }
    };
    let (x1, y1) = read("LEWY GÓRNY")?;
    let (x2, y2) = read("PRAWY DOLNY")?;
    let r = Region {
        x: x1.min(x2),
        y: y1.min(y2),
        w: (x1 - x2).unsigned_abs().max(1),
        h: (y1 - y2).unsigned_abs().max(1),
    };
    Ok(r)
}

#[derive(Clone, Debug)]
pub struct MonitorInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub primary: bool,
}

pub fn monitor_infos() -> Vec<MonitorInfo> {
    Monitor::all()
        .unwrap_or_default()
        .iter()
        .map(|m| MonitorInfo {
            name: m.name().unwrap_or_default(),
            x: m.x().unwrap_or(0),
            y: m.y().unwrap_or(0),
            w: m.width().unwrap_or(0),
            h: m.height().unwrap_or(0),
            primary: m.is_primary().unwrap_or(false),
        })
        .collect()
}

/// Full screenshot of one monitor (for the GUI region picker).
pub fn grab_monitor(info: &MonitorInfo) -> Result<RgbaImage> {
    let m = Monitor::from_point(info.x + 1, info.y + 1)?;
    Ok(m.capture_image()?)
}

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub app: String,
    pub title: String,
    pub w: u32,
    pub h: u32,
}

impl WindowInfo {
    pub fn label(&self) -> String {
        if self.title.is_empty() {
            self.app.clone()
        } else {
            format!("{} — {}", self.app, self.title)
        }
    }
    /// query used to find it again (title is more specific than app name)
    pub fn query(&self) -> String {
        if self.title.is_empty() { self.app.clone() } else { self.title.clone() }
    }
}

pub fn window_infos() -> Vec<WindowInfo> {
    const SKIP: [&str; 5] = ["Window Server", "Dock", "WindowManager", "Centrum powiadomień", "Notification Center"];
    let mut v: Vec<WindowInfo> = xcap::Window::all()
        .unwrap_or_default()
        .iter()
        .filter(|w| !w.is_minimized().unwrap_or(true))
        .map(|w| WindowInfo {
            app: w.app_name().unwrap_or_default(),
            title: w.title().unwrap_or_default(),
            w: w.width().unwrap_or(0),
            h: w.height().unwrap_or(0),
        })
        .filter(|w| w.w >= 200 && w.h >= 100 && !SKIP.contains(&w.app.as_str()))
        .collect();
    v.dedup_by(|a, b| a.label() == b.label());
    v
}

/// One entry in the "what to read" picker, with a small preview image.
pub struct SourceThumb {
    pub kind: ThumbKind,
    pub img: Option<RgbaImage>,
}

#[derive(Clone)]
pub enum ThumbKind {
    Monitor(MonitorInfo),
    Window(WindowInfo),
}

fn shrink(img: &RgbaImage, max_w: u32) -> RgbaImage {
    if img.width() <= max_w {
        return img.clone();
    }
    let h = (img.height() as u64 * max_w as u64 / img.width() as u64).max(1) as u32;
    image::imageops::thumbnail(img, max_w, h)
}

/// Capture previews of every monitor and window on a background thread; each one is sent
/// as soon as it is ready so the picker fills in progressively.
pub fn spawn_thumbs(max_w: u32, tx: std::sync::mpsc::Sender<SourceThumb>, wake: impl Fn() + Send + 'static) {
    std::thread::Builder::new()
        .name("thumbs".into())
        .spawn(move || {
            for m in monitor_infos() {
                let img = grab_monitor(&m).ok().map(|i| shrink(&i, max_w));
                if tx.send(SourceThumb { kind: ThumbKind::Monitor(m), img }).is_err() {
                    return;
                }
                wake();
            }
            const SKIP: [&str; 5] = ["Window Server", "Dock", "WindowManager", "Centrum powiadomień", "Notification Center"];
            let me = std::process::id();
            for w in xcap::Window::all().unwrap_or_default() {
                if w.is_minimized().unwrap_or(false) || w.pid().ok() == Some(me) {
                    continue;
                }
                let info = WindowInfo {
                    app: w.app_name().unwrap_or_default(),
                    title: w.title().unwrap_or_default(),
                    w: w.width().unwrap_or(0),
                    h: w.height().unwrap_or(0),
                };
                if info.w < 200 || info.h < 100 || SKIP.contains(&info.app.as_str()) {
                    continue;
                }
                let img = w.capture_image().ok().map(|i| shrink(&i, max_w));
                if tx.send(SourceThumb { kind: ThumbKind::Window(info), img }).is_err() {
                    return;
                }
                wake();
            }
        })
        .ok();
}
