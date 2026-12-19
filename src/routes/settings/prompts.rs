//! Editor for Pi's local instructions. The submitted group and key are looked up
//! in the same catalog the page displays, never used as paths.
use crate::{
    claw::{
        client::TASK_SYSTEM,
        prompts::{self, Fields, Overrides},
        workspace,
    },
    data::avatars,
    response::{json_error, json_error_status, json_ok},
    routes::{live_chat, local_guard},
    services::{
        action_tags, chat::sanitize_agent_segment, directions, effects, filler, llm_route::Job,
        read_script, tuqu,
    },
    state::AppState,
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, sync::Arc};

#[derive(Serialize)]
struct Group {
    label: String,
    defaults: Fields,
    values: Fields,
    custom: Vec<String>,
}
type Groups = BTreeMap<String, Group>;

fn catalog(state: &AppState, data: &Overrides) -> Result<Groups, String> {
    let mut groups = Groups::new();
    let mut add = |id: &str, label: &str, mut defaults: Fields| {
        prompts::inherit(data, id, &mut defaults);
        let mut values = defaults.clone();
        let mut custom = vec![];
        if let Some(fields) = data.get(id) {
            for (k, v) in fields {
                if let Some(value) = values.get_mut(k) {
                    *value = v.clone();
                    custom.push(k.clone());
                }
            }
        }
        groups.insert(
            id.to_owned(),
            Group {
                label: label.to_owned(),
                defaults,
                values,
                custom,
            },
        );
    };
    let fields = |rows: &[(&str, &str)]| {
        rows.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    add(
        "hosts",
        "主播通用规则",
        fields(&[
            ("AGENTS.md", workspace::HOST_AGENTS),
            ("USER.md", workspace::HOST_USER),
        ]),
    );
    add(
        "tasks",
        "后台任务",
        Job::ALL
            .iter()
            .map(|job| (job.role().to_owned(), TASK_SYSTEM.to_owned()))
            .collect(),
    );
    add(
        "live",
        "直播弹幕",
        fields(&[
            ("reply", live_chat::LIVE_REPLY),
            ("decide", live_chat::DECIDE_GUIDANCE),
            ("search", live_chat::SEARCH_ASK),
        ]),
    );
    add(
        "format",
        "回复与任务指令",
        fields(&[
            ("speech", directions::PROMPT),
            ("mood", action_tags::MOOD_PROMPT),
            ("action", action_tags::ACTION_PROMPT),
            ("effect", effects::EFFECT_PROMPT),
            ("director", read_script::DIRECTOR),
            ("filler", filler::AFTER_FILLER_NOTE),
            ("photo", tuqu::PHOTO_PROMPT),
            ("edit", tuqu::EDIT_PROMPT),
            ("work", tuqu::WORK_SYSTEM),
            ("rewrite", tuqu::REWRITE_SYSTEM),
        ]),
    );
    add(
        "owner",
        "主人模式 · Pi 内置提示词",
        fields(&[("mode", "append")]),
    );

    let ws = state.paths.repo_root.join("data/pi/workspaces");
    let mut agents = BTreeMap::new();
    let dir = &state.paths.avatars_dir;
    for id in avatars::ready_avatars(dir) {
        let p = avatars::load_persona(dir, &id).unwrap_or_default();
        let name = p["name"].as_str().unwrap_or(&id);
        let intro = p["intro"].as_str().unwrap_or_default();
        let prompt = p["system_prompt"].as_str().unwrap_or_default();
        agents.insert(
            format!("host-{}", sanitize_agent_segment(&id)),
            (
                format!("形象 · {name} · {id}"),
                workspace::draft(name, intro, prompt),
            ),
        );
    }
    for host in state
        .live_hosts
        .load_hosts()
        .into_iter()
        .filter(|h| h.role.is_none())
    {
        agents.insert(
            format!("host-{}", sanitize_agent_segment(&host.id)),
            (
                format!("直播链接 · {} · {}", host.name, host.id),
                workspace::draft(&host.name, &host.intro, &host.system_prompt),
            ),
        );
    }
    for role in avatars::list_roles(dir) {
        let name = role.name.as_str().unwrap_or(&role.id);
        agents.insert(
            format!("role-{}", sanitize_agent_segment(&role.id)),
            (
                format!("角色 · {name} · {}", role.id),
                workspace::draft(
                    name,
                    role.intro.as_str().unwrap_or_default(),
                    &role.system_prompt,
                ),
            ),
        );
    }
    let owner = state.pi_harness.owner_agent();
    let mut owner_files =
        workspace::read(&ws, &owner.replacen("owner-", "host-", 1)).map_err(|e| e.to_string())?;
    owner_files.insert("AGENTS.md".into(), workspace::OWNER_AGENTS.into());
    owner_files.insert("USER.md".into(), workspace::OWNER_USER.into());
    agents.insert(
        owner.to_owned(),
        (format!("主人对话 · {owner}"), owner_files),
    );
    if ws.exists() {
        for entry in fs::read_dir(&ws).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if (id.starts_with("host-") || id.starts_with("role-"))
                && entry.file_type().map_err(|e| e.to_string())?.is_dir()
            {
                agents
                    .entry(id.clone())
                    .or_insert((format!("已有工作区 · {id}"), Fields::new()));
            }
        }
    }
    for (id, (name, mut defaults)) in agents {
        let saved = workspace::read(&ws, &id).map_err(|e| e.to_string())?;
        if !saved.is_empty() {
            defaults = saved;
        }
        for key in workspace::FILES {
            defaults.entry(key.to_string()).or_default();
        }
        add(&id, &name, defaults);
    }
    Ok(groups)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    group: String,
    changes: BTreeMap<String, Option<String>>,
}

fn validate(groups: &Groups, edit: &Edit, owner: &str) -> Result<(), String> {
    let group = groups
        .get(&edit.group)
        .ok_or("找不到这个 Pi 工作区，请刷新页面")?;
    if edit.changes.is_empty() {
        return Err("没有要保存的提示词".into());
    }
    for (key, value) in &edit.changes {
        if !group.defaults.contains_key(key) {
            return Err("不支持的提示词".into());
        }
        let Some(text) = value else { continue };
        if text.chars().count() > workspace::MAX_CHARS || text.contains('\0') {
            return Err(format!("{key} 最多 20000 字，不能含空字符"));
        }
        if key == "mode" && !matches!(text.as_str(), "append" | "replace") {
            return Err("未知的主人提示词模式".into());
        }
        if edit.group == "tasks" && text.trim().is_empty() {
            return Err("任务系统提示词不能为空".into());
        }
    }
    // Pi falls back to the built-in coding assistant when its replacement is empty.
    let owner_replace = groups["owner"].values["mode"] == "replace";
    for (id, target) in groups {
        let shared = edit.group == "hosts" && (id.starts_with("host-") || id.starts_with("role-"));
        if id != &edit.group && !shared && !(edit.group == "owner" && id == owner) {
            continue;
        }
        for pair in [
            crate::claw::pi_workspace::SYSTEM_FILES,
            crate::claw::pi_workspace::AGENTS_FILES,
        ] {
            let system = pair[0] == "SOUL.md";
            if system && !target.values.contains_key(pair[0]) {
                continue;
            }
            if shared && system {
                continue;
            }
            let joined = pair
                .iter()
                .filter_map(|k| target.values.get(*k))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if system && joined.is_empty() && (id != owner || owner_replace) {
                return Err(format!(
                    "请先为「{}」填写人设或身份，避免 Pi 启用内置编程助手",
                    target.label
                ));
            }
            if joined.chars().count() > workspace::MAX_CHARS {
                return Err(format!(
                    "「{}」的 {} 合并后最多 20000 字",
                    target.label,
                    pair.join(" 和 ")
                ));
            }
        }
    }
    Ok(())
}

fn allowed(headers: &HeaderMap) -> bool {
    local_guard::local_direct(headers) && local_guard::not_cross_site(headers)
}

fn denied() -> Response {
    json_error_status(
        StatusCode::FORBIDDEN,
        "请从本机或局域网的设置页管理 Pi 提示词",
    )
}

fn view(state: &AppState) -> Response {
    match catalog(state, &state.pi_harness.prompts.snapshot()) {
        Ok(groups) => json_ok(serde_json::json!({"groups":groups})),
        Err(e) => json_error(e),
    }
}

pub(super) async fn get_prompts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !allowed(&headers) {
        return denied();
    }
    view(&state)
}

pub(super) async fn save_prompts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !allowed(&headers) {
        return denied();
    }
    let Ok(edit) = serde_json::from_value::<Edit>(body) else {
        return json_error("请提交提示词文本或恢复默认值");
    };
    let harness = &state.pi_harness;
    let result = harness.prompts.save(
        &state.paths.repo_root.join("data/pi"),
        &edit.group,
        &edit.changes,
        |next| validate(&catalog(&state, next)?, &edit, harness.owner_agent()),
    );
    if let Err(e) = result {
        return json_error(e);
    }
    harness
        .reload_prompts(&edit.group, edit.changes.keys())
        .await;
    view(&state)
}
