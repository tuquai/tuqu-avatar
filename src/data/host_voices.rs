//! The voices each host has besides the one its package brought (persona.json's voice_id): uploaded
//! or designed here, and which voice it speaks with: one of its own or any other saved voice (another
//! host's, say). Kept apart from persona.json, which every import rewrites, so a re-import keeps them.
//!
//! Saving a new voice either overwrites the host's current voice, its package's included (the new one
//! takes its name and the old one leaves the library), or keeps it and adds "<host>-2", "<host>-3"…;
//! either way the new voice becomes the current one. A voice the host only borrows is never overwritten.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::Path;
use std::sync::Mutex;

static WRITE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalVoice {
    pub id: String,
    pub name: String,
    /// "upload" or "design"
    pub kind: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostVoices {
    /// the saved voice it speaks with; None speaks with the package's voice
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default)]
    pub voices: Vec<LocalVoice>,
    /// the package's voice, after a new voice overwrote it (a re-import brings the same id back)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_package: Option<String>,
}

/// What saving a new voice does: its name, and the voice it replaces (to delete from the library).
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub name: String,
    pub replaced: Option<String>,
    /// the replaced voice is the package's
    pub package: bool,
}

impl HostVoices {
    /// The name a new voice gets and what it replaces. `package` is the package's voice id and name
    /// when it has one that is not replaced yet; overwriting is only for the host's own voice.
    pub fn plan(&self, host: &str, package: Option<(&str, &str)>, overwrite: bool) -> Plan {
        let keep = Plan { name: self.next_name(host), replaced: None, package: false };
        if !overwrite {
            return keep;
        }
        match self.current.as_deref() {
            None => match package {
                Some((id, name)) => Plan { name: name.to_owned(), replaced: Some(id.to_owned()), package: true },
                None => keep,
            },
            Some(id) => match self.voices.iter().find(|v| v.id == id) {
                Some(v) => Plan { name: v.name.clone(), replaced: Some(v.id.clone()), package: false },
                None => keep,
            },
        }
    }

    /// "<host>-N" with the smallest N from 2 that no voice of this host uses.
    pub fn next_name(&self, host: &str) -> String {
        (2..)
            .map(|n| format!("{host}-{n}"))
            .find(|name| !self.voices.iter().any(|v| &v.name == name))
            .unwrap_or_default()
    }

    /// Adds the new voice in place of what `plan` replaces and makes it the current one.
    pub fn add(&mut self, voice: LocalVoice, plan: &Plan) {
        let replaced = plan.replaced.as_deref();
        self.voices.retain(|v| Some(v.id.as_str()) != replaced && v.id != voice.id);
        if plan.package {
            self.replaced_package = plan.replaced.clone();
        }
        self.current = Some(voice.id.clone());
        self.voices.push(voice);
    }

    /// Speaks with `id`, any saved voice; None (or the package's id) is the package's voice.
    pub fn choose(&mut self, id: Option<&str>) {
        self.current = id.map(str::to_owned);
    }
}

fn read_all(file: &Path) -> Map<String, Value> {
    fs::read_to_string(file)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn load(file: &Path, avatar: &str) -> HostVoices {
    read_all(file)
        .get(avatar)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// Reads, changes and writes one host's voices under the file's lock.
pub fn update<T>(
    file: &Path,
    avatar: &str,
    change: impl FnOnce(&mut HostVoices) -> Result<T, String>,
) -> Result<T, String> {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_all(file);
    let mut host: HostVoices = all
        .get(avatar)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let out = change(&mut host)?;
    if host == HostVoices::default() {
        all.remove(avatar);
    } else {
        all.insert(avatar.to_owned(), serde_json::to_value(&host).map_err(|e| e.to_string())?);
    }
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = file.with_extension("json.tmp");
    let encoded = serde_json::to_string_pretty(&Value::Object(all)).map_err(|e| e.to_string())?;
    fs::write(&tmp, encoded).map_err(|e| e.to_string())?;
    fs::rename(&tmp, file).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The persona as the pages use it. `voice_id` is the voice the host speaks with now; `voices` lists
/// the host's own: the package's (by its name in the library) and those made here; `voice_source` is
/// "package", "local" (made here), "other" (another saved voice), or null when it has none. Voices the
/// library no longer has are left out; `library` is None when the voice service could not be asked,
/// and then nothing is left out.
pub fn apply(persona: &mut Value, host: &HostVoices, library: Option<&[Value]>) {
    let Some(obj) = persona.as_object_mut() else { return };
    let exists = |id: &str| library.is_none_or(|list| list.iter().any(|v| v["id"] == json!(id)));
    let host_name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let package = obj
        .get("voice_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .filter(|id| host.replaced_package.as_deref() != Some(*id) && exists(id))
        .map(str::to_owned);
    let package_name = package.as_deref().map(|id| {
        library
            .and_then(|list| list.iter().find(|v| v["id"] == json!(id)))
            .and_then(|v| v["name"].as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&host_name)
            .to_owned()
    });
    let local: Vec<&LocalVoice> = host.voices.iter().filter(|v| exists(&v.id)).collect();
    let current = host.current.as_deref().filter(|id| exists(id));
    let mut voices = Vec::new();
    if let (Some(id), Some(name)) = (&package, &package_name) {
        voices.push(json!({ "id": id, "name": name, "kind": "package" }));
    }
    voices.extend(local.iter().map(|v| json!({ "id": v.id, "name": v.name, "kind": v.kind })));
    let (voice_id, source) = match (current, &package) {
        (Some(id), Some(p)) if id == p => (json!(id), json!("package")),
        (Some(id), _) if local.iter().any(|v| v.id == id) => (json!(id), json!("local")),
        (Some(id), _) => (json!(id), json!("other")),
        (None, Some(id)) => (json!(id), json!("package")),
        (None, None) => (Value::Null, Value::Null),
    };
    obj.insert("voice_id".into(), voice_id);
    obj.insert("voice_source".into(), source);
    obj.insert("package_voice_id".into(), package.map_or(Value::Null, Value::String));
    obj.insert("voices".into(), Value::Array(voices));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(id: &str, name: &str) -> LocalVoice {
        LocalVoice { id: id.into(), name: name.into(), kind: "design".into() }
    }

    #[test]
    fn keeping_adds_the_next_number_and_overwriting_replaces_the_hosts_current_voice() {
        let pkg = Some(("pkg", "凛"));
        let mut h = HostVoices::default();
        assert_eq!(h.plan("凛", pkg, false).name, "凛-2");
        let over_package = h.plan("凛", pkg, true);
        assert_eq!(over_package, Plan { name: "凛".into(), replaced: Some("pkg".into()), package: true });
        h.add(voice("a", "凛"), &over_package);
        assert_eq!(h.replaced_package.as_deref(), Some("pkg"));

        let keep = h.plan("凛", None, false);
        assert_eq!(keep.name, "凛-2");
        h.add(voice("b", "凛-2"), &keep);
        let over = h.plan("凛", None, true);
        assert_eq!((over.name.as_str(), over.replaced.as_deref()), ("凛-2", Some("b")));
        h.add(voice("c", "凛-2"), &over);
        assert_eq!(h.voices.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(), ["a", "c"]);

        h.choose(Some("luna"));
        assert_eq!(h.plan("凛", None, true), Plan { name: "凛-3".into(), replaced: None, package: false },
            "a borrowed voice is never overwritten");
    }

    #[test]
    fn the_file_keeps_each_host_and_drops_an_empty_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("host_voices.json");
        update(&file, "luna", |h| Ok(h.choose(Some("a")))).unwrap();
        update(&file, "fish", |h| Ok(h.choose(Some("f")))).unwrap();
        assert_eq!(load(&file, "luna").current.as_deref(), Some("a"));
        update(&file, "luna", |h| {
            h.voices.clear();
            h.current = None;
            Ok(())
        })
        .unwrap();
        assert_eq!(read_all(&file).keys().collect::<Vec<_>>(), ["fish"]);
    }

    #[test]
    fn the_pages_see_the_package_voice_by_its_name_and_any_voice_as_current() {
        let library = [json!({"id": "pkg", "name": "凛"}), json!({"id": "a", "name": "凛-2"}), json!({"id": "luna", "name": "露娜"})];
        let mut h = HostVoices::default();
        h.voices = vec![voice("a", "凛-2"), voice("gone", "凛-3")];
        h.choose(Some("gone"));
        let mut p = json!({"name": "凛", "voice_id": "pkg"});
        apply(&mut p, &h, Some(&library));
        assert_eq!((p["voice_id"].as_str(), p["voice_source"].as_str()), (Some("pkg"), Some("package")),
            "the current voice was deleted: back to the package's");
        assert_eq!(p["voices"], json!([
            {"id": "pkg", "name": "凛", "kind": "package"},
            {"id": "a", "name": "凛-2", "kind": "design"}
        ]));

        h.choose(Some("luna"));
        let mut p = json!({"name": "凛", "voice_id": "pkg"});
        apply(&mut p, &h, Some(&library));
        assert_eq!((p["voice_id"].as_str(), p["voice_source"].as_str()), (Some("luna"), Some("other")));

        h.replaced_package = Some("pkg".into());
        h.choose(Some("a"));
        let mut p = json!({"name": "凛", "voice_id": "pkg"});
        apply(&mut p, &h, None);
        assert_eq!((p["voice_id"].as_str(), p["voice_source"].as_str()), (Some("a"), Some("local")));
        assert_eq!(p["voices"].as_array().unwrap().len(), 2, "the overwritten package voice is not listed");

        let mut none = json!({"name": "无声"});
        apply(&mut none, &HostVoices::default(), Some(&library));
        assert!(none["voice_id"].is_null() && none["voice_source"].is_null());
    }
}
