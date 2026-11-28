//! Compatibility with old GameReader "libraries":
//!   - dialog text file (UTF-8, one line per dialog line)
//!   - audio folder with `output1 (N).ogg|mp3|wav` (N = 1-based line number)
//!   - optional character-names file (one name per line)
//!   - preset JSON (`monitor`, `audio_dir`, `text_file_path`, `names_file_path`, `CAPTURE_INTERVAL`)
//!
//! Matching mirrors the old app: rapidfuzz `ratio` on lowercase text, windowed search
//! forward/back from the last match with a global override.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::capture::Region;

const SIMILARITY_THRESHOLD: f64 = 60.0; // lines >= 8 chars
const SIMILARITY_THRESHOLD_SHORT: f64 = 80.0; // lines < 8 chars
const FORWARD_WINDOW: usize = 400;
const BACK_WINDOW: usize = 30;
const GLOBAL_OVERRIDE_MARGIN: f64 = 12.0;

pub fn ratio(a: &str, b: &str) -> f64 {
    rapidfuzz::fuzz::ratio(a.chars(), b.chars()) * 100.0
}

#[derive(Debug, Deserialize, Default)]
#[allow(non_snake_case)]
pub struct Preset {
    pub monitor: Option<PresetMonitor>,
    pub audio_dir: Option<String>,
    pub text_file_path: Option<String>,
    pub names_file_path: Option<String>,
    pub CAPTURE_INTERVAL: Option<f64>,
    pub ENABLE_REMOVE_CHARACTER_NAME: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct PresetMonitor {
    pub top: i32,
    pub left: i32,
    pub width: u32,
    pub height: u32,
}

impl Preset {
    pub fn load(path: &Path) -> Result<Self> {
        let s = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Ok(serde_json::from_str(&s)?)
    }
    pub fn region(&self) -> Option<Region> {
        self.monitor.as_ref().map(|m| Region { x: m.left, y: m.top, w: m.width, h: m.height })
    }
}

pub struct Library {
    lines: Vec<String>,
    lines_lc: Vec<String>,
    pub names: Vec<String>,
    audio_dir: Option<PathBuf>,
    last_index: Option<usize>,
}

pub struct Match {
    pub index: usize,
    pub score: f64,
    pub line: String,
    pub audio: Option<PathBuf>,
}

fn read_lines(p: &Path) -> Result<Vec<String>> {
    let s = std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
    let s = s.strip_prefix('\u{feff}').unwrap_or(&s);
    Ok(s.lines().map(|l| l.trim().to_string()).collect())
}

impl Library {
    pub fn load(text_file: &Path, names_file: Option<&Path>, audio_dir: Option<&Path>) -> Result<Self> {
        let lines = read_lines(text_file)?;
        let lines_lc = lines.iter().map(|l| l.to_lowercase()).collect();
        let names = match names_file {
            Some(p) => read_lines(p)?.into_iter().filter(|n| !n.is_empty()).collect(),
            None => vec![],
        };
        Ok(Self { lines, lines_lc, names, audio_dir: audio_dir.map(|p| p.to_path_buf()), last_index: None })
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    fn threshold(line: &str) -> f64 {
        if line.chars().count() < 8 {
            SIMILARITY_THRESHOLD_SHORT
        } else {
            SIMILARITY_THRESHOLD
        }
    }

    fn best_in(&self, text: &str, range: std::ops::Range<usize>) -> Option<(usize, f64)> {
        let tlen = text.chars().count();
        let mut best: Option<(usize, f64)> = None;
        for i in range {
            let l = &self.lines_lc[i];
            if l.is_empty() {
                continue;
            }
            let sc = ratio(text, l);
            if sc < Self::threshold(l) {
                continue;
            }
            // OCR text 2x longer than the candidate -> probably a false fragment match
            if tlen > l.chars().count() * 2 && sc < 90.0 {
                continue;
            }
            if best.map_or(true, |(_, b)| sc > b) {
                best = Some((i, sc));
            }
        }
        best
    }

    pub fn find(&mut self, text: &str) -> Option<Match> {
        let t = text.to_lowercase();
        let n = self.lines.len();
        let global = self.best_in(&t, 0..n);
        let pick = match self.last_index {
            None => global,
            Some(last) => {
                let lo = last.saturating_sub(BACK_WINDOW);
                let hi = (last + FORWARD_WINDOW + 1).min(n);
                let win = self.best_in(&t, lo..hi);
                match (win, global) {
                    (Some(w), Some(g)) if g.1 > w.1 + GLOBAL_OVERRIDE_MARGIN => Some(g),
                    (Some(w), _) => Some(w),
                    (None, g) => g,
                }
            }
        }?;
        self.last_index = Some(pick.0);
        Some(Match { index: pick.0, score: pick.1, line: self.lines[pick.0].clone(), audio: self.audio_for(pick.0) })
    }

    fn audio_for(&self, index: usize) -> Option<PathBuf> {
        let dir = self.audio_dir.as_ref()?;
        for ext in ["ogg", "mp3", "wav", "flac"] {
            let p = dir.join(format!("output1 ({}).{ext}", index + 1));
            if p.exists() {
                return Some(p);
            }
        }
        None
    }
}

/// Remove "Name:" prefix or a short first line that is a known character name.
pub fn remove_character_name(text: &str, names: &[String]) -> String {
    let t = text.trim();
    if let Some(pos) = t.find([':', ';']) {
        let head = t[..pos].trim();
        if !head.is_empty()
            && head.chars().count() <= 40
            && (names.is_empty() || names.iter().any(|n| n.eq_ignore_ascii_case(head)))
            && head.split_whitespace().count() <= 4
        {
            return t[pos + 1..].trim().to_string();
        }
    }
    t.to_string()
}

/// Same idea as the old app's garbage filter: too short or mostly non-letters -> drop.
pub fn is_garbage(text: &str) -> bool {
    let n = text.chars().count();
    if n < 3 {
        return true;
    }
    let bad = text.chars().filter(|c| !(c.is_alphabetic() || c.is_whitespace())).count();
    bad as f32 / n as f32 > 0.30
}

pub fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
