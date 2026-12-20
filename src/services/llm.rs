use futures_util::StreamExt;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::time::Duration;
use url::Url;

use crate::claw::client::{HostPiOutcome, HostProfile, PiFallback, PiHarness};
use crate::claw::pi_client::PiImage;
use crate::data::settings::{MAX_URL, RoleConfig, SettingsStore, provider_spec};
use crate::services::llm_route::Job;
use crate::services::llm_run::{Ask, Llm};

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub thought_signature: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SearchSource {
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, Default)]
pub struct LlmReply {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub sources: Vec<SearchSource>,
    pub reasoning_content: Option<String>,
}

fn check_url_override(provider: &str, raw: &str) -> Result<String, String> {
    let u = raw.trim();
    if u.len() > MAX_URL {
        return Err(format!("{provider} 地址太长（最多 {MAX_URL} 字）"));
    }
    if u.chars().any(|c| c.is_whitespace()) {
        return Err(format!("{provider} 地址不能有空格"));
    }
    let parsed = Url::parse(u).map_err(|_| format!("{provider} 地址必须以 http:// 或 https:// 开头"))?;
    if (parsed.scheme() != "http" && parsed.scheme() != "https") || parsed.host_str().is_none() {
        return Err(format!("{provider} 地址必须以 http:// 或 https:// 开头"));
    }
    Ok(u.trim_end_matches('/').to_string())
}

/// The provider's API address, or what to fill in when there is none (the custom provider has no default).
fn base_of(settings: &SettingsStore, provider: &str, name: &str) -> Result<String, String> {
    let base = settings.base_url(provider, None);
    if base.is_empty() {
        return Err(format!("{name} 还没有接口地址：请在设置页（/settings.html#h-keys）填写"));
    }
    Ok(base)
}

fn http_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs.max(1)))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))
}

pub async fn list_models(
    settings: &SettingsStore,
    provider: &str,
    api_key_override: Option<&str>,
    base_url_override: Option<&str>,
) -> Result<Vec<String>, String> {
    let spec = provider_spec(provider).ok_or_else(|| format!("不认识的服务商：{provider}"))?;
    let api_key = api_key_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| settings.key(provider, None));
    if api_key.is_empty() {
        return Err(format!("先填写 {} 的 API key", spec.name));
    }
    let base = match base_url_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(u) => check_url_override(provider, u)?,
        None => base_of(settings, provider, spec.name)?,
    };

    let client = http_client(20)?;

    if provider == "gemini" {
        let url = format!("{base}/models");
        let resp = client
            .get(&url)
            .header("x-goog-api-key", api_key.as_str())
            .send()
            .await
            .map_err(|e| format!("获取模型列表失败：{}", e.without_url()))?;
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "获取模型列表失败：HTTP {}: {}",
                status.as_u16(),
                &body_text.chars().take(200).collect::<String>()
            ));
        }
        let val: Value = serde_json::from_str(&body_text)
            .map_err(|e| format!("获取模型列表失败：响应不是合法 JSON: {e}"))?;
        let ids: Vec<String> = val
            .get("models")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let name = m.get("name")?.as_str()?;
                let methods = m.get("supportedGenerationMethods").and_then(|v| v.as_array());
                if let Some(ms) = methods {
                    if !ms.iter().any(|x| x.as_str() == Some("generateContent")) {
                        return None;
                    }
                }
                Some(name.strip_prefix("models/").unwrap_or(name).to_string())
            })
            .collect();
        let known: Vec<String> = spec
            .models
            .iter()
            .filter(|m| ids.iter().any(|id| id == *m))
            .map(|m| m.to_string())
            .collect();
        let skip = ["embedding", "aqa", "imagen", "veo", "tts", "audio"];
        let mut others: Vec<String> = ids
            .into_iter()
            .filter(|m| !known.contains(m) && !skip.iter().any(|s| m.contains(s)))
            .collect();
        others.sort();
        others.dedup();
        let mut out = known;
        out.extend(others);
        return Ok(out);
    }

    let url = format!("{base}/models");
    let resp = client
        .get(&url)
        .bearer_auth(&api_key)
        .send()
        .await
        .map_err(|e| format!("获取模型列表失败：{e}"))?;
    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "获取模型列表失败：HTTP {}: {}",
            status.as_u16(),
            &body_text.chars().take(200).collect::<String>()
        ));
    }
    let val: Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("获取模型列表失败：响应不是合法 JSON: {e}"))?;
    let ids: Vec<String> = val
        .get("data")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    let known: Vec<String> = spec
        .models
        .iter()
        .filter(|m| ids.iter().any(|id| id == *m))
        .map(|m| m.to_string())
        .collect();
    let skip = [
        "embedding",
        "whisper",
        "tts",
        "dall-e",
        "image",
        "audio",
        "moderation",
        "transcribe",
        "realtime",
        "search",
    ];
    let mut others: Vec<String> = ids
        .into_iter()
        .filter(|m| !known.contains(m) && !skip.iter().any(|s| m.contains(s)))
        .collect();
    others.sort();
    others.dedup();
    let mut out = known;
    out.extend(others);
    Ok(out)
}

fn build_openai_body(
    cfg: &RoleConfig,
    messages: &[Value],
    thinking_override: Option<&str>,
    max_tokens: Option<u32>,
    tools: Option<&[Value]>,
) -> Value {
    let thinking = thinking_override.unwrap_or(&cfg.thinking);
    let mut body = json!({
        "model": cfg.model,
        "messages": messages,
    });
    let compatible = provider_spec(&cfg.provider).is_some_and(|spec| spec.compatible);
    if cfg.provider == "deepseek" {
        body["thinking"] = json!({
            "type": if thinking == "off" { "disabled" } else { "enabled" }
        });
        if let Some(mt) = max_tokens {
            body["max_tokens"] = json!(mt);
        }
    } else if compatible {
        // Only the fields every OpenAI-compatible server knows: several reject `reasoning_effort`
        // or `max_completion_tokens` with a 400.
        if let Some(mt) = max_tokens {
            body["max_tokens"] = json!(mt);
        }
    } else {
        body["reasoning_effort"] = json!(if thinking == "off" { "none" } else { thinking });
        if let Some(mt) = max_tokens {
            body["max_completion_tokens"] = json!(mt);
        }
    }
    if let Some(t) = tools {
        if !t.is_empty() {
            body["tools"] = Value::Array(t.to_vec());
        }
    }
    body
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn citations<'a>(
    annotations: impl Iterator<Item = &'a Value>,
    search_results: &[&Value],
) -> Vec<SearchSource> {
    let mut sources: Vec<SearchSource> = Vec::new();
    for entry in annotations {
        let citation = entry.get("url_citation").unwrap_or(entry);
        if let Some(url) = citation["url"].as_str().filter(|url| !url.is_empty()) {
            if sources.iter().any(|source| source.url == url) {
                continue;
            }
            let title = citation["title"].as_str().filter(|title| !title.is_empty())
                .or_else(|| search_results.iter().find(|item| item["url"] == url)
                    .and_then(|item| item["title"].as_str()))
                .unwrap_or(url);
            sources.push(SearchSource { title: title.into(), url: url.into() });
        }
    }
    sources
}

fn tool_arguments(value: &Value) -> Value {
    match value {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        Value::Object(_) => value.clone(),
        _ => json!({}),
    }
}

fn messages_to_gemini_payload(
    messages: &[Value], max_tokens: Option<u32>, web_search: bool, tools: &[Value],
) -> Value {
    let mut system_parts = Vec::new();
    let mut contents = Vec::new();
    let mut call_names = std::collections::HashMap::new();

    for msg in messages {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let content = msg.get("content");
        let mut parts = Vec::new();
        match content {
            Some(Value::String(s)) => {
                if !s.is_empty() {
                    parts.push(json!({ "text": s }));
                }
            }
            Some(Value::Array(arr)) => {
                for item in arr {
                    match item.get("type").and_then(|v| v.as_str()) {
                        Some("text") => {
                            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                parts.push(json!({ "text": t }));
                            }
                        }
                        Some("image_url") => {
                            if let Some(url) = item
                                .get("image_url")
                                .and_then(|v| v.get("url"))
                                .and_then(|v| v.as_str())
                            {
                                if let Some((meta, b64)) = url.split_once(',') {
                                    let mime = meta
                                        .strip_prefix("data:")
                                        .and_then(|m| m.strip_suffix(";base64"))
                                        .unwrap_or("image/jpeg");
                                    parts.push(json!({
                                        "inlineData": { "mimeType": mime, "data": b64 }
                                    }));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        for call in items(&msg["tool_calls"]) {
            let name = &call["function"]["name"];
            let id = &call["id"];
            if let Some(id) = id.as_str() {
                call_names.insert(id, name);
            }
            let mut part = json!({"functionCall":{
                "name":name,"args":tool_arguments(&call["function"]["arguments"])
            }});
            if let Some(signature) = call["thoughtSignature"].as_str() {
                part["thoughtSignature"] = json!(signature);
            }
            parts.push(part);
        }
        if role == "tool" {
            let name = msg["tool_call_id"].as_str().and_then(|id| call_names.get(id));
            parts = vec![json!({"functionResponse":{"name":name,"response":{"result":content}}})];
        }
        if parts.is_empty() {
            continue;
        }
        if role == "system" {
            system_parts.extend(parts);
        } else {
            let g_role = if role == "assistant" { "model" } else { "user" };
            contents.push(json!({ "role": g_role, "parts": parts }));
        }
    }

    let mut payload = json!({ "contents": contents });
    if !system_parts.is_empty() {
        payload["systemInstruction"] = json!({ "parts": system_parts });
    }
    if let Some(mt) = max_tokens {
        payload["generationConfig"] = json!({ "maxOutputTokens": mt });
    }
    let mut declarations = Vec::new();
    if web_search {
        declarations.push(json!({ "google_search": {} }));
    }
    if !tools.is_empty() {
        let functions: Vec<_> = tools.iter().filter_map(|tool| tool.get("function")).collect();
        declarations.push(json!({"functionDeclarations":functions}));
    }
    if !declarations.is_empty() {
        payload["tools"] = json!(declarations);
    }
    payload
}

pub async fn chat_with_tools(
    settings: &SettingsStore,
    role_name: &str,
    messages: &[Value],
    thinking_override: Option<&str>,
    max_tokens: Option<u32>,
    tools: Option<&[Value]>,
    web_search: bool,
    timeout_secs: u64,
) -> Result<LlmReply, String> {
    let cfg = settings.role(role_name, None);
    let spec = provider_spec(&cfg.provider)
        .ok_or_else(|| format!("不认识的服务商：{}", cfg.provider))?;
    let api_key = settings.key(&cfg.provider, None);
    if api_key.is_empty() {
        return Err(format!(
            "没有 {} 的 API key：请在设置页（/settings.html）填写",
            spec.name
        ));
    }
    let base = base_of(settings, &cfg.provider, spec.name)?;
    let client = http_client(timeout_secs)?;
    let tools = tools.unwrap_or_default();

    if cfg.provider == "openai" && web_search {
        let thinking = thinking_override.unwrap_or(&cfg.thinking);
        let payload = json!({
            "model":cfg.model, "input":messages,
            "instructions":"请简洁地给出联网检索结果和来源。",
            "tools":[{"type":"web_search","search_context_size":"low"}],
            "reasoning":{"effort":if thinking == "off" { "none" } else { thinking }}
        });
        let val = send_completion(
            client.post(format!("{base}/responses")).bearer_auth(&api_key).json(&payload),
            spec.name,
        ).await?;
        let parts: Vec<_> = items(&val["output"]).filter(|item| item["type"] == "message")
            .flat_map(|item| items(&item["content"]))
            .filter(|part| part["type"] == "output_text")
            .collect();
        return Ok(LlmReply {
            text: parts.iter().filter_map(|part| part["text"].as_str()).collect(),
            tool_calls: Vec::new(),
            sources: citations(parts.iter().flat_map(|part| items(&part["annotations"])), &[]),
            reasoning_content: None,
        });
    }

    if cfg.provider == "gemini" {
        let url = format!("{base}/models/{}:generateContent", cfg.model);
        let payload = messages_to_gemini_payload(messages, max_tokens, web_search, tools);
        let val = send_completion(
            client.post(&url).header("x-goog-api-key", api_key.as_str()).json(&payload),
            spec.name,
        ).await?;
        return Ok(gemini_reply(&val));
    }

    let (url, body) = completions_request(&cfg, &base, messages, thinking_override, max_tokens, tools, web_search);
    let val = send_completion(client.post(&url).bearer_auth(&api_key).json(&body), spec.name).await?;
    let choice = val
        .get("choices")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| format!("{} 返回格式异常：缺少 choices", spec.name))?;
    Ok(openai_reply(choice.get("message").unwrap_or(&json!({}))))
}

/// `chat_with_tools`, with the reply's text sent to `text` piece by piece as the model writes it
/// (Chat Completions and Gemini stream; OpenAI's Responses search sends its answer whole). The
/// returned reply holds the whole text, the tool calls and the sources, as `chat_with_tools` does.
pub async fn stream_chat_with_tools(
    settings: &SettingsStore,
    role_name: &str,
    messages: &[Value],
    thinking_override: Option<&str>,
    max_tokens: Option<u32>,
    tools: Option<&[Value]>,
    web_search: bool,
    timeout_secs: u64,
    text: &tokio::sync::mpsc::UnboundedSender<String>,
) -> Result<LlmReply, String> {
    let cfg = settings.role(role_name, None);
    if cfg.provider == "openai" && web_search {
        let reply = chat_with_tools(
            settings, role_name, messages, thinking_override, max_tokens, tools, web_search, timeout_secs,
        ).await?;
        let _ = text.send(reply.text.clone());
        return Ok(reply);
    }
    let spec = provider_spec(&cfg.provider)
        .ok_or_else(|| format!("不认识的服务商：{}", cfg.provider))?;
    let api_key = settings.key(&cfg.provider, None);
    if api_key.is_empty() {
        return Err(format!(
            "没有 {} 的 API key：请在设置页（/settings.html）填写",
            spec.name
        ));
    }
    let base = base_of(settings, &cfg.provider, spec.name)?;
    let client = http_client(timeout_secs)?;
    let tools = tools.unwrap_or_default();
    let gemini = cfg.provider == "gemini";
    let request = if gemini {
        let url = format!("{base}/models/{}:streamGenerateContent?alt=sse", cfg.model);
        let payload = messages_to_gemini_payload(messages, max_tokens, web_search, tools);
        client.post(&url).header("x-goog-api-key", api_key.as_str()).json(&payload)
    } else {
        let (url, mut body) =
            completions_request(&cfg, &base, messages, thinking_override, max_tokens, tools, web_search);
        body["stream"] = json!(true);
        client.post(&url).bearer_auth(&api_key).json(&body)
    };
    let resp = request.send().await.map_err(|e| format!("{} 请求失败：{}", spec.name, e.without_url()))?;
    let status = resp.status();
    let is_stream = resp.headers().get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));
    if !status.is_success() || !is_stream {
        // an error, or a server that answered the whole completion at once
        let body = resp.text().await.map_err(|e| format!("{} 读取响应失败：{e}", spec.name))?;
        if !status.is_success() {
            let detail: String = body.chars().take(300).collect();
            return Err(format!("{} HTTP {}: {detail}", spec.name, status.as_u16()));
        }
        let val: Value = serde_json::from_str(&body).map_err(|e| format!("{} 返回非 JSON：{e}", spec.name))?;
        let reply = if gemini {
            gemini_reply(&val)
        } else {
            openai_reply(val["choices"][0].get("message").unwrap_or(&json!({})))
        };
        let _ = text.send(reply.text.clone());
        return Ok(reply);
    }

    let mut events = SseLines::default();
    let mut stream = resp.bytes_stream();
    let mut gemini_total = LlmReply::default();
    let mut message = StreamedMessage::default();
    while let Some(chunk) = stream.next().await {
        if text.is_closed() {
            return Err("回复已被打断".into()); // the turn was interrupted: stop reading the stream
        }
        let bytes = chunk.map_err(|e| format!("{} 读取响应失败：{}", spec.name, e.without_url()))?;
        for data in events.push(&bytes) {
            let Ok(event) = serde_json::from_str::<Value>(&data) else { continue };
            let piece = if gemini {
                let mut part = gemini_reply(&event);
                gemini_total.text.push_str(&part.text);
                gemini_total.tool_calls.append(&mut part.tool_calls);
                gemini_total.sources.append(&mut part.sources);
                part.text
            } else {
                message.add(&event["choices"][0]["delta"])
            };
            if !piece.is_empty() {
                let _ = text.send(piece);
            }
        }
    }
    if gemini {
        for (idx, call) in gemini_total.tool_calls.iter_mut().enumerate() {
            call.id = format!("gemini_call_{idx}");
        }
        return Ok(gemini_total);
    }
    Ok(openai_reply(&message.finish()))
}

/// Dispatch a trusted owner console request. Pi receives the owner's prompt only; the
/// configured provider receives the ordinary chat request, with its context and host tools.
#[allow(clippy::too_many_arguments)]
pub async fn owner_chat(
    settings: &SettingsStore,
    harness: &PiHarness,
    model: &str,
    prompt: &str,
    messages: &[Value],
    tools: Option<&[Value]>,
    timeout: Duration,
    text: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
) -> Result<LlmReply, String> {
    let pi_reply = match text {
        Some(text) => harness.stream(model, prompt, tools, timeout, text).await,
        None => harness.complete(model, prompt, tools, timeout).await,
    };
    if let Some(reply) = pi_reply.map_err(|error| error.to_string())? {
        return Ok(LlmReply { text: reply.text, ..LlmReply::default() });
    }

    let timeout_secs = timeout.as_secs().max(1);
    match text {
        Some(text) => stream_chat_with_tools(
            settings, "chat", messages, None, None, tools, false, timeout_secs, text,
        ).await,
        None => chat_with_tools(
            settings, "chat", messages, None, None, tools, false, timeout_secs,
        ).await,
    }
}

#[derive(Debug, Clone)]
pub struct HostChatOutcome {
    pub reply: LlmReply,
    /// Backend that produced the reply: `"pi"` or `"api"`.
    pub backend: &'static str,
    /// Present when Pi failed and the turn fell back to the configured API provider.
    pub pi_fallback: Option<PiFallback>,
}

#[derive(Debug, Clone)]
pub struct HostChatError {
    pub message: String,
    /// Present when Pi failed and fallback to the API provider was attempted before failing.
    pub pi_fallback: Option<PiFallback>,
}

/// Dispatch a host dialogue turn when `settings.host_mode == "pi"`.
///
/// Runs the turn through `harness` (Pi role pipeline); on failure, either surfaces `NotRunning`
/// (strict mode, `pi_fallback: None`) or falls back once to the configured API provider with
/// `pi_fallback: Some(...)` and structured warning logs.
#[allow(clippy::too_many_arguments)]
pub async fn host_pi_chat(
    settings: &SettingsStore,
    harness: &PiHarness,
    agent: &str,
    profile: &HostProfile<'_>,
    prompt: &str,
    messages: &[Value],
    tools: Option<&[Value]>,
    timeout: Duration,
    text: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
    tool_starts: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
) -> Result<HostChatOutcome, HostChatError> {
    let pi_outcome = match text {
        Some(tx) => harness.stream_host(agent, profile, prompt, timeout, tx, tool_starts).await,
        None => harness.complete_host(agent, profile, prompt, timeout).await,
    };
    let fallback = match pi_outcome {
        Ok(HostPiOutcome::Reply(reply)) => {
            return Ok(HostChatOutcome {
                reply: LlmReply {
                    text: reply.text,
                    ..LlmReply::default()
                },
                backend: "pi",
                pi_fallback: None,
            });
        }
        Ok(HostPiOutcome::Fallback(fb)) => fb,
        Err(err) => {
            return Err(HostChatError {
                message: err.to_string(),
                pi_fallback: None,
            });
        }
    };

    tracing::warn!(
        agent = %fallback.agent,
        mode = "pi",
        fallback = true,
        fallback_to = "api",
        reason = %fallback.reason,
        "host Pi turn falling back to API provider"
    );

    let timeout_secs = timeout.as_secs().max(1);
    let api_result = match text {
        Some(tx) => {
            stream_chat_with_tools(
                settings,
                "chat",
                messages,
                None,
                None,
                tools,
                false,
                timeout_secs,
                tx,
            )
            .await
        }
        None => {
            chat_with_tools(
                settings,
                "chat",
                messages,
                None,
                None,
                tools,
                false,
                timeout_secs,
            )
            .await
        }
    };

    match api_result {
        Ok(reply) => Ok(HostChatOutcome {
            reply,
            backend: "api",
            pi_fallback: Some(fallback),
        }),
        Err(message) => Err(HostChatError {
            message,
            pi_fallback: Some(fallback),
        }),
    }
}

/// The `data:` payloads of a server-sent event stream, from bytes cut anywhere.
#[derive(Default)]
struct SseLines {
    pending: Vec<u8>,
}

impl SseLines {
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            if let Some(data) = line.trim_end().strip_prefix("data:") {
                let data = data.trim();
                if !data.is_empty() && data != "[DONE]" {
                    out.push(data.to_owned());
                }
            }
        }
        out
    }
}

/// A Chat Completions message put together from its streamed deltas.
#[derive(Default)]
struct StreamedMessage {
    content: String,
    reasoning: String,
    tool_calls: Vec<(String, String, String)>, // (id, name, arguments) by index
    annotations: Vec<Value>,
    server_tool_calls: Vec<Value>,
}

impl StreamedMessage {
    /// Takes in one delta; returns its new reply text.
    fn add(&mut self, delta: &Value) -> String {
        let piece = delta["content"].as_str().unwrap_or("").to_owned();
        self.content.push_str(&piece);
        if let Some(r) = delta["reasoning_content"].as_str() {
            self.reasoning.push_str(r);
        }
        for call in items(&delta["tool_calls"]) {
            let index = call["index"].as_u64().unwrap_or(0) as usize;
            if self.tool_calls.len() <= index {
                self.tool_calls.resize(index + 1, Default::default());
            }
            let slot = &mut self.tool_calls[index];
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                slot.0 = id.to_owned();
            }
            if let Some(name) = call["function"]["name"].as_str().filter(|n| !n.is_empty()) {
                slot.1 = name.to_owned();
            }
            match &call["function"]["arguments"] {
                Value::String(part) => slot.2.push_str(part),
                Value::Null => {}
                other => slot.2.push_str(&other.to_string()),
            }
        }
        self.annotations.extend(items(&delta["annotations"]).cloned());
        self.server_tool_calls.extend(items(&delta["server_tool_calls"]).cloned());
        piece
    }

    fn finish(self) -> Value {
        let mut msg = json!({
            "content": self.content,
            "annotations": self.annotations,
            "server_tool_calls": self.server_tool_calls,
            "tool_calls": self.tool_calls.into_iter().map(|(id, name, arguments)| json!({
                "id": id, "type": "function", "function": {"name": name, "arguments": arguments}
            })).collect::<Vec<_>>(),
        });
        if !self.reasoning.is_empty() {
            msg["reasoning_content"] = json!(self.reasoning);
        }
        msg
    }
}

/// A Chat Completions request: DeepSeek's server-side web search goes in as a tool (and needs
/// thinking on alongside our own tools).
fn completions_request(
    cfg: &RoleConfig,
    base: &str,
    messages: &[Value],
    thinking_override: Option<&str>,
    max_tokens: Option<u32>,
    tools: &[Value],
    web_search: bool,
) -> (String, Value) {
    let url = format!("{base}/chat/completions");
    let mut request_tools = tools.to_vec();
    let mut thinking = thinking_override;
    if cfg.provider == "deepseek" && web_search {
        request_tools.insert(0, json!({"type":"deepseek_web_search"}));
        if !tools.is_empty() && thinking.unwrap_or(&cfg.thinking) == "off" {
            thinking = Some("high");
        }
    }
    let body = build_openai_body(cfg, messages, thinking, max_tokens, Some(&request_tools));
    (url, body)
}

/// The text, tool calls and search sources of a Chat Completions message (or one assembled from a
/// stream's deltas).
fn openai_reply(msg: &Value) -> LlmReply {
    let text = msg
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in tcs {
            let id = tc
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let func = tc.get("function").unwrap_or(&Value::Null);
            let name = func
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let arguments = tool_arguments(&func["arguments"]);
            if !name.is_empty() {
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature: None,
                });
            }
        }
    }
    let search_results: Vec<_> = items(&msg["server_tool_calls"])
        .flat_map(|step| items(&step["calls"]))
        .flat_map(|call| items(&call["sources"]))
        .collect();
    let mut sources = citations(items(&msg["annotations"]), &search_results);
    if sources.is_empty() {
        sources = citations(search_results.into_iter(), &[]);
    }

    LlmReply {
        text,
        tool_calls,
        sources,
        reasoning_content: msg["reasoning_content"].as_str().map(str::to_owned),
    }
}


/// The text, function calls and grounding sources of a Gemini (stream) response.
fn gemini_reply(val: &Value) -> LlmReply {
    let cand = val
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());
    let text: String = cand
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .filter(|p| p["thought"] != true)
        .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
        .collect::<Vec<_>>()
        .join("");
    let mut sources = Vec::new();
    if let Some(chunks) = cand
        .and_then(|c| c.get("groundingMetadata"))
        .and_then(|g| g.get("groundingChunks"))
        .and_then(|a| a.as_array())
    {
        for ch in chunks {
            if let Some(web) = ch.get("web") {
                let title = web
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let url = web
                    .get("uri")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !url.is_empty() {
                    sources.push(SearchSource { title, url });
                }
            }
        }
    }
    LlmReply {
        text,
        tool_calls: cand.into_iter().flat_map(|c| items(&c["content"]["parts"]))
            .enumerate().filter_map(|(idx, part)| {
                let call = &part["functionCall"];
                Some(ToolCall {
                    id: format!("gemini_call_{idx}"),
                    name: call["name"].as_str()?.to_string(),
                    arguments: tool_arguments(&call["args"]),
                    thought_signature: part["thoughtSignature"].as_str().map(str::to_owned),
                })
            }).collect(),
        sources,
        reasoning_content: None,
    }
}

async fn send_completion(request: reqwest::RequestBuilder, provider: &str) -> Result<Value, String> {
    let resp = request.send().await.map_err(|e| format!("{provider} 请求失败：{}", e.without_url()))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| format!("{provider} 读取响应失败：{e}"))?;
    if !status.is_success() {
        let detail: String = body.chars().take(300).collect();
        return Err(format!("{provider} HTTP {}: {detail}", status.as_u16()));
    }
    serde_json::from_str(&body).map_err(|e| format!("{provider} 返回非 JSON：{e}"))
}

pub async fn complete(
    settings: &SettingsStore,
    role_name: &str,
    messages: &[Value],
    thinking_override: Option<&str>,
    max_tokens: Option<u32>,
    timeout_secs: u64,
) -> Result<String, String> {
    let reply = chat_with_tools(
        settings,
        role_name,
        messages,
        thinking_override,
        max_tokens,
        None,
        false,
        timeout_secs,
    )
    .await?;
    if reply.text.trim().is_empty() {
        let cfg = settings.role(role_name, None);
        let name = provider_spec(&cfg.provider)
            .map(|p| p.name)
            .unwrap_or(&cfg.provider);
        return Err(format!("{name} 返回了空回答"));
    }
    Ok(reply.text)
}

/// The vision job on one JPEG: Pi first when it takes over and sees pictures, else the API (services::llm_run).
async fn look(
    llm: &Llm,
    prompt: String,
    jpeg: &[u8],
    max_tokens: u32,
    timeout_secs: u64,
) -> Result<String, String> {
    let messages = [json!({"role": "user", "content": prompt})];
    let images = [PiImage {
        mime: "image/jpeg".into(),
        data: B64.encode(jpeg),
    }];
    let ask = Ask {
        job: Job::Vision,
        messages: &messages,
        images: &images,
        thinking: Some("off"),
        max_tokens: Some(max_tokens),
        timeout_secs,
    };
    Ok(llm.complete(ask).await?.text)
}

pub const VISION_LOOK_PROMPT: &str = "这是直播间观众摄像头此刻的画面。用中文客观地描述，不超过八十字：人在做什么、手里拿着或举到镜头前的东西、周围环境。画面里有文字、数字或字母，就一个字符一个字符照原样抄下来（保留大小写），放在引号里。看不清的就说看不清，不要猜。";

/// How the vision role describes a picture a viewer sent (Python llm.PICTURE_LOOK).
const PICTURE_LOOK: &str = concat!(
    "这是直播间观众在聊天里发来的一张图片。用中文客观地描述，不超过一百五十字：这是什么、画面的主要内容；",
    "图里有文字就照原样抄下最重要的部分。看不清的就说看不清，不要猜。\n观众同时说：",
);

/// The vision role's description of a picture a viewer sent with `said`.
pub async fn picture_look(
    llm: &Llm,
    jpeg: &[u8],
    said: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let said: String = said.chars().take(200).collect();
    let text = look(
        llm,
        format!("{PICTURE_LOOK}{said}"),
        jpeg,
        400,
        timeout_secs,
    )
    .await?;
    let seen = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if seen.is_empty() {
        return Err("看图结果为空".into());
    }
    Ok(seen)
}

pub async fn vision_look(
    llm: &Llm,
    jpeg: &[u8],
    question: Option<&str>,
    timeout_secs: u64,
) -> Result<String, String> {
    let prompt = match question.map(str::trim).filter(|q| !q.is_empty()) {
        Some(q) => {
            let short: String = q.chars().take(200).collect();
            format!("{VISION_LOOK_PROMPT}\n观众问：{short}\n先回答观众问的，再补一句画面的其他要点。")
        }
        None => VISION_LOOK_PROMPT.to_string(),
    };
    let text = look(llm, prompt, jpeg, 200, timeout_secs).await?;
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = collapsed.chars().take(300).collect();
    if clipped.is_empty() {
        return Err("the vision model answered nothing".to_string());
    }
    Ok(clipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(provider: &str, model: &str, thinking: &str) -> RoleConfig {
        RoleConfig { provider: provider.into(), model: model.into(), thinking: thinking.into() }
    }

    #[test]
    fn a_compatible_provider_gets_only_standard_fields() {
        let messages = [json!({"role": "user", "content": "你好"})];
        let body = build_openai_body(&role("moonshot", "kimi-x", "high"), &messages, None, Some(200), None);
        assert_eq!(body["model"], "kimi-x");
        assert_eq!(body["max_tokens"], 200);
        for field in ["reasoning_effort", "max_completion_tokens", "thinking"] {
            assert!(body.get(field).is_none(), "{field} sent to a compatible provider: {body}");
        }
    }

    #[test]
    fn deepseek_and_openai_requests_are_unchanged() {
        let messages = [json!({"role": "user", "content": "你好"})];
        let deepseek = build_openai_body(&role("deepseek", "deepseek-flash", "off"), &messages, None, Some(50), None);
        assert_eq!(deepseek["thinking"]["type"], "disabled");
        assert_eq!(deepseek["max_tokens"], 50);
        let openai = build_openai_body(&role("openai", "gpt-4o", "low"), &messages, None, Some(50), None);
        assert_eq!(openai["reasoning_effort"], "low");
        assert_eq!(openai["max_completion_tokens"], 50);
    }

    #[test]
    fn the_custom_provider_asks_for_its_address_first() {
        let dir = tempfile::tempdir().unwrap();
        let settings = SettingsStore::new(dir.path().join("settings.json"));
        let err = base_of(&settings, "custom", "自定义").unwrap_err();
        assert!(err.contains("接口地址"), "{err}");
        assert_eq!(base_of(&settings, "qwen", "通义千问").unwrap(), "https://dashscope.aliyuncs.com/compatible-mode/v1");
    }
}
