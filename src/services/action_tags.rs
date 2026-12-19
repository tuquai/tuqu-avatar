//! Action and mood tags in a reply or a script.
//!
//! Action tags, such as `[比心]谢谢大家`: when the avatar has action clips the chat model is told it
//! may put one before a sentence; the tag is taken out before the sentence is spoken and the gesture
//! starts as that sentence plays. Mood tags (`MoodTags`), such as `[开心]`, choose the clip the
//! sentences are spoken in. Only the avatar's own actions and moods count as tags: any other
//! bracketed text is left alone. (Python avatars/emotion.py.)

use indexmap::IndexMap;
use regex::Regex;

use crate::data::moods::{ACTION_KIND, MoodSpec};

#[derive(Debug, Default)]
pub struct ActionTags {
    /// `(action id, label)` for each action the avatar has, in its order
    actions: Vec<(String, String)>,
    /// what each action label means, from the catalog's `describe` (比心 → 对观众比心、表达喜爱)
    meanings: IndexMap<String, String>,
    tag: Option<Regex>,
}

pub(crate) const ACTION_PROMPT: &str = "某句话适合配肢体动作时（如问候挥手、比心示好、鼓掌点赞、点头摇头、卖萌展示，或对方提到某个动作），\
             可以在句首再加一个动作标签，从{标签}中选；一次回复最多用一个；标签不会被读出来。";

impl ActionTags {
    /// `actions`: the avatar's action clip ids; `moods`: the catalog that names them.
    pub fn new(actions: &[String], moods: &IndexMap<String, MoodSpec>) -> Self {
        let actions: Vec<(String, String)> = actions
            .iter()
            .filter_map(|id| {
                let spec = moods.get(id).filter(|spec| spec.kind == ACTION_KIND)?;
                Some((id.clone(), spec.label.clone()))
            })
            .collect();
        let meanings = actions
            .iter()
            .filter_map(|(id, label)| {
                // a describe reads "比心：对观众比心、表达喜爱"; one that only repeats the label says nothing
                let describe = moods.get(id)?.describe.trim();
                let meaning = describe.strip_prefix(label.as_str()).map_or(describe, |rest| rest.trim_start_matches(['：', ':']).trim());
                (!meaning.is_empty() && meaning != label).then(|| (label.clone(), meaning.to_string()))
            })
            .collect();
        Self { meanings, ..Self::from_labels(actions) }
    }

    pub fn with_effects(mut self, effects: Vec<(String, String)>) -> Self {
        self.actions.extend(effects.into_iter().map(|(id, label)| (id, format!("动效:{label}"))));
        Self { meanings: std::mem::take(&mut self.meanings), ..Self::from_labels(self.actions) }
    }

    /// What action `label` means, when the catalog says.
    pub fn meaning(&self, label: &str) -> Option<&str> {
        self.meanings.get(label).map(String::as_str)
    }

    fn from_labels(actions: Vec<(String, String)>) -> Self {
        let mut names: Vec<&str> = actions
            .iter()
            .flat_map(|(id, label)| [id.as_str(), label.as_str()])
            .filter(|name| !name.is_empty())
            .collect();
        // longest first, so a label that starts another one is not matched too early
        names.sort_by_key(|name| std::cmp::Reverse(name.chars().count()));
        names.dedup();
        let tag = (!names.is_empty()).then(|| {
            let alternatives: Vec<String> = names.iter().map(|name| regex::escape(name)).collect();
            Regex::new(&format!(r"[\[【]\s*(?:动作\s*[:：]\s*)?({})\s*[\]】]", alternatives.join("|")))
                .expect("escaped action names form a valid regex")
        });
        Self { actions, meanings: IndexMap::new(), tag }
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    /// What the chat model is told; empty when the avatar has no actions.
    pub fn prompt(&self) -> String {
        self.prompt_with(ACTION_PROMPT)
    }

    pub(crate) fn prompt_with(&self, template: &str) -> String {
        if self.actions.is_empty() {
            return String::new();
        }
        let tags: String = self.actions.iter().map(|(_, label)| format!("[{label}]")).collect();
        template.replace("{标签}", &tags)
    }

    /// Fallback gesture when the user explicitly cues an action this avatar has and the model
    /// omitted an action tag.
    pub fn infer_from_user(&self, user_message: &str) -> Option<String> {
        if self.actions.is_empty() {
            return None;
        }
        let msg = user_message.trim();
        if msg.is_empty() || ["不要", "别", "不用", "禁止"].iter().any(|neg| msg.contains(neg)) {
            return None;
        }
        let mut by_len: Vec<&(String, String)> = self.actions.iter().collect();
        by_len.sort_by_key(|(_, label)| std::cmp::Reverse(label.chars().count()));
        for (id, label) in &by_len {
            if !label.starts_with("动效:") && msg.contains(label.as_str()) {
                return Some(id.clone());
            }
        }
        let aliases: &[(&str, &[&str])] = &[
            ("挥手", &["挥个手", "挥挥手", "招招手", "打个招呼"]),
            ("比心", &["比个心", "爱你的心"]),
            ("鼓掌", &["鼓个掌", "拍拍手", "啪啪啪"]),
            ("点赞", &["点个赞", "竖大拇指"]),
            ("转圈", &["转个圈", "转一圈"]),
            ("歪头", &["歪个头"]),
            ("眨眼", &["眨个眼", "眨眨眼", "wink"]),
            ("比耶", &["比个耶", "剪刀手"]),
            ("点头", &["点点头", "点个头"]),
            ("摇头", &["摇摇头", "摇个头"]),
            ("合十", &["双手合十", "拜托拜托"]),
            ("摊手", &["摊个手", "耸耸肩"]),
            ("叉腰", &["叉个腰"]),
            ("加油", &["打打气", "加个油"]),
            ("伸懒腰", &["伸个懒腰"]),
        ];
        let lower = msg.to_ascii_lowercase();
        for (target_label, cues) in aliases {
            if let Some((id, _)) = self.actions.iter().find(|(_, l)| l == target_label) {
                if cues.iter().any(|cue| lower.contains(cue)) {
                    return Some(id.clone());
                }
            }
        }
        None
    }

    /// `text` without its action tags, and the action ids they name, in order.
    pub fn pop(&self, text: &str) -> (String, Vec<String>) {
        let Some(tag) = &self.tag else {
            return (text.to_owned(), Vec::new());
        };
        let found: Vec<String> = tag
            .captures_iter(text)
            .filter_map(|caps| self.id_of(caps.get(1)?.as_str()))
            .collect();
        if found.is_empty() {
            return (text.to_owned(), found);
        }
        (tag.replace_all(text, "").trim().to_owned(), found)
    }

    /// The labels of the avatar's actions, in its order.
    pub fn labels(&self) -> Vec<&str> {
        self.actions.iter().map(|(_, label)| label.as_str()).collect()
    }

    /// Whether `name` (an id or a label) is one of the avatar's actions.
    pub fn has(&self, name: &str) -> bool {
        self.id_of(name).is_some()
    }

    /// The label of action `id` (an effect's is `动效:name`).
    pub fn label_of(&self, id: &str) -> Option<&str> {
        self.actions.iter().find(|(own, _)| own == id).map(|(_, label)| label.as_str())
    }

    fn id_of(&self, name: &str) -> Option<String> {
        self.actions
            .iter()
            .find(|(id, label)| id == name || label == name)
            .map(|(id, _)| id.clone())
    }
}

/// Mood tags in a reply or a script, such as `[开心]大家好`: the sentence is spoken in that mood's
/// clip, and so are the ones after it until the next mood tag. Only the moods the avatar speaks in
/// count (Python avatars/emotion.py `reply_tag_prompt` / `split_tagged`).
#[derive(Debug, Default, Clone)]
pub struct MoodTags {
    /// `(mood id, label)` of each mood the avatar speaks in
    moods: Vec<(String, String)>,
    tag: Option<Regex>,
}

pub(crate) const MOOD_PROMPT: &str = "每句话前加一个情绪标签，从{标签}中选最贴切的{用法}；标签不会被读出来。";

impl MoodTags {
    pub fn new(moods: Vec<(String, String)>) -> Self {
        let mut names: Vec<&str> = moods
            .iter()
            .flat_map(|(id, label)| [id.as_str(), label.as_str()])
            .filter(|name| !name.is_empty())
            .collect();
        // longest first, so [非常开心] is not read as [开心]
        names.sort_by_key(|name| std::cmp::Reverse(name.chars().count()));
        names.dedup();
        let tag = (!names.is_empty()).then(|| {
            let alternatives: Vec<String> = names.iter().map(|name| regex::escape(name)).collect();
            Regex::new(&format!(r"[\[【]\s*(?:(?:情绪|表情)\s*[:：]\s*)?({})\s*[\]】]", alternatives.join("|")))
                .expect("escaped mood names form a valid regex")
        });
        Self { moods, tag }
    }

    pub fn is_empty(&self) -> bool {
        self.moods.is_empty()
    }

    /// The labels of the avatar's moods, in its order.
    pub fn labels(&self) -> Vec<&str> {
        self.moods.iter().map(|(_, label)| label.as_str()).collect()
    }

    /// Whether `name` (an id or a label) is one of the avatar's moods.
    pub fn has(&self, name: &str) -> bool {
        self.id_of(name).is_some()
    }

    /// What the chat model is told; empty when the avatar has no moods.
    pub fn prompt(&self) -> String {
        self.prompt_with(MOOD_PROMPT)
    }

    pub(crate) fn prompt_with(&self, template: &str) -> String {
        if self.moods.is_empty() {
            return String::new();
        }
        let tags: String = self.labels().iter().map(|label| format!("[{label}]")).collect();
        let mut hints = Vec::new();
        for (_, label) in &self.moods {
            let hint = match label.as_str() {
                "害羞" | "羞涩" => Some(format!("被夸可爱、漂亮、好看或表达喜欢时用[{label}]")),
                "撒娇" => Some("亲昵卖萌或讨好时用[撒娇]".to_string()),
                "打招呼" => Some("问好、欢迎或道别时用[打招呼]".to_string()),
                "感谢" => Some("道谢或收到礼物支持时用[感谢]".to_string()),
                "惊讶" => Some("意外惊喜时用[惊讶]".to_string()),
                "假装生气" => Some("被调侃嗔怪时用[假装生气]".to_string()),
                "委屈" => Some("失落难过或装可怜时用[委屈]".to_string()),
                "思考" => Some("琢磨问题时用[思考]".to_string()),
                "安慰" => Some("安抚对方时用[安慰]".to_string()),
                "非常开心" => Some("节日祝福、庆祝或特别兴奋时用[非常开心]".to_string()),
                _ => None,
            };
            if let Some(h) = hint {
                hints.push(h);
            }
        }
        let usage = if hints.is_empty() {
            String::new()
        } else {
            format!("（根据对方的话积极切换情绪，不要总用平静：{}）", hints.join("，"))
        };
        template.replace("{用法}", &usage).replace("{标签}", &tags)
    }

    /// Fallback mood when the user's words clearly call for an emotion the avatar has (such as
    /// complimenting cuteness → 害羞), and the model either omitted a mood tag or picked a generic one.
    pub fn infer_from_user(&self, user_message: &str, current: Option<&str>) -> Option<String> {
        if self.moods.is_empty() {
            return None;
        }
        let msg = user_message.trim();
        if msg.is_empty() {
            return None;
        }
        let current_label = current.and_then(|id| self.label_of(id));
        let shy_negated = ["不可爱", "不好看", "不漂亮", "不喜欢", "别害羞", "不要害羞"]
            .iter()
            .any(|neg| msg.contains(neg));
        if !shy_negated {
            let shy_cues = [
                "可爱", "漂亮", "真好看", "好美", "真美", "超美", "女神", "男神",
                "喜欢你", "好喜欢", "爱你", "心动", "迷人", "害羞", "脸红",
            ];
            if shy_cues.iter().any(|cue| msg.contains(cue))
                && matches!(current_label, None | Some("平静" | "自然" | "开心"))
            {
                for target in ["害羞", "羞涩"] {
                    if let Some(id) = self.id_of(target) {
                        return Some(id);
                    }
                }
            }
        }
        if !matches!(current_label, None | Some("平静" | "自然")) {
            return None;
        }
        let lower = msg.to_ascii_lowercase();
        let celebrate_cues = [
            "圣诞快乐", "新年快乐", "春节快乐", "生日快乐", "节日快乐", "恭喜", "太棒了", "真棒",
            "merry christmas", "happy new year",
        ];
        if !msg.contains("不开心") && celebrate_cues.iter().any(|cue| lower.contains(cue)) {
            for target in ["非常开心", "兴奋", "开心"] {
                if let Some(id) = self.id_of(target) {
                    return Some(id);
                }
            }
        }
        let greet_cues = [
            "你好", "您好", "早上好", "下午好", "晚上好", "早安", "晚安", "哈喽", "嗨",
            "再见", "拜拜", "hello",
        ];
        if greet_cues.iter().any(|cue| lower.contains(cue)) {
            if let Some(id) = self.id_of("打招呼") {
                return Some(id);
            }
        }
        let thanks_cues = ["谢谢", "多谢", "感谢", "辛苦了", "辛苦啦"];
        if thanks_cues.iter().any(|cue| msg.contains(cue)) {
            if let Some(id) = self.id_of("感谢") {
                return Some(id);
            }
        }
        None
    }

    /// `text` without its mood tags, and the mood (id) of the last one.
    pub fn pop(&self, text: &str) -> (String, Option<String>) {
        let Some(tag) = &self.tag else {
            return (text.to_owned(), None);
        };
        let last = tag.captures_iter(text).filter_map(|caps| self.id_of(caps.get(1)?.as_str())).last();
        if last.is_none() {
            return (text.to_owned(), None);
        }
        (tag.replace_all(text, "").trim().to_owned(), last)
    }

    /// The label of mood `id`.
    pub fn label_of(&self, id: &str) -> Option<&str> {
        self.moods.iter().find(|(own, _)| own == id).map(|(_, label)| label.as_str())
    }

    fn id_of(&self, name: &str) -> Option<String> {
        self.moods.iter().find(|(id, label)| id == name || label == name).map(|(id, _)| id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(label: &str, kind: &str) -> MoodSpec {
        serde_json::from_value(serde_json::json!({ "label": label, "kind": kind }))
            .expect("a mood spec from label and kind")
    }

    fn tags() -> ActionTags {
        let mut moods = IndexMap::new();
        moods.insert("heart".to_string(), spec("比心", ACTION_KIND));
        moods.insert("wave".to_string(), spec("挥手", ACTION_KIND));
        moods.insert("happy".to_string(), spec("开心", "mood"));
        ActionTags::new(&["heart".to_string(), "happy".to_string()], &moods)
    }

    #[test]
    fn a_label_tag_is_taken_out_and_names_its_action() {
        assert_eq!(tags().pop("[比心]谢谢大家！"), ("谢谢大家！".to_string(), vec!["heart".to_string()]));
    }

    #[test]
    fn full_width_brackets_and_the_id_also_count() {
        assert_eq!(tags().pop("【 heart 】好呀"), ("好呀".to_string(), vec!["heart".to_string()]));
    }

    #[test]
    fn an_action_the_avatar_lacks_is_left_in_the_text() {
        assert_eq!(tags().pop("[挥手]再见"), ("[挥手]再见".to_string(), Vec::new()));
    }

    #[test]
    fn a_mood_is_not_an_action() {
        assert_eq!(tags().pop("[开心]你好"), ("[开心]你好".to_string(), Vec::new()));
    }

    #[test]
    fn custom_instructions_keep_the_available_tags() {
        assert_eq!(tags().prompt_with("动作 {标签}"), "动作 [比心]");
        assert_eq!(mood_tags().prompt_with("{标签}"), "[开心][非常开心][委屈]");
        assert_eq!(MoodTags::default().prompt_with("unused"), "");
    }

    #[test]
    fn the_prompt_lists_only_the_avatars_actions() {
        let prompt = tags().prompt();
        assert!(prompt.contains("[比心]") && !prompt.contains("[挥手]") && !prompt.contains("[开心]"));
    }

    #[test]
    fn no_actions_means_no_prompt_and_nothing_popped() {
        let none = ActionTags::new(&[], &IndexMap::new());
        assert_eq!((none.prompt(), none.pop("[比心]你好")), (String::new(), ("[比心]你好".to_string(), Vec::new())));
    }

    fn mood_tags() -> MoodTags {
        MoodTags::new(vec![("happy".into(), "开心".into()), ("very_happy".into(), "非常开心".into()), ("sad".into(), "委屈".into())])
    }

    #[test]
    fn a_mood_tag_is_taken_out_and_names_its_mood() {
        assert_eq!(mood_tags().pop("[开心]今天真好！"), ("今天真好！".to_string(), Some("happy".to_string())));
        assert_eq!(mood_tags().pop("【 very_happy 】太棒了"), ("太棒了".to_string(), Some("very_happy".to_string())));
    }

    #[test]
    fn a_longer_mood_label_is_not_read_as_a_shorter_one() {
        assert_eq!(mood_tags().pop("[非常开心]中奖了！").1.as_deref(), Some("very_happy"));
    }

    #[test]
    fn a_mood_the_avatar_lacks_and_an_action_are_left_in_the_text() {
        assert_eq!(mood_tags().pop("[生气][比心]哼"), ("[生气][比心]哼".to_string(), None));
    }

    #[test]
    fn the_mood_prompt_lists_the_avatars_moods_and_none_without_moods() {
        let prompt = mood_tags().prompt();
        assert!(prompt.starts_with("每句话前加一个情绪标签，从[开心][非常开心][委屈]中选最贴切的"), "{prompt}");
        assert!(prompt.ends_with("；标签不会被读出来。"), "{prompt}");
        assert_eq!(MoodTags::default().prompt(), "");
        assert_eq!(MoodTags::default().pop("[开心]你好"), ("[开心]你好".to_string(), None));
    }

    #[test]
    fn prefixed_tags_and_compliment_fallback_trigger_expected_mood_and_action() {
        let moods = MoodTags::new(vec![
            ("neutral".into(), "平静".into()),
            ("happy".into(), "开心".into()),
            ("shy".into(), "害羞".into()),
        ]);
        assert_eq!(moods.pop("[情绪:害羞]哪有啦"), ("哪有啦".to_string(), Some("shy".to_string())));
        assert_eq!(moods.infer_from_user("你真可爱", None).as_deref(), Some("shy"));
        assert_eq!(moods.infer_from_user("你真可爱", Some("neutral")).as_deref(), Some("shy"));
        assert_eq!(moods.infer_from_user("你真可爱", Some("happy")).as_deref(), Some("shy"));
        assert_eq!(moods.infer_from_user("不可爱", None), None);
        assert_eq!(tags().pop("[动作:比心]谢谢"), ("谢谢".to_string(), vec!["heart".to_string()]));
        assert_eq!(tags().infer_from_user("给我比个心").as_deref(), Some("heart"));
    }
}
