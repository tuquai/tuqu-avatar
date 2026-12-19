use axum::{
    Json, Router,
    body::Bytes,
    extract::{Multipart, Path, Query, State, multipart::MultipartRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::data::attachments::{AttachmentStore, MAX_BYTES};
use crate::data::avatars::load_role;
use crate::data::live_hosts::LiveHost;
use crate::response::{json_error, json_ok, json_ok_empty, serve_file};
use crate::services::chat::{TurnOptions, run_llm_turn};
use crate::services::media::SceneCache;
use crate::services::stt;
use crate::services::tuqu::{WORK_NO_WORDS, WorkMaterial};
use crate::session::AvatarSession;
use crate::state::AppState;

const COVER_MAX_AGE: u64 = 3600;
const MAX_TEXT: usize = 200;
const MAX_VOICE: usize = 2 * 1024 * 1024;
const MAX_FRAME: usize = 200 * 1024;
const MAX_ATTACHMENTS: usize = 4;
const MIN_OBSERVATION_INTERVAL: f64 = 0.5;
const OBSERVATION_PROMPT: &str = "（你通过观众的摄像头看到此刻的画面。主动自然地用一两句短话点评或打招呼，不超过三十字。）";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/live/hosts", get(viewer_hosts))
        .route("/api/live/ice", get(ice_servers))
        .route("/api/live/cover/{avatar}", get(cover))
        .route("/api/live/attach", post(attach))
        .route("/api/live/attachment/{id}", get(attachment))
        .route("/api/live/end", post(end_session))
        .route("/api/live/chat", post(live_chat))
        .route("/api/live/voice", post(live_voice))
        .route("/api/live/owner/exit", post(exit_owner))
        .route("/api/live/scene", post(live_scene))
        .route(
            "/api/live/observe",
            post(live_observe_post).delete(live_observe_delete),
        )
}

async fn viewer_hosts(State(state): State<Arc<AppState>>) -> Response {
    let https_port = state.config_snapshot().https_port;
    json_ok(json!({
        "hosts": state.live_hosts.viewer_hosts(),
        "https_port": https_port,
    }))
}

async fn cover(State(state): State<Arc<AppState>>, Path(avatar): Path<String>) -> Response {
    let hosts = state.live_hosts.viewer_hosts();
    let is_published = hosts
        .iter()
        .any(|h| h.get("avatar").and_then(|v| v.as_str()) == Some(avatar.as_str()));
    if !is_published {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(first) = first_frame(&state.paths.avatars_dir.join(&avatar).join("full_imgs")) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cc = HeaderValue::from_str(&format!("public, max-age={COVER_MAX_AGE}")).unwrap();
    serve_file(&first, vec![(header::CACHE_CONTROL, cc)]).await
}

/// The first frame of an avatar: its cover. Imported packages decode to JPEG, older avatars to PNG.
fn first_frame(full_imgs: &std::path::Path) -> Option<PathBuf> {
    let mut frames: Vec<PathBuf> = fs::read_dir(full_imgs)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|s| s.to_str()), Some("png" | "jpg" | "jpeg")))
        .collect();
    frames.sort();
    frames.into_iter().next()
}

#[derive(Deserialize)]
struct AttachQuery {
    #[serde(default)]
    sessionid: String,
    #[serde(default)]
    host: String,
}

fn verify_viewer_turn(
    state: &AppState,
    sessionid: &str,
    host_id: &str,
) -> Result<(Arc<AvatarSession>, LiveHost), String> {
    let session = state
        .sessions
        .get_session(sessionid)
        .ok_or_else(|| "session not found".to_string())?;
    let host = state
        .live_hosts
        .find_by_id(host_id)
        .ok_or_else(|| "host not available".to_string())?;
    if host.avatar != session.opt.avatar_id {
        return Err("host not available".to_string());
    }
    if let Some(ref r) = host.role {
        let needs_load = session
            .role
            .lock()
            .unwrap()
            .as_ref()
            .map(|cur| &cur.id != r)
            .unwrap_or(true);
        if needs_load {
            let loaded = load_role(&state.paths.avatars_dir, r)
                .ok_or_else(|| "host not available".to_string())?;
            *session.role.lock().unwrap() = Some(loaded);
        }
    }
    *session.host_id.lock().unwrap() = Some(host.id.clone());
    Ok((session, host))
}

fn check_reply_id(raw: Option<&str>) -> Result<Option<String>, String> {
    match raw {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(None),
        Some(s) if s.chars().count() <= 64 => Ok(Some(s.to_string())),
        Some(_) => Err("invalid reply_id".to_string()),
    }
}

fn check_jpeg(data: &[u8]) -> Result<Vec<u8>, String> {
    if !data.starts_with(&[0xFF, 0xD8, 0xFF]) || data.len() > MAX_FRAME {
        return Err("camera frame must be a JPEG of at most 200 KB".to_string());
    }
    Ok(data.to_vec())
}

fn load_attachments(state: &AppState, ids: &[String]) -> Result<(Vec<Value>, Vec<WorkMaterial>), String> {
    if ids.len() > MAX_ATTACHMENTS {
        return Err(format!("at most {MAX_ATTACHMENTS} attachments"));
    }
    let mut public_list = Vec::new();
    let mut materials = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let stored = state.attachments.get(id)?;
        let text = if stored.kind == "file" {
            let tp = stored.path.parent().map(|p| p.join("text.txt"));
            tp.and_then(|p| fs::read_to_string(p).ok())
        } else {
            None
        };
        public_list.push(json!({
            "id": id,
            "kind": stored.kind,
            "name": stored.name,
            "url": format!("/api/live/attachment/{id}"),
        }));
        materials.push(WorkMaterial {
            id: id.clone(),
            kind: stored.kind,
            name: stored.name,
            text,
            path: stored.path,
        });
    }
    Ok((public_list, materials))
}

const LINK_TOKEN: &str = "x-link-owner";

/// The owner agent of this page's unlock (session::LinkGrant), None without a token. A token that is
/// not this session's, or is from before the link's passphrase changed, is refused (-403).
fn authorized_agent(
    session: &AvatarSession,
    host: &LiveHost,
    headers: &HeaderMap,
) -> Result<Option<String>, Response> {
    let Some(token) = headers.get(LINK_TOKEN) else {
        return Ok(None);
    };
    let grant = session.link_grant.lock().unwrap();
    if let Some(g) = grant.as_ref()
        && g.host == host.id
        && host.revision() == Some(&g.revision)
        && token.as_bytes() == g.token.as_bytes()
        && super::local_guard::not_cross_site(headers)
    {
        return Ok(Some(g.agent.clone()));
    }
    Err(crate::response::json_error_code("主人模式已失效，请重新说出暗号", -403))
}

async fn exit_owner(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let sid = body["sessionid"].as_str().unwrap_or_default();
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    let old = {
        let mut grant = session.link_grant.lock().unwrap();
        let held = grant.as_ref().is_some_and(|g| {
            body["host"] == g.host
                && headers.get(LINK_TOKEN).is_some_and(|t| t.as_bytes() == g.token.as_bytes())
        });
        if held { grant.take() } else { None }
    };
    if let Some(grant) = old {
        session.flush_talk();
        state.pi_harness.end_link_owner(grant.agent);
    }
    json_ok_empty()
}

/// The passphrase was heard: this session gets a new token and its own owner agent, replacing any
/// earlier unlock, and whatever the host was saying stops. The owner agent keeps the personality of
/// the host (or role) this session talks with.
fn unlock(state: &AppState, session: &AvatarSession, host: &LiveHost, revision: &str) -> Response {
    let grant = crate::session::LinkGrant {
        host: host.id.clone(),
        revision: revision.to_owned(),
        token: uuid::Uuid::new_v4().simple().to_string(),
        agent: format!("link-owner-{}", uuid::Uuid::new_v4().simple()),
    };
    state.pi_harness.start_link_owner(&grant.agent, crate::services::chat::host_pi_agent_name(session));
    let mut response = json_ok(json!({ "text": "", "owner_mode": true, "owner_token": grant.token }));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(old) = session.link_grant.lock().unwrap().replace(grant) {
        state.pi_harness.end_link_owner(old.agent);
    }
    session.cancel_active_observation(true);
    session.flush_talk();
    response
}

fn spawn_viewer_say(
    state: Arc<AppState>,
    session: Arc<AvatarSession>,
    host: LiveHost,
    text: String,
    jpeg: Option<Vec<u8>>,
    reply_id: Option<String>,
    scene: Option<String>,
    public_att: Vec<Value>,
    materials: Vec<WorkMaterial>,
    link_owner: Option<String>,
) {
    session.cancel_active_observation(true);
    session.flush_talk();
    let att_opt = if public_att.is_empty() {
        None
    } else {
        Some(public_att)
    };
    if link_owner.is_none() {
        session.chat_log.viewer(&text, "chat", att_opt);
    }

    let effective_text = if text.is_empty() {
        WORK_NO_WORDS.to_string()
    } else {
        text
    };
    let opts = TurnOptions {
        host_name: Some(host.name),
        host_intro: Some(host.intro),
        system_prompt: Some(host.system_prompt),
        tts: Some(Value::Object(host.tts)),
        reply_id,
        spontaneous: false,
        allow_photos: true,
        camera_jpeg: jpeg,
        camera_scene: scene,
        attachments: materials,
        link_owner,
        ..Default::default()
    };

    session.live_viewer_active.store(true, Ordering::SeqCst);
    tokio::spawn(async move {
        let _ = run_llm_turn(state, session.clone(), effective_text, opts).await;
        session.live_viewer_active.store(false, Ordering::SeqCst);
    });
}

async fn attach(
    State(state): State<Arc<AppState>>,
    Query(q): Query<AttachQuery>,
    multipart: Result<Multipart, MultipartRejection>,
) -> Response {
    if let Err(e) = verify_viewer_turn(&state, &q.sessionid, &q.host) {
        return json_error(e);
    }
    let mut multipart = match multipart {
        Ok(multipart) => multipart,
        Err(error) => return json_error(error.body_text()),
    };

    let field = match multipart.next_field().await {
        Ok(Some(f)) => f,
        Ok(None) => return json_error("missing file"),
        Err(e) => return json_error(format!("invalid multipart: {e}")),
    };
    if field.name() != Some("file") {
        return json_error("missing file");
    }
    let raw_filename = field.file_name().unwrap_or("").to_string();
    let filename = percent_decode_str(&raw_filename)
        .decode_utf8_lossy()
        .into_owned();

    let bytes = match field.bytes().await {
        Ok(b) => b,
        Err(e) => return json_error(format!("failed to read file: {e}")),
    };
    if bytes.len() > MAX_BYTES {
        return json_error(format!("文件太大了：最多 {} MB", MAX_BYTES / 1024 / 1024));
    }

    let store_res = tokio::task::spawn_blocking({
        let state = state.clone();
        move || state.attachments.save(&bytes, &filename)
    })
    .await;

    match store_res {
        Ok(Ok(meta)) => json_ok(meta),
        Ok(Err(e)) => json_error(e),
        Err(e) => json_error(format!("attachment worker error: {e}")),
    }
}

async fn attachment(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Ok(stored) = state.attachments.get(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let encoded_name = utf8_percent_encode(&stored.name, NON_ALPHANUMERIC).to_string();
    let disposition = if stored.kind == "image" {
        "inline".to_string()
    } else {
        format!("attachment; filename*=UTF-8''{encoded_name}")
    };
    let mut headers = Vec::new();
    if let Ok(v) = HeaderValue::from_str(AttachmentStore::content_type(&stored.ext)) {
        headers.push((header::CONTENT_TYPE, v));
    }
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        headers.push((header::CONTENT_DISPOSITION, v));
    }
    headers.push((
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    ));
    serve_file(&stored.path, headers).await
}

async fn end_session(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let sid = body.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    close_session(&state, sid).await;
    json_ok_empty()
}

/// Ends a session and its connection, freeing its place.
pub async fn close_session(state: &AppState, sid: &str) {
    if let Some(session) = state.sessions.get_session(sid) {
        session.cancel_active_observation(false);
        if let Some(grant) = session.link_grant.lock().unwrap().take() {
            state.pi_harness.end_link_owner(grant.agent);
        }
    }
    state.scene_cache.drop_session(sid);
    state.sessions.remove_session(sid);
    state.rtc.end_session(sid).await;
}

#[derive(Deserialize)]
struct LiveTurnQuery {
    #[serde(default)]
    sessionid: String,
    #[serde(default)]
    host: String,
    reply_id: Option<String>,
    scene: Option<String>,
    attachments: Option<String>,
    transcribe_only: Option<String>,
}

async fn live_chat(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<LiveTurnQuery>,
    body: Bytes,
) -> Response {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let (sid, host_id, text, jpeg, reply_id_raw, scene_raw, att_ids) =
        if ct.to_ascii_lowercase().starts_with("multipart/form-data") {
            let boundary = ct
                .split("boundary=")
                .nth(1)
                .map(|b| b.trim().trim_matches('"').to_string())
                .unwrap_or_default();
            if boundary.is_empty() {
                return json_error("missing multipart boundary");
            }
            let stream = futures_util::stream::once(async move { Ok::<Bytes, std::io::Error>(body) });
            let mut mp = multer::Multipart::new(stream, boundary);
            let mut text_val = String::new();
            let mut frame_val: Option<Vec<u8>> = None;
            while let Ok(Some(field)) = mp.next_field().await {
                match field.name() {
                    Some("text") => {
                        if let Ok(b) = field.bytes().await {
                            text_val = String::from_utf8_lossy(&b).trim().to_string();
                        }
                    }
                    Some("frame") => {
                        if let Ok(b) = field.bytes().await {
                            frame_val = Some(b.to_vec());
                        }
                    }
                    _ => {}
                }
            }
            let jpeg = match frame_val {
                Some(f) => match check_jpeg(&f) {
                    Ok(j) => Some(j),
                    Err(e) => return json_error(e),
                },
                None => return json_error("missing frame"),
            };
            let att_ids: Vec<String> = q
                .attachments
                .unwrap_or_default()
                .split(',')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            (q.sessionid, q.host, text_val, jpeg, q.reply_id, q.scene, att_ids)
        } else {
            let params: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => return json_error(format!("invalid json: {e}")),
            };
            let sid = params.get("sessionid").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let host_id = params.get("host").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let text = params.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let reply_id = params.get("reply_id").and_then(|v| v.as_str()).map(str::to_string);
            let scene = params.get("scene").and_then(|v| v.as_str()).map(str::to_string);
            let att_ids: Vec<String> = match params.get("attachments") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => return json_error(format!("at most {MAX_ATTACHMENTS} attachments")),
            };
            (sid, host_id, text, None, reply_id, scene, att_ids)
        };

    let (session, host) = match verify_viewer_turn(&state, &sid, &host_id) {
        Ok(pair) => pair,
        Err(e) => return json_error(e),
    };
    let reply_id = match check_reply_id(reply_id_raw.as_deref()) {
        Ok(r) => r,
        Err(e) => return json_error(e),
    };
    let scene = match SceneCache::valid_scene_id(scene_raw.as_deref()) {
        Ok(s) => s,
        Err(e) => return json_error(e),
    };
    let (public_att, materials) = match load_attachments(&state, &att_ids) {
        Ok(p) => p,
        Err(e) => return json_error(e),
    };
    if text.chars().count() > MAX_TEXT || (text.is_empty() && materials.is_empty()) {
        return json_error(format!("message must be 1 to {MAX_TEXT} characters"));
    }

    let agent = match authorized_agent(&session, &host, &headers) {
        Ok(agent) => agent,
        Err(response) => return response,
    };
    let owner = agent.is_some();
    spawn_viewer_say(
        state,
        session,
        host,
        text,
        jpeg,
        reply_id,
        scene,
        public_att,
        materials,
        agent,
    );
    if owner { json_ok(json!({ "owner_mode": true })) } else { json_ok_empty() }
}

async fn live_voice(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<LiveTurnQuery>,
    body: Bytes,
) -> Response {
    let (session, host) = match verify_viewer_turn(&state, &q.sessionid, &q.host) {
        Ok(pair) => pair,
        Err(e) => return json_error(e),
    };
    let reply_id = match check_reply_id(q.reply_id.as_deref()) {
        Ok(r) => r,
        Err(e) => return json_error(e),
    };
    let scene = match SceneCache::valid_scene_id(q.scene.as_deref()) {
        Ok(s) => s,
        Err(e) => return json_error(e),
    };

    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let ct_lower = ct.to_ascii_lowercase();

    let (audio, audio_ct, jpeg) = if ct_lower.starts_with("multipart/form-data") {
        let boundary = ct
            .split("boundary=")
            .nth(1)
            .map(|b| b.trim().trim_matches('"').to_string())
            .unwrap_or_default();
        if boundary.is_empty() {
            return json_error("missing multipart boundary");
        }
        let stream = futures_util::stream::once(async move { Ok::<Bytes, std::io::Error>(body) });
        let mut mp = multer::Multipart::new(stream, boundary);
        let mut audio_bytes = Vec::new();
        let mut audio_mime = String::new();
        let mut frame_val: Option<Vec<u8>> = None;
        while let Ok(Some(field)) = mp.next_field().await {
            match field.name() {
                Some("audio") => {
                    audio_mime = field.content_type().map(|m| m.to_string()).unwrap_or_default();
                    if let Ok(b) = field.bytes().await {
                        audio_bytes = b.to_vec();
                    }
                }
                Some("frame") => {
                    if let Ok(b) = field.bytes().await {
                        frame_val = Some(b.to_vec());
                    }
                }
                _ => {}
            }
        }
        let jpeg = match frame_val {
            Some(f) => match check_jpeg(&f) {
                Ok(j) => Some(j),
                Err(e) => return json_error(e),
            },
            None => return json_error("missing frame"),
        };
        (audio_bytes, audio_mime, jpeg)
    } else {
        (body.to_vec(), ct, None)
    };

    if audio.is_empty() || audio.len() > MAX_VOICE {
        return json_error(format!("recording must be 1 to {MAX_VOICE} bytes"));
    }

    let ctx = stt::speech_context(&session, &host);
    let raw_text = match stt::transcribe(audio, &audio_ct, &ctx).await {
        Ok(t) => t,
        Err(_) => return json_error("voice not available"),
    };
    // Match the entire STT result before truncation, logging, automatic transcription
    // responses or starting any model turn. Never accept a client-supplied transcript.
    let Some(current) = state.live_hosts.find_by_id(&host.id) else {
        return json_error("host not available");
    };
    if !state.sessions.get_session(&q.sessionid).is_some_and(|s| Arc::ptr_eq(&s, &session)) {
        return json_error("session not found");
    }
    if host.recognizes(&raw_text) || current.recognizes(&raw_text) {
        if let Some(revision) = current.revision()
            && host.revision() == Some(revision)
            && super::local_guard::not_cross_site(&headers)
        {
            return unlock(&state, &session, &current, revision);
        }
        return json_error("链接设置已变化，请重试");
    }
    let agent = match authorized_agent(&session, &current, &headers) {
        Ok(agent) => agent,
        Err(response) => return response,
    };
    let owner = agent.is_some();
    let mut text: String = raw_text.trim().chars().take(MAX_TEXT).collect();
    if q.transcribe_only.as_deref() == Some("1") {
        if !text.chars().any(|c| c.is_alphanumeric()) {
            text.clear();
        }
    } else if !text.is_empty() {
        if state.sessions.get_session(&q.sessionid).is_none() {
            return json_error("session not found");
        }
        spawn_viewer_say(
            state,
            session,
            host,
            text.clone(),
            jpeg,
            reply_id,
            scene,
            Vec::new(),
            Vec::new(),
            agent,
        );
    }

    json_ok(json!({ "text": text, "owner_mode": owner }))
}

#[derive(Deserialize)]
struct SceneQuery {
    #[serde(default)]
    sessionid: String,
    #[serde(default)]
    host: String,
    scene: Option<String>,
}

async fn live_scene(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SceneQuery>,
    body: Bytes,
) -> Response {
    if let Err(e) = verify_viewer_turn(&state, &q.sessionid, &q.host) {
        return json_error(e);
    }
    let scene_id = match SceneCache::valid_scene_id(q.scene.as_deref()) {
        Ok(Some(s)) => s,
        Ok(None) => return json_error("missing scene"),
        Err(e) => return json_error(e),
    };
    let jpeg = match check_jpeg(&body) {
        Ok(j) => j,
        Err(e) => return json_error(e),
    };
    state
        .scene_cache
        .put(state.llm(), &q.sessionid, &scene_id, jpeg);
    json_ok_empty()
}

#[derive(Deserialize)]
struct ObserveQuery {
    #[serde(default)]
    sessionid: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    epoch: String,
    scene: Option<String>,
}

fn parse_epoch(raw: &str) -> Result<u64, String> {
    let ep = raw
        .parse::<u64>()
        .map_err(|_| "invalid observation epoch".to_string())?;
    if ep == 0 || ep > ((1u64 << 53) - 1) {
        return Err("invalid observation epoch".to_string());
    }
    Ok(ep)
}

async fn live_observe_post(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ObserveQuery>,
    body: Bytes,
) -> Response {
    let (session, host) = match verify_viewer_turn(&state, &q.sessionid, &q.host) {
        Ok(pair) => pair,
        Err(e) => return json_error(e),
    };
    let epoch = match parse_epoch(&q.epoch) {
        Ok(ep) => ep,
        Err(e) => return json_error(e),
    };
    let scene = match SceneCache::valid_scene_id(q.scene.as_deref()) {
        Ok(s) => s,
        Err(e) => return json_error(e),
    };
    let jpeg = match check_jpeg(&body) {
        Ok(j) => j,
        Err(e) => return json_error(e),
    };

    let now = Instant::now();
    {
        let closed = *session.live_observation_closed.lock().unwrap();
        let cur_ep = *session.live_observation_epoch.lock().unwrap();
        if epoch <= closed || epoch < cur_ep {
            return json_ok(json!({ "accepted": false }));
        }
        let last_at = *session.live_observation_at.lock().unwrap();
        let too_soon = last_at
            .map(|t| now.duration_since(t).as_secs_f64() < MIN_OBSERVATION_INTERVAL)
            .unwrap_or(false);
        if session.live_viewer_active.load(Ordering::SeqCst)
            || session.live_observation_active.load(Ordering::SeqCst)
            || session.is_speaking()
            || too_soon
        {
            return json_ok(json!({ "accepted": false }));
        }
    }

    // Cancel any prior observation and start the new one
    session.cancel_active_observation(false);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    *session.live_observation_cancel.lock().unwrap() = Some(cancel_flag.clone());
    *session.live_observation_epoch.lock().unwrap() = epoch;
    *session.live_observation_at.lock().unwrap() = Some(now);

    let obs_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().to_string())
        .unwrap_or_else(|_| "1".to_string());
    let playback = json!({
        "observation_epoch": epoch,
        "observation_id": obs_id,
    });
    *session.live_observation_playback.lock().unwrap() = Some(playback.clone());

    session.send_msg(
        json!({
            "status": "observation_thinking",
            "observation_epoch": epoch,
            "observation_id": obs_id,
        })
        .to_string(),
    );

    let opts = TurnOptions {
        host_name: Some(host.name),
        host_intro: Some(host.intro),
        system_prompt: Some(host.system_prompt),
        tts: Some(Value::Object(host.tts)),
        spontaneous: true,
        camera_jpeg: Some(jpeg),
        camera_scene: scene,
        observation_epoch: Some(epoch),
        observation_id: Some(obs_id),
        observation_cancel: Some(cancel_flag),
        ..Default::default()
    };

    session.live_observation_active.store(true, Ordering::SeqCst);
    tokio::spawn(async move {
        let _ = run_llm_turn(state, session.clone(), OBSERVATION_PROMPT.to_string(), opts).await;
        session.live_observation_active.store(false, Ordering::SeqCst);
    });

    json_ok(json!({ "accepted": true }))
}

async fn live_observe_delete(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ObserveQuery>,
) -> Response {
    let (session, _host) = match verify_viewer_turn(&state, &q.sessionid, &q.host) {
        Ok(pair) => pair,
        Err(e) => return json_error(e),
    };
    let epoch = match parse_epoch(&q.epoch) {
        Ok(ep) => ep,
        Err(e) => return json_error(e),
    };
    {
        let mut closed = session.live_observation_closed.lock().unwrap();
        if epoch > *closed {
            *closed = epoch;
        }
    }
    let cur_ep = *session.live_observation_epoch.lock().unwrap();
    if cur_ep <= epoch {
        session.cancel_active_observation(false);
    }
    json_ok_empty()
}

/// The STUN/TURN servers the viewer's browser connects through (`new RTCPeerConnection({iceServers})`):
/// outside the LAN, picture and sound only arrive through a TURN relay.
async fn ice_servers(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "code": 0, "data": { "iceServers": state.ice.browser().await } }))
}

#[cfg(test)]
mod cover_tests {
    use super::first_frame;

    #[test]
    fn the_cover_is_the_first_frame_in_png_or_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(first_frame(dir.path()), None);
        for name in ["00000001.jpg", "00000000.jpg", "notes.txt"] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        assert_eq!(first_frame(dir.path()), Some(dir.path().join("00000000.jpg")));
        std::fs::write(dir.path().join("0.png"), b"x").unwrap();
        assert_eq!(first_frame(dir.path()), Some(dir.path().join("0.png")));
        assert_eq!(first_frame(&dir.path().join("missing")), None);
    }
}
