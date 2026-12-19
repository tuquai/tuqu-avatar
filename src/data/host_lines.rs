//! A host's own lines, written by the persona model from its persona and spoken ahead in its voice:
//! lead-in words played the moment a question arrives (fillers), lines said before looking something
//! up (holding), and catchphrases the reply model may use. Kept in `avatars/<id>/host_lines.json`
//! beside phrases.json, so a re-import (which rewrites persona.json) keeps them.
//!
//! Fillers are spoken into the filler bank; holding lines and catchphrases into the phrase pool's
//! cache, so a reply sentence that is one of them plays at once (chat::synthesize).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::phrases::{MAX_FILLER_CHARS, MAX_FILLERS, normalize_line};

pub const MAX_HOLDING: usize = 6;
pub const MAX_HOLDING_CHARS: usize = 30;
pub const MAX_CATCHPHRASES: usize = 10;
pub const MAX_CATCHPHRASE_CHARS: usize = 30;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostLines {
    #[serde(default)]
    pub fillers: Vec<String>,
    #[serde(default)]
    pub holding: Vec<String>,
    #[serde(default)]
    pub catchphrases: Vec<String>,
    /// the console turned the fillers off for this host; they are on while it has some
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fillers_off: bool,
}

impl HostLines {
    /// The fillers to play, none when turned off.
    pub fn live_fillers(&self) -> &[String] {
        if self.fillers_off { &[] } else { &self.fillers }
    }

    /// The lines spoken into the phrase pool's cache.
    pub fn cached_lines(&self) -> Vec<String> {
        self.holding.iter().chain(&self.catchphrases).cloned().collect()
    }

    /// What the reply model is told about the catchphrases; empty when there are none.
    pub fn prompt_note(&self) -> String {
        if self.catchphrases.is_empty() {
            return String::new();
        }
        let list: Vec<String> = self.catchphrases.iter().map(|c| format!("「{c}」")).collect();
        format!(
            "你的口头禅：{}。合适的时候自然地说其中一句，要单独成句、一字不改；不要每次都说，也不要硬塞。",
            list.join("")
        )
    }
}

fn file(avatars_dir: &Path, avatar: &str) -> PathBuf {
    avatars_dir.join(avatar).join("host_lines.json")
}

pub fn load(avatars_dir: &Path, avatar: &str) -> HostLines {
    if !super::avatars::valid_id(avatar) {
        return HostLines::default();
    }
    fs::read_to_string(file(avatars_dir, avatar))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save(avatars_dir: &Path, avatar: &str, lines: &HostLines) -> Result<(), String> {
    if !super::avatars::valid_id(avatar) {
        return Err(format!("bad avatar id '{avatar}'"));
    }
    let path = file(avatars_dir, avatar);
    let tmp = path.with_extension("json.tmp");
    let encoded = serde_json::to_string_pretty(lines).map_err(|e| e.to_string())?;
    fs::write(&tmp, encoded).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// What the persona model is asked for the host's lines.
pub fn prompt(name: &str, persona: &str) -> String {
    format!(
        "下面是直播主播「{name}」的人设。请按这个人设，写出主播直播时会反复用到的几类话，要有这个人自己的说话味道和用词，口语，适合直接念出来。\n\n\
         人设：\n{persona}\n\n\
         只输出一个 JSON 对象，不要别的文字：\n\
         {{\"fillers\": [5 到 8 句垫话：观众刚问完、主播开口回答前脱口而出的语气词或缓冲，每句 3 到 12 字，不提具体内容，例如「嗯……让我想想啊。」],\n\
         \"holding\": [3 到 5 句：主播要去查资料前说的话，每句 8 到 20 字，不带观众名字，例如「这个我得查一查，马上告诉你。」],\n\
         \"catchphrases\": [5 到 8 句口头禅或招牌句，每句 4 到 20 字，能放在回答里单独成句]}}"
    )
}

/// The first {...} of a model's answer as host lines within the limits; Err says what is off.
pub fn parse(answer: &str) -> Result<HostLines, String> {
    let (start, end) = (answer.find('{'), answer.rfind('}'));
    let Some((start, end)) = start.zip(end).filter(|(s, e)| s < e) else {
        return Err("回答里没有 JSON".into());
    };
    let v: Value = serde_json::from_str(&answer[start..=end]).map_err(|e| format!("JSON 不对：{e}"))?;
    let list = |key: &str, least: usize, most: usize, chars: usize| -> Result<Vec<String>, String> {
        let mut seen = HashSet::new();
        let items: Vec<String> = v[key]
            .as_array()
            .ok_or_else(|| format!("缺少 {key}"))?
            .iter()
            .filter_map(|s| s.as_str().map(str::trim))
            .filter(|s| !s.is_empty() && s.chars().count() <= chars)
            .filter(|s| seen.insert(normalize_line(s)))
            .take(most)
            .map(str::to_owned)
            .collect();
        if items.len() < least {
            return Err(format!("{key} 只有 {} 句能用（要至少 {least} 句，每句不超过 {chars} 字）", items.len()));
        }
        Ok(items)
    };
    Ok(HostLines {
        fillers: list("fillers", 3, MAX_FILLERS, MAX_FILLER_CHARS)?,
        holding: list("holding", 2, MAX_HOLDING, MAX_HOLDING_CHARS)?,
        catchphrases: list("catchphrases", 3, MAX_CATCHPHRASES, MAX_CATCHPHRASE_CHARS)?,
        fillers_off: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &str = r#"好的：{"fillers": ["嗯……让我想想啊。", "哎呀，这个嘛。", "好嘞！", "嗯……让我想想啊。", "这一句实在是太长太长了已经超过二十个字的限制了啊啊啊"],
        "holding": ["这个我得查一查，马上告诉你。", "等我翻翻资料哦。"],
        "catchphrases": ["宝子们冲呀！", "露娜在这儿呢。", "稳稳的。"]}"#;

    #[test]
    fn an_answer_keeps_the_lines_within_limits_once_each() {
        let lines = parse(ANSWER).unwrap();
        assert_eq!(lines.fillers, ["嗯……让我想想啊。", "哎呀，这个嘛。", "好嘞！"]);
        assert_eq!(lines.holding.len(), 2);
        assert_eq!(lines.cached_lines().len(), 5);
        assert!(parse(r#"{"fillers": ["嗯"], "holding": [], "catchphrases": []}"#).is_err());
        assert!(parse("没有").is_err());
    }

    #[test]
    fn turned_off_fillers_are_kept_but_not_played() {
        let mut lines = parse(ANSWER).unwrap();
        assert_eq!(lines.live_fillers().len(), 3);
        lines.fillers_off = true;
        assert!(lines.live_fillers().is_empty());
        assert_eq!(lines.fillers.len(), 3);
    }

    #[test]
    fn the_file_survives_alongside_the_persona() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("luna")).unwrap();
        assert_eq!(load(dir.path(), "luna"), HostLines::default());
        let lines = parse(ANSWER).unwrap();
        save(dir.path(), "luna", &lines).unwrap();
        assert_eq!(load(dir.path(), "luna"), lines);
        assert!(lines.prompt_note().contains("「宝子们冲呀！」"));
        assert_eq!(HostLines::default().prompt_note(), "");
    }
}
