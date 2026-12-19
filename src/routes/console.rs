use axum::{
    Json, Router,
    extract::{Multipart, Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Local};
use indexmap::IndexMap;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::env;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::data::avatars::{
    avatar_clip_choices_and_actions, list_roles, load_persona, load_role, ready_avatars, valid_id,
};
use crate::data::host_voices;
use crate::response::{json_error, json_ok, json_ok_empty, serve_file};
use crate::services::effects;
use crate::services::read_script;
use crate::services::chat::ensure_idle_chat_started;
use crate::services::media::MANUAL;
use crate::services::voxcpm;
use crate::state::AppState;

const VOXCPM_DEFAULT_DESC: &str = "年轻女性，声音温柔亲切，语速适中，像直播间主播";
const READ_VIDEO_KEEP_SECS: f64 = 7.0 * 24.0 * 3600.0;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/console/rehearsal", get(super::rehearsal::open))
        .route("/api/stream/rehearsal", get(super::rehearsal::target))
        .route("/api/stream/public", get(super::public_live::status))
        .route("/api/stream/public/start", post(super::public_live::start))
        .route("/api/stream/public/stop", post(super::public_live::stop))
        .route("/api/console/gift-show", get(super::gift_show::get_show).post(super::gift_show::save_show))
        .route("/api/console/status", get(console_status))
        .route("/api/console/live-event", post(super::live_chat::respond))
        .route("/api/console/live-events", get(super::live_chat::stream_events))
        .route("/api/live/events", post(super::live_chat::post_events))
        .route("/api/console/actions", get(list_actions))
        .route("/api/console/phrases", get(get_phrases).post(add_phrases))
        .route("/api/console/phrases/delete", post(delete_phrase))
        .route("/api/console/phrases/generate", post(generate_phrases))
        .route("/api/console/fillers", post(post_fillers))
        .route("/api/console/chatlog", get(chat_log))
        .route("/api/console/photo/{avatar}/{name}", get(chat_photo))
        .route("/api/console/read_video/{id}", get(read_video))
        .route("/api/console/roles", get(console_roles))
        .route("/api/console/role", post(set_role))
        .route(
            "/api/console/live_hosts",
            get(console_live_hosts).post(console_publish_host),
        )
        .route("/api/console/live_hosts/delete", post(console_delete_host))
        .route("/api/console/action", post(play_action))
        .route("/api/console/direct", post(direct_script))
        .route("/api/console/action/random", post(random_action))
        .route("/api/console/effect", post(play_effect))
        .route("/api/console/idle_chat", post(idle_chat))
        .route("/api/console/voices", post(add_voice))
        .route("/api/console/voices/design", post(design_voice))
}

pub(super) async fn probe_voxcpm_voices(client: &reqwest::Client, base: &str) -> (bool, Vec<Value>) {
    let url = format!("{base}/api/voices");
    let Ok(resp) = client.get(&url).send().await else {
        return (false, Vec::new());
    };
    if !resp.status().is_success() {
        return (false, Vec::new());
    }
    let Ok(val) = resp.json::<Value>().await else {
        return (false, Vec::new());
    };
    let list = if let Some(arr) = val.as_array() {
        arr.clone()
    } else if let Some(arr) = val.get("voices").and_then(|v| v.as_array()) {
        arr.clone()
    } else {
        Vec::new()
    };
    let mapped = list
        .into_iter()
        .filter_map(|v| {
            let id = v.get("id")?.clone();
            let name = v.get("name")?.clone();
            Some(json!({ "id": id, "name": name }))
        })
        .collect();
    (true, mapped)
}

async fn console_status(State(state): State<Arc<AppState>>) -> Response {
    let cfg = state.config_snapshot();
    let (vox_ok, vox_voices) = probe_voxcpm_voices(&state.http_client, &state.settings.voxcpm_url()).await;
    let avatars = ready_avatars(&state.paths.avatars_dir);

    let mut avatar_moods = IndexMap::new();
    let mut avatar_actions = IndexMap::new();
    let mut avatar_effects = IndexMap::new();
    let mut avatar_personas = IndexMap::new();

    for a in &avatars {
        let moods = state.moods.for_avatar(a);
        let (choices, actions) = avatar_clip_choices_and_actions(&state.paths.avatars_dir, a, &moods);
        if !choices.is_empty() {
            avatar_moods.insert(a.clone(), choices);
        }
        if !actions.is_empty() {
            avatar_actions.insert(a.clone(), actions);
        }
        let effects = effects::built_effects(&state.paths.avatars_dir, &state.paths.motion_dir, a);
        if !effects.is_empty() {
            let listed: Vec<Value> = effects.into_iter().map(|(key, name)| json!({ "key": key, "name": name })).collect();
            avatar_effects.insert(a.clone(), listed);
        }
        if let Some(mut p) = load_persona(&state.paths.avatars_dir, a) {
            let host = host_voices::load(&state.paths.host_voices_file, a);
            host_voices::apply(&mut p, &host, vox_ok.then_some(vox_voices.as_slice()));
            avatar_personas.insert(a.clone(), p);
        }
    }

    let action_listing = state.moods.action_listing();
    let mood_labels = state.moods.mood_labels();
    let default_engine = "voxcpm2";
    let chat_cfg = state.settings.role("chat", None);
    let llm_routes = state.llm().routes();
    // Pi taking over counts: only Pi set up is ready too
    let chat_ready = llm_routes["host_chat"]["ready"] == true;
    let host_mode = state.settings.host_mode(None);
    let pi_cfg = state.settings.pi(None);

    json_ok(json!({
        "avatar_moods": avatar_moods,
        "avatar_actions": avatar_actions,
        "avatar_effects": avatar_effects,
        "action_labels": action_listing["labels"],
        "custom_actions": action_listing["custom"],
        "avatar_personas": avatar_personas,
        "mood_labels": mood_labels,
        "default_engine": default_engine,
        // the plain-HTTP port: an OBS browser source cannot load the self-signed HTTPS one
        "http_port": state.config_snapshot().listenport,
        "engines": {
            "voxcpm2": {
                "ok": vox_ok,
                "streaming": true,
                "defaults": { "description": VOXCPM_DEFAULT_DESC },
                "voices": vox_voices,
            }
        },
        "avatars": avatars,
        "default_avatar": cfg.avatar_id,
        "host_mode": host_mode.as_str(),
        "pi": pi_cfg,
        "pi_auth": state.pi_auth.status_json(),
        "llm": {
            "provider": chat_cfg.provider,
            "model": chat_cfg.model,
            "thinking": chat_cfg.thinking,
            "ready": chat_ready,
            "system_prompt": env::var("LLM_SYSTEM_PROMPT").unwrap_or_default(),
        },
        "ai_roles": state.settings.live_roles(),
        "llm_routes": llm_routes,
    }))
}

async fn add_voice(State(state): State<Arc<AppState>>, mut multipart: Multipart) -> Response {
    let mut audio_bytes: Option<Vec<u8>> = None;
    let mut filename = String::new();
    let mut content_type = String::new();
    let mut name_opt: Option<String> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name() {
            Some("audio") => {
                let raw_name = field.file_name().unwrap_or("").to_string();
                filename = percent_decode_str(&raw_name)
                    .decode_utf8_lossy()
                    .into_owned();
                content_type = field.content_type().unwrap_or("").to_string();
                match field.bytes().await {
                    Ok(b) => audio_bytes = Some(b.to_vec()),
                    Err(e) => return json_error(format!("failed to read audio: {e}")),
                }
            }
            Some("name") => {
                if let Ok(t) = field.text().await {
                    let trimmed = t.trim().to_string();
                    if !trimmed.is_empty() {
                        name_opt = Some(trimmed);
                    }
                }
            }
            _ => {}
        }
    }

    let Some(bytes) = audio_bytes else {
        return json_error("no reference audio");
    };
    let stem = std::path::Path::new(&filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let name = name_opt
        .or_else(|| if stem.is_empty() { None } else { Some(stem) })
        .unwrap_or_else(|| "voice".to_string());

    match voxcpm::add_voice(&state.settings.voxcpm_url(), bytes, filename, content_type, name).await {
        Ok(saved) => json_ok(saved),
        Err(e) => json_error(e),
    }
}

async fn design_voice(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let seed = match body.get("seed") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    let Some(seed) = seed else {
        return json_error("固定音色需要一个 seed：先说一句话，或填一个 seed");
    };
    let description = body
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let name = body.get("name").and_then(|v| v.as_str());

    match voxcpm::lock_designed_voice(&state.settings.voxcpm_url(), seed, description, text, name).await {
        Ok(saved) => json_ok(saved),
        Err(e) => json_error(e),
    }
}

async fn list_actions(State(state): State<Arc<AppState>>) -> Response {
    json_ok(state.moods.action_listing())
}

#[derive(Deserialize)]
struct PhrasesQuery {
    #[serde(default)]
    avatar: String,
    #[serde(default)]
    engine: String,
    #[serde(default)]
    voice_id: String,
}

async fn get_phrases(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PhrasesQuery>,
) -> Response {
    match state.phrases.view(&q.avatar, &q.engine, &q.voice_id) {
        Ok(v) => json_ok(v),
        Err(e) => json_error(e),
    }
}

async fn add_phrases(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let avatar = body.get("avatar").and_then(|v| v.as_str()).unwrap_or("");
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    match state.phrases.add(avatar, text) {
        Ok(added) => json_ok(json!({ "added": added })),
        Err(e) => json_error(e),
    }
}

async fn delete_phrase(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let avatar = body.get("avatar").and_then(|v| v.as_str()).unwrap_or("");
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    match state.phrases.remove(avatar, text) {
        Ok(()) => json_ok_empty(),
        Err(e) => json_error(e),
    }
}

async fn generate_phrases(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let avatar = body.get("avatar").and_then(|v| v.as_str()).unwrap_or("");
    let engine = body.get("engine").and_then(|v| v.as_str()).unwrap_or("");
    let voice_id = body.get("voice_id").and_then(|v| v.as_str()).unwrap_or("");
    match voxcpm::start_fill_phrases(state, avatar, engine, voice_id) {
        Ok(started) => json_ok(json!({ "started": started })),
        Err(e) => json_error(e),
    }
}

async fn post_fillers(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let avatar = body.get("avatar").and_then(|v| v.as_str()).unwrap_or("");
    match state.phrases.set_fillers(avatar, body.get("fillers")) {
        Ok(fillers) => json_ok(json!({ "fillers": fillers })),
        Err(e) => json_error(e),
    }
}

#[derive(Deserialize)]
struct SessionQuery {
    #[serde(default)]
    sessionid: String,
}

async fn chat_log(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SessionQuery>,
) -> Response {
    let Some(session) = state.sessions.get_session(&q.sessionid) else {
        return json_error("session not found");
    };
    json_ok(json!({ "entries": session.chat_log.entries() }))
}

async fn chat_photo(
    State(state): State<Arc<AppState>>,
    Path((avatar, name)): Path<(String, String)>,
) -> Response {
    static PHOTO_RE: OnceLock<Regex> = OnceLock::new();
    let photo_re = PHOTO_RE.get_or_init(|| Regex::new(r"^photo-[\d-]+\.(png|jpe?g|webp)$").unwrap());
    if !valid_id(&avatar) || !photo_re.is_match(&name) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = state
        .paths
        .motion_dir
        .join(&avatar)
        .join("photos")
        .join(&name);
    if !path.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_file(&path, Vec::new()).await
}

async fn read_video(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    static ID_RE: OnceLock<Regex> = OnceLock::new();
    let id_re = ID_RE.get_or_init(|| Regex::new(r"^[0-9a-f]{24}$").unwrap());
    if !id_re.is_match(&id) {
        return (
            StatusCode::NOT_FOUND,
            "这段朗读视频不存在或已过期（保留 7 天）",
        )
            .into_response();
    }
    let path = state.paths.read_videos_dir.join(format!("{id}.mp4"));
    let Ok(meta) = std::fs::metadata(&path) else {
        return (
            StatusCode::NOT_FOUND,
            "这段朗读视频不存在或已过期（保留 7 天）",
        )
            .into_response();
    };
    if !meta.is_file() {
        return (
            StatusCode::NOT_FOUND,
            "这段朗读视频不存在或已过期（保留 7 天）",
        )
            .into_response();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mtime = meta.modified().unwrap_or(SystemTime::now());
    let mtime_secs = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(now);
    if now - mtime_secs > READ_VIDEO_KEEP_SECS {
        return (
            StatusCode::NOT_FOUND,
            "这段朗读视频不存在或已过期（保留 7 天）",
        )
            .into_response();
    }
    let dt: DateTime<Local> = mtime.into();
    let stamp = dt.format("%Y%m%d-%H%M%S").to_string();
    let cn_name = format!("朗读-{stamp}.mp4");
    let encoded = utf8_percent_encode(&cn_name, NON_ALPHANUMERIC).to_string();
    let disp = format!("attachment; filename=read-{stamp}.mp4; filename*=UTF-8''{encoded}");
    let extra = HeaderValue::from_str(&disp)
        .map(|v| vec![(header::CONTENT_DISPOSITION, v)])
        .unwrap_or_default();
    serve_file(&path, extra).await
}

async fn console_roles(State(state): State<Arc<AppState>>) -> Response {
    let roles: Vec<Value> = list_roles(&state.paths.avatars_dir)
        .into_iter()
        .map(|r| r.console_summary())
        .collect();
    json_ok(json!({ "roles": roles }))
}

async fn set_role(State(state): State<Arc<AppState>>, Json(params): Json<Value>) -> Response {
    let sid = params.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    let role_opt = params
        .get("role")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let Some(role_id) = role_opt else {
        *session.role.lock().unwrap() = None;
        return json_ok(json!({ "role": Value::Null }));
    };
    let Some(role) = load_role(&state.paths.avatars_dir, role_id) else {
        return json_error(format!("没有这个角色：{role_id}"));
    };
    let summary = role.console_summary();
    *session.role.lock().unwrap() = Some(role);
    json_ok(json!({ "role": summary }))
}

type Peer = Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>;

/// Opened straight from this machine, the LAN or the operator's tailnet (a phone on a VPN back in
/// counts), not through the public entrance, a proxy or another site: only such a console may see or
/// change a link's owner passphrase. The rest of the console already trusts the LAN.
fn lan_console(peer: Peer, headers: &axum::http::HeaderMap) -> bool {
    use super::local_guard::{tailscale_v4, tailscale_v6};
    let near = |ip: std::net::Ipv4Addr| ip.is_loopback() || ip.is_private() || tailscale_v4(ip);
    peer.is_some_and(|axum::Extension(axum::extract::ConnectInfo(addr))| match addr.ip() {
        std::net::IpAddr::V4(ip) => near(ip),
        std::net::IpAddr::V6(ip) => {
            ip.is_loopback() || tailscale_v6(ip) || ip.to_ipv4_mapped().is_some_and(near)
        }
    }) && super::local_guard::local_direct(headers)
        && super::local_guard::not_cross_site(headers)
}

async fn console_live_hosts(
    State(state): State<Arc<AppState>>,
    peer: Peer,
    headers: axum::http::HeaderMap,
) -> Response {
    let lan = lan_console(peer, &headers);
    let cfg = state.config_snapshot();
    let mut response = json_ok(json!({
        "hosts": state.live_hosts.load_hosts().iter().map(|host| host.console_view(lan)).collect::<Vec<_>>(),
        "can_manage_owner": lan,
        "https_port": cfg.https_port,
    }));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn console_publish_host(
    State(state): State<Arc<AppState>>,
    peer: Peer,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    match state.live_hosts.publish_from_console(&body, lan_console(peer, &headers)) {
        Ok(host) => json_ok(json!({ "host": host })),
        Err(e) => json_error(e),
    }
}

async fn console_delete_host(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
    match state.live_hosts.withdraw(id) {
        Ok(()) => json_ok_empty(),
        Err(e) => json_error(e),
    }
}

fn ensure_session_action_queue(state: &AppState, session: &crate::session::AvatarSession) -> bool {
    let mut guard = session.action_queue.lock().unwrap();
    if guard.is_some() {
        return true;
    }
    let moods = state.moods.for_avatar(&session.opt.avatar_id);
    let (_choices, actions) =
        avatar_clip_choices_and_actions(&state.paths.avatars_dir, &session.opt.avatar_id, &moods);
    if actions.is_empty() {
        return false;
    }
    *guard = Some(crate::services::media::ActionQueue::new(actions));
    true
}

/// The cue sheet of a script for the 口播视频 page, nothing spoken: {sessionid, text, plain?} → the
/// script with the read role's tags (as it is with `plain`, or when that fails, `problem` saying
/// why), its sentences as cues, and the mood and action tags this host can play.
async fn direct_script(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let sid = body.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("请先连接主播");
    };
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
    if text.is_empty() {
        return json_error("请先写台词");
    }
    ensure_session_action_queue(&state, &session);
    let (moods, tags) = crate::services::chat::script_tags(&state, &session);
    let plain = body.get("plain").and_then(|v| v.as_bool()).unwrap_or(false);
    let (script, problem) = if plain {
        (text.to_owned(), None)
    } else {
        match read_script::direct(&state.llm(), text, &moods, &tags).await {
            Ok(directed) => (directed, None),
            Err(why) => (text.to_owned(), Some(why)),
        }
    };
    json_ok(json!({
        "cues": read_script::cues(&script, &moods, &tags),
        "script": script,
        "problem": problem,
        "moods": moods.labels(),
        "actions": tags.labels(),
    }))
}

async fn play_action(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let sid = body.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found, or its avatar has no motion clips");
    };
    if !ensure_session_action_queue(&state, &session) {
        return json_error("session not found, or its avatar has no motion clips");
    }
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let result = {
        let mut guard = session.action_queue.lock().unwrap();
        let status = guard.as_mut().unwrap().request(action, MANUAL);
        if status == "played" {
            session.media.set_action(action);
        }
        status
    };
    if result == "unknown" {
        let listing = state.moods.action_listing();
        let label = listing["labels"]
            .get(action)
            .and_then(|v| v.as_str())
            .unwrap_or(action);
        return json_error(format!(
            "这次连接里还没有「{label}」的动画：动画刚生成的话，重新点「连接」"
        ));
    }
    json_ok(json!({ "result": result }))
}

/// Plays effect {sessionid, effect (key or name)} once no speech has the picture, whatever the
/// host's limits; one at a time.
async fn play_effect(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let sid = body["sessionid"].as_str().unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    match effects::ask(&state, &session, body["effect"].as_str().unwrap_or(""), true) {
        Ok(key) => json_ok(json!({ "result": "queued", "effect": key })),
        Err(e) => json_error(e),
    }
}

async fn random_action(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let sid = body.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found, or its avatar has no motion clips");
    };
    if !ensure_session_action_queue(&state, &session) {
        return json_error("session not found, or its avatar has no motion clips");
    }
    let every = match body.get("every") {
        None => Some(0.0),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(every) = every else {
        return json_error(format!(
            "every must be a number of seconds, got {:?}",
            body.get("every")
        ));
    };
    let actual = {
        let mut guard = session.action_queue.lock().unwrap();
        let q = guard.as_mut().unwrap();
        q.set_random(every);
        q.every
    };
    json_ok(json!({ "every": actual }))
}

async fn idle_chat(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let sid = body.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    let every = match body.get("every") {
        None => Some(0.0),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(every) = every else {
        return json_error(format!(
            "every must be a number of seconds, got {:?}",
            body.get("every")
        ));
    };
    let clamped = every.max(0.0);
    *session.idle_chat_every.lock().unwrap() = clamped;
    session.touch_idle(&body);
    ensure_idle_chat_started(state, session);
    json_ok(json!({ "every": clamped }))
}
