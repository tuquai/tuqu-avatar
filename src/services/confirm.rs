use regex::Regex;
use serde_json::{Value, json};
use std::env;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::data::integrations::IntegrationsRegistry;
use crate::services::integrations_exec::{invoke_mcp, invoke_skill};

pub const UNO_DRAFT_MAX_AGE: f64 = 30.0 * 60.0;
pub const SVC_STOP_MAX_AGE: f64 = 5.0 * 60.0;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone)]
pub struct PendingUnoDraft {
    pub arguments: Value,
    pub summary: String,
    pub created_at: f64,
}

#[derive(Debug, Clone)]
pub struct PendingServiceStop {
    pub name: String,
    pub summary: String,
    pub created_at: f64,
}

#[derive(Debug, Default)]
pub struct ConfirmState {
    pub uno_pending: Option<PendingUnoDraft>,
    pub svc_stop_pending: Option<PendingServiceStop>,
}

pub fn classify_reply(text: &str) -> &'static str {
    static NO_CHANGE: OnceLock<Regex> = OnceLock::new();
    static DENY: OnceLock<Regex> = OnceLock::new();
    static MODIFY: OnceLock<Regex> = OnceLock::new();
    static AFFIRM: OnceLock<Regex> = OnceLock::new();

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "empty";
    }
    let no_change = NO_CHANGE.get_or_init(|| {
        Regex::new(r"(?:不用|不需要|无需|没必要)(?:再)?(?:改|修改|动|调整)|(?:没|没有)(?:什么)?(?:要)?改")
            .unwrap()
    });
    let deny = DENY.get_or_init(|| {
        Regex::new(r"(?i)不(?:要|用|必|提交|停止|行|了)|取消|算了|先别|别提交|别停|暂时不|否|nope?\b|no\b")
            .unwrap()
    });
    let modify = MODIFY.get_or_init(|| {
        Regex::new(r"改|换|调整|补充|加上|加一|再加|增加|删掉|去掉|修改|重新|标题|正文|优先级|验收|类型|需求有变")
            .unwrap()
    });
    let affirm = AFFIRM.get_or_init(|| {
        Regex::new(
            r"^(?:确认|确定|同意|是的|是|对的|对|好的|好|可以|行|没问题|提交|提交吧|确认提交|同意提交|确认停止|停止吧|就按这个|按这个|按上面|就这样|可以提交|没问题提交|就这么办)",
        )
        .unwrap()
    });

    let plain = no_change.replace_all(trimmed, "");
    if deny.is_match(&plain) {
        return "deny";
    }
    if modify.is_match(&plain) {
        return "modify";
    }
    if affirm.is_match(&plain) {
        return "confirm";
    }
    "other"
}

pub fn uno_enabled() -> bool {
    let raw_url = env::var("UNO_TASK_URL").unwrap_or_default();
    match env::var("UNO_TASK_ENABLED")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "true" | "yes" | "on" | "enable" | "enabled" => true,
        "0" | "false" | "no" | "off" | "disable" | "disabled" => false,
        _ => !raw_url.trim().is_empty(),
    }
}

pub fn svc_enabled() -> bool {
    let raw_url = env::var("SERVICE_HUB_URL").unwrap_or_default();
    match env::var("SERVICE_HUB_ENABLED")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "true" | "yes" | "on" | "enable" | "enabled" => true,
        "0" | "false" | "no" | "off" | "disable" | "disabled" => false,
        _ => !raw_url.trim().is_empty(),
    }
}

fn uno_entry(registry: &IntegrationsRegistry) -> Value {
    if let Ok(e) = registry.enabled("mcp", "uno-task-service") {
        return e;
    }
    let url = env::var("UNO_TASK_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8765/mcp".to_string());
    let token = env::var("UNO_TASK_TOKEN").unwrap_or_default();
    let timeout = env::var("UNO_TASK_TIMEOUT")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(15.0)
        .clamp(1.0, 60.0);
    json!({
        "name": "uno-task-service",
        "type": "http",
        "url": url,
        "token": token,
        "timeout": timeout,
        "enabled": true,
    })
}

fn svc_entry(registry: &IntegrationsRegistry, repo_dir: &Path) -> Value {
    if let Ok(e) = registry.enabled("skill", "service-hub") {
        return e;
    }
    let url = env::var("SERVICE_HUB_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:1234".to_string());
    let token = env::var("SERVICE_HUB_TOKEN").unwrap_or_default();
    let timeout = env::var("SERVICE_HUB_TIMEOUT")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(10.0)
        .clamp(1.0, 60.0);
    let script = repo_dir.join("tools").join("service_hub_skill.py");
    json!({
        "name": "service-hub",
        "type": "command",
        "command": ["python3", script.to_string_lossy().to_string()],
        "env": { "SERVICE_HUB_URL": url },
        "token": token,
        "timeout": timeout,
        "enabled": true,
    })
}

pub fn normalize_uno_draft(fields: &Value) -> Result<(Value, String), String> {
    let title = fields
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "title 不能为空".to_string())?;
    if title.chars().count() > 200 {
        return Err("title 太长（最多 200 个字符）".to_string());
    }
    let mut body = fields
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let acceptance = fields
        .get("acceptance")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !acceptance.is_empty() {
        if body.is_empty() {
            body = format!("验收标准：\n{acceptance}");
        } else {
            body = format!("{body}\n\n验收标准：\n{acceptance}");
        }
    }
    let kind = fields
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("general")
        .trim()
        .to_ascii_lowercase();
    if !matches!(kind.as_str(), "question" | "chore" | "code" | "general") {
        return Err("kind 只能是 question/chore/code/general".to_string());
    }
    let priority = fields
        .get("priority")
        .and_then(|v| v.as_i64())
        .unwrap_or(3);
    if !(1..=5).contains(&priority) {
        return Err("priority 要在 1-5 之间".to_string());
    }
    let follows = fields.get("follows").and_then(|v| v.as_i64()).unwrap_or(0);
    let submitted_by = env::var("UNO_TASK_SUBMITTED_BY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "avatar-host".to_string());

    let args = json!({
        "title": title,
        "body": body,
        "kind": kind,
        "priority": priority,
        "submitted_by": submitted_by,
        "follows": follows,
    });
    let mut lines = vec![
        format!("标题：{title}"),
        format!("类型：{kind}    优先级：{priority}（1 最高）"),
    ];
    if follows > 0 {
        lines.push(format!("接在：#{follows} 之后"));
    }
    lines.push("正文：".to_string());
    lines.push(if body.is_empty() {
        "（没有补充）".to_string()
    } else {
        body
    });
    Ok((args, lines.join("\n")))
}

impl ConfirmState {
    pub fn propose_uno(&mut self, fields: &Value) -> Result<String, String> {
        let (arguments, summary) = normalize_uno_draft(fields)?;
        self.uno_pending = Some(PendingUnoDraft {
            arguments,
            summary: summary.clone(),
            created_at: now_secs(),
        });
        Ok(format!(
            "{summary}\n\n确认无误就回复确认提交，要改哪里直接说。"
        ))
    }

    pub fn propose_svc_stop(&mut self, name: &str, detail: &str) -> Result<String, String> {
        static NAME_RE: OnceLock<Regex> = OnceLock::new();
        let re = NAME_RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").unwrap());
        let cleaned = name.trim().to_ascii_lowercase();
        if !re.is_match(&cleaned) {
            return Err("服务名只能是小写字母、数字、下划线、短横线，最多 64 个字符".to_string());
        }
        let summary = format!("准备停止服务：{cleaned}（{detail}）。确认停止就回复确认停止。");
        self.svc_stop_pending = Some(PendingServiceStop {
            name: cleaned,
            summary: summary.clone(),
            created_at: now_secs(),
        });
        Ok(summary)
    }

    /// Check viewer's message against pending confirmation state BEFORE calling LLM.
    /// Returns `Some(direct_response_text)` if handled (confirmed/denied/expired), or `None` to proceed normally.
    pub async fn handle_viewer_turn(
        &mut self,
        text: &str,
        registry: &IntegrationsRegistry,
        repo_dir: &Path,
    ) -> Option<String> {
        let now = now_secs();

        // Check pending service stop first
        if let Some(pending) = self.svc_stop_pending.clone() {
            if now - pending.created_at > SVC_STOP_MAX_AGE {
                self.svc_stop_pending = None;
            } else {
                match classify_reply(text) {
                    "confirm" => {
                        self.svc_stop_pending = None;
                        let entry = svc_entry(registry, repo_dir);
                        let args = json!({ "action": "stop", "name": pending.name });
                        return match invoke_skill(&entry, repo_dir, &args, None).await {
                            Ok(res) => Some(format!("已停止服务 {}：{}", pending.name, res)),
                            Err(e) => Some(format!("停止服务 {} 失败：{e}", pending.name)),
                        };
                    }
                    "deny" => {
                        self.svc_stop_pending = None;
                        return Some(format!("好的，已取消停止服务 {}。", pending.name));
                    }
                    "modify" => {
                        self.svc_stop_pending = None;
                    }
                    _ => {}
                }
            }
        }

        // Check pending uno task submission
        if let Some(pending) = self.uno_pending.clone() {
            if now - pending.created_at > UNO_DRAFT_MAX_AGE {
                self.uno_pending = None;
            } else {
                match classify_reply(text) {
                    "confirm" => {
                        self.uno_pending = None;
                        let entry = uno_entry(registry);
                        return match invoke_mcp(&entry, repo_dir, "submit_task", &pending.arguments, None).await {
                            Ok(res) => Some(format!("任务已提交：{res}")),
                            Err(e) => Some(format!("任务提交失败：{e}")),
                        };
                    }
                    "deny" => {
                        self.uno_pending = None;
                        return Some("好的，已取消提交这个任务。".to_string());
                    }
                    "modify" => {
                        self.uno_pending = None;
                    }
                    _ => {}
                }
            }
        }

        None
    }
}

pub fn available_tools() -> Vec<Value> {
    let mut out = Vec::new();
    if uno_enabled() {
        out.push(json!({
            "type": "function",
            "function": {
                "name": "uno_list_tasks",
                "description": "查看任务池里任务/项目的进度。只读。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project": { "type": "string" },
                        "status": { "type": "string" },
                        "limit": { "type": "integer" }
                    }
                }
            }
        }));
        out.push(json!({
            "type": "function",
            "function": {
                "name": "uno_get_task",
                "description": "查看某一个任务的详情。只读。",
                "parameters": {
                    "type": "object",
                    "properties": { "task_id": { "type": "integer" } },
                    "required": ["task_id"]
                }
            }
        }));
        out.push(json!({
            "type": "function",
            "function": {
                "name": "uno_propose_task",
                "description": "把对话里收集到的需求整理成待确认的提交摘要。只整理，不提交。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "acceptance": { "type": "string" },
                        "kind": { "type": "string", "enum": ["question", "chore", "code", "general"] },
                        "priority": { "type": "integer", "enum": [1, 2, 3, 4, 5] },
                        "follows": { "type": "integer" }
                    },
                    "required": ["title", "body"]
                }
            }
        }));
    }
    if svc_enabled() {
        out.push(json!({
            "type": "function",
            "function": {
                "name": "svc_list_services",
                "description": "列出 service-hub 里登记的服务。只读。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "running_only": { "type": "boolean" },
                        "limit": { "type": "integer" }
                    }
                }
            }
        }));
        out.push(json!({
            "type": "function",
            "function": {
                "name": "svc_start_service",
                "description": "启动 service-hub 里登记的一个服务。",
                "parameters": {
                    "type": "object",
                    "properties": { "name": { "type": "string" } },
                    "required": ["name"]
                }
            }
        }));
        out.push(json!({
            "type": "function",
            "function": {
                "name": "svc_propose_stop",
                "description": "准备停止一个服务：生成待确认摘要，不会真的停止。",
                "parameters": {
                    "type": "object",
                    "properties": { "name": { "type": "string" } },
                    "required": ["name"]
                }
            }
        }));
    }
    out
}

pub async fn execute_tool(
    name: &str,
    arguments: &Value,
    confirm: &mut ConfirmState,
    registry: &IntegrationsRegistry,
    repo_dir: &Path,
) -> String {
    match name {
        "uno_list_tasks" => {
            let entry = uno_entry(registry);
            match invoke_mcp(&entry, repo_dir, "list_tasks", arguments, None).await {
                Ok(v) => v.to_string(),
                Err(e) => format!("查询任务失败：{e}"),
            }
        }
        "uno_get_task" => {
            let entry = uno_entry(registry);
            match invoke_mcp(&entry, repo_dir, "get_task", arguments, None).await {
                Ok(v) => v.to_string(),
                Err(e) => format!("查询任务详情失败：{e}"),
            }
        }
        "uno_propose_task" => match confirm.propose_uno(arguments) {
            Ok(say) => json!({ "say": say }).to_string(),
            Err(e) => format!("草稿校验失败：{e}"),
        },
        "svc_list_services" => {
            let entry = svc_entry(registry, repo_dir);
            let args = json!({ "action": "list", "params": arguments });
            match invoke_skill(&entry, repo_dir, &args, None).await {
                Ok(v) => v.to_string(),
                Err(e) => format!("查询服务列表失败：{e}"),
            }
        }
        "svc_start_service" => {
            let entry = svc_entry(registry, repo_dir);
            let svc_name = arguments.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = json!({ "action": "start", "name": svc_name });
            match invoke_skill(&entry, repo_dir, &args, None).await {
                Ok(v) => v.to_string(),
                Err(e) => format!("启动服务失败：{e}"),
            }
        }
        "svc_propose_stop" => {
            let svc_name = arguments.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let entry = svc_entry(registry, repo_dir);
            let status_res = invoke_skill(&entry, repo_dir, &json!({ "action": "status", "name": svc_name }), None)
                .await
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "状态未知".to_string());
            match confirm.propose_svc_stop(svc_name, &status_res) {
                Ok(say) => json!({ "say": say }).to_string(),
                Err(e) => format!("停止提案失败：{e}"),
            }
        }
        other => format!("未知工具：{other}"),
    }
}
