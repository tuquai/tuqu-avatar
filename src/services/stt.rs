use serde_json::Value;
use std::env;
use std::time::Duration;

use crate::data::live_hosts::LiveHost;
use crate::session::AvatarSession;

pub const STT_TIMEOUT_SECS: u64 = 15;
pub const MAX_CONTEXT: usize = 600;
pub const RECENT_LINES: usize = 6;

pub fn stt_url() -> String {
    env::var("STT_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:18809".to_string())
        .trim_end_matches('/')
        .to_string()
}

pub fn speech_context(session: &AvatarSession, host: &LiveHost) -> String {
    let role_guard = session.role.lock().unwrap();
    let mut parts = vec![format!("主播 {}。", host.name)];
    if !host.intro.is_empty() {
        parts.push(host.intro.clone());
    }
    if let Some(ref r) = *role_guard {
        if let Some(rname) = r.name.as_str().filter(|s| !s.is_empty()) {
            parts.push(format!("{rname}，出自{}。", r.work));
        }
    }
    let prompt_src = if !host.system_prompt.is_empty() {
        host.system_prompt.as_str()
    } else {
        role_guard
            .as_ref()
            .map(|r| r.system_prompt.as_str())
            .unwrap_or("")
    };
    if !prompt_src.is_empty() {
        parts.push(prompt_src.chars().take(300).collect());
    }
    drop(role_guard);

    let about: String = parts.join(" ").chars().take(MAX_CONTEXT / 2).collect();
    let entries = session.chat_log.entries();
    let mut lines: Vec<String> = entries
        .iter()
        .filter_map(|e| {
            let role = e.get("role")?.as_str()?;
            let text = e.get("text")?.as_str()?;
            if (role == "viewer" || role == "avatar") && !text.is_empty() {
                let prefix = if role == "viewer" { "观众" } else { "主播" };
                Some(format!("{prefix}：{text}"))
            } else {
                None
            }
        })
        .collect();
    if lines.len() > RECENT_LINES {
        lines = lines.split_off(lines.len() - RECENT_LINES);
    }
    if lines.is_empty() {
        return about;
    }
    let recent = format!(" 最近的对话：{}", lines.join(" "));
    let budget = MAX_CONTEXT.saturating_sub(about.chars().count());
    let recent_chars: Vec<char> = recent.chars().collect();
    let tail: String = if recent_chars.len() > budget {
        recent_chars[recent_chars.len() - budget..].iter().collect()
    } else {
        recent
    };
    format!("{about}{tail}")
}

pub async fn transcribe(audio: Vec<u8>, content_type: &str, context: &str) -> Result<String, String> {
    let url = format!("{}/transcribe", stt_url());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(STT_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("stt client error: {e}"))?;
    let mut req = client
        .post(&url)
        .query(&[("context", context)])
        .body(audio);
    if !content_type.is_empty() {
        req = req.header("Content-Type", content_type);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("stt request failed: {e}"))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("speech service answered {code}: {body}"));
    }
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("stt invalid json: {e}"))?;
    Ok(val
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}
