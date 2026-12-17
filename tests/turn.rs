//! ICE servers for viewers outside the LAN: Cloudflare Realtime TURN credentials (or a fixed TURN
//! server), given to the browser and used by the server's own peer connection.

use axum::{Json, Router, body::Body, http::{HeaderMap, Request}, routing::post};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;
use tower::ServiceExt;

use digital_avatar_rust::services::turn::{IceConfig, IceServer, IceSource};

fn cloudflare_reply() -> Value {
    json!({"iceServers": [
        {"urls": ["stun:stun.cloudflare.com:3478", "stun:stun.cloudflare.com:53"]},
        {"urls": [
            "turn:turn.cloudflare.com:3478?transport=udp",
            "turn:turn.cloudflare.com:53?transport=udp",
            "turn:turn.cloudflare.com:3478?transport=tcp",
            "turns:turn.cloudflare.com:5349?transport=tcp",
            "turns:turn.cloudflare.com:443?transport=tcp"
        ], "username": "user-1", "credential": "secret-1"}
    ]})
}

/// A stand-in for the Cloudflare credentials API; counts the credentials it issued.
async fn cloudflare() -> (String, Arc<AtomicUsize>) {
    let issued = Arc::new(AtomicUsize::new(0));
    let count = issued.clone();
    let router = Router::new().route(
        "/v1/turn/keys/{key}/credentials/generate-ice-servers",
        post(move |axum::extract::Path(key): axum::extract::Path<String>, headers: HeaderMap, Json(body): Json<Value>| {
            let count = count.clone();
            async move {
                assert_eq!(key, "key-1");
                assert_eq!(headers["authorization"], "Bearer token-1");
                assert!(body["ttl"].as_u64().unwrap() > 0);
                count.fetch_add(1, Ordering::SeqCst);
                Json(cloudflare_reply())
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, issued)
}

fn cloudflare_source(api: &str) -> IceSource {
    IceSource::Cloudflare { api: api.into(), key_id: "key-1".into(), token: "token-1".into(), ttl_secs: 86400 }
}

fn urls(servers: &[IceServer]) -> Vec<String> {
    servers.iter().flat_map(|s| s.urls.clone()).collect()
}

#[tokio::test]
async fn browsers_get_cloudflare_turn_without_the_port_53_endpoints() {
    let (api, _) = cloudflare().await;
    let ice = IceConfig::new(cloudflare_source(&api), "stun:stun.example:3478".into());
    let servers = ice.browser().await;
    let all = urls(&servers);
    assert!(all.contains(&"turns:turn.cloudflare.com:443?transport=tcp".to_string()), "{all:?}");
    assert!(!all.iter().any(|u| u.split('?').next().unwrap().ends_with(":53")), "{all:?}");
    let turn = servers.iter().find(|s| s.username.is_some()).unwrap();
    assert_eq!(turn.username.as_deref(), Some("user-1"));
    assert_eq!(turn.credential.as_deref(), Some("secret-1"));
}

#[tokio::test]
async fn the_server_gets_only_what_its_webrtc_stack_can_use() {
    let (api, _) = cloudflare().await;
    let ice = IceConfig::new(cloudflare_source(&api), "stun:stun.example:3478".into());
    let all = urls(&ice.server().await);
    assert!(all.contains(&"turn:turn.cloudflare.com:3478?transport=udp".to_string()), "{all:?}");
    assert!(all.contains(&"stun:stun.cloudflare.com:3478".to_string()), "{all:?}");
    assert!(!all.iter().any(|u| u.starts_with("turns:") || u.contains("transport=tcp")), "{all:?}");
}

#[tokio::test]
async fn credentials_are_reused_until_they_near_expiry() {
    let (api, issued) = cloudflare().await;
    let ice = IceConfig::new(cloudflare_source(&api), String::new());
    ice.browser().await;
    ice.server().await;
    ice.browser().await;
    assert_eq!(issued.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn without_turn_the_stun_server_is_used() {
    let ice = IceConfig::new(IceSource::None, "stun:stun.example:3478".into());
    assert_eq!(urls(&ice.browser().await), vec!["stun:stun.example:3478"]);
    assert_eq!(urls(&ice.server().await), vec!["stun:stun.example:3478"]);
}

#[tokio::test]
async fn a_failing_credentials_api_falls_back_to_stun() {
    let ice = IceConfig::new(cloudflare_source("http://127.0.0.1:9"), "stun:stun.example:3478".into());
    assert_eq!(urls(&ice.browser().await), vec!["stun:stun.example:3478"]);
}

#[tokio::test]
async fn a_fixed_turn_server_is_given_as_configured() {
    let ice = IceConfig::new(
        IceSource::Fixed(IceServer {
            urls: vec!["turn:turn.example:3478".into(), "turns:turn.example:443?transport=tcp".into()],
            username: Some("u".into()),
            credential: Some("p".into()),
        }),
        "stun:stun.example:3478".into(),
    );
    let browser = urls(&ice.browser().await);
    assert_eq!(browser, vec!["stun:stun.example:3478", "turn:turn.example:3478", "turns:turn.example:443?transport=tcp"]);
    assert_eq!(urls(&ice.server().await), vec!["stun:stun.example:3478", "turn:turn.example:3478"]);
}

#[test]
fn the_source_is_read_from_the_environment() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    };
    assert!(matches!(IceSource::from_env(env(&[])), IceSource::None));
    assert!(matches!(
        IceSource::from_env(env(&[("TURN_KEY_ID", "k"), ("TURN_KEY_API_TOKEN", "t")])),
        IceSource::Cloudflare { .. }
    ));
    match IceSource::from_env(env(&[("TURN_URLS", "turn:a:3478, turns:a:443"), ("TURN_USERNAME", "u"), ("TURN_CREDENTIAL", "p")])) {
        IceSource::Fixed(server) => assert_eq!(server.urls, vec!["turn:a:3478", "turns:a:443"]),
        _ => panic!("a fixed TURN server was configured"),
    }
}

#[tokio::test]
async fn viewers_page_asks_for_its_ice_servers() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("LiveTalking/web")).unwrap();
    std::fs::create_dir_all(root.join("LiveTalking/avatars")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(root.join("LiveTalking/avatars/moods.json"), json!({"moods": {
        "neutral": {"label": "自然", "kind": "idle", "color": "#888", "describe": "自然", "prompts": ["自然"]}
    }}).to_string()).unwrap();
    let paths = digital_avatar_rust::config::Paths::from_repo_root_isolated(root.to_path_buf());
    let mut cfg = digital_avatar_rust::config::AppConfig::default_for_tests(&paths);
    cfg.stun = "stun:stun.example:3478".into();
    let state = digital_avatar_rust::state::AppState::new(cfg, paths).unwrap();
    let app = digital_avatar_rust::routes::build_router(state);
    let resp = app.oneshot(Request::builder().uri("/api/live/ice").body(Body::empty()).unwrap()).await.unwrap();
    let body: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(body["code"], 0);
    assert_eq!(body["data"]["iceServers"], json!([{"urls": ["stun:stun.example:3478"]}]));
}
