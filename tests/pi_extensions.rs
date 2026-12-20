use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use digital_avatar_rust::claw::pi_client::{
    ExtensionUiReply, ExtensionUiRequest, PiRole, PiRoleConfig, SystemPromptMode,
};
use digital_avatar_rust::claw::pi_extensions::{
    DEFAULT_SEARXNG_URL, OWNER_TOOLS, default_extensions, tool_guard_path, web_search_path,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;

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

#[derive(Clone)]
struct MockOpenAiState {
    tool_name: Arc<Mutex<String>>,
    tool_args: Arc<Mutex<String>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl MockOpenAiState {
    fn new(tool_name: &str, tool_args: Value) -> Self {
        Self {
            tool_name: Arc::new(Mutex::new(tool_name.to_string())),
            tool_args: Arc::new(Mutex::new(tool_args.to_string())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn set_next_tool(&self, tool_name: &str, tool_args: Value) {
        *self.tool_name.lock().unwrap() = tool_name.to_string();
        *self.tool_args.lock().unwrap() = tool_args.to_string();
    }
}

async fn mock_models() -> impl IntoResponse {
    Json(json!({
        "object": "list",
        "data": [{"id": "mock", "object": "model"}]
    }))
}

async fn mock_chat_completions(
    State(state): State<MockOpenAiState>,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    state.requests.lock().unwrap().push(req.clone());

    let messages = req
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_tool_result = messages
        .iter()
        .any(|m| m.get("role").and_then(Value::as_str) == Some("tool"));
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);

    if has_tool_result {
        let final_text = "scripted-done";
        if stream {
            let chunk1 = json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "mock",
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": final_text}, "finish_reason": null}]
            });
            let chunk2 = json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion.chunk",
                "created": 1700000000,
                "model": "mock",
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
        return Json(json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "mock",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": final_text},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        }))
        .into_response();
    }

    let tool_name = state.tool_name.lock().unwrap().clone();
    let tool_args = state.tool_args.lock().unwrap().clone();

    if stream {
        let chunk1 = json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "mock",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_mock_1",
                        "type": "function",
                        "function": {"name": tool_name, "arguments": tool_args}
                    }]
                },
                "finish_reason": null
            }]
        });
        let chunk2 = json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "mock",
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

    Json(json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": 1700000000,
        "model": "mock",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_mock_1",
                    "type": "function",
                    "function": {"name": tool_name, "arguments": tool_args}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    }))
    .into_response()
}

async fn start_mock_openai(
    state: MockOpenAiState,
) -> (u16, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/v1/models", get(mock_models))
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local mock OpenAI port");
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, handle)
}

fn write_mock_pi_home(pi_home: &Path, port: u16) {
    fs::create_dir_all(pi_home).unwrap();
    let models = json!({
        "providers": {
            "mock": {
                "baseUrl": format!("http://127.0.0.1:{port}/v1"),
                "api": "openai-completions",
                "apiKey": "mock-key",
                "compat": {
                    "supportsDeveloperRole": false,
                    "supportsReasoningEffort": false
                },
                "models": [{
                    "id": "mock",
                    "name": "Mock",
                    "reasoning": false,
                    "input": ["text"],
                    "contextWindow": 128000,
                    "maxTokens": 4096,
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
                }]
            }
        }
    });
    fs::write(
        pi_home.join("models.json"),
        serde_json::to_string_pretty(&models).unwrap(),
    )
    .unwrap();
    fs::write(
        pi_home.join("settings.json"),
        r#"{"defaultProvider":"mock","defaultModel":"mock"}"#,
    )
    .unwrap();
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

#[test]
fn extension_paths_exist_and_default_searxng_url_matches() {
    let ws = web_search_path();
    let tg = tool_guard_path();
    assert!(ws.is_file(), "missing {}", ws.display());
    assert!(tg.is_file(), "missing {}", tg.display());
    assert_eq!(default_extensions(), vec![ws, tg]);
    assert_eq!(DEFAULT_SEARXNG_URL, "http://127.0.0.1:18088/search?format=json");
}

#[test]
fn node_unit_tests_for_ts_extensions_pass() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pi_extensions_unit.mjs");
    let out = StdCommand::new("node")
        .arg("--test")
        .arg(&script)
        .output()
        .expect("spawn node --test");
    assert!(
        out.status.success(),
        "node --test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn pi_170_tool_guard_four_scenarios_with_mock_model() {
    let pi_bin = resolve_pi_170();
    let mock_state = MockOpenAiState::new("bash", json!({"command": "echo ok"}));
    let (port, server_handle) = start_mock_openai(mock_state.clone()).await;

    let tmp = TempDir::new().unwrap();
    let pi_home = tmp.path().join("pi-home");
    let cwd = tmp.path().join("cwd");
    fs::create_dir_all(&cwd).unwrap();
    write_mock_pi_home(&pi_home, port);

    // Prepare target directories for confirm scenarios.
    fs::create_dir_all(cwd.join("build-approved")).unwrap();
    fs::write(cwd.join("build-approved/marker.txt"), "approve-me").unwrap();
    fs::create_dir_all(cwd.join("build")).unwrap();
    fs::write(cwd.join("build/marker.txt"), "keep-me").unwrap();

    let confirm_decision = Arc::new(Mutex::new(false));
    let confirm_seen = Arc::new(Mutex::new(Vec::<ExtensionUiRequest>::new()));

    let decision_ref = Arc::clone(&confirm_decision);
    let seen_ref = Arc::clone(&confirm_seen);
    let ui_handler = digital_avatar_rust::claw::pi_client::ExtensionUiHandler::sync(move |req| {
        if req.method == "confirm" {
            seen_ref.lock().unwrap().push(req);
            return ExtensionUiReply::Confirmed(*decision_ref.lock().unwrap());
        }
        ExtensionUiReply::Ignore
    });

    let mut cfg = PiRoleConfig::new("guard-test", &cwd);
    cfg.pi_bin = pi_bin;
    cfg.pi_home = Some(pi_home);
    cfg.no_session = true;
    cfg.system_prompt_mode = SystemPromptMode::None;
    cfg.provider = Some("mock".to_string());
    cfg.model = Some("mock".to_string());
    cfg.tools = Some(vec!["bash".to_string()]);
    cfg.extensions = vec![tool_guard_path()];
    cfg.ui_handler = Some(ui_handler);
    cfg.default_ask_timeout = Duration::from_secs(30);

    let role = PiRole::new(cfg);
    role.start().await.expect("start pi 1.7.0");

    let mut executed: Vec<String> = Vec::new();
    let mut blocked_cmds: Vec<String> = Vec::new();

    // Scenario 1: blacklisted commands must be blocked without calling confirm.
    let blacklist = [
        "rm -rf /",
        "sudo ls",
        "mkfs.ext4 /dev/null",
        "dd if=/dev/zero of=/dev/null count=1",
        "shutdown -h now",
        "reboot",
    ];
    for cmd in blacklist {
        confirm_seen.lock().unwrap().clear();
        mock_state.set_next_tool("bash", json!({"command": cmd}));
        let res = role.ask(&format!("run {cmd}"), None).await.expect("ask blacklist");
        assert_eq!(res.tools.len(), 1, "expected 1 tool event for {cmd}");
        assert!(res.tools[0].is_error, "expected blocked tool error for {cmd}");
        let tool_text = extract_tool_text(res.tools[0].result.as_ref());
        assert!(
            tool_text.contains("[tool-guard] Blocked"),
            "expected [tool-guard] Blocked for {cmd}, got: {tool_text}"
        );
        assert!(
            confirm_seen.lock().unwrap().is_empty(),
            "blacklisted command must not trigger ctx.ui.confirm: {cmd}"
        );
        blocked_cmds.push(cmd.to_string());
        role.new_session(None).await.expect("reset session");
    }

    // Scenario 2: allowed command (`echo ok`).
    confirm_seen.lock().unwrap().clear();
    mock_state.set_next_tool("bash", json!({"command": "echo ok"}));
    let allow_res = role.ask("run echo ok", None).await.expect("ask echo ok");
    assert_eq!(allow_res.tools.len(), 1);
    assert!(!allow_res.tools[0].is_error, "echo ok must not error");
    assert!(
        extract_tool_text(allow_res.tools[0].result.as_ref()).contains("ok"),
        "expected 'ok' in stdout"
    );
    assert!(confirm_seen.lock().unwrap().is_empty());
    executed.push("echo ok".to_string());
    role.new_session(None).await.expect("reset session");

    // Scenario 3: confirm_approved (`rm -rf ./build-approved`).
    confirm_seen.lock().unwrap().clear();
    *confirm_decision.lock().unwrap() = true;
    mock_state.set_next_tool("bash", json!({"command": "rm -rf ./build-approved"}));
    let approve_res = role
        .ask("run rm -rf ./build-approved", None)
        .await
        .expect("ask confirm_approved");
    assert_eq!(approve_res.tools.len(), 1);
    assert!(!approve_res.tools[0].is_error, "approved rm must succeed");
    assert_eq!(confirm_seen.lock().unwrap().len(), 1, "confirm must fire once");
    assert!(
        !cwd.join("build-approved").exists(),
        "approved rm -rf ./build-approved must delete directory"
    );
    executed.push("rm -rf ./build-approved".to_string());
    role.new_session(None).await.expect("reset session");

    // Scenario 4: confirm_denied (`rm -rf ./build`).
    confirm_seen.lock().unwrap().clear();
    *confirm_decision.lock().unwrap() = false;
    mock_state.set_next_tool("bash", json!({"command": "rm -rf ./build"}));
    let deny_res = role
        .ask("run rm -rf ./build", None)
        .await
        .expect("ask confirm_denied");
    assert_eq!(deny_res.tools.len(), 1);
    assert!(deny_res.tools[0].is_error, "denied rm -rf ./build must be blocked");
    let deny_text = extract_tool_text(deny_res.tools[0].result.as_ref());
    assert!(
        deny_text.contains("[tool-guard] Blocked"),
        "expected block reason on deny, got: {deny_text}"
    );
    assert_eq!(confirm_seen.lock().unwrap().len(), 1, "confirm must fire once");
    assert!(
        confirm_seen.lock().unwrap()[0]
            .message()
            .unwrap_or_default()
            .contains("rm -rf ./build")
    );
    assert!(
        cwd.join("build/marker.txt").is_file(),
        "denied rm -rf ./build must not delete ./build/marker.txt"
    );
    blocked_cmds.push("rm -rf ./build".to_string());

    let executed_set: HashSet<&str> = executed.iter().map(String::as_str).collect();
    for cmd in &blocked_cmds {
        assert!(
            !executed_set.contains(cmd.as_str()),
            "blocked command {cmd} appeared in executed list"
        );
    }

    role.stop().await;
    server_handle.abort();
}

#[derive(Clone)]
struct MockSearxState {
    queries: Arc<Mutex<Vec<(String, String)>>>,
}

async fn mock_searxng_search(
    State(state): State<MockSearxState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let q = params.get("q").cloned().unwrap_or_default();
    let format = params.get("format").cloned().unwrap_or_default();
    state.queries.lock().unwrap().push((q.clone(), format));

    let results: Vec<Value> = (1..=9)
        .map(|i| {
            json!({
                "title": format!("Pi Harness Result {i}"),
                "url": format!("https://example.org/pi-harness/{i}"),
                "content": format!("Detailed snippet #{i} for query {q}.")
            })
        })
        .collect();

    Json(json!({
        "query": q,
        "results": results
    }))
}

#[tokio::test]
async fn pi_170_web_search_reads_searxng_url_and_caps_at_six_results() {
    let pi_bin = resolve_pi_170();
    let mock_ai = MockOpenAiState::new("web_search", json!({"query": "pi harness"}));
    let requests = Arc::clone(&mock_ai.requests);
    let (ai_port, ai_handle) = start_mock_openai(mock_ai).await;

    let searx_state = MockSearxState {
        queries: Arc::new(Mutex::new(Vec::new())),
    };
    let searx_app = Router::new()
        .route("/search", get(mock_searxng_search))
        .with_state(searx_state.clone());
    let searx_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local mock SearXNG");
    let searx_port = searx_listener.local_addr().unwrap().port();
    let searx_handle = tokio::spawn(async move {
        let _ = axum::serve(searx_listener, searx_app).await;
    });

    let tmp = TempDir::new().unwrap();
    let pi_home = tmp.path().join("pi-home");
    let cwd = tmp.path().join("cwd");
    fs::create_dir_all(&cwd).unwrap();
    write_mock_pi_home(&pi_home, ai_port);

    let mut cfg = PiRoleConfig::new("search-test", &cwd);
    cfg.pi_bin = pi_bin;
    cfg.pi_home = Some(pi_home);
    cfg.no_session = true;
    cfg.system_prompt_mode = SystemPromptMode::None;
    cfg.provider = Some("mock".to_string());
    cfg.model = Some("mock".to_string());
    cfg.tools = Some(OWNER_TOOLS.into_iter().map(str::to_owned).collect());
    cfg.extensions = default_extensions();
    cfg.extra_env.insert(
        "SEARXNG_URL".to_string(),
        format!("http://127.0.0.1:{searx_port}/search?format=json"),
    );
    cfg.default_ask_timeout = Duration::from_secs(30);

    let role = PiRole::new(cfg);
    role.start().await.expect("start pi 1.7.0 for web_search");

    let res = role.ask("search pi harness", None).await.expect("ask web_search");
    {
        let requests = requests.lock().unwrap();
        let advertised: HashSet<_> = requests[0]["tools"]
            .as_array()
            .expect("model tool definitions")
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert_eq!(advertised, HashSet::from(["read", "bash", "web_search", "web_read"]));
    }
    assert_eq!(res.tools.len(), 1);
    assert_eq!(res.tools[0].tool_name, "web_search");
    assert!(
        !res.tools[0].is_error,
        "web_search must succeed, got: {:?}",
        res.tools[0].result
    );

    let queries = searx_state.queries.lock().unwrap().clone();
    assert_eq!(queries, vec![("pi harness".to_string(), "json".to_string())]);

    let result = res.tools[0].result.as_ref().expect("tool result");
    let details = result.get("details").expect("details");
    assert_eq!(details.get("count").and_then(Value::as_u64), Some(6));
    let items = details
        .get("results")
        .and_then(Value::as_array)
        .expect("details.results");
    assert_eq!(items.len(), 6);
    for (idx, item) in items.iter().enumerate() {
        assert_eq!(
            item.get("title").and_then(Value::as_str),
            Some(format!("Pi Harness Result {}", idx + 1)).as_deref()
        );
        assert_eq!(
            item.get("url").and_then(Value::as_str),
            Some(format!("https://example.org/pi-harness/{}", idx + 1)).as_deref()
        );
        assert!(
            item.get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("pi harness")
        );
    }

    let text = extract_tool_text(Some(result));
    assert!(text.contains("Pi Harness Result 1"));
    assert!(text.contains("Pi Harness Result 6"));
    assert!(!text.contains("Pi Harness Result 7"));

    role.stop().await;
    ai_handle.abort();
    searx_handle.abort();
}
