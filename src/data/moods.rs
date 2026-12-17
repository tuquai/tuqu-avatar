use indexmap::IndexMap;
use rand::Rng;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const NEUTRAL: &str = "neutral";
pub const ACTION_KIND: &str = "action";
pub const CUSTOM_COLOR: &str = "#9aa7ff";
pub const MAX_LABEL: usize = 6;
pub const MAX_PROMPT: usize = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoodSpec {
    pub label: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<i64>,
    #[serde(default = "default_color")]
    pub color: String,
    #[serde(default)]
    pub describe: String,
    /// How a sentence in this mood is spoken, given to VoxCPM as its style_prompt
    /// (e.g. "开心地，语调上扬"). Empty: in the voice as it was saved.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub voice: String,
    #[serde(default)]
    pub fallback: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<String>,
    #[serde(default)]
    pub legacy: bool,
    #[serde(default)]
    pub custom: bool,
    /// The hosts an action or expression added in the studio belongs to (custom ones only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<String>,
}

fn default_color() -> String {
    CUSTOM_COLOR.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    mtime_nsec: i64,
    size: u64,
}

pub struct MoodCatalog {
    builtin_path: PathBuf,
    custom_path: PathBuf,
    inner: Mutex<CatalogState>,
}

struct CatalogState {
    moods: IndexMap<String, MoodSpec>,
    stamp: Option<FileStamp>,
}

impl MoodCatalog {
    pub fn new(builtin_path: PathBuf, custom_path: PathBuf) -> Result<Self, String> {
        let cat = Self {
            builtin_path,
            custom_path,
            inner: Mutex::new(CatalogState {
                moods: IndexMap::new(),
                stamp: None,
            }),
        };
        cat.refresh(true)?;
        Ok(cat)
    }

    fn current_stamp(&self) -> Option<FileStamp> {
        let meta = fs::metadata(&self.custom_path).ok()?;
        Some(FileStamp {
            mtime_nsec: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
            size: meta.len(),
        })
    }

    pub fn refresh(&self, force: bool) -> Result<bool, String> {
        let mut guard = self.inner.lock().unwrap();
        let stamp = self.current_stamp();
        if !force && stamp == guard.stamp && !guard.moods.is_empty() {
            return Ok(false);
        }
        let loaded = load_catalog(&self.builtin_path, &self.custom_path)?;
        guard.moods = loaded;
        guard.stamp = stamp;
        Ok(true)
    }

    pub fn snapshot(&self) -> IndexMap<String, MoodSpec> {
        let _ = self.refresh(false);
        self.inner.lock().unwrap().moods.clone()
    }

    // Each imported clip has an avatar-scoped key. Read the generated index on demand
    // so new packages never need a server restart or a global catalog rewrite.
    fn package_moods(&self, id: &str, builtin: &IndexMap<String, MoodSpec>) -> IndexMap<String, MoodSpec> {
        let mut result = IndexMap::new();
        if !crate::data::avatars::valid_id(id) {
            return result;
        }
        let Some(root) = self.builtin_path.parent().and_then(Path::parent) else { return result };
        let dir = root.join("data/avatars").join(id);
        if !dir.join("package.json").is_file() {
            return result;
        }
        let clips: Vec<Value> = fs::read(dir.join("clips.json")).ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        for clip in clips {
            let Some(key) = clip["emotion"].as_str().filter(|k| k.starts_with("pkg_")) else { continue };
            let Some(label) = clip["label"].as_str() else { continue };
            if clip["lip_sync"] != true { continue; }
            let speaking = clip["speech"] == true;
            let kind = if speaking { "speech" } else { ACTION_KIND };
            let known = builtin.values().find(|m| !m.custom && m.label == label);
            let color = known.map_or_else(default_color, |m| m.color.clone());
            let describe = known
                .filter(|m| !m.describe.is_empty())
                .map_or_else(|| label.to_owned(), |m| m.describe.clone());
            let voice = if speaking {
                known
                    .filter(|m| !m.voice.is_empty())
                    .map_or_else(|| format!("{label}地"), |m| m.voice.clone())
            } else {
                String::new()
            };
            let spec = MoodSpec {
                label: label.to_owned(), kind: kind.into(), weight: None, color,
                describe, voice,
                fallback: vec![], prompts: vec![], legacy: false, custom: true, owners: vec![id.to_owned()],
            };
            result.insert(key.to_owned(), spec);
        }
        result
    }

    fn all_labels(&self) -> IndexMap<String, MoodSpec> {
        let builtin = self.snapshot();
        let mut moods = builtin.clone();
        if let Some(root) = self.builtin_path.parent().and_then(Path::parent) {
            for id in crate::data::avatars::ready_avatars(&root.join("data/avatars")) {
                moods.extend(self.package_moods(&id, &builtin));
            }
        }
        moods
    }

    pub fn mood_labels(&self) -> IndexMap<String, String> {
        self.all_labels()
            .into_iter()
            .map(|(k, v)| (k, v.label))
            .collect()
    }

    pub fn action_listing(&self) -> Value {
        let moods = self.all_labels();
        let mut labels = IndexMap::new();
        let mut custom = IndexMap::new();
        for (k, v) in &moods {
            if v.kind == ACTION_KIND {
                labels.insert(k.clone(), v.label.clone());
                if v.custom {
                    custom.insert(k.clone(), v.label.clone());
                }
            }
        }
        json!({
            "labels": labels,
            "custom": custom,
        })
    }

    /// The catalog `avatar_id` sees: the built-in moods and actions, and the ones added to it.
    /// The style_prompt for a sentence `avatar_id` speaks in `mood`; None when the mood has none.
    pub fn voice(&self, avatar_id: &str, mood: &str) -> Option<String> {
        self.for_avatar(avatar_id)
            .get(mood)
            .map(|spec| spec.voice.trim().to_string())
            .filter(|voice| !voice.is_empty())
    }

    pub fn for_avatar(&self, avatar_id: &str) -> IndexMap<String, MoodSpec> {
        let builtin = self.snapshot();
        let pkg = self.package_moods(avatar_id, &builtin);
        builtin
            .into_iter()
            .filter(|(_, spec)| !spec.custom || spec.owners.iter().any(|o| o == avatar_id))
            .chain(pkg)
            .collect()
    }

    /// Adds an action or an expression (`kind`: action or speech) to `owner`, made from `prompt`.
    /// One another host already has under that name is shared instead of added twice.
    pub fn add_custom(
        &self,
        owner: &str,
        label: &str,
        kind: &str,
        prompt: &str,
    ) -> Result<String, String> {
        static BAD_LABEL: OnceLock<Regex> = OnceLock::new();
        let bad = BAD_LABEL.get_or_init(|| Regex::new(r"[\[\]【】\s]").unwrap());
        let (label, prompt) = (label.trim(), prompt.trim());
        if label.is_empty() || label.chars().count() > MAX_LABEL || bad.is_match(label) {
            return Err(format!("名字要 1 到 {MAX_LABEL} 个字，不能有空格和括号"));
        }
        if prompt.is_empty() || prompt.chars().count() > MAX_PROMPT {
            return Err(format!("动作描述要有内容，且不超过 {MAX_PROMPT} 字"));
        }
        if kind != ACTION_KIND && kind != "speech" {
            return Err("只能添加动作或说话时的表情".into());
        }

        let mut guard = self.inner.lock().unwrap();
        guard.moods = load_catalog(&self.builtin_path, &self.custom_path)?;
        let mut custom = read_custom_raw(&self.custom_path)?;
        let same = guard
            .moods
            .iter()
            .find(|(_, m)| m.label == label)
            .map(|(id, m)| (id.clone(), m.clone()));
        let id = match same {
            Some((_, spec)) if !spec.custom => {
                return Err(format!("已经有「{label}」了，在动作库里直接添加"));
            }
            Some((_, spec)) if spec.kind != kind => {
                return Err(format!(
                    "「{label}」已经是别的主播的{}，换个名字",
                    kind_name(&spec.kind)
                ));
            }
            Some((id, spec)) => {
                if !spec.owners.iter().any(|o| o == owner) {
                    let entry = custom
                        .get_mut(&id)
                        .ok_or("自定义动作的文件被改过，请刷新")?;
                    let mut owners = spec.owners.clone();
                    owners.push(owner.to_owned());
                    entry["owners"] = json!(owners);
                }
                id
            }
            None => {
                let mut rng = rand::rng();
                let id = loop {
                    let suffix: String = (0..6)
                        .map(|_| (b'a' + rng.random_range(0..26)) as char)
                        .collect();
                    let candidate = format!("custom_{suffix}");
                    if !guard.moods.contains_key(&candidate) {
                        break candidate;
                    }
                };
                custom.insert(
                    id.clone(),
                    json!({
                        "label": label,
                        "kind": kind,
                        "describe": format!("{label}：{prompt}"),
                        "prompts": [prompt],
                        "owners": [owner],
                    }),
                );
                id
            }
        };
        self.store(&mut guard, &custom)?;
        Ok(id)
    }

    /// Takes the action or expression `id` from `owner`; one no host has any more is deleted
    /// (its clips stay on disk).
    pub fn remove_custom(&self, owner: &str, id: &str) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap();
        let mut custom = read_custom_raw(&self.custom_path)?;
        let Some(entry) = custom.get_mut(id) else {
            let label = guard.moods.get(id).map_or(id, |m| m.label.as_str());
            return Err(format!("「{label}」不是自己添加的，不能删除"));
        };
        let owners: Vec<String> = owners_of(entry)
            .into_iter()
            .filter(|o| o != owner)
            .collect();
        if owners.is_empty() {
            custom.shift_remove(id);
        } else {
            entry["owners"] = json!(owners);
        }
        self.store(&mut guard, &custom)
    }

    /// A host's ID changed from `old` to `new`: its own actions and expressions go with it.
    pub fn rename_owner(&self, old: &str, new: &str) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap();
        let mut custom = read_custom_raw(&self.custom_path)?;
        for entry in custom.values_mut() {
            let owners = owners_of(entry);
            if owners.iter().any(|o| o == old) {
                let renamed: Vec<String> = owners
                    .into_iter()
                    .map(|o| if o == old { new.to_owned() } else { o })
                    .collect();
                entry["owners"] = json!(renamed);
            }
        }
        self.store(&mut guard, &custom)
    }

    /// The actions once added in the console belonged to no host: each goes to the hosts in
    /// `motion_dir` that have clips of it or clips planned; one no host has is dropped. Returns the
    /// dropped ones' names. Does nothing to an action that has its hosts already.
    pub fn give_console_actions_to_hosts(&self, motion_dir: &Path) -> Result<Vec<String>, String> {
        let mut guard = self.inner.lock().unwrap();
        let mut custom = read_custom_raw(&self.custom_path)?;
        let mut dropped = Vec::new();
        let unowned: Vec<String> = custom
            .iter()
            .filter(|(_, v)| v.get("owners").is_none())
            .map(|(k, _)| k.clone())
            .collect();
        if unowned.is_empty() {
            return Ok(dropped);
        }
        for id in unowned {
            let mut owners = hosts_using(motion_dir, &id);
            owners.sort();
            if owners.is_empty() {
                let entry = custom.shift_remove(&id).unwrap_or_default();
                dropped.push(entry["label"].as_str().unwrap_or(&id).to_owned());
            } else {
                custom[&id]["owners"] = json!(owners);
            }
        }
        self.store(&mut guard, &custom)?;
        Ok(dropped)
    }

    fn store(
        &self,
        guard: &mut CatalogState,
        custom: &IndexMap<String, Value>,
    ) -> Result<(), String> {
        write_custom_raw(&self.custom_path, custom)?;
        guard.moods = load_catalog(&self.builtin_path, &self.custom_path)?;
        guard.stamp = self.current_stamp();
        Ok(())
    }
}

fn kind_name(kind: &str) -> &'static str {
    if kind == ACTION_KIND {
        "动作"
    } else {
        "表情"
    }
}

fn owners_of(entry: &Value) -> Vec<String> {
    entry["owners"]
        .as_array()
        .map(|owners| {
            owners
                .iter()
                .filter_map(|o| o.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The hosts in `motion_dir` with a clip of `id` (clips/<id>_<n>.*) or clips of it planned (pack.json counts).
fn hosts_using(motion_dir: &Path, id: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(motion_dir) else {
        return Vec::new();
    };
    let prefix = format!("{id}_");
    entries
        .flatten()
        .filter(|entry| {
            let dir = entry.path();
            let has_clip = fs::read_dir(dir.join("clips")).is_ok_and(|clips| {
                clips.flatten().any(|c| {
                    c.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with(&prefix))
                })
            });
            let planned = fs::read_to_string(dir.join("pack.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .is_some_and(|pack| pack["counts"][id].as_u64().unwrap_or(0) > 0);
            has_clip || planned
        })
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect()
}

fn read_custom_raw(path: &Path) -> Result<IndexMap<String, Value>, String> {
    if !path.is_file() {
        return Ok(IndexMap::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("读取自定义动作失败：{e}"))?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| format!("解析自定义动作失败：{e}"))?;
    let mut out = IndexMap::new();
    if let Some(obj) = val.get("moods").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(out)
}

fn write_custom_raw(path: &Path, custom: &IndexMap<String, Value>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    let payload = json!({
        "_doc": "actions and expressions added in the studio, each with the hosts it belongs to (data/moods.rs)",
        "moods": custom,
    });
    let encoded = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
    fs::write(&tmp, encoded).map_err(|e| format!("写入自定义动作失败：{e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("保存自定义动作失败：{e}"))?;
    Ok(())
}

fn load_catalog(builtin_path: &Path, custom_path: &Path) -> Result<IndexMap<String, MoodSpec>, String> {
    let raw = fs::read_to_string(builtin_path)
        .map_err(|e| format!("无法读取 {}: {e}", builtin_path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("解析 {} 失败: {e}", builtin_path.display()))?;
    let moods_val = val
        .get("moods")
        .ok_or_else(|| format!("{}: missing 'moods'", builtin_path.display()))?;
    let mut moods: IndexMap<String, MoodSpec> =
        serde_json::from_value(moods_val.clone()).map_err(|e| e.to_string())?;

    for (mood_id, spec_val) in read_custom_raw(custom_path)? {
        if moods.contains_key(&mood_id) {
            return Err(format!("{}: '{}' is a built-in mood", custom_path.display(), mood_id));
        }
        let mut spec: MoodSpec = serde_json::from_value(spec_val)
            .map_err(|e| format!("invalid custom mood {mood_id}: {e}"))?;
        if spec.color.is_empty() {
            spec.color = CUSTOM_COLOR.to_string();
        }
        if spec.describe.is_empty() {
            spec.describe = spec.label.clone();
        }
        spec.custom = true;
        moods.insert(mood_id, spec);
    }

    let mut seen_labels = HashSet::new();
    for m in moods.values() {
        if !seen_labels.insert(m.label.clone()) {
            return Err(format!("{}: two moods share a label", builtin_path.display()));
        }
    }
    if moods.get(NEUTRAL).map(|m| m.kind.as_str()) != Some("idle") {
        return Err(format!("{}: '{NEUTRAL}' must exist and be idle", builtin_path.display()));
    }
    Ok(moods)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILTIN: &str = r#"{"moods": {
        "neutral": {"label": "平静", "kind": "idle", "prompts": ["她站着"]},
        "happy": {"label": "开心", "kind": "speech", "prompts": ["她笑"]},
        "wave": {"label": "挥手", "kind": "action", "prompts": ["她挥手"]}
    }}"#;

    #[test]
    fn packaged_actions_and_moods_are_hot_loaded_for_their_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("avatars");
        fs::create_dir_all(&dir).unwrap();
        let cat = catalog(&dir);
        let host = tmp.path().join("data/avatars/lin");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("package.json"), "{}").unwrap();
        fs::write(host.join("ditto_source.pkl"), "").unwrap();
        fs::write(host.join("clips.json"), json!([
            {"emotion":"pkg_x_A001","label":"转圈","speech":false,"lip_sync":true},
            {"emotion":"pkg_x_M001","label":"羞涩","speech":true,"lip_sync":true},
            {"emotion":"pkg_x_E001","label":"春节","speech":false,"lip_sync":false}
        ]).to_string()).unwrap();
        let moods = cat.for_avatar("lin");
        assert_eq!(moods["pkg_x_A001"].kind, ACTION_KIND);
        assert_eq!(moods["pkg_x_M001"].kind, "speech");
        assert!(!moods.contains_key("pkg_x_E001"));
        assert!(!cat.for_avatar("other").contains_key("pkg_x_A001"));
        assert_eq!(cat.action_listing()["labels"]["pkg_x_A001"], "转圈");
        fs::write(host.join("clips.json"), "[]").unwrap();
        assert!(!cat.for_avatar("lin").contains_key("pkg_x_A001"));
    }

    fn catalog(dir: &Path) -> MoodCatalog {
        fs::write(dir.join("moods.json"), BUILTIN).unwrap();
        MoodCatalog::new(dir.join("moods.json"), dir.join("custom_moods.json")).unwrap()
    }

    #[test]
    fn a_hosts_own_action_is_in_its_catalog_only() {
        let dir = tempfile::tempdir().unwrap();
        let cat = catalog(dir.path());
        let id = cat
            .add_custom("苏晚晴", "转圈", ACTION_KIND, "她原地转一圈")
            .unwrap();
        assert!(cat.for_avatar("苏晚晴").contains_key(&id));
        assert!(!cat.for_avatar("陆时安").contains_key(&id));
        assert!(
            cat.for_avatar("陆时安").contains_key("wave"),
            "the built-in ones are everyone's"
        );
        assert_eq!(cat.snapshot()[&id].owners, ["苏晚晴"]);
    }

    #[test]
    fn a_host_adding_an_action_another_already_has_shares_it() {
        let dir = tempfile::tempdir().unwrap();
        let cat = catalog(dir.path());
        let first = cat
            .add_custom("苏晚晴", "转圈", ACTION_KIND, "她原地转一圈")
            .unwrap();
        let second = cat
            .add_custom("陆时安", "转圈", ACTION_KIND, "他转一圈")
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(cat.snapshot()[&first].owners, ["苏晚晴", "陆时安"]);
    }

    #[test]
    fn an_action_named_like_a_built_in_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let error = catalog(dir.path())
            .add_custom("苏晚晴", "挥手", ACTION_KIND, "她挥手")
            .unwrap_err();
        assert!(error.contains("动作库"), "{error}");
    }

    #[test]
    fn a_custom_expression_is_spoken_in() {
        let dir = tempfile::tempdir().unwrap();
        let cat = catalog(dir.path());
        let id = cat
            .add_custom("苏晚晴", "得意", "speech", "她得意地扬起下巴")
            .unwrap();
        assert_eq!(cat.snapshot()[&id].kind, "speech");
        assert!(
            cat.add_custom("苏晚晴", "发愣", "idle", "她发愣").is_err(),
            "only actions and expressions"
        );
    }

    #[test]
    fn removing_an_action_from_its_last_host_deletes_it() {
        let dir = tempfile::tempdir().unwrap();
        let cat = catalog(dir.path());
        let id = cat
            .add_custom("苏晚晴", "转圈", ACTION_KIND, "她原地转一圈")
            .unwrap();
        cat.add_custom("陆时安", "转圈", ACTION_KIND, "他转一圈")
            .unwrap();
        cat.remove_custom("苏晚晴", &id).unwrap();
        assert_eq!(cat.snapshot()[&id].owners, ["陆时安"]);
        cat.remove_custom("陆时安", &id).unwrap();
        assert!(!cat.snapshot().contains_key(&id));
        assert!(
            cat.remove_custom("陆时安", "wave").is_err(),
            "a built-in one is not removed"
        );
    }

    #[test]
    fn a_renamed_host_keeps_its_actions() {
        let dir = tempfile::tempdir().unwrap();
        let cat = catalog(dir.path());
        let id = cat
            .add_custom("小林", "转圈", ACTION_KIND, "她原地转一圈")
            .unwrap();
        cat.rename_owner("小林", "林小雨").unwrap();
        assert!(cat.for_avatar("林小雨").contains_key(&id));
        assert!(!cat.for_avatar("小林").contains_key(&id));
    }

    #[test]
    fn the_console_actions_go_to_the_hosts_that_have_them() {
        let dir = tempfile::tempdir().unwrap();
        let motion = dir.path().join("motion");
        let custom = json!({"moods": {
            "custom_aaaaaa": {"label": "歪头", "kind": "action", "prompts": ["她歪头"]},
            "custom_bbbbbb": {"label": "转圈", "kind": "action", "prompts": ["她转圈"]},
            "custom_cccccc": {"label": "跳舞", "kind": "action", "prompts": ["她跳舞"]},
        }});
        fs::write(dir.path().join("custom_moods.json"), custom.to_string()).unwrap();
        for (host, clip) in [
            ("大肥鱼", "custom_aaaaaa_1.mp4"),
            ("大肥鱼", "custom_bbbbbb_1.mp4"),
            ("tifa", "custom_aaaaaa_1.mp4"),
        ] {
            fs::create_dir_all(motion.join(host).join("clips")).unwrap();
            fs::write(motion.join(host).join("clips").join(clip), b"").unwrap();
        }
        fs::create_dir_all(motion.join("苏晚晴")).unwrap();
        fs::write(
            motion.join("苏晚晴/pack.json"),
            r#"{"counts": {"custom_bbbbbb": 1}}"#,
        )
        .unwrap();

        let cat = catalog(dir.path());
        let dropped = cat.give_console_actions_to_hosts(&motion).unwrap();
        let moods = cat.snapshot();
        assert_eq!(moods["custom_aaaaaa"].owners, ["tifa", "大肥鱼"]);
        assert_eq!(moods["custom_bbbbbb"].owners, ["大肥鱼", "苏晚晴"]);
        assert!(!moods.contains_key("custom_cccccc"));
        assert_eq!(dropped, ["跳舞"]);
        assert!(
            cat.give_console_actions_to_hosts(&motion)
                .unwrap()
                .is_empty(),
            "once only"
        );
    }
}
