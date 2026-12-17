use crate::data::settings::LipSync;
use crate::services::ditto::{DittoFrame, DittoWorkerClient, crossfade_bgr};
use crate::services::media::{LEAD_TAIL_FRAMES, SessionRecorder};
use crate::services::motion::{CutRequest, MotionClip, MotionCursor, Shot};
use crate::services::paste::paste_lower;
use crate::services::transition::Transitions;
use crate::session::AvatarSession;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio::time::Instant;

pub const SAMPLES: usize = 640;
pub const FRAME_TIME: Duration = Duration::from_millis(40);
const DITTO_DELAY: usize = 24;
const DITTO_BATCH: usize = 4;
/// Frames rendered before a sentence starts playing, and again when playback catches up with the
/// renderer mid-sentence (0.48 s). While VoxCPM synthesizes on the same GPU, Ditto renders a frame
/// in about 60 ms instead of 30 (measured 2026-12-08), slower than the 40 ms it plays for: without
/// a lead the speech stutters every few frames, with it the renderer catches up once VoxCPM is
/// done, and a sentence that still runs dry pauses once rather than stuttering on.
const PREROLL: usize = 12;
/// The most frames rendered ahead of playback (each is a few MB).
const MAX_AHEAD: usize = 36;

/// Rendered frames waiting to be played (see PREROLL).
struct PlayoutBuffer<T> {
    queue: std::collections::VecDeque<T>,
    /// filling up to PREROLL before playing (at the start, and after running dry)
    filling: bool,
    /// the renderer has finished the sentence
    ended: bool,
    /// times playback ran dry mid-sentence
    underruns: usize,
}

/// What playback does next.
enum Playout<T> {
    Play(T),
    /// wait for the renderer
    Wait,
    Done,
}

impl<T> PlayoutBuffer<T> {
    fn new() -> Self {
        Self { queue: Default::default(), filling: true, ended: false, underruns: 0 }
    }

    /// Whether to take another rendered frame now.
    fn wants_more(&self) -> bool {
        !self.ended && self.queue.len() < MAX_AHEAD
    }

    fn push(&mut self, frame: T) {
        self.queue.push_back(frame);
    }

    fn end(&mut self) {
        self.ended = true;
    }

    fn next(&mut self) -> Playout<T> {
        if self.filling {
            if self.queue.len() < PREROLL && !self.ended {
                return Playout::Wait;
            }
            self.filling = false;
        }
        match self.queue.pop_front() {
            Some(frame) => Playout::Play(frame),
            None if self.ended => Playout::Done,
            None => {
                self.filling = true;
                self.underruns += 1;
                Playout::Wait
            }
        }
    }
}

/// A sentence's 16 kHz speech: the whole clip, or pieces still arriving from the TTS stream.
pub struct SpeechSource {
    pcm: Vec<f32>,
    more: Option<tokio::sync::mpsc::UnboundedReceiver<Vec<f32>>>,
}

impl SpeechSource {
    pub fn whole(pcm: Vec<f32>) -> Self {
        Self { pcm, more: None }
    }

    /// The same speech with `samples` of silence before it (a script's pause tag).
    pub fn after_silence(mut self, samples: usize) -> Self {
        let mut pcm = vec![0.0; samples];
        pcm.append(&mut self.pcm);
        self.pcm = pcm;
        self
    }

    /// A source fed piece by piece; it ends when the sender is dropped.
    pub fn channel() -> (tokio::sync::mpsc::UnboundedSender<Vec<f32>>, Self) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (tx, Self { pcm: Vec::new(), more: Some(rx) })
    }

    /// Waits until `samples` have arrived or the stream ended; false when cancelled meanwhile.
    async fn wait_for(&mut self, samples: usize, cancelled: &impl Fn() -> bool) -> bool {
        while self.pcm.len() < samples {
            let Some(more) = self.more.as_mut() else { break };
            match tokio::time::timeout(FRAME_TIME, more.recv()).await {
                Ok(Some(piece)) => self.pcm.extend_from_slice(&piece),
                Ok(None) => self.more = None,
                Err(_) if cancelled() => return false,
                Err(_) => {}
            }
        }
        !cancelled()
    }

    /// The frames that can be played now: whole frames while more is coming, all of them (the last
    /// padded) once the stream ended.
    fn frames(&self) -> usize {
        match self.more {
            Some(_) => self.pcm.len() / SAMPLES,
            None => self.pcm.len().div_ceil(SAMPLES),
        }
    }

    /// All of the speech, once the stream ended.
    pub async fn collect(mut self) -> Vec<f32> {
        self.wait_for(usize::MAX, &|| false).await;
        self.pcm
    }
}

impl From<Vec<f32>> for SpeechSource {
    fn from(pcm: Vec<f32>) -> Self {
        Self::whole(pcm)
    }
}

impl From<&[f32]> for SpeechSource {
    fn from(pcm: &[f32]) -> Self {
        Self::whole(pcm.to_vec())
    }
}

/// Per-sentence state for the cancellable camera commentary channel.
pub struct ObservationAudio {
    epoch: u64,
    caption: Option<String>,
    pts: u32,
}

impl ObservationAudio {
    pub fn new(epoch: u64, id: Option<&str>, text: &str) -> Self {
        Self {
            epoch,
            caption: id.map(|id| serde_json::json!({ "id": id, "text": text }).to_string()),
            pts: 0,
        }
    }

    async fn send_frame(&mut self, session: &AvatarSession, pcm: &[f32; SAMPLES]) -> bool {
        let Some(channel) = session.observation_channel() else { return false };
        let bytes = crate::services::voxcpm::f32_to_s16le(pcm);
        let sent = crate::services::rtc::send_observation_packet(
            &channel,
            self.epoch as f64,
            self.pts,
            self.caption.as_deref(),
            &bytes,
        )
        .await;
        self.caption = None;
        self.pts = self.pts.wrapping_add(SAMPLES as u32);
        sent
    }
}

pub struct MediaFrame {
    pub bgr: Arc<[u8]>,
    pub pcm: [f32; SAMPLES],
    pub rtc_audio: bool,
}


pub struct AvatarVisual {
    size: (u32, u32),
    images: Vec<PathBuf>,
    snapshot: RwLock<Option<AvatarSnapshot>>,
    clips: Vec<MotionClip>,
    /// each clip emotion once, in order, with its clips.json `speech` flag
    moods: Vec<(String, Option<bool>)>,
    repo: PathBuf,
    avatar: PathBuf,
    ditto: AsyncMutex<WorkerState>,
    /// A warm-up holds the worker lock while the worker starts: speech waits for it then.
    warming: AtomicBool,
}

struct AvatarSnapshot(PathBuf);

impl Drop for AvatarSnapshot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct WorkerState {
    client: Option<DittoWorkerClient>,
    fed: i32,
    retry_at: Option<Instant>,
}

impl WorkerState {
    async fn ready(&mut self, visual: &AvatarVisual) -> bool {
        if self.client.is_some() {
            return true;
        }
        if self.retry_at.is_some_and(|time| time > Instant::now()) {
            return false;
        }
        let source = visual.worker_source();
        if !source.join("ditto_source.pkl").is_file()
            || !visual.repo.join("tools/ditto_env.sh").is_file()
        {
            return false;
        }
        match DittoWorkerClient::spawn(&visual.repo, &source).await {
            Ok(client) => {
                self.client = Some(client);
                self.fed = 0;
                true
            }
            Err(err) => {
                self.fail(&err);
                false
            }
        }
    }

    fn fail(&mut self, err: &str) {
        tracing::warn!("Ditto worker unavailable, playing source clip: {err}");
        self.client = None;
        self.retry_at = Some(Instant::now() + Duration::from_secs(10));
    }

    async fn step(&mut self, pcm: &[f32], indices: &[i32]) -> Vec<Option<DittoFrame>> {
        let Some(client) = self.client.as_mut() else {
            return vec![None; indices.len()];
        };
        let first = self.fed - DITTO_DELAY as i32;
        match client.step(pcm, first, indices).await {
            Ok(frames) => {
                self.fed += (pcm.len() / SAMPLES) as i32;
                frames
            }
            Err(err) => {
                self.fail(&err);
                vec![None; indices.len()]
            }
        }
    }
}

impl AvatarVisual {
    pub fn load(repo: &Path, avatar: &Path) -> Arc<Self> {
        let mut paths: Vec<_> = fs::read_dir(avatar.join("full_imgs"))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg")
                    })
            })
            .collect();
        paths.sort_by_key(|path| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(u64::MAX)
        });
        let size = paths
            .first()
            .and_then(|path| image::image_dimensions(path).ok())
            .map(|(w, h)| (w & !1, h & !1))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .unwrap_or((64, 64));
        let metadata: Option<Value> = fs::read(avatar.join("clips.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok());
        let mut moods: Vec<(String, Option<bool>)> = Vec::new();
        for clip in metadata.as_ref().and_then(Value::as_array).into_iter().flatten() {
            if let Some(emotion) = clip["emotion"].as_str().filter(|e| !moods.iter().any(|(m, _)| m == e)) {
                moods.push((emotion.to_owned(), clip["speech"].as_bool()));
            }
        }
        let clips = metadata
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|clip| {
                let start = clip["start"].as_u64()? as usize;
                let end = (clip["end"].as_u64()? as usize).min(paths.len());
                Some(MotionClip {
                    emotion: clip["emotion"].as_str()?.to_owned(),
                    start,
                    end,
                    lip_sync: clip["lip_sync"].as_bool().unwrap_or(true),
                })
                .filter(|c| c.start < c.end)
            })
            .collect();
        Arc::new(Self {
            size,
            images: paths,
            snapshot: RwLock::new(None),
            clips,
            moods,
            repo: repo.to_owned(),
            avatar: avatar.to_owned(),
            ditto: AsyncMutex::new(WorkerState::default()),
            warming: AtomicBool::new(false),
        })
    }

    /// Starts this avatar's Ditto worker now (about 4.5 s on the GPU) rather than on the first
    /// sentence, so the first reply lip-syncs at once.
    pub fn warm(self: &Arc<Self>) {
        if self.warming.swap(true, Ordering::AcqRel) {
            return;
        }
        let visual = self.clone();
        tokio::spawn(async move {
            let mut worker = visual.ditto.lock().await;
            worker.ready(&visual).await;
            visual.warming.store(false, Ordering::Release);
        });
    }

    pub fn pin(&self) -> Result<(), String> {
        let mut snapshot = self.snapshot.write().unwrap();
        if snapshot.is_some() || self.images.is_empty() {
            return Ok(());
        }
        let dir = self
            .avatar
            .parent()
            .ok_or("形象目录没有上级目录")?
            .join(".sessions")
            .join(uuid::Uuid::new_v4().simple().to_string());
        let pinned = AvatarSnapshot(dir);
        let images = pinned.0.join("full_imgs");
        fs::create_dir_all(&images).map_err(|e| e.to_string())?;
        for path in &self.images {
            let name = path.file_name().ok_or("形象帧缺少文件名")?;
            fs::hard_link(path, images.join(name))
                .map_err(|e| format!("保留当前会话形象帧失败：{e}"))?;
        }
        for name in ["ditto_source.pkl", "ditto_crops.npy"] {
            let path = self.avatar.join(name);
            if path.is_file() {
                fs::hard_link(path, pinned.0.join(name))
                    .map_err(|e| format!("保留当前会话 Ditto 文件失败：{e}"))?;
            }
        }
        *snapshot = Some(pinned);
        Ok(())
    }

    fn worker_source(&self) -> PathBuf {
        self.snapshot
            .read()
            .unwrap()
            .as_ref()
            .map(|p| p.0.clone())
            .unwrap_or_else(|| self.avatar.clone())
    }

    fn index(&self, emotion: &str, frame: usize) -> Option<usize> {
        let clip = self.clips.iter().find(|clip| clip.emotion == emotion);
        clip.map(|clip| clip.start + frame % (clip.end - clip.start))
            .or_else(|| (!self.images.is_empty()).then(|| frame % self.images.len()))
    }

    /// The image of `shot`: the avatar frame read from disk, RIFE's in-between image, or without
    /// one the cut's two frames blended.
    fn shot(&self, shot: &Shot) -> Arc<[u8]> {
        match shot {
            Shot::Frame(index) => self.frame(*index),
            Shot::Between {
                image: Some(image), ..
            } => image.clone(),
            Shot::Between {
                image: None,
                from,
                to,
                t,
                ..
            } => crossfade_bgr(&self.frame(*from), &self.frame(*to), *t).into(),
        }
    }

    fn frame(&self, index: usize) -> Arc<[u8]> {
        let (w, h) = self.size;
        let file = self.images.get(index).and_then(|path| {
            let pinned = self.snapshot.read().unwrap();
            let path = match pinned.as_ref() {
                Some(p) => p.0.join("full_imgs").join(path.file_name()?),
                None => path.clone(),
            };
            image::ImageReader::open(path).ok()
        });
        if let Some(image) = file.and_then(|reader| reader.decode().ok()) {
            let rgb = if image.width() >= w
                && image.height() >= h
                && image.width() - w < 2
                && image.height() - h < 2
            {
                image.crop_imm(0, 0, w, h).to_rgb8()
            } else {
                image
                    .resize_exact(w, h, image::imageops::FilterType::Triangle)
                    .to_rgb8()
            };
            let mut bgr = rgb.into_raw();
            for p in bgr.chunks_exact_mut(3) {
                p.swap(0, 2);
            }
            bgr.into()
        } else {
            vec![32; (w * h * 3) as usize].into()
        }
    }
}

pub struct SessionMedia {
    visual: Arc<AvatarVisual>,
    bus: broadcast::Sender<Arc<MediaFrame>>,
    started: AtomicBool,
    playing: AtomicBool,
    cursor: Mutex<Shots>,
    transitions: Arc<Transitions>,
    playback: AsyncMutex<()>,
    /// the reading being recorded: its id, its recorder, and whether it has begun (`read_records`)
    read: Mutex<Option<(String, SessionRecorder, bool)>>,
    last: Mutex<Option<Arc<[u8]>>>,
    /// set when speech ends: the idle frames that follow blend out of its last lip-synced frame
    fade_out: Mutex<FadeOut>,
}

/// How much of the lip-synced mouth a frame gains (speech starting) or loses (speech ended) per
/// frame: four frames, 0.16 s, each way.
const MOUTH_FADE_STEP: f32 = 0.25;

/// The way back from the last lip-synced frame to the plain idle frames once speech has ended, the
/// reverse of the fade-in at its start. The mouth Ditto drew and the frame's own differ a little in
/// opening and size, and a cut from one to the other flashes. (Python base_avatar.py 说话→静音过渡.)
#[derive(Default)]
struct FadeOut {
    from: Option<(Arc<[u8]>, f32)>,
}

impl FadeOut {
    /// Speech ended on `last` (a lip-synced frame) shown at `alpha` over the plain frame.
    fn start(&mut self, last: Arc<[u8]>, alpha: f32) {
        self.from = (alpha > 0.0).then_some((last, alpha));
    }

    fn clear(&mut self) {
        self.from = None;
    }

    /// The lip-synced frame and its weight for the next idle frame, while the fade lasts.
    fn next(&mut self) -> Option<(Arc<[u8]>, f32)> {
        let (last, alpha) = self.from.take()?;
        let alpha = alpha - MOUTH_FADE_STEP;
        if alpha <= 0.0 {
            return None;
        }
        self.from = Some((last.clone(), alpha));
        Some((last, alpha))
    }
}

/// The motion cursor, shared by the idle loop and speech. Speech takes its frames before it plays
/// them (Ditto renders ahead), and the idle loop went on taking the frames after them meanwhile: the
/// first spoken frame then jumped back to frames already shown, at every sentence, and a cut under
/// way played its in-between frames out of order under a misplaced mouth (苏晚晴's sway and
/// raised hand). From speech's first frame on, the idle loop holds its picture instead.
///
/// A clip no mouth is drawn on (an effect) and speech never overlap: speech claims the picture
/// only when no such clip is playing, and such a clip does not start while speech has it claimed.
struct Shots {
    cursor: MotionCursor,
    speech_ahead: bool,
    speech_claimed: bool,
}

impl Shots {
    fn new(cursor: MotionCursor) -> Self {
        Self {
            cursor,
            speech_ahead: false,
            speech_claimed: false,
        }
    }

    /// Starts `action`; Err, and nothing changes, for a clip without lips while speech has the
    /// picture.
    fn act(&mut self, action: &str) -> Result<Option<CutRequest>, ()> {
        if self.cursor.in_show() { return Err(()); }
        if (self.speech_claimed || self.speech_ahead) && self.cursor.lip_sync(action) == Some(false) {
            return Err(());
        }
        Ok(self.cursor.act(action))
    }

    /// Claims the picture for speech about to start; false while a clip without lips plays.
    fn claim_for_speech(&mut self) -> bool {
        if self.cursor.in_show() || self.cursor.without_lips() {
            return false;
        }
        self.speech_claimed = true;
        true
    }

    /// The next idle frame, or None while speech has frames taken: hold the picture shown.
    fn idle(&mut self) -> Option<Shot> {
        (!self.speech_ahead).then(|| self.cursor.advance())
    }

    fn speech(&mut self) -> Shot {
        self.speech_ahead = true;
        self.cursor.advance()
    }

    /// Speech is over (played or cancelled): idle frames go on after what it took.
    fn speech_done(&mut self) {
        self.speech_ahead = false;
        self.speech_claimed = false;
    }
}

impl SessionMedia {
    pub fn new(visual: Arc<AvatarVisual>, transitions: Arc<Transitions>) -> Self {
        let cursor = MotionCursor::new(visual.clips.clone(), visual.images.len(), transitions.steps());
        Self {
            visual,
            transitions,
            bus: broadcast::channel(8).0,
            started: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            cursor: Mutex::new(Shots::new(cursor)),
            playback: AsyncMutex::new(()),
            read: Mutex::new(None),
            last: Mutex::new(None),
            fade_out: Mutex::new(FadeOut::default()),
        }
    }

    /// Starts the avatar's Ditto worker ahead of the first sentence.
    pub fn warm_ditto(&self) {
        self.visual.warm();
    }

    pub fn size(&self) -> (u32, u32) {
        self.visual.size
    }

    pub fn latest(&self) -> Arc<[u8]> {
        self.last.lock().unwrap().clone().unwrap_or_else(|| {
            self.visual
                .frame(self.visual.index("neutral", 0).unwrap_or(0))
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<MediaFrame>> {
        self.bus.subscribe()
    }

    /// The emotions of the avatar's clips, each with its clips.json `speech` flag (whether it is
    /// played for sentences; None: the mood's kind decides).
    pub fn clip_moods(&self) -> &[(String, Option<bool>)] {
        &self.visual.moods
    }

    /// Starts an action clip; a clip mid-way returns to neutral first (see motion.rs), its
    /// in-between frames made meanwhile. False, and nothing starts, for an effect (a clip without
    /// lips) while speech has the picture.
    /// Whether the avatar has a clip of `emotion` that no mouth is drawn on (a motion effect).
    pub fn has_silent_clip(&self, emotion: &str) -> bool {
        self.visual.clips.iter().any(|clip| clip.emotion == emotion && !clip.lip_sync)
    }

    pub fn in_gift_show(&self) -> bool {
        self.cursor.lock().unwrap().cursor.in_show()
    }

    pub fn in_effect(&self) -> bool {
        self.cursor.lock().unwrap().cursor.without_lips()
    }

    pub fn cancel_gift_show(&self) {
        self.cursor.lock().unwrap().cursor.cancel_show();
    }

    pub fn start_gift_show(&self, keys: &[String]) {
        let mut shots = self.cursor.lock().unwrap();
        if shots.speech_claimed || shots.speech_ahead || shots.cursor.in_show() { return; }
        let cut = shots.cursor.start_show(keys);
        drop(shots);
        self.make_between(cut);
    }

    pub fn set_action(&self, action: &str) -> bool {
        let Ok(cut) = self.cursor.lock().unwrap().act(action) else {
            return false;
        };
        self.make_between(cut);
        true
    }

    /// Waits while an effect plays (no mouth can be drawn on it), then holds off new effects until
    /// the returned claim is dropped; None when the speech is cancelled meanwhile.
    async fn claim_for_speech(&self, cancelled: &impl Fn() -> bool) -> Option<SpeechClaim<'_>> {
        let started = Instant::now();
        loop {
            if cancelled() {
                return None;
            }
            if self.cursor.lock().unwrap().claim_for_speech() {
                if started.elapsed() > FRAME_TIME {
                    tracing::info!("speech waited {} ms for an effect to end", started.elapsed().as_millis());
                }
                return Some(SpeechClaim { media: self });
            }
            tokio::time::sleep(FRAME_TIME).await;
        }
    }

    /// Loops the clip of `mood` (None: neutral) from now on, the same way (see motion.rs).
    pub fn set_mood(&self, mood: Option<&str>) {
        let cut = self.cursor.lock().unwrap().cursor.set_mood(mood);
        self.make_between(cut);
    }

    /// Makes the in-between frames of `cut`, if any, in the background.
    fn make_between(&self, cut: Option<CutRequest>) {
        let Some(cut) = cut else { return };
        let (visual, transitions) = (self.visual.clone(), self.transitions.clone());
        tokio::spawn(async move {
            let started = Instant::now();
            let ends = visual.clone();
            let Ok((a, b)) = tokio::task::spawn_blocking(move || (ends.frame(cut.from), ends.frame(cut.to))).await else {
                return;
            };
            let frames = transitions.interpolate(&a, &b, visual.size, cut.steps).await;
            tracing::info!(
                "motion transition {} -> {}: {} frames in {} ms",
                cut.from,
                cut.to,
                frames.len(),
                started.elapsed().as_millis()
            );
            let _ = cut.frames.set(frames);
        });
    }

    fn idle_shot(&self) -> Option<Shot> {
        self.cursor.lock().unwrap().idle()
    }

    fn speech_shot(&self) -> Shot {
        self.cursor.lock().unwrap().speech()
    }

    fn emit(&self, session: &AvatarSession, frame: MediaFrame, part: Part) {
        *self.last.lock().unwrap() = Some(frame.bgr.clone());
        if let Some(recorder) = session.recorder.lock().unwrap().as_mut() {
            recorder.append(&frame);
        }
        if let Some((active, recorder, rolling)) = self.read.lock().unwrap().as_mut() {
            let (record, roll) = read_records(part, active, *rolling);
            *rolling = roll;
            if record {
                recorder.append(&frame);
            }
        }
        let _ = self.bus.send(Arc::new(frame));
    }

    pub fn start_idle(session: &Arc<AvatarSession>) {
        if session.media.started.swap(true, Ordering::AcqRel) {
            return;
        }
        if !session.media.visual.clips.is_empty() {
            session.media.transitions.warm(); // RIFE loads in a second or so: before the first action
        }
        let session = Arc::downgrade(session);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(FRAME_TIME);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let Some(session) = session.upgrade() else {
                    break;
                };
                let media = &session.media;
                if media.playing.load(Ordering::Acquire) {
                    continue;
                }
                if media.bus.receiver_count() == 0 && session.recorder.lock().unwrap().is_none() {
                    continue;
                }
                // a motion effect waiting starts once no speech has the picture; actions wait for it
                let effect = session.effects.lock().unwrap().pending().map(str::to_owned);
                if let Some(effect) = effect {
                    if media.set_action(&effect) {
                        session.effects.lock().unwrap().started();
                    }
                } else if !media.in_gift_show() && !media.in_effect() && let Some(action) = session
                    .action_queue
                    .lock()
                    .unwrap()
                    .as_mut()
                    .and_then(|q| q.tick(true))
                {
                    media.set_action(&action);
                }
                let Some(shot) = media.idle_shot() else {
                    // speech has taken the frames after this picture: hold it until speech plays
                    if !media.playing.load(Ordering::Acquire) {
                        let held = MediaFrame {
                            bgr: media.latest(),
                            pcm: [0.0; SAMPLES],
                            rtc_audio: true,
                        };
                        media.emit(&session, held, Part::Wait);
                    }
                    continue;
                };
                let visual = media.visual.clone();
                let fade = media.fade_out.lock().unwrap().next();
                let Ok(bgr) = tokio::task::spawn_blocking(move || {
                    let base = visual.shot(&shot);
                    match fade {
                        Some((last, alpha)) => crossfade_bgr(&base, &last, alpha).into(),
                        None => base,
                    }
                })
                .await
                else {
                    break;
                };
                if !media.playing.load(Ordering::Acquire) {
                    media.emit(
                        &session,
                        MediaFrame {
                            bgr,
                            pcm: [0.0; SAMPLES],
                            rtc_audio: true,
                        },
                        Part::Idle,
                    );
                }
            }
        });
    }

    pub fn start_read(&self, dir: &Path, id: &str, frame: crate::services::media::OutputFrame) -> Result<(), String> {
        let mut capture = SessionRecorder::start(dir, id, self.size(), frame)?;
        capture.pad(&self.latest(), LEAD_TAIL_FRAMES);
        *self.read.lock().unwrap() = Some((id.to_string(), capture, false));
        Ok(())
    }

    /// Reading `id` has begun (a sentence's gesture started before its first word is heard): the
    /// frames from now on are its video, silent ones included.
    pub fn roll_read(&self, id: &str) {
        if let Some((active, _, rolling)) = self.read.lock().unwrap().as_mut()
            && active == id
        {
            *rolling = true;
        }
    }

    pub fn finish_read(&self, id: &str) -> Option<SessionRecorder> {
        let mut read = self.read.lock().unwrap();
        if read.as_ref().is_some_and(|(active, _, _)| active == id) {
            return read.take().map(|(_, recorder, _)| recorder);
        }
        None
    }

    pub fn cancel_read(&self) {
        self.read.lock().unwrap().take();
    }

    /// A directed effect is part of the read video. Send every frame with silence to both
    /// the live stream and the read recorder, keeping the speech cursor in its current mood.
    pub async fn play_read_effect(&self, session: &AvatarSession, id: &str, key: &str, generation: u64) {
        let Some(clip) = self.visual.clips.iter().find(|clip| !clip.lip_sync && clip.emotion == key) else {
            return;
        };
        let _playback = self.playback.lock().await;
        let cancelled = || generation != session.talk_generation();
        let Some(_claim) = self.claim_for_speech(&cancelled).await else { return };
        self.playing.store(true, Ordering::Release);
        let _guard = Speaking { session };
        let mut tick = tokio::time::interval(FRAME_TIME);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for index in clip.start..clip.end {
            let visual = self.visual.clone();
            let Ok(bgr) = tokio::task::spawn_blocking(move || visual.frame(index)).await else { break };
            tick.tick().await;
            if cancelled() { break; }
            self.emit(session, MediaFrame { bgr, pcm: [0.0; SAMPLES], rtc_audio: true }, Part::Of(id));
        }
        tick.tick().await;
    }

    pub async fn play(
        &self,
        session: &AvatarSession,
        speech: impl Into<SpeechSource>,
        generation: u64,
        cancel: Option<&AtomicBool>,
        read_id: Option<&str>,
        mut observation: Option<ObservationAudio>,
    ) {
        let _playback = self.playback.lock().await;
        let cancelled = || {
            generation != session.talk_generation()
                || cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
        };
        let mut speech = speech.into();
        if !speech.wait_for(1, &cancelled).await || speech.pcm.is_empty() {
            return;
        }
        // released when this returns, however it returns: idle frames go on after what speech took
        let Some(_claim) = self.claim_for_speech(&cancelled).await else {
            return;
        };
        let (ready, mut rendered) = tokio::sync::mpsc::channel(DITTO_BATCH);
        // one step being pasted while the next renders
        let (pasting_tx, mut pasting_rx) = tokio::sync::mpsc::channel(1);
        let forward = async move {
            while let Some((pasted, audio)) = pasting_rx.recv().await {
                let pasted: Result<Vec<(Arc<[u8]>, Option<Arc<[u8]>>)>, _> = pasted.await;
                let Ok(pasted) = pasted else { return };
                for ((base, mouth), audio) in pasted.into_iter().zip(audio) {
                    if ready.send((base, mouth, audio)).await.is_err() {
                        return;
                    }
                }
            }
        };
        let produce = async move {
            let lip_sync = session.opt.lip_sync();
            let mut worker = if lip_sync != LipSync::Off {
                match self.visual.ditto.try_lock() {
                    Ok(worker) => Some(worker),
                    // the worker is starting for this avatar: wait for it rather than skip lip-sync
                    Err(_) if self.visual.warming.load(Ordering::Acquire) => {
                        Some(self.visual.ditto.lock().await)
                    }
                    // another session of this avatar is speaking with it
                    Err(_) => None,
                }
            } else {
                None
            };
            if let Some(active) = worker.as_mut() {
                if active.ready(&self.visual).await {
                    // Ditto needs lookahead before the first outgoing speech frame.
                    if !speech.wait_for(DITTO_DELAY * SAMPLES, &cancelled).await {
                        return;
                    }
                    for offset in (0..DITTO_DELAY).step_by(DITTO_BATCH) {
                        if cancelled() {
                            return;
                        }
                        active
                            .step(&padded_pcm(&speech.pcm, offset, DITTO_BATCH), &[])
                            .await;
                        if active.client.is_none() {
                            break;
                        }
                    }
                }
            }
            // Ditto's input runs DITTO_DELAY frames ahead of what is played
            let lookahead = if worker.as_ref().is_some_and(|w| w.client.is_some()) { DITTO_DELAY } else { 0 };
            let mut offset = 0;
            let mut last_crop = None;
            loop {
                let needed = (offset + DITTO_BATCH + lookahead) * SAMPLES;
                if !speech.wait_for(needed, &cancelled).await {
                    return;
                }
                let count = DITTO_BATCH.min(speech.frames().saturating_sub(offset));
                if count == 0 {
                    return;
                }
                let audio: Vec<[f32; SAMPLES]> = (offset..offset + count)
                    .map(|frame| {
                        let mut chunk = [0.0; SAMPLES];
                        let pcm = padded_pcm(&speech.pcm, frame, 1);
                        chunk.copy_from_slice(&pcm);
                        chunk
                    })
                    .collect();
                let shots: Vec<Shot> = (0..count).map(|_| self.speech_shot()).collect();
                let cuts: Vec<_> = shots
                    .iter()
                    .map(|shot| match shot {
                        Shot::Between { from, to, t, .. } => Some((*from, *to, *t)),
                        Shot::Frame(_) => None,
                    })
                    .collect();
                let indices: Vec<_> = shots
                    .iter()
                    .enumerate()
                    .map(|(i, shot)| ditto_index(shot.index(), offset + i, lip_sync))
                    .collect();
                let visual = self.visual.clone();
                let base_frames = tokio::task::spawn_blocking(move || {
                    shots.iter().map(|shot| visual.shot(shot)).collect::<Vec<_>>()
                });
                let mut crops = vec![None; count];
                let mut crop_size = 0;
                if let Some(active) = worker.as_mut() {
                    crop_size = active
                        .client
                        .as_ref()
                        .map(|client| client.frame_size)
                        .unwrap_or(0);
                    crops = active
                        .step(&padded_pcm(&speech.pcm, offset + DITTO_DELAY, count), &indices)
                        .await;
                    hold_undrawn(&mut crops, &indices, &mut last_crop);
                    if let Some(client) = active.client.as_ref() {
                        place_between(&mut crops, &cuts, &client.places);
                    }
                }
                let Ok(base_frames) = base_frames.await else {
                    return;
                };
                let (size, detail) = (self.visual.size, session.opt.quality.mouth_detail());
                // ~35 ms a frame (paste.rs): the frames of a step are pasted side by side, and while
                // the next step renders, so pasting adds nothing to Ditto's time
                let pasted = tokio::task::spawn_blocking(move || {
                    std::thread::scope(|scope| {
                        let pasting: Vec<_> = base_frames
                            .into_iter()
                            .zip(crops)
                            .map(|(base, crop)| {
                                scope.spawn(move || {
                                    let mouth = crop.and_then(|crop| {
                                        paste_lower(&base, size, crop_size, &crop, detail)
                                    });
                                    (base, mouth)
                                })
                            })
                            .collect();
                        pasting
                            .into_iter()
                            .map(|paste| paste.join().expect("mouth paste panicked"))
                            .collect::<Vec<_>>()
                    })
                });
                if pasting_tx.send((pasted, audio)).await.is_err() {
                    return;
                }
                offset += count;
            }
        };
        let consume = async move {
            let mut guard = None;
            let mut tick = tokio::time::interval(FRAME_TIME);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut transition: Option<Arc<[u8]>> = None;
            let mut alpha = 0.0f32;
            let mut interrupted = false;
            let mut buffer = PlayoutBuffer::new();
            let mut held: Option<Arc<[u8]>> = None;
            loop {
                // take what is rendered, without waiting
                while buffer.wants_more() {
                    match rendered.try_recv() {
                        Ok(frame) => buffer.push(frame),
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => buffer.end(),
                    }
                }
                let (base, mouth, audio) = match buffer.next() {
                    Playout::Play(frame) => frame,
                    Playout::Done => break,
                    Playout::Wait => {
                        // Once speaking, the stream keeps its clock: the last picture is held with
                        // silence. A gap in what is sent left the browser's audio and video buffers
                        // to catch up on their own, and the mouth no longer matched the voice.
                        let next = match held.as_ref() {
                            Some(picture) => tokio::select! {
                                frame = rendered.recv() => Some(frame),
                                _ = tick.tick() => {
                                    let pcm = [0.0; SAMPLES];
                                    self.emit(session, MediaFrame { bgr: picture.clone(), pcm, rtc_audio: true }, Part::Wait);
                                    None
                                }
                            },
                            None => Some(rendered.recv().await),
                        };
                        match next {
                            Some(Some(frame)) => buffer.push(frame),
                            Some(None) => buffer.end(),
                            None => {}
                        }
                        if cancelled() {
                            interrupted = true;
                            break;
                        }
                        continue;
                    }
                };
                if cancelled() {
                    interrupted = true;
                    break;
                }
                if guard.is_none() {
                    self.playing.store(true, Ordering::Release);
                    *session.speaking.lock().unwrap() = true;
                    guard = Some(Speaking { session });
                    self.fade_out.lock().unwrap().clear();
                    tick.reset_immediately();
                }
                tick.tick().await;
                if cancelled() {
                    interrupted = true;
                    break;
                }
                let bgr = if let Some(mouth) = mouth {
                    alpha = (alpha + MOUTH_FADE_STEP).min(1.0);
                    let pixels = if alpha == 1.0 {
                        mouth.clone()
                    } else {
                        crossfade_bgr(&base, &mouth, alpha).into()
                    };
                    transition = Some(mouth);
                    pixels
                } else if let Some(last) = transition.as_ref().filter(|_| alpha > 0.0) {
                    alpha = (alpha - MOUTH_FADE_STEP).max(0.0);
                    crossfade_bgr(&base, last, alpha).into()
                } else {
                    base
                };
                // Send at the video clock, never enqueue an entire sentence into the 16 KiB
                // channel. On congestion keep this frame and the rest on the regular Opus track.
                if let Some(output) = observation.as_mut() {
                    if !output.send_frame(session, &audio).await {
                        tracing::warn!("observation channel unavailable, continuing on the audio track");
                        observation = None;
                    }
                }
                held = Some(bgr.clone());
                self.emit(
                    session,
                    MediaFrame {
                        bgr,
                        pcm: audio,
                        rtc_audio: observation.is_none(),
                    },
                    read_id.map_or(Part::Idle, Part::Of),
                );
            }
            if buffer.underruns > 0 {
                tracing::warn!(underruns = buffer.underruns, "speech ran dry while lip-sync rendered (GPU busy): paused to refill");
            }
            // the idle frames after this one blend out of the mouth instead of cutting to the frame's own
            if let Some(last) = transition {
                self.fade_out.lock().unwrap().start(last, alpha);
            }
            if guard.is_some() && !interrupted {
                tick.tick().await;
            }
        };
        tokio::join!(produce, forward, consume);
    }
}

/// Speech's hold on the picture (see Shots), let go when speech is over: played, cancelled or
/// dropped.
struct SpeechClaim<'a> {
    media: &'a SessionMedia,
}

impl Drop for SpeechClaim<'_> {
    fn drop(&mut self) {
        self.media.cursor.lock().unwrap().speech_done();
    }
}

struct Speaking<'a> {
    session: &'a AvatarSession,
}

impl Drop for Speaking<'_> {
    fn drop(&mut self) {
        self.session.media.playing.store(false, Ordering::Release);
        *self.session.speaking.lock().unwrap() = false;
    }
}

/// The avatar frame Ditto is asked to draw for stream frame `frame`: at every other frame the odd
/// ones get -1, not drawn, and show the mouth before them (settings 画质 below high).
fn ditto_index(avatar_frame: usize, frame: usize, lip_sync: LipSync) -> i32 {
    if lip_sync == LipSync::EveryOtherFrame && frame % 2 == 1 {
        -1
    } else {
        avatar_frame as i32
    }
}

/// Where the mouth of an in-between frame goes: `t` of the way from frame `from`'s face to `to`'s,
/// as the in-between image has the face. Ditto's own place is that of the frame it drew from (from
/// or to), where the face is not on a cut that moves it: 苏晚晴's raised hand coming down put the
/// mouth beside her lips. None without both frames' places.
fn between_place(places: &[[f32; 6]], from: usize, to: usize, t: f32) -> Option<[f32; 6]> {
    let (a, b) = (places.get(from)?, places.get(to)?);
    Some(std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t))
}

/// Places the mouth of each in-between frame (`cuts`: its cut's from, to and t) by between_place.
fn place_between(
    crops: &mut [Option<DittoFrame>],
    cuts: &[Option<(usize, usize, f32)>],
    places: &[[f32; 6]],
) {
    for (crop, cut) in crops.iter_mut().zip(cuts) {
        if let (Some(crop), Some((from, to, t))) = (crop.as_mut(), cut) {
            if let Some(place) = between_place(places, *from, *to, *t) {
                crop.m_c2o = place;
            }
        }
    }
}

/// Each frame Ditto was not asked to draw (-1) shows what the frame before it showed; `last` carries
/// that from one step to the next.
fn hold_undrawn(crops: &mut [Option<DittoFrame>], indices: &[i32], last: &mut Option<DittoFrame>) {
    for (crop, &index) in crops.iter_mut().zip(indices) {
        if index < 0 {
            crop.clone_from(last);
        } else {
            last.clone_from(crop);
        }
    }
}

fn padded_pcm(pcm: &[f32], offset: usize, count: usize) -> Vec<f32> {
    let mut audio = vec![0.0; count * SAMPLES];
    let start = (offset * SAMPLES).min(pcm.len());
    let chunk = &pcm[start..(start + count * SAMPLES).min(pcm.len())];
    audio[..chunk.len()].copy_from_slice(chunk);
    audio
}

/// Whether a frame goes into the video of the reading `active`, and whether that reading has begun
/// after it. Its own frames (its words, its effects) do, and begin it; once it has begun, so do the
/// idle frames between them (a gesture started before the first word is heard), until it ends.
/// Before, the wait for the first word is left out. A held picture never is.
fn read_records(part: Part, active: &str, rolling: bool) -> (bool, bool) {
    match part {
        Part::Of(id) if id == active => (true, true),
        Part::Of(_) | Part::Wait => (false, rolling),
        Part::Idle => (rolling, rolling),
    }
}

/// What a frame sent out is to a reading being recorded.
#[derive(Clone, Copy)]
enum Part<'a> {
    /// the host idling: moving, silent
    Idle,
    /// a reading's words or effect
    Of(&'a str),
    /// the last picture held, silent, while lip-sync catches up: it keeps the live stream's clock,
    /// and a video has no clock to keep, so it is cut there and plays on without the stall
    Wait,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_other_frame_ditto_draws_the_even_frames() {
        let asked = |first: usize| -> Vec<i32> {
            (0..4)
                .map(|i| ditto_index(7 + i, first + i, LipSync::EveryOtherFrame))
                .collect()
        };
        assert_eq!(
            (asked(0), asked(3)),
            (vec![7, -1, 9, -1], vec![-1, 8, -1, 10])
        );
    }

    #[test]
    fn at_every_frame_ditto_draws_them_all() {
        let asked: Vec<i32> = (0..3)
            .map(|i| ditto_index(7 + i, i, LipSync::EveryFrame))
            .collect();
        assert_eq!(asked, [7, 8, 9]);
    }

    #[test]
    fn a_frame_not_drawn_shows_the_mouth_before_it() {
        let crop = |x: f32| {
            Some(DittoFrame {
                m_c2o: [1.0, 0.0, x, 0.0, 1.0, 0.0],
                rgb: vec![],
            })
        };
        let mut last = None;
        let mut first = vec![crop(1.0), None, crop(3.0), None];
        hold_undrawn(&mut first, &[0, -1, 2, -1], &mut last);
        let mut next = vec![None, crop(6.0)]; // the next step starts on a frame not drawn
        hold_undrawn(&mut next, &[-1, 5], &mut last);
        let shown: Vec<_> = first
            .iter()
            .chain(&next)
            .map(|c| c.as_ref().unwrap().m_c2o[2])
            .collect();
        assert_eq!(shown, [1.0, 1.0, 3.0, 3.0, 3.0, 6.0]);
    }

    fn played(buffer: &mut PlayoutBuffer<usize>) -> Option<usize> {
        match buffer.next() {
            Playout::Play(frame) => Some(frame),
            _ => None,
        }
    }

    #[test]
    fn playout_waits_for_the_preroll_before_the_first_frame() {
        let mut buffer = PlayoutBuffer::new();
        for frame in 0..PREROLL - 1 {
            buffer.push(frame);
            assert!(matches!(buffer.next(), Playout::Wait), "played with {} frames", frame + 1);
        }
        buffer.push(PREROLL - 1);
        assert_eq!(played(&mut buffer), Some(0));
        assert_eq!(played(&mut buffer), Some(1), "once started it plays what it has");
    }

    #[test]
    fn a_short_sentence_plays_without_waiting_for_a_full_preroll() {
        let mut buffer = PlayoutBuffer::new();
        buffer.push(0);
        buffer.push(1);
        buffer.end();
        assert_eq!((played(&mut buffer), played(&mut buffer)), (Some(0), Some(1)));
        assert!(matches!(buffer.next(), Playout::Done));
    }

    #[test]
    fn running_dry_mid_sentence_refills_before_playing_on() {
        let mut buffer = PlayoutBuffer::new();
        (0..PREROLL).for_each(|frame| buffer.push(frame));
        (0..PREROLL).for_each(|_| assert!(played(&mut buffer).is_some()));
        assert!(matches!(buffer.next(), Playout::Wait));
        assert_eq!(buffer.underruns, 1);
        buffer.push(100);
        assert!(matches!(buffer.next(), Playout::Wait), "one frame is not enough to go on");
        (101..100 + PREROLL).for_each(|frame| buffer.push(frame));
        assert_eq!(played(&mut buffer), Some(100));
    }

    #[test]
    fn at_most_max_ahead_frames_are_held() {
        let mut buffer = PlayoutBuffer::new();
        (0..MAX_AHEAD).for_each(|frame| buffer.push(frame));
        assert!(!buffer.wants_more());
        played(&mut buffer);
        assert!(buffer.wants_more());
        buffer.end();
        assert!(!buffer.wants_more());
    }

    #[tokio::test]
    async fn speech_after_silence_starts_with_that_many_silent_samples() {
        let (tx, source) = SpeechSource::channel();
        tx.send(vec![0.5; 100]).unwrap();
        drop(tx);
        let pcm = source.after_silence(16000).collect().await;
        assert_eq!(pcm.len(), 16100);
        assert!(pcm[..16000].iter().all(|&s| s == 0.0) && pcm[16000] == 0.5);
    }

    fn frame() -> Arc<[u8]> {
        Arc::from(vec![200u8; 12])
    }

    fn weights(fade: &mut FadeOut) -> Vec<f32> {
        std::iter::from_fn(|| fade.next().map(|(_, alpha)| alpha)).collect()
    }

    #[test]
    fn speech_ending_on_a_full_mouth_fades_out_over_three_idle_frames() {
        let mut fade = FadeOut::default();
        fade.start(frame(), 1.0);
        assert_eq!(weights(&mut fade), vec![0.75, 0.5, 0.25]);
    }

    #[test]
    fn speech_ending_part_way_into_its_fade_in_fades_out_from_there() {
        let mut fade = FadeOut::default();
        fade.start(frame(), 0.5);
        assert_eq!(weights(&mut fade), vec![0.25]);
    }

    #[test]
    fn no_fade_without_a_mouth_shown() {
        let mut fade = FadeOut::default();
        fade.start(frame(), 0.0);
        assert_eq!(fade.next().map(|(_, alpha)| alpha), None);
    }

    #[test]
    fn an_in_between_mouth_goes_that_far_from_one_face_to_the_other() {
        let places = [[0.0; 6], [2.0, 4.0, 8.0, 0.0, 2.0, 4.0]];
        let place = between_place(&places, 0, 1, 0.25);
        assert_eq!(place, Some([0.5, 1.0, 2.0, 0.0, 0.5, 1.0]));
    }

    #[test]
    fn only_in_between_frames_have_their_mouth_moved() {
        let crop = |m: f32| {
            Some(DittoFrame {
                m_c2o: [m; 6],
                rgb: Vec::new(),
            })
        };
        let mut crops = vec![crop(7.0), crop(7.0), None];
        let cuts = [None, Some((0, 1, 0.5)), Some((0, 1, 0.5))];
        place_between(&mut crops, &cuts, &[[0.0; 6], [2.0; 6]]);
        let got: Vec<_> = crops
            .iter()
            .map(|c| c.as_ref().map(|c| c.m_c2o[0]))
            .collect();
        assert_eq!(got, vec![Some(7.0), Some(1.0), None]);
    }

    #[test]
    fn an_in_between_mouth_without_both_faces_keeps_its_own_place() {
        assert_eq!(between_place(&[[1.0; 6]], 0, 5, 0.5), None);
    }

    #[test]
    fn a_reading_records_its_silences_once_it_has_begun() {
        assert_eq!(read_records(Part::Idle, "r1", false), (false, false), "the wait for the first word is left out");
        assert_eq!(read_records(Part::Of("r1"), "r1", false), (true, true), "its words begin it");
        assert_eq!(read_records(Part::Idle, "r1", true), (true, true), "then gestures between them are kept");
        assert_eq!(read_records(Part::Of("r0"), "r1", true), (false, true), "another reading's frames are not");
    }

    #[test]
    fn a_reading_video_cuts_the_picture_held_while_lip_sync_catches_up() {
        assert_eq!(read_records(Part::Wait, "r1", true), (false, true));
        assert_eq!(read_records(Part::Wait, "r1", false), (false, false));
    }

    fn shots() -> Shots {
        Shots::new(MotionCursor::new(Vec::new(), 10, 0)) // no clips: the avatar's frames in turn
    }

    #[test]
    fn idle_frames_hold_once_speech_has_taken_frames_ahead() {
        let mut shots = shots();
        let shown: Vec<_> = (0..2).map(|_| shots.idle().map(|s| s.index())).collect();
        let taken: Vec<_> = (0..2).map(|_| shots.speech().index()).collect();
        let held = shots.idle().map(|s| s.index());
        assert_eq!(
            (shown, taken, held),
            (vec![Some(0), Some(1)], vec![2, 3], None)
        );
    }

    #[test]
    fn idle_frames_go_on_after_what_speech_took() {
        let mut shots = shots();
        shots.speech();
        shots.speech();
        shots.speech_done();
        assert_eq!(shots.idle().map(|s| s.index()), Some(2));
    }

    /// neutral 0..10, an effect (not lip-synced) 10..20
    fn effect_shots() -> Shots {
        Shots::new(MotionCursor::new(
            vec![
                MotionClip { emotion: "neutral".into(), start: 0, end: 10, lip_sync: true },
                MotionClip { emotion: "fx_abcdef".into(), start: 10, end: 20, lip_sync: false },
            ],
            20,
            0,
        ))
    }

    #[test]
    fn a_gift_sequence_finishes_each_clip_before_returning_to_idle() {
        let mut shots = effect_shots();
        shots.cursor.start_show(&["fx_abcdef".into(), "neutral".into(), "fx_abcdef".into()]);
        assert!(!shots.claim_for_speech());
        let frames: Vec<_> = (0..31).map(|_| shots.idle().unwrap().index()).collect();
        assert_eq!(frames, (10..20).chain(0..20).chain([0]).collect::<Vec<_>>());
        assert!(shots.claim_for_speech());
    }

    #[test]
    fn speech_cannot_claim_the_picture_while_an_effect_plays() {
        let mut shots = effect_shots();
        assert!(shots.act("fx_abcdef").is_ok());
        shots.idle();
        assert!(!shots.claim_for_speech());
    }

    #[test]
    fn speech_claims_the_picture_once_the_effect_is_over() {
        let mut shots = effect_shots();
        assert!(shots.act("fx_abcdef").is_ok());
        for _ in 0..10 {
            shots.idle();
        }
        assert!(shots.claim_for_speech());
    }

    #[test]
    fn an_effect_does_not_start_once_speech_has_claimed_the_picture() {
        let mut shots = effect_shots();
        assert!(shots.claim_for_speech());
        assert!(shots.act("fx_abcdef").is_err());
        assert_eq!(shots.speech().index(), 0, "speech goes on in the loop, not in the effect");
    }

    #[test]
    fn an_effect_starts_again_after_speech_is_done() {
        let mut shots = effect_shots();
        shots.claim_for_speech();
        shots.speech_done();
        assert!(shots.act("fx_abcdef").is_ok());
    }

    #[test]
    fn an_action_with_lips_starts_while_speech_has_the_picture() {
        let mut shots = Shots::new(MotionCursor::new(
            vec![
                MotionClip { emotion: "neutral".into(), start: 0, end: 10, lip_sync: true },
                MotionClip { emotion: "wave".into(), start: 10, end: 20, lip_sync: true },
            ],
            20,
            0,
        ));
        shots.claim_for_speech();
        assert!(shots.act("wave").is_ok());
    }

    #[test]
    fn speech_starting_again_ends_the_fade() {
        let mut fade = FadeOut::default();
        fade.start(frame(), 1.0);
        fade.clear();
        assert_eq!(fade.next().map(|(_, alpha)| alpha), None);
    }
}
