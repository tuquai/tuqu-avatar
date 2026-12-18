//! 自助公网直播 on the stream page: status, start and stop (services::public_live). Only for a
//! page of this server opened on this machine or the LAN: it spends the owner's Cloudflare token.
use crate::{
    response::{json_error, json_ok},
    services::public_live::{Launch, cloudflared_installed, valid_sub},
    state::AppState,
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

fn allowed(headers: &HeaderMap) -> bool {
    super::local_guard::local_direct(headers) && super::local_guard::not_cross_site(headers)
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        "请从本机或局域网的开播页操作公网直播",
    )
        .into_response()
}

/// The tunnel, plus what the page needs to say why it cannot start yet.
pub(super) async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !allowed(&headers) {
        return forbidden();
    }
    let config = state.config_snapshot();
    let mut status = state.public_live.status().await;
    let room = super::rehearsal::room(&state);
    let health = match &room {
        Some(room) => state
            .http_client
            .get(room.health(&state))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .ok(),
        None => None,
    };
    let health = match health {
        Some(r) => r.json::<Value>().await.unwrap_or_default(),
        None => Value::Null,
    };
    status["token_set"] = json!(!state.settings.key("cloudflare", None).trim().is_empty());
    status["cloudflared"] = json!(cloudflared_installed(&config.cloudflared_bin));
    status["room"] = json!({
        "set_up": room.is_some(),
        "running": !health.is_null(),
        "live": health["live"].as_bool().unwrap_or(false),
    });
    status["idle_minutes"] = json!(config.public_idle_secs / 60);
    json_ok(status)
}

#[derive(serde::Deserialize)]
pub(super) struct Start {
    #[serde(default)]
    sub: String,
    #[serde(default)]
    zone: String,
}

pub(super) async fn start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<Start>,
) -> Response {
    if !allowed(&headers) {
        return forbidden();
    }
    let sub = input.sub.trim();
    if !valid_sub(sub) {
        return json_error(
            "二级域名只能用小写字母、数字和连字符（-），不能以连字符开头或结尾，最长 63 个字符",
        );
    }
    if input.zone.trim().is_empty() {
        return json_error("先选一个一级域名");
    }
    let Some(room) = super::rehearsal::room(&state) else {
        return json_error(
            "本机试播还没有配置好：先完成上面的「本机试播」（运行 scripts/install.sh rehearsal，再用 ./run.sh 重启）",
        );
    };
    let health = room.health(&state);
    let running = state
        .http_client
        .get(&health)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .is_ok();
    if !running {
        return json_error(
            "本机试播间没有在运行：用 ./run.sh 重启服务，等「本机试播」显示就绪后再开公网直播",
        );
    }
    let token = state.settings.key("cloudflare", None);
    if token.trim().is_empty() {
        return json_error("还没有填 Cloudflare API token：先到设置页填写并检查");
    }
    let config = state.config_snapshot();
    let launch = Launch {
        http: &state.http_client,
        api: &config.cloudflare_api,
        token: token.trim(),
        cloudflared: &config.cloudflared_bin,
        zone_id: input.zone.trim(),
        sub,
        room: &room.id,
        health,
        idle: Duration::from_secs(config.public_idle_secs.max(1)),
    };
    match state.public_live.start(launch).await {
        Ok(status) => json_ok(status),
        Err(msg) => json_error(msg),
    }
}

pub(super) async fn stop(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !allowed(&headers) {
        return forbidden();
    }
    json_ok(state.public_live.stop().await)
}
