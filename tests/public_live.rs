//! 自助公网直播: the Cloudflare API token on the settings page, checked against a mock of the
//! Cloudflare API (which domains it can use, which permission it is missing).

use std::{fs, path::Path};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Path as UrlPath,
    http::{HeaderMap, Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use digital_avatar_rust::{
    build_app,
    config::{AppConfig, Paths},
    state::AppState,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

fn init_isolated_repo(root: &Path) -> Paths {
    let paths = Paths::from_repo_root_isolated(root.to_path_buf());
    fs::create_dir_all(&paths.web_dir).unwrap();
    fs::create_dir_all(&paths.tools_dir).unwrap();
    fs::create_dir_all(paths.moods_json.parent().unwrap()).unwrap();
    fs::write(
        &paths.moods_json,
        r#"{"moods":{"neutral":{"label":"自然","kind":"idle"}}}"#,
    )
    .unwrap();
    paths
}

async fn request(app: &Router, method: Method, uri: &str, payload: Option<Value>) -> Value {
    let mut req = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    let body = payload
        .map(|p| Body::from(p.to_string()))
        .unwrap_or_else(Body::empty);
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn cf_error(status: StatusCode, code: u64, message: &str) -> Response {
    (status, Json(json!({ "success": false, "errors": [{ "code": code, "message": message }], "result": null })))
        .into_response()
}

fn cf_ok(result: Value) -> Response {
    Json(json!({ "success": true, "errors": [], "result": result, "result_info": { "page": 1, "total_pages": 1 } }))
        .into_response()
}

fn bearer(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_string()
}

/// Tokens: "good" can do everything, "bad" is not a token, "nozone" cannot list zones,
/// "notunnel" cannot touch tunnels.
async fn spawn_mock_cloudflare() -> String {
    let router = Router::new()
        .route(
            "/user/tokens/verify",
            get(|headers: HeaderMap| async move {
                match bearer(&headers).as_str() {
                    "bad" => cf_error(StatusCode::UNAUTHORIZED, 1000, "Invalid API Token"),
                    _ => cf_ok(json!({ "id": "tok1", "status": "active" })),
                }
            }),
        )
        .route(
            "/zones",
            get(|headers: HeaderMap| async move {
                match bearer(&headers).as_str() {
                    "nozone" => cf_error(StatusCode::FORBIDDEN, 9109, "Unauthorized to access requested resource"),
                    _ => cf_ok(json!([
                        { "id": "z1", "name": "example.com", "status": "active", "account": { "id": "acc1", "name": "me" } },
                        { "id": "z2", "name": "show.cn", "status": "active", "account": { "id": "acc1", "name": "me" } }
                    ])),
                }
            }),
        )
        .route(
            "/accounts/{account}/cfd_tunnel",
            get(|headers: HeaderMap, UrlPath(_account): UrlPath<String>| async move {
                match bearer(&headers).as_str() {
                    "notunnel" => cf_error(StatusCode::FORBIDDEN, 10000, "Authentication error"),
                    _ => cf_ok(json!([])),
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

async fn app_with_mock() -> (TempDir, Router) {
    let dir = TempDir::new().unwrap();
    let paths = init_isolated_repo(dir.path());
    let mut config = AppConfig::default_for_tests(&paths);
    config.cloudflare_api = spawn_mock_cloudflare().await;
    let state = AppState::new(config, paths).unwrap();
    (dir, build_app(state))
}

async fn check_with(app: &Router, token: &str) -> Value {
    request(
        app,
        Method::POST,
        "/api/settings",
        Some(json!({ "keys": { "cloudflare": token } })),
    )
    .await;
    request(
        app,
        Method::POST,
        "/api/settings/cloudflare/check",
        Some(json!({})),
    )
    .await
}

#[tokio::test]
async fn the_cloudflare_token_is_saved_masked() {
    let (_dir, app) = app_with_mock().await;
    let saved = request(
        &app,
        Method::POST,
        "/api/settings",
        Some(json!({ "keys": { "cloudflare": "cf-token-1234567890abcdef" } })),
    )
    .await;
    assert_eq!(saved["code"], 0);
    let shown = &saved["data"]["keys"]["cloudflare"];
    assert_eq!(shown["set"], true);
    assert_eq!(shown["from"], "settings");
    assert!(!shown["masked"].as_str().unwrap().contains("1234567890"));
}

#[tokio::test]
async fn a_good_token_lists_the_domains_it_can_use() {
    let (_dir, app) = app_with_mock().await;
    let checked = check_with(&app, "good").await;
    assert_eq!(checked["code"], 0);
    assert_eq!(checked["data"]["ok"], true);
    let names: Vec<&str> = checked["data"]["zones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|z| z["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["example.com", "show.cn"]);
    assert_eq!(checked["data"]["problems"], json!([]));
}

#[tokio::test]
async fn a_token_that_is_not_one_says_so() {
    let (_dir, app) = app_with_mock().await;
    let checked = check_with(&app, "bad").await;
    assert_eq!(checked["data"]["ok"], false);
    assert!(
        checked["data"]["problems"][0]
            .as_str()
            .unwrap()
            .contains("token")
    );
}

#[tokio::test]
async fn a_missing_permission_is_named() {
    let (_dir, app) = app_with_mock().await;
    let no_zone = check_with(&app, "nozone").await;
    assert_eq!(no_zone["data"]["ok"], false);
    assert!(
        no_zone["data"]["problems"]
            .to_string()
            .contains("Zone → Zone → Read")
    );

    let no_tunnel = check_with(&app, "notunnel").await;
    assert_eq!(no_tunnel["data"]["ok"], false);
    assert!(
        no_tunnel["data"]["problems"]
            .to_string()
            .contains("Account → Cloudflare Tunnel → Edit")
    );
}

#[tokio::test]
async fn no_token_yet_asks_for_one() {
    let (_dir, app) = app_with_mock().await;
    let checked = request(
        &app,
        Method::POST,
        "/api/settings/cloudflare/check",
        Some(json!({})),
    )
    .await;
    assert_eq!(checked["data"]["ok"], false);
    assert!(
        checked["data"]["problems"][0]
            .as_str()
            .unwrap()
            .contains("还没有填")
    );
}

#[tokio::test]
async fn the_token_guide_is_served_and_nothing_else_from_docs() {
    let dir = TempDir::new().unwrap();
    let paths = init_isolated_repo(dir.path());
    fs::create_dir_all(paths.code_root.join("docs")).unwrap();
    fs::write(
        paths.code_root.join("docs/cloudflare-tunnel.md"),
        "# 指南\n",
    )
    .unwrap();
    fs::write(paths.code_root.join("docs/live.md"), "# 别的\n").unwrap();
    let app = build_app(AppState::new(AppConfig::default_for_tests(&paths), paths).unwrap());

    let get = |uri: &'static str| {
        let app = app.clone();
        async move {
            let res = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = res.status();
            let kind = res
                .headers()
                .get(header::CONTENT_TYPE)
                .map(|v| v.to_str().unwrap().to_string());
            let body = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
            (status, kind, String::from_utf8_lossy(&body).to_string())
        }
    };
    let (status, kind, body) = get("/docs/cloudflare-tunnel.md").await;
    assert_eq!(status, StatusCode::OK);
    assert!(kind.unwrap().starts_with("text/markdown"));
    assert_eq!(body, "# 指南\n");
    assert_eq!(get("/docs/live.md").await.0, StatusCode::NOT_FOUND);
    assert_eq!(get("/docs/..%2Fconfig.env").await.0, StatusCode::NOT_FOUND);
}

// ---- Stage 3: starting and stopping 自助公网直播 against a mock Cloudflare, a fake cloudflared
// and a mock rehearsal room.

use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct MockCf {
    tunnels: Vec<Value>,
    configs: Vec<(String, Value)>,
    dns: Vec<Value>,
    deleted_dns: Vec<String>,
}

type Cf = Arc<Mutex<MockCf>>;

async fn spawn_stateful_cloudflare(cf: Cf) -> String {
    use axum::routing::{delete, put};
    let zones = || {
        cf_ok(json!([
            { "id": "z1", "name": "example.com", "status": "active", "account": { "id": "acc1" } },
            { "id": "z2", "name": "show.cn", "status": "active", "account": { "id": "acc1" } }
        ]))
    };
    let router = Router::new()
        .route("/user/tokens/verify", get(|| async { cf_ok(json!({ "status": "active" })) }))
        .route("/zones", get(move || async move { zones() }))
        .route(
            "/accounts/{account}/cfd_tunnel",
            get({
                let cf = cf.clone();
                move || async move { cf_ok(json!(cf.lock().unwrap().tunnels.clone())) }
            })
            .post({
                let cf = cf.clone();
                move |Json(body): Json<Value>| async move {
                    let mut cf = cf.lock().unwrap();
                    let id = format!("tun-{}", cf.tunnels.len() + 1);
                    let tunnel = json!({ "id": id, "name": body["name"], "deleted_at": null });
                    cf.tunnels.push(tunnel);
                    cf_ok(json!({ "id": id, "name": body["name"], "token": format!("secret-{id}") }))
                }
            }),
        )
        .route(
            "/accounts/{account}/cfd_tunnel/{id}",
            get({
                let cf = cf.clone();
                move |UrlPath((_a, id)): UrlPath<(String, String)>| async move {
                    match cf.lock().unwrap().tunnels.iter().find(|t| t["id"] == id.as_str()) {
                        Some(t) => cf_ok(t.clone()),
                        None => cf_error(StatusCode::NOT_FOUND, 1003, "Tunnel not found"),
                    }
                }
            }),
        )
        .route(
            "/accounts/{account}/cfd_tunnel/{id}/configurations",
            put({
                let cf = cf.clone();
                move |UrlPath((_a, id)): UrlPath<(String, String)>, Json(body): Json<Value>| async move {
                    cf.lock().unwrap().configs.push((id, body));
                    cf_ok(json!({}))
                }
            }),
        )
        .route(
            "/zones/{zone}/dns_records",
            get({
                let cf = cf.clone();
                move |UrlPath(zone): UrlPath<String>, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                    let name = q.get("name.exact").cloned().unwrap_or_default();
                    let found: Vec<Value> = cf.lock().unwrap().dns.iter()
                        .filter(|r| r["zone"] == zone.as_str() && r["name"] == name.as_str()).cloned().collect();
                    cf_ok(json!(found))
                }
            })
            .post({
                let cf = cf.clone();
                move |UrlPath(zone): UrlPath<String>, Json(body): Json<Value>| async move {
                    let mut cf = cf.lock().unwrap();
                    let id = format!("rec-{}", cf.dns.len() + 1);
                    let mut record = body.clone();
                    record["id"] = json!(id);
                    record["zone"] = json!(zone);
                    cf.dns.push(record.clone());
                    cf_ok(record)
                }
            }),
        )
        .route(
            "/zones/{zone}/dns_records/{id}",
            delete({
                let cf = cf.clone();
                move |UrlPath((_z, id)): UrlPath<(String, String)>| async move {
                    let mut cf = cf.lock().unwrap();
                    cf.dns.retain(|r| r["id"] != id.as_str());
                    cf.deleted_dns.push(id.clone());
                    cf_ok(json!({ "id": id }))
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

/// The rehearsal room's /health: ready, and live (OBS pushing) as the test sets it.
async fn spawn_room_health(live: Arc<Mutex<bool>>) -> u16 {
    let router = Router::new().route(
        "/health",
        get(move || {
            let live = *live.lock().unwrap();
            async move {
                Json(json!({ "ready": true, "live": live, "realtime": false, "paired": true }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    port
}

/// A cloudflared that says it connected, writes the token it was given, and stays up.
fn fake_cloudflared(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("cloudflared");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$TUNNEL_TOKEN $*\" > {}\necho 'INF Registered tunnel connection connIndex=0' >&2\nexec sleep 300\n",
            dir.join("cloudflared.args").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

const ROOM: &str = "0123456789abcdef0123456789abcdef";

struct Live {
    _dir: TempDir,
    dir: std::path::PathBuf,
    app: Router,
    cf: Cf,
    live: Arc<Mutex<bool>>,
}

async fn live_setup(with_room: bool, token: &str, idle_secs: u64) -> Live {
    let dir = TempDir::new().unwrap();
    let paths = init_isolated_repo(dir.path());
    if with_room {
        let room = paths.repo_root.join("data/rehearsal");
        fs::create_dir_all(&room).unwrap();
        fs::write(
            room.join("local.yml"),
            json!({ "rtmpAddress": "127.0.0.1:1935" }).to_string(),
        )
        .unwrap();
        fs::write(
            room.join("keys.json"),
            json!({ "setup": ROOM, "room": ROOM, "key": ROOM }).to_string(),
        )
        .unwrap();
    }
    let cf: Cf = Arc::default();
    let live = Arc::new(Mutex::new(true));
    let mut config = AppConfig::default_for_tests(&paths);
    config.cloudflare_api = spawn_stateful_cloudflare(cf.clone()).await;
    config.cloudflared_bin = fake_cloudflared(dir.path()).display().to_string();
    config.rehearsal_port = spawn_room_health(live.clone()).await;
    config.public_idle_secs = idle_secs;
    let state = AppState::new(config, paths).unwrap();
    let app = build_app(state);
    if !token.is_empty() {
        request(
            &app,
            Method::POST,
            "/api/settings",
            Some(json!({ "keys": { "cloudflare": token } })),
        )
        .await;
    }
    Live {
        dir: dir.path().to_path_buf(),
        _dir: dir,
        app,
        cf,
        live,
    }
}

/// As the stream page sends it: from this machine, no other site's Origin.
async fn local(app: &Router, method: Method, uri: &str, payload: Option<Value>) -> Value {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:18230");
    if payload.is_some() {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    let body = payload
        .map(|p| Body::from(p.to_string()))
        .unwrap_or_else(Body::empty);
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    serde_json::from_slice(&to_bytes(res.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

async fn start(app: &Router, sub: &str, zone: &str) -> Value {
    local(
        app,
        Method::POST,
        "/api/stream/public/start",
        Some(json!({ "sub": sub, "zone": zone })),
    )
    .await
}

#[tokio::test]
async fn public_live_needs_the_rehearsal_room_and_a_token() {
    let no_room = live_setup(false, "good", 600).await;
    let refused = start(&no_room.app, "live", "z1").await;
    assert_eq!(refused["code"], -1);
    assert!(refused["msg"].as_str().unwrap().contains("本机试播"));

    let no_token = live_setup(true, "", 600).await;
    let refused = start(&no_token.app, "live", "z1").await;
    assert_eq!(refused["code"], -1);
    assert!(
        refused["msg"]
            .as_str()
            .unwrap()
            .contains("Cloudflare API token")
    );
    assert!(
        no_token.cf.lock().unwrap().tunnels.is_empty(),
        "nothing is created before the checks pass"
    );
}

#[tokio::test]
async fn public_live_opens_the_room_on_the_chosen_domain() {
    let t = live_setup(true, "good", 600).await;
    let started = start(&t.app, "live", "z1").await;
    assert_eq!(started["code"], 0, "{started}");
    assert_eq!(
        started["data"]["url"],
        format!("https://live.example.com/r/{ROOM}/")
    );
    assert_eq!(started["data"]["running"], true);
    {
        let cf = t.cf.lock().unwrap();
        assert_eq!(cf.tunnels.len(), 1);
        let (_, config) = cf.configs.last().unwrap();
        assert_eq!(
            config["config"]["ingress"],
            json!([
                { "hostname": "live.example.com", "service": "http://127.0.0.1:18256" },
                { "service": "http_status:404" }
            ]),
            "only the room's public entrance is reachable"
        );
        let record = &cf.dns[0];
        assert_eq!(record["type"], "CNAME");
        assert_eq!(record["name"], "live.example.com");
        assert_eq!(record["content"], "tun-1.cfargotunnel.com");
        assert_eq!(record["proxied"], true);
    }
    let args = fs::read_to_string(t.dir.join("cloudflared.args")).unwrap();
    assert!(
        args.starts_with("secret-tun-1 "),
        "the tunnel token goes in the environment: {args}"
    );
    assert!(!args.contains("--token"), "never on the command line");
    {
        use std::os::unix::fs::PermissionsExt;
        let saved = t.dir.join("data/tunnel.json");
        assert_eq!(
            fs::metadata(&saved).unwrap().permissions().mode() & 0o777,
            0o600,
            "it holds the tunnel token"
        );
    }

    let status = local(&t.app, Method::GET, "/api/stream/public", None).await;
    assert_eq!(status["data"]["running"], true);
    assert_eq!(status["data"]["hostname"], "live.example.com");

    let stopped = local(
        &t.app,
        Method::POST,
        "/api/stream/public/stop",
        Some(json!({})),
    )
    .await;
    assert_eq!(stopped["data"]["running"], false);
}

#[tokio::test]
async fn a_new_name_reuses_the_tunnel_and_removes_the_old_record() {
    let t = live_setup(true, "good", 600).await;
    assert_eq!(start(&t.app, "live", "z1").await["code"], 0);
    local(
        &t.app,
        Method::POST,
        "/api/stream/public/stop",
        Some(json!({})),
    )
    .await;
    let again = start(&t.app, "show", "z2").await;
    assert_eq!(
        again["data"]["url"],
        format!("https://show.show.cn/r/{ROOM}/")
    );
    let cf = t.cf.lock().unwrap();
    assert_eq!(cf.tunnels.len(), 1, "the same tunnel");
    assert_eq!(cf.deleted_dns, ["rec-1"], "the old name's record is gone");
    assert_eq!(cf.dns.len(), 1);
    assert_eq!(cf.dns[0]["name"], "show.show.cn");
}

#[tokio::test]
async fn a_name_already_in_use_is_not_overwritten() {
    let t = live_setup(true, "good", 600).await;
    t.cf.lock().unwrap().dns.push(json!({
        "id": "mine", "zone": "z1", "type": "A", "name": "www.example.com", "content": "198.51.100.4"
    }));
    let refused = start(&t.app, "www", "z1").await;
    assert_eq!(refused["code"], -1);
    assert!(refused["msg"].as_str().unwrap().contains("www.example.com"));
    let cf = t.cf.lock().unwrap();
    assert_eq!(cf.dns.len(), 1);
    assert_eq!(cf.dns[0]["content"], "198.51.100.4");
}

#[tokio::test]
async fn only_a_plain_subdomain_is_accepted() {
    let t = live_setup(true, "good", 600).await;
    for bad in ["", "a.b", "-live", "live-", "Live!", &"x".repeat(64)] {
        let refused = start(&t.app, bad, "z1").await;
        assert_eq!(refused["code"], -1, "{bad:?}");
    }
    assert_eq!(
        start(&t.app, "live", "nope").await["code"],
        -1,
        "a domain the token cannot use"
    );
}

#[tokio::test]
async fn public_live_closes_itself_after_obs_stops_pushing() {
    let t = live_setup(true, "good", 1).await;
    assert_eq!(start(&t.app, "live", "z1").await["code"], 0);
    *t.live.lock().unwrap() = false;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let status = local(&t.app, Method::GET, "/api/stream/public", None).await;
    assert_eq!(status["data"]["running"], false);
    assert!(
        status["data"]["last_error"]
            .as_str()
            .unwrap()
            .contains("断流")
    );
}

#[tokio::test]
async fn another_site_cannot_start_it() {
    let t = live_setup(true, "good", 600).await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/stream/public/start")
        .header(header::HOST, "127.0.0.1:18230")
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "sub": "live", "zone": "z1" }).to_string(),
        ))
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(t.cf.lock().unwrap().tunnels.is_empty());
}
