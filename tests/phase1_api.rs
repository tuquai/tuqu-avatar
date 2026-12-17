use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use digital_avatar_rust::build_app;
use digital_avatar_rust::config::{AppConfig, CliArgs, Paths};
use digital_avatar_rust::data::phrases::audio_hash_filename;
use digital_avatar_rust::session::{AvatarSession, SessionOpt};
use digital_avatar_rust::state::AppState;

const MOODS_JSON: &str = r##"{
  "moods": {
    "neutral": {
      "label": "平静",
      "kind": "idle",
      "weight": 3,
      "color": "#8b948a",
      "describe": "平静",
      "fallback": [],
      "prompts": ["自然呼吸"]
    },
    "happy": {
      "label": "开心",
      "kind": "speech",
      "color": "#c6f432",
      "describe": "开心",
      "fallback": [],
      "prompts": ["开心微笑"]
    },
    "wave": {
      "label": "挥手",
      "kind": "action",
      "color": "#7dd3fc",
      "describe": "挥手",
      "fallback": [],
      "prompts": ["向镜头挥手"]
    }
  }
}"##;

fn make_tiny_png() -> Vec<u8> {
    let mut buf = Vec::new();
    let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([255, 0, 0, 255]));
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .unwrap();
    buf
}

fn make_tiny_jpeg() -> Vec<u8> {
    let mut buf = Vec::new();
    let img = image::RgbImage::from_pixel(4, 3, image::Rgb([0, 255, 0]));
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Jpeg)
        .unwrap();
    buf
}

fn setup_fixture() -> (TempDir, Arc<AppState>, Router) {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    let paths = Paths::from_repo_root_isolated(root.clone());

    fs::create_dir_all(&paths.web_dir).unwrap();
    fs::write(paths.web_dir.join("console.html"), "<html>console</html>").unwrap();
    fs::create_dir_all(&paths.tools_dir).unwrap();

    fs::create_dir_all(paths.moods_json.parent().unwrap()).unwrap();
    fs::write(&paths.moods_json, MOODS_JSON).unwrap();

    // Motion workspace for test_avatar (clips written before avatar clips.json)
    let motion_av = paths.motion_dir.join("test_avatar");
    fs::create_dir_all(motion_av.join("clips")).unwrap();
    fs::create_dir_all(motion_av.join("photos")).unwrap();
    fs::write(motion_av.join("clips/neutral_1.mp4"), b"mp4-neutral").unwrap();
    fs::write(motion_av.join("clips/happy_1.mp4"), b"mp4-happy").unwrap();
    fs::write(motion_av.join("clips/wave_1.mp4"), b"mp4-wave").unwrap();
    fs::write(motion_av.join("source.png"), make_tiny_png()).unwrap();
    fs::write(motion_av.join("candidate_0.png"), make_tiny_png()).unwrap();
    fs::write(
        motion_av.join("photos/photo-20261129-001.png"),
        make_tiny_png(),
    )
    .unwrap();
    fs::write(
        motion_av.join("pack.json"),
        serde_json::to_string_pretty(&json!({
            "counts": { "neutral": 1, "happy": 1, "wave": 1 },
            "prompts": {},
            "made": {},
            "use": { "neutral": "both", "happy": "speech", "wave": "action" },
            "links": {},
            "plans": {}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        motion_av.join("design.json"),
        serde_json::to_string_pretty(&json!({
            "persona": { "name": "测试主播", "fillers": ["嗯嗯"] },
            "description": "desc"
        }))
        .unwrap(),
    )
    .unwrap();

    // Ready avatar "test_avatar" with full_imgs, clips.json, persona.json
    let av_dir = paths.avatars_dir.join("test_avatar");
    fs::create_dir_all(av_dir.join("full_imgs")).unwrap();
    fs::write(av_dir.join("ditto_source.pkl"), b"dummy-ditto").unwrap();
    fs::write(av_dir.join("full_imgs/00000000.png"), make_tiny_png()).unwrap();
    fs::write(
        av_dir.join("persona.json"),
        serde_json::to_string_pretty(&json!({
            "name": "测试主播",
            "intro": "测试简介",
            "system_prompt": "你是测试主播。",
            "voice_id": "v1",
            "fillers": ["嗯嗯"],
            "idle_topics": ["天气"]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        av_dir.join("clips.json"),
        serde_json::to_string_pretty(&json!([
            { "name": "neutral_1", "emotion": "neutral", "start": 0, "end": 10, "idle": true, "speech": true },
            { "name": "happy_1", "emotion": "happy", "start": 10, "end": 20, "idle": false, "speech": true },
            { "name": "wave_1", "emotion": "wave", "start": 20, "end": 30, "idle": false, "speech": false }
        ]))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        av_dir.join("avator_info.json"),
        serde_json::to_string(&json!({
            "avatar_id": "test_avatar",
            "video_path": paths.motion_dir.join("test_avatar").join("seq.mp4").to_string_lossy()
        }))
        .unwrap(),
    )
    .unwrap();

    // Plain avatar (no clips.json, no motion/<id>/clips) for adopt test
    let plain_dir = paths.avatars_dir.join("plain_av");
    fs::create_dir_all(plain_dir.join("full_imgs")).unwrap();
    fs::write(plain_dir.join("full_imgs/00000000.png"), make_tiny_png()).unwrap();

    // Role directory "hero_role"
    let role_dir = paths.avatars_dir.join("hero_role");
    fs::create_dir_all(&role_dir).unwrap();
    fs::write(
        role_dir.join("persona.json"),
        serde_json::to_string_pretty(&json!({
            "name": "林冲",
            "intro": "豹子头",
            "system_prompt": "你是林冲。",
            "immersed": true,
            "fillers": ["嗯……"],
            "idle_topics": ["枪法"]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        role_dir.join("archive.json"),
        serde_json::to_string_pretty(&json!({
            "work": "水浒传",
            "moment": "风雪山神庙"
        }))
        .unwrap(),
    )
    .unwrap();

    let cfg = AppConfig::default_for_tests(&paths);
    let state = AppState::new(cfg, paths).unwrap();
    let app = build_app(state.clone());
    (dir, state, app)
}

async fn send_req(
    app: &Router,
    method: Method,
    uri: &str,
    body: Body,
    content_type: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let req = builder.body(body).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = to_bytes(res.into_body(), 10 * 1024 * 1024).await.unwrap();
    (status, headers, bytes.to_vec())
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    let (status, _, bytes) = send_req(app, Method::GET, uri, Body::empty(), None).await;
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

async fn post_json(app: &Router, uri: &str, payload: Value) -> (StatusCode, Value) {
    let (status, _, bytes) = send_req(
        app,
        Method::POST,
        uri,
        Body::from(payload.to_string()),
        Some("application/json"),
    )
    .await;
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn v01_root_static_admin_and_tls() {
    let (dir, state, app) = setup_fixture();

    // A1: GET / -> 302 -> /console.html
    let (status, headers, _) = send_req(&app, Method::GET, "/", Body::empty(), None).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/console.html");

    // A2: GET /console.html -> 200, Cache-Control: no-cache, CORS
    let (status, headers, bytes) =
        send_req(&app, Method::GET, "/console.html", Body::empty(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-cache");
    assert_eq!(
        headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "*"
    );
    assert_eq!(bytes, b"<html>console</html>");

    // A3: GET /api/admin/config
    let (status, body) = get_json(&app, "/api/admin/config").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["code"], 0);
    assert_eq!(body["data"]["config"]["listenport"], 18230);
    assert_eq!(body["data"]["config"]["avatar_id"], "test_avatar");
    assert_eq!(body["data"]["config"]["max_session"], 1);

    // A4: GET /api/admin/sessions
    let (status, body) = get_json(&app, "/api/admin/sessions").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["code"], 0);
    assert!(body["data"]["sessions"].is_array());

    // A5: GET /tls/cert.crt -> 404 when off, 200 + x509 headers when configured
    let (status, _, _) = send_req(&app, Method::GET, "/tls/cert.crt", Body::empty(), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let cert_path = dir.path().join("cert.pem");
    fs::write(
        &cert_path,
        "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    state.config.lock().unwrap().tls_cert = cert_path.to_string_lossy().to_string();

    let (status, headers, bytes) =
        send_req(&app, Method::GET, "/tls/cert.crt", Body::empty(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/x-x509-ca-cert"
    );
    assert!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("filename=\"digital-talking.crt\"")
    );
    let cert_str = String::from_utf8(bytes).unwrap();
    assert!(cert_str.starts_with("-----BEGIN CERTIFICATE-----"));
    assert!(!cert_str.contains("PRIVATE KEY"));
}

#[tokio::test]
async fn v02_settings_validation_persistence_and_masking() {
    let (_dir, state, app) = setup_fixture();

    let (status, body) = get_json(&app, "/api/settings").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["code"], 0);
    assert!(body["data"].get("keys").is_some());
    assert!(body["data"].get("roles").is_some());
    assert!(body["data"].get("providers").is_some());
    assert!(body["data"].get("base_urls").is_some());

    // Invalid vision role (deepseek does not support vision) -> code -1, file not created
    let (_, bad) = post_json(
        &app,
        "/api/settings",
        json!({"roles": {"vision": {"provider": "deepseek", "model": "deepseek-flash"}}}),
    )
    .await;
    assert_eq!(bad["code"], -1);
    assert!(!state.paths.settings_file.exists());

    // Valid update -> 0600 file perms & masked key in GET
    let (_, ok) = post_json(
        &app,
        "/api/settings",
        json!({
            "keys": { "deepseek": "sk-1234567890abcdef" },
            "roles": { "chat": { "provider": "deepseek", "model": "deepseek-chat", "thinking": "high" } }
        }),
    )
    .await;
    assert_eq!(ok["code"], 0);
    assert_eq!(ok["data"]["keys"]["deepseek"]["set"], true);
    assert_eq!(ok["data"]["keys"]["deepseek"]["masked"], "sk-…cdef");
    assert_eq!(ok["data"]["keys"]["deepseek"]["from"], "settings");
    assert_eq!(ok["data"]["roles"]["chat"]["model"], "deepseek-chat");

    let mode = fs::metadata(&state.paths.settings_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn v03_console_status_actions_phrases_and_fillers() {
    let (_dir, state, app) = setup_fixture();

    let (_, st) = get_json(&app, "/api/console/status").await;
    assert_eq!(st["code"], 0);
    assert_eq!(st["data"]["default_avatar"], "test_avatar");
    assert!(st["data"]["avatars"].as_array().unwrap().contains(&json!("test_avatar")));
    assert!(st["data"]["avatar_actions"]["test_avatar"].is_array());
    assert!(st["data"]["engines"]["voxcpm2"].is_object());

    // Actions CRUD (D9, D10, D11)
    let (_, acts) = get_json(&app, "/api/console/actions").await;
    assert_eq!(acts["code"], 0);
    assert!(acts["data"]["labels"]["wave"].is_string());

    let (status, _) = post_json(
        &app,
        "/api/console/actions",
        json!({"label": "测试招手", "prompt": "轻轻挥手打招呼"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::METHOD_NOT_ALLOWED,
        "actions are added in the studio now"
    );

    // Phrases CRUD (D4, D5, D6)
    let (_, ph_add) = post_json(
        &app,
        "/api/console/phrases",
        json!({"avatar": "test_avatar", "text": "欢迎测试新朋友。"}),
    )
    .await;
    assert_eq!(ph_add["code"], 0);
    assert_eq!(ph_add["data"]["added"].as_array().unwrap().len(), 1);

    let (_, ph_get) = get_json(
        &app,
        "/api/console/phrases?avatar=test_avatar&engine=voxcpm2&voice_id=",
    )
    .await;
    assert_eq!(ph_get["code"], 0);
    assert!(
        ph_get["data"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["text"] == "欢迎测试新朋友。")
    );

    let (_, ph_del) = post_json(
        &app,
        "/api/console/phrases/delete",
        json!({"avatar": "test_avatar", "text": "欢迎测试新朋友。"}),
    )
    .await;
    assert_eq!(ph_del["code"], 0);

    // Fillers (D8) + cache cleanup
    let filler_cache = state
        .paths
        .fillers_dir
        .join("v1")
        .join(audio_hash_filename("嗯嗯"));
    fs::create_dir_all(filler_cache.parent().unwrap()).unwrap();
    fs::write(&filler_cache, b"fake-npy").unwrap();

    let (_, fil_ok) = post_json(
        &app,
        "/api/console/fillers",
        json!({"avatar": "test_avatar", "fillers": ["好的呢", "好的呢", "马上看"]}),
    )
    .await;
    assert_eq!(fil_ok["code"], 0);
    assert_eq!(fil_ok["data"]["fillers"], json!(["好的呢", "马上看"]));
    assert!(!filler_cache.exists());

    // Over 8 fillers -> code -1
    let (_, fil_bad) = post_json(
        &app,
        "/api/console/fillers",
        json!({"avatar": "test_avatar", "fillers": ["1","2","3","4","5","6","7","8","9"]}),
    )
    .await;
    assert_eq!(fil_bad["code"], -1);
}

#[tokio::test]
async fn v04_roles_and_live_hosts() {
    let (_dir, _state, app) = setup_fixture();

    let (_, cr) = get_json(&app, "/api/console/roles").await;
    assert_eq!(cr["code"], 0);
    assert_eq!(cr["data"]["roles"][0]["id"], "hero_role");

    let (_, rl) = get_json(&app, "/api/roles").await;
    assert_eq!(rl["code"], 0);
    assert_eq!(rl["data"]["roles"][0]["id"], "hero_role");

    let (_, rj) = get_json(&app, "/api/roles/job").await;
    assert_eq!(rj["code"], 0);
    assert!(rj["data"]["job"].is_object());

    let (_, rd) = get_json(&app, "/api/roles/hero_role").await;
    assert_eq!(rd["code"], 0);
    assert_eq!(rd["data"]["archive"]["work"], "水浒传");
    assert_eq!(rd["data"]["system_prompt"], "你是林冲。");

    let (_, rmiss) = get_json(&app, "/api/roles/nonexistent_role_id").await;
    assert_eq!(rmiss["code"], -1);

    // Publish live host (D20, D21, D22, F1, F2)
    let (_, pub_ok) = post_json(
        &app,
        "/api/console/live_hosts",
        json!({
            "avatar": "test_avatar",
            "name": "回归测试主播",
            "intro": "自动化校验",
            "system_prompt": "你是测试主播。"
        }),
    )
    .await;
    assert_eq!(pub_ok["code"], 0);
    let hid = pub_ok["data"]["host"]["id"].as_str().unwrap().to_string();

    // Empty name -> -1
    let (_, pub_bad) = post_json(
        &app,
        "/api/console/live_hosts",
        json!({"avatar": "test_avatar", "name": "", "system_prompt": "x"}),
    )
    .await;
    assert_eq!(pub_bad["code"], -1);

    let (_, viewer_hosts) = get_json(&app, "/api/live/hosts").await;
    assert_eq!(viewer_hosts["code"], 0);
    let cover_url = viewer_hosts["data"]["hosts"][0]["cover"].as_str().unwrap();

    let (status, headers, bytes) =
        send_req(&app, Method::GET, cover_url, Body::empty(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("max-age=3600")
    );
    assert!(!bytes.is_empty());

    let (_, del) =
        post_json(&app, "/api/console/live_hosts/delete", json!({"id": hid})).await;
    assert_eq!(del["code"], 0);
}

#[tokio::test]
async fn v05_attachments_upload_download_and_validation() {
    let (_dir, state, app) = setup_fixture();

    // Publish host and create active session
    let (_, pub_ok) = post_json(
        &app,
        "/api/console/live_hosts",
        json!({
            "avatar": "test_avatar",
            "name": "附件主播",
            "system_prompt": "hello"
        }),
    )
    .await;
    let hid = pub_ok["data"]["host"]["id"].as_str().unwrap().to_string();
    let sid = state
        .sessions
        .create_session(SessionOpt::from_config(
            &state.config_snapshot(),
            "sess-att",
            Some("test_avatar".into()),
        ))
        .unwrap();

    let boundary = "----TESTBOUNDARY";
    let make_multipart = |filename: &str, content: &[u8]| -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        body
    };

    let ct = format!("multipart/form-data; boundary={boundary}");
    let uri = format!("/api/live/attach?sessionid={sid}&host={hid}");

    // UTF-8 text file
    let txt_payload = b"hello rust backend attachment";
    let (status, _, bytes) = send_req(
        &app,
        Method::POST,
        &uri,
        Body::from(make_multipart("note.txt", txt_payload)),
        Some(&ct),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["code"], 0);
    assert_eq!(val["data"]["kind"], "file");
    let att_url = val["data"]["url"].as_str().unwrap();

    let (dl_status, _, dl_bytes) =
        send_req(&app, Method::GET, att_url, Body::empty(), None).await;
    assert_eq!(dl_status, StatusCode::OK);
    assert_eq!(dl_bytes, txt_payload);

    // PNG image
    let png = make_tiny_png();
    let (_, _, bytes) = send_req(
        &app,
        Method::POST,
        &uri,
        Body::from(make_multipart("pic.png", &png)),
        Some(&ct),
    )
    .await;
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["code"], 0);
    assert_eq!(val["data"]["kind"], "image");
    assert_eq!(val["data"]["width"], 4);
    assert_eq!(val["data"]["height"], 3);

    // Reject .doc
    let (_, _, bytes) = send_req(
        &app,
        Method::POST,
        &uri,
        Body::from(make_multipart("old.doc", b"binary")),
        Some(&ct),
    )
    .await;
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["code"], -1);
    assert!(val["msg"].as_str().unwrap().contains(".docx"));
}

#[tokio::test]
async fn v06_vision_frames_rate_limit_and_stats() {
    let (_dir, _state, app) = setup_fixture();

    // Non-JPEG -> 415
    let (status, _, _) = send_req(
        &app,
        Method::POST,
        "/api/vision/frame?client=c1",
        Body::from("not-a-jpeg"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Valid JPEG -> 200 {frames: 1}
    let jpeg = make_tiny_jpeg();
    let (status, _, bytes) = send_req(
        &app,
        Method::POST,
        "/api/vision/frame?client=c1",
        Body::from(jpeg.clone()),
        Some("image/jpeg"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["code"], 0);
    assert_eq!(val["data"]["frames"], 1);

    // Immediate second JPEG -> 429
    let (status, _, _) = send_req(
        &app,
        Method::POST,
        "/api/vision/frame?client=c1",
        Body::from(jpeg.clone()),
        Some("image/jpeg"),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // GET latest -> 200 image/jpeg
    let (status, headers, got) = send_req(
        &app,
        Method::GET,
        "/api/vision/latest?client=c1",
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
    assert_eq!(got, jpeg);

    // Stop & stats
    let (status, stop_val) = post_json(&app, "/api/vision/stop", json!({"client": "c1"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stop_val["code"], 0);

    let (_, stats) = get_json(&app, "/api/vision/stats").await;
    assert_eq!(stats["code"], 0);
    assert_eq!(stats["data"]["max_frame"], 204800);
}

#[tokio::test]
async fn v07_integrations_crud_and_masking() {
    let (_dir, state, app) = setup_fixture();

    let (_, init) = get_json(&app, "/api/integrations").await;
    assert_eq!(init["code"], 0);
    assert!(init["data"]["skills"].is_array());

    // POST skill with secret token
    let (_, added) = post_json(
        &app,
        "/api/integrations/skill",
        json!({
            "name": "demo_skill",
            "type": "http",
            "url": "https://example.com/hook?api_key=supersecret123456",
            "token": "tok-1234567890abcd",
            "description": "demo"
        }),
    )
    .await;
    assert_eq!(added["code"], 0);
    let skill = &added["data"]["skills"][0];
    assert_eq!(skill["name"], "demo_skill");
    assert_eq!(skill["token_set"], true);
    assert_eq!(skill["token_masked"], "tok…abcd");
    assert!(!skill["url"].as_str().unwrap().contains("supersecret123456"));

    let mode = fs::metadata(&state.paths.integrations_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    // PATCH
    let (status, _, bytes) = send_req(
        &app,
        Method::PATCH,
        "/api/integrations/skill/demo_skill",
        Body::from(json!({"enabled": false, "timeout": 15}).to_string()),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(patched["code"], 0);
    assert_eq!(patched["data"]["skills"][0]["enabled"], false);

    // DELETE
    let (status, _, bytes) = send_req(
        &app,
        Method::DELETE,
        "/api/integrations/skill/demo_skill",
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let deleted: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(deleted["code"], 0);
    assert!(deleted["data"]["skills"].as_array().unwrap().is_empty());
}


#[tokio::test]
async fn v09_and_v09b_session_errors_and_active_controls() {
    let (_dir, state, app) = setup_fixture();

    // V-09: missing session errors
    for ep in [
        "/human",
        "/interrupt_talk",
        "/set_audiotype",
        "/record",
        "/is_speaking",
        "/api/console/action",
        "/api/console/action/random",
        "/api/console/idle_chat",
        "/api/console/role",
    ] {
        let (_, v) = post_json(&app, ep, json!({"sessionid": "nonexistent"})).await;
        assert_eq!(v["code"], -1, "endpoint {ep} should return code -1");
    }
    let (_, cl) = get_json(&app, "/api/console/chatlog?sessionid=nonexistent").await;
    assert_eq!(cl["code"], -1);
    let (_, sse) = get_json(&app, "/sse?sessionid=nonexistent").await;
    assert_eq!(sse["code"], -1);
    let (_, end) = post_json(&app, "/api/live/end", json!({"sessionid": "nonexistent"})).await;
    assert_eq!(end["code"], 0);

    // V-09b: active session controls
    let opt = SessionOpt::from_config(&state.config_snapshot(), "active-1", None);
    let session = AvatarSession::new(opt);
    state.sessions.add_session(Some("active-1".into()), session.clone());

    let (_, spk) = post_json(&app, "/is_speaking", json!({"sessionid": "active-1"})).await;
    assert_eq!(spk["code"], 0);
    assert_eq!(spk["data"], false);

    let (_, at) = post_json(
        &app,
        "/set_audiotype",
        json!({"sessionid": "active-1", "audiotype": 2}),
    )
    .await;
    assert_eq!(at["code"], 0);
    assert_eq!(session.custom_state(), json!(2));

    let (_, rset) = post_json(
        &app,
        "/api/console/role",
        json!({"sessionid": "active-1", "role": "hero_role"}),
    )
    .await;
    assert_eq!(rset["code"], 0);
    assert_eq!(rset["data"]["role"]["id"], "hero_role");

    let (_, rbad) = post_json(
        &app,
        "/api/console/role",
        json!({"sessionid": "active-1", "role": "nonexistent_role"}),
    )
    .await;
    assert_eq!(rbad["code"], -1);

    let (_, rclr) = post_json(
        &app,
        "/api/console/role",
        json!({"sessionid": "active-1", "role": null}),
    )
    .await;
    assert_eq!(rclr["code"], 0);
    assert!(rclr["data"]["role"].is_null());

    // Record file download (B9)
    let (status, _, _) = send_req(
        &app,
        Method::GET,
        "/record/nonexistent_rec",
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    fs::create_dir_all(&state.paths.record_dir).unwrap();
    fs::write(state.paths.record_dir.join("active-1.mp4"), b"fake-rec").unwrap();
    let (status, _, bytes) =
        send_req(&app, Method::GET, "/record/active-1", Body::empty(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"fake-rec");

    // Photo & read_video downloads (D16, D17)
    let (status, _, _) = send_req(
        &app,
        Method::GET,
        "/api/console/photo/test_avatar/photo-20261129-001.png",
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    fs::create_dir_all(&state.paths.read_videos_dir).unwrap();
    let rvid = "0123456789abcdef01234567";
    fs::write(
        state.paths.read_videos_dir.join(format!("{rvid}.mp4")),
        b"fake-read-mp4",
    )
    .unwrap();
    let (status, headers, bytes) = send_req(
        &app,
        Method::GET,
        &format!("/api/console/read_video/{rvid}"),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("attachment; filename=read-")
    );
    assert_eq!(bytes, b"fake-read-mp4");

    // End session releases slot
    let (_, end) = post_json(&app, "/api/live/end", json!({"sessionid": "active-1"})).await;
    assert_eq!(end["code"], 0);
    assert!(!state.sessions.has_session("active-1"));
}

#[test]
fn config_cli_yaml_precedence() {
    let dir = TempDir::new().unwrap();
    let paths = Paths::from_repo_root_isolated(dir.path().to_path_buf());
    let yaml_path = dir.path().join("custom.yaml");
    fs::write(
        &yaml_path,
        "listenport: 9090\nmax-session: 3\nvideo_preset: ultrafast\n",
    )
    .unwrap();

    let cli = CliArgs {
        config: yaml_path.to_string_lossy().to_string(),
        repo_dir: Some(dir.path().to_path_buf()),
        fps: None,
        l: None,
        m: None,
        r: None,
        model: None,
        avatar_id: None,
        batch_size: None,
        motion_return_speed: None,
        motion_transition: None,
        motion_transition_frames: None,
        customvideo_config: None,
        tts: None,
        ref_file: None,
        ref_text: None,
        transport: None,
        stun: None,
        max_session: Some(5), // CLI overrides YAML
        video_kbps: None,
        video_kbps_max: None,
        video_preset: None,
        host: Some("0.0.0.0".into()),
        listenport: None, // YAML value 9090 wins
        https_port: None,
        tls_cert: None,
        tls_key: None,
    };

    let cfg = AppConfig::from_cli_and_paths(&cli, &paths).unwrap();
    assert_eq!(cfg.listenport, 9090);
    assert_eq!(cfg.max_session, 5);
    assert_eq!(cfg.video_preset, "ultrafast");
    assert_eq!(cfg.host, "0.0.0.0");
    assert!(Path::new(&cfg.config).is_file());
}


#[tokio::test]
async fn studio_is_online_only() {
    let (_dir, _state, app) = setup_fixture();
    for path in ["/studio", "/studio/"] {
        let (status, headers, _) = send_req(&app, Method::GET, path, Body::empty(), None).await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(headers[header::LOCATION], "https://tuqu.ai/avatar/studio");
    }
    let (status, _, _) = send_req(&app, Method::GET, "/studio/api/presets", Body::empty(), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
