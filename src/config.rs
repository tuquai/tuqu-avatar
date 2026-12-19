use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::data::avatars::{pick_default, ready_avatars};

#[derive(Parser, Debug, Clone)]
#[command(name = "tuqu-avatar", about = "图趣千颜 · Tuqu Avatar")]
pub struct CliArgs {
    /// YAML 配置文件路径（设为空字符串可跳过）
    #[arg(short = 'c', long = "config", default_value = "config.yaml")]
    pub config: String,

    /// 项目根目录（包含 LiveTalking/、data/、motion/、tools/）
    #[arg(long = "repo-dir")]
    pub repo_dir: Option<PathBuf>,

    #[arg(long = "fps")]
    pub fps: Option<i64>,

    #[arg(short = 'l')]
    pub l: Option<i64>,

    #[arg(short = 'm')]
    pub m: Option<i64>,

    #[arg(short = 'r')]
    pub r: Option<i64>,

    #[arg(long = "model")]
    pub model: Option<String>,

    #[arg(long = "avatar_id", alias = "avatar-id")]
    pub avatar_id: Option<String>,

    #[arg(long = "batch_size", alias = "batch-size")]
    pub batch_size: Option<i64>,

    #[arg(long = "motion_return_speed", alias = "motion-return-speed")]
    pub motion_return_speed: Option<i64>,

    #[arg(long = "motion_transition", alias = "motion-transition")]
    pub motion_transition: Option<String>,

    #[arg(long = "motion_transition_frames", alias = "motion-transition-frames")]
    pub motion_transition_frames: Option<i64>,

    #[arg(long = "customvideo_config", alias = "customvideo-config")]
    pub customvideo_config: Option<String>,

    #[arg(long = "tts")]
    pub tts: Option<String>,

    #[arg(long = "REF_FILE", alias = "ref-file")]
    pub ref_file: Option<String>,

    #[arg(long = "REF_TEXT", alias = "ref-text")]
    pub ref_text: Option<String>,

    #[arg(long = "transport")]
    pub transport: Option<String>,

    #[arg(long = "stun")]
    pub stun: Option<String>,

    #[arg(long = "max_session", alias = "max-session")]
    pub max_session: Option<usize>,

    #[arg(long = "video_kbps", alias = "video-kbps")]
    pub video_kbps: Option<i64>,

    #[arg(long = "video_kbps_max", alias = "video-kbps-max")]
    pub video_kbps_max: Option<i64>,

    #[arg(long = "video_preset", alias = "video-preset")]
    pub video_preset: Option<String>,

    #[arg(long = "host")]
    pub host: Option<String>,

    #[arg(long = "listenport")]
    pub listenport: Option<u16>,

    #[arg(long = "https-port", alias = "https_port")]
    pub https_port: Option<u16>,

    #[arg(long = "tls-cert", alias = "tls_cert")]
    pub tls_cert: Option<String>,

    #[arg(long = "tls-key", alias = "tls_key")]
    pub tls_key: Option<String>,
}

/// Mirrors LiveTalking/config.py `opt` namespace serialized by `GET /api/admin/config`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub config: String,
    pub fps: i64,
    pub l: i64,
    pub m: i64,
    pub r: i64,
    pub model: String,
    pub avatar_id: Option<String>,
    pub batch_size: i64,
    pub motion_return_speed: i64,
    pub motion_transition: String,
    pub motion_transition_frames: i64,
    pub customvideo_config: String,
    pub customopt: Vec<Value>,
    pub tts: String,
    #[serde(rename = "REF_FILE")]
    pub ref_file: String,
    #[serde(rename = "REF_TEXT")]
    pub ref_text: Option<String>,
    pub transport: String,
    pub stun: String,
    /// Cloudflare API base (自助公网直播); CLOUDFLARE_API_BASE overrides it, tests point it at a mock.
    pub cloudflare_api: String,
    /// The cloudflared program 自助公网直播 runs (CLOUDFLARED overrides it).
    pub cloudflared_bin: String,
    /// The rehearsal room's HTTP port, for its /health.
    pub rehearsal_port: u16,
    /// 自助公网直播 closes after OBS has not pushed for this long.
    pub public_idle_secs: u64,
    pub max_session: usize,
    pub video_kbps: i64,
    pub video_kbps_max: i64,
    pub video_preset: String,
    pub host: String,
    pub listenport: u16,
    pub https_port: u16,
    pub tls_cert: String,
    pub tls_key: String,
}

#[derive(Debug, Clone)]
pub struct Paths {
    /// The data: `LiveTalking/data`, `data/`, `motion/` (`--repo-dir`).
    pub repo_root: PathBuf,
    /// The Python tools, workers and their environments (`tools/`, `LiveTalking/avatars`, `.venv`, `.ditto`): this
    /// repo, whatever data it runs on.
    pub code_root: PathBuf,
    pub livetalking_dir: PathBuf,
    pub web_dir: PathBuf,
    pub tools_dir: PathBuf,
    pub settings_file: PathBuf,
    pub pi_agent_dir: PathBuf,
    pub integrations_file: PathBuf,
    pub moods_json: PathBuf,
    pub custom_moods_file: PathBuf,
    pub live_hosts_file: PathBuf,
    /// the voices made here for each host and which one it speaks with (data::host_voices)
    pub host_voices_file: PathBuf,
    pub avatars_dir: PathBuf,
    pub phrases_dir: PathBuf,
    pub fillers_dir: PathBuf,
    pub attachments_dir: PathBuf,
    pub read_videos_dir: PathBuf,
    pub record_dir: PathBuf,
    pub motion_dir: PathBuf,
}

impl Paths {
    pub fn from_repo_root(repo_root: PathBuf) -> Self {
        let livetalking_dir = repo_root.join("LiveTalking");
        let lt_data = livetalking_dir.join("data");
        let settings_file = env::var("SETTINGS_FILE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| repo_root.join("data").join("settings.json"));
        let integrations_file = env::var("INTEGRATIONS_FILE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| repo_root.join("integrations.json"));
        let custom_moods_file = env::var("CUSTOM_MOODS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| lt_data.join("custom_moods.json"));

        let web_dir = web_dir();
        let pi_agent_dir = crate::claw::pi_auth::resolve_pi_agent_dir(&repo_root);
        let code_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        Self {
            web_dir,
            tools_dir: code_root.join("tools"),
            code_root,
            settings_file,
            pi_agent_dir,
            integrations_file,
            moods_json: livetalking_dir.join("avatars").join("moods.json"),
            custom_moods_file,
            live_hosts_file: lt_data.join("live_hosts.json"),
            host_voices_file: lt_data.join("host_voices.json"),
            avatars_dir: lt_data.join("avatars"),
            phrases_dir: lt_data.join("phrases"),
            fillers_dir: lt_data.join("fillers"),
            attachments_dir: lt_data.join("attachments"),
            read_videos_dir: lt_data.join("read_videos"),
            record_dir: lt_data.join("record"),
            motion_dir: repo_root.join("motion"),
            livetalking_dir,
            repo_root,
        }
    }

    pub fn from_repo_root_isolated(repo_root: PathBuf) -> Self {
        let livetalking_dir = repo_root.join("LiveTalking");
        let lt_data = livetalking_dir.join("data");
        Self {
            web_dir: livetalking_dir.join("web"),
            tools_dir: repo_root.join("tools"),
            code_root: repo_root.clone(),
            settings_file: repo_root.join("data").join("settings.json"),
            pi_agent_dir: repo_root.join("data").join("pi").join("agent"),
            integrations_file: repo_root.join("integrations.json"),
            moods_json: livetalking_dir.join("avatars").join("moods.json"),
            custom_moods_file: lt_data.join("custom_moods.json"),
            live_hosts_file: lt_data.join("live_hosts.json"),
            host_voices_file: lt_data.join("host_voices.json"),
            avatars_dir: lt_data.join("avatars"),
            phrases_dir: lt_data.join("phrases"),
            fillers_dir: lt_data.join("fillers"),
            attachments_dir: lt_data.join("attachments"),
            read_videos_dir: lt_data.join("read_videos"),
            record_dir: lt_data.join("record"),
            motion_dir: repo_root.join("motion"),
            livetalking_dir,
            repo_root,
        }
    }
}

/// The pages: this repo's `web/` (they are part of the code, not of the data repo), or `WEB_DIR`.
fn web_dir() -> PathBuf {
    env::var("WEB_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("web"))
}

pub fn detect_repo_root(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if let Ok(env_dir) = env::var("REPO_DIR") {
        if !env_dir.trim().is_empty() {
            return PathBuf::from(env_dir);
        }
    }
    if let Ok(cwd) = env::current_dir() {
        if cwd.join("LiveTalking").join("web").is_dir() {
            return cwd;
        }
        if cwd.join("web").is_dir() && cwd.parent().map(|p| p.join("tools").is_dir()).unwrap_or(false) {
            return cwd.parent().unwrap().to_path_buf();
        }
    }
    // This repository holds its own Python tools and (git-ignored) data since it split from digital-talking-github
    let own_repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if own_repo.join("LiveTalking").is_dir() {
        return own_repo;
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn load_yaml_map(path: &Path) -> HashMap<String, Value> {
    if !path.is_file() {
        return HashMap::new();
    }
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return HashMap::new(),
    };
    let parsed: Value = match serde_yaml::from_str(&content) {
        Ok(v) => v,
        Err(_) => return HashMap::new(),
    };
    let mut out = HashMap::new();
    if let Some(obj) = parsed.as_object() {
        for (k, v) in obj {
            out.insert(k.replace('-', "_"), v.clone());
        }
    }
    out
}

fn yaml_str(map: &HashMap<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    })
}

fn yaml_i64(map: &HashMap<String, Value>, key: &str) -> Option<i64> {
    map.get(key).and_then(|v| match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    })
}

fn env_str(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.is_empty())
}

fn env_i64(key: &str) -> Option<i64> {
    env_str(key).and_then(|s| s.parse().ok())
}

impl AppConfig {
    pub fn from_cli_and_paths(cli: &CliArgs, paths: &Paths) -> Result<Self, String> {
        let yaml_path = if cli.config.is_empty() {
            None
        } else {
            let p = PathBuf::from(&cli.config);
            if p.is_file() {
                Some(p)
            } else {
                let in_lt = paths.livetalking_dir.join(&cli.config);
                if in_lt.is_file() { Some(in_lt) } else { None }
            }
        };
        let yaml = yaml_path.as_deref().map(load_yaml_map).unwrap_or_default();

        let fps = cli.fps.or_else(|| yaml_i64(&yaml, "fps")).unwrap_or(25);
        let l = cli.l.or_else(|| yaml_i64(&yaml, "l")).unwrap_or(10);
        let m = cli.m.or_else(|| yaml_i64(&yaml, "m")).unwrap_or(8);
        let r = cli.r.or_else(|| yaml_i64(&yaml, "r")).unwrap_or(10);
        let model = cli.model.clone().or_else(|| yaml_str(&yaml, "model")).unwrap_or_else(|| "ditto".into());
        let wanted_avatar = cli
            .avatar_id
            .clone()
            .or_else(|| yaml_str(&yaml, "avatar_id"))
            .unwrap_or_default();
        let batch_size = cli.batch_size.or_else(|| yaml_i64(&yaml, "batch_size")).unwrap_or(10);
        let motion_return_speed = cli
            .motion_return_speed
            .or_else(|| yaml_i64(&yaml, "motion_return_speed"))
            .unwrap_or(2);
        let motion_transition = cli
            .motion_transition
            .clone()
            .or_else(|| yaml_str(&yaml, "motion_transition"))
            .or_else(|| env_str("MOTION_TRANSITION"))
            .unwrap_or_else(|| "rife".into());
        let motion_transition_frames = cli
            .motion_transition_frames
            .or_else(|| yaml_i64(&yaml, "motion_transition_frames"))
            .or_else(|| env_i64("MOTION_TRANSITION_FRAMES"))
            .unwrap_or(7);
        let customvideo_config = cli
            .customvideo_config
            .clone()
            .or_else(|| yaml_str(&yaml, "customvideo_config"))
            .unwrap_or_default();
        let tts = cli.tts.clone().or_else(|| yaml_str(&yaml, "tts")).unwrap_or_else(|| "local".into());
        let ref_file = cli
            .ref_file
            .clone()
            .or_else(|| yaml_str(&yaml, "REF_FILE"))
            .unwrap_or_else(|| "voxcpm2".into());
        let ref_text = cli.ref_text.clone().or_else(|| yaml_str(&yaml, "REF_TEXT"));
        let transport = cli
            .transport
            .clone()
            .or_else(|| yaml_str(&yaml, "transport"))
            .unwrap_or_else(|| "webrtc".into());
        let stun = cli
            .stun
            .clone()
            .or_else(|| yaml_str(&yaml, "stun"))
            .unwrap_or_else(|| "stun:stun.freeswitch.org:3478".into());
        let max_session = cli
            .max_session
            .or_else(|| yaml_i64(&yaml, "max_session").map(|v| v.max(1) as usize))
            .unwrap_or(1)
            .max(1);
        let video_kbps = cli.video_kbps.or_else(|| yaml_i64(&yaml, "video_kbps")).unwrap_or(4000);
        let video_kbps_max = cli
            .video_kbps_max
            .or_else(|| yaml_i64(&yaml, "video_kbps_max"))
            .unwrap_or(6000);
        let video_preset = cli
            .video_preset
            .clone()
            .or_else(|| yaml_str(&yaml, "video_preset"))
            .unwrap_or_else(|| "veryfast".into());
        let host = cli
            .host
            .clone()
            .or_else(|| yaml_str(&yaml, "host"))
            .or_else(|| env_str("HOST"))
            .unwrap_or_else(|| "127.0.0.1".into());
        let listenport = cli
            .listenport
            .or_else(|| yaml_i64(&yaml, "listenport").map(|v| v as u16))
            .or_else(|| env_i64("PORT").map(|v| v as u16))
            .unwrap_or(18230);
        let https_port = cli
            .https_port
            .or_else(|| yaml_i64(&yaml, "https_port").map(|v| v as u16))
            .or_else(|| env_i64("HTTPS_PORT").map(|v| v as u16))
            .unwrap_or(0);
        let tls_cert = cli
            .tls_cert
            .clone()
            .or_else(|| yaml_str(&yaml, "tls_cert"))
            .or_else(|| env_str("TLS_CERT"))
            .unwrap_or_default();
        let tls_key = cli
            .tls_key
            .clone()
            .or_else(|| yaml_str(&yaml, "tls_key"))
            .or_else(|| env_str("TLS_KEY"))
            .unwrap_or_default();

        let mut customopt = Vec::new();
        if !customvideo_config.is_empty() {
            let p = PathBuf::from(&customvideo_config);
            let resolved = if p.is_file() {
                p
            } else {
                paths.livetalking_dir.join(&customvideo_config)
            };
            let raw = fs::read_to_string(&resolved)
                .map_err(|e| format!("failed to read customvideo_config {}: {e}", resolved.display()))?;
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("invalid json in customvideo_config: {e}"))?;
            if let Some(arr) = val.as_array() {
                customopt = arr.clone();
            }
        }

        let avatars = ready_avatars(&paths.avatars_dir);
        let avatar_id = pick_default(&wanted_avatar, &avatars);

        Ok(Self {
            config: cli.config.clone(),
            fps,
            l,
            m,
            r,
            model,
            avatar_id,
            batch_size,
            motion_return_speed,
            motion_transition,
            motion_transition_frames,
            customvideo_config,
            customopt,
            tts,
            ref_file,
            ref_text,
            transport,
            stun,
            cloudflare_api: env::var("CLOUDFLARE_API_BASE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| crate::services::cloudflare::API_BASE.to_string()),
            cloudflared_bin: env::var("CLOUDFLARED")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "cloudflared".into()),
            rehearsal_port: 18250,
            public_idle_secs: 600,
            max_session,
            video_kbps,
            video_kbps_max,
            video_preset,
            host,
            listenport,
            https_port,
            tls_cert,
            tls_key,
        })
    }

    pub fn default_for_tests(paths: &Paths) -> Self {
        let avatars = ready_avatars(&paths.avatars_dir);
        let avatar_id = pick_default("", &avatars);
        Self {
            config: String::new(),
            fps: 25,
            l: 10,
            m: 8,
            r: 10,
            model: "ditto".into(),
            avatar_id,
            batch_size: 10,
            motion_return_speed: 2,
            motion_transition: "crossfade".into(), // tests start no RIFE worker
            motion_transition_frames: 7,
            customvideo_config: String::new(),
            customopt: Vec::new(),
            tts: "local".into(),
            ref_file: "voxcpm2".into(),
            ref_text: None,
            transport: "webrtc".into(),
            stun: "stun:stun.freeswitch.org:3478".into(),
            cloudflare_api: crate::services::cloudflare::API_BASE.to_string(),
            cloudflared_bin: "cloudflared".into(),
            rehearsal_port: 18250,
            public_idle_secs: 600,
            max_session: 1,
            video_kbps: 4000,
            video_kbps_max: 6000,
            video_preset: "veryfast".into(),
            host: "127.0.0.1".into(),
            listenport: 18230,
            https_port: 0,
            tls_cert: String::new(),
            tls_key: String::new(),
        }
    }
}
