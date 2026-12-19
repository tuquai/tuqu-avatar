//! A script read word for word (console 照稿朗读), as the sentences to say and what goes with each
//! (Python avatars/base_avatar.py `_put_chunk`, utils/pacing.py, avatars/emotion.py):
//!
//! - mood `[开心]`: the avatar speaks in that mood's clip from this sentence until the next mood tag
//!   (sentences before the first one keep the mood the host is in).
//! - action `[比心]`: the avatar's gesture, started as that sentence is spoken. A tag with no words
//!   after it in its sentence goes with the next sentence.
//! - pause `[停顿0.8]` / `【停顿 1.2 秒】`: silence before the words after it, MIN_PAUSE to MAX_PAUSE s.
//!   One inside a sentence cuts it there.
//!
//! Any other bracketed text of up to 16 characters is not read out (as before).
//!
//! With AI 编排 on, the read role's model inserts these tags into the script without changing its
//! words (Python read_director.py): `direct`.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::json;

use crate::data::phrases::split_sentences;
use crate::services::action_tags::{ActionTags, MoodTags};
use crate::services::llm_route::Job;
use crate::services::llm_run::{Ask, Llm};
use crate::services::media::{same_words, strip_bracket_tags};

/// Longer scripts are read as they are: the wait before the first word would be long.
const MAX_DIRECTED_CHARS: usize = 3000;
/// s: a long script with thinking on takes a while
const DIRECT_TIMEOUT: u64 = 90;

/// The shortest and longest pause a script may ask for (s). The longest stays below the silence
/// after which the host would settle back into its idle motion (Python pacing.MAX_SCRIPT_PAUSE).
pub const MIN_PAUSE: f32 = 0.1;
pub const MAX_PAUSE: f32 = 1.2;

/// A sentence of the script to say.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReadLine {
    pub text: String,
    /// action clip ids, started as the sentence starts
    pub actions: Vec<String>,
    /// seconds of silence before the sentence
    pub pause: Option<f32>,
    /// the mood (id) to speak the sentence in; None: as the host is
    pub mood: Option<String>,
}

fn pause_tag() -> &'static Regex {
    static TAG: OnceLock<Regex> = OnceLock::new();
    TAG.get_or_init(|| Regex::new(r"[\[【]\s*停顿\s*(\d+(?:\.\d+)?)\s*(?:秒|s)?\s*[\]】]").unwrap())
}

/// `text` cut at its pause tags: each piece with the pause asked for before it. Empty pieces are
/// dropped, and with them a pause with nothing after it.
fn split_pauses(text: &str) -> Vec<(String, Option<f32>)> {
    let mut out = Vec::new();
    let (mut pause, mut pos) = (None, 0);
    for caps in pause_tag().captures_iter(text) {
        let tag = caps.get(0).unwrap();
        out.push((text[pos..tag.start()].to_string(), pause));
        pause = caps[1].parse::<f32>().ok().map(|s| s.clamp(MIN_PAUSE, MAX_PAUSE));
        pos = tag.end();
    }
    out.push((text[pos..].to_string(), pause));
    out.into_iter()
        .map(|(piece, pause)| (piece.trim().to_string(), pause))
        .filter(|(piece, _)| !piece.is_empty())
        .collect()
}

/// The sentences of `script`; `moods` and `actions` the avatar's mood and action tags.
pub fn read_lines(script: &str, moods: &MoodTags, actions: &ActionTags) -> Vec<ReadLine> {
    let mut lines = Vec::new();
    let mut mood: Option<String> = None;
    let mut waiting = ReadLine::default(); // what goes with the next sentence that has words
    for (piece, pause) in split_pauses(script) {
        waiting.pause = waiting.pause.or(pause);
        for sentence in split_sentences(&piece) {
            let (rest, tagged) = moods.pop(&sentence);
            if tagged.is_some() {
                mood = tagged;
            }
            let (rest, gestures) = actions.pop(&rest);
            waiting.actions.extend(gestures);
            let text = strip_bracket_tags(&rest).trim().to_string();
            if !text.is_empty() {
                lines.push(ReadLine { text, mood: mood.clone(), ..std::mem::take(&mut waiting) });
            }
        }
    }
    lines
}

/// A sentence of a script as the 口播视频 page edits it: its mood and actions by their labels.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Cue {
    pub text: String,
    /// the mood it is spoken in; None: as the host is
    pub mood: Option<String>,
    pub actions: Vec<String>,
    /// seconds of silence before it
    pub pause: Option<f32>,
}

/// The sentences of `script` as cues (see `read_lines`).
pub fn cues(script: &str, moods: &MoodTags, actions: &ActionTags) -> Vec<Cue> {
    read_lines(script, moods, actions)
        .into_iter()
        .map(|line| Cue {
            mood: line.mood.as_deref().and_then(|id| moods.label_of(id)).map(str::to_owned),
            actions: line.actions.iter().filter_map(|id| actions.label_of(id)).map(str::to_owned).collect(),
            pause: line.pause,
            text: line.text,
        })
        .collect()
}

pub(crate) const DIRECTOR: &str = "你是直播数字人的朗读编排。用户发来的是主播要照着念的稿子。\n\
规则：稿子的每一个字、每一个标点都必须原样保留，顺序不变，不增、不删、不改、不换说法；你只能在稿子里插入标签。\n\
{标签规则}\n\
停顿标签：[停顿0.5] 这样写，秒数 0.3 到 {最长停顿}。用在换气、强调、转折、留悬念的地方，可以放在句中逗号后；\
         不要每句都加，普通句子之间本来就有短停顿。\n\
稿子里原有的标签原样保留。不要解释，不要加引号或标题，只输出插好标签的稿子。";

/// What the read role's model is told: the avatar's moods (`(id, label)`) and actions as the tags it
/// may insert, and that the words stay as they are.
pub fn director_prompt(moods: &MoodTags, actions: &ActionTags) -> String {
    director_with(moods, actions, DIRECTOR)
}

fn director_with(moods: &MoodTags, actions: &ActionTags, template: &str) -> String {
    let mut lines = Vec::new();
    if !moods.is_empty() {
        let tags: String = moods.labels().iter().map(|label| format!("[{label}]")).collect();
        lines.push(format!("情绪标签：{tags}。放在句首，一直生效到下一个情绪标签；第一句前必须有一个；只在情绪真正变化的地方换。"));
    }
    let (effects, labels): (Vec<_>, Vec<_>) = actions.labels().into_iter()
        .partition(|name| name.starts_with("动效:"));
    if !labels.is_empty() {
        // each with what it means, so the model can match it to a sentence
        let tags: Vec<String> = labels.iter().map(|label| match actions.meaning(label) {
            Some(meaning) => format!("[{label}]＝{meaning}"),
            None => format!("[{label}]"),
        }).collect();
        lines.push(format!(
            "动作标签（等号后是动作的意思，只写方括号部分）：{}。放在情绪标签后、句子前，只对这一句生效。\
             按句意配动作：问候、告别、感谢、夸赞、推荐、肯定、好消息、请观众点赞关注这类句子，配上意思对得上的动作；\
             大约每两三句用一个，相邻的两个动作不要相同；意思对不上的句子不加。",
            tags.join("；")
        ));
    }
    if !effects.is_empty() {
        let tags: String = effects.iter().map(|name| format!("[{name}]")).collect();
        lines.push(format!(
            "动效标签：{tags}。动效是几秒钟的特效画面，播放时主播不说话，放完才说这一句。\
             整篇最多用一个：和稿子的内容或气氛对得上时，放在开场、收尾或最热闹的那一句前；对不上就不用。不和动作放在同一句。"
        ));
    }
    let prompt = template.replace("{最长停顿}", &MAX_PAUSE.to_string());
    if lines.is_empty() {
        prompt.replace("{标签规则}\n", "").replace("{标签规则}", "")
    } else {
        prompt.replace("{标签规则}", &lines.join("\n"))
    }
}

/// `directed` without the tags the avatar cannot play (a mood or action it has no clip for, an
/// invented one); a bracket that is in the script itself stays.
pub fn clean_directed(original: &str, directed: &str, moods: &MoodTags, actions: &ActionTags) -> String {
    static BRACKET: OnceLock<Regex> = OnceLock::new();
    let bracket = BRACKET.get_or_init(|| Regex::new(r"[\[【][^\[\]【】\n]{1,16}[\]】]").unwrap());
    let playable = |tag: &str| {
        let name = tag.trim_start_matches(['[', '【']).trim_end_matches([']', '】']).trim();
        pause_tag().is_match(tag) || actions.has(name) || moods.has(name)
    };
    bracket
        .replace_all(directed.trim(), |caps: &regex::Captures| {
            let tag = &caps[0];
            if original.contains(tag) || playable(tag) { tag.to_string() } else { String::new() }
        })
        .into_owned()
}

/// `text` with tags inserted by the read role's model; Err (a message for the console) when the
/// script is too long, the model fails or it changed the words: the script is then read as it is.
pub async fn direct(
    llm: &Llm,
    text: &str,
    moods: &MoodTags,
    actions: &ActionTags,
) -> Result<String, String> {
    if text.chars().count() > MAX_DIRECTED_CHARS {
        return Err(format!("稿子超过 {MAX_DIRECTED_CHARS} 字，按原稿朗读"));
    }
    let messages = [
        json!({ "role": "system", "content": director_with(moods, actions, &llm.instruction("format", "director", DIRECTOR)) }),
        json!({ "role": "user", "content": text }),
    ];
    let ask = Ask {
        job: Job::ReadScript,
        messages: &messages,
        images: &[],
        thinking: None, // the settings page's choice for 照稿朗读编排
        max_tokens: None,
        timeout_secs: DIRECT_TIMEOUT,
    };
    let reply = llm
        .complete(ask)
        .await
        .map_err(|e| format!("AI 编排失败（{e}），按原稿朗读"))?
        .text;
    let directed = clean_directed(text, &reply, moods, actions);
    if directed.is_empty() {
        return Err("AI 编排返回了空内容，按原稿朗读".to_string());
    }
    if !same_words(text, &directed) {
        return Err("AI 编排改动了稿子的文字，按原稿朗读".to_string());
    }
    Ok(directed)
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use super::*;
    use crate::data::moods::{ACTION_KIND, MoodSpec};

    fn tags() -> ActionTags {
        let mut moods = IndexMap::new();
        for (id, label) in [("heart", "比心"), ("wave", "挥手"), ("nod", "点头")] {
            let spec: MoodSpec = serde_json::from_value(serde_json::json!({ "label": label, "kind": ACTION_KIND })).unwrap();
            moods.insert(id.to_string(), spec);
        }
        ActionTags::new(&["heart".to_string(), "wave".to_string()], &moods)
    }

    fn line(text: &str, actions: &[&str], pause: Option<f32>) -> ReadLine {
        ReadLine { text: text.into(), actions: actions.iter().map(|a| a.to_string()).collect(), pause, mood: None }
    }

    fn moods_of(lines: &[ReadLine]) -> Vec<Option<&str>> {
        lines.iter().map(|l| l.mood.as_deref()).collect()
    }

    /// Cues written back as a script the way the 口播视频 page does (web/video.html `scriptOf`):
    /// each sentence with its pause, mood and actions as tags.
    fn script_of(cues: &[Cue]) -> String {
        cues.iter()
            .map(|cue| {
                let pause = cue.pause.map(|p| format!("[停顿{p}]")).unwrap_or_default();
                let mood = cue.mood.as_ref().map(|m| format!("[{m}]")).unwrap_or_default();
                let actions: String = cue.actions.iter().map(|a| format!("[{a}]")).collect();
                format!("{pause}{mood}{actions}{}", cue.text)
            })
            .collect()
    }

    #[test]
    fn cues_name_moods_actions_and_effects_by_their_labels() {
        let tags = tags().with_effects(vec![("fx1".into(), "下雪".into())]);
        let cues = cues("大家好，欢迎来到直播间！[开心][比心]谢谢大家的支持。[停顿0.8][动效:下雪]冬天马上就要来了。", &moods(), &tags);
        assert_eq!(cues.iter().map(|c| c.mood.as_deref()).collect::<Vec<_>>(), vec![None, Some("开心"), Some("开心")]);
        assert_eq!(cues[1].actions, vec!["比心"]);
        assert_eq!(cues[2].actions, vec!["动效:下雪"]);
        assert_eq!(cues[2].pause, Some(0.8));
    }

    #[test]
    fn cues_written_back_read_as_the_script_they_came_from() {
        let tags = tags().with_effects(vec![("fx1".into(), "下雪".into())]);
        let script = "大家好，欢迎来到直播间！[开心][比心]今天有个好消息。[停顿0.6]新品上线了！[委屈][挥手]可是卖完了。[动效:下雪]下次见。";
        let again = script_of(&cues(script, &moods(), &tags));
        assert_eq!(read_lines(&again, &moods(), &tags), read_lines(script, &moods(), &tags));
    }

    #[test]
    fn effects_are_directed_and_not_read_aloud() {
        let tags = tags().with_effects(vec![("fx1".into(), "下雪".into())]);
        let script = "[动效:下雪]冬天来了。";
        assert!(director_prompt(&moods(), &tags).contains("[动效:下雪]"));
        assert_eq!(clean_directed("冬天来了。", script, &moods(), &tags), script);
        assert_eq!(read_lines(script, &moods(), &tags), vec![line("冬天来了。", &["fx1"], None)]);
    }

    #[test]
    fn a_mood_tag_holds_until_the_next_one() {
        let lines = read_lines("大家好，欢迎来到直播间！[开心]今天有个好消息。新品上线了！[委屈]可是第一批已经卖完了。", &moods(), &tags());
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["大家好，欢迎来到直播间！", "今天有个好消息。", "新品上线了！", "可是第一批已经卖完了。"]);
        assert_eq!(moods_of(&lines), vec![None, Some("happy"), Some("happy"), Some("sad")]);
    }

    #[test]
    fn a_mood_tag_by_id_counts_and_one_the_avatar_lacks_is_ignored() {
        let lines = read_lines("[happy]今天天气真好呀。[生气]我们出去走走吧。", &moods(), &tags());
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), vec!["今天天气真好呀。", "我们出去走走吧。"]);
        assert_eq!(moods_of(&lines), vec![Some("happy"), Some("happy")]);
    }

    #[test]
    fn a_mood_and_an_action_on_one_sentence_both_go_with_it() {
        let lines = read_lines("[开心][比心]谢谢大家的支持！", &moods(), &tags());
        assert_eq!(lines, vec![ReadLine { mood: Some("happy".into()), ..line("谢谢大家的支持！", &["heart"], None) }]);
    }

    #[test]
    fn an_action_tag_goes_with_its_sentence_and_is_not_read() {
        assert_eq!(
            read_lines("大家晚上好，欢迎来到直播间！[比心]谢谢大家的支持！", &moods(), &tags()),
            vec![line("大家晚上好，欢迎来到直播间！", &[], None), line("谢谢大家的支持！", &["heart"], None)]
        );
    }

    #[test]
    fn a_pause_comes_before_the_words_after_it_and_cuts_the_sentence() {
        assert_eq!(
            read_lines("今天有一个好消息，[停顿0.6]我们的新品终于上线了。", &moods(), &tags()),
            vec![line("今天有一个好消息，", &[], None), line("我们的新品终于上线了。", &[], Some(0.6))]
        );
    }

    #[test]
    fn pauses_are_kept_between_the_shortest_and_longest() {
        let lines = read_lines("第一句话说完了。【停顿 5 秒】第二句话说完了。[停顿0]第三句话说完了。", &moods(), &tags());
        assert_eq!(lines.iter().map(|l| l.pause).collect::<Vec<_>>(), vec![None, Some(MAX_PAUSE), Some(MIN_PAUSE)]);
    }

    #[test]
    fn tags_on_a_line_of_their_own_go_with_the_next_sentence() {
        assert_eq!(
            read_lines("[开心][挥手]\n[停顿0.5]\n大家晚上好，欢迎来到直播间！", &moods(), &tags()),
            vec![ReadLine { mood: Some("happy".into()), ..line("大家晚上好，欢迎来到直播间！", &["wave"], Some(0.5)) }]
        );
    }

    #[test]
    fn an_action_the_avatar_lacks_is_neither_played_nor_read() {
        assert_eq!(read_lines("[点头]说得太对了，我同意。", &moods(), &tags()), vec![line("说得太对了，我同意。", &[], None)]);
    }

    #[test]
    fn a_pause_at_the_end_is_dropped() {
        assert_eq!(read_lines("就到这里吧，再见。[停顿1]", &moods(), &tags()), vec![line("就到这里吧，再见。", &[], None)]);
    }

    fn moods() -> MoodTags {
        MoodTags::new(vec![("neutral".into(), "平静".into()), ("happy".into(), "开心".into()), ("sad".into(), "委屈".into())])
    }

    #[test]
    fn a_custom_director_can_include_or_omit_the_dynamic_rules() {
        assert_eq!(director_with(&moods(), &tags(), "只停顿{最长停顿}秒"), "只停顿1.2秒");
        assert!(director_with(&moods(), &tags(), "{标签规则}").contains("[开心]"));
    }

    #[test]
    fn the_director_is_told_the_avatars_moods_and_actions_only() {
        let prompt = director_prompt(&moods(), &tags());
        assert!(prompt.contains("[平静][开心]"), "{prompt}");
        assert!(prompt.contains("[比心]") && prompt.contains("[挥手]") && !prompt.contains("[点头]"), "{prompt}");
        assert!(prompt.contains("[停顿0.5]"), "{prompt}");
    }

    #[test]
    fn the_director_is_told_what_each_action_means() {
        let mut catalog = IndexMap::new();
        let spec = |label: &str, describe: &str| -> MoodSpec {
            serde_json::from_value(json!({ "label": label, "kind": ACTION_KIND, "describe": describe })).unwrap()
        };
        catalog.insert("heart".to_string(), spec("比心", "比心：对观众比心、表达喜爱"));
        catalog.insert("nod".to_string(), spec("点头", "点头"));
        let tags = ActionTags::new(&["heart".to_string(), "nod".to_string()], &catalog);
        let prompt = director_prompt(&moods(), &tags);
        assert!(prompt.contains("[比心]＝对观众比心、表达喜爱"), "{prompt}");
        assert!(prompt.contains("[点头]。") || prompt.contains("[点头]；"), "a describe that only repeats the label adds nothing: {prompt}");
    }

    #[test]
    fn an_avatar_without_moods_or_actions_is_directed_with_pauses_only() {
        let none = ActionTags::new(&[], &IndexMap::new());
        let prompt = director_prompt(&MoodTags::default(), &none);
        assert!(!prompt.contains("情绪标签") && !prompt.contains("动作标签") && prompt.contains("停顿标签"), "{prompt}");
    }

    #[test]
    fn tags_the_avatar_cannot_play_are_taken_out_of_the_directed_script() {
        let original = "大家好。注意【重要】的事。";
        let directed = "[开心][飞吻]大家好。[停顿0.5][伤心]注意【重要】的事。[挥手]";
        assert_eq!(clean_directed(original, directed, &moods(), &tags()), "[开心]大家好。[停顿0.5]注意【重要】的事。[挥手]");
    }
}
