//! Desktop GUI (egui/eframe): pick what to read (screen region or game window), voice and
//! reading settings, old GameReader library, start/stop, live preview and log.
//!
//! The reading engine runs on the GUI (main) thread through `Reader::tick()` — the heavy work
//! (capture, OCR, network TTS) already lives on background threads inside the engine; the main
//! thread is needed for OS speech callbacks on macOS.

use crate::capture::{self, CaptureMode, MonitorInfo, Region, WindowInfo};
use crate::engine::{ReadEvent, Reader, ReaderConfig};
use crate::library::Preset;
use crate::ocr::OcrOptions;
use crate::pipeline::FrameSpec;
use crate::tts::{Backend, TtsConfig};
use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, TextureHandle, Vec2};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

const MAX_LOG: usize = 400;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum SourceKind {
    Screen,
    Window,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    source: SourceKind,
    monitor: usize,
    /// global screen region (x, y, w, h)
    region: Option<(i32, i32, u32, u32)>,
    capture: CaptureMode,
    window_query: String,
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
            monitor: 0,
            region: None,
            capture: CaptureMode::Gpu,
            window_query: String::new(),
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

/// Region picker shown over a screenshot (full screen) or a window image (in the panel).
struct Picker {
    tex: TextureHandle,
    target: PickTarget,
    drag: Option<(Pos2, Pos2)>,
    /// selection as fractions of the image (0..1)
    sel: Option<Rect>,
}

enum PickTarget {
    /// monitor origin and size in monitor units
    Screen { x: i32, y: i32, w: u32, h: u32 },
    /// window size in window units
    Window { w: u32, h: u32 },
}

struct App {
    s: Settings,
    reader: Option<Reader>,
    log: Vec<String>,
    status: String,
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    preview: Option<TextureHandle>,
    preview_at: Instant,
    picker: Option<Picker>,
    /// screenshot being taken while our window is hidden
    shot_rx: Option<Receiver<Result<(RgbaImage, MonitorInfo), String>>>,
    fullscreen: bool,
}

pub fn run() -> anyhow::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("GameReader-rs")
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "GameReader-rs",
        opts,
        Box::new(|cc| {
            let s: Settings = cc.storage.and_then(|st| eframe::get_value(st, "settings")).unwrap_or_default();
            Ok(Box::new(App::new(s)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI: {e}"))
}

impl App {
    fn new(s: Settings) -> Self {
        Self {
            s,
            reader: None,
            log: vec![],
            status: "Gotowy. Wybierz, co czytać, i naciśnij Start.".into(),
            monitors: capture::monitor_infos(),
            windows: capture::window_infos(),
            preview: None,
            preview_at: Instant::now(),
            picker: None,
            shot_rx: None,
            fullscreen: false,
        }
    }

    fn push_log(&mut self, l: String) {
        self.log.push(l);
        if self.log.len() > MAX_LOG {
            let cut = self.log.len() - MAX_LOG;
            self.log.drain(..cut);
        }
    }

    fn config(&self) -> Result<ReaderConfig, String> {
        let s = &self.s;
        let (source, source_desc) = match s.source {
            SourceKind::Screen => {
                let r = s.region.ok_or("Najpierw zaznacz obszar ekranu.")?;
                let region = to_region(r);
                (FrameSpec::Screen { region, mode: s.capture }, format!("ekran {region} ({:?})", s.capture))
            }
            SourceKind::Window => {
                if s.window_query.trim().is_empty() {
                    return Err("Najpierw wybierz okno gry.".into());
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
                    self.push_log(h);
                }
                self.status = "Czytam… (zmiany w ustawieniach działają po ponownym Start)".into();
                self.reader = Some(r);
            }
            Err(e) => {
                self.status = format!("Nie udało się uruchomić: {e}");
                self.push_log(format!("BŁĄD: {e}"));
            }
        }
    }

    fn stop(&mut self) {
        if let Some(mut r) = self.reader.take() {
            r.stop_speech();
            let sum = r.summary();
            for l in sum.lines() {
                self.push_log(l.to_string());
            }
        }
        self.status = "Zatrzymano.".into();
    }

    fn begin_screen_pick(&mut self, ctx: &egui::Context) {
        let Some(m) = self.monitors.get(self.s.monitor).cloned().or_else(|| self.monitors.first().cloned()) else {
            self.status = "Nie znaleziono monitora (zablokowany ekran albo brak uprawnienia do nagrywania ekranu).".into();
            return;
        };
        // hide our window, take the screenshot from a thread, then come back fullscreen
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

    fn begin_window_pick(&mut self, ctx: &egui::Context) {
        match capture::WindowCapturer::find(&self.s.window_query, None).and_then(|w| w.grab().map(|i| (i, w))) {
            Ok((img, _w)) => {
                let info = self.windows.iter().find(|w| w.query() == self.s.window_query).cloned();
                let (ww, wh) = info.map(|i| (i.w, i.h)).unwrap_or((img.width(), img.height()));
                let tex = load_tex(ctx, "pick", &img);
                self.picker = Some(Picker { tex, target: PickTarget::Window { w: ww, h: wh }, drag: None, sel: None });
            }
            Err(e) => self.status = format!("Zrzut okna nie wyszedł: {e:#}"),
        }
    }

    fn finish_pick(&mut self, ctx: &egui::Context, accept: bool) {
        if let Some(p) = self.picker.take() {
            if accept {
                if let Some(f) = p.sel {
                    match p.target {
                        PickTarget::Screen { x, y, w, h } => {
                            let r = (
                                x + (f.min.x * w as f32) as i32,
                                y + (f.min.y * h as f32) as i32,
                                ((f.width() * w as f32) as u32).max(8),
                                ((f.height() * h as f32) as u32).max(8),
                            );
                            self.s.region = Some(r);
                            self.s.source = SourceKind::Screen;
                            self.status = format!("Obszar ekranu: {},{},{},{}", r.0, r.1, r.2, r.3);
                        }
                        PickTarget::Window { w, h } => {
                            let r = (
                                (f.min.x * w as f32) as i32,
                                (f.min.y * h as f32) as i32,
                                ((f.width() * w as f32) as u32).max(8),
                                ((f.height() * h as f32) as u32).max(8),
                            );
                            self.s.window_crop = Some(r);
                            self.s.source = SourceKind::Window;
                            self.status = format!("Obszar w oknie: {},{},{},{}", r.0, r.1, r.2, r.3);
                        }
                    }
                }
            }
        }
        if self.fullscreen {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            self.fullscreen = false;
        }
    }

    fn load_preset(&mut self, path: PathBuf) {
        match Preset::load(&path) {
            Ok(p) => {
                if let Some(r) = p.region() {
                    self.s.region = Some((r.x, r.y, r.w, r.h));
                    self.s.source = SourceKind::Screen;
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
                self.status = format!("Wczytano preset {}", path.display());
            }
            Err(e) => self.status = format!("Preset: {e:#}"),
        }
    }

    // ------------------------------------------------------------------ UI pieces

    fn ui_picker(&mut self, ui: &mut egui::Ui) -> Option<bool> {
        let p = self.picker.as_mut()?;
        let mut result = None;
        let full = matches!(p.target, PickTarget::Screen { .. });
        let avail = ui.available_rect_before_wrap();
        let tex_size = p.tex.size_vec2();
        let rect = if full {
            avail
        } else {
            let scale = (avail.width() / tex_size.x).min((avail.height() - 40.0) / tex_size.y).min(1.0);
            Rect::from_min_size(avail.min + Vec2::new(0.0, 36.0), tex_size * scale)
        };
        let resp = ui.interact(rect, ui.make_persistent_id("picker"), Sense::drag());
        let painter = ui.painter_at(avail);
        painter.image(p.tex.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        if resp.drag_started() {
            if let Some(pos) = resp.interact_pointer_pos() {
                p.drag = Some((pos, pos));
            }
        }
        if resp.dragged() {
            if let (Some((a, _)), Some(pos)) = (p.drag, resp.interact_pointer_pos()) {
                p.drag = Some((a, pos.clamp(rect.min, rect.max)));
            }
        }
        if resp.drag_stopped() {
            if let Some((a, b)) = p.drag {
                let r = Rect::from_two_pos(a, b);
                if r.width() > 4.0 && r.height() > 4.0 {
                    p.sel = Some(Rect::from_min_max(
                        Pos2::new((r.min.x - rect.min.x) / rect.width(), (r.min.y - rect.min.y) / rect.height()),
                        Pos2::new((r.max.x - rect.min.x) / rect.width(), (r.max.y - rect.min.y) / rect.height()),
                    ));
                }
            }
        }
        // dim everything outside the selection
        let sel_px = p.drag.map(|(a, b)| Rect::from_two_pos(a, b)).or_else(|| {
            p.sel.map(|f| {
                Rect::from_min_max(
                    rect.min + Vec2::new(f.min.x * rect.width(), f.min.y * rect.height()),
                    rect.min + Vec2::new(f.max.x * rect.width(), f.max.y * rect.height()),
                )
            })
        });
        let dim = Color32::from_black_alpha(110);
        match sel_px {
            Some(s) => {
                painter.rect_filled(Rect::from_min_max(rect.min, Pos2::new(rect.max.x, s.min.y)), 0.0, dim);
                painter.rect_filled(Rect::from_min_max(Pos2::new(rect.min.x, s.max.y), rect.max), 0.0, dim);
                painter.rect_filled(Rect::from_min_max(Pos2::new(rect.min.x, s.min.y), Pos2::new(s.min.x, s.max.y)), 0.0, dim);
                painter.rect_filled(Rect::from_min_max(Pos2::new(s.max.x, s.min.y), Pos2::new(rect.max.x, s.max.y)), 0.0, dim);
                painter.rect_stroke(s, 2.0, Stroke::new(2.5, Color32::from_rgb(255, 200, 40)), egui::StrokeKind::Outside);
            }
            None => {
                painter.rect_filled(rect, 0.0, dim);
            }
        }
        // instructions bar
        let bar = Rect::from_min_size(avail.min + Vec2::new(16.0, 12.0), Vec2::new(avail.width().min(760.0) - 32.0, 0.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(bar.expand2(Vec2::new(0.0, 30.0))), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Przeciągnij myszką ramkę wokół miejsca, gdzie pojawia się tekst.").strong());
                    if ui.add_enabled(p.sel.is_some(), egui::Button::new("✔ Zatwierdź (Enter)")).clicked() {
                        result = Some(true);
                    }
                    if ui.button("✖ Anuluj (Esc)").clicked() {
                        result = Some(false);
                    }
                });
            });
        });
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) && p.sel.is_some() {
            result = Some(true);
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            result = Some(false);
        }
        result
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui) {
        let running = self.reader.is_some();
        let ctx = ui.ctx().clone();
        ui.add_enabled_ui(!running, |ui| {
            ui.heading("Co czytać");
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.s.source, SourceKind::Screen, "Fragment ekranu");
                ui.radio_value(&mut self.s.source, SourceKind::Window, "Okno gry");
            });
            match self.s.source {
                SourceKind::Screen => {
                    if self.monitors.len() > 1 {
                        let cur = self.monitors.get(self.s.monitor).map(|m| m.name.clone()).unwrap_or_default();
                        egui::ComboBox::from_label("Monitor").selected_text(cur).show_ui(ui, |ui| {
                            for (i, m) in self.monitors.iter().enumerate() {
                                ui.selectable_value(&mut self.s.monitor, i, format!("{} {}x{}", m.name, m.w, m.h));
                            }
                        });
                    }
                    if ui.button("🖱  Zaznacz obszar na ekranie").clicked() {
                        self.begin_screen_pick(&ctx);
                    }
                    ui.label(match self.s.region {
                        Some(r) => format!("Obszar: x {} y {}  {}×{}", r.0, r.1, r.2, r.3),
                        None => "Obszar: nie wybrano".into(),
                    });
                    ui.horizontal(|ui| {
                        ui.label("Zrzut:");
                        ui.radio_value(&mut self.s.capture, CaptureMode::Gpu, "GPU")
                            .on_hover_text("ScreenCaptureKit / DXGI: ~1,5 ms, klatki tylko gdy coś się zmienia");
                        ui.radio_value(&mut self.s.capture, CaptureMode::Cpu, "CPU")
                            .on_hover_text("klasyczny zrzut co interwał (~15–20 ms)");
                    });
                }
                SourceKind::Window => {
                    ui.horizontal(|ui| {
                        let cur = if self.s.window_query.is_empty() { "wybierz okno…".to_string() } else { self.s.window_query.clone() };
                        egui::ComboBox::from_id_salt("win").width(230.0).selected_text(cur).show_ui(ui, |ui| {
                            for w in &self.windows {
                                if ui.selectable_label(self.s.window_query == w.query(), w.label()).clicked() {
                                    self.s.window_query = w.query();
                                    self.s.window_crop = None;
                                }
                            }
                        });
                        if ui.button("🔄").on_hover_text("odśwież listę okien").clicked() {
                            self.windows = capture::window_infos();
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!self.s.window_query.is_empty(), egui::Button::new("🖱  Zaznacz obszar w oknie")).clicked() {
                            self.begin_window_pick(&ctx);
                        }
                        if self.s.window_crop.is_some() && ui.button("całe okno").clicked() {
                            self.s.window_crop = None;
                        }
                    });
                    ui.label(match self.s.window_crop {
                        Some(r) => format!("Obszar w oknie: x {} y {}  {}×{}", r.0, r.1, r.2, r.3),
                        None => "Obszar: całe okno".into(),
                    });
                    ui.small("Okno jest czytane nawet, gdy coś je zasłania.");
                }
            }

            ui.separator();
            ui.heading("Głos");
            egui::ComboBox::from_label("Silnik").selected_text(backend_name(self.s.backend)).show_ui(ui, |ui| {
                for b in [Backend::System, Backend::Piper, Backend::Openai, Backend::Elevenlabs] {
                    ui.selectable_value(&mut self.s.backend, b, backend_name(b));
                }
            });
            let hint = match self.s.backend {
                Backend::System => "nazwa głosu, np. Zosia (puste = automatycznie)",
                Backend::Piper => "ścieżka do modelu .onnx",
                Backend::Openai => "głos, np. alloy, nova",
                Backend::Elevenlabs => "voice_id",
            };
            ui.add(egui::TextEdit::singleline(&mut self.s.voice).hint_text(hint));
            if matches!(self.s.backend, Backend::Openai | Backend::Elevenlabs) {
                ui.add(egui::TextEdit::singleline(&mut self.s.model).hint_text("model (puste = domyślny)"));
                let var = if self.s.backend == Backend::Openai { "OPENAI_API_KEY" } else { "ELEVENLABS_API_KEY" };
                let ok = std::env::var(var).is_ok();
                ui.colored_label(
                    if ok { Color32::from_rgb(80, 180, 90) } else { Color32::from_rgb(220, 120, 60) },
                    if ok { format!("klucz {var}: ustawiony") } else { format!("brak {var} w zmiennych środowiska") },
                );
            }
            if self.s.backend == Backend::System {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.s.use_rate, "Tempo");
                    ui.add_enabled(self.s.use_rate, egui::Slider::new(&mut self.s.rate, 0.1..=1.0));
                });
            }
            ui.horizontal(|ui| {
                ui.label("Język:");
                ui.add(egui::TextEdit::singleline(&mut self.s.lang).desired_width(40.0));
            });

            ui.separator();
            ui.heading("Czytanie");
            ui.add(egui::Slider::new(&mut self.s.interval_ms, 20..=500).text("ms między zrzutami"));
            ui.add(egui::Slider::new(&mut self.s.stable, 1..=4).text("stabilność"))
                .on_hover_text("2 = czekaj, aż tekst przestanie się dopisywać (napisy literka po literce)");
            ui.add(egui::Slider::new(&mut self.s.diff, 0.2..=5.0).text("czułość zmian"))
                .on_hover_text("mniej = reaguje na mniejsze zmiany obrazu");
            ui.checkbox(&mut self.s.strip_names, "Usuwaj imię postaci („Imię:”)");
            ui.checkbox(&mut self.s.ocr_fast, "Szybki OCR (macOS, gubi polskie znaki)");
            ui.add(egui::Slider::new(&mut self.s.upscale, 1.0..=3.0).text("powiększenie do OCR"));

            ui.separator();
            ui.collapsing("Biblioteka starego GameReadera", |ui| {
                ui.small("Plik dialogów + folder z output1 (N).ogg. Gdy kwestia pasuje, gra nagranie; inaczej głos na żywo.");
                path_row(ui, "Dialogi", &mut self.s.text_file, false);
                path_row(ui, "Audio", &mut self.s.audio_dir, true);
                path_row(ui, "Imiona", &mut self.s.names_file, false);
                ui.checkbox(&mut self.s.no_fallback, "Bez głosu na żywo, gdy brak dopasowania");
                if ui.button("📂 Wczytaj preset (.json)").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("preset", &["json"]).pick_file() {
                        self.load_preset(p);
                    }
                }
            });
        });
    }

    fn ui_main(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if self.reader.is_none() {
                let b = egui::Button::new(egui::RichText::new("▶  Start").size(18.0)).min_size(Vec2::new(120.0, 34.0));
                if ui.add(b).clicked() {
                    self.start();
                }
            } else {
                let b = egui::Button::new(egui::RichText::new("⏹  Stop").size(18.0)).min_size(Vec2::new(120.0, 34.0));
                if ui.add(b).clicked() {
                    self.stop();
                }
                if ui.button("🔁 Powtórz").clicked() {
                    if let Some(r) = self.reader.as_mut() {
                        r.repeat();
                    }
                }
                if ui.button("🔇 Przerwij mowę").clicked() {
                    if let Some(r) = self.reader.as_mut() {
                        r.stop_speech();
                    }
                }
            }
            ui.label(&self.status);
        });
        ui.separator();

        // live preview of what the reader sees
        if let Some(r) = &self.reader {
            if self.preview_at.elapsed() > Duration::from_millis(250) {
                if let Some(img) = r.latest_frame() {
                    self.preview = Some(load_tex(ui.ctx(), "preview", &img));
                }
                self.preview_at = Instant::now();
            }
        }
        if let Some(t) = &self.preview {
            let max_w = ui.available_width();
            let s = t.size_vec2();
            let scale = (max_w / s.x).min(180.0 / s.y).min(1.0);
            ui.image((t.id(), s * scale));
        }
        if let Some(r) = &self.reader {
            ui.label(egui::RichText::new(format!("Na ekranie: {}", r.last_text)).italics());
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.strong("Dziennik");
            if ui.small_button("wyczyść").clicked() {
                self.log.clear();
            }
        });
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            for l in &self.log {
                let c = if l.starts_with("BŁĄD") {
                    Color32::from_rgb(230, 110, 90)
                } else if l.contains("] PLIK") {
                    Color32::from_rgb(120, 190, 255)
                } else if l.contains("] TTS") {
                    Color32::from_rgb(140, 210, 140)
                } else {
                    ui.visuals().text_color()
                };
                ui.label(egui::RichText::new(l).monospace().color(c));
            }
        });
    }
}

fn backend_name(b: Backend) -> &'static str {
    match b {
        Backend::System => "System (darmowy, offline)",
        Backend::Piper => "Piper (darmowy, lokalny)",
        Backend::Openai => "OpenAI (płatny)",
        Backend::Elevenlabs => "ElevenLabs (płatny)",
    }
}

fn path_row(ui: &mut egui::Ui, label: &str, val: &mut String, dir: bool) {
    ui.horizontal(|ui| {
        ui.label(format!("{label}:"));
        ui.add(egui::TextEdit::singleline(val).desired_width(170.0));
        if ui.small_button("…").clicked() {
            let p = if dir { rfd::FileDialog::new().pick_folder() } else { rfd::FileDialog::new().pick_file() };
            if let Some(p) = p {
                *val = p.display().to_string();
            }
        }
        if !val.is_empty() && ui.small_button("✖").clicked() {
            val.clear();
        }
    });
}

fn load_tex(ctx: &egui::Context, name: &str, img: &RgbaImage) -> TextureHandle {
    let ci = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
    ctx.load_texture(name, ci, egui::TextureOptions::LINEAR)
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // screenshot for the region picker arrived -> show it fullscreen
        if let Some(rx) = &self.shot_rx {
            if let Ok(r) = rx.try_recv() {
                self.shot_rx = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                match r {
                    Ok((img, m)) => {
                        let tex = load_tex(ctx, "pick", &img);
                        self.picker = Some(Picker {
                            tex,
                            target: PickTarget::Screen { x: m.x, y: m.y, w: m.w, h: m.h },
                            drag: None,
                            sel: None,
                        });
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        self.fullscreen = true;
                    }
                    Err(e) => self.status = format!("Zrzut ekranu nie wyszedł: {e}"),
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }
        // drive the reading engine
        if let Some(r) = self.reader.as_mut() {
            let evs = r.tick();
            for e in evs {
                if !matches!(e, ReadEvent::Debug(_)) {
                    self.push_log(e.line());
                }
            }
            // ~60 Hz polling while reading; the heavy work runs on the engine's own threads
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.picker.is_some() {
            let mut res = None;
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                res = self.ui_picker(ui);
            });
            if let Some(accept) = res {
                let ctx = ui.ctx().clone();
                self.finish_pick(&ctx, accept);
            }
            return;
        }
        egui::Panel::left("settings").resizable(true).default_size(330.0).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.ui_settings(ui));
        });
        egui::CentralPanel::default().show(ui, |ui| self.ui_main(ui));
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "settings", &self.s);
    }

    fn on_exit(&mut self) {
        self.stop();
    }
}
