use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use crate::data::moods::{ACTION_KIND, MoodSpec, NEUTRAL};

pub const NEEDS_FILE: &str = "ditto_source.pkl";

pub fn valid_id(id: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[\w-]+$").unwrap());
    !id.is_empty() && re.is_match(id)
}

pub fn ready_avatars(avatars_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(avatars_dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if e.path().join(NEEDS_FILE).is_file() {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    out.sort();
    out
}

pub fn pick_default(wanted: &str, avatars: &[String]) -> Option<String> {
    if avatars.iter().any(|a| a == wanted) {
        Some(wanted.to_string())
    } else {
        avatars.first().cloned()
    }
}

pub fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.as_object().cloned()
}

pub fn load_persona(avatars_dir: &Path, avatar_id: &str) -> Option<Value> {
    let obj = read_json_object(&avatars_dir.join(avatar_id).join("persona.json"))?;
    let has_prompt = obj
        .get("system_prompt")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if has_prompt {
        Some(Value::Object(obj))
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleRecord {
    pub id: String,
    pub name: Value,
    pub intro: Value,
    pub system_prompt: String,
    pub voice_id: Value,
    pub fillers: Value,
    pub idle_topics: Value,
    pub work: String,
    pub moment: String,
}

impl RoleRecord {
    pub fn console_summary(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "intro": self.intro,
            "work": self.work,
            "moment": self.moment,
            "fillers": self.fillers,
        })
    }

    pub fn roles_list_summary(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "intro": self.intro,
            "work": self.work,
            "moment": self.moment,
        })
    }
}

pub fn load_role(avatars_dir: &Path, role_id: &str) -> Option<RoleRecord> {
    if !valid_id(role_id) {
        return None;
    }
    let dir = avatars_dir.join(role_id);
    let persona = read_json_object(&dir.join("persona.json"))?;
    let archive = read_json_object(&dir.join("archive.json"))?;
    let immersed = persona
        .get("immersed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let system_prompt = persona
        .get("system_prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !immersed || system_prompt.is_empty() {
        return None;
    }
    Some(RoleRecord {
        id: role_id.to_string(),
        name: persona.get("name").cloned().unwrap_or(Value::Null),
        intro: persona.get("intro").cloned().unwrap_or(Value::Null),
        system_prompt,
        voice_id: persona.get("voice_id").cloned().unwrap_or(Value::Null),
        fillers: persona.get("fillers").cloned().unwrap_or(Value::Null),
        idle_topics: persona.get("idle_topics").cloned().unwrap_or(Value::Null),
        work: archive
            .get("work")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        moment: archive
            .get("moment")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

pub fn list_roles(avatars_dir: &Path) -> Vec<RoleRecord> {
    let Ok(entries) = fs::read_dir(avatars_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|n| load_role(avatars_dir, &n))
        .collect()
}

pub fn read_role_archive(avatars_dir: &Path, role_id: &str) -> Option<Value> {
    load_role(avatars_dir, role_id)?;
    read_json_object(&avatars_dir.join(role_id).join("archive.json")).map(Value::Object)
}

/// Computes `(choices, actions)` matching `ClipScheduler.choices` and `list(ClipScheduler.actions)`.
pub fn avatar_clip_choices_and_actions(
    avatars_dir: &Path,
    avatar_id: &str,
    moods: &IndexMap<String, MoodSpec>,
) -> (Vec<String>, Vec<String>) {
    let path = avatars_dir.join(avatar_id).join("clips.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(clips) = serde_json::from_str::<Vec<Value>>(&raw) else {
        return (Vec::new(), Vec::new());
    };

    let emotions: HashSet<String> = clips
        .iter()
        .filter_map(|c| c.get("emotion").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    let mut order: Vec<String> = moods.keys().cloned().collect();
    let mut extra: Vec<String> = emotions
        .iter()
        .filter(|e| !moods.contains_key(*e))
        .cloned()
        .collect();
    extra.sort();
    order.extend(extra);

    let clip_uses = |c: &Value, use_name: &str| -> bool {
        if let Some(v) = c.get(use_name) {
            return v.as_bool().unwrap_or(false);
        }
        let emo = c.get("emotion").and_then(|v| v.as_str()).unwrap_or("");
        let kind = moods.get(emo).map(|m| m.kind.as_str()).unwrap_or("speech");
        kind == use_name || (use_name == "speech" && emo == NEUTRAL)
    };

    let mut speech_moods: Vec<String> = Vec::new();
    let mut actions: Vec<String> = Vec::new();

    for m in &order {
        let has_speech = clips.iter().any(|c| {
            c.get("emotion").and_then(|v| v.as_str()) == Some(m.as_str()) && clip_uses(c, "speech")
        });
        if has_speech {
            speech_moods.push(m.clone());
        }
        let is_action = moods.get(m).map(|s| s.kind.as_str() == ACTION_KIND).unwrap_or(false);
        if is_action
            && clips
                .iter()
                .any(|c| c.get("emotion").and_then(|v| v.as_str()) == Some(m.as_str()))
        {
            actions.push(m.clone());
        }
    }

    let mut choices = vec![NEUTRAL.to_string()];
    for m in speech_moods {
        if m != NEUTRAL && moods.contains_key(&m) {
            choices.push(m);
        }
    }
    (choices, actions)
}

#[cfg(test)]
mod effect_tests {
    use super::*;

    fn spec(kind: &str) -> MoodSpec {
        serde_json::from_value(serde_json::json!({ "label": kind, "kind": kind })).unwrap()
    }

    /// An effect clip (made from a tuqu effect, not a mood of the catalog) is played only when it
    /// is asked for: never as a mood for sentences, nor by the random performance.
    #[test]
    fn an_effect_clip_is_neither_a_speech_mood_nor_an_action() {
        let dir = tempfile::tempdir().unwrap();
        let avatar = dir.path().join("su");
        fs::create_dir_all(&avatar).unwrap();
        let clips = serde_json::json!([
            { "name": "neutral_1", "emotion": "neutral", "start": 0, "end": 10, "idle": true, "speech": true },
            { "name": "wave_1", "emotion": "wave", "start": 10, "end": 20, "idle": false, "speech": false },
            { "name": "fx_abcdef_1", "emotion": "fx_abcdef", "start": 20, "end": 30,
              "idle": false, "speech": false, "lip_sync": false },
        ]);
        fs::write(avatar.join("clips.json"), clips.to_string()).unwrap();
        let moods: IndexMap<String, MoodSpec> =
            [("neutral".to_string(), spec("idle")), ("wave".to_string(), spec(ACTION_KIND))].into_iter().collect();
        let (choices, actions) = avatar_clip_choices_and_actions(dir.path(), "su", &moods);
        assert_eq!((choices, actions), (vec!["neutral".to_string()], vec!["wave".to_string()]));
    }
}
