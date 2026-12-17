use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use url::Url;

use crate::data::settings::mask_secret;

pub const DEFAULT_TIMEOUT: f64 = 30.0;
pub const MAX_TIMEOUT: f64 = 300.0;
pub const MAX_NAME: usize = 64;
pub const MAX_TEXT: usize = 4096;
pub const MAX_URL: usize = 2048;
pub const MAX_ITEMS: usize = 100;

pub fn normalize_kind(raw: &str) -> Result<&'static str, String> {
    match raw {
        "mcp" | "mcp_servers" => Ok("mcp"),
        "skill" | "skills" => Ok("skill"),
        _ => Err(format!("kind 只能是 mcp 或 skill，收到 '{raw}'")),
    }
}

fn section_for(kind: &str) -> Result<&'static str, String> {
    match kind {
        "mcp" => Ok("mcp_servers"),
        "skill" => Ok("skills"),
        _ => Err(format!("kind 只能是 mcp 或 skill，收到 '{kind}'")),
    }
}

fn check_text(val: Option<&Value>, field: &str, limit: usize, allow_empty: bool) -> Result<String, String> {
    let Some(s) = val.and_then(|v| v.as_str()) else {
        return Err(format!("{field} 要是字符串"));
    };
    let trimmed = s.trim();
    if trimmed.is_empty() && !allow_empty {
        return Err(format!("{field} 不能为空"));
    }
    if trimmed.chars().count() > limit {
        return Err(format!("{field} 太长（最多 {limit} 个字符）"));
    }
    if trimmed.contains('\0') || trimmed.contains('\r') || trimmed.contains('\n') {
        return Err(format!("{field} 不能包含换行或空字符"));
    }
    Ok(trimmed.to_string())
}

fn check_name(val: Option<&Value>) -> Result<String, String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$").unwrap());
    let name = check_text(val, "name", MAX_NAME, false)?;
    if !re.is_match(&name) {
        return Err("name 只能用字母、数字、点、下划线、短横线，以字母或数字开头，最多 64 个字符".to_string());
    }
    Ok(name)
}

fn check_command(val: Option<&Value>) -> Result<Vec<String>, String> {
    let parts: Vec<Value> = match val {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err("command 不能为空".to_string());
            }
            let split = shlex::split(trimmed)
                .ok_or_else(|| "command 引号不配对".to_string())?;
            split.into_iter().map(Value::String).collect()
        }
        Some(Value::Array(arr)) => arr.clone(),
        _ => return Err("command 要是字符串或字符串数组".to_string()),
    };
    if parts.is_empty() {
        return Err("command 不能为空".to_string());
    }
    if parts.len() > 64 {
        return Err("command 的参数太多（最多 64 个）".to_string());
    }
    let mut out = Vec::with_capacity(parts.len());
    for p in &parts {
        out.push(check_text(Some(p), "command 的每一项", MAX_TEXT, false)?);
    }
    Ok(out)
}

fn check_url(val: Option<&Value>) -> Result<String, String> {
    let url = check_text(val, "url", MAX_URL, false)?;
    let parsed = Url::parse(&url).map_err(|_| "url 要以 http:// 或 https:// 开头，并带上主机名".to_string())?;
    if (parsed.scheme() != "http" && parsed.scheme() != "https") || parsed.host_str().is_none() {
        return Err("url 要以 http:// 或 https:// 开头，并带上主机名".to_string());
    }
    if url.chars().any(|c| c.is_whitespace()) {
        return Err("url 不能有空格".to_string());
    }
    Ok(url)
}

fn check_env(val: Option<&Value>) -> Result<IndexMap<String, String>, String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());
    let Some(v) = val else {
        return Ok(IndexMap::new());
    };
    if v.is_null() {
        return Ok(IndexMap::new());
    }
    let Some(obj) = v.as_object() else {
        return Err("env 要是 {变量名: 值} 的对象".to_string());
    };
    if obj.len() > MAX_ITEMS {
        return Err(format!("env 最多 {MAX_ITEMS} 项"));
    }
    let mut out = IndexMap::new();
    for (k, item) in obj {
        if !re.is_match(k) {
            return Err(format!("env 变量名不合法：'{k}'"));
        }
        let s = check_text(Some(item), &format!("env.{k}"), MAX_TEXT, true)?;
        out.insert(k.clone(), s);
    }
    Ok(out)
}

fn check_headers(val: Option<&Value>) -> Result<IndexMap<String, String>, String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9-]+$").unwrap());
    let Some(v) = val else {
        return Ok(IndexMap::new());
    };
    if v.is_null() {
        return Ok(IndexMap::new());
    }
    let Some(obj) = v.as_object() else {
        return Err("headers 要是 {名字: 值} 的对象".to_string());
    };
    if obj.len() > MAX_ITEMS {
        return Err(format!("headers 最多 {MAX_ITEMS} 项"));
    }
    let mut out = IndexMap::new();
    for (k, item) in obj {
        if !re.is_match(k) {
            return Err(format!("header 名字不合法：'{k}'"));
        }
        let s = check_text(Some(item), &format!("header {k}"), MAX_TEXT, true)?;
        out.insert(k.clone(), s);
    }
    Ok(out)
}

fn check_token(val: Option<&Value>) -> Result<Option<String>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        other => {
            let t = check_text(other, "token", MAX_TEXT, false)?;
            if t.chars().any(|c| c.is_whitespace()) {
                return Err("token 不能有空格或换行".to_string());
            }
            Ok(Some(t))
        }
    }
}

fn check_enabled(val: Option<&Value>) -> Result<bool, String> {
    match val {
        None | Some(Value::Null) => Ok(true),
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err("enabled 只能是 true 或 false".to_string()),
    }
}

fn check_timeout(val: Option<&Value>) -> Result<f64, String> {
    match val {
        None | Some(Value::Null) => Ok(DEFAULT_TIMEOUT),
        Some(Value::Number(n)) => {
            let f = n.as_f64().ok_or_else(|| "timeout 要是数字（秒）".to_string())?;
            if !(1.0..=MAX_TIMEOUT).contains(&f) {
                return Err(format!("timeout 要在 1 到 {} 秒之间", MAX_TIMEOUT as i64));
            }
            Ok(f)
        }
        _ => Err("timeout 要是数字（秒）".to_string()),
    }
}

fn check_cwd(val: Option<&Value>) -> Result<Option<String>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        other => Ok(Some(check_text(other, "cwd", MAX_URL, false)?)),
    }
}

fn check_description(val: Option<&Value>) -> Result<Option<String>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        other => {
            let s = check_text(other, "description", 500, true)?;
            Ok(if s.is_empty() { None } else { Some(s) })
        }
    }
}

fn check_schema(val: Option<&Value>) -> Result<Option<Value>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) if v.is_object() => {
            let encoded = serde_json::to_string(v).map_err(|e| format!("input_schema 不是有效的 JSON：{e}"))?;
            if encoded.len() > 20_000 {
                return Err("input_schema 太大".to_string());
            }
            Ok(Some(v.clone()))
        }
        _ => Err("input_schema 要是 JSON 对象（JSON Schema）".to_string()),
    }
}

pub fn normalize_entry(kind: &str, item: &Value) -> Result<Map<String, Value>, String> {
    let valid_types: &[&str] = match kind {
        "mcp" => &["stdio", "http"],
        "skill" => &["command", "http"],
        _ => return Err(format!("不认识的类型：'{kind}'（只能是 mcp 或 skill）")),
    };
    let obj = item
        .as_object()
        .ok_or_else(|| "每一项要是 JSON 对象".to_string())?;
    let typ = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if !valid_types.contains(&typ) {
        return Err(format!(
            "{kind} 的 type 只能是 {}，收到 '{typ}'",
            valid_types.join("/")
        ));
    }

    let mut allowed: HashSet<&str> = ["name", "type", "enabled", "timeout"].into_iter().collect();
    if typ == "stdio" || typ == "command" {
        allowed.extend(["command", "env", "token", "cwd"]);
    } else {
        allowed.extend(["url", "headers", "token"]);
    }
    if kind == "skill" {
        allowed.extend(["description", "input_schema"]);
    }
    let mut unknown: Vec<&str> = obj
        .keys()
        .map(|k| k.as_str())
        .filter(|k| !allowed.contains(k))
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return Err(format!("不认识的字段：{}", unknown.join(", ")));
    }

    let mut entry = Map::new();
    entry.insert("name".into(), Value::String(check_name(obj.get("name"))?));
    entry.insert("type".into(), Value::String(typ.to_string()));
    if typ == "stdio" || typ == "command" {
        let cmd = check_command(obj.get("command"))?;
        entry.insert(
            "command".into(),
            Value::Array(cmd.into_iter().map(Value::String).collect()),
        );
        let env_map = check_env(obj.get("env"))?;
        if !env_map.is_empty() {
            entry.insert(
                "env".into(),
                serde_json::to_value(env_map).unwrap(),
            );
        }
        if let Some(cwd) = check_cwd(obj.get("cwd"))? {
            entry.insert("cwd".into(), Value::String(cwd));
        }
    } else {
        entry.insert("url".into(), Value::String(check_url(obj.get("url"))?));
        let headers_map = check_headers(obj.get("headers"))?;
        if !headers_map.is_empty() {
            entry.insert(
                "headers".into(),
                serde_json::to_value(headers_map).unwrap(),
            );
        }
    }
    if let Some(token) = check_token(obj.get("token"))? {
        entry.insert("token".into(), Value::String(token));
    }
    entry.insert("enabled".into(), Value::Bool(check_enabled(obj.get("enabled"))?));
    entry.insert("timeout".into(), json!(check_timeout(obj.get("timeout"))?));
    if kind == "skill" {
        if let Some(desc) = check_description(obj.get("description"))? {
            entry.insert("description".into(), Value::String(desc));
        }
        if let Some(schema) = check_schema(obj.get("input_schema"))? {
            entry.insert("input_schema".into(), schema);
        }
    }
    Ok(entry)
}

pub fn normalize_document(data: &Value) -> Result<Value, String> {
    let empty_obj = Map::new();
    let obj = if data.is_null() {
        &empty_obj
    } else {
        data.as_object()
            .ok_or_else(|| "配置文件要是一个 JSON 对象".to_string())?
    };

    let allowed: HashSet<&str> = ["version", "mcp_servers", "skills"].into_iter().collect();
    let mut unknown: Vec<&str> = obj
        .keys()
        .map(|k| k.as_str())
        .filter(|k| !allowed.contains(k))
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return Err(format!("不认识的顶层字段：{}", unknown.join(", ")));
    }
    if let Some(v) = obj.get("version") {
        if v.as_i64() != Some(1) {
            return Err("version 只能是 1".to_string());
        }
    }

    let mut out = Map::new();
    out.insert("version".into(), json!(1));
    for (section, kind) in [("mcp_servers", "mcp"), ("skills", "skill")] {
        let items = match obj.get(section) {
            None => Vec::new(),
            Some(Value::Array(arr)) => arr.clone(),
            _ => return Err(format!("{section} 要是数组")),
        };
        if items.len() > MAX_ITEMS {
            return Err(format!("{section} 最多 {MAX_ITEMS} 项"));
        }
        let mut seen = HashSet::new();
        let mut normalized = Vec::new();
        for item in &items {
            let entry = normalize_entry(kind, item)?;
            let name = entry.get("name").and_then(|v| v.as_str()).unwrap().to_string();
            if !seen.insert(name.clone()) {
                return Err(format!("{section} 里的 name 重复：{name}"));
            }
            normalized.push(Value::Object(entry));
        }
        out.insert(section.into(), Value::Array(normalized));
    }
    Ok(Value::Object(out))
}

fn mask_url(raw: &str) -> String {
    static SECRET_Q: OnceLock<Regex> = OnceLock::new();
    let secret_q = SECRET_Q.get_or_init(|| Regex::new(r"(?i)(token|key|secret|password|auth)").unwrap());
    let Ok(mut parsed) = Url::parse(raw) else {
        return raw.to_string();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            let masked = if secret_q.is_match(&k) {
                mask_secret(&v)
            } else {
                v.into_owned()
            };
            (k.into_owned(), masked)
        })
        .collect();
    if !pairs.is_empty() {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in pairs {
            ser.append_pair(&k, &v);
        }
    }
    parsed.to_string()
}

pub fn public_entry(entry: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in entry {
        if !matches!(k.as_str(), "token" | "headers" | "env" | "url") {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(u) = entry.get("url").and_then(|v| v.as_str()) {
        out.insert("url".into(), Value::String(mask_url(u)));
    }
    if let Some(t) = entry.get("token").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        out.insert("token_set".into(), Value::Bool(true));
        out.insert("token_masked".into(), Value::String(mask_secret(t)));
    } else {
        out.insert("token_set".into(), Value::Bool(false));
    }
    if let Some(h) = entry.get("headers").and_then(|v| v.as_object()) {
        if !h.is_empty() {
            let mut keys: Vec<String> = h.keys().cloned().collect();
            keys.sort();
            out.insert("header_keys".into(), json!(keys));
        }
    }
    if let Some(e) = entry.get("env").and_then(|v| v.as_object()) {
        if !e.is_empty() {
            let mut keys: Vec<String> = e.keys().cloned().collect();
            keys.sort();
            out.insert("env_keys".into(), json!(keys));
        }
    }
    Value::Object(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSig {
    mtime_nsec: i64,
    size: u64,
    ino: u64,
}

struct RegistryState {
    data: Value,
    sig: Option<FileSig>,
    loaded: bool,
    error: Option<String>,
}

pub struct IntegrationsRegistry {
    path: PathBuf,
    inner: Mutex<RegistryState>,
}

impl IntegrationsRegistry {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(RegistryState {
                data: json!({ "version": 1, "mcp_servers": [], "skills": [] }),
                sig: None,
                loaded: false,
                error: None,
            }),
        }
    }

    pub fn path_string(&self) -> String {
        self.path.to_string_lossy().to_string()
    }

    fn current_sig(&self) -> Option<FileSig> {
        let meta = fs::metadata(&self.path).ok()?;
        Some(FileSig {
            mtime_nsec: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
            size: meta.len(),
            ino: meta.ino(),
        })
    }

    fn ensure_locked(&self, state: &mut RegistryState) -> Result<Value, String> {
        let sig = self.current_sig();
        if !state.loaded || sig != state.sig {
            state.loaded = true;
            state.sig = sig.clone();
            if sig.is_none() {
                state.data = json!({ "version": 1, "mcp_servers": [], "skills": [] });
                state.error = None;
                return Ok(state.data.clone());
            }
            let raw = match fs::read_to_string(&self.path) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("读不了配置文件 {}：{e}", self.path.display());
                    state.error = Some(msg.clone());
                    return Err(msg);
                }
            };
            let parsed: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => {
                    let msg = format!("配置文件不是有效的 JSON（{}）：{e}", self.path.display());
                    state.error = Some(msg.clone());
                    return Err(msg);
                }
            };
            match normalize_document(&parsed) {
                Ok(norm) => {
                    state.data = norm;
                    state.error = None;
                }
                Err(e) => {
                    state.error = Some(e.clone());
                    return Err(e);
                }
            }
        }
        if let Some(ref e) = state.error {
            return Err(e.clone());
        }
        Ok(state.data.clone())
    }

    fn write_locked(&self, state: &mut RegistryState, data: Value) -> Result<(), String> {
        let norm = normalize_document(&data)?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
        }
        let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
        let mut encoded = serde_json::to_string_pretty(&norm).map_err(|e| e.to_string())?;
        encoded.push('\n');
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("写入配置文件失败：{e}"))?;
        f.write_all(encoded.as_bytes())
            .map_err(|e| format!("写入配置文件失败：{e}"))?;
        f.sync_all().map_err(|e| format!("同步配置文件失败：{e}"))?;
        drop(f);
        fs::rename(&tmp, &self.path).map_err(|e| format!("保存配置文件失败：{e}"))?;

        state.data = norm;
        state.sig = self.current_sig();
        state.loaded = true;
        state.error = None;
        Ok(())
    }

    pub fn view(&self) -> Value {
        let mut state = self.inner.lock().unwrap();
        match self.ensure_locked(&mut state) {
            Ok(data) => {
                let mcps: Vec<Value> = data["mcp_servers"]
                    .as_array()
                    .unwrap_or(&Vec::new())
                    .iter()
                    .filter_map(|v| v.as_object().map(public_entry))
                    .collect();
                let skills: Vec<Value> = data["skills"]
                    .as_array()
                    .unwrap_or(&Vec::new())
                    .iter()
                    .filter_map(|v| v.as_object().map(public_entry))
                    .collect();
                json!({
                    "path": self.path_string(),
                    "version": data["version"],
                    "mcp_servers": mcps,
                    "skills": skills,
                    "error": Value::Null,
                })
            }
            Err(e) => json!({
                "path": self.path_string(),
                "version": 1,
                "mcp_servers": [],
                "skills": [],
                "error": e,
            }),
        }
    }

    pub fn add(&self, kind: &str, item: &Value) -> Result<Value, String> {
        let section = section_for(kind)?;
        let entry = normalize_entry(kind, item)?;
        let name = entry.get("name").and_then(|v| v.as_str()).unwrap().to_string();

        let mut state = self.inner.lock().unwrap();
        let mut data = self.ensure_locked(&mut state)?;
        let arr = data[section].as_array_mut().unwrap();
        if arr
            .iter()
            .any(|e| e.get("name").and_then(|v| v.as_str()) == Some(name.as_str()))
        {
            return Err(format!("{section} 里已经有 {name} 了"));
        }
        arr.push(Value::Object(entry.clone()));
        self.write_locked(&mut state, data)?;
        Ok(public_entry(&entry))
    }

    pub fn update(&self, kind: &str, name: &str, changes: &Value) -> Result<Value, String> {
        let section = section_for(kind)?;
        let changes_obj = changes
            .as_object()
            .ok_or_else(|| "修改内容要是 JSON 对象".to_string())?;

        let mut state = self.inner.lock().unwrap();
        let mut data = self.ensure_locked(&mut state)?;
        let arr = data[section].as_array_mut().unwrap();
        let idx = arr
            .iter()
            .position(|e| e.get("name").and_then(|v| v.as_str()) == Some(name))
            .ok_or_else(|| format!("没有这个 {kind}：{name}"))?;
        let current = arr[idx].as_object().unwrap().clone();
        let mut merged = current.clone();
        for (k, v) in changes_obj {
            if k == "name" || k == "type" {
                if current.get(k) != Some(v) {
                    return Err(format!("{k} 不能改；删掉再添加一个新的"));
                }
                continue;
            }
            if v.is_null() || v.as_str() == Some("") {
                merged.remove(k);
            } else {
                merged.insert(k.clone(), v.clone());
            }
        }
        let rebuilt = normalize_entry(kind, &Value::Object(merged))?;
        arr[idx] = Value::Object(rebuilt.clone());
        self.write_locked(&mut state, data)?;
        Ok(public_entry(&rebuilt))
    }

    pub fn remove(&self, kind: &str, name: &str) -> Result<(), String> {
        let section = section_for(kind)?;
        let mut state = self.inner.lock().unwrap();
        let mut data = self.ensure_locked(&mut state)?;
        let arr = data[section].as_array_mut().unwrap();
        let before = arr.len();
        arr.retain(|e| e.get("name").and_then(|v| v.as_str()) != Some(name));
        if arr.len() == before {
            return Err(format!("没有这个 {kind}：{name}"));
        }
        self.write_locked(&mut state, data)?;
        Ok(())
    }

    pub fn enabled(&self, kind: &str, name: &str) -> Result<Value, String> {
        let section = section_for(kind)?;
        let mut state = self.inner.lock().unwrap();
        let data = self.ensure_locked(&mut state)?;
        let arr = data[section].as_array().ok_or_else(|| format!("没有这个 {kind}：{name}"))?;
        let entry = arr
            .iter()
            .find(|e| e.get("name").and_then(|v| v.as_str()) == Some(name))
            .ok_or_else(|| format!("没有这个 {kind}：{name}"))?;
        if !entry.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true) {
            return Err(format!("{kind}「{name}」已禁用"));
        }
        Ok(entry.clone())
    }
}
