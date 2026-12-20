//! Integration tests for host runtime mode (`api` / `pi`), Pi settings persistence,
//! actual host dialogue routing (`/api/live/chat`, `/human`), next-turn switching,
//! and Pi failure fallback observability (SSE status + structured logs).

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{Method, Request, StatusCode, header},
    routing::post,
};
use digital_avatar_rust::{
    build_app,
    claw::{
        client::PiHarness,
        pi_client::{PiRoleConfig, PiRolePool, PiRolePoolConfig, SystemPromptMode},
        pi_extensions, pi_workspace, workspace,
    },
    config::{AppConfig, Paths},
    data::live_hosts::LiveHost,
    services::voxcpm::{self, write_npy_f32},
    session::SessionOpt,
    state::AppState,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

#[derive(Clone)]
struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogWriter {
    type Writer = LogBufGuard;

    fn make_writer(&'a self) -> Self::Writer {
        LogBufGuard(Arc::clone(&self.0))
    }
}

struct LogBufGuard(Arc<Mutex<Vec<u8>>>);

impl Write for LogBufGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn log_buffer() -> &'static Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(SharedLogWriter(Arc::clone(&buf)))
            .try_init();
        buf
    })
}

fn take_logs_from(offset: usize) -> String {
    let guard = log_buffer().lock().unwrap();
    String::from_utf8_lossy(&guard[offset.min(guard.len())..]).into_owned()
}

fn log_offset() -> usize {
    log_buffer().lock().unwrap().len()
}

fn make_tiny_png() -> Vec<u8> {
    let mut buf = Vec::new();
    let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([255, 0, 0, 255]));
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .unwrap();
    buf
}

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

    let av_dir = paths.avatars_dir.join("test_host");
    fs::create_dir_all(av_dir.join("full_imgs")).unwrap();
    fs::write(av_dir.join("ditto_source.pkl"), b"dummy").unwrap();
    fs::write(av_dir.join("full_imgs/00000000.png"), make_tiny_png()).unwrap();
    fs::write(
        av_dir.join("persona.json"),
        json!({
            "name": "测试主播",
            "intro": "温柔的直播间主播",
            "system_prompt": "你是测试主播，用简短口语回答观众。"
        })
        .to_string(),
    )
    .unwrap();
    paths
}

struct MockUpstream {
    api_base: String,
    api_calls: Arc<AtomicUsize>,
}

async fn spawn_mock_api() -> MockUpstream {
    let api_calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(calls): State<Arc<AtomicUsize>>, Json(_body): Json<Value>| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "choices": [{"message": {"content": "provider reply"}}]
                    }))
                },
            ),
        )
        .with_state(Arc::clone(&api_calls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    MockUpstream {
        api_base,
        api_calls,
    }
}

struct TestEnv {
    _dir: TempDir,
    paths: Paths,
    state: Arc<AppState>,
    app: Router,
    host: LiveHost,
    api_calls: Arc<AtomicUsize>,
    pi_spawns: Arc<Mutex<Vec<String>>>,
}

impl TestEnv {
    async fn new(strict: bool, write_legacy_settings_only: bool) -> Self {
        let _ = log_buffer();
        let dir = TempDir::new().unwrap();
        let paths = init_isolated_repo(dir.path());
        let upstream = spawn_mock_api().await;

        fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        // Legacy settings file with NO host_mode and NO pi section.
        let legacy_json = json!({
            "keys": { "openai": "sk-test-key-1234567890" },
            "base_urls": { "openai": upstream.api_base },
            "roles": {
                "chat": { "provider": "openai", "model": "gpt-4o", "thinking": "off" },
                "search": { "provider": "openai", "model": "gpt-4o", "thinking": "off" }
            }
        });
        fs::write(
            &paths.settings_file,
            serde_json::to_string_pretty(&legacy_json).unwrap(),
        )
        .unwrap();

        let mut cfg = AppConfig::default_for_tests(&paths);
        cfg.avatar_id = Some("test_host".into());
        cfg.max_session = 4;
        let mut state = AppState::new(cfg, paths.clone()).unwrap();

        let pi_spawns = Arc::new(Mutex::new(Vec::new()));
        let pi_root = paths.repo_root.join("data/pi");
        let workspaces = pi_root.join("workspaces");
        let ws_for_factory = workspaces.clone();
        let spawns_for_factory = Arc::clone(&pi_spawns);
        let settings_for_factory = state.settings.clone();

        let pool = PiRolePool::new(PiRolePoolConfig::default(), move |agent| {
            spawns_for_factory.lock().unwrap().push(agent.to_string());
            if workspace::read(&ws_for_factory, agent)?.is_empty() {
                workspace::ensure_host(&ws_for_factory, agent, agent, "", "")
                    .map_err(digital_avatar_rust::claw::pi_client::PiError::Config)?;
            }
            let dir = pi_workspace::build(&ws_for_factory, agent, &pi_root)?;
            let mut config = PiRoleConfig::new(agent, dir);
            config.pi_bin =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_pi.py");
            let pi_cfg = settings_for_factory.pi(None);
            config.system_prompt_mode = SystemPromptMode::Replace;
            config.provider = Some(pi_cfg.provider);
            config.model = Some(pi_cfg.model);
            config.tools = Some(pi_cfg.tools.enabled_tool_names());
            config.extensions =
                pi_extensions::extensions_for_tools(pi_cfg.tools.web_search, pi_cfg.tools.bash);
            Ok(config)
        });

        // Note: `enabled: false` (no PI_HARNESS=1 env var) and no owner token!
        // Host mode switching works purely via settings.json.
        let harness = PiHarness::new(false, strict, "openclaw/owner-console".into(), None, pool)
            .with_workspaces_dir(workspaces);
        Arc::get_mut(&mut state).unwrap().pi_harness = Arc::new(harness);

        // Pre-seed cached phrase audio so TTS finishes deterministically without external VoxCPM.
        for line in ["你好，世界！", "provider reply"] {
            let audio = state.phrases.phrase_audio_path("voxcpm2", "pi-host-test", line);
            fs::create_dir_all(audio.parent().unwrap()).unwrap();
            write_npy_f32(&audio, &[0.0; 320]).unwrap();
        }

        let host = state
            .live_hosts
            .publish(&json!({
                "avatar": "test_host",
                "name": "小云主播",
                "intro": "陪伴式直播主播",
                "system_prompt": "你是小云，亲切自然地陪观众聊天。",
                "tts": { "engine": "voxcpm2", "voice_id": "pi-host-test" }
            }))
            .unwrap();

        if !write_legacy_settings_only {
            // Keep default api mode unless caller changes it.
            assert_eq!(state.settings.host_mode(None).as_str(), "api");
        }

        let app = build_app(state.clone());
        Self {
            _dir: dir,
            paths,
            state,
            app,
            host,
            api_calls: upstream.api_calls,
            pi_spawns,
        }
    }

    fn create_session(&self) -> String {
        self.state
            .sessions
            .create_session(SessionOpt::from_config(
                &self.state.config_snapshot(),
                "",
                Some("test_host".into()),
            ))
            .unwrap()
    }
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn post_json(app: &Router, uri: &str, payload: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn collect_until_reply_done(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    reply_id: &str,
) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut events = Vec::new();
        while let Some(raw) = rx.recv().await {
            let ev: Value = serde_json::from_str(&raw).unwrap();
            let done = ev["status"] == "reply_done" && ev["reply_id"] == reply_id;
            events.push(ev);
            if done {
                break;
            }
        }
        events
    })
    .await
    .expect("timed out waiting for reply_done SSE event")
}

async fn wait_first_start_or_error(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let raw = rx.recv().await.expect("SSE channel closed");
            let ev: Value = serde_json::from_str(&raw).unwrap();
            if ev["status"] == "start" || ev["status"] == "error" {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for start/error SSE event")
}

#[tokio::test]
async fn settings_persist_host_mode_and_pi_config_across_restart() {
    let dir = TempDir::new().unwrap();
    let paths = init_isolated_repo(dir.path());

    // First service instance: save host_mode + Pi provider/model/tools.
    {
        let state = AppState::new(AppConfig::default_for_tests(&paths), paths.clone()).unwrap();
        let app = build_app(state);

        // Reject invalid inputs without saving.
        let (_, bad_mode) = post_json(&app, "/api/settings", json!({ "host_mode": "invalid" })).await;
        assert_eq!(bad_mode["code"], -1);
        let (_, bad_provider) = post_json(
            &app,
            "/api/settings",
            json!({ "pi": { "provider": "unknown-provider" } }),
        )
        .await;
        assert_eq!(bad_provider["code"], -1);
        let (_, bad_tool) = post_json(
            &app,
            "/api/settings",
            json!({ "pi": { "tools": { "unknown_tool": true } } }),
        )
        .await;
        assert_eq!(bad_tool["code"], -1);
        let (_, bad_tool_type) = post_json(
            &app,
            "/api/settings",
            json!({ "pi": { "tools": { "bash": "yes" } } }),
        )
        .await;
        assert_eq!(bad_tool_type["code"], -1);
        assert!(!paths.settings_file.exists());

        let (status, saved) = post_json(
            &app,
            "/api/settings",
            json!({
                "host_mode": "pi",
                "pi": {
                    "provider": "openai-codex",
                    "model": "gpt-6-sol",
                    "tools": {
                        "web_search": false,
                        "bash": true,
                        "read": true,
                        "edit": false,
                        "write": true
                    }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved["code"], 0);
        assert_eq!(saved["data"]["host_mode"], "pi");
        assert_eq!(saved["data"]["pi"]["provider"], "openai-codex");
        assert_eq!(saved["data"]["pi"]["model"], "gpt-6-sol");
        assert_eq!(
            saved["data"]["pi"]["tools"],
            json!({
                "web_search": false,
                "bash": true,
                "read": true,
                "edit": false,
                "write": true
            })
        );

        // Partial update (saving a key only) must preserve host_mode and pi settings.
        let (_, partial) = post_json(
            &app,
            "/api/settings",
            json!({ "keys": { "deepseek": "sk-secret-1234567890" } }),
        )
        .await;
        assert_eq!(partial["code"], 0);
        assert_eq!(partial["data"]["host_mode"], "pi");
        assert_eq!(partial["data"]["pi"]["provider"], "openai-codex");
        assert_eq!(partial["data"]["pi"]["tools"]["bash"], true);
        assert_ne!(partial["data"]["keys"]["deepseek"]["masked"], "sk-secret-1234567890");
    }

    // Simulated service restart: brand-new AppState reading the same settings file.
    {
        let state = AppState::new(AppConfig::default_for_tests(&paths), paths.clone()).unwrap();
        let app = build_app(state);

        let (status, fetched) = get_json(&app, "/api/settings").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["code"], 0);
        assert_eq!(fetched["data"]["host_mode"], "pi");
        assert_eq!(fetched["data"]["pi"]["provider"], "openai-codex");
        assert_eq!(fetched["data"]["pi"]["model"], "gpt-6-sol");
        assert_eq!(
            fetched["data"]["pi"]["tools"],
            json!({
                "web_search": false,
                "bash": true,
                "read": true,
                "edit": false,
                "write": true
            })
        );
        assert!(fetched["data"]["pi_providers"]["deepseek"].is_object());
        assert!(fetched["data"]["pi_providers"]["openai-codex"].is_object());
        assert!(fetched["data"]["pi_tools"].is_array());

        let (_, console_st) = get_json(&app, "/api/console/status").await;
        assert_eq!(console_st["code"], 0);
        assert_eq!(console_st["data"]["host_mode"], "pi");
        assert_eq!(console_st["data"]["pi"]["provider"], "openai-codex");
    }
}

#[tokio::test]
async fn legacy_config_defaults_to_api_and_keeps_existing_host_pipeline() {
    let env = TestEnv::new(false, true).await;

    // GET /api/settings reports api default without modifying legacy behavior.
    let (_, settings) = get_json(&env.app, "/api/settings").await;
    assert_eq!(settings["code"], 0);
    assert_eq!(settings["data"]["host_mode"], "api");
    assert_eq!(settings["data"]["pi"]["provider"], "deepseek");
    assert_eq!(settings["data"]["pi"]["model"], "deepseek-flash");

    // 1) Actual viewer live chat entrypoint -> handled by existing API provider.
    let sid = env.create_session();
    let session = env.state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();
    let (_, resp) = post_json(
        &env.app,
        "/api/live/chat",
        json!({
            "sessionid": sid,
            "host": env.host.id,
            "text": "multi_delta",
            "reply_id": "legacy-live-1"
        }),
    )
    .await;
    assert_eq!(resp["code"], 0);
    let events = collect_until_reply_done(&mut rx, "legacy-live-1").await;
    let spoken = events
        .iter()
        .find(|e| e["status"] == "start")
        .expect("expected start event");
    assert_eq!(spoken["text"], "provider reply");
    let done = events.last().unwrap();
    assert_eq!(done["mode"], "api");
    assert_eq!(done["backend"], "api");
    assert_eq!(done["fallback"], false);
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 1);
    assert!(env.pi_spawns.lock().unwrap().is_empty());

    // 2) Actual console host chat entrypoint -> handled by existing API provider.
    let sid2 = env.create_session();
    let session2 = env.state.sessions.get_session(&sid2).unwrap();
    let (_sub2, mut rx2) = session2.subscribe_sse();
    let (_, resp2) = post_json(
        &env.app,
        "/human",
        json!({
            "sessionid": sid2,
            "type": "chat",
            "text": "multi_delta",
            "tts": { "voice_id": "pi-host-test" }
        }),
    )
    .await;
    assert_eq!(resp2["code"], 0);
    let ev2 = wait_first_start_or_error(&mut rx2).await;
    assert_eq!(ev2["status"], "start");
    assert_eq!(ev2["text"], "provider reply");
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 2);
    assert!(env.pi_spawns.lock().unwrap().is_empty());

    env.state.sessions.remove_session(&sid);
    env.state.sessions.remove_session(&sid2);
}

#[tokio::test]
async fn host_entrypoints_route_to_pi_and_switch_on_next_turn() {
    let env = TestEnv::new(false, false).await;
    let sid = env.create_session();
    let session = env.state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();

    // Turn 1: host_mode = "api" -> API provider handles /api/live/chat.
    let (_, r1) = post_json(
        &env.app,
        "/api/live/chat",
        json!({
            "sessionid": sid,
            "host": env.host.id,
            "text": "multi_delta",
            "reply_id": "turn-1-api"
        }),
    )
    .await;
    assert_eq!(r1["code"], 0);
    let e1 = collect_until_reply_done(&mut rx, "turn-1-api").await;
    assert_eq!(
        e1.iter().find(|e| e["status"] == "start").unwrap()["text"],
        "provider reply"
    );
    assert_eq!(e1.last().unwrap()["mode"], "api");
    assert_eq!(e1.last().unwrap()["backend"], "api");
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 1);
    assert!(env.pi_spawns.lock().unwrap().is_empty());

    // Switch to Pi mode via settings API (no restart, same session).
    let (_, sw1) = post_json(
        &env.app,
        "/api/settings",
        json!({
            "host_mode": "pi",
            "pi": { "provider": "deepseek", "model": "deepseek-flash" }
        }),
    )
    .await;
    assert_eq!(sw1["code"], 0);

    // Turn 2: next turn on the SAME live session immediately enters Pi role pipeline!
    let (_, r2) = post_json(
        &env.app,
        "/api/live/chat",
        json!({
            "sessionid": sid,
            "host": env.host.id,
            "text": "multi_delta",
            "reply_id": "turn-2-pi"
        }),
    )
    .await;
    assert_eq!(r2["code"], 0);
    let e2 = collect_until_reply_done(&mut rx, "turn-2-pi").await;
    assert_eq!(
        e2.iter().find(|e| e["status"] == "start").unwrap()["text"],
        "你好，世界！"
    );
    assert_eq!(e2.last().unwrap()["mode"], "pi");
    assert_eq!(e2.last().unwrap()["backend"], "pi");
    assert_eq!(e2.last().unwrap()["fallback"], false);
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 1);

    let expected_agent = format!("host-{}", env.host.id);
    assert_eq!(env.pi_spawns.lock().unwrap().as_slice(), &[expected_agent.clone()]);
    // Verify the host's Pi role directory and drafted four files were created.
    let role_dir = env.paths.repo_root.join("data/pi").join(&expected_agent);
    assert!(role_dir.join("SYSTEM.md").is_file());
    assert!(role_dir.join("AGENTS.md").is_file());
    let sys_md = fs::read_to_string(role_dir.join("SYSTEM.md")).unwrap();
    assert!(sys_md.contains("小云"), "expected host persona in SYSTEM.md: {sys_md}");

    // Also test actual console /human entrypoint while in Pi mode (without X-Pi-Owner-Token!).
    let sid_console = env.create_session();
    let session_console = env.state.sessions.get_session(&sid_console).unwrap();
    let (_sub_c, mut rx_c) = session_console.subscribe_sse();
    let (_, rc) = post_json(
        &env.app,
        "/human",
        json!({
            "sessionid": sid_console,
            "type": "chat",
            "text": "multi_delta",
            "llm": { "system_prompt": "你是控制台主播。" },
            "tts": { "voice_id": "pi-host-test" }
        }),
    )
    .await;
    assert_eq!(rc["code"], 0);
    let ev_c = wait_first_start_or_error(&mut rx_c).await;
    assert_eq!(ev_c["status"], "start");
    assert_eq!(ev_c["text"], "你好，世界！");
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 1);

    // Switch back to API mode via settings API; takes effect on Turn 3 of the SAME session.
    let (_, sw2) = post_json(&env.app, "/api/settings", json!({ "host_mode": "api" })).await;
    assert_eq!(sw2["code"], 0);

    let (_, r3) = post_json(
        &env.app,
        "/api/live/chat",
        json!({
            "sessionid": sid,
            "host": env.host.id,
            "text": "multi_delta",
            "reply_id": "turn-3-api"
        }),
    )
    .await;
    assert_eq!(r3["code"], 0);
    let e3 = collect_until_reply_done(&mut rx, "turn-3-api").await;
    assert_eq!(
        e3.iter().find(|e| e["status"] == "start").unwrap()["text"],
        "provider reply"
    );
    assert_eq!(e3.last().unwrap()["mode"], "api");
    assert_eq!(e3.last().unwrap()["backend"], "api");
    assert_eq!(e3.last().unwrap()["fallback"], false);
    assert_eq!(env.api_calls.load(Ordering::SeqCst), 2);

    env.state.sessions.remove_session(&sid);
    env.state.sessions.remove_session(&sid_console);
}

#[tokio::test]
async fn a_pi_host_turn_carries_the_reply_format_rules() {
    let env = TestEnv::new(false, false).await;
    let sid = env.create_session();
    let session = env.state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();
    let (_, sw) = post_json(
        &env.app,
        "/api/settings",
        json!({ "host_mode": "pi", "pi": { "provider": "deepseek", "model": "deepseek-flash" } }),
    )
    .await;
    assert_eq!(sw["code"], 0);

    let (_, r) = post_json(
        &env.app,
        "/api/live/chat",
        json!({ "sessionid": sid, "host": env.host.id, "text": "has_format_rules", "reply_id": "rules" }),
    )
    .await;
    assert_eq!(r["code"], 0);
    let events = collect_until_reply_done(&mut rx, "rules").await;
    assert_eq!(
        events.iter().find(|e| e["status"] == "start").unwrap()["text"],
        "收到格式要求。"
    );
    env.state.sessions.remove_session(&sid);
}

#[tokio::test]
async fn pi_failure_reports_fallback_in_response_status_and_logs() {
    // Case 1: default non-strict mode -> Pi fails and falls back once to API provider.
    {
        let env = TestEnv::new(false, false).await;
        let (_, sw) = post_json(&env.app, "/api/settings", json!({ "host_mode": "pi" })).await;
        assert_eq!(sw["code"], 0);

        let sid = env.create_session();
        let session = env.state.sessions.get_session(&sid).unwrap();
        let (_sub, mut rx) = session.subscribe_sse();
        let before_log = log_offset();

        let (_, resp) = post_json(
            &env.app,
            "/api/live/chat",
            json!({
                "sessionid": sid,
                "host": env.host.id,
                "text": "rpc_error",
                "reply_id": "fallback-turn"
            }),
        )
        .await;
        assert_eq!(resp["code"], 0);

        let events = collect_until_reply_done(&mut rx, "fallback-turn").await;
        let fb_evt = events
            .iter()
            .find(|e| e["status"] == "pi_fallback")
            .unwrap_or_else(|| panic!("expected pi_fallback SSE event, got: {events:?}"));
        assert_eq!(fb_evt["mode"], "pi");
        assert_eq!(fb_evt["fallback"], true);
        assert_eq!(fb_evt["fallback_to"], "api");
        assert!(!fb_evt["reason"].as_str().unwrap_or_default().is_empty());

        let start_evt = events
            .iter()
            .find(|e| e["status"] == "start")
            .expect("expected fallback reply start event");
        assert_eq!(start_evt["text"], "provider reply");

        let done_evt = events.last().unwrap();
        assert_eq!(done_evt["mode"], "pi");
        assert_eq!(done_evt["backend"], "api");
        assert_eq!(done_evt["fallback"], true);
        assert_eq!(env.api_calls.load(Ordering::SeqCst), 1);

        let logs = take_logs_from(before_log);
        assert!(
            logs.contains("fallback=true") && logs.contains("host Pi turn falling back to API provider"),
            "expected structured fallback warning in logs, got:\n{logs}"
        );
        env.state.sessions.remove_session(&sid);
    }

    // Case 2: strict mode -> Pi fails with NO fallback; SSE error & logs report fallback=false.
    {
        let env = TestEnv::new(true, false).await;
        let (_, sw) = post_json(&env.app, "/api/settings", json!({ "host_mode": "pi" })).await;
        assert_eq!(sw["code"], 0);

        let sid = env.create_session();
        let session = env.state.sessions.get_session(&sid).unwrap();
        let (_sub, mut rx) = session.subscribe_sse();
        let before_log = log_offset();

        let (_, resp) = post_json(
            &env.app,
            "/api/live/chat",
            json!({
                "sessionid": sid,
                "host": env.host.id,
                "text": "rpc_error",
                "reply_id": "strict-turn"
            }),
        )
        .await;
        assert_eq!(resp["code"], 0);

        let events = collect_until_reply_done(&mut rx, "strict-turn").await;
        assert!(
            !events.iter().any(|e| e["status"] == "pi_fallback"),
            "strict mode must not emit pi_fallback: {events:?}"
        );
        let err_evt = events
            .iter()
            .find(|e| e["status"] == "error")
            .unwrap_or_else(|| panic!("expected error SSE event, got: {events:?}"));
        assert_eq!(err_evt["mode"], "pi");
        assert_eq!(err_evt["fallback"], false);
        assert!(
            err_evt["msg"].as_str().unwrap_or_default().starts_with("NotRunning:"),
            "{err_evt}"
        );

        let done_evt = events.last().unwrap();
        assert_eq!(done_evt["mode"], "pi");
        assert_eq!(done_evt["backend"], "pi");
        assert_eq!(done_evt["fallback"], false);
        assert_eq!(env.api_calls.load(Ordering::SeqCst), 0);

        let logs = take_logs_from(before_log);
        assert!(
            logs.contains("fallback=false") && logs.contains("strict=true"),
            "expected strict no-fallback warning in logs, got:\n{logs}"
        );
        env.state.sessions.remove_session(&sid);
    }
}

#[tokio::test]
async fn changing_pi_settings_recycles_role_process_for_next_turn() {
    let env = TestEnv::new(false, false).await;
    let (_, sw) = post_json(
        &env.app,
        "/api/settings",
        json!({
            "host_mode": "pi",
            "pi": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "tools": { "web_search": true, "bash": false }
            }
        }),
    )
    .await;
    assert_eq!(sw["code"], 0);

    let sid = env.create_session();
    let session = env.state.sessions.get_session(&sid).unwrap();
    let (_sub, mut rx) = session.subscribe_sse();

    // Turn 1 spawns the host role process once.
    post_json(
        &env.app,
        "/api/live/chat",
        json!({
            "sessionid": sid,
            "host": env.host.id,
            "text": "multi_delta",
            "reply_id": "recycle-1"
        }),
    )
    .await;
    collect_until_reply_done(&mut rx, "recycle-1").await;
    assert_eq!(env.pi_spawns.lock().unwrap().len(), 1);

    // Updating Pi tools triggers stop_all so Turn 2 respawns with the new config.
    let (_, sw2) = post_json(
        &env.app,
        "/api/settings",
        json!({ "pi": { "tools": { "bash": true } } }),
    )
    .await;
    assert_eq!(sw2["code"], 0);
    assert_eq!(sw2["data"]["pi"]["tools"]["bash"], true);
    assert_eq!(sw2["data"]["pi"]["tools"]["web_search"], true);

    post_json(
        &env.app,
        "/api/live/chat",
        json!({
            "sessionid": sid,
            "host": env.host.id,
            "text": "multi_delta",
            "reply_id": "recycle-2"
        }),
    )
    .await;
    collect_until_reply_done(&mut rx, "recycle-2").await;
    assert_eq!(env.pi_spawns.lock().unwrap().len(), 2);

    env.state.sessions.remove_session(&sid);
}

#[test]
fn pi_tools_settings_maps_to_expected_tool_names_and_extensions() {
    let dir = TempDir::new().unwrap();
    let store = digital_avatar_rust::data::settings::SettingsStore::new(
        dir.path().join("settings.json"),
    );

    let defaults = store.pi(None);
    assert_eq!(defaults.tools.enabled_tool_names(), vec!["web_search", "web_read"]);
    assert_eq!(
        pi_extensions::extensions_for_tools(defaults.tools.web_search, defaults.tools.bash),
        vec![pi_extensions::web_search_path()]
    );

    let saved = store
        .save(&json!({
            "pi": {
                "tools": {
                    "web_search": false,
                    "bash": true,
                    "read": true,
                    "edit": true,
                    "write": false
                }
            }
        }))
        .unwrap();
    assert_eq!(saved.pi.tools.enabled_tool_names(), vec!["read", "bash", "edit"]);
    assert_eq!(
        pi_extensions::extensions_for_tools(saved.pi.tools.web_search, saved.pi.tools.bash),
        vec![pi_extensions::tool_guard_path()]
    );

    // Disabling all tools produces empty vec (translates to `--no-tools`) and no extensions.
    let all_off = store
        .save(&json!({
            "pi": {
                "tools": {
                    "web_search": false,
                    "bash": false,
                    "read": false,
                    "edit": false,
                    "write": false
                }
            }
        }))
        .unwrap();
    assert!(all_off.pi.tools.enabled_tool_names().is_empty());
    assert!(
        pi_extensions::extensions_for_tools(all_off.pi.tools.web_search, all_off.pi.tools.bash)
            .is_empty()
    );
    let mut role_cfg = PiRoleConfig::new("host-test", PathBuf::from("/tmp/host-test"));
    role_cfg.tools = Some(all_off.pi.tools.enabled_tool_names());
    assert!(role_cfg.build_args().contains(&"--no-tools".to_string()));
}

#[tokio::test]
async fn the_settings_page_saves_the_video_quality() {
    let dir = TempDir::new().unwrap();
    let paths = init_isolated_repo(dir.path());
    let state = AppState::new(AppConfig::default_for_tests(&paths), paths.clone()).unwrap();
    let app = build_app(state);

    let (_, before) = get_json(&app, "/api/settings").await;
    assert_eq!(before["data"]["video_quality"], "high");
    assert_eq!(
        before["data"]["video_qualities"],
        json!(["high", "medium", "low", "off"])
    );

    let (_, bad) = post_json(&app, "/api/settings", json!({ "video_quality": "ultra" })).await;
    assert_eq!(bad["code"], -1);

    let (_, saved) = post_json(&app, "/api/settings", json!({ "video_quality": "medium" })).await;
    assert_eq!(saved["code"], 0);
    assert_eq!(saved["data"]["video_quality"], "medium");
    // a save from elsewhere on the page without it keeps it
    post_json(&app, "/api/settings", json!({ "block_words": ["广告"] })).await;
    let (_, after) = get_json(&app, "/api/settings").await;
    assert_eq!(after["data"]["video_quality"], "medium");
}

#[tokio::test]
async fn the_settings_page_overrides_the_voxcpm_address() {
    let dir = TempDir::new().unwrap();
    let paths = init_isolated_repo(dir.path());
    let state = AppState::new(AppConfig::default_for_tests(&paths), paths.clone()).unwrap();
    let settings = state.settings.clone();
    let app = build_app(state);

    let (_, before) = get_json(&app, "/api/settings").await;
    assert_eq!(before["data"]["voxcpm_url"], "");
    assert_eq!(before["data"]["voxcpm_url_default"], voxcpm::default_voxcpm_url());

    let (_, bad) = post_json(&app, "/api/settings", json!({ "voxcpm_url": "192.168.1.30:18808" })).await;
    assert_eq!(bad["code"], -1);

    let (_, saved) =
        post_json(&app, "/api/settings", json!({ "voxcpm_url": " http://192.168.1.30:18808/ " })).await;
    assert_eq!(saved["code"], 0);
    assert_eq!(saved["data"]["voxcpm_url"], "http://192.168.1.30:18808");
    assert_eq!(settings.voxcpm_url(), "http://192.168.1.30:18808");
    // a save from elsewhere on the page without it keeps it
    post_json(&app, "/api/settings", json!({ "block_words": ["广告"] })).await;
    let (_, after) = get_json(&app, "/api/settings").await;
    assert_eq!(after["data"]["voxcpm_url"], "http://192.168.1.30:18808");

    // emptied: back to the default
    let (_, cleared) = post_json(&app, "/api/settings", json!({ "voxcpm_url": "" })).await;
    assert_eq!(cleared["data"]["voxcpm_url"], "");
    assert_eq!(settings.voxcpm_url(), voxcpm::default_voxcpm_url());
}

#[test]
fn a_voxcpm_address_from_settings_wins_over_the_environment() {
    assert_eq!(
        voxcpm::pick_voxcpm_url(Some("http://10.0.0.2:18808"), Some("http://127.0.0.1:18808".into())),
        "http://10.0.0.2:18808"
    );
    assert_eq!(
        voxcpm::pick_voxcpm_url(None, Some("http://127.0.0.1:19000/".into())),
        "http://127.0.0.1:19000"
    );
    assert_eq!(voxcpm::pick_voxcpm_url(None, Some("  ".into())), "http://127.0.0.1:18808");
    assert_eq!(voxcpm::pick_voxcpm_url(None, None), "http://127.0.0.1:18808");
}
