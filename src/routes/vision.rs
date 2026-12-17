use axum::{
    Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

use crate::data::vision::{FrameStore, MAX_FRAME, MAX_ID, MIN_INTERVAL};
use crate::response::{json_error_status, json_ok};
use crate::services::chat::{TurnOptions, run_llm_turn};
use crate::services::media::{VISION_EVENTS, vision_cooldown_secs, vision_enabled, vision_event_info};
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/vision/frame", post(post_frame))
        .route("/api/vision/stop", post(post_stop))
        .route("/api/vision/event", post(post_event))
        .route("/api/vision/latest", get(get_latest))
        .route("/api/vision/stats", get(get_stats))
}

fn clean_client(raw: Option<&str>) -> Option<String> {
    let v = raw.unwrap_or("").trim();
    if v.is_empty() || v.chars().count() > MAX_ID {
        None
    } else {
        Some(v.to_string())
    }
}

#[derive(Deserialize)]
struct FrameQuery {
    client: Option<String>,
    #[serde(default)]
    sessionid: String,
    #[serde(default)]
    host: String,
}

async fn post_frame(
    State(state): State<Arc<AppState>>,
    Query(q): Query<FrameQuery>,
    body: Bytes,
) -> Response {
    let Some(client) = clean_client(q.client.as_deref()) else {
        return json_error_status(
            StatusCode::BAD_REQUEST,
            format!("client must be 1 to {MAX_ID} characters"),
        );
    };
    if body.is_empty() {
        return json_error_status(StatusCode::BAD_REQUEST, "empty frame");
    }
    if body.len() > MAX_FRAME {
        return json_error_status(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("a frame must be at most {MAX_FRAME} bytes"),
        );
    }
    if !body.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return json_error_status(StatusCode::UNSUPPORTED_MEDIA_TYPE, "a frame must be a JPEG");
    }
    let now = FrameStore::now();
    if state.vision.too_soon(&client, now) {
        return json_error_status(
            StatusCode::TOO_MANY_REQUESTS,
            format!("at most one frame every {MIN_INTERVAL} s"),
        );
    }
    let sid: String = q.sessionid.chars().take(MAX_ID).collect();
    let host: String = q.host.chars().take(MAX_ID).collect();
    let n = state.vision.add(&client, &sid, body.to_vec(), now, &host);
    json_ok(json!({ "frames": n }))
}

async fn post_stop(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let parsed: Option<Value> = serde_json::from_slice(&body).ok();
    let client = parsed
        .as_ref()
        .and_then(|v| v.get("client"))
        .and_then(|v| v.as_str())
        .and_then(|s| clean_client(Some(s)));
    let Some(client) = client else {
        return json_error_status(StatusCode::BAD_REQUEST, "client is missing");
    };
    let n = state.vision.stop(&client, FrameStore::now()).unwrap_or(0);
    json_ok(json!({ "frames": n }))
}

#[derive(Deserialize)]
struct LatestQuery {
    #[serde(default)]
    client: String,
}

async fn get_latest(
    State(state): State<Arc<AppState>>,
    Query(q): Query<LatestQuery>,
) -> Response {
    let Some(jpeg) = state.vision.latest(&q.client) else {
        return (StatusCode::NOT_FOUND, "no frame from this client").into_response();
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (StatusCode::OK, headers, jpeg).into_response()
}

async fn get_stats(State(state): State<Arc<AppState>>) -> Response {
    json_ok(json!({
        "max_frame": MAX_FRAME,
        "clients": state.vision.stats(),
    }))
}

async fn post_event(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let params: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let kind = params.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let Some((family, desc)) = vision_event_info(kind) else {
        let names: Vec<&str> = VISION_EVENTS.iter().map(|(k, _, _)| *k).collect();
        return json_error_status(
            StatusCode::BAD_REQUEST,
            format!("kind must be one of {}", names.join(", ")),
        );
    };
    let client_id = clean_client(params.get("client").and_then(|v| v.as_str())).unwrap_or_default();
    let stats = state.vision.stats();
    let client_entry = stats
        .iter()
        .find(|c| c.get("client").and_then(|v| v.as_str()) == Some(client_id.as_str()));
    let Some(c) = client_entry else {
        return json_error_status(StatusCode::CONFLICT, "this camera is not on");
    };
    if !c.get("on").and_then(|v| v.as_bool()).unwrap_or(false) {
        return json_error_status(StatusCode::CONFLICT, "this camera is not on");
    }
    if !vision_enabled() {
        return json_ok(json!({ "accepted": false, "wait": 0.0, "reason": "off" }));
    }

    let sid = params
        .get("sessionid")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| c.get("sessionid").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
        .unwrap_or("");
    let host_id = params
        .get("host")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| c.get("host").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
        .unwrap_or("");

    let Some(session) = state.sessions.get_session(sid) else {
        return json_error_status(StatusCode::CONFLICT, "no live session for this camera");
    };
    let Some(host) = state.live_hosts.find_by_id(host_id) else {
        return json_error_status(StatusCode::CONFLICT, "no live session for this camera");
    };
    if host.avatar != session.opt.avatar_id {
        return json_error_status(StatusCode::CONFLICT, "no live session for this camera");
    }

    let (same, gap) = vision_cooldown_secs(family);
    let (accepted, wait) = state.vision_cooldown.take(sid, kind, family, same, gap);
    if accepted {
        *session.host_id.lock().unwrap() = Some(host.id.clone());
        let prompt = format!("（{desc}。用一句不超过二十字的话自然地回应，像直播时随口接话）");
        let opts = TurnOptions {
            host_name: Some(host.name.clone()),
            host_intro: Some(host.intro.clone()),
            system_prompt: Some(host.system_prompt.clone()),
            tts: Some(Value::Object(host.tts.clone())),
            spontaneous: true,
            ..Default::default()
        };
        let state_bg = state.clone();
        tokio::spawn(async move {
            let _ = run_llm_turn(state_bg, session, prompt, opts).await;
        });
    }

    json_ok(json!({ "accepted": accepted, "wait": wait }))
}
