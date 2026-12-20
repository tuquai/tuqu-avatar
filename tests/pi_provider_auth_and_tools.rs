//! End-to-end integration tests for task #257:
//! 1. OpenAI subscription login flow (`pi auth login openai-codex` browser + device code),
//!    DeepSeek API Key auth, auth status and failure hints for both providers.
//! 2. Settings/auth read APIs and logs never output full credentials.
//! 3. Web search, local bash, and configurable Pi tool permissions wired to server runtime:
//!    callable when enabled, rejected by server when disabled, each toggle saved independently.
//! 4. Bash enabled continues enforcing original blacklist & `ctx.ui.confirm` approval rules.
//! 5. Updating provider or permissions takes effect on the very next turn.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command as StdCommand,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Query, State},
    http::{HeaderMap, Method, Request, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use digital_avatar_rust::{
    build_app,
    claw::{
        client::{HostPiOutcome, HostProfile},
        pi_client::{ExtensionUiHandler, ExtensionUiReply, ExtensionUiRequest},
    },
    config::{AppConfig, Paths},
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

fn log_offset() -> usize {
    log_buffer().lock().unwrap().len()
}

fn take_logs_from(offset: usize) -> String {
    let guard = log_buffer().lock().unwrap();
    String::from_utf8_lossy(&guard[offset.min(guard.len())..]).into_owned()
}

fn resolve_pi_170() -> PathBuf {
    let candidates = [
        std::env::var_os("PI_BIN").map(PathBuf::from),
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/pi/node_modules/.bin/pi")),
    ];
    for cand in candidates.into_iter().flatten() {
        if cand.to_string_lossy().is_empty() {
            continue;
        }
        if let Ok(out) = StdCommand::new(&cand).arg("--version").output() {
            if out.status.success() {
                let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if ver.starts_with("1.7.") {
                    return cand;
                }
            }
        }
    }
    panic!("pi 1.7.0 binary not found: run scripts/install-pi.sh (or set PI_BIN to pi 1.7.0)");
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
    paths
}

fn make_test_state(root: &Path, pi_bin: PathBuf, strict: bool) -> (Paths, Arc<AppState>, Router) {
    let _ = log_buffer();
    let paths = init_isolated_repo(root);
    let mut cfg = AppConfig::default_for_tests(&paths);
    cfg.max_session = 4;
    let mut state = AppState::new(cfg, paths.clone()).unwrap();
    state.pi_auth.set_pi_bin(pi_bin);
    Arc::get_mut(&mut Arc::get_mut(&mut state).unwrap().pi_harness)
        .unwrap()
        .set_strict(strict);
    let app = build_app(state.clone());
    (paths, state, app)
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

fn make_synthetic_codex_jwt(account_id: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let payload_json = json!({
        "sub": "user-test-257",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": account_id
        }
    });
    let payload = URL_SAFE_NO_PAD.encode(payload_json.to_string());
    let sig = URL_SAFE_NO_PAD.encode("synthetic-test-signature-0123456789abcdef");
    format!("{header}.{payload}.{sig}")
}

fn future_epoch_ms() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    now + 3_600_000
}

fn extract_tool_text(result: Option<&Value>) -> String {
    result
        .and_then(|v| v.get("content"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Mock DeepSeek OpenAI-compatible server (supports /models + /chat/completions)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockDeepSeekState {
    expected_key: Arc<Mutex<Option<String>>>,
    next_tool: Arc<Mutex<Option<(String, Value)>>>,
    reply_text: Arc<Mutex<String>>,
    chat_requests: Arc<Mutex<Vec<(String, Value)>>>,
}

impl MockDeepSeekState {
    fn new(reply_text: &str) -> Self {
        Self {
            expected_key: Arc::new(Mutex::new(None)),
            next_tool: Arc::new(Mutex::new(None)),
            reply_text: Arc::new(Mutex::new(reply_text.to_string())),
            chat_requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn set_next_tool(&self, name: &str, args: Value) {
        *self.next_tool.lock().unwrap() = Some((name.to_string(), args));
    }

    fn clear_next_tool(&self) {
        *self.next_tool.lock().unwrap() = None;
    }
}

async fn mock_deepseek_models(
    State(state): State<MockDeepSeekState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if let Some(expected) = state.expected_key.lock().unwrap().clone() {
        if auth != format!("Bearer {expected}") {
            // Deliberately echo the bad auth token to prove server redacts it!
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": {
                        "message": format!("Invalid API key provided: {auth}")
                    }
                })),
            )
                .into_response();
        }
    }
    Json(json!({
        "object": "list",
        "data": [
            { "id": "deepseek-flash", "object": "model" },
            { "id": "deepseek-chat", "object": "model" }
        ]
    }))
    .into_response()
}

async fn mock_deepseek_chat(
    State(state): State<MockDeepSeekState>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    state
        .chat_requests
        .lock()
        .unwrap()
        .push((auth, req.clone()));

    let messages = req
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let last_is_tool_result = messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("tool");
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let reply = state.reply_text.lock().unwrap().clone();

    if !last_is_tool_result {
        if let Some((tool_name, tool_args)) = state.next_tool.lock().unwrap().clone() {
            let args_str = tool_args.to_string();
            if stream {
                let chunk1 = json!({
                    "id": "chatcmpl-ds",
                    "object": "chat.completion.chunk",
                    "created": 1700000000,
                    "model": "deepseek-flash",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_ds_1",
                                "type": "function",
                                "function": { "name": tool_name, "arguments": args_str }
                            }]
                        },
                        "finish_reason": null
                    }]
                });
                let chunk2 = json!({
                    "id": "chatcmpl-ds",
                    "object": "chat.completion.chunk",
                    "created": 1700000000,
                    "model": "deepseek-flash",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                });
                let body = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
                return (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    body,
                )
                    .into_response();
            }
        }
    }

    if stream {
        let chunk1 = json!({
            "id": "chatcmpl-ds",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-flash",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": reply },
                "finish_reason": null
            }]
        });
        let chunk2 = json!({
            "id": "chatcmpl-ds",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-flash",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        let body = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
        return (
            StatusCode::OK,
            [("content-type", "text/event-stream")],
            body,
        )
            .into_response();
    }

    Json(json!({
        "id": "chatcmpl-ds",
        "object": "chat.completion",
        "created": 1700000000,
        "model": "deepseek-flash",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": reply },
            "finish_reason": "stop"
        }]
    }))
    .into_response()
}

async fn start_mock_deepseek(state: MockDeepSeekState) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/models", get(mock_deepseek_models))
        .route("/v1/models", get(mock_deepseek_models))
        .route("/chat/completions", post(mock_deepseek_chat))
        .route("/v1/chat/completions", post(mock_deepseek_chat))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, handle)
}

// ---------------------------------------------------------------------------
// Mock OpenAI Codex Responses API server (`/codex/responses`)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockCodexState {
    requests: Arc<Mutex<Vec<(String, String, usize)>>>,
    reply_text: Arc<Mutex<String>>,
}

async fn mock_codex_responses(
    State(state): State<MockCodexState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let account_id = headers
        .get("chatgpt-account-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    state
        .requests
        .lock()
        .unwrap()
        .push((auth, account_id, body.len()));

    let reply = state.reply_text.lock().unwrap().clone();
    let ev1 = json!({
        "type": "response.output_item.added",
        "output_index": 0,
        "item": {
            "id": "msg_codex_1",
            "type": "message",
            "role": "assistant",
            "status": "in_progress",
            "content": []
        }
    });
    let ev2 = json!({
        "type": "response.content_part.added",
        "item_id": "msg_codex_1",
        "output_index": 0,
        "content_index": 0,
        "part": { "type": "output_text", "text": "" }
    });
    let ev3 = json!({
        "type": "response.output_text.delta",
        "item_id": "msg_codex_1",
        "output_index": 0,
        "content_index": 0,
        "delta": reply
    });
    let ev4 = json!({
        "type": "response.output_text.done",
        "item_id": "msg_codex_1",
        "output_index": 0,
        "content_index": 0,
        "text": reply
    });
    let ev5 = json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "id": "msg_codex_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": reply }]
        }
    });
    let ev6 = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_codex_1",
            "status": "completed",
            "usage": { "input_tokens": 10, "output_tokens": 5, "total_tokens": 15 }
        }
    });
    let body = format!(
        "event: response.output_item.added\ndata: {ev1}\n\n\
         event: response.content_part.added\ndata: {ev2}\n\n\
         event: response.output_text.delta\ndata: {ev3}\n\n\
         event: response.output_text.done\ndata: {ev4}\n\n\
         event: response.output_item.done\ndata: {ev5}\n\n\
         event: response.completed\ndata: {ev6}\n\n"
    );
    (
        StatusCode::OK,
        [("content-type", "text/event-stream")],
        body,
    )
}

async fn start_mock_codex(state: MockCodexState) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/codex/responses", post(mock_codex_responses))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, handle)
}

// ---------------------------------------------------------------------------
// Mock SearXNG server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockSearxState {
    queries: Arc<Mutex<Vec<String>>>,
}

async fn mock_searxng(
    State(state): State<MockSearxState>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let q = params.get("q").cloned().unwrap_or_default();
    state.queries.lock().unwrap().push(q.clone());
    Json(json!({
        "query": q,
        "results": [
            {
                "title": "Rust Pi Harness Docs",
                "url": "https://example.test/pi-harness",
                "content": format!("Result content for {q}")
            }
        ]
    }))
}

async fn start_mock_searxng(state: MockSearxState) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/search", get(mock_searxng))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/search?format=json", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, handle)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_subscription_real_pi_login_and_auth_status() {
    let dir = TempDir::new().unwrap();
    let (_paths, _state, app) = make_test_state(dir.path(), resolve_pi_170(), true);

    // Initially not logged in -> clear not_ready status and hint.
    let (st, initial) = get_json(&app, "/api/settings/pi/auth").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(initial["code"], 0);
    assert_eq!(initial["data"]["providers"]["openai-codex"]["ready"], false);
    assert_eq!(
        initial["data"]["providers"]["openai-codex"]["status"],
        "not_ready"
    );
    assert!(
        !initial["data"]["providers"]["openai-codex"]["message"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );

    // Active check via real `pi auth check --provider openai-codex --json` -> not_ready + hint.
    let (_, checked) = post_json(
        &app,
        "/api/settings/pi/auth/check",
        json!({ "provider": "openai-codex", "refresh": false }),
    )
    .await;
    assert_eq!(checked["code"], 0);
    assert_eq!(checked["data"]["check"]["ready"], false);
    assert_eq!(checked["data"]["check"]["reason"], "credentials_not_configured");
    assert!(
        checked["data"]["check"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("尚未登录")
    );

    // Launch real `pi --agent-dir <dir> auth login openai-codex` in PTY!
    let (_, started) = post_json(
        &app,
        "/api/settings/pi/auth/login",
        json!({ "provider": "openai-codex", "method": "browser" }),
    )
    .await;
    assert_eq!(started["code"], 0, "expected login start ok: {started}");
    assert_eq!(started["data"]["login"]["state"], "pending");
    let auth_url = started["data"]["login"]["auth_url"]
        .as_str()
        .unwrap_or_default();
    assert!(
        auth_url.starts_with("https://auth.openai.com/oauth/authorize?"),
        "expected real Pi OpenAI authorize URL, got: {auth_url}"
    );
    assert!(auth_url.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
    assert!(auth_url.contains("localhost%3A1455%2Fauth%2Fcallback"));
    assert_eq!(
        started["data"]["providers"]["openai-codex"]["status"],
        "logging_in"
    );

    // GET /api/settings exposes pi_auth without leaking secrets.
    let (_, settings_res) = get_json(&app, "/api/settings").await;
    assert_eq!(settings_res["code"], 0);
    assert_eq!(settings_res["data"]["pi_auth"]["login"]["state"], "pending");

    // Cancel cleanly.
    let (_, cancelled) = post_json(&app, "/api/settings/pi/auth/cancel", json!({})).await;
    assert_eq!(cancelled["code"], 0);
    assert_eq!(cancelled["data"]["login"]["state"], "cancelled");
}

#[tokio::test]
async fn openai_subscription_full_login_submit_device_code_logout_and_no_secret_leak() {
    let dir = TempDir::new().unwrap();
    let mock_pi = dir.path().join("mock_pi_auth.py");
    let oauth_access = make_synthetic_codex_jwt("acct_subscription_secret_7788");
    let oauth_refresh = "rt_super_secret_refresh_token_99887766";
    let auth_code_secret = "code_super_secret_oauth_callback_445566";

    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys, time

args = sys.argv[1:]
agent_dir = os.environ.get("PI_CODING_AGENT_DIR", "")
i = 0
rest = []
while i < len(args):
    if args[i] == "--agent-dir" and i + 1 < len(args):
        agent_dir = args[i + 1]
        i += 2
    else:
        rest.append(args[i])
        i += 1

auth_path = os.path.join(agent_dir, "auth.json")
os.makedirs(agent_dir, exist_ok=True)

if rest[:3] == ["auth", "login", "openai-codex"]:
    if not (sys.stdin.isatty() and sys.stdout.isatty()):
        sys.stderr.write('"pi auth login <provider>" requires an interactive terminal\n')
        sys.exit(1)
    if "--no-browser" in rest:
        print("Select OpenAI Codex login method: Device code login (headless)", flush=True)
        print("Open https://auth.openai.com/codex/device and enter code: ABCD-EFGH", flush=True)
        print("Waiting for authentication...", flush=True)
        time.sleep(0.15)
        with open(auth_path, "w") as f:
            json.dump({{
                "openai-codex": {{
                    "type": "oauth",
                    "access": "{oauth_access}",
                    "refresh": "{oauth_refresh}",
                    "expires": {expires},
                    "accountId": "acct_subscription_secret_7788"
                }}
            }}, f)
        print("Logged in to OpenAI Codex.", flush=True)
        sys.exit(0)
    else:
        print("Open this URL to sign in:", flush=True)
        print("  https://auth.openai.com/oauth/authorize?client_id=mock&state=st123", flush=True)
        print("A browser window should open. Complete login to finish.", flush=True)
        sys.stdout.write("Complete login in your browser, or paste the authorization code / redirect URL here: ")
        sys.stdout.flush()
        line = sys.stdin.readline().strip()
        if "{auth_code_secret}" not in line:
            sys.stderr.write(f"Failed to log in to OpenAI Codex: State mismatch for {{line}}\n")
            sys.exit(1)
        with open(auth_path, "w") as f:
            json.dump({{
                "openai-codex": {{
                    "type": "oauth",
                    "access": "{oauth_access}",
                    "refresh": "{oauth_refresh}",
                    "expires": {expires},
                    "accountId": "acct_subscription_secret_7788"
                }}
            }}, f)
        print("Logged in to OpenAI Codex.", flush=True)
        sys.exit(0)

if rest[:3] == ["auth", "logout", "openai-codex"]:
    data = {{}}
    if os.path.exists(auth_path):
        with open(auth_path) as f:
            data = json.load(f)
    data.pop("openai-codex", None)
    with open(auth_path, "w") as f:
        json.dump(data, f)
    print("Logged out of OpenAI Codex.", flush=True)
    sys.exit(0)

if rest[:2] == ["auth", "check"]:
    provider = ""
    if "--provider" in rest:
        provider = rest[rest.index("--provider") + 1]
    data = {{}}
    if os.path.exists(auth_path):
        with open(auth_path) as f:
            data = json.load(f)
    if provider == "openai-codex" and data.get("openai-codex", {{}}).get("type") == "oauth":
        print(json.dumps({{"status": "ready", "provider": "openai-codex", "authType": "oauth"}}))
        sys.exit(0)
    print(json.dumps({{"status": "not_ready", "provider": provider, "reason": "credentials_not_configured"}}))
    sys.exit(1)

sys.stderr.write("Unsupported command\n")
sys.exit(2)
"#,
        expires = future_epoch_ms(),
    );
    fs::write(&mock_pi, script).unwrap();
    fs::set_permissions(&mock_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let (_paths, _state, app) = make_test_state(dir.path(), mock_pi, true);
    let log_start = log_offset();

    // 1. Browser login with bad callback code -> fails with clear redacted hint!
    let (_, started) = post_json(
        &app,
        "/api/settings/pi/auth/login",
        json!({ "provider": "openai-codex", "method": "browser" }),
    )
    .await;
    assert_eq!(started["code"], 0);
    assert_eq!(started["data"]["login"]["state"], "pending");
    assert!(
        started["data"]["login"]["auth_url"]
            .as_str()
            .unwrap()
            .starts_with("https://auth.openai.com/oauth/authorize?")
    );

    let bad_callback = "http://localhost:1455/auth/callback?code=wrong_secret_code_111&state=bad";
    let (_, bad_submit) = post_json(
        &app,
        "/api/settings/pi/auth/submit",
        json!({ "input": bad_callback }),
    )
    .await;
    assert_eq!(bad_submit["code"], -1);
    let err_msg = bad_submit["msg"].as_str().unwrap_or_default();
    assert!(err_msg.contains("登录失败"), "unexpected err: {err_msg}");
    assert!(
        !err_msg.contains("wrong_secret_code_111"),
        "OAuth code leaked in error message: {err_msg}"
    );

    // 2. Browser login with valid callback URL -> succeeds!
    let (_, started2) = post_json(
        &app,
        "/api/settings/pi/auth/login",
        json!({ "provider": "openai-codex", "method": "browser" }),
    )
    .await;
    assert_eq!(started2["code"], 0);
    let good_callback = format!("http://localhost:1455/auth/callback?code={auth_code_secret}&state=st123");
    let (_, ok_submit) = post_json(
        &app,
        "/api/settings/pi/auth/submit",
        json!({ "input": good_callback }),
    )
    .await;
    assert_eq!(ok_submit["code"], 0, "expected login ok: {ok_submit}");
    assert_eq!(ok_submit["data"]["login"]["state"], "succeeded");
    assert_eq!(ok_submit["data"]["providers"]["openai-codex"]["ready"], true);
    assert_eq!(
        ok_submit["data"]["providers"]["openai-codex"]["status"],
        "ready"
    );

    // 3. Active check reports ready, and GET /api/settings never leaks tokens.
    let (_, check_ok) = post_json(
        &app,
        "/api/settings/pi/auth/check",
        json!({ "provider": "openai-codex" }),
    )
    .await;
    assert_eq!(check_ok["code"], 0);
    assert_eq!(check_ok["data"]["check"]["ready"], true);

    let (_, settings_get) = get_json(&app, "/api/settings").await;
    let settings_str = settings_get.to_string();
    for secret in [
        oauth_access.as_str(),
        oauth_refresh,
        auth_code_secret,
        "acct_subscription_secret_7788",
    ] {
        assert!(
            !settings_str.contains(secret),
            "GET /api/settings leaked secret {secret}"
        );
    }

    // 4. Logout clears credentials and status becomes not_ready.
    let (_, logged_out) = post_json(
        &app,
        "/api/settings/pi/auth/logout",
        json!({ "provider": "openai-codex" }),
    )
    .await;
    assert_eq!(logged_out["code"], 0);
    assert_eq!(
        logged_out["data"]["providers"]["openai-codex"]["ready"],
        false
    );

    // 5. Device code flow (`--no-browser`) works and reaches succeeded!
    let (_, dev_started) = post_json(
        &app,
        "/api/settings/pi/auth/login",
        json!({ "provider": "openai-codex", "method": "device_code" }),
    )
    .await;
    assert_eq!(dev_started["code"], 0);
    assert_eq!(dev_started["data"]["login"]["user_code"], "ABCD-EFGH");
    assert_eq!(
        dev_started["data"]["login"]["verification_uri"],
        "https://auth.openai.com/codex/device"
    );

    // Wait briefly for mock device poll to finish and verify ready=true.
    let mut ready = false;
    for _ in 0..30 {
        let (_, poll) = get_json(&app, "/api/settings/pi/auth").await;
        if poll["data"]["providers"]["openai-codex"]["ready"] == true {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "device code login did not complete");

    // Verify logs never printed any secret!
    let logs = take_logs_from(log_start);
    for secret in [
        oauth_access.as_str(),
        oauth_refresh,
        auth_code_secret,
        "wrong_secret_code_111",
    ] {
        assert!(!logs.contains(secret), "logs leaked secret {secret}:\n{logs}");
    }
}

#[tokio::test]
async fn deepseek_api_key_auth_status_failure_hints_and_redaction() {
    let dir = TempDir::new().unwrap();
    let ds_state = MockDeepSeekState::new("ok");
    let valid_key = "sk-deepseek-valid-secret-key-9876543210";
    let invalid_key = "sk-deepseek-wrong-secret-key-0011223344";
    *ds_state.expected_key.lock().unwrap() = Some(valid_key.to_string());
    let (ds_base, ds_handle) = start_mock_deepseek(ds_state).await;

    let (_paths, state, app) = make_test_state(dir.path(), resolve_pi_170(), true);
    let log_start = log_offset();

    // 1. Without DeepSeek API key -> not_ready + failure hint; strict host Pi turn rejected cleanly.
    let (_, init_auth) = get_json(&app, "/api/settings/pi/auth").await;
    assert_eq!(init_auth["data"]["providers"]["deepseek"]["ready"], false);
    assert_eq!(
        init_auth["data"]["providers"]["deepseek"]["status"],
        "not_ready"
    );
    assert!(
        init_auth["data"]["providers"]["deepseek"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("API Key")
    );

    let err = state
        .pi_harness
        .complete_host(
            "host-no-key",
            &HostProfile {
                name: "测试",
                intro: "",
                system_prompt: "test",
            },
            "hello",
            Duration::from_secs(10),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("DeepSeek 未认证"),
        "expected missing DeepSeek auth error, got: {err}"
    );

    // 2. Save invalid DeepSeek API key + custom mock base_url -> active check fails with 401 hint & NO secret leak!
    let (_, saved_bad) = post_json(
        &app,
        "/api/settings",
        json!({
            "keys": { "deepseek": invalid_key },
            "base_urls": { "deepseek": ds_base },
            "pi": { "provider": "deepseek", "model": "deepseek-flash" }
        }),
    )
    .await;
    assert_eq!(saved_bad["code"], 0);
    assert!(!saved_bad.to_string().contains(invalid_key));

    let (_, check_bad) = post_json(
        &app,
        "/api/settings/pi/auth/check",
        json!({ "provider": "deepseek" }),
    )
    .await;
    assert_eq!(check_bad["code"], 0);
    assert_eq!(check_bad["data"]["check"]["ready"], false);
    assert_eq!(check_bad["data"]["check"]["status"], "invalid");
    assert_eq!(check_bad["data"]["check"]["reason"], "http_401");
    assert!(
        check_bad["data"]["check"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("401")
    );
    assert!(
        !check_bad.to_string().contains(invalid_key),
        "check response leaked invalid key: {check_bad}"
    );

    // 3. Save valid DeepSeek API key -> clears previous error, check returns ready=true, settings masks key.
    let (_, saved_good) = post_json(
        &app,
        "/api/settings",
        json!({ "keys": { "deepseek": valid_key } }),
    )
    .await;
    assert_eq!(saved_good["code"], 0);
    assert_eq!(saved_good["data"]["pi_auth"]["providers"]["deepseek"]["ready"], true);
    assert!(!saved_good.to_string().contains(valid_key));

    let (_, check_good) = post_json(
        &app,
        "/api/settings/pi/auth/check",
        json!({ "provider": "deepseek" }),
    )
    .await;
    assert_eq!(check_good["code"], 0);
    assert_eq!(check_good["data"]["check"]["ready"], true);
    assert!(!check_good.to_string().contains(valid_key));

    let (_, settings_get) = get_json(&app, "/api/settings").await;
    let settings_str = settings_get.to_string();
    assert!(!settings_str.contains(valid_key));
    assert!(!settings_str.contains(invalid_key));

    let logs = take_logs_from(log_start);
    assert!(!logs.contains(valid_key), "logs leaked valid key:\n{logs}");
    assert!(!logs.contains(invalid_key), "logs leaked invalid key:\n{logs}");

    ds_handle.abort();
}

#[tokio::test]
async fn real_pi_tool_permissions_enable_disable_and_independent_toggles() {
    let dir = TempDir::new().unwrap();
    let ds_state = MockDeepSeekState::new("done");
    let (ds_base, ds_handle) = start_mock_deepseek(ds_state.clone()).await;

    let searx_state = MockSearxState {
        queries: Arc::new(Mutex::new(Vec::new())),
    };
    let (searx_url, searx_handle) = start_mock_searxng(searx_state.clone()).await;

    let (paths, state, app) = make_test_state(dir.path(), resolve_pi_170(), true);
    state.pi_harness.set_extra_env("SEARXNG_URL", &searx_url);

    let profile = HostProfile {
        name: "小云",
        intro: "主播",
        system_prompt: "你是测试主播。",
    };

    // Configure DeepSeek + ONLY web_search enabled (bash/read/edit/write OFF).
    let (_, cfg1) = post_json(
        &app,
        "/api/settings",
        json!({
            "host_mode": "pi",
            "keys": { "deepseek": "sk-tools-test-key-12345678" },
            "base_urls": { "deepseek": ds_base },
            "pi": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "tools": {
                    "web_search": true,
                    "bash": false,
                    "read": false,
                    "edit": false,
                    "write": false
                }
            }
        }),
    )
    .await;
    assert_eq!(cfg1["code"], 0);

    // 1a. web_search ON -> callable and hits mock SearXNG.
    ds_state.set_next_tool("web_search", json!({ "query": "pi rust harness" }));
    let res1 = match state
        .pi_harness
        .complete_host("host-tools", &profile, "search rust", Duration::from_secs(30))
        .await
        .expect("turn 1a")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(res1.tools.len(), 1);
    assert_eq!(res1.tools[0].tool_name, "web_search");
    assert!(!res1.tools[0].is_error, "web_search should succeed: {:?}", res1.tools[0]);
    assert_eq!(
        searx_state.queries.lock().unwrap().as_slice(),
        &["pi rust harness".to_string()]
    );
    {
        let reqs = ds_state.chat_requests.lock().unwrap();
        let advertised: HashSet<&str> = reqs[0]
            .1
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert_eq!(advertised, HashSet::from(["web_search", "web_read"]));
    }

    // 1b. bash OFF -> model attempts to call bash, server REJECTS execution!
    let marker = paths.repo_root.join("data/pi/host-tools/should_not_exist.txt");
    ds_state.set_next_tool(
        "bash",
        json!({ "command": format!("echo pwned > {}", marker.display()) }),
    );
    let res1b = match state
        .pi_harness
        .complete_host("host-tools", &profile, "try bash", Duration::from_secs(30))
        .await
        .expect("turn 1b")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(res1b.tools.len(), 1);
    assert!(
        res1b.tools[0].is_error,
        "bash MUST be rejected by server when disabled: {:?}",
        res1b.tools[0]
    );
    assert!(!marker.exists(), "disabled bash command must not execute");

    // 2. Independently enable bash ONLY (`web_search` must stay true!).
    let (_, cfg2) = post_json(
        &app,
        "/api/settings",
        json!({ "pi": { "tools": { "bash": true } } }),
    )
    .await;
    assert_eq!(cfg2["code"], 0);
    assert_eq!(cfg2["data"]["pi"]["tools"]["web_search"], true);
    assert_eq!(cfg2["data"]["pi"]["tools"]["bash"], true);
    assert_eq!(cfg2["data"]["pi"]["tools"]["read"], false);

    // Next turn immediately allows bash!
    ds_state.set_next_tool("bash", json!({ "command": "echo bash-enabled-ok" }));
    let res2 = match state
        .pi_harness
        .complete_host("host-tools", &profile, "run echo", Duration::from_secs(30))
        .await
        .expect("turn 2")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(res2.tools.len(), 1);
    assert!(!res2.tools[0].is_error, "enabled bash should succeed: {:?}", res2.tools[0]);
    assert!(extract_tool_text(res2.tools[0].result.as_ref()).contains("bash-enabled-ok"));

    // 3. Independently disable web_search (`bash` must stay true!).
    let (_, cfg3) = post_json(
        &app,
        "/api/settings",
        json!({ "pi": { "tools": { "web_search": false } } }),
    )
    .await;
    assert_eq!(cfg3["code"], 0);
    assert_eq!(cfg3["data"]["pi"]["tools"]["web_search"], false);
    assert_eq!(cfg3["data"]["pi"]["tools"]["bash"], true);

    // Next turn: model attempts web_search -> server REJECTS execution and SearXNG gets ZERO new queries!
    let prev_queries = searx_state.queries.lock().unwrap().len();
    ds_state.set_next_tool("web_search", json!({ "query": "blocked query" }));
    let res3 = match state
        .pi_harness
        .complete_host("host-tools", &profile, "try search", Duration::from_secs(30))
        .await
        .expect("turn 3")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(res3.tools.len(), 1);
    assert!(
        res3.tools[0].is_error,
        "web_search MUST be rejected when disabled: {:?}",
        res3.tools[0]
    );
    assert_eq!(
        searx_state.queries.lock().unwrap().len(),
        prev_queries,
        "SearXNG must not receive requests when web_search is disabled"
    );

    // 4. Independently enable `read` and disable `bash`: `read` works, `bash` & `write` rejected!
    let role_note = paths.repo_root.join("data/pi/host-tools/sample.txt");
    fs::write(&role_note, "hello-from-read-tool").unwrap();

    let (_, cfg4) = post_json(
        &app,
        "/api/settings",
        json!({ "pi": { "tools": { "bash": false, "read": true } } }),
    )
    .await;
    assert_eq!(cfg4["code"], 0);
    assert_eq!(cfg4["data"]["pi"]["tools"]["read"], true);
    assert_eq!(cfg4["data"]["pi"]["tools"]["bash"], false);
    assert_eq!(cfg4["data"]["pi"]["tools"]["web_search"], false);

    ds_state.set_next_tool("read", json!({ "path": "sample.txt" }));
    let res4 = match state
        .pi_harness
        .complete_host("host-tools", &profile, "read file", Duration::from_secs(30))
        .await
        .expect("turn 4")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(res4.tools.len(), 1);
    assert!(!res4.tools[0].is_error, "enabled read should succeed: {:?}", res4.tools[0]);
    assert!(extract_tool_text(res4.tools[0].result.as_ref()).contains("hello-from-read-tool"));

    ds_state.set_next_tool("write", json!({ "path": "nope.txt", "content": "x" }));
    let res4b = match state
        .pi_harness
        .complete_host("host-tools", &profile, "try write", Duration::from_secs(30))
        .await
        .expect("turn 4b")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(res4b.tools.len(), 1);
    assert!(res4b.tools[0].is_error, "disabled write must be rejected");
    assert!(!paths.repo_root.join("data/pi/host-tools/nope.txt").exists());

    // 5. Independently enable `write` & `edit` while keeping `read=true`, verify both execute.
    let (_, cfg5) = post_json(
        &app,
        "/api/settings",
        json!({ "pi": { "tools": { "write": true, "edit": true } } }),
    )
    .await;
    assert_eq!(cfg5["code"], 0);
    assert_eq!(cfg5["data"]["pi"]["tools"]["read"], true);
    assert_eq!(cfg5["data"]["pi"]["tools"]["write"], true);
    assert_eq!(cfg5["data"]["pi"]["tools"]["edit"], true);
    assert_eq!(cfg5["data"]["pi"]["tools"]["bash"], false);
    assert_eq!(cfg5["data"]["pi"]["tools"]["web_search"], false);

    ds_state.set_next_tool("write", json!({ "path": "created.txt", "content": "v1-text" }));
    let res5a = match state
        .pi_harness
        .complete_host("host-tools", &profile, "write file", Duration::from_secs(30))
        .await
        .expect("turn 5a")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert!(!res5a.tools[0].is_error, "enabled write should succeed: {:?}", res5a.tools[0]);
    assert_eq!(
        fs::read_to_string(paths.repo_root.join("data/pi/host-tools/created.txt")).unwrap(),
        "v1-text"
    );

    ds_state.set_next_tool(
        "edit",
        json!({ "path": "created.txt", "oldText": "v1-text", "newText": "v2-text" }),
    );
    let res5b = match state
        .pi_harness
        .complete_host("host-tools", &profile, "edit file", Duration::from_secs(30))
        .await
        .expect("turn 5b")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert!(!res5b.tools[0].is_error, "enabled edit should succeed: {:?}", res5b.tools[0]);
    assert_eq!(
        fs::read_to_string(paths.repo_root.join("data/pi/host-tools/created.txt")).unwrap(),
        "v2-text"
    );

    // 6. Turn all tools OFF -> zero tools advertised and tool calls rejected.
    let (_, cfg6) = post_json(
        &app,
        "/api/settings",
        json!({ "pi": { "tools": { "read": false, "write": false, "edit": false } } }),
    )
    .await;
    assert_eq!(cfg6["code"], 0);
    let req_idx_before = ds_state.chat_requests.lock().unwrap().len();
    ds_state.set_next_tool("read", json!({ "path": "sample.txt" }));
    let res6 = match state
        .pi_harness
        .complete_host("host-tools", &profile, "try read when all off", Duration::from_secs(30))
        .await
        .expect("turn 6")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(res6.tools.len(), 1);
    assert!(res6.tools[0].is_error, "read must be rejected when all tools are off");
    {
        let reqs = ds_state.chat_requests.lock().unwrap();
        let advertised = reqs[req_idx_before]
            .1
            .get("tools")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        assert_eq!(advertised, 0, "no tools should be advertised when all toggles are off");
    }

    state.pi_harness.stop_all().await;
    ds_handle.abort();
    searx_handle.abort();
}

#[test]
fn project_pi_bin_is_found_from_a_binary_deep_inside_the_source_tree() {
    use digital_avatar_rust::claw::pi_auth::find_project_pi_bin;

    let dir = TempDir::new().unwrap();
    let pi = dir.path().join("tools/pi/node_modules/.bin/pi");
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    fs::write(&pi, "#!/bin/sh\n").unwrap();
    let exe = dir.path().join("target/release/tuqu-avatar");

    assert_eq!(find_project_pi_bin(&exe), Some(pi));
}

#[test]
fn project_pi_bin_is_none_when_not_installed() {
    use digital_avatar_rust::claw::pi_auth::find_project_pi_bin;

    let dir = TempDir::new().unwrap();
    let exe = dir.path().join("target/release/tuqu-avatar");

    assert_eq!(find_project_pi_bin(&exe), None);
}

#[test]
fn pi_auth_inspect_and_redact_cover_corrupted_and_expired_credentials() {
    use digital_avatar_rust::claw::pi_auth::{
        StoredCredentialSummary, inspect_auth_file, redact_secrets,
    };

    let dir = TempDir::new().unwrap();
    let agent_dir = dir.path();

    // Missing file
    assert_eq!(
        inspect_auth_file(agent_dir, "openai-codex"),
        StoredCredentialSummary::Missing
    );

    // Corrupted JSON
    fs::write(agent_dir.join("auth.json"), "{ not-valid-json").unwrap();
    assert!(matches!(
        inspect_auth_file(agent_dir, "openai-codex"),
        StoredCredentialSummary::Invalid(_)
    ));

    // Expired OAuth without refresh token
    fs::write(
        agent_dir.join("auth.json"),
        json!({
            "openai-codex": {
                "type": "oauth",
                "access": "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ0ZXN0In0.c2lnbmF0dXJlMTIzNDU2",
                "refresh": "",
                "expires": 1000,
                "accountId": "acct_expired_12345"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(matches!(
        inspect_auth_file(agent_dir, "openai-codex"),
        StoredCredentialSummary::OAuth {
            expired: true,
            has_refresh: false,
            ..
        }
    ));

    // Redaction scrubs known secrets, sk- keys, Bearer tokens, JWTs, OAuth codes, and JSON tokens.
    let jwt = make_synthetic_codex_jwt("acct_redact_999");
    let raw = format!(
        "Authorization: Bearer tok_abc123456789 key=sk-secretKey987654321 jwt={jwt} \
         url=http://localhost:1455/auth/callback?code=oauth_code_secret&state=ok \
         json={{\"refresh\":\"rt_secret_xyz\"}} custom=my-custom-pass"
    );
    let cleaned = redact_secrets(&raw, &["my-custom-pass"]);
    for secret in [
        "tok_abc123456789",
        "sk-secretKey987654321",
        jwt.as_str(),
        "oauth_code_secret",
        "rt_secret_xyz",
        "my-custom-pass",
    ] {
        assert!(
            !cleaned.contains(secret),
            "redact_secrets missed {secret} in: {cleaned}"
        );
    }
}

#[tokio::test]
async fn real_pi_bash_enabled_enforces_original_blacklist_and_approval_rules() {
    let dir = TempDir::new().unwrap();
    let ds_state = MockDeepSeekState::new("done");
    let (ds_base, ds_handle) = start_mock_deepseek(ds_state.clone()).await;

    let (paths, state, app) = make_test_state(dir.path(), resolve_pi_170(), true);

    let (_, saved) = post_json(
        &app,
        "/api/settings",
        json!({
            "host_mode": "pi",
            "keys": { "deepseek": "sk-guard-test-key-12345678" },
            "base_urls": { "deepseek": ds_base },
            "pi": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "tools": {
                    "web_search": false,
                    "bash": true,
                    "read": false,
                    "edit": false,
                    "write": false
                }
            }
        }),
    )
    .await;
    assert_eq!(saved["code"], 0);

    let profile = HostProfile {
        name: "小云",
        intro: "",
        system_prompt: "test",
    };

    // Prepare directories inside the host role working directory.
    let role_dir = paths.repo_root.join("data/pi/host-guard");
    fs::create_dir_all(role_dir.join("build-headless")).unwrap();
    fs::write(role_dir.join("build-headless/keep.txt"), "stay").unwrap();
    fs::create_dir_all(role_dir.join("build-deny")).unwrap();
    fs::write(role_dir.join("build-deny/keep.txt"), "stay").unwrap();
    fs::create_dir_all(role_dir.join("build-approve")).unwrap();
    fs::write(role_dir.join("build-approve/go.txt"), "remove").unwrap();

    // 1. Default headless server mode (no UI handler): `rm -rf ./build-headless` is blocked!
    ds_state.set_next_tool("bash", json!({ "command": "rm -rf ./build-headless" }));
    let res_headless = match state
        .pi_harness
        .complete_host("host-guard", &profile, "delete headless", Duration::from_secs(30))
        .await
        .expect("headless confirm")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(res_headless.tools.len(), 1);
    assert!(res_headless.tools[0].is_error);
    assert!(
        extract_tool_text(res_headless.tools[0].result.as_ref()).contains("[tool-guard] Blocked")
    );
    assert!(role_dir.join("build-headless/keep.txt").is_file());

    // Install interactive UI handler and restart role process to pick it up.
    let confirm_decision = Arc::new(Mutex::new(false));
    let confirm_seen = Arc::new(Mutex::new(Vec::<ExtensionUiRequest>::new()));
    let dec_ref = Arc::clone(&confirm_decision);
    let seen_ref = Arc::clone(&confirm_seen);
    state
        .pi_harness
        .set_ui_handler(Some(ExtensionUiHandler::sync(move |req| {
            if req.method == "confirm" {
                seen_ref.lock().unwrap().push(req);
                return ExtensionUiReply::Confirmed(*dec_ref.lock().unwrap());
            }
            ExtensionUiReply::Ignore
        })));
    state.pi_harness.stop_all().await;

    // 2. Blacklisted commands hard-blocked WITHOUT triggering confirm!
    for cmd in [
        "rm -rf /",
        "sudo ls",
        "mkfs.ext4 /dev/null",
        "dd if=/dev/zero of=/dev/null count=1",
        "shutdown -h now",
        "reboot",
    ] {
        confirm_seen.lock().unwrap().clear();
        ds_state.set_next_tool("bash", json!({ "command": cmd }));
        let res = match state
            .pi_harness
            .complete_host("host-guard", &profile, cmd, Duration::from_secs(30))
            .await
            .expect("blacklist turn")
        {
            HostPiOutcome::Reply(r) => r,
            other => panic!("expected Reply, got {other:?}"),
        };
        assert_eq!(res.tools.len(), 1);
        assert!(res.tools[0].is_error, "blacklisted command must fail: {cmd}");
        assert!(
            extract_tool_text(res.tools[0].result.as_ref()).contains("[tool-guard] Blocked"),
            "expected [tool-guard] Blocked for {cmd}"
        );
        assert!(
            confirm_seen.lock().unwrap().is_empty(),
            "blacklisted command must NOT trigger confirm: {cmd}"
        );
    }

    // 3. Safe command executes without confirmation.
    confirm_seen.lock().unwrap().clear();
    ds_state.set_next_tool("bash", json!({ "command": "echo safe-ok" }));
    let safe_res = match state
        .pi_harness
        .complete_host("host-guard", &profile, "safe", Duration::from_secs(30))
        .await
        .expect("safe turn")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert!(!safe_res.tools[0].is_error);
    assert!(extract_tool_text(safe_res.tools[0].result.as_ref()).contains("safe-ok"));
    assert!(confirm_seen.lock().unwrap().is_empty());

    // 4. Confirm denied -> triggers confirm, blocks execution, preserves directory.
    confirm_seen.lock().unwrap().clear();
    *confirm_decision.lock().unwrap() = false;
    ds_state.set_next_tool("bash", json!({ "command": "rm -rf ./build-deny" }));
    let deny_res = match state
        .pi_harness
        .complete_host("host-guard", &profile, "deny rm", Duration::from_secs(30))
        .await
        .expect("deny turn")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert!(deny_res.tools[0].is_error);
    assert!(extract_tool_text(deny_res.tools[0].result.as_ref()).contains("[tool-guard] Blocked"));
    assert_eq!(confirm_seen.lock().unwrap().len(), 1);
    assert!(role_dir.join("build-deny/keep.txt").is_file());

    // 5. Confirm approved -> triggers confirm, executes, deletes target directory.
    confirm_seen.lock().unwrap().clear();
    *confirm_decision.lock().unwrap() = true;
    ds_state.set_next_tool("bash", json!({ "command": "rm -rf ./build-approve" }));
    let approve_res = match state
        .pi_harness
        .complete_host("host-guard", &profile, "approve rm", Duration::from_secs(30))
        .await
        .expect("approve turn")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert!(!approve_res.tools[0].is_error, "{:?}", approve_res.tools[0]);
    assert_eq!(confirm_seen.lock().unwrap().len(), 1);
    assert!(!role_dir.join("build-approve").exists());

    state.pi_harness.stop_all().await;
    ds_handle.abort();
}

#[tokio::test]
async fn real_pi_switching_provider_deepseek_and_openai_codex_takes_effect_next_turn() {
    let dir = TempDir::new().unwrap();
    let ds_state = MockDeepSeekState::new("reply-from-deepseek");
    let (ds_base, ds_handle) = start_mock_deepseek(ds_state.clone()).await;

    let codex_state = MockCodexState {
        requests: Arc::new(Mutex::new(Vec::new())),
        reply_text: Arc::new(Mutex::new("reply-from-openai-codex".to_string())),
    };
    let (codex_base, codex_handle) = start_mock_codex(codex_state.clone()).await;

    let (paths, state, app) = make_test_state(dir.path(), resolve_pi_170(), true);
    let log_start = log_offset();

    let key1 = "sk-deepseek-turn1-secret-11111111";
    let key3 = "sk-deepseek-turn3-secret-33333333";
    let codex_account = "acct_codex_live_99887766";
    let codex_jwt = make_synthetic_codex_jwt(codex_account);
    let codex_refresh = "rt_codex_refresh_secret_55443322";

    // Pre-configure models.json override for openai-codex local test server (preserving sync_deepseek_models_override!).
    fs::create_dir_all(&paths.pi_agent_dir).unwrap();
    fs::write(
        paths.pi_agent_dir.join("models.json"),
        serde_json::to_string_pretty(&json!({
            "providers": {
                "openai-codex": { "baseUrl": codex_base }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        paths.pi_agent_dir.join("auth.json"),
        serde_json::to_string_pretty(&json!({
            "openai-codex": {
                "type": "oauth",
                "access": codex_jwt,
                "refresh": codex_refresh,
                "expires": future_epoch_ms(),
                "accountId": codex_account
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let profile = HostProfile {
        name: "小云",
        intro: "",
        system_prompt: "test",
    };

    // Turn 1: DeepSeek API key
    let (_, s1) = post_json(
        &app,
        "/api/settings",
        json!({
            "host_mode": "pi",
            "keys": { "deepseek": key1 },
            "base_urls": { "deepseek": ds_base },
            "pi": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "tools": { "web_search": false, "bash": false }
            }
        }),
    )
    .await;
    assert_eq!(s1["code"], 0);
    assert_eq!(s1["data"]["pi_auth"]["providers"]["deepseek"]["ready"], true);
    assert_eq!(
        s1["data"]["pi_auth"]["providers"]["openai-codex"]["ready"],
        true
    );

    ds_state.clear_next_tool();
    let r1 = match state
        .pi_harness
        .complete_host("host-switch", &profile, "turn 1", Duration::from_secs(30))
        .await
        .expect("turn 1 deepseek")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(r1.text.trim(), "reply-from-deepseek");
    assert_eq!(ds_state.chat_requests.lock().unwrap().len(), 1);
    assert_eq!(
        ds_state.chat_requests.lock().unwrap()[0].0,
        format!("Bearer {key1}")
    );
    assert!(codex_state.requests.lock().unwrap().is_empty());

    // Switch provider to openai-codex via /api/settings -> next turn IMMEDIATELY uses OpenAI Codex OAuth!
    let (_, s2) = post_json(
        &app,
        "/api/settings",
        json!({
            "pi": { "provider": "openai-codex", "model": "gpt-6-sol" }
        }),
    )
    .await;
    assert_eq!(s2["code"], 0);
    assert_eq!(s2["data"]["pi"]["provider"], "openai-codex");

    let r2 = match state
        .pi_harness
        .complete_host("host-switch", &profile, "turn 2", Duration::from_secs(30))
        .await
        .expect("turn 2 codex")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(r2.text.trim(), "reply-from-openai-codex");
    assert_eq!(ds_state.chat_requests.lock().unwrap().len(), 1);
    {
        let creqs = codex_state.requests.lock().unwrap();
        assert_eq!(creqs.len(), 1);
        assert_eq!(creqs[0].0, format!("Bearer {codex_jwt}"));
        assert_eq!(creqs[0].1, codex_account);
    }

    // Switch back to deepseek with a NEW key -> next turn IMMEDIATELY uses key3!
    let (_, s3) = post_json(
        &app,
        "/api/settings",
        json!({
            "keys": { "deepseek": key3 },
            "pi": { "provider": "deepseek", "model": "deepseek-flash" }
        }),
    )
    .await;
    assert_eq!(s3["code"], 0);

    let r3 = match state
        .pi_harness
        .complete_host("host-switch", &profile, "turn 3", Duration::from_secs(30))
        .await
        .expect("turn 3 deepseek")
    {
        HostPiOutcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    };
    assert_eq!(r3.text.trim(), "reply-from-deepseek");
    {
        let dreqs = ds_state.chat_requests.lock().unwrap();
        assert_eq!(dreqs.len(), 2);
        assert_eq!(dreqs[1].0, format!("Bearer {key3}"));
    }

    // Confirm settings response and logs never expose any full credential.
    let (_, settings_now) = get_json(&app, "/api/settings").await;
    let settings_str = settings_now.to_string();
    let logs = take_logs_from(log_start);
    for secret in [key1, key3, codex_jwt.as_str(), codex_refresh] {
        assert!(!settings_str.contains(secret), "settings leaked {secret}");
        assert!(!logs.contains(secret), "logs leaked {secret}:\n{logs}");
    }

    state.pi_harness.stop_all().await;
    ds_handle.abort();
    codex_handle.abort();
}

#[tokio::test]
async fn real_pi_host_uses_configured_local_model_without_subscription() {
    let dir = TempDir::new().unwrap();
    let (paths, state, app) = make_test_state(dir.path(), resolve_pi_170(), true);
    let (_, initial) = get_json(&app, "/api/settings").await;
    assert!(initial["data"]["pi_providers"]["local"].is_null());
    let upstream = MockDeepSeekState::new("主播在线");
    let (base, server) = start_mock_deepseek(upstream.clone()).await;
    fs::create_dir_all(&paths.pi_agent_dir).unwrap();
    fs::write(
        paths.pi_agent_dir.join("models.json"),
        json!({"providers": {"local": {
            "baseUrl": base, "api": "openai-completions", "apiKey": "test-local-placeholder",
            "models": [{"id": "qwen4-35b-a3b", "input": ["text"]}]
        }}})
        .to_string(),
    )
    .unwrap();

    let (_, settings) = get_json(&app, "/api/settings").await;
    assert_eq!(
        settings["data"]["pi_providers"]["local"]["models"],
        json!(["qwen4-35b-a3b"])
    );
    assert!(!settings.to_string().contains("test-local-placeholder"));
    let (_, saved) = post_json(
        &app,
        "/api/settings",
        json!({"host_mode": "pi", "pi": {"provider": "local", "model": "qwen4-35b-a3b"}}),
    )
    .await;
    assert_eq!(saved["data"]["pi_auth"]["active_ready"], true);
    let (_, routes) = get_json(&app, "/api/llm/routes").await;
    assert_eq!(routes["data"]["routes"]["vision"]["ready"], false);
    let profile = HostProfile {
        name: "小云",
        intro: "",
        system_prompt: "test",
    };
    let reply = state
        .pi_harness
        .complete_host("host-local", &profile, "在吗？", Duration::from_secs(30))
        .await
        .unwrap();
    assert!(matches!(reply, HostPiOutcome::Reply(r) if r.text == "主播在线"));
    assert_eq!(
        upstream.chat_requests.lock().unwrap()[0].1["model"],
        "qwen4-35b-a3b"
    );
    state.pi_harness.stop_all().await;
    server.abort();
}

#[tokio::test]
async fn local_vision_follows_the_selected_models_input_types() {
    let dir = TempDir::new().unwrap();
    let (paths, _state, app) = make_test_state(dir.path(), "pi".into(), true);
    fs::create_dir_all(&paths.pi_agent_dir).unwrap();
    fs::write(
        paths.pi_agent_dir.join("models.json"),
        json!({"providers": {"local": {
            "baseUrl": "http://localhost/v1", "api": "openai-completions", "apiKey": "local",
            "models": [{"id": "text"}, {"id": "camera", "input": ["text", "image"]}]
        }}})
        .to_string(),
    )
    .unwrap();
    let (_, listed) = post_json(&app, "/api/settings/pi/models", json!({"provider":"local"})).await;
    assert_eq!(listed["data"]["vision"], json!(["camera"]));
    for (model, ready) in [("camera", true), ("text", false)] {
        let (_, saved) = post_json(
            &app,
            "/api/settings",
            json!({"host_mode": "pi", "pi": {"provider": "local", "model": model}}),
        )
        .await;
        assert_eq!(saved["data"]["pi_providers"]["local"]["vision"], ready);
        let (_, routes) = get_json(&app, "/api/llm/routes").await;
        assert_eq!(routes["data"]["routes"]["vision"]["ready"], ready);
    }
}
