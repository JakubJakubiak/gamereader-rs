//! Multi-threaded capture → OCR pipeline.
//!
//! ```text
//!  [capture thread]  grab every `interval`, cheap frame diff
//!        │  (only changed frames, or when the main thread asks for a re-read)
//!        ▼
//!  latest-frame slot (Mutex + Condvar; a newer frame replaces an unprocessed older one)
//!        ▼
//!  [OCR thread]      OS OCR engine, owns its engine (WinRT/Vision objects never cross threads)
//!        │
//!        ▼ mpsc
//!  [main thread]     text logic, library matching, TTS, OS run loop (macOS speech callbacks)
//! ```
//! Capture never waits for OCR, and OCR always works on the freshest frame.

use crate::capture::{thumb_diff, thumbnail, CaptureMode, Capturer, GpuStream, Region, StreamRecv, WindowCapturer};
use crate::ocr::{Ocr, OcrLine, OcrOptions};
use anyhow::{anyhow, Result};
use image::RgbaImage;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub enum FrameSpec {
    Screen { region: Region, mode: CaptureMode },
    Window { query: String, crop: Option<Region> },
    Replay { imgs: Vec<RgbaImage>, every: Duration },
}

struct Frame {
    img: Arc<RgbaImage>,
    t0: Instant,
    cap_ms: f64,
    changed: bool,
}

pub struct OcrResult {
    /// when the frame capture started
    pub t0: Instant,
    pub cap_ms: f64,
    pub ocr_ms: f64,
    /// time the frame waited in the slot for the OCR thread
    pub queue_ms: f64,
    pub changed: bool,
    pub lines: Vec<OcrLine>,
}

pub struct Pipeline {
    pub rx: Receiver<OcrResult>,
    /// main thread sets this while it needs another read of an unchanged frame (stability check)
    pub want_more: Arc<AtomicBool>,
    pub frames: Arc<AtomicU64>,
    pub dropped: Arc<AtomicU64>,
    pub cap_times: Arc<Mutex<Vec<f64>>>,
    /// newest captured frame (for GUI preview)
    pub last_frame: Arc<Mutex<Option<Arc<RgbaImage>>>>,
    pub ocr_desc: String,
    pub warmup_ms: f64,
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

type Slot = Arc<(Mutex<Option<Frame>>, Condvar)>;

impl Pipeline {
    pub fn start(spec: FrameSpec, ocr_opts: OcrOptions, interval: Duration, diff: f32) -> Result<Self> {
        let slot: Slot = Arc::new((Mutex::new(None), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let want_more = Arc::new(AtomicBool::new(false));
        let frames = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let cap_times = Arc::new(Mutex::new(Vec::with_capacity(4096)));
        let last_frame: Arc<Mutex<Option<Arc<RgbaImage>>>> = Arc::new(Mutex::new(None));
        let (res_tx, res_rx) = channel::<OcrResult>();
        let (ready_tx, ready_rx) = channel::<Result<(String, f64)>>();

        // ---------------------------------------------------------------- capture thread
        let cap_handle = {
            let (slot, stop, want_more, frames, dropped, cap_times, last_frame) = (
                slot.clone(),
                stop.clone(),
                want_more.clone(),
                frames.clone(),
                dropped.clone(),
                cap_times.clone(),
                last_frame.clone(),
            );
            let (cap_ready_tx, cap_ready_rx) = channel::<Result<()>>();
            let h = std::thread::Builder::new().name("capture".into()).spawn(move || {
                let src = match spec {
                    FrameSpec::Screen { region, mode } => match Capturer::new(Some(region)).and_then(|c| match mode {
                        CaptureMode::Gpu => {
                            let fps = (1000 / interval.as_millis().max(1) as u32).clamp(1, 60);
                            c.stream(fps).map(Source::Gpu)
                        }
                        CaptureMode::Cpu => Ok(Source::Screen(c)),
                    }) {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = cap_ready_tx.send(Err(e));
                            return;
                        }
                    },
                    FrameSpec::Window { query, crop } => match WindowCapturer::find(&query, crop) {
                        Ok(w) => Source::Window(w),
                        Err(e) => {
                            let _ = cap_ready_tx.send(Err(e));
                            return;
                        }
                    },
                    FrameSpec::Replay { imgs, every } => Source::Replay { imgs, every, start: Instant::now() },
                };
                let _ = cap_ready_tx.send(Ok(()));
                let mut prev: Option<Vec<u8>> = None;
                let mut last: Option<Arc<RgbaImage>> = None;
                while !stop.load(Ordering::Relaxed) {
                    let t_loop = Instant::now();
                    // (image, capture start, capture/delivery ms, fresh frame?)
                    let got: Option<(Arc<RgbaImage>, Instant, f64, bool)> = match &src {
                        Source::Gpu(stream) => match stream.recv(interval) {
                            StreamRecv::Frame(img, age) => {
                                let now = Instant::now();
                                let t0 = now.checked_sub(age).unwrap_or(now);
                                Some((Arc::new(img), t0, age.as_secs_f64() * 1000.0, true))
                            }
                            // static screen: no new frames; re-send the last one if a re-read is wanted
                            StreamRecv::Timeout => {
                                if want_more.load(Ordering::Relaxed) {
                                    last.clone().map(|i| (i, Instant::now(), 0.0, false))
                                } else {
                                    None
                                }
                            }
                            StreamRecv::Closed => {
                                eprintln!("strumień GPU zamknięty");
                                break;
                            }
                        },
                        other => match other.grab() {
                            Ok(img) => Some((Arc::new(img), t_loop, t_loop.elapsed().as_secs_f64() * 1000.0, true)),
                            Err(e) => {
                                eprintln!("zrzut: {e}");
                                None
                            }
                        },
                    };
                    if let Some((img, t0, cap_ms, fresh)) = got {
                        let changed = if fresh {
                            frames.fetch_add(1, Ordering::Relaxed);
                            if let Ok(mut v) = cap_times.lock() {
                                v.push(cap_ms);
                            }
                            let th = thumbnail(&img);
                            let ch = prev.as_ref().map_or(true, |p| thumb_diff(p, &th) > diff);
                            prev = Some(th);
                            last = Some(img.clone());
                            if let Ok(mut g) = last_frame.lock() {
                                *g = Some(img.clone());
                            }
                            ch
                        } else {
                            false
                        };
                        if changed || want_more.load(Ordering::Relaxed) {
                            let (m, cv) = &*slot;
                            let mut g = m.lock().unwrap();
                            let ch = match g.as_ref() {
                                Some(old) => {
                                    dropped.fetch_add(1, Ordering::Relaxed);
                                    changed || old.changed // keep "changed" if the replaced frame carried it
                                }
                                None => changed,
                            };
                            *g = Some(Frame { img, t0, cap_ms, changed: ch });
                            cv.notify_one();
                        }
                    }
                    if !matches!(src, Source::Gpu(_)) {
                        let spent = t_loop.elapsed();
                        std::thread::sleep(interval.saturating_sub(spent).max(Duration::from_millis(1)));
                    }
                }
            })?;
            cap_ready_rx.recv().map_err(|_| anyhow!("wątek zrzutu padł"))??;
            h
        };

        // ---------------------------------------------------------------- OCR thread
        let ocr_handle = {
            let (slot, stop) = (slot.clone(), stop.clone());
            std::thread::Builder::new().name("ocr".into()).spawn(move || {
                let mut ocr = match Ocr::new(&ocr_opts) {
                    Ok(o) => o,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut warmed = false;
                let mut ready_tx = Some(ready_tx);
                loop {
                    let frame = {
                        let (m, cv) = &*slot;
                        let mut g = m.lock().unwrap();
                        loop {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                            if let Some(f) = g.take() {
                                break f;
                            }
                            g = cv.wait_timeout(g, Duration::from_millis(100)).unwrap().0;
                        }
                    };
                    let queue_ms = frame.t0.elapsed().as_secs_f64() * 1000.0 - frame.cap_ms;
                    let t1 = Instant::now();
                    let res = ocr.recognize(&frame.img);
                    if !warmed {
                        // first OCR call loads the model: report it as warm-up, not as a reading
                        warmed = true;
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Ok((ocr.describe(), t1.elapsed().as_secs_f64() * 1000.0)));
                        }
                    }
                    match res {
                        Ok(lines) => {
                            let r = OcrResult {
                                t0: frame.t0,
                                cap_ms: frame.cap_ms,
                                ocr_ms: t1.elapsed().as_secs_f64() * 1000.0,
                                queue_ms: queue_ms.max(0.0),
                                changed: frame.changed,
                                lines,
                            };
                            if res_tx.send(r).is_err() {
                                return;
                            }
                        }
                        Err(e) => eprintln!("OCR: {e:#}"),
                    }
                }
            })?
        };

        let (ocr_desc, warmup_ms) = ready_rx.recv().map_err(|_| anyhow!("wątek OCR padł"))??;
        Ok(Self {
            rx: res_rx,
            want_more,
            frames,
            dropped,
            cap_times,
            last_frame,
            ocr_desc,
            warmup_ms,
            stop,
            handles: vec![cap_handle, ocr_handle],
        })
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum Source {
    Gpu(GpuStream),
    Screen(Capturer),
    Window(WindowCapturer),
    Replay { imgs: Vec<RgbaImage>, every: Duration, start: Instant },
}

impl Source {
    fn grab(&self) -> Result<RgbaImage> {
        match self {
            Source::Gpu(_) => unreachable!("GPU source is stream-driven"),
            Source::Screen(c) => c.grab(),
            Source::Window(w) => w.grab(),
            Source::Replay { imgs, every, start } => {
                let i = (start.elapsed().as_millis() / every.as_millis().max(1)) as usize % imgs.len();
                Ok(imgs[i].clone())
            }
        }
    }
}
