use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const MAX_OUTPUT: usize = 200_000;

pub fn expand_placeholders(raw: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());
    re.replace_all(raw, |caps: &regex::Captures| {
        env::var(&caps[1]).unwrap_or_default()
    })
    .into_owned()
}

fn expand_map(val: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = val.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), expand_placeholders(s));
            }
        }
    }
    out
}

fn resolve_cwd(entry: &Value, repo_dir: &Path) -> PathBuf {
    if let Some(cwd) = entry.get("cwd").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(expand_placeholders(cwd));
        if p.is_absolute() {
            return p;
        }
        return repo_dir.join(p);
    }
    repo_dir.to_path_buf()
}

fn short_text(s: &str, limit: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn parse_sse_jsonrpc(body: &str, expected_id: u64) -> Option<Value> {
    let normalized = body.replace("\r\n", "\n");
    let mut candidate = None;
    for block in normalized.split("\n\n") {
        let data: String = block
            .lines()
            .filter_map(|l| l.strip_prefix("data:").map(|r| r.trim_start()))
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(&data) {
            if val.is_object() {
                if val.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
                    return Some(val);
                }
                candidate = Some(val);
            }
        }
    }
    candidate
}

async fn mcp_http_roundtrip(
    client: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
    session_id: &mut Option<String>,
    protocol_version: Option<&str>,
    payload: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let mut req = client.post(url).timeout(timeout).json(payload);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(sid) = session_id.as_deref() {
        req = req.header("Mcp-Session-Id", sid);
    }
    if let Some(pv) = protocol_version {
        req = req.header("MCP-Protocol-Version", pv);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("连不上 MCP HTTP：{e}"))?;
    let status = resp.status();
    if let Some(sid) = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
    {
        *session_id = Some(sid.to_string());
    }
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "MCP HTTP 返回 {}：{}",
            status.as_u16(),
            short_text(&body, 300)
        ));
    }
    if status.as_u16() == 202 || body.trim().is_empty() {
        return Ok(json!({}));
    }
    let reply = if ct.contains("text/event-stream") {
        let id = payload.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        parse_sse_jsonrpc(&body, id)
            .ok_or_else(|| "MCP HTTP 的 SSE 回答里没有 JSON-RPC 结果".to_string())?
    } else {
        serde_json::from_str::<Value>(&body)
            .map_err(|_| format!("MCP HTTP 回答不是 JSON：{}", short_text(&body, 300)))?
    };
    if let Some(err) = reply.get("error") {
        let code = err.get("code").cloned().unwrap_or(Value::Null);
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| err.to_string());
        return Err(format!("MCP 报错（{code}）：{}", short_text(&msg, 300)));
    }
    Ok(reply.get("result").cloned().unwrap_or_else(|| json!({})))
}

async fn run_mcp_http(
    entry: &Value,
    op: McpOp<'_>,
    timeout: Duration,
) -> Result<Value, String> {
    let url = expand_placeholders(
        entry
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "MCP 缺少 url".to_string())?,
    );
    let mut headers = expand_map(entry.get("headers"));
    let token = expand_placeholders(entry.get("token").and_then(|v| v.as_str()).unwrap_or(""));
    if !token.is_empty() && !headers.keys().any(|k| k.eq_ignore_ascii_case("authorization")) {
        headers.insert("Authorization".to_string(), format!("Bearer {token}"));
    }
    headers
        .entry("Accept".to_string())
        .or_insert_with(|| "application/json, text/event-stream".to_string());
    headers
        .entry("User-Agent".to_string())
        .or_insert_with(|| "digital-talking/1.0".to_string());

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let mut session_id = None;

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "digital-talking", "version": "1.0" }
        }
    });
    let init_res = mcp_http_roundtrip(
        &client,
        &url,
        &headers,
        &mut session_id,
        None,
        &init_req,
        timeout,
    )
    .await?;
    let proto = init_res
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or(PROTOCOL_VERSION)
        .to_string();

    let notify = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let _ = mcp_http_roundtrip(
        &client,
        &url,
        &headers,
        &mut session_id,
        Some(&proto),
        &notify,
        timeout,
    )
    .await;

    match op {
        McpOp::Probe => {
            let mut tools = Vec::new();
            let mut params = json!({});
            for id in 2..52 {
                let request = json!({"jsonrpc":"2.0", "id":id, "method":"tools/list", "params":params});
                let page = mcp_http_roundtrip(
                    &client, &url, &headers, &mut session_id, Some(&proto), &request, timeout,
                ).await?;
                let Some(next) = append_tool_page(&mut tools, &page) else { break };
                params = next;
            }
            Ok(tool_list_view(&init_res, tools))
        }
        McpOp::Call { tool, arguments } => {
            let call_req = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": tool,
                    "arguments": arguments,
                }
            });
            mcp_http_roundtrip(
                &client,
                &url,
                &headers,
                &mut session_id,
                Some(&proto),
                &call_req,
                timeout,
            )
            .await
        }
    }
}

async fn run_mcp_stdio(
    entry: &Value,
    repo_dir: &Path,
    op: McpOp<'_>,
    timeout: Duration,
) -> Result<Value, String> {
    let cmd_arr = entry
        .get("command")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "MCP 缺少 command".to_string())?;
    let parts: Vec<String> = cmd_arr
        .iter()
        .filter_map(|v| v.as_str().map(expand_placeholders))
        .collect();
    if parts.is_empty() {
        return Err("MCP command 不能为空".to_string());
    }
    let cwd = resolve_cwd(entry, repo_dir);
    if !cwd.is_dir() {
        return Err(format!("工作目录不存在：{}", cwd.display()));
    }

    let mut cmd = Command::new(&parts[0]);
    cmd.args(&parts[1..])
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in expand_map(entry.get("env")) {
        cmd.env(k, v);
    }
    let token = expand_placeholders(entry.get("token").and_then(|v| v.as_str()).unwrap_or(""));
    if !token.is_empty() {
        cmd.env("INTEGRATION_TOKEN", token);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 MCP server 失败（{}）：{e}", parts[0]))?;
    let mut stdin = child.stdin.take().ok_or("无法打开 MCP stdin")?;
    let stdout = child.stdout.take().ok_or("无法打开 MCP stdout")?;
    let mut reader = BufReader::new(stdout).lines();

    async fn roundtrip(
        stdin: &mut tokio::process::ChildStdin,
        reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        msg: &Value,
        expected_id: u64,
        timeout: Duration,
    ) -> Result<Value, String> {
        let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("写不进 MCP server：{e}"))?;
        stdin.flush().await.map_err(|e| format!("写不进 MCP server：{e}"))?;

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(format!("MCP server 在 {} 秒内没有回答", timeout.as_secs_f64()));
            }
            let remaining = deadline - now;
            let next_line = tokio::time::timeout(remaining, reader.next_line())
                .await
                .map_err(|_| format!("MCP server 在 {} 秒内没有回答", timeout.as_secs_f64()))?
                .map_err(|e| format!("读取 MCP server 输出失败：{e}"))?;
            let Some(raw) = next_line else {
                return Err("MCP server 已退出".to_string());
            };
            let Ok(reply) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if !reply.is_object() {
                continue;
            }
            if reply.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
                if let Some(err) = reply.get("error") {
                    let code = err.get("code").cloned().unwrap_or(Value::Null);
                    let m = err
                        .get("message")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| err.to_string());
                    return Err(format!("MCP 报错（{code}）：{}", short_text(&m, 300)));
                }
                return Ok(reply.get("result").cloned().unwrap_or_else(|| json!({})));
            }
            if let (Some(method), Some(req_id)) = (reply.get("method").and_then(|v| v.as_str()), reply.get("id")) {
                let resp = if method == "ping" {
                    json!({ "jsonrpc": "2.0", "id": req_id, "result": {} })
                } else {
                    json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": -32601, "message": "method not supported" } })
                };
                let mut s = serde_json::to_string(&resp).unwrap_or_default();
                s.push('\n');
                let _ = stdin.write_all(s.as_bytes()).await;
                let _ = stdin.flush().await;
            }
        }
    }

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "digital-talking", "version": "1.0" }
        }
    });
    let init_res = roundtrip(&mut stdin, &mut reader, &init_req, 1, timeout).await?;
    let notify = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
    let _ = stdin.write_all(notify.as_bytes()).await;
    let _ = stdin.flush().await;

    let result = match op {
        McpOp::Probe => {
            let mut tools = Vec::new();
            let mut params = json!({});
            for id in 2..52 {
                let request = json!({"jsonrpc":"2.0", "id":id, "method":"tools/list", "params":params});
                let page = roundtrip(&mut stdin, &mut reader, &request, id, timeout).await?;
                let Some(next) = append_tool_page(&mut tools, &page) else { break };
                params = next;
            }
            Ok(tool_list_view(&init_res, tools))
        }
        McpOp::Call { tool, arguments } => {
            let call_req = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": tool,
                    "arguments": arguments,
                }
            });
            roundtrip(&mut stdin, &mut reader, &call_req, 2, timeout).await
        }
    };

    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let _ = child.kill().await;
    result
}

fn append_tool_page(tools: &mut Vec<Value>, page: &Value) -> Option<Value> {
    tools.extend(page["tools"].as_array().into_iter().flatten().map(|tool| {
        json!({
            "name": tool["name"],
            "description": tool.get("description").cloned().unwrap_or_else(|| json!("")),
        })
    }));
    page["nextCursor"].as_str().filter(|cursor| !cursor.is_empty())
        .map(|cursor| json!({"cursor": cursor}))
}

fn tool_list_view(info: &Value, tools: Vec<Value>) -> Value {
    json!({
        "protocol": info["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION),
        "server": info.get("serverInfo").cloned().unwrap_or_else(|| json!({})),
        "info": info,
        "tools": tools,
    })
}

enum McpOp<'a> {
    Probe,
    Call { tool: &'a str, arguments: &'a Value },
}

pub async fn probe_mcp(entry: &Value, repo_dir: &Path, timeout_override: Option<f64>) -> Result<Value, String> {
    let secs = timeout_override
        .or_else(|| entry.get("timeout").and_then(|v| v.as_f64()))
        .unwrap_or(30.0)
        .clamp(1.0, 300.0);
    let timeout = Duration::from_secs_f64(secs);
    match entry.get("type").and_then(|v| v.as_str()).unwrap_or("") {
        "http" => run_mcp_http(entry, McpOp::Probe, timeout).await,
        "stdio" => run_mcp_stdio(entry, repo_dir, McpOp::Probe, timeout).await,
        other => Err(format!("不认识的 MCP 类型：{other}")),
    }
}

pub async fn invoke_mcp(
    entry: &Value,
    repo_dir: &Path,
    tool: &str,
    arguments: &Value,
    timeout_override: Option<f64>,
) -> Result<Value, String> {
    let tool = tool.trim();
    if tool.is_empty() {
        return Err("要指定 MCP server 的工具名（tool）".to_string());
    }
    let secs = timeout_override
        .or_else(|| entry.get("timeout").and_then(|v| v.as_f64()))
        .unwrap_or(30.0)
        .clamp(1.0, 300.0);
    let timeout = Duration::from_secs_f64(secs);
    let reply = match entry.get("type").and_then(|v| v.as_str()).unwrap_or("") {
        "http" => run_mcp_http(entry, McpOp::Call { tool, arguments }, timeout).await,
        "stdio" => run_mcp_stdio(entry, repo_dir, McpOp::Call { tool, arguments }, timeout).await,
        other => Err(format!("不认识的 MCP 类型：{other}")),
    }?;
    if reply["isError"] == true {
        let content = reply["content"].as_array().into_iter().flatten()
            .filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join(" ");
        let message = short_text(&content, 300);
        return Err(format!("MCP 工具 {tool} 报错：{}", if message.is_empty() { "没有说明" } else { &message }));
    }
    Ok(reply)
}

pub async fn invoke_skill(
    entry: &Value,
    repo_dir: &Path,
    arguments: &Value,
    timeout_override: Option<f64>,
) -> Result<Value, String> {
    let secs = timeout_override
        .or_else(|| entry.get("timeout").and_then(|v| v.as_f64()))
        .unwrap_or(30.0)
        .clamp(1.0, 300.0);
    let timeout = Duration::from_secs_f64(secs);
    let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or("skill");
    match entry.get("type").and_then(|v| v.as_str()).unwrap_or("") {
        "command" => {
            let cmd_arr = entry
                .get("command")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "skill 缺少 command".to_string())?;
            let parts: Vec<String> = cmd_arr
                .iter()
                .filter_map(|v| v.as_str().map(expand_placeholders))
                .collect();
            if parts.is_empty() {
                return Err("skill command 不能为空".to_string());
            }
            let cwd = resolve_cwd(entry, repo_dir);
            if !cwd.is_dir() {
                return Err(format!("工作目录不存在：{}", cwd.display()));
            }
            let mut cmd = Command::new(&parts[0]);
            cmd.args(&parts[1..])
                .current_dir(&cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            for (k, v) in expand_map(entry.get("env")) {
                cmd.env(k, v);
            }
            let token = expand_placeholders(entry.get("token").and_then(|v| v.as_str()).unwrap_or(""));
            if !token.is_empty() {
                cmd.env("INTEGRATION_TOKEN", token);
            }
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("启动 skill「{name}」失败：{e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                let payload = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string());
                let _ = stdin.write_all(payload.as_bytes()).await;
            }
            let out = tokio::time::timeout(timeout, child.wait_with_output())
                .await
                .map_err(|_| format!("skill「{name}」超过 {secs} 秒没有结束"))?
                .map_err(|e| format!("等待 skill「{name}」失败：{e}"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(format!(
                    "skill「{name}」退出码 {:?}：{}",
                    out.status.code(),
                    short_text(&stderr, 400)
                ));
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let truncated = stdout.len() > MAX_OUTPUT;
            let tail = if truncated {
                &stdout[stdout.len() - MAX_OUTPUT..]
            } else {
                &stdout
            };
            let trimmed = tail.trim();
            let decoded = if trimmed.is_empty() {
                Value::Null
            } else {
                serde_json::from_str::<Value>(trimmed).unwrap_or_else(|_| Value::String(trimmed.to_string()))
            };
            Ok(json!({ "result": decoded, "truncated": truncated }))
        }
        "http" => {
            let url = expand_placeholders(
                entry
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "skill 缺少 url".to_string())?,
            );
            let mut headers = expand_map(entry.get("headers"));
            let token = expand_placeholders(entry.get("token").and_then(|v| v.as_str()).unwrap_or(""));
            if !token.is_empty() && !headers.keys().any(|k| k.eq_ignore_ascii_case("authorization")) {
                headers.insert("Authorization".to_string(), format!("Bearer {token}"));
            }
            let client = reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .map_err(|e| format!("HTTP client error: {e}"))?;
            let mut req = client.post(&url).json(&json!({
                "name": name,
                "arguments": arguments,
            }));
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("连不上 skill「{name}」：{e}"))?;
            let status = resp.status();
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            let raw = resp.bytes().await.unwrap_or_default();
            if !status.is_success() {
                let detail = String::from_utf8_lossy(&raw[..raw.len().min(4000)]);
                return Err(format!(
                    "skill「{name}」HTTP {}：{}",
                    status.as_u16(),
                    short_text(&detail, 400)
                ));
            }
            let truncated = raw.len() > MAX_OUTPUT;
            let text = String::from_utf8_lossy(&raw[..raw.len().min(MAX_OUTPUT)])
                .trim()
                .to_string();
            let decoded = if ct.contains("json") || text.starts_with('{') || text.starts_with('[') {
                serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
            } else {
                Value::String(text)
            };
            Ok(json!({ "result": decoded, "truncated": truncated }))
        }
        other => Err(format!("不认识的 skill 类型：{other}")),
    }
}

pub fn skill_test_view(entry: &Value) -> Value {
    let mut obj = Map::new();
    obj.insert("kind".into(), json!("skill"));
    obj.insert("name".into(), entry.get("name").cloned().unwrap_or(Value::Null));
    obj.insert("type".into(), entry.get("type").cloned().unwrap_or(Value::Null));
    obj.insert(
        "description".into(),
        entry.get("description").cloned().unwrap_or_else(|| json!("")),
    );
    obj.insert(
        "input_schema".into(),
        entry.get("input_schema").cloned().unwrap_or(Value::Null),
    );
    obj.insert("timeout".into(), entry.get("timeout").cloned().unwrap_or_else(|| json!(30.0)));
    Value::Object(obj)
}
