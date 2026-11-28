//! Text-to-speech backends. Every `speak()` interrupts the previous utterance and returns a
//! `Ticket` that reports when the first audio actually started (for latency measurement).
//!
//! - `system`     : OS voices (macOS AVSpeechSynthesizer, Windows WinRT/SAPI) — free, offline
//! - `piper`      : Piper local neural TTS (onnx voice, e.g. pl_PL-gosia-medium) — free, offline
//! - `openai`     : OpenAI /v1/audio/speech (streamed PCM)          — OPENAI_API_KEY
//! - `elevenlabs` : ElevenLabs streaming (eleven_flash_v2_5, PCM)    — ELEVENLABS_API_KEY

use anyhow::{anyhow, bail, Context, Result};
use rodio::buffer::SamplesBuffer;
use rodio::{MixerDeviceSink, Player};
use std::io::Read;
use std::num::NonZero;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize)]
pub enum Backend {
    System,
    Piper,
    Openai,
    Elevenlabs,
}

#[derive(Clone, Debug)]
pub struct TtsConfig {
    pub backend: Backend,
    /// system: voice name/id substring; piper: path to .onnx; openai: alloy/nova/...; elevenlabs: voice_id
    pub voice: Option<String>,
    /// language prefix used to auto-pick a system voice ("pl")
    pub lang: String,
    /// system backend rate (backend-specific scale); None = default
    pub rate: Option<f32>,
    /// openai/elevenlabs model override
    pub model: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Event {
    FirstAudio(Instant),
    Done(Instant),
    Error(String),
}

pub struct Ticket {
    pub started: Instant,
    rx: Receiver<Event>,
    pub first_audio: Option<Instant>,
    pub done: Option<Instant>,
    pub error: Option<String>,
}

impl Ticket {
    /// Drain pending events; returns true if something new arrived.
    pub fn poll(&mut self) -> bool {
        let mut any = false;
        while let Ok(e) = self.rx.try_recv() {
            any = true;
            match e {
                Event::FirstAudio(t) => {
                    self.first_audio.get_or_insert(t);
                }
                Event::Done(t) => self.done = Some(t),
                Event::Error(s) => self.error = Some(s),
            }
        }
        any
    }
    pub fn first_audio_ms(&self) -> Option<f64> {
        self.first_audio.map(|t| (t - self.started).as_secs_f64() * 1000.0)
    }
    pub fn finished(&self) -> bool {
        self.done.is_some() || self.error.is_some()
    }
}

struct AudioOut {
    _sink: MixerDeviceSink,
    player: Arc<Player>,
}

pub struct Speaker {
    cfg: TtsConfig,
    sys: Option<tts::Tts>,
    sys_tx: Arc<Mutex<Option<Sender<Event>>>>,
    audio: Option<AudioOut>,
    epoch: Arc<AtomicU64>,
    http: reqwest::blocking::Client,
    sys_voice: Option<String>,
    /// piper: a pre-spawned process that already loaded the model and waits for text on stdin
    piper_warm: Option<std::process::Child>,
}

fn piper_bin() -> String {
    std::env::var("PIPER_BIN").unwrap_or_else(|_| "piper".into())
}

fn piper_model(cfg: &TtsConfig) -> Result<String> {
    cfg.voice
        .clone()
        .or_else(|| std::env::var("PIPER_MODEL").ok())
        .context("piper: podaj --voice ścieżka/do/pl_PL-gosia-medium.onnx albo PIPER_MODEL")
}

fn piper_rate(model: &str) -> u32 {
    std::fs::read_to_string(format!("{model}.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["audio"]["sample_rate"].as_u64())
        .unwrap_or(22050) as u32
}

fn spawn_piper(model: &str) -> Result<std::process::Child> {
    use std::process::{Command, Stdio};
    Command::new(piper_bin())
        .args(["--model", model, "--output-raw"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("uruchomienie piper ({}); ustaw PIPER_BIN", piper_bin()))
}

impl Drop for Speaker {
    fn drop(&mut self) {
        if let Some(mut c) = self.piper_warm.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Speaker {
    pub fn new(cfg: TtsConfig) -> Result<Self> {
        let sys_tx: Arc<Mutex<Option<Sender<Event>>>> = Arc::new(Mutex::new(None));
        let mut sys = None;
        let mut audio = None;
        let mut sys_voice = None;
        match cfg.backend {
            Backend::System => {
                let mut t = tts::Tts::default().map_err(|e| anyhow!("system TTS: {e}"))?;
                let f = t.supported_features();
                if f.utterance_callbacks {
                    let a = sys_tx.clone();
                    t.on_utterance_begin(Some(Box::new(move |_| {
                        if let Some(tx) = a.lock().unwrap().as_ref() {
                            let _ = tx.send(Event::FirstAudio(Instant::now()));
                        }
                    })))
                    .ok();
                    let b = sys_tx.clone();
                    t.on_utterance_end(Some(Box::new(move |_| {
                        if let Some(tx) = b.lock().unwrap().as_ref() {
                            let _ = tx.send(Event::Done(Instant::now()));
                        }
                    })))
                    .ok();
                }
                if let Ok(voices) = t.voices() {
                    let pick = match &cfg.voice {
                        Some(v) => voices.iter().find(|x| {
                            x.name().to_lowercase().contains(&v.to_lowercase()) || x.id() == *v
                        }),
                        None => {
                            let lang = cfg.lang.to_lowercase();
                            // prefer enhanced/premium voices when installed
                            let mut c: Vec<_> =
                                voices.iter().filter(|x| x.language().to_string().to_lowercase().starts_with(&lang)).collect();
                            c.sort_by_key(|x| {
                                let id = x.id().to_lowercase();
                                if id.contains("premium") {
                                    0
                                } else if id.contains("enhanced") {
                                    1
                                } else {
                                    2
                                }
                            });
                            c.first().copied()
                        }
                    };
                    if let Some(v) = pick {
                        t.set_voice(v).ok();
                        sys_voice = Some(format!("{} [{}] {}", v.name(), v.language(), v.id()));
                    }
                }
                if let Some(r) = cfg.rate {
                    t.set_rate(r).ok();
                }
                sys = Some(t);
            }
            _ => {
                let sink = rodio::DeviceSinkBuilder::open_default_sink().context("audio output")?;
                let player = Arc::new(Player::connect_new(sink.mixer()));
                audio = Some(AudioOut { _sink: sink, player });
            }
        }
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        let piper_warm = if cfg.backend == Backend::Piper { Some(spawn_piper(&piper_model(&cfg)?)?) } else { None };
        let s = Self {
            cfg,
            sys,
            sys_tx,
            audio,
            epoch: Arc::new(AtomicU64::new(0)),
            http,
            sys_voice,
            piper_warm,
        };
        s.check_keys()?;
        Ok(s)
    }

    fn check_keys(&self) -> Result<()> {
        match self.cfg.backend {
            Backend::Openai if std::env::var("OPENAI_API_KEY").is_err() => bail!("brak OPENAI_API_KEY w env"),
            Backend::Elevenlabs if std::env::var("ELEVENLABS_API_KEY").is_err() => {
                bail!("brak ELEVENLABS_API_KEY w env")
            }
            _ => Ok(()),
        }
    }

    pub fn describe(&self) -> String {
        match self.cfg.backend {
            Backend::System => format!("system ({})", self.sys_voice.as_deref().unwrap_or("domyślny głos")),
            Backend::Piper => format!("piper ({})", piper_model(&self.cfg).unwrap_or_default()),
            Backend::Openai => format!(
                "openai ({}, {})",
                self.cfg.model.as_deref().unwrap_or("gpt-4o-mini-tts"),
                self.cfg.voice.as_deref().unwrap_or("alloy")
            ),
            Backend::Elevenlabs => format!(
                "elevenlabs ({}, {})",
                self.cfg.model.as_deref().unwrap_or("eleven_flash_v2_5"),
                self.eleven_voice()
            ),
        }
    }

    fn eleven_voice(&self) -> String {
        self.cfg
            .voice
            .clone()
            .or_else(|| std::env::var("ELEVENLABS_VOICE_ID").ok())
            .unwrap_or_else(|| "JBFqnCBsd6RMkjVDRZzb".into())
    }

    pub fn stop(&mut self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(t) = self.sys.as_mut() {
            t.stop().ok();
        }
        if let Some(a) = &self.audio {
            a.player.clear();
            a.player.play();
        }
    }

    pub fn is_busy(&self) -> bool {
        if let Some(t) = &self.sys {
            return t.is_speaking().unwrap_or(false);
        }
        self.audio.as_ref().map(|a| !a.player.empty()).unwrap_or(false)
    }

    /// Interrupts whatever is playing and starts speaking `text`.
    pub fn speak(&mut self, text: &str) -> Result<Ticket> {
        self.stop();
        let my = self.epoch.load(Ordering::SeqCst);
        let (tx, rx) = channel();
        let started = Instant::now();
        match self.cfg.backend {
            Backend::System => {
                *self.sys_tx.lock().unwrap() = Some(tx);
                self.sys
                    .as_mut()
                    .unwrap()
                    .speak(text, true)
                    .map_err(|e| anyhow!("system TTS: {e}"))?;
            }
            backend => {
                let player = self.audio.as_ref().unwrap().player.clone();
                let epoch = self.epoch.clone();
                let http = self.http.clone();
                let text = text.to_string();
                let cfg = self.cfg.clone();
                let eleven_voice = self.eleven_voice();
                let piper_child = if backend == Backend::Piper {
                    let model = piper_model(&cfg)?;
                    let child = match self.piper_warm.take() {
                        Some(c) => c,
                        None => spawn_piper(&model)?,
                    };
                    // pre-load the next one while this utterance plays
                    self.piper_warm = spawn_piper(&model).ok();
                    Some((child, piper_rate(&model)))
                } else {
                    None
                };
                std::thread::spawn(move || {
                    let r = match backend {
                        Backend::Openai => openai(&http, &cfg, &text, &player, &epoch, my, &tx),
                        Backend::Elevenlabs => elevenlabs(&http, &cfg, &eleven_voice, &text, &player, &epoch, my, &tx),
                        Backend::Piper => {
                            let (mut child, rate) = piper_child.unwrap();
                            let r = (|| -> Result<()> {
                                use std::io::Write;
                                let mut stdin = child.stdin.take().context("piper stdin")?;
                                writeln!(stdin, "{}", text.replace('\n', " "))?;
                                drop(stdin);
                                let out = child.stdout.take().context("piper stdout")?;
                                stream_pcm(out, rate, &player, &epoch, my, &tx)
                            })();
                            let _ = child.kill();
                            let _ = child.wait();
                            r
                        }
                        Backend::System => unreachable!(),
                    };
                    match r {
                        Ok(()) => {
                            while !player.empty() && epoch.load(Ordering::SeqCst) == my {
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            let _ = tx.send(Event::Done(Instant::now()));
                        }
                        Err(e) => {
                            let _ = tx.send(Event::Error(format!("{e:#}")));
                        }
                    }
                });
            }
        }
        Ok(Ticket { started, rx, first_audio: None, done: None, error: None })
    }
}

/// Reads 16-bit LE mono PCM from `r` and streams it into the player in small chunks.
fn stream_pcm(
    mut r: impl Read,
    rate: u32,
    player: &Player,
    epoch: &AtomicU64,
    my: u64,
    tx: &Sender<Event>,
) -> Result<()> {
    let mut buf = [0u8; 8192];
    let mut carry: Option<u8> = None;
    let mut acc: Vec<f32> = Vec::with_capacity(8192);
    let mut first = true;
    let ch = NonZero::new(1u16).unwrap();
    let sr = NonZero::new(rate).unwrap();
    // first chunk small (~40 ms) for low latency, then ~120 ms chunks
    let first_min = (rate / 25) as usize;
    let next_min = (rate / 8) as usize;
    loop {
        let n = r.read(&mut buf)?;
        if epoch.load(Ordering::SeqCst) != my {
            return Ok(());
        }
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            match carry.take() {
                None => carry = Some(b),
                Some(lo) => acc.push(i16::from_le_bytes([lo, b]) as f32 / 32768.0),
            }
        }
        let min = if first { first_min } else { next_min };
        if acc.len() >= min {
            player.append(SamplesBuffer::new(ch, sr, std::mem::take(&mut acc)));
            if first {
                let _ = tx.send(Event::FirstAudio(Instant::now()));
                first = false;
            }
        }
    }
    if !acc.is_empty() {
        player.append(SamplesBuffer::new(ch, sr, acc));
        if first {
            let _ = tx.send(Event::FirstAudio(Instant::now()));
        }
    }
    Ok(())
}

fn check_status(resp: reqwest::blocking::Response) -> Result<reqwest::blocking::Response> {
    if resp.status().is_success() {
        Ok(resp)
    } else {
        let s = resp.status();
        let body = resp.text().unwrap_or_default();
        bail!("HTTP {s}: {}", body.chars().take(300).collect::<String>())
    }
}

fn openai(
    http: &reqwest::blocking::Client,
    cfg: &TtsConfig,
    text: &str,
    player: &Player,
    epoch: &AtomicU64,
    my: u64,
    tx: &Sender<Event>,
) -> Result<()> {
    let key = std::env::var("OPENAI_API_KEY")?;
    let body = serde_json::json!({
        "model": cfg.model.as_deref().unwrap_or("gpt-4o-mini-tts"),
        "voice": cfg.voice.as_deref().unwrap_or("alloy"),
        "input": text,
        "response_format": "pcm",
    });
    let resp = http
        .post("https://api.openai.com/v1/audio/speech")
        .bearer_auth(key)
        .json(&body)
        .send()?;
    stream_pcm(check_status(resp)?, 24_000, player, epoch, my, tx)
}

#[allow(clippy::too_many_arguments)]
fn elevenlabs(
    http: &reqwest::blocking::Client,
    cfg: &TtsConfig,
    voice: &str,
    text: &str,
    player: &Player,
    epoch: &AtomicU64,
    my: u64,
    tx: &Sender<Event>,
) -> Result<()> {
    let key = std::env::var("ELEVENLABS_API_KEY")?;
    let body = serde_json::json!({
        "text": text,
        "model_id": cfg.model.as_deref().unwrap_or("eleven_flash_v2_5"),
        "language_code": cfg.lang,
    });
    let url = format!("https://api.elevenlabs.io/v1/text-to-speech/{voice}/stream?output_format=pcm_24000");
    let resp = http.post(url).header("xi-api-key", key).json(&body).send()?;
    stream_pcm(check_status(resp)?, 24_000, player, epoch, my, tx)
}

/// Keep the OS event loop alive while waiting (macOS speech callbacks need the main run loop).
pub fn pump(d: Duration) {
    let deadline = Instant::now() + d;
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSDate, NSRunLoop};
        let rl = NSRunLoop::currentRunLoop();
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let slice = (deadline - now).min(Duration::from_millis(5));
            let date = NSDate::dateWithTimeIntervalSinceNow(slice.as_secs_f64());
            rl.runUntilDate(&date);
            if now.elapsed() < Duration::from_millis(1) {
                std::thread::sleep(slice);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
}
