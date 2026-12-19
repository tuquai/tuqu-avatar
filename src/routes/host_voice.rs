//! A host's voice in the console (data::host_voices): speak with the package's voice, one made here
//! or any other saved voice, clone one from an uploaded clip, or have one designed from the host's persona: the persona
//! model describes the voice and writes a sample line, VoxCPM2 speaks it in a few voices to choose
//! from, and the chosen one is kept.

use axum::{
    Json, Router,
    extract::{Multipart, State},
    response::Response,
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use std::sync::Arc;

use crate::data::avatars::{load_persona, ready_avatars};
use crate::data::host_voices::{self, LocalVoice};
use crate::response::{json_error, json_ok};
use crate::services::llm_route::Job;
use crate::services::llm_run::Ask;
use crate::services::voxcpm;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/console/host-voice/use", post(use_voice))
        .route("/api/console/host-voice/suggest", post(suggest))
        .route("/api/console/host-voice/sample", post(sample))
        .route("/api/console/host-voice/design", post(keep_design))
        .route("/api/console/host-voice/upload", post(upload))
}

/// The persona of a ready host, or what is wrong.
fn host(state: &AppState, avatar: &str) -> Result<Value, String> {
    if !ready_avatars(&state.paths.avatars_dir).iter().any(|a| a == avatar) {
        return Err(format!("没有这个主播：{avatar}"));
    }
    load_persona(&state.paths.avatars_dir, avatar).ok_or_else(|| "这个主播还没有人设".to_string())
}

fn host_name(persona: &Value, avatar: &str) -> String {
    persona["name"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(avatar).trim().to_owned()
}

/// The voice library, None when the voice service cannot be asked.
async fn library(state: &AppState) -> Option<Vec<Value>> {
    let (ok, list) = super::console::probe_voxcpm_voices(&state.http_client, &state.settings.voxcpm_url()).await;
    ok.then_some(list)
}

/// The persona with the host's voices applied (host_voices::apply).
fn applied(state: &AppState, avatar: &str, mut persona: Value, library: Option<&[Value]>) -> Value {
    let host = host_voices::load(&state.paths.host_voices_file, avatar);
    host_voices::apply(&mut persona, &host, library);
    persona
}

/// The host's voices as the pages see them after a change.
async fn voices_view(state: &AppState, avatar: &str, persona: Value) -> Value {
    let lib = library(state).await;
    let p = applied(state, avatar, persona, lib.as_deref());
    json!({
        "avatar": avatar,
        "voice_id": p["voice_id"],
        "voice_source": p["voice_source"],
        "package_voice_id": p["package_voice_id"],
        "voices": p["voices"],
    })
}

async fn use_voice(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let avatar = body["avatar"].as_str().unwrap_or("");
    let persona = match host(&state, avatar) {
        Ok(p) => p,
        Err(e) => return json_error(e),
    };
    let wanted = body["voice_id"].as_str().map(str::trim).filter(|s| !s.is_empty());
    if let (Some(id), Some(list)) = (wanted, library(&state).await) {
        if !list.iter().any(|v| v["id"] == json!(id)) {
            return json_error("语音库里没有这个声音");
        }
    }
    // the package's own voice is not kept here: choosing it is choosing none, unless a new voice
    // overwrote it and it is just another saved voice now
    let package = persona["voice_id"].as_str();
    let replaced = host_voices::load(&state.paths.host_voices_file, avatar).replaced_package;
    let id = wanted.filter(|id| Some(*id) != package || replaced.as_deref() == Some(*id));
    match host_voices::update(&state.paths.host_voices_file, avatar, |h| Ok(h.choose(id))) {
        Ok(()) => {
            super::host_lines::record(&state, avatar);
            json_ok(voices_view(&state, avatar, persona).await)
        }
        Err(e) => json_error(e),
    }
}

/// Another host speaks with `id`, has it among its voices, or brought it in its package.
fn used_elsewhere(state: &AppState, avatar: &str, id: &str) -> bool {
    ready_avatars(&state.paths.avatars_dir).iter().filter(|a| a.as_str() != avatar).any(|other| {
        let package = load_persona(&state.paths.avatars_dir, other).is_some_and(|p| p["voice_id"] == json!(id));
        let h = host_voices::load(&state.paths.host_voices_file, other);
        package || h.current.as_deref() == Some(id) || h.voices.iter().any(|v| v.id == id)
    })
}

/// What the persona model is asked for a voice that fits the host.
fn suggest_prompt(name: &str, persona: &str) -> String {
    format!(
        "下面是直播主播「{name}」的人设。请为语音合成模型设计这个主播的声音。\n\n\
         人设：\n{persona}\n\n\
         只输出一个 JSON 对象，不要别的文字：\n\
         {{\"description\": \"声音描述，不超过 40 字，写清性别、年龄感、音色、语气和语速，例如：二十出头的年轻女性，声音清亮甜美，语气活泼，语速稍快\", \
         \"text\": \"一句 20 到 40 字、像这个主播在直播里会说的话，用来试听\"}}"
    )
}

/// The first {...} in a model's answer, with the two texts it must have.
fn parse_suggestion(answer: &str) -> Result<(String, String), String> {
    let (start, end) = (answer.find('{'), answer.rfind('}'));
    let Some((start, end)) = start.zip(end).filter(|(s, e)| s < e) else {
        return Err("回答里没有 JSON".into());
    };
    let v: Value = serde_json::from_str(&answer[start..=end]).map_err(|e| format!("JSON 不对：{e}"))?;
    let text_of = |key: &str, limit: usize| -> Result<String, String> {
        let s = v[key].as_str().map(str::trim).unwrap_or("");
        match s.chars().count() {
            0 => Err(format!("缺少 {key}")),
            n if n > limit => Err(format!("{key} 太长（{n} 字）")),
            _ => Ok(s.to_owned()),
        }
    };
    Ok((text_of("description", 80)?, text_of("text", 80)?))
}

/// A voice description and a sample line written from the host's persona.
async fn suggest(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let avatar = body["avatar"].as_str().unwrap_or("");
    let persona = match host(&state, avatar) {
        Ok(p) => p,
        Err(e) => return json_error(e),
    };
    let name = host_name(&persona, avatar);
    let background = persona["system_prompt"].as_str().unwrap_or("");
    let mut last = String::new();
    for _ in 0..2 {
        let message = json!({ "role": "user", "content": suggest_prompt(&name, background) });
        let ask = Ask {
            job: Job::RoleArchive,
            messages: std::slice::from_ref(&message),
            images: &[],
            thinking: None,
            max_tokens: None,
            timeout_secs: 120,
        };
        let reply = match state.llm().complete(ask).await {
            Ok(r) => r,
            Err(e) => return json_error(e),
        };
        match parse_suggestion(&reply.text) {
            Ok((description, text)) => return json_ok(json!({ "description": description, "text": text })),
            Err(e) => last = reply.bad_answer(Job::RoleArchive, &e),
        }
    }
    json_error(last)
}

fn description_and_text(body: &Value) -> Result<(String, String), String> {
    let description = body["description"].as_str().unwrap_or("").trim().to_owned();
    let text = body["text"].as_str().unwrap_or("").trim().to_owned();
    if description.is_empty() || text.is_empty() {
        return Err("要有声音描述和试听台词".into());
    }
    if description.chars().count() > 120 || text.chars().count() > 120 {
        return Err("声音描述和试听台词各不超过 120 字".into());
    }
    Ok((description, text))
}

/// One candidate voice: the sample line spoken from the description with a new seed.
async fn sample(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let (description, text) = match description_and_text(&body) {
        Ok(pair) => pair,
        Err(e) => return json_error(e),
    };
    let seed = rand::random::<u32>() % 1_000_000_000;
    match voxcpm::design_sample_wav(&state.settings.voxcpm_url(), &text, &description, seed).await {
        Ok(wav) => json_ok(json!({ "seed": seed, "audio": format!("data:audio/wav;base64,{}", B64.encode(wav)) })),
        Err(e) => json_error(e),
    }
}

/// Saves a new voice of the host made by `create(name)`: over its current own voice, the package's
/// included (`overwrite`: it takes that name, and the old voice leaves the library unless another
/// host uses it), or beside it; either way it becomes the current one, and the host's
/// lines are spoken in it (host_lines::record).
async fn save_new<F, Fut>(state: &Arc<AppState>, avatar: &str, persona: Value, overwrite: bool, kind: &str, create: F) -> Response
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let name = host_name(&persona, avatar);
    let lib = library(state).await;
    let now = applied(state, avatar, persona.clone(), lib.as_deref());
    let package = now["voices"].as_array().and_then(|list| list.iter().find(|v| v["kind"] == "package")).cloned();
    let package = package.as_ref().and_then(|v| v["id"].as_str().zip(v["name"].as_str()));
    let plan = host_voices::load(&state.paths.host_voices_file, avatar).plan(&name, package, overwrite);
    let saved = match create(plan.name.clone()).await {
        Ok(saved) => saved,
        Err(e) => return json_error(e),
    };
    let Some(id) = saved["id"].as_str().filter(|s| !s.is_empty()).map(str::to_owned) else {
        return json_error("语音库没有返回新音色的 id");
    };
    let voice = LocalVoice { id, name: plan.name.clone(), kind: kind.to_owned() };
    if let Err(e) = host_voices::update(&state.paths.host_voices_file, avatar, |h| {
        h.add(voice, &plan);
        Ok(())
    }) {
        return json_error(format!("保存失败：{e}"));
    }
    match plan.replaced {
        Some(old) if used_elsewhere(state, avatar, &old) => {
            tracing::info!("the overwritten voice {old} stays in the library: another host uses it");
        }
        Some(old) => {
            if let Err(e) = voxcpm::delete_voice(&state.settings.voxcpm_url(), &old).await {
                tracing::warn!("the overwritten voice {old} stays in the library: {e}");
            }
        }
        None => {}
    }
    super::host_lines::record(state, avatar);
    json_ok(voices_view(state, avatar, persona).await)
}

fn overwrite(mode: &str) -> Result<bool, String> {
    match mode {
        "overwrite" => Ok(true),
        "keep" => Ok(false),
        _ => Err("保存方式要选覆盖（overwrite）或并存（keep）".into()),
    }
}

/// Keeps the candidate voice of `seed` as the host's voice.
async fn keep_design(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let avatar = body["avatar"].as_str().unwrap_or("");
    let persona = match host(&state, avatar) {
        Ok(p) => p,
        Err(e) => return json_error(e),
    };
    let (description, text) = match description_and_text(&body) {
        Ok(pair) => pair,
        Err(e) => return json_error(e),
    };
    let Some(seed) = body["seed"].as_i64() else {
        return json_error("要选一个试听过的声音");
    };
    let over = match overwrite(body["mode"].as_str().unwrap_or("")) {
        Ok(o) => o,
        Err(e) => return json_error(e),
    };
    let base = state.settings.voxcpm_url();
    save_new(&state, avatar, persona, over, "design", |name| async move {
        voxcpm::lock_designed_voice(&base, seed, &description, &text, Some(&name)).await
    })
    .await
}

/// Clones the host's voice from an uploaded clip (fields avatar, mode, audio).
async fn upload(State(state): State<Arc<AppState>>, mut multipart: Multipart) -> Response {
    let (mut avatar, mut mode) = (String::new(), String::new());
    let mut audio: Option<(Vec<u8>, String, String)> = None;
    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name() {
            Some("audio") => {
                let filename = percent_decode_str(field.file_name().unwrap_or("")).decode_utf8_lossy().into_owned();
                let content_type = field.content_type().unwrap_or("").to_owned();
                match field.bytes().await {
                    Ok(b) => audio = Some((b.to_vec(), filename, content_type)),
                    Err(e) => return json_error(format!("读不到上传的声音：{e}")),
                }
            }
            Some("avatar") => avatar = field.text().await.unwrap_or_default().trim().to_owned(),
            Some("mode") => mode = field.text().await.unwrap_or_default().trim().to_owned(),
            _ => {}
        }
    }
    let persona = match host(&state, &avatar) {
        Ok(p) => p,
        Err(e) => return json_error(e),
    };
    let over = match overwrite(&mode) {
        Ok(o) => o,
        Err(e) => return json_error(e),
    };
    let Some((bytes, filename, content_type)) = audio else {
        return json_error("没有收到参考声音");
    };
    let base = state.settings.voxcpm_url();
    save_new(&state, &avatar, persona, over, "upload", |name| async move {
        voxcpm::add_voice(&base, bytes, filename, content_type, name).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suggestion_needs_both_texts_within_limits() {
        let ok = "好的：{\"description\": \"年轻女性，声音甜美\", \"text\": \"大家好呀，欢迎来到直播间！\"} 完";
        assert_eq!(parse_suggestion(ok).unwrap().0, "年轻女性，声音甜美");
        assert!(parse_suggestion("{\"description\": \"年轻女性\"}").is_err());
        assert!(parse_suggestion("没有").is_err());
        let long = format!("{{\"description\": \"{}\", \"text\": \"好\"}}", "长".repeat(81));
        assert!(parse_suggestion(&long).is_err());
    }
}
