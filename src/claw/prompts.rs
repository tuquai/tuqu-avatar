//! Overrides are separate from generated Pi files and original personas. Removing a key
//! restores inheritance, including for workspaces created before the editor existed.
use super::workspace;
use std::{collections::BTreeMap, fs, io, path::Path, sync::RwLock};

pub type Fields = BTreeMap<String, String>;
pub type Overrides = BTreeMap<String, Fields>;

#[derive(Default)]
pub struct Prompts(RwLock<Overrides>);

impl Prompts {
    pub fn load(root: &Path) -> Result<Self, String> {
        let data = match fs::read(root.join("prompts.json")) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| format!("Pi 提示词格式错误：{e}"))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Overrides::new(),
            Err(e) => return Err(format!("读取 Pi 提示词失败：{e}")),
        };
        Ok(Self(RwLock::new(data)))
    }

    pub fn snapshot(&self) -> Overrides {
        self.0.read().unwrap().clone()
    }

    pub fn text(&self, group: &str, field: &str, default: &str) -> String {
        self.0
            .read()
            .unwrap()
            .get(group)
            .and_then(|g| g.get(field))
            .cloned()
            .unwrap_or_else(|| default.to_owned())
    }

    pub(crate) fn save(
        &self,
        root: &Path,
        group: &str,
        changes: &BTreeMap<String, Option<String>>,
        validate: impl FnOnce(&Overrides) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut lock = self.0.write().unwrap();
        let mut next = lock.clone();
        let fields = next.entry(group.to_owned()).or_default();
        for (key, value) in changes {
            match value {
                Some(text) => {
                    fields.insert(key.clone(), text.clone());
                }
                None => {
                    fields.remove(key);
                }
            }
        }
        if fields.is_empty() {
            next.remove(group);
        }
        validate(&next)?;
        let json = serde_json::to_string_pretty(&next).map_err(|e| e.to_string())?;
        fs::create_dir_all(root)
            .and_then(|_| workspace::write_atomic(&root.join("prompts.json"), &json))
            .map_err(|e| format!("保存 Pi 提示词失败：{e}"))?;
        *lock = next;
        Ok(())
    }

    pub fn files(&self, agent: &str, mut files: Fields) -> Fields {
        let data = self.0.read().unwrap();
        inherit(&data, agent, &mut files);
        if let Some(overrides) = data.get(agent) {
            files.extend(overrides.clone());
        }
        files
    }
}

pub fn inherit(data: &Overrides, agent: &str, files: &mut Fields) {
    if agent.starts_with("host-") || agent.starts_with("role-") {
        for (key, default) in [
            ("AGENTS.md", workspace::HOST_AGENTS),
            ("USER.md", workspace::HOST_USER),
        ] {
            if files.get(key).is_some_and(|v| v == default)
                && let Some(text) = data.get("hosts").and_then(|g| g.get(key))
            {
                files.insert(key.into(), text.clone());
            }
        }
    }
}
