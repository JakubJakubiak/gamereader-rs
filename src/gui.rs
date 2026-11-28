//! Desktop GUI (egui/eframe).
//!
//! Layout: header (name, status, Start/Stop) · left sidebar with settings · main area with the
//! live preview rendered like a game subtitle, latency breakdown and the list of read lines.
//! Choosing what to read works like screen sharing in a browser: a dialog with live thumbnails
//! of screens and windows, then an optional frame around the subtitle area.
//!
//! The reading engine is driven from `App::logic` on the main thread; capture, OCR and network
//! TTS already run on the engine's own threads.

use crate::capture::{self, CaptureMode, MonitorInfo, Region, SourceThumb, ThumbKind, WindowInfo};
use crate::engine::{ReadEvent, Reader, ReaderConfig};
use crate::library::Preset;
use crate::ocr::OcrOptions;
use crate::pipeline::FrameSpec;
use crate::tts::{Backend, TtsConfig};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, Pos2, Rect, RichText, Sense, Stroke,
    TextureHandle, Vec2,
};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

const MAX_LOG: usize = 300;

// ---------------------------------------------------------------------------------- theme
// Dark slate with a blue bias (a game overlay sits on top of games, it should be calm) and one
// accent: the warm yellow of classic game subtitles. Semantic colors are separate from it.
mod theme {
    use eframe::egui::Color32;
    pub const BG: Color32 = Color32::from_rgb(0x11, 0x13, 0x1b);
    pub const PANEL: Color32 = Color32::from_rgb(0x17, 0x1a, 0x25);
    pub const CARD: Color32 = Color32::from_rgb(0x1e, 0x22, 0x30);
    pub const CARD_HI: Color32 = Color32::from_rgb(0x27, 0x2c, 0x3d);
    pub const LINE: Color32 = Color32::from_rgb(0x2c, 0x31, 0x45);
    pub const TEXT: Color32 = Color32::from_rgb(0xe7, 0xe9, 0xf0);
    pub const MUTED: Color32 = Color32::from_rgb(0x8d, 0x93, 0xaa);
    pub const ACCENT: Color32 = Color32::from_rgb(0xf6, 0xc9, 0x4a);
    pub const ON_ACCENT: Color32 = Color32::from_rgb(0x1a, 0x16, 0x08);
    pub const VOICE: Color32 = Color32::from_rgb(0x63, 0xc9, 0x8e);
    pub const FILE: Color32 = Color32::from_rgb(0x6f, 0xa8, 0xff);
    pub const ERR: Color32 = Color32::from_rgb(0xef, 0x6e, 0x5e);
    pub const SUB_BG: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 200);
}

fn grotesk(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("grotesk".into()))
}

fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let add = |fonts: &mut egui::FontDefinitions, name: &str, data: &'static [u8]| {
        fonts.font_data.insert(name.into(), std::sync::Arc::new(egui::FontData::from_static(data)));
    };
    add(&mut fonts, "inter", include_bytes!("../assets/fonts/Inter-Regular.ttf"));
    add(&mut fonts, "inter-semibold", include_bytes!("../assets/fonts/Inter-SemiBold.ttf"));
    add(&mut fonts, "grotesk", include_bytes!("../assets/fonts/SpaceGrotesk-SemiBold.ttf"));
    let fallback = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let with = |first: &str| {
        let mut v = vec![first.to_string()];
        v.extend(fallback.iter().cloned());
        v
    };
    fonts.families.insert(FontFamily::Proportional, with("inter"));
    fonts.families.insert(FontFamily::Name("semibold".into()), with("inter-semibold"));
    fonts.families.insert(FontFamily::Name("grotesk".into()), with("grotesk"));
    ctx.set_fonts(fonts);

    ctx.global_style_mut(|s| {
        use egui::TextStyle::*;
        s.text_styles = [
            (Heading, grotesk(20.0)),
            (Body, FontId::proportional(14.0)),
            (Button, FontId::proportional(14.0)),
            (Small, FontId::proportional(12.0)),
            (Monospace, FontId::monospace(12.5)),
        ]
        .into();
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(12.0, 6.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.slider_width = 170.0;
        s.spacing.combo_width = 200.0;
        let v = &mut s.visuals;
        *v = egui::Visuals::dark();
        v.panel_fill = theme::PANEL;
        v.window_fill = theme::PANEL;
        v.extreme_bg_color = theme::BG;
        v.faint_bg_color = theme::CARD;
        v.override_text_color = Some(theme::TEXT);
        v.selection.bg_fill = theme::ACCENT.gamma_multiply(0.35);
        v.selection.stroke = Stroke::new(1.0, theme::ACCENT);
        v.hyperlink_color = theme::ACCENT;
        v.window_corner_radius = CornerRadius::same(14);
        v.window_stroke = Stroke::new(1.0, theme::LINE);
        v.slider_trailing_fill = true;
        let r = CornerRadius::same(8);
        for w in [
            &mut v.widgets.noninteractive,
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            w.corner_radius = r;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, theme::LINE);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, theme::MUTED);
        v.widgets.inactive.bg_fill = theme::CARD;
        v.widgets.inactive.weak_bg_fill = theme::CARD;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, theme::LINE);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, theme::TEXT);
        v.widgets.hovered.bg_fill = theme::CARD_HI;
        v.widgets.hovered.weak_bg_fill = theme::CARD_HI;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.6));
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, theme::TEXT);
        v.widgets.active.bg_fill = theme::CARD_HI;
        v.widgets.active.weak_bg_fill = theme::CARD_HI;
        v.widgets.active.bg_stroke = Stroke::new(1.0, theme::ACCENT);
        v.widgets.open.weak_bg_fill = theme::CARD_HI;
    });
}

fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(14))
}

/// Small uppercase section label with letter spacing.
fn section(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    let spaced: String = text.chars().flat_map(|c| [c, '\u{200A}']).collect();
    ui.label(RichText::new(spaced).font(semibold(11.0)).color(theme::MUTED));
}

fn accent_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let b = egui::Button::new(RichText::new(text).font(semibold(15.0)).color(theme::ON_ACCENT))
        .fill(theme::ACCENT)
        .corner_radius(CornerRadius::same(10))
        .min_size(Vec2::new(132.0, 38.0));
    ui.add_enabled(enabled, b)
}

fn ghost_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(text).color(theme::TEXT)).fill(theme::CARD).min_size(Vec2::new(0.0, 32.0)))
}

/// Two-option segmented control.
fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, opts: &[(T, &str, &str)]) {
    egui::Frame::new().fill(theme::BG).corner_radius(CornerRadius::same(9)).inner_margin(Margin::same(3)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.horizontal(|ui| {
            for (v, label, tip) in opts {
                let on = *value == *v;
                let b = egui::Button::new(RichText::new(*label).color(if on { theme::ON_ACCENT } else { theme::MUTED }))
                    .fill(if on { theme::ACCENT } else { Color32::TRANSPARENT })
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(64.0, 26.0));
                if ui.add(b).on_hover_text(*tip).clicked() {
                    *value = *v;
                }
            }
        });
    });
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.16))
        .corner_radius(CornerRadius::same(20))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, color);
                ui.label(RichText::new(text).font(semibold(12.5)).color(color));
            });
        });
}

// ---------------------------------------------------------------------------------- state

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum SourceKind {
    Screen,
    Window,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    source: SourceKind,
    monitor_name: String,
    /// global screen region (x, y, w, h)
    region: Option<(i32, i32, u32, u32)>,
    capture: CaptureMode,
    window_query: String,
    window_label: String,
    /// region inside the window (window units)
    window_crop: Option<(i32, i32, u32, u32)>,
    backend: Backend,
    voice: String,
    lang: String,
    use_rate: bool,
    rate: f32,
    model: String,
    interval_ms: u64,
    stable: u32,
    diff: f32,
    strip_names: bool,
    ocr_fast: bool,
    upscale: f32,
    text_file: String,
    audio_dir: String,
    names_file: String,
    no_fallback: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            source: SourceKind::Screen,
            monitor_name: String::new(),
            region: None,
            capture: CaptureMode::Gpu,
            window_query: String::new(),
            window_label: String::new(),
            window_crop: None,
            backend: Backend::System,
            voice: String::new(),
            lang: "pl".into(),
            use_rate: false,
            rate: 0.5,
            model: String::new(),
            interval_ms: 50,
            stable: 1,
            diff: 0.8,
            strip_names: true,
            ocr_fast: false,
            upscale: 1.0,
            text_file: String::new(),
            audio_dir: String::new(),
            names_file: String::new(),
            no_fallback: false,
        }
    }
}

fn opt_path(s: &str) -> Option<PathBuf> {
    let t = s.trim();
    if t.is_empty() { None } else { Some(PathBuf::from(t)) }
}

fn to_region(r: (i32, i32, u32, u32)) -> Region {
    Region { x: r.0, y: r.1, w: r.2, h: r.3 }
}

enum LogItem {
    Info(String),
    Error(String),
    Read { no: u64, file: bool, text: String, total: f64, cap: f64, ocr: f64, tts: Option<f64>, line_no: Option<usize> },
}

/// Drag a frame over an image; the selection is kept as fractions of the image.
struct Framer {
    tex: TextureHandle,
    drag: Option<(Pos2, Pos2)>,
    sel: Option<Rect>,
}

enum FramerTarget {
    /// monitor origin and size in monitor units
    Screen(MonitorInfo),
    /// window size in window units
    Window(WindowInfo),
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum PickTab {
    Screens,
    Windows,
}

struct SourcePicker {
    rx: Receiver<SourceThumb>,
    items: Vec<(ThumbKind, Option<TextureHandle>, f32)>,
    tab: PickTab,
    selected: Option<usize>,
    /// second step for windows: frame the subtitle area on a full-size window capture
    crop: Option<(Framer, WindowInfo)>,
}

struct App {
    s: Settings,
    reader: Option<Reader>,
    log: Vec<LogItem>,
    status: String,
    last_read: Option<(f64, f64, f64, Option<f64>, bool)>,
    preview: Option<TextureHandle>,
    preview_at: Instant,
    source_thumb: Option<TextureHandle>,
    picker: Option<SourcePicker>,
    /// fullscreen framing on a monitor screenshot
    screen_framer: Option<(Framer, MonitorInfo)>,
    shot_rx: Option<Receiver<Result<(RgbaImage, MonitorInfo), String>>>,
    fullscreen: bool,
    /// GRR_SCREENSHOT=<dir>: save screenshots of our own window (for the README) and quit
    shots: Option<(PathBuf, u8, Instant)>,
}

fn save_shot(path: PathBuf) -> impl FnOnce(std::sync::Arc<egui::ColorImage>) + Send + 'static {
    move |img| {
        let [w, h] = img.size;
        let raw: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
        if let Some(buf) = RgbaImage::from_raw(w as u32, h as u32, raw) {
            let _ = buf.save(&path);
            eprintln!("zapisano {}", path.display());
        }
    }
}

pub fn run() -> anyhow::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("GameReader")
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "GameReader-rs",
        opts,
        Box::new(|cc| {
            setup_style(&cc.egui_ctx);
            let mut s: Settings = cc.storage.and_then(|st| eframe::get_value(st, "settings")).unwrap_or_default();
            // developer aids for demos/screenshots
            let auto = std::env::var("GRR_AUTOSTART_WINDOW").ok();
            if let Some(q) = &auto {
                s.source = SourceKind::Window;
                s.window_query = q.clone();
                s.window_label = q.clone();
                s.window_crop = std::env::var("GRR_AUTOSTART_CROP").ok().and_then(|c| c.parse::<Region>().ok()).map(|r| (r.x, r.y, r.w, r.h));
            }
            if std::env::var("GRR_SCREENSHOT").is_ok() {
                // no tooltips under a stray mouse cursor in README screenshots
                cc.egui_ctx.global_style_mut(|st| st.interaction.tooltip_delay = 1.0e6);
            }
            let mut app = App::new(s);
            if auto.is_some() {
                app.start();
            }
            if std::env::var("GRR_OPEN_PICKER").is_ok() {
                app.open_picker(&cc.egui_ctx);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI: {e}"))
}

fn load_tex(ctx: &egui::Context, name: &str, img: &RgbaImage) -> TextureHandle {
    let ci = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
    ctx.load_texture(name, ci, egui::TextureOptions::LINEAR)
}

/// Fit `size` inside `area` keeping the aspect ratio, centered.
fn fit(size: Vec2, area: Rect) -> Rect {
    let s = (area.width() / size.x).min(area.height() / size.y);
    Rect::from_center_size(area.center(), size * s)
}

impl App {
    fn new(s: Settings) -> Self {
        Self {
            s,
            reader: None,
            log: vec![],
            status: "Gotowy".into(),
            last_read: None,
            preview: None,
            preview_at: Instant::now(),
            source_thumb: None,
            picker: None,
            screen_framer: None,
            shot_rx: None,
            fullscreen: false,
            shots: std::env::var("GRR_SCREENSHOT").ok().map(|d| (PathBuf::from(d), 0, Instant::now())),
        }
    }

    fn push(&mut self, item: LogItem) {
        self.log.push(item);
        if self.log.len() > MAX_LOG {
            let cut = self.log.len() - MAX_LOG;
            self.log.drain(..cut);
        }
    }

    fn source_ready(&self) -> bool {
        match self.s.source {
            SourceKind::Screen => self.s.region.is_some(),
            SourceKind::Window => !self.s.window_query.is_empty(),
        }
    }

    fn config(&self) -> Result<ReaderConfig, String> {
        let s = &self.s;
        // GRR_DEMO_IMAGES=a.png,b.png: replay images instead of the screen (demo/screenshots)
        let demo = std::env::var("GRR_DEMO_IMAGES").ok().map(|v| {
            v.split(',').filter_map(|p| image::open(p.trim()).ok().map(|i| i.to_rgba8())).collect::<Vec<_>>()
        });
        let (source, source_desc) = match s.source {
            _ if demo.as_ref().is_some_and(|d| !d.is_empty()) => {
                (FrameSpec::Replay { imgs: demo.unwrap(), every: Duration::from_millis(2500) }, "demo (obrazy testowe)".into())
            }
            SourceKind::Screen => {
                let r = s.region.ok_or("Wybierz najpierw, co czytać.")?;
                let region = to_region(r);
                (FrameSpec::Screen { region, mode: s.capture }, format!("ekran {region} ({:?})", s.capture))
            }
            SourceKind::Window => {
                if s.window_query.trim().is_empty() {
                    return Err("Wybierz najpierw, co czytać.".into());
                }
                let crop = s.window_crop.map(to_region);
                (
                    FrameSpec::Window { query: s.window_query.clone(), crop },
                    format!("okno «{}»{}", s.window_query, crop.map(|c| format!(", obszar {c}")).unwrap_or_default()),
                )
            }
        };
        Ok(ReaderConfig {
            source,
            source_desc,
            interval: Duration::from_millis(s.interval_ms.max(10)),
            diff: s.diff,
            stable: s.stable.max(1),
            strip_names: s.strip_names,
            no_fallback: s.no_fallback,
            ocr: OcrOptions {
                langs: vec![format!("{}-{}", s.lang, s.lang.to_uppercase()), "en-US".into()],
                fast: s.ocr_fast,
                correction: true,
                upscale: s.upscale,
            },
            tts: TtsConfig {
                backend: s.backend,
                voice: if s.voice.trim().is_empty() { None } else { Some(s.voice.trim().to_string()) },
                lang: s.lang.clone(),
                rate: if s.use_rate { Some(s.rate) } else { None },
                model: if s.model.trim().is_empty() { None } else { Some(s.model.trim().to_string()) },
            },
            text_file: opt_path(&s.text_file),
            audio_dir: opt_path(&s.audio_dir),
            names_file: opt_path(&s.names_file),
            debug: false,
        })
    }

    fn start(&mut self) {
        match self.config().and_then(|c| Reader::start(c).map_err(|e| format!("{e:#}"))) {
            Ok(r) => {
                for h in r.header.clone() {
                    self.push(LogItem::Info(h));
                }
                self.status = "Czyta".into();
                self.reader = Some(r);
            }
            Err(e) => {
                self.status = "Błąd".into();
                self.push(LogItem::Error(format!("Nie udało się uruchomić: {e}")));
            }
        }
    }

    fn stop(&mut self) {
        if let Some(mut r) = self.reader.take() {
            r.stop_speech();
            for l in r.summary().lines() {
                self.push(LogItem::Info(l.to_string()));
            }
        }
        self.status = "Zatrzymany".into();
    }

    fn open_picker(&mut self, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let c = ctx.clone();
        capture::spawn_thumbs(420, tx, move || c.request_repaint());
        self.picker = Some(SourcePicker {
            rx,
            items: vec![],
            tab: if self.s.source == SourceKind::Window { PickTab::Windows } else { PickTab::Screens },
            selected: None,
            crop: None,
        });
    }

    /// Hide our window, screenshot the monitor from a thread, come back fullscreen for framing.
    fn begin_screen_framing(&mut self, ctx: &egui::Context, m: MonitorInfo) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        let (tx, rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(450));
            let r = capture::grab_monitor(&m).map(|img| (img, m)).map_err(|e| format!("{e:#}"));
            let _ = tx.send(r);
            c.request_repaint();
        });
        self.shot_rx = Some(rx);
    }

    fn load_preset(&mut self, path: PathBuf) {
        match Preset::load(&path) {
            Ok(p) => {
                if let Some(r) = p.region() {
                    self.s.region = Some((r.x, r.y, r.w, r.h));
                    self.s.source = SourceKind::Screen;
                    self.source_thumb = None;
                }
                if let Some(t) = p.text_file_path.filter(|s| !s.is_empty()) {
                    self.s.text_file = t;
                }
                if let Some(t) = p.audio_dir.filter(|s| !s.is_empty()) {
                    self.s.audio_dir = t;
                }
                if let Some(t) = p.names_file_path.filter(|s| !s.is_empty()) {
                    self.s.names_file = t;
                }
                if let Some(i) = p.CAPTURE_INTERVAL {
                    self.s.interval_ms = ((i * 1000.0) as u64).clamp(20, 1000);
                }
                if let Some(b) = p.ENABLE_REMOVE_CHARACTER_NAME {
                    self.s.strip_names = b;
                }
                self.push(LogItem::Info(format!("Wczytano preset {}", path.display())));
            }
            Err(e) => self.push(LogItem::Error(format!("Preset: {e:#}"))),
        }
    }

    // ------------------------------------------------------------------ header

    fn ui_header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            // logo: a subtitle bar in a rounded square
            let (r, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
            ui.painter().rect_filled(r, CornerRadius::same(8), theme::ACCENT);
            let bar = Rect::from_center_size(r.center() + Vec2::new(0.0, 5.0), Vec2::new(18.0, 4.0));
            ui.painter().rect_filled(bar, CornerRadius::same(2), theme::ON_ACCENT);
            let bar2 = Rect::from_center_size(r.center() + Vec2::new(-3.0, -2.0), Vec2::new(12.0, 4.0));
            ui.painter().rect_filled(bar2, CornerRadius::same(2), theme::ON_ACCENT);
            ui.add_space(4.0);
            ui.label(RichText::new("GameReader").font(grotesk(21.0)));
            ui.label(RichText::new("lektor na żywo").color(theme::MUTED));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.reader.is_none() {
                    let ok = self.source_ready();
                    if accent_button(ui, "▶  Start", ok).on_disabled_hover_text("Najpierw wybierz, co czytać").clicked() {
                        self.start();
                    }
                } else {
                    let b = egui::Button::new(RichText::new("■  Stop").font(semibold(15.0)))
                        .fill(theme::CARD_HI)
                        .corner_radius(CornerRadius::same(10))
                        .min_size(Vec2::new(132.0, 38.0));
                    if ui.add(b).clicked() {
                        self.stop();
                    }
                    if ghost_button(ui, "Przerwij mowę").clicked() {
                        if let Some(r) = self.reader.as_mut() {
                            r.stop_speech();
                        }
                    }
                    if ghost_button(ui, "Powtórz").clicked() {
                        if let Some(r) = self.reader.as_mut() {
                            r.repeat();
                        }
                    }
                }
                ui.add_space(8.0);
                let (txt, col) = if self.reader.is_some() {
                    let ms = self.last_read.map(|l| format!("Czyta · {:.0} ms", l.0)).unwrap_or("Czyta".into());
                    (ms, theme::VOICE)
                } else if self.status == "Błąd" {
                    ("Błąd".to_string(), theme::ERR)
                } else {
                    (self.status.clone(), theme::MUTED)
                };
                pill(ui, &txt, col);
            });
        });
    }

    // ------------------------------------------------------------------ sidebar

    fn ui_sidebar(&mut self, ui: &mut egui::Ui) {
        let running = self.reader.is_some();
        let ctx = ui.ctx().clone();
        ui.add_enabled_ui(!running, |ui| {
            section(ui, "ŹRÓDŁO");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                let area = Rect::from_min_size(ui.cursor().min, Vec2::new(ui.available_width(), 120.0));
                ui.allocate_rect(area, Sense::hover());
                ui.painter().rect_filled(area, CornerRadius::same(8), theme::BG);
                if let Some(t) = &self.source_thumb {
                    let r = fit(t.size_vec2(), area.shrink(4.0));
                    ui.painter().image(t.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                } else {
                    ui.painter().text(
                        area.center(),
                        egui::Align2::CENTER_CENTER,
                        if self.source_ready() { "podgląd po starcie" } else { "nic nie wybrano" },
                        FontId::proportional(13.0),
                        theme::MUTED,
                    );
                }
                let (title, sub) = match self.s.source {
                    SourceKind::Screen => (
                        if self.s.monitor_name.is_empty() { "Fragment ekranu".to_string() } else { format!("Ekran · {}", self.s.monitor_name) },
                        self.s.region.map(|r| format!("{} × {} od ({}, {})", r.2, r.3, r.0, r.1)).unwrap_or("wybierz źródło".into()),
                    ),
                    SourceKind::Window => (
                        if self.s.window_label.is_empty() { self.s.window_query.clone() } else { self.s.window_label.clone() },
                        self.s
                            .window_crop
                            .map(|r| format!("fragment {} × {} w oknie", r.2, r.3))
                            .unwrap_or("całe okno · czyta też zasłonięte".into()),
                    ),
                };
                ui.label(RichText::new(title).font(semibold(14.0)));
                ui.label(RichText::new(sub).small().color(theme::MUTED));
                if ui
                    .add(
                        egui::Button::new(RichText::new("Wybierz, co czytać…").font(semibold(14.0)).color(theme::ACCENT))
                            .fill(theme::ACCENT.gamma_multiply(0.12))
                            .stroke(Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.5)))
                            .min_size(Vec2::new(ui.available_width(), 34.0)),
                    )
                    .clicked()
                {
                    self.open_picker(&ctx);
                }
                if self.s.source == SourceKind::Screen {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Zrzut").color(theme::MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            segmented(
                                ui,
                                &mut self.s.capture,
                                &[
                                    (CaptureMode::Cpu, "CPU", "klasyczny zrzut co interwał, ~15–20 ms"),
                                    (CaptureMode::Gpu, "GPU", "ScreenCaptureKit / DXGI: ~1,5 ms, klatki tylko przy zmianie"),
                                ],
                            );
                        });
                    });
                }
            });

            section(ui, "GŁOS");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ComboBox::from_id_salt("backend")
                    .width(ui.available_width())
                    .selected_text(backend_name(self.s.backend))
                    .show_ui(ui, |ui| {
                        for b in [Backend::System, Backend::Piper, Backend::Openai, Backend::Elevenlabs] {
                            ui.selectable_value(&mut self.s.backend, b, backend_name(b));
                        }
                    });
                let hint = match self.s.backend {
                    Backend::System => "głos, np. Zosia (puste = automatycznie)",
                    Backend::Piper => "ścieżka do modelu .onnx",
                    Backend::Openai => "głos, np. alloy, nova",
                    Backend::Elevenlabs => "voice_id",
                };
                ui.add(egui::TextEdit::singleline(&mut self.s.voice).hint_text(hint).desired_width(f32::INFINITY));
                if matches!(self.s.backend, Backend::Openai | Backend::Elevenlabs) {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.s.model)
                            .hint_text("model (puste = domyślny)")
                            .desired_width(f32::INFINITY),
                    );
                    let var = if self.s.backend == Backend::Openai { "OPENAI_API_KEY" } else { "ELEVENLABS_API_KEY" };
                    if std::env::var(var).is_ok() {
                        ui.label(RichText::new(format!("Klucz {var} jest ustawiony")).small().color(theme::VOICE));
                    } else {
                        ui.label(RichText::new(format!("Ustaw zmienną {var}, żeby użyć tego głosu")).small().color(theme::ERR));
                    }
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Język").color(theme::MUTED));
                    ui.add(egui::TextEdit::singleline(&mut self.s.lang).desired_width(36.0));
                    if self.s.backend == Backend::System {
                        ui.checkbox(&mut self.s.use_rate, "Tempo");
                    }
                });
                if self.s.backend == Backend::System && self.s.use_rate {
                    ui.add(egui::Slider::new(&mut self.s.rate, 0.1..=1.0).show_value(false));
                }
            });

            section(ui, "CZYTANIE");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                labeled_slider(ui, "Zrzut co", &mut self.s.interval_ms, 20..=500, "ms");
                ui.label(RichText::new("Czekaj, aż tekst przestanie się dopisywać").color(theme::MUTED));
                segmented(
                    ui,
                    &mut self.s.stable,
                    &[
                        (1, "Od razu", "czyta pierwszy odczyt"),
                        (2, "1 odczyt", "dla napisów pisanych literka po literce"),
                        (3, "2 odczyty", "bardzo wolno pisane napisy"),
                    ],
                );
                labeled_slider_f(ui, "Czułość zmian", &mut self.s.diff, 0.2..=5.0);
                ui.checkbox(&mut self.s.strip_names, "Pomijaj imię postaci („Imię:”)");
                ui.collapsing(RichText::new("Zaawansowane").color(theme::MUTED), |ui| {
                    ui.checkbox(&mut self.s.ocr_fast, "Szybki OCR (gubi polskie znaki)");
                    labeled_slider_f(ui, "Powiększenie do OCR", &mut self.s.upscale, 1.0..=3.0);
                });
            });

            section(ui, "BIBLIOTEKA GAMEREADERA");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Nagrania output1 (N).ogg grają, gdy kwestia pasuje; resztę czyta głos na żywo.")
                        .small()
                        .color(theme::MUTED),
                );
                path_row(ui, "Dialogi", &mut self.s.text_file, false);
                path_row(ui, "Audio", &mut self.s.audio_dir, true);
                path_row(ui, "Imiona", &mut self.s.names_file, false);
                ui.checkbox(&mut self.s.no_fallback, "Tylko nagrania, bez głosu na żywo");
                if ghost_button(ui, "Wczytaj preset .json…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("preset", &["json"]).pick_file() {
                        self.load_preset(p);
                    }
                }
            });
            ui.add_space(8.0);
        });
    }

    // ------------------------------------------------------------------ main area

    fn ui_main(&mut self, ui: &mut egui::Ui) {
        // live preview: what the reader sees, with the recognized text as a subtitle
        if let Some(r) = &self.reader {
            if self.preview_at.elapsed() > Duration::from_millis(250) {
                if let Some(img) = r.latest_frame() {
                    let t = load_tex(ui.ctx(), "preview", &img);
                    self.source_thumb = Some(t.clone());
                    self.preview = Some(t);
                }
                self.preview_at = Instant::now();
            }
        }
        section(ui, "TERAZ NA EKRANIE");
        card().fill(theme::BG).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let h = 190.0;
            let area = Rect::from_min_size(ui.cursor().min, Vec2::new(ui.available_width(), h));
            ui.allocate_rect(area, Sense::hover());
            match &self.preview {
                Some(t) if self.reader.is_some() => {
                    let r = fit(t.size_vec2(), area);
                    ui.painter().image(t.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                }
                _ => {
                    ui.painter().text(
                        area.center() - Vec2::new(0.0, 14.0),
                        egui::Align2::CENTER_CENTER,
                        if self.source_ready() { "Naciśnij Start, żeby zacząć czytać" } else { "Wybierz, co czytać, w panelu po lewej" },
                        FontId::proportional(15.0),
                        theme::MUTED,
                    );
                }
            }
            let text = self.reader.as_ref().map(|r| r.last_text.clone()).unwrap_or_default();
            if !text.is_empty() {
                // rendered the way games show subtitles: centered, light text on a dark band
                let galley = ui.painter().layout(
                    text,
                    FontId::proportional(17.0),
                    Color32::WHITE,
                    area.width() - 60.0,
                );
                let band = Rect::from_center_size(
                    Pos2::new(area.center().x, area.max.y - galley.size().y / 2.0 - 14.0),
                    galley.size() + Vec2::new(28.0, 14.0),
                );
                ui.painter().rect_filled(band, CornerRadius::same(8), theme::SUB_BG);
                ui.painter().galley(band.center() - galley.size() / 2.0, galley, Color32::WHITE);
            }
        });

        // latency of the last read line
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let (total, cap, ocr, tts, file) = self.last_read.unwrap_or((0.0, 0.0, 0.0, None, false));
            let have = self.last_read.is_some();
            let v = |x: f64| if have { format!("{x:.0} ms") } else { "—".into() };
            stat(ui, "Zrzut", &v(cap), theme::TEXT);
            stat(ui, "Rozpoznanie", &v(ocr), theme::TEXT);
            stat(
                ui,
                if file { "Nagranie" } else { "Start głosu" },
                &if file { if have { "plik".into() } else { "—".into() } } else { tts.map(v).unwrap_or("—".into()) },
                theme::TEXT,
            );
            stat(ui, "Od tekstu do głosu", &v(total), theme::ACCENT);
        });

        ui.add_space(2.0);
        ui.horizontal(|ui| {
            section(ui, "PRZECZYTANE");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("Wyczyść").clicked() {
                    self.log.clear();
                }
            });
        });
        card().inner_margin(Margin::symmetric(6, 6)).show(ui, |ui| {
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if self.log.is_empty() {
                    ui.add_space(12.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("Tu pojawią się przeczytane kwestie z czasami.").color(theme::MUTED));
                    });
                }
                for item in &self.log {
                    log_row(ui, item);
                }
            });
        });
    }

    // ------------------------------------------------------------------ source picker dialog

    fn ui_picker(&mut self, ctx: &egui::Context) {
        let Some(p) = self.picker.as_mut() else { return };
        while let Ok(t) = p.rx.try_recv() {
            let tex = t.img.as_ref().map(|i| load_tex(ctx, "thumb", i));
            let aspect = t.img.as_ref().map(|i| i.width() as f32 / i.height().max(1) as f32).unwrap_or(1.6);
            p.items.push((t.kind, tex, aspect));
        }
        let mut close = false;
        let mut choose: Option<ThumbKind> = None;
        let mut crop_result: Option<Option<(i32, i32, u32, u32)>> = None;
        let screen_size = ctx.content_rect().size();
        let modal = egui::Modal::new(egui::Id::new("source_picker"))
            .backdrop_color(Color32::from_black_alpha(170))
            .frame(
                egui::Frame::new()
                    .fill(theme::PANEL)
                    .stroke(Stroke::new(1.0, theme::LINE))
                    .corner_radius(CornerRadius::same(16))
                    .inner_margin(Margin::same(22)),
            );
        let resp = modal.show(ctx, |ui| {
            let w = (screen_size.x - 120.0).clamp(620.0, 980.0);
            let h = (screen_size.y - 140.0).clamp(420.0, 640.0);
            ui.set_width(w);
            ui.set_height(h);
            if let Some((framer, info)) = p.crop.as_mut() {
                ui.label(RichText::new("Zaznacz miejsce z napisami").font(grotesk(22.0)));
                ui.label(
                    RichText::new(format!("{} — przeciągnij ramkę albo czytaj całe okno.", info.label()))
                        .color(theme::MUTED),
                );
                let area = Rect::from_min_size(ui.cursor().min, Vec2::new(w, h - 120.0));
                ui.allocate_rect(area, Sense::hover());
                framer_ui(ui, framer, area, false);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ghost_button(ui, "Wstecz").clicked() {
                        crop_result = Some(None);
                        close = false;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if accent_button(ui, "Zatwierdź fragment", framer.sel.is_some()).clicked() {
                            let f = framer.sel.unwrap();
                            crop_result = Some(Some((
                                (f.min.x * info.w as f32) as i32,
                                (f.min.y * info.h as f32) as i32,
                                ((f.width() * info.w as f32) as u32).max(8),
                                ((f.height() * info.h as f32) as u32).max(8),
                            )));
                        }
                        if ghost_button(ui, "Czytaj całe okno").clicked() {
                            crop_result = Some(Some((-1, -1, 0, 0)));
                        }
                    });
                });
                return;
            }

            ui.label(RichText::new("Co ma czytać GameReader?").font(grotesk(22.0)));
            ui.label(
                RichText::new("Wybierz ekran albo okno gry. W następnym kroku zaznaczysz miejsce, gdzie pojawiają się napisy.")
                    .color(theme::MUTED),
            );
            ui.add_space(4.0);
            let n_screens = p.items.iter().filter(|i| matches!(i.0, ThumbKind::Monitor(_))).count();
            let n_windows = p.items.len() - n_screens;
            let before = p.tab;
            segmented(
                ui,
                &mut p.tab,
                &[
                    (PickTab::Screens, &format!("Cały ekran  {n_screens}"), "fragment ekranu"),
                    (PickTab::Windows, &format!("Okna  {n_windows}"), "okno gry, czytane nawet gdy zasłonięte"),
                ],
            );
            if before != p.tab {
                p.selected = None;
            }
            ui.add_space(6.0);
            let grid_h = h - 150.0;
            egui::ScrollArea::vertical().max_height(grid_h).auto_shrink([false, false]).show(ui, |ui| {
                let cols = 3usize;
                let gap = 14.0;
                let cw = ((ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32).floor();
                let ch = cw * 0.62 + 40.0;
                let visible: Vec<usize> = p
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| match p.tab {
                        PickTab::Screens => matches!(it.0, ThumbKind::Monitor(_)),
                        PickTab::Windows => matches!(it.0, ThumbKind::Window(_)),
                    })
                    .map(|(i, _)| i)
                    .collect();
                if visible.is_empty() {
                    ui.add_space(30.0);
                    ui.vertical_centered(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Szukam ekranów i okien…").color(theme::MUTED));
                    });
                }
                for row in visible.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &i in row {
                            let (kind, tex, _) = &p.items[i];
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(cw, ch), Sense::click());
                            let sel = p.selected == Some(i);
                            let hover = resp.hovered();
                            let painter = ui.painter_at(rect.expand(3.0));
                            painter.rect_filled(rect, CornerRadius::same(12), if hover || sel { theme::CARD_HI } else { theme::CARD });
                            if sel || hover {
                                painter.rect_stroke(
                                    rect,
                                    CornerRadius::same(12),
                                    Stroke::new(if sel { 2.5 } else { 1.0 }, if sel { theme::ACCENT } else { theme::LINE }),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            let img_area = Rect::from_min_size(rect.min + Vec2::splat(10.0), Vec2::new(cw - 20.0, ch - 50.0));
                            painter.rect_filled(img_area, CornerRadius::same(7), theme::BG);
                            match tex {
                                Some(t) => {
                                    let r = fit(t.size_vec2(), img_area.shrink(3.0));
                                    painter.image(t.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                                }
                                None => {
                                    painter.text(img_area.center(), egui::Align2::CENTER_CENTER, "brak podglądu", FontId::proportional(12.0), theme::MUTED);
                                }
                            }
                            let label = match kind {
                                ThumbKind::Monitor(m) => format!("{}  {}×{}", if m.name.is_empty() { "Ekran" } else { &m.name }, m.w, m.h),
                                ThumbKind::Window(w) => w.label(),
                            };
                            let galley = painter.layout(label, FontId::proportional(13.0), theme::TEXT, cw - 20.0);
                            let galley = if galley.rows.len() > 1 {
                                // keep one line: truncate
                                let mut job = egui::text::LayoutJob::single_section(
                                    match kind {
                                        ThumbKind::Monitor(m) => m.name.clone(),
                                        ThumbKind::Window(w) => w.label(),
                                    },
                                    egui::TextFormat::simple(FontId::proportional(13.0), theme::TEXT),
                                );
                                job.wrap = egui::text::TextWrapping::truncate_at_width(cw - 20.0);
                                painter.layout_job(job)
                            } else {
                                galley
                            };
                            painter.galley(Pos2::new(rect.min.x + 10.0, img_area.max.y + 10.0), galley, theme::TEXT);
                            if resp.clicked() {
                                p.selected = Some(i);
                            }
                            if resp.double_clicked() {
                                choose = Some(kind.clone());
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ghost_button(ui, "Anuluj").clicked() {
                    close = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if accent_button(ui, "Dalej", p.selected.is_some()).clicked() {
                        choose = p.selected.map(|i| p.items[i].0.clone());
                    }
                });
            });
        });
        if resp.should_close() {
            close = true;
        }

        // results
        if let Some(r) = crop_result {
            if let Some((_, info)) = p.crop.take() {
                match r {
                    None => {} // back to the grid
                    Some(c) => {
                        self.s.source = SourceKind::Window;
                        self.s.window_query = info.query();
                        self.s.window_label = info.label();
                        self.s.window_crop = if c.2 == 0 { None } else { Some(c) };
                        self.source_thumb = None;
                        close = true;
                    }
                }
            }
        }
        if let Some(kind) = choose {
            match kind {
                ThumbKind::Monitor(m) => {
                    self.picker = None;
                    self.begin_screen_framing(ctx, m);
                    return;
                }
                ThumbKind::Window(w) => match capture::WindowCapturer::find(&w.query(), None).and_then(|c| c.grab()) {
                    Ok(img) => {
                        let tex = load_tex(ctx, "crop", &img);
                        if let Some(p) = self.picker.as_mut() {
                            p.crop = Some((Framer { tex, drag: None, sel: None }, w));
                        }
                    }
                    Err(e) => self.push(LogItem::Error(format!("Zrzut okna nie wyszedł: {e:#}"))),
                },
            }
        }
        if close {
            self.picker = None;
        }
    }

    fn ui_screen_framer(&mut self, ui: &mut egui::Ui) {
        let Some((framer, m)) = self.screen_framer.as_mut() else { return };
        let area = ui.max_rect();
        framer_ui(ui, framer, area, true);
        let mut result = None;
        let bar = Rect::from_center_size(Pos2::new(area.center().x, area.min.y + 48.0), Vec2::new(620.0, 56.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(bar), |ui| {
            egui::Frame::new()
                .fill(theme::PANEL)
                .stroke(Stroke::new(1.0, theme::LINE))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::symmetric(16, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Obrysuj miejsce, gdzie pojawiają się napisy").font(semibold(14.0)));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if accent_button(ui, "Zatwierdź  ⏎", framer.sel.is_some()).clicked() {
                                result = Some(true);
                            }
                            if ghost_button(ui, "Anuluj").clicked() {
                                result = Some(false);
                            }
                        });
                    });
                });
        });
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) && framer.sel.is_some() {
            result = Some(true);
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            result = Some(false);
        }
        if let Some(accept) = result {
            if accept {
                if let Some(f) = framer.sel {
                    let r = (
                        m.x + (f.min.x * m.w as f32) as i32,
                        m.y + (f.min.y * m.h as f32) as i32,
                        ((f.width() * m.w as f32) as u32).max(8),
                        ((f.height() * m.h as f32) as u32).max(8),
                    );
                    self.s.region = Some(r);
                    self.s.source = SourceKind::Screen;
                    self.s.monitor_name = m.name.clone();
                    self.source_thumb = None;
                }
            }
            self.screen_framer = None;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            self.fullscreen = false;
        }
    }
}

/// Image with a draggable selection frame; everything outside the frame is dimmed.
fn framer_ui(ui: &mut egui::Ui, f: &mut Framer, area: Rect, fill: bool) {
    let rect = if fill { area } else { fit(f.tex.size_vec2(), area) };
    let resp = ui.interact(rect, ui.make_persistent_id(("framer", fill)), Sense::drag());
    let painter = ui.painter_at(area);
    if !fill {
        painter.rect_filled(area, CornerRadius::same(10), theme::BG);
    }
    painter.image(f.tex.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
    if resp.drag_started() {
        if let Some(pos) = resp.interact_pointer_pos() {
            f.drag = Some((pos, pos));
        }
    }
    if resp.dragged() {
        if let (Some((a, _)), Some(pos)) = (f.drag, resp.interact_pointer_pos()) {
            f.drag = Some((a, pos.clamp(rect.min, rect.max)));
        }
    }
    if resp.drag_stopped() {
        if let Some((a, b)) = f.drag.take() {
            let r = Rect::from_two_pos(a, b);
            if r.width() > 4.0 && r.height() > 4.0 {
                f.sel = Some(Rect::from_min_max(
                    Pos2::new((r.min.x - rect.min.x) / rect.width(), (r.min.y - rect.min.y) / rect.height()),
                    Pos2::new((r.max.x - rect.min.x) / rect.width(), (r.max.y - rect.min.y) / rect.height()),
                ));
            }
        }
    }
    let sel_px = f.drag.map(|(a, b)| Rect::from_two_pos(a, b)).or_else(|| {
        f.sel.map(|s| {
            Rect::from_min_max(
                rect.min + Vec2::new(s.min.x * rect.width(), s.min.y * rect.height()),
                rect.min + Vec2::new(s.max.x * rect.width(), s.max.y * rect.height()),
            )
        })
    });
    let dim = Color32::from_black_alpha(130);
    match sel_px {
        Some(s) => {
            painter.rect_filled(Rect::from_min_max(rect.min, Pos2::new(rect.max.x, s.min.y)), 0.0, dim);
            painter.rect_filled(Rect::from_min_max(Pos2::new(rect.min.x, s.max.y), rect.max), 0.0, dim);
            painter.rect_filled(Rect::from_min_max(Pos2::new(rect.min.x, s.min.y), Pos2::new(s.min.x, s.max.y)), 0.0, dim);
            painter.rect_filled(Rect::from_min_max(Pos2::new(s.max.x, s.min.y), Pos2::new(rect.max.x, s.max.y)), 0.0, dim);
            painter.rect_stroke(s, CornerRadius::same(4), Stroke::new(2.5, theme::ACCENT), egui::StrokeKind::Outside);
            // corner handles
            for c in [s.left_top(), s.right_top(), s.left_bottom(), s.right_bottom()] {
                painter.circle_filled(c, 5.0, theme::ACCENT);
            }
        }
        None => {
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(70));
        }
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    }
}

fn stat(ui: &mut egui::Ui, label: &str, value: &str, color: Color32) {
    card().inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_min_width(118.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(label).small().color(theme::MUTED));
            ui.label(RichText::new(value).font(grotesk(20.0)).color(color));
        });
    });
}

fn log_row(ui: &mut egui::Ui, item: &LogItem) {
    match item {
        LogItem::Info(t) => {
            ui.label(RichText::new(t).small().color(theme::MUTED));
        }
        LogItem::Error(t) => {
            ui.label(RichText::new(t).color(theme::ERR));
        }
        LogItem::Read { no, file, text, total, cap, ocr, tts, line_no } => {
            egui::Frame::new()
                .fill(theme::BG.gamma_multiply(0.6))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{no:>3}")).monospace().color(theme::MUTED));
                        let (tag, col) = if *file {
                            (format!("PLIK {}", line_no.unwrap_or(0)), theme::FILE)
                        } else {
                            ("GŁOS".to_string(), theme::VOICE)
                        };
                        egui::Frame::new()
                            .fill(col.gamma_multiply(0.16))
                            .corner_radius(CornerRadius::same(5))
                            .inner_margin(Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(RichText::new(tag).font(semibold(11.0)).color(col));
                            });
                        let tip = format!(
                            "zrzut {cap:.0} ms · rozpoznanie {ocr:.0} ms{}",
                            tts.map(|t| format!(" · start głosu {t:.0} ms")).unwrap_or_default()
                        );
                        let text_w = (ui.available_width() - 70.0).max(40.0);
                        ui.allocate_ui_with_layout(Vec2::new(text_w, 20.0), Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(text)).truncate()).on_hover_text(text);
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(format!("{total:.0} ms")).monospace().color(theme::ACCENT)).on_hover_text(tip);
                        });
                    });
                });
        }
    }
}

fn labeled_slider(ui: &mut egui::Ui, label: &str, v: &mut u64, range: std::ops::RangeInclusive<u64>, unit: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).color(theme::MUTED));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(format!("{v} {unit}")).monospace());
        });
    });
    ui.add(egui::Slider::new(v, range).show_value(false));
}

fn labeled_slider_f(ui: &mut egui::Ui, label: &str, v: &mut f32, range: std::ops::RangeInclusive<f32>) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).color(theme::MUTED));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(format!("{v:.1}")).monospace());
        });
    });
    ui.add(egui::Slider::new(v, range).show_value(false));
}

fn backend_name(b: Backend) -> &'static str {
    match b {
        Backend::System => "Głos systemowy · darmowy",
        Backend::Piper => "Piper · darmowy, lokalny",
        Backend::Openai => "OpenAI · płatny",
        Backend::Elevenlabs => "ElevenLabs · płatny",
    }
}

fn path_row(ui: &mut egui::Ui, label: &str, val: &mut String, dir: bool) {
    ui.horizontal(|ui| {
        ui.add_sized([52.0, 24.0], egui::Label::new(RichText::new(label).color(theme::MUTED)));
        let shown = if val.is_empty() {
            "nie wybrano".to_string()
        } else {
            std::path::Path::new(val.as_str()).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or(val.clone())
        };
        let w = ui.available_width() - 64.0;
        let b = egui::Button::new(RichText::new(shown).color(if val.is_empty() { theme::MUTED } else { theme::TEXT }))
            .min_size(Vec2::new(w, 26.0))
            .truncate();
        if ui.add(b).on_hover_text(val.as_str()).clicked() {
            let p = if dir { rfd::FileDialog::new().pick_folder() } else { rfd::FileDialog::new().pick_file() };
            if let Some(p) = p {
                *val = p.display().to_string();
            }
        }
        if !val.is_empty() && ui.small_button("✕").on_hover_text("usuń").clicked() {
            val.clear();
        }
    });
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some((dir, stage, at)) = self.shots.clone() {
            let wait = [Duration::from_secs(10), Duration::from_secs(4), Duration::from_secs(2)];
            if at.elapsed() >= wait[stage as usize] {
                match stage {
                    0 => {
                        ctx.request_screenshot(save_shot(dir.join("gui-czytanie.png")));
                        self.shots = Some((dir, 1, Instant::now()));
                    }
                    1 => {
                        self.open_picker(ctx);
                        if let Some(p) = self.picker.as_mut() {
                            p.tab = PickTab::Screens;
                        }
                        self.shots = Some((dir, 2, Instant::now()));
                    }
                    _ => {
                        if let Some(p) = self.picker.as_mut() {
                            p.selected = p.items.iter().position(|i| matches!(i.0, ThumbKind::Monitor(_)));
                        }
                        ctx.request_screenshot(save_shot(dir.join("gui-wybor-zrodla.png")));
                        self.shots = None;
                        let c = ctx.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(1500));
                            c.send_viewport_cmd(egui::ViewportCommand::Close);
                        });
                    }
                }
            }
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        // monitor screenshot for framing arrived -> show it fullscreen
        if let Some(rx) = &self.shot_rx {
            if let Ok(r) = rx.try_recv() {
                self.shot_rx = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                match r {
                    Ok((img, m)) => {
                        let tex = load_tex(ctx, "frame", &img);
                        self.screen_framer = Some((Framer { tex, drag: None, sel: None }, m));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        self.fullscreen = true;
                    }
                    Err(e) => self.push(LogItem::Error(format!("Zrzut ekranu nie wyszedł: {e}"))),
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }
        // drive the reading engine
        if let Some(r) = self.reader.as_mut() {
            let evs = r.tick();
            for e in evs {
                match e {
                    ReadEvent::Tts { no, text, cap_ms, ocr_ms, tts_ms, total_ms } => {
                        self.last_read = Some((total_ms, cap_ms, ocr_ms, Some(tts_ms), false));
                        self.push(LogItem::Read { no, file: false, text, total: total_ms, cap: cap_ms, ocr: ocr_ms, tts: Some(tts_ms), line_no: None });
                    }
                    ReadEvent::File { no, line_no, text, cap_ms, ocr_ms, total_ms, .. } => {
                        self.last_read = Some((total_ms, cap_ms, ocr_ms, None, true));
                        self.push(LogItem::Read { no, file: true, text, total: total_ms, cap: cap_ms, ocr: ocr_ms, tts: None, line_no: Some(line_no) });
                    }
                    ReadEvent::NoMatch { text, .. } => self.push(LogItem::Info(format!("brak w bibliotece: «{text}»"))),
                    ReadEvent::Error(e) => self.push(LogItem::Error(e)),
                    ReadEvent::Debug(_) => {}
                }
            }
            // ~60 Hz polling while reading; the heavy work runs on the engine's own threads
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.screen_framer.is_some() {
            egui::CentralPanel::default().frame(egui::Frame::NONE.fill(Color32::BLACK)).show(ui, |ui| {
                self.ui_screen_framer(ui);
            });
            return;
        }
        egui::Panel::top("header")
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(18, 12))
                    .stroke(Stroke::new(1.0, theme::LINE)),
            )
            .show(ui, |ui| self.ui_header(ui));
        egui::Panel::left("settings")
            .resizable(false)
            .exact_size(340.0)
            .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(Margin::symmetric(16, 10)))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.ui_sidebar(ui));
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::symmetric(20, 10)))
            .show(ui, |ui| self.ui_main(ui));
        let ctx = ui.ctx().clone();
        self.ui_picker(&ctx);
        if self.picker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "settings", &self.s);
    }

    fn on_exit(&mut self) {
        self.stop();
    }
}
