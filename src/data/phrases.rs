use regex::Regex;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::data::avatars::{read_json_object, valid_id};

pub const MAX_LINES: usize = 40;
pub const MAX_CHARS: usize = 40;
pub const MAX_FILLERS: usize = 8;
pub const MAX_FILLER_CHARS: usize = 20;
const MIN_SENTENCE: usize = 6;

pub fn normalize_line(text: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    static NON_WORD_RE: OnceLock<Regex> = OnceLock::new();
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"[\[【][^\]】]{1,8}[\]】]").unwrap());
    let non_word = NON_WORD_RE.get_or_init(|| Regex::new(r"[\W_]").unwrap());
    let stripped = tag_re.replace_all(text, "");
    non_word.replace_all(&stripped, "").into_owned()
}

pub fn split_sentences(text: &str) -> Vec<String> {
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        cur.push(ch);
        if matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '…' | '~' | '～' | '\n') {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                pieces.push(trimmed.to_string());
            }
            cur.clear();
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        pieces.push(tail.to_string());
    }

    let mut out: Vec<String> = Vec::new();
    for p in pieces {
        if let Some(last) = out.last_mut() {
            if last.chars().count() < MIN_SENTENCE {
                last.push_str(&p);
                continue;
            }
        }
        out.push(p);
    }
    if out.len() > 1 && out.last().map(|s| s.chars().count()).unwrap_or(0) < MIN_SENTENCE {
        let tail = out.pop().unwrap();
        if let Some(last) = out.last_mut() {
            last.push_str(&tail);
        }
    }
    out
}

/// `split_sentences` for text that is still being written: a sentence comes out as soon as it is
/// long enough, so it can be spoken while the rest is written. The one difference: a short last
/// sentence is said on its own, since the one before it is already out.
#[derive(Default)]
pub struct SentenceSplitter {
    cur: String,
    held: String, // finished pieces, joined until they are long enough to say
}

impl SentenceSplitter {
    pub fn feed(&mut self, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for ch in text.chars() {
            self.cur.push(ch);
            if matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '…' | '~' | '～' | '\n') {
                self.held.push_str(self.cur.trim());
                self.cur.clear();
                if self.held.chars().count() >= MIN_SENTENCE {
                    out.push(std::mem::take(&mut self.held));
                }
            }
        }
        out
    }

    pub fn flush(&mut self) -> Option<String> {
        self.held.push_str(self.cur.trim());
        self.cur.clear();
        Some(std::mem::take(&mut self.held)).filter(|s| !s.is_empty())
    }
}

pub fn audio_hash_filename(text: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(text.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("{}.npy", &digest[..12])
}

pub(crate) fn sanitize_voice(voice_id: &str) -> String {
    static BAD_RE: OnceLock<Regex> = OnceLock::new();
    let bad = BAD_RE.get_or_init(|| Regex::new(r"[^\w-]").unwrap());
    let cleaned = bad.replace_all(voice_id, "_");
    let truncated: String = cleaned.chars().take(80).collect();
    if truncated.is_empty() {
        "voice".to_string()
    } else {
        truncated
    }
}

pub struct PhraseStore {
    avatars_dir: PathBuf,
    phrases_dir: PathBuf,
    fillers_dir: PathBuf,
    motion_dir: PathBuf,
    lock: Mutex<()>,
    progress: Mutex<std::collections::HashMap<(String, String), Value>>,
}

impl PhraseStore {
    pub fn new(
        avatars_dir: PathBuf,
        phrases_dir: PathBuf,
        fillers_dir: PathBuf,
        motion_dir: PathBuf,
    ) -> Self {
        Self {
            avatars_dir,
            phrases_dir,
            fillers_dir,
            motion_dir,
            lock: Mutex::new(()),
            progress: Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn phrase_audio_path(&self, engine: &str, voice_id: &str, text: &str) -> PathBuf {
        let norm = normalize_line(text);
        let dir = self
            .phrases_dir
            .join(format!("{engine}-{}", sanitize_voice(voice_id)));
        dir.join(audio_hash_filename(&norm))
    }

    pub fn filler_audio_path(&self, voice_id: &str, text: &str) -> PathBuf {
        let dir = self.fillers_dir.join(sanitize_voice(voice_id));
        dir.join(audio_hash_filename(text))
    }

    pub fn set_progress(&self, engine: &str, voice_id: &str, value: Value) {
        self.progress.lock().unwrap().insert((engine.to_owned(), voice_id.to_owned()), value);
    }

    pub fn get_progress(&self, engine: &str, voice_id: &str) -> Value {
        self.progress
            .lock()
            .unwrap()
            .get(&(engine.to_string(), voice_id.to_string()))
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub fn try_start_fill(&self, engine: &str, voice_id: &str, total: usize) -> bool {
        let mut guard = self.progress.lock().unwrap();
        let key = (engine.to_string(), voice_id.to_string());
        if guard.get(&key).is_some_and(|job| job["running"] == true) {
            return false;
        }
        guard.insert(key, json!({ "done": 0, "total": total, "failed": 0, "running": true }));
        true
    }

    fn phrases_file(&self, avatar: &str) -> Result<PathBuf, String> {
        if !valid_id(avatar) {
            return Err(format!("bad avatar id '{avatar}'"));
        }
        Ok(self.avatars_dir.join(avatar).join("phrases.json"))
    }

    pub fn lines(&self, avatar: &str) -> Result<Vec<String>, String> {
        let path = self.phrases_file(avatar)?;
        let Ok(raw) = fs::read_to_string(path) else {
            return Ok(Vec::new());
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            return Ok(Vec::new());
        };
        Ok(val
            .get("lines")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The pool's lines and the host's own cached ones (data::host_lines), once each: what is
    /// spoken ahead in a voice.
    pub fn spoken_lines(&self, avatar: &str) -> Result<Vec<String>, String> {
        let mut seen = HashSet::new();
        let own = super::host_lines::load(&self.avatars_dir, avatar).cached_lines();
        Ok(self
            .lines(avatar)?
            .into_iter()
            .chain(own)
            .filter(|l| seen.insert(normalize_line(l)))
            .collect())
    }

    fn save_lines(&self, avatar: &str, lines: &[String]) -> Result<(), String> {
        let path = self.phrases_file(avatar)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("part");
        let encoded = serde_json::to_string_pretty(&json!({ "lines": lines }))
            .map_err(|e| e.to_string())?;
        fs::write(&tmp, encoded).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn add(&self, avatar: &str, text: &str) -> Result<Vec<String>, String> {
        let _guard = self.lock.lock().unwrap();
        let existing = self.lines(avatar)?;
        let mut known: HashSet<String> = existing.iter().map(|l| normalize_line(l)).collect();
        let mut added = Vec::new();
        for row in text.lines() {
            for sentence in split_sentences(row) {
                if sentence.chars().count() > MAX_CHARS {
                    return Err(format!(
                        "line too long (over {MAX_CHARS} characters): {sentence}"
                    ));
                }
                let norm = normalize_line(&sentence);
                if !norm.is_empty() && !known.contains(&norm) {
                    known.insert(norm);
                    added.push(sentence);
                }
            }
        }
        if existing.len() + added.len() > MAX_LINES {
            return Err(format!("the pool is full ({MAX_LINES} lines)"));
        }
        let mut combined = existing;
        combined.extend(added.clone());
        self.save_lines(avatar, &combined)?;
        Ok(added)
    }

    pub fn remove(&self, avatar: &str, text: &str) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let key = normalize_line(text);
        let kept: Vec<String> = self
            .lines(avatar)?
            .into_iter()
            .filter(|l| normalize_line(l) != key)
            .collect();
        self.save_lines(avatar, &kept)?;
        if !key.is_empty() {
            let fname = audio_hash_filename(&key);
            delete_audio_across_voices(&self.phrases_dir, &fname);
        }
        Ok(())
    }

    pub fn phrase_audio_ready(&self, engine: &str, voice_id: &str, line: &str) -> bool {
        if voice_id.is_empty() {
            return false;
        }
        let key = normalize_line(line);
        if key.is_empty() {
            return false;
        }
        let voice = sanitize_voice(&format!("{engine}-{voice_id}"));
        self.phrases_dir
            .join(voice)
            .join(audio_hash_filename(&key))
            .is_file()
    }

    pub fn filler_audio_ready(&self, voice_id: &str, text: &str) -> bool {
        if voice_id.is_empty() {
            return false;
        }
        let voice = sanitize_voice(voice_id);
        self.fillers_dir
            .join(voice)
            .join(audio_hash_filename(text))
            .is_file()
    }

    pub fn avatar_fillers(&self, avatar: &str) -> Result<Vec<String>, String> {
        if !valid_id(avatar) {
            return Err(format!("bad avatar id '{avatar}'"));
        }
        let path = self.avatars_dir.join(avatar).join("persona.json");
        let Some(persona) = read_json_object(&path) else {
            return Ok(Vec::new());
        };
        Ok(persona
            .get("fillers")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn set_fillers(&self, avatar: &str, words_val: Option<&Value>) -> Result<Vec<String>, String> {
        let _guard = self.lock.lock().unwrap();
        let arr = words_val
            .and_then(|v| v.as_array())
            .ok_or_else(|| "垫话要是一组短句".to_string())?;
        let mut deduped = Vec::new();
        let mut seen = HashSet::new();
        for item in arr {
            let s = item.as_str().ok_or_else(|| "垫话要是一组短句".to_string())?;
            let trimmed = s.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                deduped.push(trimmed.to_string());
            }
        }
        if deduped.len() > MAX_FILLERS
            || deduped.iter().any(|w| w.chars().count() > MAX_FILLER_CHARS)
        {
            return Err(format!(
                "垫话最多 {MAX_FILLERS} 句，每句不超过 {MAX_FILLER_CHARS} 字"
            ));
        }

        let old = self.avatar_fillers(avatar)?;
        let persona_path = self.avatars_dir.join(avatar).join("persona.json");
        let mut persona = read_json_object(&persona_path)
            .ok_or_else(|| format!("「{avatar}」还没有人设，先在主播生成系统里设计"))?;
        persona.insert(
            "fillers".to_string(),
            Value::Array(deduped.iter().map(|s| Value::String(s.clone())).collect()),
        );
        let encoded = serde_json::to_string_pretty(&Value::Object(persona))
            .map_err(|e| e.to_string())?;
        fs::write(&persona_path, encoded).map_err(|e| e.to_string())?;

        let design_path = self.motion_dir.join(avatar).join("design.json");
        if let Some(mut design) = read_json_object(&design_path) {
            if let Some(p) = design.get_mut("persona").and_then(|v| v.as_object_mut()) {
                p.insert(
                    "fillers".to_string(),
                    Value::Array(deduped.iter().map(|s| Value::String(s.clone())).collect()),
                );
                if let Ok(enc) = serde_json::to_string_pretty(&Value::Object(design)) {
                    let _ = fs::write(&design_path, enc);
                }
            }
        }

        let new_set: HashSet<&str> = deduped.iter().map(|s| s.as_str()).collect();
        for word in old {
            if !new_set.contains(word.as_str()) {
                let fname = audio_hash_filename(&word);
                delete_audio_across_voices(&self.fillers_dir, &fname);
            }
        }

        Ok(deduped)
    }

    pub fn view(&self, avatar: &str, engine: &str, voice_id: &str) -> Result<Value, String> {
        let lines = self.lines(avatar)?;
        let fillers = self.avatar_fillers(avatar)?;
        let lines_view: Vec<Value> = lines
            .iter()
            .map(|l| {
                json!({
                    "text": l,
                    "ready": self.phrase_audio_ready(engine, voice_id, l),
                })
            })
            .collect();
        let fillers_view: Vec<Value> = fillers
            .iter()
            .map(|t| {
                json!({
                    "text": t,
                    "ready": self.filler_audio_ready(voice_id, t),
                })
            })
            .collect();
        Ok(json!({
            "lines": lines_view,
            "progress": self.get_progress(engine, voice_id),
            "max": MAX_LINES,
            "fillers": fillers_view,
            "max_fillers": MAX_FILLERS,
        }))
    }
}

fn delete_audio_across_voices(dir: &Path, filename: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let target = entry.path().join(filename);
        if target.is_file() {
            let _ = fs::remove_file(target);
        }
    }
}
