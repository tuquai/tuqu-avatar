mod prompts;

use axum::{
    Json, Router,
    extract::{Path, State},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Instant;

use crate::claw::pi_auth::LoginMethod;
use crate::data::settings::{pi_provider_spec, provider_spec, role_name};
use crate::response::{json_error, json_ok};
use crate::services::llm;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/settings", get(get_settings).post(post_settings))
        .route("/api/settings/models", post(list_models))
        .route("/api/settings/test", post(test_role))
        .route("/api/settings/cloudflare/check", post(check_cloudflare))
        .route("/docs/{name}", get(serve_doc))
        .route(
            "/api/settings/pi/prompts",
            get(prompts::get_prompts).post(prompts::save_prompts),
        )
        .route("/api/settings/pi/models", post(list_pi_models))
        .route("/api/llm/routes", get(list_routes))
        .route("/api/llm/asks", get(list_asks))
        .route("/api/llm/asks/{id}", post(answer_ask))
        .route("/api/settings/pi/auth", get(get_pi_auth))
        .route("/api/settings/pi/auth/login", post(start_pi_auth_login))
        .route("/api/settings/pi/auth/submit", post(submit_pi_auth_login))
        .route("/api/settings/pi/auth/cancel", post(cancel_pi_auth_login))
        .route("/api/settings/pi/auth/logout", post(logout_pi_auth))
        .route("/api/settings/pi/auth/check", post(check_pi_auth))
}

fn masked_settings_payload(state: &AppState) -> Value {
    let mut payload = state.settings.masked();
    if let Some(obj) = payload.as_object_mut() {
        let auth = state.pi_auth.status_json();
        let models = &auth["providers"]["local"]["models"];
        if let Some(providers) = obj.get_mut("pi_providers").and_then(Value::as_object_mut) {
            if auth["active_provider"] != "local" && models.as_array().is_none_or(Vec::is_empty) {
                providers.remove("local");
            } else if let Some(local) = providers.get_mut("local") {
                local["models"] = models.clone();
                local["vision"] = auth["providers"]["local"]["vision"].clone();
            }
        }
        obj.insert("pi_auth".to_string(), auth);
    }
    payload
}

async fn get_settings(State(state): State<Arc<AppState>>) -> Response {
    json_ok(masked_settings_payload(&state))
}

async fn post_settings(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let prev = state.settings.load();
    let mut update = json!({
        "keys": body.get("keys").cloned().unwrap_or_else(|| json!({})),
        "base_urls": body.get("base_urls").cloned().unwrap_or_else(|| json!({})),
        "roles": body.get("roles").cloned().unwrap_or_else(|| json!({})),
    });
    // only when sent: a save without it (deleting one key) keeps the existing value
    if let Some(words) = body.get("block_words") {
        update["block_words"] = words.clone();
    }
    if let Some(host_mode) = body.get("host_mode") {
        update["host_mode"] = host_mode.clone();
    }
    if let Some(pi) = body.get("pi") {
        update["pi"] = pi.clone();
    }
    if let Some(quality) = body.get("video_quality") {
        update["video_quality"] = quality.clone();
    }
    if let Some(url) = body.get("voxcpm_url") {
        update["voxcpm_url"] = url.clone();
    }
    match state.settings.save(&update) {
        Ok(saved) => {
            // a new key, provider or login: every way may work again
            state.llm_health.lock().unwrap().clear();
            let deepseek_key_changed = saved.keys.get("deepseek") != prev.keys.get("deepseek");
            let deepseek_url_changed =
                saved.base_urls.get("deepseek") != prev.base_urls.get("deepseek");
            if deepseek_key_changed || deepseek_url_changed {
                state.pi_auth.clear_provider_error("deepseek");
            }
            if saved.host_mode != prev.host_mode
                || saved.pi != prev.pi
                || deepseek_key_changed
                || deepseek_url_changed
            {
                state.pi_harness.stop_all().await;
            }
            json_ok(masked_settings_payload(&state))
        }
        Err(e) => json_error(state.pi_auth.redact(&e)),
    }
}

/// The guides the pages link to (guide.html renders them). Only these: the rest of docs/ is for
/// the repository, not the browser.
const SERVED_DOCS: &[&str] = &["cloudflare-tunnel.md"];

async fn serve_doc(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    if !SERVED_DOCS.contains(&name.as_str()) {
        return (axum::http::StatusCode::NOT_FOUND, "no such guide").into_response();
    }
    match std::fs::read_to_string(state.paths.code_root.join("docs").join(&name)) {
        Ok(text) => (
            [(axum::http::header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
            text,
        )
            .into_response(),
        Err(_) => (axum::http::StatusCode::NOT_FOUND, "no such guide").into_response(),
    }
}

/// 自助公网直播's token: whether it works and the domains it can use.
async fn check_cloudflare(State(state): State<Arc<AppState>>) -> Response {
    let token = state.settings.key("cloudflare", None);
    let base = state.config_snapshot().cloudflare_api;
    json_ok(crate::services::cloudflare::check(&state.http_client, &base, &token).await)
}

async fn get_pi_auth(State(state): State<Arc<AppState>>) -> Response {
    json_ok(state.pi_auth.status_json())
}

async fn start_pi_auth_login(
    State(state): State<Arc<AppState>>,
    body: Option<Json<Value>>,
) -> Response {
    let payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("openai-codex");
    let method = match LoginMethod::parse(payload.get("method").and_then(Value::as_str)) {
        Ok(m) => m,
        Err(e) => return json_error(e),
    };
    match state.pi_auth.start_login(provider, method).await {
        Ok(status) => json_ok(status),
        Err(e) => json_error(state.pi_auth.redact(&e)),
    }
}

async fn submit_pi_auth_login(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let input = body
        .get("input")
        .or_else(|| body.get("code"))
        .or_else(|| body.get("redirect_url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match state.pi_auth.submit_login_input(input).await {
        Ok(status) => {
            if status["login"]["state"] == "succeeded" {
                state.pi_harness.stop_all().await;
            }
            json_ok(status)
        }
        Err(e) => json_error(state.pi_auth.redact(&e)),
    }
}

async fn cancel_pi_auth_login(State(state): State<Arc<AppState>>) -> Response {
    json_ok(state.pi_auth.cancel_login().await)
}

async fn logout_pi_auth(
    State(state): State<Arc<AppState>>,
    body: Option<Json<Value>>,
) -> Response {
    let payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("openai-codex");
    match state.pi_auth.logout(provider).await {
        Ok(status) => {
            state.pi_harness.stop_all().await;
            json_ok(status)
        }
        Err(e) => json_error(state.pi_auth.redact(&e)),
    }
}

async fn check_pi_auth(
    State(state): State<Arc<AppState>>,
    body: Option<Json<Value>>,
) -> Response {
    let payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let active = state.settings.pi(None).provider;
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(active.as_str());
    if pi_provider_spec(provider).is_none() {
        return json_error(format!("不支持的 Pi 供应商：{provider}"));
    }
    let key_override = payload
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let base_url_override = payload
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let refresh = payload
        .get("refresh")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let verify_remote = payload
        .get("verify_remote")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    match state
        .pi_auth
        .check_provider(provider, key_override, base_url_override, refresh, verify_remote)
        .await
    {
        Ok(status) => json_ok(status),
        Err(e) => json_error(state.pi_auth.redact(&e)),
    }
}

async fn list_models(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    if provider_spec(provider).is_none() {
        return json_error(format!("不认识的服务商：{provider}"));
    }
    let key_override = body
        .get("key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let url_override = body
        .get("base_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match llm::list_models(&state.settings, provider, key_override, url_override).await {
        Ok(models) => json_ok(json!({ "models": models })),
        Err(e) => json_error(e),
    }
}

/// Which way each model job goes now and, when none, what to set up (services::llm_run).
async fn list_routes(State(state): State<Arc<AppState>>) -> Response {
    json_ok(json!({ "routes": state.llm().routes() }))
}

/// Jobs waiting for the owner to say whether to go on with the API after Pi failed.
async fn list_asks(State(state): State<Arc<AppState>>) -> Response {
    json_ok(json!({ "asks": state.llm_asks.list() }))
}

/// `{"use_api": true}` goes on with the API; false (or nothing) gives the job up.
async fn answer_ask(
    State(state): State<Arc<AppState>>,
    Path(id): Path<u64>,
    Json(body): Json<Value>,
) -> Response {
    let use_api = body
        .get("use_api")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if state.llm_asks.answer(id, use_api) {
        json_ok(json!({ "answered": id }))
    } else {
        json_error("这个问题已经不在等待了（已回答或超时）")
    }
}

async fn test_role(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let role = body.get("role").and_then(|v| v.as_str()).unwrap_or("");
    if role_name(role).is_none() {
        return json_error(format!("不认识的角色：{role}"));
    }
    let started = Instant::now();
    let messages = vec![json!({
        "role": "user",
        "content": "用一句不超过十五个字的中文打个招呼。"
    })];
    match llm::complete(&state.settings, role, &messages, None, None, 120).await {
        Ok(answer) => {
            let clipped: String = answer.trim().chars().take(200).collect();
            let seconds = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            json_ok(json!({
                "answer": clipped,
                "seconds": seconds,
            }))
        }
        Err(e) => json_error(e),
    }
}

/// The models Pi lists for a provider; `key` lets a key not yet saved be used for the listing.
async fn list_pi_models(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let provider = body.get("provider").and_then(Value::as_str).unwrap_or("").trim();
    let key = body.get("key").and_then(Value::as_str);
    match state.pi_auth.list_models(provider, key).await {
        Ok(models) => json_ok(json!({
            "models": models.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "vision": models.iter().filter(|(_, sees)| *sees).map(|(id, _)| id).collect::<Vec<_>>(),
        })),
        Err(e) => json_error(state.pi_auth.redact(&e)),
    }
}
