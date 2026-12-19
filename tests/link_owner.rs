use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use digital_avatar_rust::{
    build_app,
    config::{AppConfig, Paths},
    state::AppState,
};
use serde_json::{Value, json};
use std::{fs, path::Path};
use tempfile::TempDir;
use tower::ServiceExt;

fn app(root: &Path) -> Router {
    build_app(state(root))
}

fn state(root: &Path) -> std::sync::Arc<AppState> {
    let paths = Paths::from_repo_root_isolated(root.into());
    fs::create_dir_all(paths.moods_json.parent().unwrap()).unwrap();
    fs::write(
        &paths.moods_json,
        r#"{"moods":{"neutral":{"label":"自然","kind":"idle"}}}"#,
    )
    .unwrap();
    let avatar = paths.avatars_dir.join("moon");
    fs::create_dir_all(&avatar).unwrap();
    fs::write(avatar.join("ditto_source.pkl"), "").unwrap();
    fs::write(
        avatar.join("persona.json"),
        r#"{"name":"月","system_prompt":"初始人设"}"#,
    )
    .unwrap();
    let mut config = AppConfig::default_for_tests(&paths);
    config.max_session = 2;
    AppState::new(config, paths).unwrap()
}

use axum::extract::ConnectInfo;
use std::net::SocketAddr;
const CONSOLE: &str = "/api/console/live_hosts";
// where a request comes from: this machine, the LAN (a phone on a VPN back in), the internet
const LOOPBACK: &str = "127.0.0.1";
const LAN: &str = "192.168.1.5";
const TAILSCALE: &str = "100.101.1.2";
const PUBLIC: &str = "203.0.113.5";
async fn request(
    app: &Router,
    path: &str,
    peer: &str,
    body: Option<Body>,
    grant: Option<&str>,
) -> Value {
    let mut r = Request::builder()
        .uri(path)
        .method(if body.is_some() { "POST" } else { "GET" })
        .header("host", "127.0.0.1:18231")
        .header("origin", "http://127.0.0.1:18231")
        .header(
            "content-type",
            if path.starts_with("/api/live/voice") {
                "audio/wav"
            } else {
                "application/json"
            },
        )
        .extension(ConnectInfo(format!("{peer}:2000").parse::<SocketAddr>().unwrap()));
    if let Some(token) = grant {
        r = r.header("x-link-owner", token);
    }
    let res = app
        .clone()
        .oneshot(r.body(body.unwrap_or_else(Body::empty)).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap()
}
fn host(code: &str) -> Option<Body> {
    Some(Body::from(json!({"avatar":"moon","name":"月","system_prompt":"明月","owner_mode":true,"owner_code":code}).to_string()))
}

#[tokio::test]
async fn only_a_direct_lan_console_can_manage_the_code_and_it_is_never_published() {
    let tmp = TempDir::new().unwrap();
    let router = app(tmp.path());
    assert_ne!(
        request(&router, CONSOLE, PUBLIC, host("春天细雨"), None).await["code"],
        0
    );
    assert_ne!(
        request(&router, CONSOLE, LOOPBACK, host(" 。 "), None).await["code"],
        0
    );
    // a phone on the LAN (or a VPN back into it) sets the code
    let saved = request(&router, CONSOLE, LAN, host("春天细雨"), None).await;
    assert_eq!(saved["code"], 0, "{saved}");
    assert!(!saved.to_string().contains("春天细雨"));
    let router = app(tmp.path());
    for peer in [LOOPBACK, LAN, TAILSCALE] {
        let private = request(&router, CONSOLE, peer, None, None).await;
        assert_eq!(private["data"]["hosts"][0]["owner_code"], "春天细雨", "{peer}");
        assert_eq!(private["data"]["can_manage_owner"], true, "{peer}");
    }
    for path in [CONSOLE, "/api/live/hosts"] {
        let public = request(&router, path, PUBLIC, None, None).await;
        assert!(!public.to_string().contains("春天细雨"));
    }
    // just past Tailscale's 100.64.0.0/10 is the internet again
    let outside = request(&router, CONSOLE, "100.128.0.1", None, None).await;
    assert_eq!(outside["data"]["can_manage_owner"], false);
    assert_ne!(
        request(&router, CONSOLE, PUBLIC, host("其他暗号"), None).await["code"],
        0
    );
    // through the public entrance (cloudflared connects from this machine) it is not the LAN
    let relayed = |body: Option<Body>| {
        Request::builder()
            .uri(CONSOLE)
            .method(if body.is_some() { "POST" } else { "GET" })
            .header("host", "127.0.0.1:18231")
            .header("cf-connecting-ip", "198.51.100.7")
            .header("content-type", "application/json")
            .extension(ConnectInfo("127.0.0.1:2000".parse::<SocketAddr>().unwrap()))
            .body(body.unwrap_or_else(Body::empty))
            .unwrap()
    };
    for body in [None, host("其他暗号")] {
        let res = router.clone().oneshot(relayed(body)).await.unwrap();
        let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert!(!v.to_string().contains("春天细雨") && v["data"]["can_manage_owner"] != true, "{v}");
    }
}

#[tokio::test]
async fn spoken_unlock_is_private_session_bound_and_revocable() {
    use axum::{Json, routing::post};
    use digital_avatar_rust::session::SessionOpt;
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stt = Router::new().route(
        "/transcribe",
        post(|body: String| async move { Json(json!({"text":body})) }),
    );
    tokio::spawn(async move { axum::serve(listener, stt).await.unwrap() });
    // This integration binary has no other speech client.
    unsafe {
        std::env::set_var("STT_URL", format!("http://{addr}"));
    }
    let tmp = TempDir::new().unwrap();
    let state = state(tmp.path());
    state.settings.save(&json!({"host_mode":"pi","keys":{"deepseek":"test-key"},"pi":{"provider":"deepseek","model":"test"},"voxcpm_url":"http://127.0.0.1:1"})).unwrap();
    state
        .pi_auth
        .set_pi_bin(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_pi.py"));
    let router = build_app(state.clone());
    let saved = request(&router, CONSOLE, LOOPBACK, host("春天细雨"), None).await;
    let id = saved["data"]["host"]["id"].as_str().unwrap();
    for sid in ["first", "other"] {
        let opt = SessionOpt::from_config(&state.config_snapshot(), sid, Some("moon".into()));
        state.sessions.create_session(opt).unwrap();
    }
    let session = state.sessions.get_session("first").unwrap();
    let voice = format!("/api/live/voice?sessionid=first&host={id}");
    let auto = format!("{voice}&transcribe_only=1");
    let wrong = request(&router, &auto, LAN, Some("春天细雨来了".into()), None).await;
    assert_eq!(wrong["data"]["text"], "春天细雨来了");
    let chat = |sid: &str| {
        Some(Body::from(
            json!({"sessionid":sid,"host":id,"text":"multi_delta","owner_mode":true}).to_string(),
        ))
    };
    for path in [&auto, &voice] {
        let ok = request(&router, path, LAN, Some("春天，细雨。".into()), None).await;
        assert_eq!(ok["data"]["text"], "", "{ok}");
        assert!(ok["data"]["owner_token"].is_string());
        assert!(!ok.to_string().contains("春天"));
        assert!(session.chat_log.entries().is_empty());
    }
    let ok = request(&router, &auto, LAN, Some("春天细雨".into()), None).await;
    let key = ok["data"]["owner_token"].as_str();
    for (sid, token) in [("other", key), ("first", Some("forged"))] {
        let refused = request(&router, "/api/live/chat", LAN, chat(sid), token).await;
        assert_ne!(refused["code"], 0);
    }
    let answer = request(&router, "/api/live/chat", LAN, chat("first"), key).await;
    assert_eq!(answer["data"]["owner_mode"], true, "{answer}");
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while session
            .live_viewer_active
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert!(session.history.lock().unwrap().is_empty());
    assert!(session.chat_log.entries().is_empty());
    // the owner keeps the host's personality (its SOUL and IDENTITY) under the owner instructions
    let built = tmp.path().join(format!("data/pi/link-owner-host-{id}"));
    let system = fs::read_to_string(built.join("SYSTEM.md")).unwrap();
    assert!(system.contains("明月") && system.contains("名字：月"), "{system}");
    let agents = fs::read_to_string(built.join("AGENTS.md")).unwrap();
    assert!(agents.contains("你的主人") && !agents.contains("观众"), "{agents}");
    // and gets the host's reply format (moods, actions) with each message
    let (_sub, mut rx) = session.subscribe_sse();
    let rules = Some(Body::from(
        json!({"sessionid":"first","host":id,"text":"has_format_rules","reply_id":"rules"}).to_string(),
    ));
    assert_eq!(request(&router, "/api/live/chat", LAN, rules, key).await["code"], 0);
    let said = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let ev: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            if ev["status"] == "start" {
                break ev["text"].clone();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(said, "收到格式要求。");
    let exit = || {
        Some(Body::from(
            json!({"sessionid":"first","host":id}).to_string(),
        ))
    };
    assert_eq!(
        request(&router, "/api/live/owner/exit", LAN, exit(), key).await["code"],
        0
    );
    assert_ne!(
        request(&router, "/api/live/chat", LAN, chat("first"), key).await["code"],
        0
    );
    let ok = request(&router, &voice, LAN, Some("春天细雨".into()), None).await;
    let key = ok["data"]["owner_token"].as_str();
    request(&router, CONSOLE, LOOPBACK, host("新的暗号"), None).await;
    assert_ne!(
        request(&router, "/api/live/chat", LAN, chat("first"), key).await["code"],
        0
    );
    let disabled = Some(Body::from(
        json!({"avatar":"moon","name":"月","system_prompt":"明月","owner_mode":false}).to_string(),
    ));
    request(&router, CONSOLE, LOOPBACK, disabled, None).await;
    let normal = request(&router, &auto, LAN, Some("新的暗号".into()), None).await;
    assert_eq!(normal["data"]["text"], "新的暗号");
    state.pi_harness.stop_all().await;
}

/// HTTP/2 (the HTTPS port) has no Host header: the host is in the URI. The page's own Origin must
/// still count as this site, for the console and for the spoken passphrase.
#[tokio::test]
async fn an_https_page_over_http2_is_this_site() {
    let tmp = TempDir::new().unwrap();
    let router = app(tmp.path());
    let h2 = |path: &str, body: Option<Body>| {
        Request::builder()
            .uri(format!("https://127.0.0.1:18241{path}"))
            .method(if body.is_some() { "POST" } else { "GET" })
            .header("origin", "https://127.0.0.1:18241")
            .header("content-type", "application/json")
            .extension(ConnectInfo("127.0.0.1:2000".parse::<SocketAddr>().unwrap()))
            .body(body.unwrap_or_else(Body::empty))
            .unwrap()
    };
    let read = |res: axum::response::Response| async move {
        serde_json::from_slice::<Value>(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap()
    };
    let saved = read(router.clone().oneshot(h2(CONSOLE, host("春天细雨"))).await.unwrap()).await;
    assert_eq!(saved["code"], 0, "{saved}");
    let listed = read(router.clone().oneshot(h2(CONSOLE, None)).await.unwrap()).await;
    assert_eq!(listed["data"]["can_manage_owner"], true, "{listed}");
}
