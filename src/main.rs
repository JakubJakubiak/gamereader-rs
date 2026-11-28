mod capture;
mod engine;
mod gui;
mod library;
mod ocr;
mod pipeline;
mod tts;

use anyhow::{bail, Context, Result};
use capture::{CaptureMode, Capturer, Region};
use clap::{Args, Parser, Subcommand};
use library::Preset;
use ocr::{join_lines, Ocr, OcrOptions};
use pipeline::FrameSpec;
use engine::{ReadEvent, Reader, ReaderConfig, Stats};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tts::{pump, Backend, Speaker, Ticket, TtsConfig};

#[derive(Parser)]
#[command(name = "gamereader-rs", version, about = "Prototyp: czytanie tekstu z ekranu gry na żywo (OCR + TTS) z pomiarem opóźnień")]
struct Cli {
    /// bez komendy = okno programu (GUI)
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Okno programu (domyślne)
    Gui,
    /// Lista monitorów i ich współrzędnych
    Monitors,
    /// Lista okien (do --window)
    Windows,
    /// Wybierz obszar myszką (2 rogi + Enter); wypisuje x,y,w,h
    Pick,
    /// Języki obsługiwane przez systemowy OCR
    Langs,
    /// Głosy systemowego TTS
    Voices {
        #[arg(long, default_value = "pl")]
        lang: String,
    },
    /// OCR pojedynczego obrazu lub obszaru ekranu (z czasami)
    Ocr {
        #[command(flatten)]
        src: SourceArgs,
        #[command(flatten)]
        ocr: OcrArgs,
        #[arg(long, default_value_t = 5)]
        runs: usize,
    },
    /// Powiedz tekst i zmierz czas do pierwszego dźwięku
    Say {
        text: String,
        #[command(flatten)]
        tts: TtsArgs,
        #[arg(long, default_value_t = 3)]
        runs: usize,
    },
    /// Pełny benchmark: przechwytywanie + OCR + każdy backend TTS
    Bench {
        #[command(flatten)]
        src: SourceArgs,
        #[command(flatten)]
        ocr: OcrArgs,
        /// lista backendów: system,piper,openai,elevenlabs
        #[arg(long, value_delimiter = ',', default_value = "system")]
        tts: Vec<Backend>,
        #[arg(long, default_value = "pl")]
        lang: String,
        #[arg(long, default_value_t = 10)]
        runs: usize,
        #[arg(long, default_value_t = 3)]
        tts_runs: usize,
        /// zamiast tekstu z OCR użyj tego
        #[arg(long)]
        text: Option<String>,
    },
    /// Tryb gry: obserwuj obszar i czytaj nowy tekst na żywo
    Watch {
        #[command(flatten)]
        src: SourceArgs,
        #[command(flatten)]
        ocr: OcrArgs,
        #[command(flatten)]
        tts: TtsArgs,
        /// preset starego GameReadera (.json): obszar, plik dialogów, folder audio, imiona
        #[arg(long)]
        preset: Option<PathBuf>,
        /// plik z liniami dialogów (tryb biblioteki)
        #[arg(long)]
        text_file: Option<PathBuf>,
        /// folder z `output1 (N).ogg`
        #[arg(long)]
        audio_dir: Option<PathBuf>,
        /// plik imion postaci
        #[arg(long)]
        names_file: Option<PathBuf>,
        /// co ile ms robić zrzut (wątek zrzutu nie czeka na OCR)
        #[arg(long, default_value_t = 50)]
        interval: u64,
        /// ile identycznych odczytów OCR przed czytaniem (2 = tekst "pisany" literka po literce)
        #[arg(long, default_value_t = 1)]
        stable: u32,
        /// próg zmiany klatki (średnia różnica jasności 0-255); poniżej = brak OCR
        #[arg(long, default_value_t = 0.8)]
        diff: f32,
        /// usuwaj prefiks "Imię:" z tekstu
        #[arg(long)]
        strip_names: bool,
        /// w trybie biblioteki: gdy brak dopasowania, NIE czytaj syntezą
        #[arg(long)]
        no_fallback: bool,
        /// zakończ po N przeczytanych kwestiach (do testów)
        #[arg(long)]
        max_events: Option<u64>,
    },
}

#[derive(Args, Clone)]
struct SourceArgs {
    /// obszar ekranu x,y,w,h (globalne współrzędne; mac = punkty, Windows = piksele)
    #[arg(long)]
    region: Option<Region>,
    /// sposób zrzutu: gpu (domyślnie, mniej CPU) albo cpu
    #[arg(long, value_enum, default_value = "gpu")]
    capture: CaptureMode,
    /// przechwytuj samo okno (fragment tytułu lub nazwy aplikacji); --region staje się wtedy obszarem w oknie
    #[arg(long)]
    window: Option<String>,
    /// obraz z dysku zamiast ekranu (watch: można podać kilka po przecinku = symulacja zmieniających się dialogów)
    #[arg(long, value_delimiter = ',')]
    image: Vec<PathBuf>,
    /// watch + --image: co ile ms zmieniać obraz
    #[arg(long, default_value_t = 4000)]
    image_ms: u64,
}

#[derive(Args, Clone)]
struct OcrArgs {
    /// języki OCR w kolejności, np. pl-PL,en-US
    #[arg(long, value_delimiter = ',', default_value = "pl-PL,en-US")]
    ocr_lang: Vec<String>,
    /// macOS: szybszy (słabszy) poziom rozpoznawania
    #[arg(long)]
    fast: bool,
    /// macOS: wyłącz korektę językową
    #[arg(long)]
    no_correction: bool,
    /// powiększ obraz przed OCR (małe czcionki)
    #[arg(long, default_value_t = 1.0)]
    upscale: f32,
}

impl OcrArgs {
    fn opts(&self) -> OcrOptions {
        OcrOptions { langs: self.ocr_lang.clone(), fast: self.fast, correction: !self.no_correction, upscale: self.upscale }
    }
}

#[derive(Args, Clone)]
struct TtsArgs {
    #[arg(long, value_enum, default_value = "system")]
    tts: Backend,
    #[arg(long)]
    voice: Option<String>,
    #[arg(long, default_value = "pl")]
    lang: String,
    #[arg(long)]
    rate: Option<f32>,
    #[arg(long)]
    model: Option<String>,
}

impl TtsArgs {
    fn cfg(&self) -> TtsConfig {
        TtsConfig {
            backend: self.tts,
            voice: self.voice.clone(),
            lang: self.lang.clone(),
            rate: self.rate,
            model: self.model.clone(),
        }
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn load_image(src: &SourceArgs) -> Result<(image::RgbaImage, Option<Capturer>)> {
    if let Some(p) = src.image.first() {
        let img = image::open(p).with_context(|| format!("open {}", p.display()))?.to_rgba8();
        return Ok((img, None));
    }
    let region = src.region.context("podaj --region x,y,w,h albo --image plik.png (obszar: `gamereader-rs pick`)")?;
    let cap = Capturer::new(Some(region))?;
    let img = cap.grab()?;
    Ok((img, Some(cap)))
}

/// Wait for a ticket to report first audio (or finish), pumping the OS run loop.
fn wait_first_audio(t: &mut Ticket, timeout: Duration) {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        t.poll();
        if t.first_audio.is_some() || t.finished() {
            break;
        }
        pump(Duration::from_millis(2));
    }
}

fn wait_done(sp: &Speaker, t: &mut Ticket, timeout: Duration) {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        t.poll();
        if t.finished() || (t.first_audio.is_some() && !sp.is_busy()) {
            break;
        }
        pump(Duration::from_millis(10));
    }
}

fn speak_runs(cfg: TtsConfig, text: &str, runs: usize, full: bool) -> Result<(String, Stats)> {
    let mut sp = Speaker::new(cfg)?;
    let desc = sp.describe();
    let mut st = Stats(vec![]);
    for i in 0..runs {
        let mut t = sp.speak(text)?;
        wait_first_audio(&mut t, Duration::from_secs(20));
        if let Some(e) = &t.error {
            bail!("{desc}: {e}");
        }
        match t.first_audio_ms() {
            Some(v) => {
                println!("    run {}: pierwszy dźwięk po {:>6.1} ms{}", i + 1, v, if i == 0 { " (zimny start)" } else { "" });
                st.0.push(v);
            }
            None => println!("    run {}: brak zdarzenia startu (backend nie raportuje)", i + 1),
        }
        if full || i + 1 == runs {
            wait_done(&sp, &mut t, Duration::from_secs(30));
        } else {
            pump(Duration::from_millis(700));
        }
        sp.stop();
        pump(Duration::from_millis(150));
    }
    Ok((desc, st))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let Some(cmd) = cli.cmd else { return gui::run() };
    match cmd {
        Cmd::Gui => return gui::run(),
        Cmd::Monitors => capture::list_monitors()?,
        Cmd::Windows => capture::list_windows()?,
        Cmd::Pick => {
            let r = capture::pick_region()?;
            println!("\nObszar: --region {r}");
        }
        Cmd::Langs => {
            for l in ocr::supported_languages() {
                println!("{l}");
            }
        }
        Cmd::Voices { lang } => {
            let t = ::tts::Tts::default().map_err(|e| anyhow::anyhow!("{e}"))?;
            for v in t.voices().map_err(|e| anyhow::anyhow!("{e}"))? {
                if lang == "*" || v.language().to_string().to_lowercase().starts_with(&lang.to_lowercase()) {
                    println!("{:<30} {:<8} {}", v.name(), v.language(), v.id());
                }
            }
        }
        Cmd::Ocr { src, ocr, runs } => {
            let (img, cap) = load_image(&src)?;
            let mut eng = Ocr::new(&ocr.opts())?;
            println!("OCR: {} | obraz {}x{}", eng.describe(), img.width(), img.height());
            let mut st = Stats(vec![]);
            let mut text = String::new();
            for _ in 0..runs.max(1) {
                let img = match &cap {
                    Some(c) => c.grab()?,
                    None => img.clone(),
                };
                let t = Instant::now();
                let lines = eng.recognize(&img)?;
                st.0.push(ms(t.elapsed()));
                text = join_lines(&lines);
            }
            println!("OCR   {}", st.fmt());
            println!("Tekst: {text}");
        }
        Cmd::Say { text, tts, runs } => {
            let (desc, st) = speak_runs(tts.cfg(), &text, runs, true)?;
            println!("{desc}: {}", st.fmt());
        }
        Cmd::Bench { src, ocr, tts: backends, lang, runs, tts_runs, text } => {
            bench(src, ocr, backends, lang, runs, tts_runs, text)?
        }
        Cmd::Watch {
            src,
            ocr,
            tts,
            preset,
            text_file,
            audio_dir,
            names_file,
            interval,
            stable,
            diff,
            strip_names,
            no_fallback,
            max_events,
        } => watch(WatchOpts {
            src,
            ocr,
            tts,
            preset,
            text_file,
            audio_dir,
            names_file,
            interval,
            stable,
            diff,
            strip_names,
            no_fallback,
            max_events,
        })?,
    }
    Ok(())
}

fn bench(
    src: SourceArgs,
    ocr: OcrArgs,
    backends: Vec<Backend>,
    lang: String,
    runs: usize,
    tts_runs: usize,
    text: Option<String>,
) -> Result<()> {
    println!("== GameReader-rs benchmark ({} / {}) ==", std::env::consts::OS, std::env::consts::ARCH);
    let (img, cap) = load_image(&src)?;
    let mut cap_st = Stats(vec![]);
    if let Some(c) = &cap {
        for _ in 0..runs {
            let t = Instant::now();
            let _ = c.grab()?;
            cap_st.0.push(ms(t.elapsed()));
        }
        println!("Zrzut CPU obszaru {}x{}: {}", img.width(), img.height(), cap_st.fmt());
        // GPU stream: frames come only when the screen changes; we report delivery age and fps
        if let Some(r) = src.region {
            match Capturer::new(Some(r)).and_then(|c| c.stream(30)) {
                Ok(stream) => {
                    let mut ages = Stats(vec![]);
                    let t = Instant::now();
                    while t.elapsed() < Duration::from_secs(3) {
                        if let capture::StreamRecv::Frame(_, age) = stream.recv(Duration::from_millis(200)) {
                            ages.0.push(ms(age));
                        }
                    }
                    println!(
                        "Zrzut GPU (strumień 30 fps, 3 s): {} klatek; wiek klatki przy odbiorze: {}",
                        ages.0.len(),
                        ages.fmt()
                    );
                }
                Err(e) => println!("Zrzut GPU: niedostępny ({e:#})"),
            }
        }
    }
    let t = Instant::now();
    let mut eng = Ocr::new(&ocr.opts())?;
    println!("Init OCR: {:.1} ms — {}", ms(t.elapsed()), eng.describe());
    let mut ocr_st = Stats(vec![]);
    let mut ocr_text = String::new();
    for _ in 0..runs {
        let t = Instant::now();
        let lines = eng.recognize(&img)?;
        ocr_st.0.push(ms(t.elapsed()));
        ocr_text = join_lines(&lines);
    }
    println!("OCR:  {}", ocr_st.fmt());
    println!("Tekst OCR: «{ocr_text}»");
    let speak_text =
        text.unwrap_or_else(|| if ocr_text.is_empty() { "Witaj, wędrowcze.".into() } else { ocr_text.clone() });

    let mut rows = vec![];
    for b in backends {
        println!("TTS {b:?}:");
        let cfg = TtsConfig { backend: b, voice: None, lang: lang.clone(), rate: None, model: None };
        match speak_runs(cfg, &speak_text, tts_runs, false) {
            Ok((desc, st)) => {
                println!("  {desc}: {}", st.fmt());
                rows.push((desc, st));
            }
            Err(e) => println!("  pominięto: {e:#}"),
        }
    }
    println!("\n== Szacowane opóźnienie: tekst pojawia się -> słychać głos ==");
    println!("(średnio pół interwału 50 ms czekania na zrzut + zrzut + OCR + start TTS, mediany)");
    let base = 25.0 + cap_st.median().unwrap_or(0.0) + ocr_st.median().unwrap_or(0.0);
    for (desc, st) in &rows {
        if let Some(m) = st.median() {
            println!("  {:<60} ~{:>6.0} ms", desc, base + m);
        }
    }
    Ok(())
}

struct WatchOpts {
    src: SourceArgs,
    ocr: OcrArgs,
    tts: TtsArgs,
    preset: Option<PathBuf>,
    text_file: Option<PathBuf>,
    audio_dir: Option<PathBuf>,
    names_file: Option<PathBuf>,
    interval: u64,
    stable: u32,
    diff: f32,
    strip_names: bool,
    no_fallback: bool,
    max_events: Option<u64>,
}

fn watch(o: WatchOpts) -> Result<()> {
    let preset = match &o.preset {
        Some(p) => Some(Preset::load(p)?),
        None => None,
    };
    let region = o.src.region.or_else(|| preset.as_ref().and_then(|p| p.region()));
    let interval_ms = match preset.as_ref().and_then(|p| p.CAPTURE_INTERVAL) {
        Some(s) if o.interval == 50 => (s * 1000.0) as u64,
        _ => o.interval,
    };
    let interval = Duration::from_millis(interval_ms.max(10));
    let pick = |cli: &Option<PathBuf>, pre: Option<&String>| {
        cli.clone().or_else(|| pre.filter(|s| !s.is_empty()).map(PathBuf::from))
    };
    let text_file = pick(&o.text_file, preset.as_ref().and_then(|p| p.text_file_path.as_ref()));
    let audio_dir = pick(&o.audio_dir, preset.as_ref().and_then(|p| p.audio_dir.as_ref()));
    let names_file = pick(&o.names_file, preset.as_ref().and_then(|p| p.names_file_path.as_ref()));
    let strip_names = o.strip_names
        || names_file.is_some()
        || preset.as_ref().and_then(|p| p.ENABLE_REMOVE_CHARACTER_NAME).unwrap_or(false);

    let (spec, src_desc) = if !o.src.image.is_empty() {
        let imgs = o
            .src
            .image
            .iter()
            .map(|p| Ok(image::open(p).with_context(|| format!("open {}", p.display()))?.to_rgba8()))
            .collect::<Result<Vec<_>>>()?;
        let d = format!("{} obrazów co {} ms (replay)", imgs.len(), o.src.image_ms);
        (FrameSpec::Replay { imgs, every: Duration::from_millis(o.src.image_ms) }, d)
    } else if let Some(q) = &o.src.window {
        let d = format!("okno «{q}»{} (cpu)", region.map(|r| format!(", obszar w oknie {r}")).unwrap_or_default());
        (FrameSpec::Window { query: q.clone(), crop: region }, d)
    } else {
        let region =
            region.context("podaj --region x,y,w,h, --window albo --preset (obszar: `gamereader-rs pick`)")?;
        let mode = o.src.capture;
        (FrameSpec::Screen { region, mode }, format!("ekran {region} ({mode:?})"))
    };
    let mut reader = Reader::start(ReaderConfig {
        source: spec,
        source_desc: src_desc,
        interval,
        diff: o.diff,
        stable: o.stable,
        strip_names,
        no_fallback: o.no_fallback,
        ocr: o.ocr.opts(),
        tts: o.tts.cfg(),
        text_file,
        audio_dir,
        names_file,
        debug: std::env::var("GRR_DEBUG").is_ok(),
    })?;
    for h in &reader.header {
        println!("{h}");
    }
    println!("Ctrl+C = koniec i podsumowanie.\n");

    let stop = Arc::new(AtomicBool::new(false));
    {
        let s = stop.clone();
        ctrlc::set_handler(move || s.store(true, Ordering::SeqCst)).ok();
    }
    let mut reported = 0u64;
    let mut stop_at: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        if stop_at.is_some_and(|t| Instant::now() >= t) {
            break;
        }
        for e in reader.tick() {
            match &e {
                ReadEvent::Debug(_) => eprintln!("{}", e.line()),
                ReadEvent::Tts { .. } | ReadEvent::File { .. } => {
                    reported += 1;
                    println!("{}", e.line());
                }
                _ => println!("{}", e.line()),
            }
        }
        if let Some(max) = o.max_events {
            if reported >= max && stop_at.is_none() {
                stop_at = Some(Instant::now() + Duration::from_secs(3)); // let the last line play a bit
            }
        }
        // main thread only reacts to results and keeps the OS run loop alive
        pump(Duration::from_millis(2));
    }
    println!("\n{}", reader.summary());
    Ok(())
}
