//! A host's own lines in the console (data::host_lines): written by the persona model from the
//! host's persona, spoken ahead in the host's current voice, and spoken again in a new voice when the
//! voice changes (record).

use axum::{
    Json, Router,
    extract::{Query, State},
    http::header,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

use crate::data::host_lines::{self, HostLines};
use crate::data::host_voices;
use crate::response::{json_error, json_ok};
use crate::services::llm_route::Job;
use crate::services::llm_run::Ask;
use crate::services::voxcpm;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/console/host-lines", get(view))
        .route("/api/console/host-lines/generate", post(generate))
        .route("/api/console/host-lines/fillers", post(set_fillers))
        .route("/api/console/host-lines/audio", get(audio))
}

/// The saved voice the host speaks with now (host_voices::apply), if it has one.
pub fn current_voice(state: &AppState, avatar: &str) -> Option<String> {
    let mut persona = crate::data::avatars::load_persona(&state.paths.avatars_dir, avatar)?;
    host_voices::apply(&mut persona, &host_voices::load(&state.paths.host_voices_file, avatar), None);
    persona["voice_id"].as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Speaks the host's lines that its current voice has no recording of yet, in the background and
/// while no one is speaking: the fillers into the filler bank, the others into the phrase cache.
pub fn record(state: &Arc<AppState>, avatar: &str) {
    let lines = host_lines::load(&state.paths.avatars_dir, avatar);
    let Some(voice) = current_voice(state, avatar) else { return };
    if !lines.fillers.is_empty() {
        let watched = state.clone();
        state.fillers.fill_in_background(state.settings.voxcpm_url(), &voice, lines.fillers.clone(), move || {
            !watched.sessions.any_speaking()
        });
    }
    if !lines.cached_lines().is_empty() {
        if let Err(e) = voxcpm::start_fill_phrases(state.clone(), avatar, "voxcpm2", &voice) {
            tracing::warn!("the lines of {avatar} are not being spoken: {e}");
        }
    }
}

fn lines_view(state: &AppState, avatar: &str, lines: &HostLines) -> Value {
    let voice = current_voice(state, avatar).unwrap_or_default();
    let filler = |t: &String| json!({ "text": t, "ready": state.phrases.filler_audio_ready(&voice, t) });
    let cached = |t: &String| json!({ "text": t, "ready": state.phrases.phrase_audio_ready("voxcpm2", &voice, t) });
    json!({
        "avatar": avatar,
        "voice_id": voice,
        "fillers": lines.fillers.iter().map(filler).collect::<Vec<_>>(),
        "holding": lines.holding.iter().map(cached).collect::<Vec<_>>(),
        "catchphrases": lines.catchphrases.iter().map(cached).collect::<Vec<_>>(),
        "fillers_on": !lines.fillers.is_empty() && !lines.fillers_off,
        "progress": state.phrases.get_progress("voxcpm2", &voice),
    })
}

fn known_host(state: &AppState, avatar: &str) -> Result<Value, String> {
    if !crate::data::avatars::ready_avatars(&state.paths.avatars_dir).iter().any(|a| a == avatar) {
        return Err(format!("没有这个主播：{avatar}"));
    }
    crate::data::avatars::load_persona(&state.paths.avatars_dir, avatar).ok_or_else(|| "这个主播还没有人设".into())
}

async fn view(State(state): State<Arc<AppState>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let avatar = q.get("avatar").map(String::as_str).unwrap_or("");
    if let Err(e) = known_host(&state, avatar) {
        return json_error(e);
    }
    json_ok(lines_view(&state, avatar, &host_lines::load(&state.paths.avatars_dir, avatar)))
}

/// New lines from the persona model in place of the old ones, then spoken in the current voice.
async fn generate(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let avatar = body["avatar"].as_str().unwrap_or("");
    let persona = match known_host(&state, avatar) {
        Ok(p) => p,
        Err(e) => return json_error(e),
    };
    let name = persona["name"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(avatar);
    let prompt = host_lines::prompt(name, persona["system_prompt"].as_str().unwrap_or(""));
    let mut last = String::new();
    for _ in 0..2 {
        let message = json!({ "role": "user", "content": prompt });
        let ask = Ask {
            job: Job::RoleArchive,
            messages: std::slice::from_ref(&message),
            images: &[],
            thinking: None,
            max_tokens: None,
            timeout_secs: 180,
        };
        let reply = match state.llm().complete(ask).await {
            Ok(r) => r,
            Err(e) => return json_error(e),
        };
        match host_lines::parse(&reply.text) {
            Ok(mut lines) => {
                lines.fillers_off = host_lines::load(&state.paths.avatars_dir, avatar).fillers_off;
                if let Err(e) = host_lines::save(&state.paths.avatars_dir, avatar, &lines) {
                    return json_error(format!("保存失败：{e}"));
                }
                record(&state, avatar);
                return json_ok(lines_view(&state, avatar, &lines));
            }
            Err(e) => last = reply.bad_answer(Job::RoleArchive, &e),
        }
    }
    json_error(last)
}

async fn set_fillers(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let avatar = body["avatar"].as_str().unwrap_or("");
    if let Err(e) = known_host(&state, avatar) {
        return json_error(e);
    }
    let Some(on) = body["on"].as_bool() else {
        return json_error("on 要是 true 或 false");
    };
    let mut lines = host_lines::load(&state.paths.avatars_dir, avatar);
    if lines.fillers.is_empty() {
        return json_error("这个主播还没有垫话：先生成套话");
    }
    lines.fillers_off = !on;
    match host_lines::save(&state.paths.avatars_dir, avatar, &lines) {
        Ok(()) => json_ok(lines_view(&state, avatar, &lines)),
        Err(e) => json_error(e),
    }
}

/// 16 kHz mono 16-bit PCM WAV of `pcm` (-1..1).
fn wav_16k(pcm: &[f32]) -> Vec<u8> {
    let data = (pcm.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data as usize);
    for part in [&b"RIFF"[..], &(36 + data).to_le_bytes(), b"WAVEfmt ", &16u32.to_le_bytes(), &1u16.to_le_bytes(),
                 &1u16.to_le_bytes(), &16_000u32.to_le_bytes(), &32_000u32.to_le_bytes(), &2u16.to_le_bytes(),
                 &16u16.to_le_bytes(), b"data", &data.to_le_bytes()] {
        wav.extend_from_slice(part);
    }
    for s in pcm {
        wav.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    wav
}

/// The recording of one of the host's lines in its current voice (kind fillers, holding or
/// catchphrases; i its place), to hear in the console.
async fn audio(State(state): State<Arc<AppState>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let avatar = q.get("avatar").map(String::as_str).unwrap_or("");
    if let Err(e) = known_host(&state, avatar) {
        return json_error(e);
    }
    let lines = host_lines::load(&state.paths.avatars_dir, avatar);
    let kind = q.get("kind").map(String::as_str).unwrap_or("");
    let list = match kind {
        "fillers" => &lines.fillers,
        "holding" => &lines.holding,
        "catchphrases" => &lines.catchphrases,
        _ => return json_error("kind 要是 fillers、holding 或 catchphrases"),
    };
    let Some(text) = q.get("i").and_then(|i| i.parse::<usize>().ok()).and_then(|i| list.get(i)) else {
        return json_error("没有这一句");
    };
    let Some(voice) = current_voice(&state, avatar) else {
        return json_error("这个主播还没有声音");
    };
    let path = if kind == "fillers" {
        state.phrases.filler_audio_path(&voice, text)
    } else {
        state.phrases.phrase_audio_path("voxcpm2", &voice, text)
    };
    match voxcpm::read_npy_f32(&path) {
        Some(pcm) => ([(header::CONTENT_TYPE, "audio/wav"), (header::CACHE_CONTROL, "no-store")], wav_16k(&pcm)).into_response(),
        None => json_error("这一句还没用当前声音录好"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_recording_becomes_a_16k_wav() {
        let wav = super::wav_16k(&[0.0, 1.0, -1.0, 2.0]);
        assert_eq!((&wav[..4], &wav[8..16], wav.len()), (&b"RIFF"[..], &b"WAVEfmt "[..], 52));
        assert_eq!(i16::from_le_bytes([wav[46], wav[47]]), 32767);
        assert_eq!(i16::from_le_bytes([wav[50], wav[51]]), 32767, "clamped");
    }
}
