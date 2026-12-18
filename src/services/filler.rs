//! Short lead-in words ("嗯……", "稍等哦") that play the moment a viewer's question arrives, while the
//! chat model is still writing (Python tts/filler.py).
//!
//! They are spoken once in a saved voice (a designed voice sounds different every time, so a cached
//! word would not match the sentence after it) and kept in memory and on disk
//! (`data/fillers/<voice>/<sha1[:12]>.npy`, the same files the Python server writes). A voice that has
//! none yet gets them in the background; until they are ready, replies simply start without one.

use rand::seq::IndexedRandom;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::data::phrases::{audio_hash_filename, sanitize_voice};
use crate::services::voxcpm::{read_npy_f32, synthesize_voxcpm2, write_npy_f32};

pub const DEFAULT_TEXTS: &[&str] =
    &["嗯……让我看看啊。", "好的，我来看一下哦。", "哎呀，这个问题问得好。", "嗯，让我想一想啊。", "稍等哦，我看一下。"];

/// Added to the turn when a filler was just played, so the reply does not open with another.
pub const AFTER_FILLER_NOTE: &str = "（开场的语气词已经说过了，回答的第一句不要再用口头语开头。）";

const SAMPLE_RATE: f32 = 16000.0;
const MARGIN: f32 = 0.05; // s of the quiet kept on each side of the word
const QUIET: f32 = 0.15; // share of the peak below which a sample counts as silence
const MIN_PEAK: f32 = 0.004; // a clone voice can be this quiet and still speak; below it nothing was said
const MIN_VOICED: f32 = 0.25; // s
// a voice model now and then says something else than the text, and longer: such a take is made again
const SECS_BASE: f32 = 0.4;
const SECS_PER_CHAR: f32 = 0.28;
const TRIES: usize = 3;

/// The word without the silence the TTS puts around it; Err when nothing audible came out.
pub fn trim(audio: &[f32]) -> Result<Vec<f32>, &'static str> {
    let peak = audio.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak < MIN_PEAK {
        return Err("silent");
    }
    let loud = |s: &f32| s.abs() > QUIET * peak;
    let first = audio.iter().position(loud).unwrap_or(0);
    let last = audio.iter().rposition(loud).unwrap_or(0);
    if (last - first) as f32 / SAMPLE_RATE < MIN_VOICED {
        return Err("too short");
    }
    let margin = (MARGIN * SAMPLE_RATE) as usize;
    Ok(audio[first.saturating_sub(margin)..(last + 1 + margin).min(audio.len())].to_vec())
}

/// More seconds than the text's characters can take: likely not the text at all.
pub fn too_long(text: &str, audio: &[f32]) -> bool {
    let chars = text.chars().filter(|c| c.is_alphanumeric()).count() as f32;
    audio.len() as f32 / SAMPLE_RATE > SECS_BASE + SECS_PER_CHAR * chars
}

/// The words a host's tts config asks for: its own `fillers` (1-8 short strings), the bank's own
/// when it names none, and none at all when its list was emptied.
pub fn texts_for(tts: &serde_json::Value) -> Vec<String> {
    match tts.get("fillers").and_then(|v| v.as_array()) {
        Some(words) => words
            .iter()
            .filter_map(|w| w.as_str().map(str::trim))
            .filter(|w| !w.is_empty() && w.chars().count() <= 20)
            .take(8)
            .map(str::to_owned)
            .collect(),
        None => DEFAULT_TEXTS.iter().map(|t| t.to_string()).collect(),
    }
}

type Key = (String, String); // (voice_id, text)

pub struct FillerBank {
    dir: PathBuf,
    memory: Mutex<HashMap<Key, Arc<[f32]>>>,
    last: Mutex<HashMap<String, String>>,
    filling: Mutex<HashSet<String>>,
    refused: Mutex<HashSet<Key>>,
}

impl FillerBank {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            dir,
            memory: Mutex::default(),
            last: Mutex::default(),
            filling: Mutex::default(),
            refused: Mutex::default(),
        })
    }

    fn path(&self, voice_id: &str, text: &str) -> PathBuf {
        self.dir.join(sanitize_voice(voice_id)).join(audio_hash_filename(text))
    }

    fn get(&self, voice_id: &str, text: &str) -> Option<Arc<[f32]>> {
        let key = (voice_id.to_owned(), text.to_owned());
        if let Some(audio) = self.memory.lock().unwrap().get(&key) {
            return Some(audio.clone());
        }
        let audio: Arc<[f32]> = read_npy_f32(&self.path(voice_id, text))?.into();
        self.memory.lock().unwrap().insert(key, audio.clone());
        Some(audio)
    }

    pub fn store(&self, voice_id: &str, text: &str, audio: &[f32]) -> Result<(), String> {
        let path = self.path(voice_id, text);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let part = path.with_extension("part.npy");
        write_npy_f32(&part, audio)?;
        std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
        self.memory.lock().unwrap().insert((voice_id.to_owned(), text.to_owned()), audio.into());
        Ok(())
    }

    /// A ready filler of this voice, not the one played last; None when it has none yet.
    pub fn pick(&self, voice_id: &str, texts: &[String]) -> Option<(String, Arc<[f32]>)> {
        let ready: Vec<(String, Arc<[f32]>)> = texts
            .iter()
            .filter_map(|t| self.get(voice_id, t).map(|a| (t.clone(), a)))
            .collect();
        let mut last = self.last.lock().unwrap();
        let fresh: Vec<_> = ready.iter().filter(|(t, _)| last.get(voice_id) != Some(t)).collect();
        let options = if fresh.is_empty() { ready.iter().collect() } else { fresh };
        let (text, audio) = (*options.choose(&mut rand::rng())?).clone();
        last.insert(voice_id.to_owned(), text.clone());
        Some((text, audio))
    }

    /// The words of `texts` this voice has no recording of yet (and that did not come out silent).
    pub fn missing(&self, voice_id: &str, texts: &[String]) -> Vec<String> {
        let refused = self.refused.lock().unwrap();
        texts
            .iter()
            .filter(|t| !refused.contains(&(voice_id.to_owned(), (*t).clone())))
            .filter(|t| self.get(voice_id, t).is_none())
            .cloned()
            .collect()
    }

    /// Makes the missing words of this voice in the background, one at a time and only while
    /// `idle()` says nothing is being spoken; does nothing when that is already under way.
    pub fn fill_in_background(
        self: &Arc<Self>,
        voxcpm: String,
        voice_id: &str,
        texts: Vec<String>,
        idle: impl Fn() -> bool + Send + 'static,
    ) {
        let missing = self.missing(voice_id, &texts);
        if missing.is_empty() || !self.filling.lock().unwrap().insert(voice_id.to_owned()) {
            return;
        }
        let bank = self.clone();
        let voice = voice_id.to_owned();
        tokio::spawn(async move {
            for text in missing {
                while !idle() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                match bank.speak(&voxcpm, &voice, &text).await {
                    Ok(audio) => {
                        if let Err(err) = bank.store(&voice, &text, &audio) {
                            tracing::warn!("filler {text:?} for voice {voice} not saved: {err}");
                        }
                    }
                    Err(err) => {
                        tracing::warn!("filler {text:?} for voice {voice} dropped: {err}");
                        bank.refused.lock().unwrap().insert((voice.clone(), text.clone()));
                    }
                }
            }
            bank.filling.lock().unwrap().remove(&voice);
        });
    }

    /// The trimmed word, made again while it is too long for its text; the shortest take when all are.
    async fn speak(&self, voxcpm: &str, voice_id: &str, text: &str) -> Result<Vec<f32>, String> {
        let mut takes = Vec::new();
        for _ in 0..TRIES {
            let synth = synthesize_voxcpm2(voxcpm, text, Some(voice_id), None, None).await?;
            let audio = trim(&synth.pcm_16k)?;
            if !too_long(text, &audio) {
                return Ok(audio);
            }
            takes.push(audio);
        }
        tracing::warn!("{text:?}: every take is long for its text, keeping the shortest");
        takes.into_iter().min_by_key(Vec::len).ok_or_else(|| "no take".into())
    }
}
