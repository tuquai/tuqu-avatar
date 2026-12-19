use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use uuid::Uuid;

use crate::services::transition::Transitions;
use webrtc::data_channel::RTCDataChannel;

use crate::config::AppConfig;
use crate::data::avatars::RoleRecord;
use crate::data::settings::{LipSync, VideoQuality};
use crate::services::confirm::ConfirmState;
use crate::services::media::{ActionQueue, SessionRecorder};
use crate::services::playback::{AvatarVisual, SessionMedia};

pub const CHAT_LOG_LIMIT: usize = 200;
const HISTORY_TURNS: usize = 10;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone)]
pub struct SessionOpt {
    pub obs_pair: Option<String>,
    /// When 一键配置 wrote this OBS source (ms; 0 for a source set up before it was sent): the
    /// latest configuration wins the place.
    pub obs_rev: u64,
    pub sessionid: String,
    pub model: String,
    pub avatar_id: String,
    pub ref_file: String,
    pub transport: String,
    pub batch_size: i64,
    pub customopt: Vec<Value>,
    pub frame: crate::services::media::OutputFrame,
    pub video: crate::services::rtc::VideoEncoding,
    /// settings 画质 when the session was opened: a new choice takes effect on the next connect
    pub quality: VideoQuality,
}

impl SessionOpt {
    pub fn from_config(cfg: &AppConfig, sessionid: &str, avatar_override: Option<String>) -> Self {
        Self {
            obs_pair: None,
            obs_rev: 0,
            sessionid: sessionid.to_string(),
            model: cfg.model.clone(),
            avatar_id: avatar_override
                .or_else(|| cfg.avatar_id.clone())
                .unwrap_or_default(),
            ref_file: cfg.ref_file.clone(),
            transport: cfg.transport.clone(),
            batch_size: cfg.batch_size,
            customopt: cfg.customopt.clone(),
            frame: Default::default(),
            video: crate::services::rtc::VideoEncoding {
                kbps: cfg.video_kbps,
                max_kbps: cfg.video_kbps_max,
                preset: cfg.video_preset.clone(),
            },
            quality: VideoQuality::High,
        }
    }

    /// The session at picture quality `quality`: its video bitrate capped to the tier's.
    pub fn with_quality(mut self, quality: VideoQuality) -> Self {
        self.quality = quality;
        self.video = self.video.capped(quality.max_kbps());
        self
    }

    /// Which speech frames Ditto renders a mouth for: none unless the session lip-syncs at all.
    pub fn lip_sync(&self) -> LipSync {
        if self.model == "ditto" {
            self.quality.lip_sync()
        } else {
            LipSync::Off
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub obs_pair: Option<String>,
    #[serde(skip)]
    pub obs_rev: u64,
    pub sessionid: String,
    pub speaking: bool,
    pub recording: bool,
    pub model: String,
    pub avatar_id: String,
    #[serde(rename = "REF_FILE")]
    pub ref_file: String,
    pub transport: String,
    pub batch_size: i64,
    pub customopt: Vec<Value>,
}

#[derive(Debug)]
pub struct ChatLog {
    items: Mutex<VecDeque<Value>>,
    limit: usize,
}

impl ChatLog {
    pub fn new(limit: usize) -> Self {
        Self {
            items: Mutex::new(VecDeque::with_capacity(limit)),
            limit,
        }
    }

    pub fn push(&self, entry: Value) {
        let mut guard = self.items.lock().unwrap();
        if guard.len() >= self.limit {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub fn viewer(&self, text: &str, kind: &str, attachments: Option<Vec<Value>>) -> Value {
        let mut obj = json!({
            "t": now_secs(),
            "role": "viewer",
            "kind": kind,
            "text": text,
        });
        if let Some(att) = attachments {
            if !att.is_empty() {
                obj["attachments"] = Value::Array(att);
            }
        }
        self.push(obj.clone());
        obj
    }

    pub fn avatar(&self, text: &str) -> Value {
        let obj = json!({
            "t": now_secs(),
            "role": "avatar",
            "kind": "chat",
            "text": text,
        });
        self.push(obj.clone());
        obj
    }

    pub fn photo(
        &self,
        id: &str,
        state: &str,
        text: Option<&str>,
        what: Option<&str>,
        url: Option<&str>,
        error: Option<&str>,
    ) -> Value {
        let mut obj = json!({
            "t": now_secs(),
            "role": "avatar",
            "kind": "photo",
            "id": id,
            "state": state,
        });
        if let Some(t) = text {
            obj["text"] = json!(t);
        }
        if let Some(w) = what {
            obj["what"] = json!(w);
        }
        if let Some(u) = url {
            obj["url"] = json!(u);
        }
        if let Some(e) = error {
            obj["error"] = json!(e);
        }
        self.upsert_by_id(id, obj.clone());
        obj
    }

    pub fn work(
        &self,
        id: &str,
        state: &str,
        text: Option<&str>,
        files: Option<&[String]>,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Value {
        let mut obj = json!({
            "t": now_secs(),
            "role": "avatar",
            "kind": "work",
            "id": id,
            "state": state,
        });
        if let Some(t) = text {
            obj["text"] = json!(t);
        }
        if let Some(fs) = files {
            obj["files"] = json!(fs);
        }
        if let Some(r) = result {
            obj["result"] = json!(r);
        }
        if let Some(e) = error {
            obj["error"] = json!(e);
        }
        self.upsert_by_id(id, obj.clone());
        obj
    }

    fn upsert_by_id(&self, id: &str, entry: Value) {
        let mut guard = self.items.lock().unwrap();
        if let Some(existing) = guard
            .iter_mut()
            .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id))
        {
            *existing = entry;
            return;
        }
        if guard.len() >= self.limit {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub fn entries(&self) -> Vec<Value> {
        self.items.lock().unwrap().iter().cloned().collect()
    }
}

/// An unlocked page gets a random bearer token. The Pi process name is separate
/// because it can appear in diagnostics. Session IDs are not credentials.
pub(crate) struct LinkGrant {
    pub host: String,
    pub revision: String,
    pub token: String,
    pub agent: String,
}

pub struct AvatarSession {
    pub opt: SessionOpt,
    pub speaking: Mutex<bool>,
    pub recording: Mutex<bool>,
    pub recorder: Mutex<Option<SessionRecorder>>,
    pub media: SessionMedia,
    pub custom_state: Mutex<Value>,
    pub role: Mutex<Option<RoleRecord>>,
    pub host_id: Mutex<Option<String>>,
    pub(crate) link_grant: Mutex<Option<LinkGrant>>,
    pub read_director_seq: Mutex<u64>,
    pub live_turn: tokio::sync::Mutex<()>,
    pub active_read_id: Mutex<Option<String>>,
    pub talk_gen: AtomicU64,
    pub chat_log: ChatLog,
    pub history: Mutex<VecDeque<Value>>,
    pub action_queue: Mutex<Option<ActionQueue>>,
    /// the motion effects asked for this session (services/effects.rs)
    pub effects: Mutex<crate::services::effects::EffectBook>,
    pub confirm_state: AsyncMutex<ConfirmState>,
    // Idle chat
    pub idle_chat_every: Mutex<f64>,
    pub idle_chat_last: Mutex<Instant>,
    pub idle_chat_started: Mutex<bool>,
    pub idle_chat_info: Mutex<Value>,
    // Observation & WebRTC DataChannel
    separate_observation: AtomicBool,
    observation_channel: Mutex<Option<Arc<RTCDataChannel>>>,
    pub live_observation_epoch: Mutex<u64>,
    pub live_observation_closed: Mutex<u64>,
    pub live_observation_at: Mutex<Option<Instant>>,
    pub live_observation_cancel: Mutex<Option<Arc<AtomicBool>>>,
    pub live_observation_playback: Mutex<Option<Value>>,
    pub live_observation_active: AtomicBool,
    pub live_viewer_active: AtomicBool,
    // SSE subscribers
    pub sse_senders: Mutex<Vec<(u64, mpsc::UnboundedSender<String>)>>,
    next_sse_id: Mutex<u64>,
}

impl AvatarSession {
    pub fn new(opt: SessionOpt) -> Arc<Self> {
        Self::with_visual(opt, AvatarVisual::load(Path::new(""), Path::new("")), Transitions::off())
    }

    fn with_visual(opt: SessionOpt, visual: Arc<AvatarVisual>, transitions: Arc<Transitions>) -> Arc<Self> {
        Arc::new(Self {
            opt,
            speaking: Mutex::new(false),
            recording: Mutex::new(false),
            recorder: Mutex::new(None),
            media: SessionMedia::new(visual, transitions),
            custom_state: Mutex::new(Value::Null),
            role: Mutex::new(None),
            host_id: Mutex::new(None),
            link_grant: Mutex::new(None),
            read_director_seq: Mutex::new(0),
            live_turn: tokio::sync::Mutex::new(()),
            active_read_id: Mutex::new(None),
            talk_gen: AtomicU64::new(0),
            chat_log: ChatLog::new(CHAT_LOG_LIMIT),
            history: Mutex::new(VecDeque::with_capacity(HISTORY_TURNS * 2)),
            action_queue: Mutex::new(None),
            effects: Mutex::new(Default::default()),
            confirm_state: AsyncMutex::new(ConfirmState::default()),
            idle_chat_every: Mutex::new(0.0),
            idle_chat_last: Mutex::new(Instant::now()),
            idle_chat_started: Mutex::new(false),
            idle_chat_info: Mutex::new(json!({})),
            separate_observation: AtomicBool::new(false),
            observation_channel: Mutex::new(None),
            live_observation_epoch: Mutex::new(0),
            live_observation_closed: Mutex::new(0),
            live_observation_at: Mutex::new(None),
            live_observation_cancel: Mutex::new(None),
            live_observation_playback: Mutex::new(None),
            live_observation_active: AtomicBool::new(false),
            live_viewer_active: AtomicBool::new(false),
            sse_senders: Mutex::new(Vec::new()),
            next_sse_id: Mutex::new(1),
        })
    }

    pub fn set_actions(&self, actions: Vec<String>) {
        if !actions.is_empty() {
            *self.action_queue.lock().unwrap() = Some(ActionQueue::new(actions));
        }
    }

    pub fn set_separate_observation(&self, enabled: bool) {
        self.separate_observation.store(enabled, Ordering::SeqCst);
    }

    pub fn set_observation_channel(&self, dc: Option<Arc<RTCDataChannel>>) {
        *self.observation_channel.lock().unwrap() = dc;
    }

    pub fn observation_channel(&self) -> Option<Arc<RTCDataChannel>> {
        self.observation_channel.lock().unwrap().clone()
    }

    pub fn is_speaking(&self) -> bool {
        *self.speaking.lock().unwrap()
    }

    pub fn is_recording(&self) -> bool {
        *self.recording.lock().unwrap()
    }

    pub fn set_custom_state(&self, audiotype: Value) {
        *self.custom_state.lock().unwrap() = audiotype;
    }

    pub fn custom_state(&self) -> Value {
        self.custom_state.lock().unwrap().clone()
    }

    pub fn next_read_director_seq(&self) -> u64 {
        let mut seq = self.read_director_seq.lock().unwrap();
        *seq += 1;
        *seq
    }

    pub fn read_director_seq_val(&self) -> u64 {
        *self.read_director_seq.lock().unwrap()
    }

    pub fn set_active_read_id(&self, id: Option<String>) {
        *self.active_read_id.lock().unwrap() = id;
    }

    pub fn talk_generation(&self) -> u64 {
        self.talk_gen.load(Ordering::SeqCst)
    }

    pub fn flush_talk(&self) {
        self.talk_gen.fetch_add(1, Ordering::SeqCst);
        *self.speaking.lock().unwrap() = false;
        let mut seq = self.read_director_seq.lock().unwrap();
        *seq += 1;
        drop(seq);
        self.media.cancel_gift_show();
        self.media.cancel_read();
        self.effects.lock().unwrap().started();
        if let Some(read_id) = self.active_read_id.lock().unwrap().take() {
            self.send_msg(
                json!({
                    "status": "read_video",
                    "id": read_id,
                    "error": "朗读被打断，没有生成视频",
                })
                .to_string(),
            );
        }
    }

    pub fn touch_idle(&self, params: &Value) {
        *self.idle_chat_last.lock().unwrap() = Instant::now();
        let mut info = self.idle_chat_info.lock().unwrap();
        if let Some(tts) = params.get("tts") {
            info["tts"] = tts.clone();
        }
        if let Some(llm) = params.get("llm") {
            info["llm"] = llm.clone();
        }
    }

    pub fn push_history(&self, user: &str, assistant: &str) {
        let mut guard = self.history.lock().unwrap();
        guard.push_back(json!({ "role": "user", "content": user }));
        guard.push_back(json!({ "role": "assistant", "content": assistant }));
        while guard.len() > HISTORY_TURNS * 2 {
            guard.pop_front();
        }
    }

    pub fn cancel_active_observation(&self, emit_sse: bool) {
        let cancel = self.live_observation_cancel.lock().unwrap().clone();
        if let Some(flag) = cancel {
            if !flag.swap(true, Ordering::SeqCst) && emit_sse {
                if let Some(active) = self.live_observation_playback.lock().unwrap().clone() {
                    let mut evt = active;
                    evt["status"] = json!("observation_cancelled");
                    self.send_msg(evt.to_string());
                }
            }
        }
    }

    pub fn subscribe_sse(&self) -> (u64, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut id_guard = self.next_sse_id.lock().unwrap();
        let id = *id_guard;
        *id_guard += 1;
        self.sse_senders.lock().unwrap().push((id, tx));
        (id, rx)
    }

    pub fn unsubscribe_sse(&self, id: u64) {
        self.sse_senders.lock().unwrap().retain(|(sid, _)| *sid != id);
    }

    pub fn send_msg(&self, msg: String) {
        let mut senders = self.sse_senders.lock().unwrap();
        senders.retain(|(_, tx)| tx.send(msg.clone()).is_ok());
    }

    pub fn summary(&self) -> SessionSummary {
        SessionSummary {
            obs_pair: self.opt.obs_pair.clone(),
            obs_rev: self.opt.obs_rev,
            sessionid: self.opt.sessionid.clone(),
            speaking: self.is_speaking(),
            recording: self.is_recording(),
            model: self.opt.model.clone(),
            avatar_id: self.opt.avatar_id.clone(),
            ref_file: self.opt.ref_file.clone(),
            transport: self.opt.transport.clone(),
            batch_size: self.opt.batch_size,
            customopt: self.opt.customopt.clone(),
        }
    }
}

pub struct SessionManager {
    sessions: Mutex<HashMap<String, Option<Arc<AvatarSession>>>>,
    max_session: Mutex<usize>,
    repo: PathBuf,
    avatars_dir: PathBuf,
    visuals: Mutex<HashMap<String, Weak<AvatarVisual>>>,
    /// motion transitions, one RIFE worker for the server
    transitions: Arc<Transitions>,
}

impl SessionManager {
    pub fn new(max_session: usize, repo: PathBuf, avatars_dir: PathBuf, transitions: Arc<Transitions>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            max_session: Mutex::new(max_session.max(1)),
            repo,
            avatars_dir,
            visuals: Mutex::new(HashMap::new()),
            transitions,
        }
    }

    pub fn pin_active_avatar(&self, id: &str) -> Result<(), String> {
        let cached = self.visuals.lock().unwrap().get(id).and_then(Weak::upgrade);
        if let Some(visual) = cached {
            visual.pin()?;
        }
        Ok(())
    }

    pub fn reload_avatar(&self, id: &str) {
        // Existing sessions retain their frame snapshot and worker while new ones load the rebuild.
        self.visuals.lock().unwrap().remove(id);
    }

    pub fn set_max_session(&self, n: usize) {
        *self.max_session.lock().unwrap() = n.max(1);
    }

    pub fn max_session(&self) -> usize {
        *self.max_session.lock().unwrap()
    }

    pub fn get_session(&self, sessionid: &str) -> Option<Arc<AvatarSession>> {
        self.sessions
            .lock()
            .unwrap()
            .get(sessionid)
            .and_then(|s| s.clone())
    }

    pub fn has_session(&self, sessionid: &str) -> bool {
        self.get_session(sessionid).is_some()
    }

    pub fn any_speaking(&self) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter_map(|s| s.as_ref())
            .any(|s| s.is_speaking())
    }

    pub fn add_session(&self, sessionid: Option<String>, session: Arc<AvatarSession>) -> String {
        let sid = sessionid.unwrap_or_else(|| Uuid::new_v4().to_string());
        self.sessions.lock().unwrap().insert(sid.clone(), Some(session));
        sid
    }

    pub fn create_session(&self, opt: SessionOpt) -> Result<String, String> {
        let mut guard = self.sessions.lock().unwrap();
        let active = guard.values().filter(|v| v.is_some()).count();
        let max_s = *self.max_session.lock().unwrap();
        if active >= max_s {
            return Err(format!("Maximum session limit reached ({active}/{max_s})"));
        }
        let sid = if opt.sessionid.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            opt.sessionid.clone()
        };
        let mut opt = opt;
        opt.sessionid = sid.clone();
        let visual = {
            let mut cache = self.visuals.lock().unwrap();
            match cache.get(&opt.avatar_id).and_then(Weak::upgrade) {
                Some(visual) => visual,
                None => {
                    let visual = AvatarVisual::load(&self.repo, &self.avatars_dir.join(&opt.avatar_id));
                    cache.insert(opt.avatar_id.clone(), Arc::downgrade(&visual));
                    visual
                }
            }
        };
        // below high the GPU is left to lip-sync: cuts crossfade
        let transitions = if opt.quality.rife() {
            self.transitions.clone()
        } else {
            self.transitions.without_rife()
        };
        let session = AvatarSession::with_visual(opt, visual, transitions);
        guard.insert(sid.clone(), Some(session));
        Ok(sid)
    }

    pub fn remove_session(&self, sessionid: &str) {
        let removed = self.sessions.lock().unwrap().remove(sessionid).flatten();
        if let Some(s) = removed {
            s.cancel_active_observation(false);
            s.flush_talk();
        }
    }

    pub fn list_summaries(&self) -> Vec<SessionSummary> {
        let guard = self.sessions.lock().unwrap();
        guard
            .values()
            .filter_map(|s| s.as_ref().map(|sess| sess.summary()))
            .collect()
    }

    pub fn avatar_in_use(&self, avatar_id: &str) -> bool {
        let guard = self.sessions.lock().unwrap();
        guard
            .values()
            .filter_map(|s| s.as_ref())
            .any(|s| s.opt.avatar_id == avatar_id)
    }
}
