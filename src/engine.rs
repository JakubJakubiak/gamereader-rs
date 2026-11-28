//! The reading engine shared by the CLI (`watch`) and the GUI.
//!
//! Owns the capture→OCR pipeline (background threads), the text logic (name stripping,
//! stability, de-duplication), library matching and the speaker. `tick()` is non-blocking
//! and must be called often from the main thread (it also drives TTS completion events).

use crate::library::{is_garbage, normalize_ws, ratio, remove_character_name, Library};
use crate::ocr::{join_lines, OcrOptions};
use crate::pipeline::{FrameSpec, Pipeline};
use crate::tts::{Speaker, Ticket, TtsConfig};
use anyhow::Result;
use image::RgbaImage;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct ReaderConfig {
    pub source: FrameSpec,
    pub source_desc: String,
    pub interval: Duration,
    pub diff: f32,
    pub stable: u32,
    pub strip_names: bool,
    pub no_fallback: bool,
    pub ocr: OcrOptions,
    pub tts: TtsConfig,
    pub text_file: Option<PathBuf>,
    pub audio_dir: Option<PathBuf>,
    pub names_file: Option<PathBuf>,
    pub debug: bool,
}

#[derive(Clone, Debug)]
pub enum ReadEvent {
    /// live TTS started speaking
    Tts { no: u64, text: String, cap_ms: f64, ocr_ms: f64, tts_ms: f64, total_ms: f64 },
    /// a pre-recorded library file started
    File { no: u64, line_no: usize, score: f64, text: String, cap_ms: f64, ocr_ms: f64, total_ms: f64 },
    NoMatch { no: u64, text: String },
    Error(String),
    Debug(String),
}

impl ReadEvent {
    pub fn line(&self) -> String {
        match self {
            ReadEvent::Tts { no, text, cap_ms, ocr_ms, tts_ms, total_ms } => format!(
                "[{no}] TTS | zrzut {cap_ms:.0} ms | OCR {ocr_ms:.0} ms | TTS->dźwięk {tts_ms:.0} ms | razem {total_ms:.0} ms  «{text}»"
            ),
            ReadEvent::File { no, line_no, score, text, cap_ms, ocr_ms, total_ms } => format!(
                "[{no}] PLIK linia {line_no} ({score:.0}%) | zrzut {cap_ms:.0} ms | OCR {ocr_ms:.0} ms | razem {total_ms:.0} ms  «{text}»"
            ),
            ReadEvent::NoMatch { no, text } => format!("[{no}] brak dopasowania w bibliotece: «{text}»"),
            ReadEvent::Error(e) => format!("BŁĄD: {e}"),
            ReadEvent::Debug(d) => format!("  [debug] {d}"),
        }
    }
}

pub struct Stats(pub Vec<f64>);
impl Stats {
    fn sorted(&self) -> Vec<f64> {
        let mut v = self.0.clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v
    }
    pub fn fmt(&self) -> String {
        if self.0.is_empty() {
            return "brak".into();
        }
        let v = self.sorted();
        let p = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
        format!(
            "mediana {:>6.1} ms | min {:>6.1} | p90 {:>6.1} | max {:>6.1} (n={})",
            p(0.5),
            v[0],
            p(0.9),
            v[v.len() - 1],
            v.len()
        )
    }
    pub fn median(&self) -> Option<f64> {
        let v = self.sorted();
        v.get(v.len() / 2).copied()
    }
}

pub struct FilePlayer {
    _sink: rodio::MixerDeviceSink,
    player: rodio::Player,
}

impl FilePlayer {
    pub fn new() -> Result<Self> {
        let mut sink = rodio::DeviceSinkBuilder::open_default_sink()?;
        sink.log_on_drop(false);
        let player = rodio::Player::connect_new(sink.mixer());
        Ok(Self { _sink: sink, player })
    }
    pub fn play(&self, p: &std::path::Path) -> Result<()> {
        let f = std::fs::File::open(p)?;
        let dec = rodio::Decoder::try_from(f).map_err(|e| anyhow::anyhow!("{e}"))?;
        self.player.clear();
        self.player.append(dec);
        self.player.play();
        Ok(())
    }
    pub fn stop(&self) {
        self.player.clear();
        self.player.play();
    }
}

struct Pending {
    ticket: Ticket,
    no: u64,
    t0: Instant,
    cap_ms: f64,
    ocr_ms: f64,
    text: String,
}

pub struct Reader {
    pipe: Pipeline,
    speaker: Speaker,
    files: Option<FilePlayer>,
    lib: Option<Library>,
    names: Vec<String>,
    stable: u32,
    strip_names: bool,
    no_fallback: bool,
    debug: bool,
    interval: Duration,
    candidate: Option<(String, u32)>,
    last_spoken: String,
    pending: Vec<Pending>,
    pub header: Vec<String>,
    /// last recognized text (whatever is on screen now)
    pub last_text: String,
    pub events: u64,
    st_ocr: Stats,
    st_queue: Stats,
    st_tts: Stats,
    st_total: Stats,
    ocr_calls: u64,
}

impl Reader {
    pub fn start(cfg: ReaderConfig) -> Result<Self> {
        let lib = match &cfg.text_file {
            Some(t) => Some(Library::load(t, cfg.names_file.as_deref(), cfg.audio_dir.as_deref())?),
            None => None,
        };
        let names: Vec<String> = lib.as_ref().map(|l| l.names.clone()).unwrap_or_default();
        // TTS first: the OCR warm-up inside the pipeline is the slow part
        let speaker = Speaker::new(cfg.tts.clone())?;
        let files = if lib.is_some() { Some(FilePlayer::new()?) } else { None };
        let pipe = Pipeline::start(cfg.source, cfg.ocr.clone(), cfg.interval, cfg.diff)?;
        let mut header = vec![
            format!(
                "Źródło: {}, interwał {} ms, stabilność {} | wątki: zrzut + OCR + główny (głos)",
                cfg.source_desc,
                cfg.interval.as_millis(),
                cfg.stable
            ),
            format!("OCR: {} (rozgrzewka {:.0} ms)", pipe.ocr_desc, pipe.warmup_ms),
            format!("TTS: {}", speaker.describe()),
        ];
        if let Some(l) = &lib {
            header.push(format!(
                "Biblioteka: {} linii, audio: {}",
                l.len(),
                cfg.audio_dir.as_ref().map(|p| p.display().to_string()).unwrap_or("-".into())
            ));
        }
        Ok(Self {
            pipe,
            speaker,
            files,
            lib,
            names,
            stable: cfg.stable.max(1),
            strip_names: cfg.strip_names || cfg.names_file.is_some(),
            no_fallback: cfg.no_fallback,
            debug: cfg.debug,
            interval: cfg.interval,
            candidate: None,
            last_spoken: String::new(),
            pending: vec![],
            header,
            last_text: String::new(),
            events: 0,
            st_ocr: Stats(vec![]),
            st_queue: Stats(vec![]),
            st_tts: Stats(vec![]),
            st_total: Stats(vec![]),
            ocr_calls: 0,
        })
    }

    pub fn latest_frame(&self) -> Option<Arc<RgbaImage>> {
        self.pipe.last_frame.lock().ok().and_then(|g| g.clone())
    }

    pub fn stop_speech(&mut self) {
        self.speaker.stop();
        if let Some(f) = &self.files {
            f.stop();
        }
    }

    /// Repeat the last spoken line.
    pub fn repeat(&mut self) {
        let t = self.last_spoken.clone();
        if !t.is_empty() {
            self.last_spoken.clear();
            self.candidate = Some((t, self.stable.saturating_sub(1)));
        }
    }

    /// Non-blocking: consume OCR results, speak new lines, report finished TTS starts.
    pub fn tick(&mut self) -> Vec<ReadEvent> {
        let mut out = vec![];
        while let Ok(r) = self.pipe.rx.try_recv() {
            let (t0, cap_ms, ocr_ms) = (r.t0, r.cap_ms, r.ocr_ms);
            self.st_ocr.0.push(ocr_ms);
            self.st_queue.0.push(r.queue_ms);
            self.ocr_calls += 1;
            let mut text = normalize_ws(&join_lines(&r.lines));
            if self.strip_names {
                text = remove_character_name(&text, &self.names);
            }
            if self.debug {
                out.push(ReadEvent::Debug(format!(
                    "changed={} kolejka {:.0} ms ocr {ocr_ms:.0} ms «{text}»",
                    r.changed, r.queue_ms
                )));
            }
            self.last_text = text.clone();
            if text.is_empty() || is_garbage(&text) {
                self.candidate = None;
                continue;
            }
            let n = match &self.candidate {
                Some((c, n)) if *c == text => n + 1, // identical read = text stopped changing
                _ => 1,
            };
            self.candidate = Some((text.clone(), n));
            if n != self.stable || ratio(&text, &self.last_spoken) >= 92.0 {
                continue;
            }
            self.last_spoken = text.clone();
            self.events += 1;
            let no = self.events;
            let mut handled = false;
            if let Some(l) = self.lib.as_mut() {
                if let Some(m) = l.find(&text) {
                    if let Some(a) = &m.audio {
                        self.speaker.stop();
                        match self.files.as_ref().unwrap().play(a) {
                            Ok(()) => {
                                let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
                                self.st_total.0.push(total_ms);
                                out.push(ReadEvent::File {
                                    no,
                                    line_no: m.index + 1,
                                    score: m.score,
                                    text: m.line.clone(),
                                    cap_ms,
                                    ocr_ms,
                                    total_ms,
                                });
                                handled = true;
                            }
                            Err(e) => out.push(ReadEvent::Error(format!("plik {}: {e:#}", a.display()))),
                        }
                    }
                }
                if !handled && self.no_fallback {
                    out.push(ReadEvent::NoMatch { no, text: text.clone() });
                    handled = true;
                }
            }
            if !handled {
                if let Some(f) = &self.files {
                    f.stop();
                }
                match self.speaker.speak(&text) {
                    Ok(ticket) => {
                        self.pending.clear(); // the new utterance interrupted the old one
                        self.pending.push(Pending { ticket, no, t0, cap_ms, ocr_ms, text });
                    }
                    Err(e) => out.push(ReadEvent::Error(format!("TTS: {e:#}"))),
                }
            }
        }
        // ask the capture thread for re-reads while the text is not yet stable
        self.pipe
            .want_more
            .store(self.candidate.as_ref().is_some_and(|c| c.1 < self.stable), Ordering::Relaxed);

        for p in self.pending.iter_mut() {
            p.ticket.poll();
        }
        let (st_tts, st_total) = (&mut self.st_tts, &mut self.st_total);
        self.pending.retain_mut(|p| {
            if let Some(e) = &p.ticket.error {
                out.push(ReadEvent::Error(format!("[{}] TTS: {e}", p.no)));
                return false;
            }
            if let Some(fa) = p.ticket.first_audio {
                let tts_ms = p.ticket.first_audio_ms().unwrap_or(0.0);
                let total_ms = (fa - p.t0).as_secs_f64() * 1000.0;
                st_tts.0.push(tts_ms);
                st_total.0.push(total_ms);
                out.push(ReadEvent::Tts {
                    no: p.no,
                    text: p.text.clone(),
                    cap_ms: p.cap_ms,
                    ocr_ms: p.ocr_ms,
                    tts_ms,
                    total_ms,
                });
                return false;
            }
            true
        });
        out
    }

    pub fn summary(&mut self) -> String {
        self.pipe.shutdown();
        let st_cap = Stats(self.pipe.cap_times.lock().unwrap().clone());
        let frames = self.pipe.frames.load(Ordering::Relaxed);
        let mut s = String::new();
        s += "== Podsumowanie ==\n";
        s += &format!(
            "klatek {frames}, wywołań OCR {} (reszta pominięta przez diff klatek), zastąpionych nowszą klatką {}\n",
            self.ocr_calls,
            self.pipe.dropped.load(Ordering::Relaxed)
        );
        s += &format!("zrzut        {}\n", st_cap.fmt());
        s += &format!("kolejka OCR  {}\n", self.st_queue.fmt());
        s += &format!("OCR          {}\n", self.st_ocr.fmt());
        s += &format!("TTS->dźwięk  {}\n", self.st_tts.fmt());
        s += &format!("razem        {}\n", self.st_total.fmt());
        s += &format!(
            "(do 'razem' doliczyć średnio ~{} ms oczekiwania na następny zrzut po pojawieniu się tekstu{})",
            self.interval.as_millis() / 2,
            if self.stable > 1 {
                format!(" + {} ms za stabilność", (self.stable - 1) as u128 * self.interval.as_millis())
            } else {
                String::new()
            }
        );
        s
    }
}
