use axum::{
    Json, Router,
    extract::{Multipart, Path, Query, State, multipart::MultipartRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post},
};
use futures_util::stream::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use crate::data::avatars::{avatar_clip_choices_and_actions, ready_avatars};
use crate::data::settings::VideoQuality;
use crate::response::{json_error, json_ok, json_ok_empty, serve_file};
use crate::services::chat::{TurnOptions, run_echo_turn, run_llm_turn};
use crate::services::media::{SessionRecorder, decode_audio_to_16k_f32, new_read_id};
use crate::services::rtc::busy_offer_response;
use crate::session::{SessionOpt, SessionSummary};
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/sse", get(sse_handler))
        .route("/human", post(human))
        .route("/humanaudio", post(humanaudio))
        .route("/interrupt_talk", post(interrupt_talk))
        .route("/set_audiotype", post(set_audiotype))
        .route("/record", post(record))
        .route("/record/{sessionid}", get(download_record))
        .route("/is_speaking", post(is_speaking))
        .route("/offer", post(offer))
        .route("/api/console/obs/offer", post(obs_offer))
        .route("/api/console/obs/pair", get(obs_pair))
}

fn hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Deserialize)]
struct PairQuery {
    #[serde(default)]
    candidate: String,
}

/// The one OBS pairing id of this machine, kept by the server: the stream page puts it in OBS's
/// browser source and the preview page pairs with it, whatever address or browser each is opened
/// in. The first time, it is the id of the OBS source connected now, else the page's own earlier
/// id (`candidate`), so a source already in OBS stays paired.
async fn obs_pair(State(state): State<Arc<AppState>>, headers: HeaderMap, Query(q): Query<PairQuery>) -> Response {
    if !super::local_guard::local_direct(&headers) || !super::local_guard::not_cross_site(&headers) {
        return (StatusCode::FORBIDDEN, "请从本机或局域网打开").into_response();
    }
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _held = LOCK.lock().unwrap();
    let file = state.paths.repo_root.join("data/obs_pair.json");
    let saved = std::fs::read_to_string(&file)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["pair"].as_str().map(str::to_lowercase))
        .filter(|p| hex32(p));
    let pair = match saved {
        Some(pair) => pair,
        None => {
            let connected = state.sessions.list_summaries().into_iter().find_map(|s| s.obs_pair);
            let candidate = q.candidate.to_lowercase();
            let pair = match connected {
                Some(pair) if hex32(&pair) => pair,
                _ if hex32(&candidate) => candidate,
                _ => uuid::Uuid::new_v4().simple().to_string(),
            };
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(e) = std::fs::write(&file, json!({ "pair": pair }).to_string()) {
                return json_error(format!("保存 OBS 配对失败：{e}"));
            }
            pair
        }
    };
    json_ok(json!({ "pair": pair }))
}

#[derive(Deserialize)]
struct SseQuery {
    #[serde(default)]
    sessionid: String,
}

async fn sse_handler(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SseQuery>,
) -> Response {
    let Some(session) = state.sessions.get_session(&q.sessionid) else {
        return json_error("session not found");
    };
    let (sub_id, mut rx) = session.subscribe_sse();
    let session_cleanup = session.clone();

    let stream = async_stream::stream! {
        struct DropGuard {
            session: Arc<crate::session::AvatarSession>,
            sub_id: u64,
        }
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.session.unsubscribe_sse(self.sub_id);
            }
        }
        let _guard = DropGuard { session: session_cleanup, sub_id };
        while let Some(msg) = rx.recv().await {
            yield Ok::<Event, Infallible>(Event::default().data(msg));
        }
    };

    let sse: Sse<std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>> =
        Sse::new(Box::pin(stream));

    let mut res = sse.into_response();
    let headers: &mut HeaderMap = res.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    res
}

async fn human(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(params): Json<Value>,
) -> Response {
    let sid = params.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    let Some(kind) = params.get("type").and_then(|v| v.as_str()) else {
        return json_error("missing type");
    };
    let Some(text) = params.get("text").and_then(|v| v.as_str()) else {
        return json_error("missing text");
    };

    if params.get("interrupt").and_then(|v| v.as_bool()).unwrap_or(false) {
        session.flush_talk();
    }
    let seq = session.next_read_director_seq();
    session.touch_idle(&params);

    match kind {
        "echo" => {
            let read_id = new_read_id();
            let direct = params.get("direct").and_then(|v| v.as_bool()).unwrap_or(false);
            // the preview reads without recording; the 口播视频 page records (the default)
            let record = params.get("record").and_then(|v| v.as_bool()).unwrap_or(true);
            let tts = params.get("tts").cloned();
            let state_bg = state.clone();
            let session_bg = session.clone();
            let text_owned = text.to_string();
            let rid = read_id.clone();
            tokio::spawn(async move {
                run_echo_turn(state_bg, session_bg, text_owned, rid, direct, seq, tts, record).await;
            });
            json_ok(json!({ "read_id": read_id }))
        }
        "chat" => {
            session.chat_log.viewer(text, "chat", None);
            let opts = TurnOptions {
                system_prompt: params
                    .get("llm")
                    .and_then(|l| l.get("system_prompt"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                tts: params.get("tts").cloned(),
                // the host may take photos and draw, as on the live page (Python: on unless a request says photos: false)
                allow_photos: params.get("photos").and_then(|v| v.as_bool()).unwrap_or(true),
                owner_model: if session.host_id.lock().unwrap().is_none() {
                    state.pi_harness.authorized_model(&headers).map(str::to_owned)
                } else {
                    None
                },
                ..Default::default()
            };
            let state_bg = state.clone();
            let session_bg = session.clone();
            let text_owned = text.to_string();
            tokio::spawn(async move {
                let _ = run_llm_turn(state_bg, session_bg, text_owned, opts).await;
            });
            json_ok_empty()
        }
        other => json_error(format!("unknown type: {other}")),
    }
}

async fn humanaudio(
    State(state): State<Arc<AppState>>,
    multipart: Result<Multipart, MultipartRejection>,
) -> Response {
    let Ok(mut multipart) = multipart else {
        return json_error("'file'");
    };
    let mut sessionid = String::new();
    let mut file_bytes: Option<Vec<u8>> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name() {
            Some("sessionid") => {
                if let Ok(t) = field.text().await {
                    sessionid = t;
                }
            }
            Some("file") => {
                if let Ok(b) = field.bytes().await {
                    file_bytes = Some(b.to_vec());
                }
            }
            _ => {}
        }
    }

    let Some(bytes) = file_bytes else {
        return json_error("'file'");
    };
    let Some(session) = state.sessions.get_session(&sessionid) else {
        return json_error("session not found");
    };

    let pcm = match tokio::task::spawn_blocking(move || decode_audio_to_16k_f32(&bytes)).await {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return json_error(e),
        Err(e) => return json_error(format!("audio decode failed: {e}")),
    };

    if pcm.is_empty() {
        return json_error("音频文件没有可播放的声音");
    }
    let talk_gen = session.talk_generation();
    tokio::spawn(async move {
        session.media.play(&session, pcm, talk_gen, None, None, None).await;
    });

    json_ok_empty()
}

async fn interrupt_talk(State(state): State<Arc<AppState>>, Json(params): Json<Value>) -> Response {
    let sid = params.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    session.flush_talk();
    json_ok_empty()
}

async fn set_audiotype(State(state): State<Arc<AppState>>, Json(params): Json<Value>) -> Response {
    let sid = params.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    let Some(audiotype) = params.get("audiotype") else {
        return json_error("missing audiotype");
    };
    session.set_custom_state(audiotype.clone());
    json_ok_empty()
}

async fn record(State(state): State<Arc<AppState>>, Json(params): Json<Value>) -> Response {
    let sid = params.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    let kind = params.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "start_record" => {
            let mut active = session.recorder.lock().unwrap();
            if active.is_some() {
                return json_ok_empty();
            }
            match SessionRecorder::start(&state.paths.record_dir, sid, session.media.size(), session.opt.frame) {
                Ok(mut rec) => {
                    rec.pad(&session.media.latest(), 1);
                    *active = Some(rec);
                    *session.recording.lock().unwrap() = true;
                    crate::services::playback::SessionMedia::start_idle(&session);
                    json_ok_empty()
                }
                Err(e) => json_error(e),
            }
        }
        "end_record" => {
            *session.recording.lock().unwrap() = false;
            let rec = session.recorder.lock().unwrap().take();
            if let Some(r) = rec {
                match tokio::task::spawn_blocking(move || r.stop(false)).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => return json_error(e),
                    Err(e) => return json_error(format!("录制任务失败：{e}")),
                }
            }
            json_ok_empty()
        }
        _ => json_error(format!("unknown record type: {kind}")),
    }
}

async fn download_record(
    State(state): State<Arc<AppState>>,
    Path(sessionid): Path<String>,
) -> Response {
    if sessionid.is_empty() || sessionid.contains('/') || sessionid.contains("..") {
        return (StatusCode::BAD_REQUEST, "sessionid is required").into_response();
    }
    let path = state.paths.record_dir.join(format!("{sessionid}.mp4"));
    if !path.is_file() {
        return (StatusCode::NOT_FOUND, "Record not found").into_response();
    }
    serve_file(&path, Vec::new()).await
}

async fn is_speaking(State(state): State<Arc<AppState>>, Json(params): Json<Value>) -> Response {
    let sid = params.get("sessionid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session) = state.sessions.get_session(sid) else {
        return json_error("session not found");
    };
    json_ok(session.is_speaking())
}

fn resolve_avatar_for_offer(state: &AppState, requested: Option<&str>) -> Result<String, String> {
    let cfg = state.config_snapshot();
    let ready = ready_avatars(&state.paths.avatars_dir);
    if let Some(av) = requested.filter(|s| !s.trim().is_empty()) {
        if ready.iter().any(|r| r == av) {
            return Ok(av.to_string());
        }
        return Err(format!(
            "./data/avatars/{av}/ditto_source.pkl missing: run tools/ditto_register.py {av} first"
        ));
    }
    if let Some(def) = cfg.avatar_id {
        if ready.iter().any(|r| r == &def) {
            return Ok(def);
        }
    }
    ready
        .into_iter()
        .next()
        .ok_or_else(|| {
            "还没有可用的形象：请前往 https://tuqu.ai/avatar/studio 制作主播，或在 /import.html 导入素材包"
                .to_string()
        })
}

async fn offer(State(state): State<Arc<AppState>>, Json(params): Json<Value>) -> Response {
    answer_offer(state, params, None).await
}

fn obs_pairing(params: &Value) -> Option<String> {
    if params["take_over"].as_bool() == Some(true) {
        return None;
    }
    let pair = params["obs_pair"].as_str()?;
    (pair.len() == 32 && pair.bytes().all(|b| b.is_ascii_hexdigit())).then(|| pair.to_owned())
}

// Only the local console route may mark a source. Public viewer offers cannot claim a pairing.
async fn obs_offer(State(state): State<Arc<AppState>>, Json(params): Json<Value>) -> Response {
    let Some(pair) = obs_pairing(&params) else {
        return json_error("请在直播控制台重新一键配置 OBS");
    };
    answer_offer(state, params, Some(pair)).await
}

/// The `rev` 一键配置 puts in the source URL (when it configured OBS, in ms); 0 when absent.
fn obs_rev(params: &Value) -> u64 {
    match &params["obs_rev"] {
        Value::String(s) => s.trim().parse().unwrap_or(0),
        v => v.as_u64().unwrap_or(0),
    }
}

/// Whether an OBS source may end the session holding the place. OBS keeps every browser source
/// running (other scenes, and again after a restart), so an old one must not keep the source
/// configured last on 「重连」: a later configuration wins, and a source reconnecting (same
/// pairing, same configuration) replaces its own session left behind. Never a viewer's or the
/// console's place.
fn obs_may_replace(pair: &str, rev: u64, holder: &SessionSummary) -> bool {
    let Some(held) = holder.obs_pair.as_deref() else {
        return false;
    };
    rev > holder.obs_rev || (rev == holder.obs_rev && pair == held)
}

/// Ends the sessions whose connection has dropped; whether there were any.
async fn end_gone_sessions(state: &AppState) -> bool {
    let gone: Vec<String> = state
        .sessions
        .list_summaries()
        .into_iter()
        .map(|s| s.sessionid)
        .filter(|sid| state.rtc.peer_gone(sid))
        .collect();
    for sid in &gone {
        tracing::warn!(sessionid = %sid, "its viewer has gone (connection dropped): ending the session that held the place");
        crate::routes::live::close_session(state, sid).await;
    }
    !gone.is_empty()
}

fn superseded_offer_response() -> Value {
    json!({
        "code": -1,
        "busy": true,
        "superseded": true,
        "msg": "OBS 里另一个主播浏览器源正在用主播：只保留最后一键配置的那个，其余的可以在 OBS 里删掉"
    })
}

// Reserve headroom for camera use without renegotiating mid-conversation.
fn offer_quality(configured: VideoQuality, params: &Value) -> VideoQuality {
    if configured == VideoQuality::High && params["mobile_viewer"].as_bool() == Some(true) {
        VideoQuality::Medium
    } else {
        configured
    }
}

async fn answer_offer(state: Arc<AppState>, params: Value, obs_pair: Option<String>) -> Response {
    let Some(sdp) = params.get("sdp").and_then(|v| v.as_str()) else {
        return json_error("missing sdp");
    };
    let requested_avatar = params.get("avatar").and_then(|v| v.as_str());
    let avatar_id = match resolve_avatar_for_offer(&state, requested_avatar) {
        Ok(a) => a,
        Err(e) => return json_error(e),
    };

    let cfg = state.config_snapshot();
    let mut opt = SessionOpt::from_config(&cfg, "", Some(avatar_id.clone()))
        .with_quality(offer_quality(state.settings.load().video_quality, &params));
    opt.obs_rev = if obs_pair.is_some() { obs_rev(&params) } else { 0 };
    opt.obs_pair = obs_pair;
    opt.frame = match crate::services::media::OutputFrame::parse(
        params["aspect"].as_str().unwrap_or("original"),
        params["fit"].as_str().unwrap_or("contain"),
    ) {
        Ok(frame) => frame,
        Err(err) => return json_error(err),
    };
    // The console takes the place over: a tab left connected (or a viewer) must not lock the
    // operator out. Viewer pages wait their turn.
    let take_over = params.get("take_over").and_then(|v| v.as_bool()).unwrap_or(false);
    let created = match state.sessions.create_session(opt.clone()) {
        // the place is held by a viewer that is gone (an OBS source deleted, a tab killed): free it
        Err(_) if end_gone_sessions(&state).await => state.sessions.create_session(opt.clone()),
        created => created,
    };
    let created = match created {
        Err(_) if take_over => {
            let sessions = state.sessions.list_summaries();
            if sessions.iter().any(|s| s.obs_pair.is_some()) {
                return json_error("OBS 正在用这位主播直播：直播中的互动请在直播控制台操作；要在这里调试，先在 OBS 里关掉主播浏览器源");
            }
            for summary in sessions {
                tracing::warn!(sessionid = %summary.sessionid, "console connected: ending the session that held the place");
                crate::routes::live::close_session(&state, &summary.sessionid).await;
            }
            state.sessions.create_session(opt)
        }
        Err(_) if opt.obs_pair.is_some() => {
            let pair = opt.obs_pair.as_deref().unwrap_or_default();
            let sessions = state.sessions.list_summaries();
            if sessions.iter().any(|s| s.obs_pair.is_some() && !obs_may_replace(pair, opt.obs_rev, s)) {
                return (StatusCode::OK, Json(superseded_offer_response())).into_response();
            }
            if sessions.is_empty() || !sessions.iter().all(|s| obs_may_replace(pair, opt.obs_rev, s)) {
                return (StatusCode::OK, Json(busy_offer_response())).into_response();
            }
            for summary in sessions {
                tracing::warn!(sessionid = %summary.sessionid, "OBS source configured later: ending the older source's session");
                crate::routes::live::close_session(&state, &summary.sessionid).await;
            }
            state.sessions.create_session(opt)
        }
        created => created,
    };
    let sid = match created {
        Ok(id) => id,
        Err(_) => return (StatusCode::OK, Json(busy_offer_response())).into_response(),
    };

    let Some(session) = state.sessions.get_session(&sid) else {
        return json_error("failed to initialize session");
    };
    let moods = state.moods.for_avatar(&avatar_id);
    let (_choices, actions) =
        avatar_clip_choices_and_actions(&state.paths.avatars_dir, &avatar_id, &moods);
    session.set_actions(actions);

    let separate_obs = params
        .get("separate_observation")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    match state
        .rtc
        .create_answer(
            state.sessions.clone(),
            session,
            sdp,
            &state.ice.server().await,
            separate_obs,
        )
        .await
    {
        Ok((answer_sdp, answer_type)) => (
            StatusCode::OK,
            Json(json!({
                "sdp": answer_sdp,
                "type": answer_type,
                "sessionid": sid,
            })),
        )
            .into_response(),
        Err(e) => {
            state.sessions.remove_session(&sid);
            json_error(e)
        }
    }
}

pub async fn whep_post(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    offer_sdp: String,
) -> Response {
    let requested_avatar = query.get("avatar").map(String::as_str);
    let avatar_id = match resolve_avatar_for_offer(&state, requested_avatar) {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(error = %e, "WHEP avatar unavailable");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "500 Internal Server Error\n\nServer got itself in trouble",
            )
                .into_response();
        }
    };
    let client_sid = query.get("sessionid").cloned().unwrap_or_default();
    let cfg = state.config_snapshot();
    let opt = SessionOpt::from_config(&cfg, &client_sid, Some(avatar_id.clone()))
        .with_quality(state.settings.load().video_quality);
    let sid = match state.sessions.create_session(opt) {
        Ok(id) => id,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    };

    let Some(session) = state.sessions.get_session(&sid) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "session error").into_response();
    };
    let moods = state.moods.for_avatar(&avatar_id);
    let (_choices, actions) =
        avatar_clip_choices_and_actions(&state.paths.avatars_dir, &avatar_id, &moods);
    session.set_actions(actions);

    match state
        .rtc
        .create_answer(state.sessions.clone(), session, &offer_sdp, &state.ice.server().await, false)
        .await
    {
        Ok((answer_sdp, _)) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/sdp"),
            );
            if let Ok(v) = HeaderValue::from_str(&sid) {
                headers.insert("X-Session-ID", v);
            }
            (StatusCode::CREATED, headers, answer_sdp).into_response()
        }
        Err(e) => {
            state.sessions.remove_session(&sid);
            (StatusCode::BAD_REQUEST, e).into_response()
        }
    }
}

pub async fn whep_options() -> Response {
    StatusCode::OK.into_response()
}

#[cfg(test)]
mod obs_tests {
    use super::*;

    #[test]
    fn mobile_viewers_only_limit_high_quality() {
        use crate::data::settings::VideoQuality::*;
        let phone = json!({"mobile_viewer": true});
        assert_eq!(offer_quality(High, &phone), Medium);
        for tier in [Medium, Low, Off] {
            assert_eq!(offer_quality(tier, &phone), tier);
        }
        assert_eq!(offer_quality(High, &json!({})), High);
        assert_eq!(offer_quality(High, &json!({"mobile_viewer": false})), High);
    }

    #[test]
    fn only_explicit_obs_sources_get_a_pairing_id() {
        let id = "fe23a110c0ffee88fe23a110c0ffee88";
        assert_eq!(obs_pairing(&json!({"obs_pair": id})).as_deref(), Some(id));
        for request in [json!({}), json!({"obs_pair": "bad"}), json!({"obs_pair": id, "take_over": true})] {
            assert!(obs_pairing(&request).is_none());
        }
    }
}
