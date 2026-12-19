//! Runtime motion effects supplied by installed avatars.
use std::{fs, path::Path};
use serde_json::{Map, Value};
use crate::data::avatars::read_json_object;
use crate::state::AppState;

fn effects_of(work: &Path) -> Map<String, Value> {
    read_json_object(&work.join("pack.json"))
        .and_then(|pack| pack.get("effects").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

// ─── Live: the host asks for an effect, the console plays one ─────────────────────────────────

/// The TagFilter kind of `[动效:名称]` (services/tuqu.rs TAG_WORDS).
pub const MOTION_KIND: &str = "motion";

/// A session's effects: when each was asked for, and the one waiting to play (one at a time; it
/// starts once no speech has the picture, services/playback.rs).
#[derive(Debug, Default)]
pub struct EffectBook {
    asked: std::collections::HashMap<String, Vec<std::time::Instant>>,
    pending: Option<String>,
}

impl EffectBook {
    /// Ok when the host may ask for effect `key` now, else why not.
    pub fn may_ask(&self, _key: &str, _now: std::time::Instant) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("上一个动效还在等着放".into());
        }
        Ok(())
    }

    /// Effect `key` waits to play; one pending effect at a time.
    pub fn ask(&mut self, key: &str, manual: bool, now: std::time::Instant) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("上一个动效还在等着放".into());
        }
        if !manual {
            self.may_ask(key, now)?;
        }
        self.asked.entry(key.to_owned()).or_default().push(now);
        self.pending = Some(key.to_owned());
        Ok(())
    }

    pub fn pending(&self) -> Option<&str> {
        self.pending.as_deref()
    }

    /// The waiting effect has started (or was cancelled with the turn).
    pub fn started(&mut self) {
        self.pending = None;
    }
}

fn bare_name(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric() || *c == '_').collect()
}

fn theme_stem(s: &str) -> String {
    let mut stem = bare_name(s);
    for suffix in ["氛围", "特效", "动效", "效果"] {
        if let Some(stripped) = stem.strip_suffix(suffix) {
            if stripped.chars().count() >= 2 {
                stem = stripped.to_owned();
            }
        }
    }
    stem
}

/// (key, name) of the effects built into avatar `avatar_id` (its clips.json clips without lips)
/// that its pack still has, in clips.json order.
pub fn built_effects(avatars_dir: &Path, motion_dir: &Path, avatar_id: &str) -> Vec<(String, String)> {
    let clips: Vec<Value> = fs::read_to_string(avatars_dir.join(avatar_id).join("clips.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let effects = effects_of(&motion_dir.join(avatar_id));
    let mut found: Vec<(String, String)> = Vec::new();
    for clip in &clips {
        let Some(key) = clip["emotion"].as_str().filter(|_| clip["lip_sync"] == false) else { continue };
        let Some(name) = effects.get(key).and_then(|e| e["name"].as_str()) else { continue };
        if !found.iter().any(|(k, _)| k == key) {
            found.push((key.to_owned(), name.to_owned()));
        }
    }
    found
}

/// The key of the effect called `name` (its name, its key, or a unique festival/theme stem such as
/// `圣诞特效` matching `圣诞氛围`) among `effects`. Only letters and digits count: an effect of several
/// cards is found however their names are joined (、，, + or nothing).
pub fn find<'a>(effects: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let clean = bare_name(name);
    if clean.is_empty() {
        return None;
    }
    if let Some((key, _)) = effects.iter().find(|(key, label)| *key == clean || bare_name(label) == clean) {
        return Some(key.as_str());
    }
    let wanted = theme_stem(name);
    if wanted.chars().count() >= 2 {
        let mut matches = effects.iter().filter(|(_, label)| theme_stem(label) == wanted);
        if let (Some((key, _)), None) = (matches.next(), matches.next()) {
            return Some(key.as_str());
        }
    }
    None
}

/// Strips bare bracketed effect tags (such as `[圣诞氛围]` or `[圣诞特效]` written without `动效:`)
/// from `text` and returns the cleaned text with the matched effect keys.
pub fn pop_bare_tags(effects: &[(String, String)], text: &str) -> (String, Vec<String>) {
    if effects.is_empty() || (!text.contains('[') && !text.contains('【')) {
        return (text.to_owned(), Vec::new());
    }
    static BRACKET_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = BRACKET_RE.get_or_init(|| {
        regex::Regex::new(r"[\[【]\s*(?:动效\s*[:：]\s*)?([^\[\]【】\n]{1,24}?)\s*[\]】]").unwrap()
    });
    let mut found = Vec::new();
    let cleaned = re.replace_all(text, |caps: &regex::Captures| {
        let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if let Some(key) = find(effects, inner) {
            found.push(key.to_owned());
            String::new()
        } else {
            caps[0].to_owned()
        }
    });
    if found.is_empty() {
        (text.to_owned(), found)
    } else {
        (cleaned.trim().to_owned(), found)
    }
}

/// Infers a matching motion effect from the user's message when the model forgot to write `[动效:…]`
/// (e.g., user says "圣诞快乐" and the avatar has `圣诞氛围`).
pub fn infer_from_user(effects: &[(String, String)], user_message: &str) -> Option<String> {
    let msg = user_message.trim();
    if effects.is_empty() || msg.is_empty() {
        return None;
    }
    if ["不要", "别放", "别用", "不用", "取消", "关掉"].iter().any(|neg| msg.contains(neg)) {
        return None;
    }
    let user_bare = bare_name(msg);
    if user_bare.is_empty() {
        return None;
    }
    let mut by_label: Vec<&(String, String)> = effects.iter().collect();
    by_label.sort_by_key(|(_, label)| std::cmp::Reverse(bare_name(label).chars().count()));
    for (key, label) in &by_label {
        let lb = bare_name(label);
        if !lb.is_empty() && user_bare.contains(&lb) {
            return Some(key.clone());
        }
    }
    let mut by_stem: Vec<(&str, String)> = effects
        .iter()
        .map(|(k, label)| (k.as_str(), theme_stem(label)))
        .filter(|(_, stem)| stem.chars().count() >= 2)
        .collect();
    by_stem.sort_by_key(|(_, stem)| std::cmp::Reverse(stem.chars().count()));
    for (key, stem) in &by_stem {
        if user_bare.contains(stem.as_str()) {
            return Some((*key).to_owned());
        }
    }
    let lower = msg.to_ascii_lowercase();
    if ["christmas", "xmas", "平安夜"].iter().any(|c| lower.contains(c)) {
        if let Some((key, _)) = effects.iter().find(|(_, l)| l.contains("圣诞")) {
            return Some(key.clone());
        }
    }
    if ["新年", "过年", "拜年", "恭喜发财", "除夕", "happy new year"].iter().any(|c| lower.contains(c)) {
        if let Some((key, _)) = effects.iter().find(|(_, l)| l.contains("春节") || l.contains("新年")) {
            return Some(key.clone());
        }
    }
    if ["下雪", "飘雪"].iter().any(|c| msg.contains(c)) {
        if let Some((key, _)) = effects.iter().find(|(_, l)| l.contains("雪")) {
            return Some(key.clone());
        }
    }
    if ["柴犬", "修勾", "小狗"].iter().any(|c| msg.contains(c)) {
        if let Some((key, _)) = effects.iter().find(|(_, l)| l.contains("柴犬") || l.contains("狗")) {
            return Some(key.clone());
        }
    }
    None
}

pub(crate) const EFFECT_PROMPT: &str = "你还有几段画面动效，可以在回复里加一个动效标签让自己的画面动起来，从{标签}中选；\
         当对方的话呼应某个动效的节日、主题或动作时（比如祝福“圣诞快乐”或提到圣诞就加圣诞相关动效，\
         春节新年祝福就加春节相关动效，提到对应宠物或卖萌动作、夸你逗你、送礼物，或想看你的特效/动效时），\
         请主动加上对应的 [动效:名称]，动效在你说完话后播放；普通无关闲聊不加，一次回复最多一个；标签不会被读出来。\
         让自己的画面动起来只能用 [动效:名称]，不要写成 [特效:名称]：[特效:…] 只用来给观众发来的照片加效果。";

/// What the chat model is told of the effects it may ask for now; empty when none.
pub fn host_prompt(effects: &[(String, String)]) -> String {
    host_prompt_with(effects, EFFECT_PROMPT)
}

pub(crate) fn host_prompt_with(effects: &[(String, String)], template: &str) -> String {
    if effects.is_empty() {
        return String::new();
    }
    let tags: String = effects.iter().map(|(_, name)| format!("[动效:{name}]")).collect();
    template.replace("{标签}", &tags)
}

/// The effects session `session` can play: built into its avatar and loaded when it connected.
pub fn session_effects(state: &AppState, session: &crate::session::AvatarSession) -> Vec<(String, String)> {
    built_effects(&state.paths.avatars_dir, &state.paths.motion_dir, &session.opt.avatar_id)
        .into_iter()
        .filter(|(key, _)| session.media.has_silent_clip(key))
        .collect()
}

/// The motion effect a `[特效:desc]` tag names, when it is one of the host's and the viewer sent no
/// picture for a picture effect to change: tuqu's picture effects and the host's motion effects
/// share names (呆萌抬头), and a host asked to show its 特效 may write the wrong tag. None otherwise.
pub fn motion_written_as_picture_effect<'a>(effects: &[(String, String)], desc: &'a str, viewer_picture: bool) -> Option<&'a str> {
    let name = desc.split('|').next().unwrap_or("").trim();
    (!viewer_picture && find(effects, name).is_some()).then_some(name)
}

/// The effects the host may ask for now, for its prompt.
pub fn host_effects(state: &AppState, session: &crate::session::AvatarSession) -> Vec<(String, String)> {
    let now = std::time::Instant::now();
    let book = session.effects.lock().unwrap();
    if book.pending().is_some() {
        return Vec::new();
    }
    session_effects(state, session).into_iter().filter(|(key, _)| book.may_ask(key, now).is_ok()).collect()
}

/// Ok when the host may ask for effect `name` in `session` now, else why not.
pub fn may_ask(state: &AppState, session: &crate::session::AvatarSession, name: &str) -> Result<(), String> {
    let effects = session_effects(state, session);
    let key = find(&effects, name).ok_or_else(|| format!("没有动效「{name}」"))?;
    let book = session.effects.lock().unwrap();
    if book.pending().is_some() {
        return Err("上一个动效还在等着放".into());
    }
    book.may_ask(key, std::time::Instant::now())
}

/// Effect `name` waits to play in `session`; `manual` for the console. Returns its key.
pub fn ask(state: &AppState, session: &crate::session::AvatarSession, name: &str, manual: bool) -> Result<String, String> {
    let effects = session_effects(state, session);
    let key = find(&effects, name)
        .ok_or_else(|| format!("这次连接里没有动效「{name}」：刚生成的话，重新点「连接」"))?
        .to_owned();
    session.effects.lock().unwrap().ask(&key, manual, std::time::Instant::now())?;
    tracing::info!(effect = %key, manual, "motion effect asked for");
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use crate::services::tuqu;
    use serde_json::json;

    #[test]
    fn the_host_may_ask_for_an_effect_repeatedly_once_the_previous_one_started() {
        let start = Instant::now();
        let mut book = EffectBook::default();
        for n in 0..5 {
            assert_eq!(book.ask("fx_abcdef", false, start), Ok(()), "time {n}");
            book.started();
        }
    }

    #[test]
    fn the_console_plays_an_effect_whenever_it_is_asked() {
        let start = Instant::now();
        let mut book = EffectBook::default();
        for _ in 0..5 {
            assert_eq!(book.ask("fx_abcdef", true, start), Ok(()));
            book.started();
        }
    }

    #[test]
    fn one_effect_waits_at_a_time() {
        let mut book = EffectBook::default();
        book.ask("fx_abcdef", true, Instant::now()).unwrap();
        assert_eq!(book.pending(), Some("fx_abcdef"));
        assert!(book.ask("fx_ghijkl", true, Instant::now()).is_err());
    }

    #[test]
    fn festival_effects_match_synonyms_bare_tags_and_user_greetings() {
        let effects = vec![
            ("pkg_e1".to_string(), "圣诞氛围".to_string()),
            ("pkg_e2".to_string(), "春节氛围".to_string()),
            ("pkg_e3".to_string(), "呆萌抬头".to_string()),
        ];
        assert_eq!(find(&effects, "圣诞氛围"), Some("pkg_e1"));
        assert_eq!(find(&effects, "圣诞特效"), Some("pkg_e1"));
        assert_eq!(find(&effects, "圣诞"), Some("pkg_e1"));
        assert_eq!(pop_bare_tags(&effects, "[圣诞氛围]圣诞快乐呀！"), ("圣诞快乐呀！".to_string(), vec!["pkg_e1".to_string()]));
        assert_eq!(infer_from_user(&effects, "圣诞快乐").as_deref(), Some("pkg_e1"));
        assert_eq!(infer_from_user(&effects, "Merry Christmas!").as_deref(), Some("pkg_e1"));
        assert_eq!(infer_from_user(&effects, "新年快乐").as_deref(), Some("pkg_e2"));
        assert_eq!(infer_from_user(&effects, "不要放圣诞特效"), None);
    }

    #[test]
    fn the_host_is_told_the_effects_it_may_ask_for() {
        let effects = vec![("fx_abcdef".to_string(), "呆萌抬头".to_string())];
        let prompt = host_prompt(&effects);
        assert!(prompt.contains("[动效:呆萌抬头]"), "{prompt}");
        // tuqu's picture effects share names with motion effects: the prompt tells them apart
        assert!(prompt.contains("不要写成 [特效:"), "{prompt}");
        assert_eq!(host_prompt(&[]), "");
    }

    #[test]
    fn an_effect_is_found_by_its_name_or_key() {
        let effects = vec![("fx_abcdef".to_string(), "呆萌抬头".to_string())];
        assert_eq!(find(&effects, " 呆萌抬头 "), Some("fx_abcdef"));
        assert_eq!(find(&effects, "fx_abcdef"), Some("fx_abcdef"));
        assert_eq!(find(&effects, "抬头"), None);
    }

    #[test]
    fn a_picture_effect_tag_naming_a_motion_effect_plays_it_when_there_is_no_picture() {
        // 陈知夏 asked to show her 特效 wrote [特效:呆萌抬头]: tuqu has a picture effect of that name too
        let effects = vec![("fx_vbudzm".to_string(), "呆萌抬头".to_string())];
        assert_eq!(motion_written_as_picture_effect(&effects, "呆萌抬头", false), Some("呆萌抬头"));
        assert_eq!(motion_written_as_picture_effect(&effects, "呆萌抬头|默认", false), Some("呆萌抬头"));
        // a picture the viewer sent: the tag is for it
        assert_eq!(motion_written_as_picture_effect(&effects, "呆萌抬头", true), None);
        // a picture effect the host has no motion effect of
        assert_eq!(motion_written_as_picture_effect(&effects, "油画", false), None);
    }

    #[test]
    fn an_effect_of_several_cards_is_found_whatever_joins_their_names() {
        let effects = vec![
            ("fx_mjhkpy".to_string(), "抱柴犬、呆萌抬头".to_string()),
            ("fx_vbudzm".to_string(), "呆萌抬头".to_string()),
        ];
        for written in ["抱柴犬、呆萌抬头", "抱柴犬，呆萌抬头", "抱柴犬,呆萌抬头", "抱柴犬 呆萌抬头", "抱柴犬呆萌抬头", "抱柴犬+呆萌抬头"] {
            assert_eq!(find(&effects, written), Some("fx_mjhkpy"), "{written}");
        }
        // one of its cards is not it: here, another effect
        assert_eq!(find(&effects, "呆萌抬头"), Some("fx_vbudzm"));
        assert_eq!(find(&effects, "抱柴犬"), None);
    }

    #[test]
    fn built_effects_are_the_avatars_silent_clips_its_pack_still_names() {
        let dir = tempfile::tempdir().unwrap();
        let (avatars, motion) = (dir.path().join("avatars"), dir.path().join("motion"));
        fs::create_dir_all(avatars.join("su")).unwrap();
        fs::create_dir_all(motion.join("su")).unwrap();
        fs::write(avatars.join("su/clips.json"), json!([
            {"name": "neutral_1", "emotion": "neutral"},
            {"name": "fx_abcdef_1", "emotion": "fx_abcdef", "lip_sync": false},
            {"name": "fx_gone_1", "emotion": "fx_goneaa", "lip_sync": false},
        ]).to_string()).unwrap();
        fs::write(motion.join("su/pack.json"), json!({"effects": {
            "fx_abcdef": {"name": "呆萌抬头"}, "fx_notyet": {"name": "还没生成"}}}).to_string()).unwrap();
        assert_eq!(built_effects(&avatars, &motion, "su"), vec![("fx_abcdef".to_string(), "呆萌抬头".to_string())]);
    }

    #[test]
    fn a_motion_effect_tag_is_not_spoken_even_split_across_pieces() {
        let mut tags = tuqu::TagFilter::new();
        let spoken = tags.feed("你看[动") + &tags.feed("效:呆萌抬头]我可爱吗") + &tags.flush();
        assert_eq!(spoken, "你看我可爱吗");
        assert_eq!(tags.items, vec![(MOTION_KIND.to_string(), "呆萌抬头".to_string())]);
    }
}
