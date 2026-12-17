use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

const AVATAR_URL_ENCODING: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::data::avatars::{load_role, ready_avatars};

const TTS_KEYS: &[&str] = &["engine", "voice_id", "description", "seed", "fillers"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveHost {
    pub id: String,
    pub avatar: String,
    pub role: Option<String>,
    pub name: String,
    pub intro: String,
    pub system_prompt: String,
    pub tts: Map<String, Value>,
}

pub struct LiveHostsStore {
    path: PathBuf,
    avatars_dir: PathBuf,
    lock: Mutex<()>,
}

impl LiveHostsStore {
    pub fn new(path: PathBuf, avatars_dir: PathBuf) -> Self {
        Self {
            path,
            avatars_dir,
            lock: Mutex::new(()),
        }
    }

    pub fn load_hosts(&self) -> Vec<LiveHost> {
        if !self.path.is_file() {
            return Vec::new();
        }
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<LiveHost>>(&raw).unwrap_or_default()
    }

    fn save_hosts(&self, hosts: &[LiveHost]) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
        let encoded = serde_json::to_string_pretty(hosts).map_err(|e| e.to_string())?;
        fs::write(&tmp, encoded).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &self.path).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn publish(&self, params: &Value) -> Result<LiveHost, String> {
        let avatar = params
            .get("avatar")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !ready_avatars(&self.avatars_dir).iter().any(|a| a == &avatar) {
            return Err(format!("这个形象还不能直播：{avatar}"));
        }
        let role = params
            .get("role")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        if let Some(ref r) = role {
            if load_role(&self.avatars_dir, r).is_none() {
                return Err(format!("没有这个角色：{r}"));
            }
        }
        let system_prompt = params
            .get("system_prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if role.is_none() && system_prompt.is_empty() {
            return Err("先写好人设".to_string());
        }
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return Err("观众看到的名字不能为空".to_string());
        }
        let intro = params
            .get("intro")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let mut tts = Map::new();
        if let Some(obj) = params.get("tts").and_then(|v| v.as_object()) {
            for (k, v) in obj {
                if TTS_KEYS.contains(&k.as_str()) {
                    tts.insert(k.clone(), v.clone());
                }
            }
        }

        let _guard = self.lock.lock().unwrap();
        let mut hosts = self.load_hosts();
        let existing_idx = hosts
            .iter()
            .position(|h| h.avatar == avatar && h.role == role);
        let id = match existing_idx {
            Some(idx) => hosts[idx].id.clone(),
            None => token_urlsafe_6(),
        };
        let host = LiveHost {
            id,
            avatar,
            role,
            name,
            intro,
            system_prompt,
            tts,
        };
        match existing_idx {
            Some(idx) => hosts[idx] = host.clone(),
            None => hosts.push(host.clone()),
        }
        self.save_hosts(&hosts)?;
        Ok(host)
    }

    pub fn withdraw(&self, host_id: &str) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let hosts: Vec<LiveHost> = self
            .load_hosts()
            .into_iter()
            .filter(|h| h.id != host_id)
            .collect();
        self.save_hosts(&hosts)
    }

    pub fn viewer_hosts(&self) -> Vec<Value> {
        let ready = ready_avatars(&self.avatars_dir);
        self.load_hosts()
            .into_iter()
            .filter(|h| ready.iter().any(|r| r == &h.avatar))
            .map(|h| {
                let encoded_avatar = utf8_percent_encode(&h.avatar, AVATAR_URL_ENCODING);
                json!({
                    "id": h.id,
                    "avatar": h.avatar,
                    "name": h.name,
                    "intro": h.intro,
                    "cover": format!("/api/live/cover/{encoded_avatar}"),
                })
            })
            .collect()
    }

    pub fn find_by_id(&self, host_id: &str) -> Option<LiveHost> {
        self.load_hosts().into_iter().find(|h| h.id == host_id)
    }
}

fn token_urlsafe_6() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = [0u8; 6];
    rand::rng().fill_bytes(&mut bytes);
    // 6 bytes -> 8 base64url chars (matches Python secrets.token_urlsafe(6))
    let mut out = String::with_capacity(8);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk[1] as usize;
        let b2 = chunk[2] as usize;
        out.push(ALPHABET[b0 >> 2] as char);
        out.push(ALPHABET[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(ALPHABET[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
        out.push(ALPHABET[b2 & 0x3f] as char);
    }
    out
}
