use rand::Rng;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use crate::services::playback::MediaFrame;
use crate::services::llm;
use crate::services::voxcpm::{f32_to_s16le, resample_linear, s16le_to_f32};

pub const FPS: u32 = 25;
pub const SAMPLE_RATE: u32 = 16000;
pub const LEAD_TAIL_FRAMES: usize = 12;
pub const READ_VIDEO_KEEP_SECS: f64 = 7.0 * 24.0 * 3600.0;
pub const READ_VIDEO_MAX_KEPT: usize = 50;

pub const MANUAL: &str = "manual";
pub const TAG: &str = "tag";
pub const RANDOM: &str = "random";

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ─── Action Queue (D12, D13) ───────────────────────────────────────────────

#[derive(Debug)]
pub struct ActionQueue {
    actions: Vec<String>,
    queue: Vec<String>,
    last_action: Option<String>,
    last_time: Option<Instant>,
    pub every: f64,
    gap: f64,
    same_gap: f64,
    manual_same_gap: f64,
    max_queued: usize,
}

impl ActionQueue {
    pub fn new(actions: Vec<String>) -> Self {
        Self {
            actions,
            queue: Vec::new(),
            last_action: None,
            last_time: None,
            every: 0.0,
            gap: 2.0,
            same_gap: 8.0,
            manual_same_gap: 1.0,
            max_queued: 3,
        }
    }

    pub fn has_actions(&self) -> bool {
        !self.actions.is_empty()
    }

    pub fn actions(&self) -> &[String] {
        &self.actions
    }

    /// The action played most recently, if any.
    pub fn last_action(&self) -> Option<&str> {
        self.last_action.as_deref()
    }

    pub fn set_random(&mut self, every: f64) {
        self.every = every.max(0.0);
    }

    fn since_last(&self) -> f64 {
        self.last_time
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(f64::INFINITY)
    }

    fn may_play(&self, action: &str) -> bool {
        let wait = if self.last_action.as_deref() == Some(action) {
            self.same_gap
        } else {
            self.gap
        };
        self.since_last() >= wait
    }

    pub fn request(&mut self, action: &str, source: &str) -> &'static str {
        if !self.actions.iter().any(|a| a == action) {
            return "unknown";
        }
        if source == MANUAL {
            if self.last_action.as_deref() == Some(action)
                && self.since_last() < self.manual_same_gap
            {
                return "cooldown";
            }
            self.last_action = Some(action.to_string());
            self.last_time = Some(Instant::now());
            return "played";
        }
        if !self.queue.is_empty() || !self.may_play(action) {
            if source == RANDOM {
                return "busy";
            }
            if !self.queue.iter().any(|a| a == action) {
                if self.queue.len() >= self.max_queued {
                    self.queue.remove(0);
                }
                self.queue.push(action.to_string());
            }
            return "queued";
        }
        self.last_action = Some(action.to_string());
        self.last_time = Some(Instant::now());
        "played"
    }

    pub fn tick(&mut self, silent: bool) -> Option<String> {
        if let Some(next) = self.queue.first().cloned() {
            if self.may_play(&next) {
                self.queue.remove(0);
                self.last_action = Some(next.clone());
                self.last_time = Some(Instant::now());
                return Some(next);
            }
            return None;
        }
        if self.every > 0.0 && silent && self.since_last() >= self.every {
            let options: Vec<String> = self
                .actions
                .iter()
                .filter(|a| Some(a.as_str()) != self.last_action.as_deref())
                .cloned()
                .collect();
            let pool = if options.is_empty() {
                &self.actions
            } else {
                &options
            };
            if !pool.is_empty() {
                let idx = rand::rng().random_range(0..pool.len());
                let chosen = pool[idx].clone();
                self.last_action = Some(chosen.clone());
                self.last_time = Some(Instant::now());
                return Some(chosen);
            }
        }
        None
    }
}

// ─── Read Video (ffmpeg H.264 + AAC MP4, B4, D17) ──────────────────────────

pub fn new_read_id() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    hex[..24].to_string()
}

pub fn cleanup_read_videos(folder: &Path) {
    static ID_RE: OnceLock<Regex> = OnceLock::new();
    let re = ID_RE.get_or_init(|| Regex::new(r"^[0-9a-f]{24}$").unwrap());
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let mut videos: Vec<(f64, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().and_then(|s| s.to_str()) == Some("mp4")
                && p.file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| re.is_match(s))
                    .unwrap_or(false)
        })
        .map(|p| {
            let mtime = fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            (mtime, p)
        })
        .collect();
    videos.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let now = now_secs();
    for (idx, (mtime, path)) in videos.into_iter().enumerate() {
        if idx >= READ_VIDEO_MAX_KEPT || now - mtime > READ_VIDEO_KEEP_SECS {
            let _ = fs::remove_file(path);
        }
    }
}

// ─── Session Recorder (POST /record, B8, B9) ───────────────────────────────

/// Applied at the encoder, after lip sync. Cached frames and landmarks stay in source coordinates.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutputFrame {
    pub size: Option<(u32, u32)>,
    cover: bool,
}

impl OutputFrame {
    pub fn parse(aspect: &str, fit: &str) -> Result<Self, String> {
        let size = match aspect {
            "original" => None,
            "9:21" => Some((720, 1680)),
            "9:16" => Some((720, 1280)),
            "3:4" => Some((720, 960)),
            "1:1" => Some((720, 720)),
            "4:3" => Some((960, 720)),
            "16:9" => Some((1280, 720)),
            "21:9" => Some((1680, 720)),
            _ => return Err("不支持的输出画幅".into()),
        };
        let cover = match fit {
            "cover" => true,
            "contain" => false,
            _ => return Err("画面适配只能是 contain 或 cover".into()),
        };
        Ok(Self { size, cover })
    }

    pub fn filter(self) -> String {
        let Some((w, h)) = self.size else {
            return "null".into();
        };
        let adjustment = if self.cover {
            // Keep some headroom when cutting a portrait down to landscape.
            format!("increase,crop={w}:{h}:(iw-ow)/2:(ih-oh)/5")
        } else {
            format!("decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2")
        };
        format!("scale={w}:{h}:force_original_aspect_ratio={adjustment},setsar=1")
    }
}

pub struct SessionRecorder {
    frame: OutputFrame,
    temp: PathBuf,
    output: PathBuf,
    video: Option<BufWriter<File>>,
    audio: Option<BufWriter<File>>,
    size: (u32, u32),
    frames: usize,
    last: Option<Arc<[u8]>>,
    error: Option<String>,
}

impl SessionRecorder {
    pub fn start(dir: &Path, id: &str, size: (u32, u32), frame: OutputFrame) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let temp = dir.join(format!(".capture-{}", Uuid::new_v4().simple()));
        fs::create_dir(&temp).map_err(|e| e.to_string())?;
        let mut capture = Self {
            frame, temp, output: dir.join(format!("{id}.mp4")), size,
            video: None, audio: None, frames: 0, last: None, error: None,
        };
        capture.video = Some(BufWriter::new(File::create(capture.temp.join("video.bgr")).map_err(|e| e.to_string())?));
        capture.audio = Some(BufWriter::new(File::create(capture.temp.join("audio.pcm")).map_err(|e| e.to_string())?));
        Ok(capture)
    }

    pub fn append(&mut self, frame: &MediaFrame) {
        if let Err(error) = self.write(&frame.bgr, &frame.pcm) {
            self.error = Some(error.to_string());
        }
        self.last = Some(frame.bgr.clone());
    }

    pub fn pad(&mut self, pixels: &[u8], frames: usize) {
        for _ in 0..frames {
            if let Err(error) = self.write(pixels, &[0.0; 640]) {
                self.error = Some(error.to_string());
                return;
            }
        }
    }

    fn write(&mut self, pixels: &[u8], pcm: &[f32]) -> std::io::Result<()> {
        self.video.as_mut().unwrap().write_all(pixels)?;
        self.audio.as_mut().unwrap().write_all(&f32_to_s16le(pcm))?;
        self.frames += 1;
        Ok(())
    }

    pub fn stop(mut self, pad_tail: bool) -> Result<(PathBuf, f64), String> {
        if pad_tail {
            if let Some(last) = self.last.clone() {
                self.pad(&last, LEAD_TAIL_FRAMES);
            }
        }
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.frames == 0 {
            return Err("录制没有收到音视频帧".into());
        }
        self.video.take().unwrap().into_inner().map_err(|e| e.to_string())?;
        self.audio.take().unwrap().into_inner().map_err(|e| e.to_string())?;
        let encoded = self.temp.join("encoded.mp4");
        let args = [
            "-nostdin", "-y", "-loglevel", "error", "-f", "rawvideo", "-pixel_format", "bgr24",
            "-video_size", &format!("{}x{}",self.size.0,self.size.1), "-framerate", "25", "-i", "video.bgr",
            "-f", "s16le", "-ar", "16000", "-ac", "1", "-i", "audio.pcm",
            "-vf", &self.frame.filter(), "-c:v", "libx264", "-threads", "2", "-preset", "veryfast", "-crf", "20",
            "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "128k", "-movflags", "+faststart", "encoded.mp4",
        ];
        let out = Command::new("ffmpeg").args(args).current_dir(&self.temp).output()
            .map_err(|e| format!("启动录制编码失败：{e}"))?;
        if !out.status.success() {
            return Err(format!("录制编码失败：{}", String::from_utf8_lossy(&out.stderr)));
        }
        fs::rename(encoded, &self.output).map_err(|e| e.to_string())?;
        let seconds = (self.frames as f64 / f64::from(FPS) * 10.0).round() / 10.0;
        Ok((self.output.clone(), seconds))
    }
}

impl Drop for SessionRecorder {
    fn drop(&mut self) {
        self.video.take();
        self.audio.take();
        let _ = fs::remove_dir_all(&self.temp);
    }
}

// ─── Read Director (B4 direct=true) ────────────────────────────────────────

pub fn strip_bracket_tags(text: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let re = TAG_RE.get_or_init(|| Regex::new(r"[\[【][^\[\]【】\n]{1,16}[\]】]").unwrap());
    re.replace_all(text, "").into_owned()
}

pub fn same_words(original: &str, directed: &str) -> bool {
    let norm = |s: &str| -> String {
        strip_bracket_tags(s)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    };
    norm(original) == norm(directed)
}

// ─── Audio Decoding for /humanaudio (B6) ───────────────────────────────────

pub fn decode_audio_to_16k_f32(bytes: &[u8]) -> Result<Vec<f32>, String> {
    // Fast path: standard PCM WAV
    if bytes.len() >= 44 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        let channels = u16::from_le_bytes([bytes[22], bytes[23]]) as usize;
        let sr = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
        let bits = u16::from_le_bytes([bytes[34], bytes[35]]);
        if bits == 16 && channels >= 1 && sr > 0 {
            // Find "data" chunk
            let mut pos = 12usize;
            while pos + 8 <= bytes.len() {
                let id = &bytes[pos..pos + 4];
                let size = u32::from_le_bytes([
                    bytes[pos + 4],
                    bytes[pos + 5],
                    bytes[pos + 6],
                    bytes[pos + 7],
                ]) as usize;
                let data_start = pos + 8;
                if id == b"data" && data_start <= bytes.len() {
                    let end = (data_start + size).min(bytes.len());
                    let raw = &bytes[data_start..end];
                    let samples = s16le_to_f32(raw);
                    let mono: Vec<f32> = if channels > 1 {
                        samples.into_iter().step_by(channels).collect()
                    } else {
                        samples
                    };
                    return Ok(resample_linear(&mono, sr, SAMPLE_RATE));
                }
                pos = data_start.saturating_add(size);
            }
        }
    }

    // Fallback: decode with ffmpeg to 16kHz mono s16le
    let mut child = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-f",
            "s16le",
            "-ar",
            &SAMPLE_RATE.to_string(),
            "-ac",
            "1",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg decode failed: {e}"))?;
    let out = std::thread::scope(|scope| {
        let mut stdin = child.stdin.take().expect("piped ffmpeg stdin");
        let writer = scope.spawn(move || stdin.write_all(bytes));
        let result = child.wait_with_output();
        let _ = writer.join();
        result
    }).map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("音频文件格式无法解码".to_string());
    }
    Ok(s16le_to_f32(&out.stdout))
}

// ─── SceneCache (F7) & VisionCooldown (G3) ─────────────────────────────────

pub const VISION_EVENTS: &[(&str, &str, &str)] = &[
    ("wave", "hand", "观众对着镜头向你挥手打招呼"),
    ("thumbs_up", "hand", "观众对着镜头给你点了个赞"),
    ("heart", "hand", "观众对着镜头给你比了个心"),
    ("smile", "face", "观众看着镜头笑了"),
    ("surprise", "face", "观众看着镜头，一脸惊讶"),
];

pub fn vision_event_info(kind: &str) -> Option<(&'static str, &'static str)> {
    VISION_EVENTS
        .iter()
        .find(|(k, _, _)| *k == kind)
        .map(|(_, fam, desc)| (*fam, *desc))
}

pub fn vision_enabled() -> bool {
    match env::var("VISION")
        .unwrap_or_else(|_| "1".into())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "0" | "false" | "no" | "off" | "disable" | "disabled" => false,
        _ => true,
    }
}

pub fn vision_cooldown_secs(family: &str) -> (f64, f64) {
    let gesture = env::var("VISION_GESTURE_COOLDOWN")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(20.0);
    let face = env::var("VISION_FACE_COOLDOWN")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(60.0);
    let gap = env::var("VISION_GESTURE_GAP")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(8.0);
    let same = if family == "face" { face } else { gesture };
    (same, gap)
}

#[derive(Default)]
pub struct VisionCooldown {
    last: Mutex<HashMap<(String, String), Instant>>,
}

impl VisionCooldown {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take(&self, session_id: &str, kind: &str, family: &str, same: f64, gap: f64) -> (bool, f64) {
        let mut guard = self.last.lock().unwrap();
        let now = Instant::now();
        let mut left = 0.0f64;

        let check = |map: &HashMap<(String, String), Instant>, k: &str, limit: f64| -> f64 {
            if let Some(prev) = map.get(&(session_id.to_string(), k.to_string())) {
                limit - now.duration_since(*prev).as_secs_f64()
            } else {
                -1.0
            }
        };

        left = left.max(check(&guard, kind, same));
        let fam_key = format!("family:{family}");
        left = left.max(check(&guard, &fam_key, gap));
        if family == "face" {
            left = left.max(check(&guard, "family:hand", gap));
        }
        if left > 0.0 {
            return (false, (left * 10.0).round() / 10.0);
        }
        guard.insert((session_id.to_string(), kind.to_string()), now);
        guard.insert((session_id.to_string(), fam_key), now);
        (true, 0.0)
    }
}

#[derive(Default)]
pub struct SceneCache {
    inner: Mutex<SceneCacheInner>,
}

#[derive(Default)]
struct SceneCacheInner {
    descriptions: HashMap<(String, String), String>,
    in_flight: HashSet<(String, String)>,
}

impl SceneCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn valid_scene_id(raw: Option<&str>) -> Result<Option<String>, String> {
        static RE: OnceLock<Regex> = OnceLock::new();
        let Some(s) = raw else {
            return Ok(None);
        };
        if s.is_empty() {
            return Ok(None);
        }
        let re = RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").unwrap());
        if !re.is_match(s) {
            return Err("invalid scene".to_string());
        }
        Ok(Some(s.to_string()))
    }

    pub fn put(
        self: &Arc<Self>,
        llm: crate::services::llm_run::Llm,
        session_id: &str,
        scene_id: &str,
        jpeg: Vec<u8>,
    ) {
        let key = (session_id.to_string(), scene_id.to_string());
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.descriptions.contains_key(&key) || inner.in_flight.contains(&key) {
                return;
            }
            inner.in_flight.insert(key.clone());
        }
        let cache = self.clone();
        tokio::spawn(async move {
            let timeout = env::var("VISION_TIMEOUT")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(10);
            if let Ok(desc) = llm::vision_look(&llm, &jpeg, None, timeout).await {
                let mut inner = cache.inner.lock().unwrap();
                inner.descriptions.insert(key.clone(), desc);
                inner.in_flight.remove(&key);
            } else {
                let mut inner = cache.inner.lock().unwrap();
                inner.in_flight.remove(&key);
            }
        });
    }

    pub fn get(&self, session_id: &str, scene_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .descriptions
            .get(&(session_id.to_string(), scene_id.to_string()))
            .cloned()
    }

    pub fn drop_session(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.descriptions.retain(|(sid, _), _| sid != session_id);
        inner.in_flight.retain(|(sid, _)| sid != session_id);
    }
}
