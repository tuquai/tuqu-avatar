// Never embed the private setup token in public console HTML or a status response.
use crate::{
    data::avatars::{read_json_object, valid_id},
    state::AppState,
};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use std::{net::SocketAddr, sync::Arc};

#[derive(serde::Deserialize)]
pub(super) struct Selected {
    avatar: String,
}

fn setup_url(state: &AppState, avatar: &str) -> Option<url::Url> {
    let dir = state.paths.repo_root.join("data/rehearsal");
    let config = read_json_object(&dir.join("local.yml"))?;
    let bind = config
        .get("rtmpAddress")?
        .as_str()?
        .parse::<SocketAddr>()
        .ok()?;
    let keys = read_json_object(&dir.join("keys.json"))?;
    let key = keys.get("setup")?.as_str()?;
    if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) || !valid_id(avatar) {
        return None;
    }
    let mut url = url::Url::parse(&format!("http://{}:18250/setup/{key}/", bind.ip())).ok()?;
    url.set_fragment(Some(&format!("avatar={avatar}")));
    Some(url)
}

/// The room's address, push key and phone link, from the files the room writes at startup.
pub(super) struct Room {
    pub ip: std::net::IpAddr,
    key: String,
    /// viewers open /r/<id>/
    pub id: String,
    viewer: String,
}

impl Room {
    pub fn health(&self, state: &AppState) -> String {
        format!("http://{}:{}/health", self.ip, state.config_snapshot().rehearsal_port)
    }
}

pub(super) fn room(state: &AppState) -> Option<Room> {
    let dir = state.paths.repo_root.join("data/rehearsal");
    let config = read_json_object(&dir.join("local.yml"))?;
    let ip = config.get("rtmpAddress")?.as_str()?.parse::<SocketAddr>().ok()?.ip();
    let keys = read_json_object(&dir.join("keys.json"))?;
    let hex = |name: &str| {
        keys.get(name)
            .and_then(|v| v.as_str())
            .filter(|k| k.len() == 32 && k.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_string)
    };
    let id = hex("room")?;
    Some(Room {
        ip,
        key: hex("key")?,
        viewer: format!("http://{ip}:18250/r/{id}/"),
        id,
    })
}

/// Where OBS pushes to rehearse on this machine, for the stream page's one-click setup. The key is
/// private: only for a page of this server, opened from this machine or the LAN.
pub(super) async fn target(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !trusted(&headers) {
        return (StatusCode::FORBIDDEN, "请从本机或局域网的直播页打开").into_response();
    }
    let Some(room) = room(&state) else {
        return crate::response::json_error(
            "本机试播间还没有初始化：运行 scripts/install.sh rehearsal，再用 ./run.sh 重启",
        );
    };
    let health = reqwest::Client::new()
        .get(room.health(&state))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await;
    let health = match health {
        Ok(r) => r.json::<serde_json::Value>().await.unwrap_or_default(),
        Err(_) => serde_json::Value::Null,
    };
    let body = crate::response::json_ok(serde_json::json!({
        "server": format!("rtmp://{}:1935/live", room.ip),
        "key": room.key,
        "viewer": room.viewer,
        "running": !health.is_null(),
        "live": health["live"].as_bool().unwrap_or(false),
        "paired": health["paired"].as_bool().unwrap_or(false),
    }));
    ([(header::CACHE_CONTROL, "private, no-store")], body).into_response()
}

/// A request from a page of this server, opened on this machine or the LAN, not through a proxy.
fn trusted(headers: &HeaderMap) -> bool {
    super::local_guard::local_direct(headers) && super::local_guard::from_own_page(headers)
}

pub(super) async fn open(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(selected): Query<Selected>,
) -> Response {
    if !trusted(&headers) {
        return (
            StatusCode::FORBIDDEN,
            "请从本机或局域网的直播控制台打开试播页",
        )
            .into_response();
    }
    let Some(url) = setup_url(&state, &selected.avatar) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "请选择主播并确认局域网试播服务已经初始化",
        )
            .into_response();
    };
    (
        [
            (header::CACHE_CONTROL, "private, no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Redirect::to(url.as_str()),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::trusted;
    use axum::http::HeaderMap;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn same_origin_pages_on_this_machine_or_the_lan_are_trusted() {
        for host in ["127.0.0.1:18231", "localhost:18231", "192.168.1.21:18231"] {
            let referer = format!("http://{host}/stream.html");
            assert!(trusted(&headers(&[("host", host), ("referer", &referer)])), "{host}");
        }
    }

    #[test]
    fn public_hosts_foreign_pages_and_proxies_are_refused() {
        let page = "http://127.0.0.1:18231/stream.html";
        assert!(!trusted(&headers(&[("host", "127.0.0.1:18231")])), "no referer");
        assert!(!trusted(&headers(&[("host", "127.0.0.1:18231"), ("referer", "http://evil.example/")])));
        assert!(!trusted(&headers(&[("host", "localhost:18231"), ("referer", page)])), "other origin");
        assert!(!trusted(&headers(&[("host", "8.8.8.8:18231"), ("referer", "http://8.8.8.8:18231/")])));
        assert!(!trusted(&headers(&[("host", "127.0.0.1:18231"), ("referer", page), ("x-forwarded-for", "1.2.3.4")])));
        assert!(!trusted(&headers(&[("host", "127.0.0.1:18231"), ("referer", page), ("cf-connecting-ip", "1.2.3.4")])));
    }
}
