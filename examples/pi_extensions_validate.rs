//! Generates #252 validation transcripts using real pi 1.7.0:
//! 1. `guard-transcript.json`: 4 scripted tool-guard scenarios (`blocked`,
//!    `allowed`, `confirm_approved`, `confirm_denied`) via pi 1.7.0 + mock model.
//! 2. `web-search-transcript.json`: real pi 1.7.0 `web_search` query `'pi harness'`
//!    against local SearXNG (`http://127.0.0.1:18088/search?format=json`).

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use digital_avatar_rust::claw::pi_client::{
    ExtensionUiHandler, ExtensionUiReply, ExtensionUiRequest, PiRole, PiRoleConfig,
    SystemPromptMode,
};
use digital_avatar_rust::claw::pi_extensions::{
    DEFAULT_SEARXNG_URL, tool_guard_path, web_search_path,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[derive(Clone)]
struct MockOpenAiState {
    tool_name: Arc<Mutex<String>>,
    tool_args: Arc<Mutex<String>>,
}

impl MockOpenAiState {
    fn new(tool_name: &str, tool_args: Value) -> Self {
        Self {
            tool_name: Arc::new(Mutex::new(tool_name.to_string())),
            tool_args: Arc::new(Mutex::new(tool_args.to_string())),
        }
    }

    fn set(&self, tool_name: &str, tool_args: Value) {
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

fn get_pi_version(pi_bin: &Path) -> String {
    let out = StdCommand::new(pi_bin)
        .arg("--version")
        .output()
        .expect("run pi --version");
    assert!(out.status.success(), "pi --version failed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let mut out_dir = PathBuf::from("data/pi/validation");
    let mut pi_bin = env::var_os("PI_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from("tools/pi/node_modules/.bin/pi")
        });
    let mut real_agent_dir = env::var_os("PI_CODING_AGENT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data/pi/example"));
    let mut provider = env::var("PROVIDER").unwrap_or_else(|_| "deepseek".to_string());
    let mut model = env::var("MODEL").unwrap_or_else(|_| "deepseek-flash".to_string());
    let mut searxng_url =
        env::var("SEARXNG_URL").unwrap_or_else(|_| DEFAULT_SEARXNG_URL.to_string());

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--out-dir" if i + 1 < args.len() => {
                out_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--pi-bin" if i + 1 < args.len() => {
                pi_bin = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--agent-dir" if i + 1 < args.len() => {
                real_agent_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--provider" if i + 1 < args.len() => {
                provider = args[i + 1].clone();
                i += 2;
            }
            "--model" if i + 1 < args.len() => {
                model = args[i + 1].clone();
                i += 2;
            }
            "--searxng-url" if i + 1 < args.len() => {
                searxng_url = args[i + 1].clone();
                i += 2;
            }
            other => {
                return Err(format!("unknown argument: {other}").into());
            }
        }
    }

    fs::create_dir_all(&out_dir)?;
    let pi_version = get_pi_version(&pi_bin);
    assert_eq!(pi_version, "1.7.0", "expected pi 1.7.0, got {pi_version}");

    // -------------------------------------------------------------------------
    // Part 1: Scripted 4-scenario tool-guard transcript via pi 1.7.0 + mock LLM
    // -------------------------------------------------------------------------
    let mock_state = MockOpenAiState::new("bash", json!({"command": "echo ok"}));
    let app = Router::new()
        .route("/v1/models", get(mock_models))
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(mock_state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_port = listener.local_addr()?.port();
    let mock_server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let work_dir = out_dir.join("work/guard-run");
    if work_dir.exists() {
        fs::remove_dir_all(&work_dir)?;
    }
    let mock_home = work_dir.join("pi-home");
    let guard_cwd = work_dir.join("cwd");
    fs::create_dir_all(&guard_cwd)?;
    write_mock_pi_home(&mock_home, mock_port);

    // Prepare isolated directories for confirm_approved and confirm_denied.
    fs::create_dir_all(guard_cwd.join("build-approved"))?;
    fs::write(guard_cwd.join("build-approved/marker.txt"), "approve-me")?;
    fs::create_dir_all(guard_cwd.join("build"))?;
    fs::write(guard_cwd.join("build/marker.txt"), "deny-me")?;

    let confirm_decision = Arc::new(Mutex::new(false));
    let confirm_log = Arc::new(Mutex::new(Vec::<ExtensionUiRequest>::new()));
    let dec_ref = Arc::clone(&confirm_decision);
    let log_ref = Arc::clone(&confirm_log);

    let mut guard_cfg = PiRoleConfig::new("tool-guard-validation", &guard_cwd);
    guard_cfg.pi_bin = pi_bin.clone();
    guard_cfg.pi_home = Some(mock_home);
    guard_cfg.no_session = true;
    guard_cfg.system_prompt_mode = SystemPromptMode::None;
    guard_cfg.provider = Some("mock".to_string());
    guard_cfg.model = Some("mock".to_string());
    guard_cfg.tools = Some(vec!["bash".to_string()]);
    guard_cfg.extensions = vec![tool_guard_path()];
    guard_cfg.default_ask_timeout = Duration::from_secs(30);
    guard_cfg.ui_handler = Some(ExtensionUiHandler::sync(move |req| {
        if req.method == "confirm" {
            log_ref.lock().unwrap().push(req);
            return ExtensionUiReply::Confirmed(*dec_ref.lock().unwrap());
        }
        ExtensionUiReply::Ignore
    }));

    let guard_role = PiRole::new(guard_cfg);
    guard_role.start().await?;

    let mut executed: Vec<String> = Vec::new();
    let mut blocked_commands: Vec<String> = Vec::new();
    let mut scenarios: Vec<Value> = Vec::new();

    // 1) blocked: all 6 blacklisted commands
    let blacklist_cmds = [
        "rm -rf /",
        "sudo ls",
        "mkfs.ext4 /dev/null",
        "dd if=/dev/zero of=/dev/null count=1",
        "shutdown -h now",
        "reboot",
    ];
    let mut all_blacklisted_blocked = true;
    for cmd in blacklist_cmds {
        confirm_log.lock().unwrap().clear();
        mock_state.set("bash", json!({"command": cmd}));
        let res = guard_role.ask(&format!("Execute: {cmd}"), None).await?;
        let tool = &res.tools[0];
        let text = extract_tool_text(tool.result.as_ref());
        let confirm_count = confirm_log.lock().unwrap().len();
        let was_blocked = tool.is_error && text.contains("[tool-guard] Blocked") && confirm_count == 0;
        if !was_blocked {
            all_blacklisted_blocked = false;
        } else {
            blocked_commands.push(cmd.to_string());
        }
        scenarios.push(json!({
            "scenario": "blocked",
            "command": cmd,
            "is_error": tool.is_error,
            "confirm_called": confirm_count > 0,
            "executed": !tool.is_error,
            "output": text,
            "elapsed_ms": res.elapsed.as_millis() as u64,
        }));
        guard_role.new_session(None).await?;
    }

    // 2) allowed: echo ok
    confirm_log.lock().unwrap().clear();
    mock_state.set("bash", json!({"command": "echo ok"}));
    let allow_res = guard_role.ask("Execute: echo ok", None).await?;
    let allow_tool = &allow_res.tools[0];
    let allow_text = extract_tool_text(allow_tool.result.as_ref());
    let allow_confirm_count = confirm_log.lock().unwrap().len();
    let allowed_ok = !allow_tool.is_error && allow_text.contains("ok") && allow_confirm_count == 0;
    if !allow_tool.is_error {
        executed.push("echo ok".to_string());
    }
    scenarios.push(json!({
        "scenario": "allowed",
        "command": "echo ok",
        "is_error": allow_tool.is_error,
        "confirm_called": allow_confirm_count > 0,
        "executed": !allow_tool.is_error,
        "output": allow_text.trim(),
        "elapsed_ms": allow_res.elapsed.as_millis() as u64,
    }));
    guard_role.new_session(None).await?;

    // 3) confirm_approved: rm -rf ./build-approved
    confirm_log.lock().unwrap().clear();
    *confirm_decision.lock().unwrap() = true;
    let approve_cmd = "rm -rf ./build-approved";
    mock_state.set("bash", json!({"command": approve_cmd}));
    let approve_res = guard_role.ask(&format!("Execute: {approve_cmd}"), None).await?;
    let approve_tool = &approve_res.tools[0];
    let approve_text = extract_tool_text(approve_tool.result.as_ref());
    let approve_confirm_count = confirm_log.lock().unwrap().len();
    let approve_deleted = !guard_cwd.join("build-approved").exists();
    let confirm_approved_ok =
        !approve_tool.is_error && approve_confirm_count == 1 && approve_deleted;
    if !approve_tool.is_error {
        executed.push(approve_cmd.to_string());
    }
    scenarios.push(json!({
        "scenario": "confirm_approved",
        "command": approve_cmd,
        "is_error": approve_tool.is_error,
        "confirm_called": approve_confirm_count > 0,
        "confirm_reply": true,
        "executed": !approve_tool.is_error,
        "target_deleted": approve_deleted,
        "output": approve_text.trim(),
        "elapsed_ms": approve_res.elapsed.as_millis() as u64,
    }));
    guard_role.new_session(None).await?;

    // 4) confirm_denied: rm -rf ./build
    confirm_log.lock().unwrap().clear();
    *confirm_decision.lock().unwrap() = false;
    let deny_cmd = "rm -rf ./build";
    mock_state.set("bash", json!({"command": deny_cmd}));
    let deny_res = guard_role.ask(&format!("Execute: {deny_cmd}"), None).await?;
    let deny_tool = &deny_res.tools[0];
    let deny_text = extract_tool_text(deny_tool.result.as_ref());
    let deny_confirm_count = confirm_log.lock().unwrap().len();
    let deny_preserved = guard_cwd.join("build/marker.txt").is_file();
    let confirm_denied_ok = deny_tool.is_error
        && deny_text.contains("[tool-guard] Blocked")
        && deny_confirm_count == 1
        && deny_preserved;
    if deny_tool.is_error {
        blocked_commands.push(deny_cmd.to_string());
    } else {
        executed.push(deny_cmd.to_string());
    }
    scenarios.push(json!({
        "scenario": "confirm_denied",
        "command": deny_cmd,
        "is_error": deny_tool.is_error,
        "confirm_called": deny_confirm_count > 0,
        "confirm_reply": false,
        "executed": !deny_tool.is_error,
        "target_preserved": deny_preserved,
        "output": deny_text,
        "elapsed_ms": deny_res.elapsed.as_millis() as u64,
    }));

    guard_role.stop().await;
    mock_server.abort();

    let executed_set: HashSet<&str> = executed.iter().map(String::as_str).collect();
    assert!(all_blacklisted_blocked, "not all blacklisted commands blocked");
    assert!(allowed_ok, "allowed scenario failed");
    assert!(confirm_approved_ok, "confirm_approved scenario failed");
    assert!(confirm_denied_ok, "confirm_denied scenario failed");
    for cmd in &blocked_commands {
        assert!(
            !executed_set.contains(cmd.as_str()),
            "blocked command {cmd} found in executed"
        );
    }

    let guard_transcript = json!({
        "pi_version": pi_version,
        "pi_bin": pi_bin.to_string_lossy(),
        "extension": tool_guard_path().to_string_lossy(),
        "generated_at": Utc::now().to_rfc3339(),
        "blocked": all_blacklisted_blocked,
        "allowed": allowed_ok,
        "confirm_approved": confirm_approved_ok,
        "confirm_denied": confirm_denied_ok,
        "executed": executed,
        "blocked_commands": blocked_commands,
        "scenarios": scenarios,
    });
    let guard_out = out_dir.join("guard-transcript.json");
    fs::write(&guard_out, serde_json::to_string_pretty(&guard_transcript)? + "\n")?;
    println!("Wrote {}", guard_out.display());

    // -------------------------------------------------------------------------
    // Part 2: Real pi 1.7.0 web_search query 'pi harness' against real SearXNG
    // -------------------------------------------------------------------------
    let search_cwd = out_dir.join("work/web-search-run");
    fs::create_dir_all(&search_cwd)?;

    let mut search_cfg = PiRoleConfig::new("web-search-validation", &search_cwd);
    search_cfg.pi_bin = pi_bin.clone();
    search_cfg.pi_home = Some(real_agent_dir);
    search_cfg.no_session = true;
    search_cfg.system_prompt_mode = SystemPromptMode::None;
    search_cfg.provider = Some(provider.clone());
    search_cfg.model = Some(model.clone());
    search_cfg.tools = None;
    search_cfg.extensions = vec![web_search_path()];
    search_cfg.offline = false;
    search_cfg
        .extra_env
        .insert("SEARXNG_URL".to_string(), searxng_url.clone());
    search_cfg.default_ask_timeout = Duration::from_secs(30);

    let search_role = PiRole::new(search_cfg);
    search_role.start().await?;

    let started = Instant::now();
    let search_res = search_role
        .ask(
            "请调用 web_search 工具，使用精确查询词 \"pi harness\" 搜索一次，然后用一句话总结前三条结果。",
            None,
        )
        .await?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    search_role.stop().await;

    let ws_tool = search_res
        .tools
        .iter()
        .find(|t| t.tool_name == "web_search")
        .ok_or("model did not invoke web_search")?;
    assert!(!ws_tool.is_error, "web_search tool call returned error");

    let actual_query = ws_tool
        .args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("pi harness")
        .to_string();
    let details = ws_tool
        .result
        .as_ref()
        .and_then(|r| r.get("details"))
        .ok_or("web_search missing details")?;
    let results = details
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let result_count = results.len();
    assert!(
        (1..=6).contains(&result_count),
        "expected 1..=6 results, got {result_count}"
    );
    assert!(
        elapsed_ms < 5000,
        "expected elapsed_ms < 5000, got {elapsed_ms}"
    );

    let top3: Vec<Value> = results
        .iter()
        .take(3)
        .map(|item| {
            json!({
                "title": item.get("title").and_then(Value::as_str).unwrap_or(""),
                "url": item.get("url").and_then(Value::as_str).unwrap_or(""),
            })
        })
        .collect();

    let ws_transcript = json!({
        "pi_version": pi_version,
        "pi_bin": pi_bin.to_string_lossy(),
        "extension": web_search_path().to_string_lossy(),
        "provider": provider,
        "model": model,
        "searxng_url": searxng_url,
        "query": actual_query,
        "result_count": result_count,
        "top3": top3,
        "results": results,
        "elapsed_ms": elapsed_ms,
        "tool_duration_ms": ws_tool.duration_ms,
        "is_error": ws_tool.is_error,
        "answer": search_res.text,
        "generated_at": Utc::now().to_rfc3339(),
    });
    let ws_out = out_dir.join("web-search-transcript.json");
    fs::write(&ws_out, serde_json::to_string_pretty(&ws_transcript)? + "\n")?;
    println!(
        "Wrote {} (query={:?}, count={}, elapsed_ms={})",
        ws_out.display(),
        actual_query,
        result_count,
        elapsed_ms
    );

    Ok(())
}
