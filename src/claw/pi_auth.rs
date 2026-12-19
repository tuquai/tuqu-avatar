//! Pi provider authentication: subscriptions Pi signs in to itself (`openai-codex`, `anthropic`,
//! `github-copilot`, ...) and API keys from settings, the environment or Pi's auth store.
//! Every provider is described by `PI_PROVIDERS`.
//!
//! Responsibilities:
//! - Inspect credential readiness without ever returning or logging raw secrets.
//! - Drive Pi 1.7.0's native `pi auth login <provider>` (browser or `--no-browser` device code)
//!   inside a POSIX PTY, capturing the authorize URL or device code and supporting manual
//!   redirect URL / authorization code submission.
//! - Drive `pi auth logout <provider>` and `pi auth check --provider <p> --json`.
//! - Validate API key readiness (local Pi check + optional remote `/models` probe).
//! - Redact tokens, API keys, JWTs, and OAuth authorization codes from errors and logs.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{CStr, c_char, c_int};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;

use crate::data::settings::{
    PI_PROVIDERS, PiProviderSpec, SettingsData, SettingsStore, mask_secret, pi_provider_spec,
};

const DEFAULT_LOGIN_BOOT_WAIT: Duration = Duration::from_secs(6);
const DEFAULT_SUBMIT_WAIT: Duration = Duration::from_secs(12);
const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_LOGOUT_TIMEOUT: Duration = Duration::from_secs(15);

unsafe extern "C" {
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname_r(fd: c_int, buf: *mut c_char, buflen: usize) -> c_int;
}

/// Location of the project-local Pi CLI relative to the source tree (see `scripts/install-pi.sh`).
const PROJECT_PI_BIN: &str = "tools/pi/node_modules/.bin/pi";

/// Resolve the Pi CLI executable path: `PI_BIN` if set, otherwise the project-local install in
/// `tools/pi`. Never falls back to a global `pi`, which may be an incompatible version.
pub fn resolve_pi_bin() -> PathBuf {
    if let Some(bin) = env::var_os("PI_BIN").filter(|v| !v.is_empty()) {
        return PathBuf::from(bin);
    }
    let from_exe = env::current_exe()
        .ok()
        .and_then(|exe| find_project_pi_bin(&exe));
    // Fall back to the source tree this binary was built from; if Pi is not installed there,
    // spawning fails with this path in the error, which points at the missing install.
    from_exe.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(PROJECT_PI_BIN))
}

/// Walk up from `start` (typically the running executable) to the first ancestor that holds an
/// installed project-local Pi CLI.
pub fn find_project_pi_bin(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|dir| dir.join(PROJECT_PI_BIN))
        .find(|bin| bin.is_file())
}

/// Resolve the default shared Pi agent directory for settings-driven host turns and auth.
/// Priority: `PI_HOME` -> `PI_CODING_AGENT_DIR` -> `<repo_root>/data/pi/agent`.
pub fn resolve_pi_agent_dir(repo_root: &Path) -> PathBuf {
    env::var_os("PI_HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("data").join("pi").join("agent"))
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

/// Strip ANSI escape sequences and carriage returns from PTY output.
pub fn strip_ansi(raw: &str) -> String {
    static ANSI_RE: OnceLock<Regex> = OnceLock::new();
    let re = ANSI_RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]")
            .unwrap()
    });
    re.replace_all(raw, "").replace('\r', "")
}

/// Redact known secrets and common credential patterns (API keys, Bearer tokens, JWTs, OAuth codes).
pub fn redact_secrets(input: &str, known_secrets: &[&str]) -> String {
    let mut out = input.to_string();
    for secret in known_secrets {
        let trimmed = secret.trim();
        if trimmed.len() >= 4 {
            out = out.replace(trimmed, "[REDACTED]");
        }
    }

    static BEARER_RE: OnceLock<Regex> = OnceLock::new();
    static SK_RE: OnceLock<Regex> = OnceLock::new();
    static JWT_RE: OnceLock<Regex> = OnceLock::new();
    static QUERY_SECRET_RE: OnceLock<Regex> = OnceLock::new();
    static JSON_SECRET_RE: OnceLock<Regex> = OnceLock::new();

    let bearer = BEARER_RE
        .get_or_init(|| Regex::new(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]{8,}").unwrap());
    out = bearer.replace_all(&out, "${1}[REDACTED]").into_owned();

    let sk = SK_RE.get_or_init(|| Regex::new(r"\bsk-[A-Za-z0-9_-]{8,}").unwrap());
    out = sk.replace_all(&out, "sk-[REDACTED]").into_owned();

    let jwt = JWT_RE.get_or_init(|| {
        Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}").unwrap()
    });
    out = jwt.replace_all(&out, "[REDACTED_JWT]").into_owned();

    let query_secret = QUERY_SECRET_RE.get_or_init(|| {
        Regex::new(r"(?i)([?&](?:code|access_token|refresh_token|id_token|api_key|apikey)=)[^&\s\x22'#]+")
            .unwrap()
    });
    out = query_secret.replace_all(&out, "${1}[REDACTED]").into_owned();

    let json_secret = JSON_SECRET_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)("(?:access|refresh|apiKey|api_key|key|access_token|refresh_token|id_token|token)"\s*:\s*")[^"]+(")"#,
        )
        .unwrap()
    });
    out = json_secret.replace_all(&out, "${1}[REDACTED]${2}").into_owned();
    out
}

/// Parsed non-sensitive view of a single provider entry in Pi's `auth.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredCredentialSummary {
    Missing,
    Invalid(String),
    ApiKey {
        masked: String,
    },
    OAuth {
        account_id_masked: String,
        expires_at: i64,
        expired: bool,
        has_refresh: bool,
    },
}

/// Collect raw secret strings stored in `auth.json` + settings so we can scrub them from errors/logs.
pub fn collect_known_secrets(agent_dir: &Path, settings: &SettingsStore) -> Vec<String> {
    let mut secrets = Vec::new();
    let data = settings.load();
    for v in data.keys.values() {
        if !v.trim().is_empty() {
            secrets.push(v.clone());
        }
    }
    let env_names = PI_PROVIDERS.iter().map(|spec| spec.env).filter(|env| !env.is_empty());
    for env_name in env_names.chain(["OPENAI_API_KEY"]) {
        if let Ok(v) = env::var(env_name) {
            if !v.trim().is_empty() {
                secrets.push(v);
            }
        }
    }
    let auth_path = agent_dir.join("auth.json");
    if let Ok(raw) = fs::read_to_string(&auth_path) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) {
            for entry in map.values() {
                if let Some(obj) = entry.as_object() {
                    for field in ["access", "refresh", "key", "apiKey"] {
                        if let Some(s) = obj.get(field).and_then(Value::as_str) {
                            if !s.trim().is_empty() {
                                secrets.push(s.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    secrets
}

/// Inspect `<agent_dir>/auth.json` for `provider` without returning any secret tokens.
pub fn inspect_auth_file(agent_dir: &Path, provider: &str) -> StoredCredentialSummary {
    let auth_path = agent_dir.join("auth.json");
    let raw = match fs::read_to_string(&auth_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return StoredCredentialSummary::Missing;
        }
        Err(e) => {
            return StoredCredentialSummary::Invalid(format!("无法读取 auth.json：{e}"));
        }
    };
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return StoredCredentialSummary::Missing;
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => {
            return StoredCredentialSummary::Invalid("Pi 凭据文件 auth.json 不是合法 JSON".into());
        }
    };
    let Some(root) = parsed.as_object() else {
        return StoredCredentialSummary::Invalid("Pi 凭据文件 auth.json 顶层必须是对象".into());
    };
    let Some(entry) = root.get(provider) else {
        return StoredCredentialSummary::Missing;
    };
    let Some(obj) = entry.as_object() else {
        return StoredCredentialSummary::Invalid(format!("auth.json 中 {provider} 凭据格式无效"));
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "oauth" => {
            let access = obj.get("access").and_then(Value::as_str).unwrap_or("").trim();
            let refresh = obj.get("refresh").and_then(Value::as_str).unwrap_or("").trim();
            let expires = obj.get("expires").and_then(Value::as_f64);
            if access.is_empty() || expires.is_none_or(|v| !v.is_finite()) {
                return StoredCredentialSummary::Invalid(format!(
                    "auth.json 中 {provider} OAuth 凭据缺少必要字段，请重新登录"
                ));
            }
            let expires_at = expires.unwrap() as i64;
            let account_id = obj
                .get("accountId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            StoredCredentialSummary::OAuth {
                account_id_masked: if account_id.is_empty() {
                    String::new()
                } else {
                    mask_secret(account_id)
                },
                expires_at,
                expired: expires_at <= now_epoch_ms(),
                has_refresh: !refresh.is_empty(),
            }
        }
        "api_key" => {
            let key = obj.get("key").and_then(Value::as_str).unwrap_or("").trim();
            if key.is_empty() {
                return StoredCredentialSummary::Missing;
            }
            StoredCredentialSummary::ApiKey {
                masked: mask_secret(key),
            }
        }
        _ => StoredCredentialSummary::Invalid(format!(
            "auth.json 中 {provider} 凭据类型不受支持"
        )),
    }
}

/// Sync custom DeepSeek `base_url` (only when customized via settings or `DEEPSEEK_BASE_URL`)
/// into `<agent_dir>/models.json` while preserving other providers and never writing secrets.
pub fn sync_deepseek_models_override(agent_dir: &Path, settings: &SettingsStore) -> Result<(), String> {
    let data = settings.load();
    let custom_url = data
        .base_urls
        .get("deepseek")
        .cloned()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| env::var("DEEPSEEK_BASE_URL").ok().filter(|v| !v.trim().is_empty()))
        .map(|u| u.trim().trim_end_matches('/').to_string());

    let is_default = custom_url.as_deref().is_none_or(|u| {
        u.eq_ignore_ascii_case("https://api.deepseek.com")
            || u.eq_ignore_ascii_case("https://api.deepseek.com/v1")
    });

    let models_path = agent_dir.join("models.json");
    let mut root: Value = if models_path.is_file() {
        let raw = fs::read_to_string(&models_path)
            .map_err(|e| format!("读取 models.json 失败：{e}"))?;
        serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .unwrap_or_else(|_| json!({ "providers": {} }))
    } else if is_default {
        return Ok(());
    } else {
        json!({ "providers": {} })
    };

    let Some(root_obj) = root.as_object_mut() else {
        return Ok(());
    };

    if is_default {
        // Remove previously managed deepseek override if it only contained baseUrl.
        let mut changed = false;
        if let Some(providers) = root_obj.get_mut("providers").and_then(Value::as_object_mut) {
            if let Some(ds) = providers.get("deepseek").and_then(Value::as_object) {
                if ds.len() == 1 && ds.contains_key("baseUrl") {
                    providers.remove("deepseek");
                    changed = true;
                }
            }
        }
        if changed {
            write_json_atomic(&models_path, &root)?;
        }
        return Ok(());
    }

    let custom = custom_url.unwrap();
    ensure_private_dir(agent_dir).map_err(|e| format!("创建 Pi 目录失败：{e}"))?;
    let providers = root_obj
        .entry("providers".to_string())
        .or_insert_with(|| json!({}));
    if !providers.is_object() {
        *providers = json!({});
    }
    let ds_entry = providers
        .as_object_mut()
        .unwrap()
        .entry("deepseek".to_string())
        .or_insert_with(|| json!({}));
    if !ds_entry.is_object() {
        *ds_entry = json!({});
    }
    let current = ds_entry
        .as_object()
        .and_then(|o| o.get("baseUrl"))
        .and_then(Value::as_str);
    if current != Some(custom.as_str()) {
        ds_entry
            .as_object_mut()
            .unwrap()
            .insert("baseUrl".to_string(), Value::String(custom));
        write_json_atomic(&models_path, &root)?;
    }
    Ok(())
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    let content = serde_json::to_string_pretty(value)
        .map_err(|e| format!("序列化 JSON 失败：{e}"))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("写入临时文件失败：{e}"))?;
    file.write_all(content.as_bytes())
        .map_err(|e| format!("写入文件失败：{e}"))?;
    file.flush().ok();
    drop(file);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("替换文件失败：{e}")
    })
}

/// How `pi auth login` signs in: a browser on this machine, or a link and code for any browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMethod {
    Browser,
    DeviceCode,
}

impl LoginMethod {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("browser") => Ok(Self::Browser),
            Some("device_code") | Some("device-code") | Some("no_browser") | Some("no-browser") => {
                Ok(Self::DeviceCode)
            }
            Some(other) => Err(format!(
                "不支持的登录方式：{other}（可选 browser 或 device_code）"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::DeviceCode => "device_code",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoginSnapshot {
    pub id: Option<String>,
    pub provider: String,
    pub state: String, // "idle" | "pending" | "succeeded" | "failed" | "cancelled"
    pub method: String,
    pub auth_url: Option<String>,
    pub verification_uri: Option<String>,
    pub user_code: Option<String>,
    pub instructions: Option<String>,
    pub error: Option<String>,
    pub updated_at_ms: i64,
}

impl Default for LoginSnapshot {
    fn default() -> Self {
        Self {
            id: None,
            provider: "openai-codex".to_string(),
            state: "idle".to_string(),
            method: "browser".to_string(),
            auth_url: None,
            verification_uri: None,
            user_code: None,
            instructions: None,
            error: None,
            updated_at_ms: 0,
        }
    }
}

impl LoginSnapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "provider": self.provider,
            "state": self.state,
            "method": self.method,
            "auth_url": self.auth_url,
            "verification_uri": self.verification_uri,
            "user_code": self.user_code,
            "instructions": self.instructions,
            "error": self.error,
            "updated_at_ms": self.updated_at_ms,
        })
    }
}

struct ActiveLoginProcess {
    id: String,
    writer: Arc<Mutex<Option<File>>>,
    cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

#[derive(Default)]
struct AuthRuntimeState {
    login: LoginSnapshot,
    active: Option<ActiveLoginProcess>,
    provider_errors: BTreeMap<String, String>,
    on_auth_changed: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Manages Pi provider authentication status, DeepSeek key verification, and OpenAI
/// subscription OAuth login/logout backed by Pi's CLI and `auth.json`.
pub struct PiAuthManager {
    agent_dir: PathBuf,
    settings: Arc<SettingsStore>,
    pi_bin: Mutex<PathBuf>,
    auth_generation: Arc<AtomicU64>,
    state: Arc<Mutex<AuthRuntimeState>>,
    login_notify: Arc<Notify>,
    op_lock: AsyncMutex<()>,
}

impl PiAuthManager {
    pub fn new(agent_dir: PathBuf, settings: Arc<SettingsStore>) -> Self {
        Self::with_pi_bin(agent_dir, settings, resolve_pi_bin())
    }

    pub fn with_pi_bin(agent_dir: PathBuf, settings: Arc<SettingsStore>, pi_bin: PathBuf) -> Self {
        Self {
            agent_dir,
            settings,
            pi_bin: Mutex::new(pi_bin),
            auth_generation: Arc::new(AtomicU64::new(0)),
            state: Arc::new(Mutex::new(AuthRuntimeState::default())),
            login_notify: Arc::new(Notify::new()),
            op_lock: AsyncMutex::new(()),
        }
    }

    /// Monotonically increasing counter bumped whenever OAuth login succeeds or logout completes.
    pub fn auth_generation(&self) -> u64 {
        self.auth_generation.load(Ordering::Acquire)
    }

    pub fn bump_auth_generation(&self) {
        self.auth_generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    pub fn pi_bin(&self) -> PathBuf {
        self.pi_bin.lock().unwrap().clone()
    }

    pub fn set_pi_bin(&self, pi_bin: PathBuf) {
        *self.pi_bin.lock().unwrap() = pi_bin;
    }

    /// Register a callback invoked whenever OAuth login succeeds or logout completes
    /// (used to recycle live Pi role processes so the next turn uses new credentials).
    pub fn set_on_auth_changed(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        self.state.lock().unwrap().on_auth_changed = Some(cb);
    }

    /// Clear cached verification error for `provider` (e.g. after saving a new API key).
    pub fn clear_provider_error(&self, provider: &str) {
        self.state.lock().unwrap().provider_errors.remove(provider);
    }

    /// Record a redacted failure hint for `provider`.
    pub fn record_provider_error(&self, provider: &str, raw_error: &str) {
        let redacted = self.redact(raw_error);
        self.state
            .lock()
            .unwrap()
            .provider_errors
            .insert(provider.to_string(), redacted);
    }

    pub fn redact(&self, text: &str) -> String {
        let secrets = collect_known_secrets(&self.agent_dir, &self.settings);
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        redact_secrets(text, &refs)
    }

    /// Fast, non-sensitive auth status snapshot for `GET /api/settings`, `GET /api/settings/pi/auth`,
    /// and `GET /api/console/status`. Never returns raw keys or OAuth tokens.
    pub fn status_json(&self) -> Value {
        let settings_data = self.settings.load();
        let active_provider = settings_data.pi.provider.clone();

        let (login_snap, errors) = {
            let guard = self.state.lock().unwrap();
            (guard.login.clone(), guard.provider_errors.clone())
        };

        let mut providers = serde_json::Map::new();
        for spec in PI_PROVIDERS {
            let err = errors.get(spec.id).map(String::as_str);
            let status = match spec.auth_type {
                "subscription" => self.subscription_status(spec, &settings_data, &login_snap, err),
                "local" => {
                    let catalog = self.local_models();
                    let selected = catalog.iter().find(|(id, _)| id == &settings_data.pi.model);
                    let ready =
                        !catalog.is_empty() && (active_provider != spec.id || selected.is_some());
                    json!({
                        "provider": spec.id, "auth_type": "local",
                        "models": catalog.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                        "vision": active_provider == spec.id && selected.is_some_and(|(_, sees)| *sees),
                        "ready": ready, "status": if ready { "ready" } else { "not_ready" },
                        "message": if ready { "已配置本地模型，无需登录。" } else { LOCAL_MODEL_MISSING },
                    })
                }
                _ => self.key_status(spec, &settings_data, err),
            };
            providers.insert(spec.id.to_string(), status);
        }
        let (active_ready, active_message) = match providers.get(&active_provider) {
            Some(st) => (
                st["ready"].as_bool().unwrap_or(false),
                st["message"].as_str().unwrap_or("").to_string(),
            ),
            None => (false, format!("不支持的 Pi 供应商：{active_provider}")),
        };

        json!({
            "active_provider": active_provider,
            "active_ready": active_ready,
            "active_message": active_message,
            "providers": providers,
            "login": login_snap.to_json(),
        })
    }

    /// Expose only model IDs and image support. Pi owns the endpoint, headers and credentials.
    fn local_models(&self) -> Vec<(String, bool)> {
        let Ok(raw) = fs::read_to_string(self.agent_dir.join("models.json")) else {
            return Vec::new();
        };
        let Ok(config) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
            return Vec::new();
        };
        let local = &config["providers"]["local"];
        let Some(url) = local["baseUrl"]
            .as_str()
            .and_then(|s| url::Url::parse(s).ok())
        else {
            return Vec::new();
        };
        if !matches!(url.scheme(), "http" | "https")
            || !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            || local["api"] != "openai-completions"
            || local["apiKey"]
                .as_str()
                .is_none_or(|key| key.trim().is_empty())
        {
            return Vec::new();
        }
        local["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| {
                let id = model["id"].as_str()?;
                if id.is_empty() || id.chars().count() > 100 || id.contains(char::is_whitespace) {
                    return None;
                }
                let vision = model["input"]
                    .as_array()
                    .is_some_and(|types| types.iter().any(|t| t == "image"));
                Some((id.to_owned(), vision))
            })
            .collect()
    }

    pub fn model_has_vision(&self, spec: &PiProviderSpec, model: &str) -> bool {
        if spec.auth_type == "local" {
            self.local_models()
                .iter()
                .any(|(id, sees)| id == model && *sees)
        } else {
            spec.vision
        }
    }

    /// The provider's key from settings or its environment variable, if any.
    fn provider_key(&self, spec: &PiProviderSpec, settings_data: &SettingsData) -> String {
        if spec.key.is_empty() {
            return String::new();
        }
        self.settings.key(spec.key, Some(settings_data))
    }

    /// Verify readiness before spawning a host Pi role process.
    /// Returns a clear, redacted user-facing error if credentials are missing or invalid.
    pub fn ensure_provider_ready(&self, provider: &str) -> Result<(), String> {
        let spec = spec_of(provider)?;
        let settings_data = self.settings.load();
        if spec.auth_type == "local" {
            return self
                .local_models()
                .iter()
                .any(|(id, _)| id == &settings_data.pi.model)
                .then_some(())
                .ok_or_else(|| LOCAL_MODEL_MISSING.to_string());
        }
        let has_key = !self.provider_key(spec, &settings_data).trim().is_empty();
        let stored = inspect_auth_file(&self.agent_dir, spec.id);
        if spec.auth_type == "subscription" {
            return match stored {
                StoredCredentialSummary::OAuth {
                    expired: true,
                    has_refresh: false,
                    ..
                } if !has_key => Err(format!(
                    "{} 订阅登录已过期，请在设置中重新完成 Pi 订阅登录。",
                    spec.brand
                )),
                StoredCredentialSummary::OAuth { .. } | StoredCredentialSummary::ApiKey { .. } => Ok(()),
                _ if has_key => Ok(()),
                StoredCredentialSummary::Invalid(reason) => Err(reason),
                StoredCredentialSummary::Missing => Err(format!(
                    "{} 订阅未登录：请先在设置中通过 Pi 订阅登录完成授权。",
                    spec.brand
                )),
            };
        }
        if has_key {
            return Ok(());
        }
        match stored {
            StoredCredentialSummary::ApiKey { .. } => Ok(()),
            StoredCredentialSummary::Invalid(reason) => Err(reason),
            StoredCredentialSummary::Missing | StoredCredentialSummary::OAuth { .. } => Err(format!(
                "{brand} 未认证：请先在设置中填写 {brand} API Key 或配置 {env} 环境变量。",
                brand = spec.brand,
                env = spec.env
            )),
        }
    }

    fn key_status(
        &self,
        spec: &PiProviderSpec,
        settings_data: &SettingsData,
        last_error: Option<&str>,
    ) -> Value {
        let own = settings_data
            .keys
            .get(spec.key)
            .map(String::as_str)
            .unwrap_or("");
        let resolved = self.provider_key(spec, settings_data);
        let brand = spec.brand;

        let (ready, status, source, masked, default_msg) = if !own.trim().is_empty() {
            (
                true,
                "ready",
                "settings",
                mask_secret(own),
                format!("已配置 {brand} API Key（来自设置）"),
            )
        } else if !resolved.trim().is_empty() {
            (
                true,
                "ready",
                "env",
                mask_secret(&resolved),
                format!("已配置 {brand} API Key（来自环境变量 {}）", spec.env),
            )
        } else {
            match inspect_auth_file(&self.agent_dir, spec.id) {
                StoredCredentialSummary::ApiKey { masked } => (
                    true,
                    "ready",
                    "pi_auth",
                    masked,
                    format!("已配置 {brand} API Key（来自 Pi 凭据）"),
                ),
                StoredCredentialSummary::Invalid(reason) => {
                    (false, "invalid", "", String::new(), reason)
                }
                StoredCredentialSummary::Missing | StoredCredentialSummary::OAuth { .. } => (
                    false,
                    "not_ready",
                    "",
                    String::new(),
                    format!("未配置 {brand} API Key，请先填写 API Key 或设置 {}。", spec.env),
                ),
            }
        };

        let (final_status, final_ready, message) = match last_error {
            Some(err) if !err.trim().is_empty() && ready => ("invalid", false, err.to_string()),
            Some(err) if !err.trim().is_empty() => (status, false, err.to_string()),
            _ => (status, ready, default_msg),
        };

        json!({
            "provider": spec.id,
            "auth_type": "api_key",
            "status": final_status,
            "ready": final_ready,
            "source": source,
            "masked": masked,
            "message": message,
            "error": last_error,
        })
    }

    fn subscription_status(
        &self,
        spec: &PiProviderSpec,
        settings_data: &SettingsData,
        login: &LoginSnapshot,
        last_error: Option<&str>,
    ) -> Value {
        let sub = format!("{} 订阅", spec.brand);
        let own_login = login.provider == spec.id;
        let is_logging_in = own_login && login.state == "pending";
        let effective_error = last_error.or_else(|| {
            if own_login && login.state == "failed" {
                login.error.as_deref()
            } else {
                None
            }
        });
        let status = |status: &str, ready: bool, account: &str, expires: Value, expired: bool, msg: &str, err: Option<&str>| {
            json!({
                "provider": spec.id,
                "auth_type": "subscription",
                "status": status,
                "ready": ready,
                "source": if account.is_empty() && !ready { "" } else { "pi_auth" },
                "account_id": account,
                "expires_at": expires,
                "expired": expired,
                "message": msg,
                "error": err,
            })
        };

        match inspect_auth_file(&self.agent_dir, spec.id) {
            StoredCredentialSummary::OAuth {
                account_id_masked,
                expires_at,
                expired,
                has_refresh,
            } => {
                let expires = json!(expires_at);
                if expired && !has_refresh {
                    let fallback = format!("{sub}登录已过期，请重新完成订阅登录。");
                    let msg = effective_error.unwrap_or(&fallback);
                    status("expired", false, &account_id_masked, expires, true, msg, effective_error)
                } else if let Some(err) = last_error.filter(|e| !e.trim().is_empty()) {
                    status("invalid", false, &account_id_masked, expires, expired, err, Some(err))
                } else {
                    let msg = if expired {
                        format!("已通过 Pi {sub}登录（令牌到期后将自动刷新）")
                    } else {
                        format!("已通过 Pi {sub}登录")
                    };
                    let st = if is_logging_in { "logging_in" } else { "ready" };
                    status(st, true, &account_id_masked, expires, expired, &msg, None)
                }
            }
            StoredCredentialSummary::Invalid(reason) => {
                let msg = effective_error.unwrap_or(&reason);
                status("invalid", false, "", Value::Null, false, msg, Some(msg))
            }
            StoredCredentialSummary::Missing | StoredCredentialSummary::ApiKey { .. } => {
                // a provider that also takes a key is ready with one
                if !spec.key.is_empty() && !is_logging_in {
                    let by_key = self.key_status(spec, settings_data, last_error);
                    if by_key["ready"] == true || by_key["source"] == "pi_auth" {
                        return by_key;
                    }
                }
                let st = if is_logging_in {
                    "logging_in"
                } else if effective_error.is_some() {
                    "invalid"
                } else {
                    "not_ready"
                };
                let msg = if is_logging_in {
                    format!("正在进行 {sub}登录，请在浏览器完成授权。")
                } else if let Some(err) = effective_error {
                    err.to_string()
                } else if spec.key.is_empty() {
                    format!("尚未登录 {sub}，请通过 Pi 订阅登录完成授权。")
                } else {
                    format!(
                        "尚未登录 {sub}，请通过 Pi 订阅登录完成授权，或填写 {} API Key。",
                        spec.brand
                    )
                };
                status(st, false, "", Value::Null, false, &msg, effective_error)
            }
        }
    }

    /// Start Pi's subscription OAuth flow (`pi auth login <provider> [--no-browser]`)
    /// inside a POSIX PTY so interactive sign-in works from the HTTP backend.
    pub async fn start_login(&self, provider: &str, method: LoginMethod) -> Result<Value, String> {
        let spec = spec_of(provider)?;
        if spec.auth_type != "subscription" {
            return Err(format!("{} 不用登录，填写 API key 即可。", spec.name));
        }
        let provider = spec.id;
        let sub = format!("{} 订阅", spec.brand);
        let _guard = self.op_lock.lock().await;
        self.cancel_active_locked();
        ensure_private_dir(&self.agent_dir)
            .map_err(|e| format!("无法创建 Pi 凭据目录：{e}"))?;

        let (master, slave) = open_pty().map_err(|e| format!("无法初始化登录终端：{e}"))?;
        let slave_in = slave
            .try_clone()
            .map_err(|e| format!("复制终端 stdin 失败：{e}"))?;
        let slave_out = slave
            .try_clone()
            .map_err(|e| format!("复制终端 stdout 失败：{e}"))?;
        let slave_err = slave;

        let pi_bin = self.pi_bin();
        let mut cmd = Command::new(&pi_bin);
        cmd.arg("--agent-dir")
            .arg(&self.agent_dir)
            .arg("auth")
            .arg("login")
            .arg(provider);
        if method == LoginMethod::DeviceCode {
            cmd.arg("--no-browser");
        }
        cmd.stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err))
            .env("PI_CODING_AGENT_DIR", &self.agent_dir)
            .env("PI_TELEMETRY", "0")
            .env("PI_SKIP_VERSION_CHECK", "1")
            .env_remove("PI_OFFLINE")
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "本机还没有安装 Pi（{}）。请在项目目录运行 scripts/install-pi.sh（需要 Node.js 22.19 以上），然后重试登录",
                    pi_bin.display()
                )
            } else {
                format!("无法启动 Pi 订阅登录（{}）：{e}", pi_bin.display())
            };
            self.record_provider_error(provider, &msg);
            msg
        })?;

        let master_reader = master
            .try_clone()
            .map_err(|e| format!("复制终端读句柄失败：{e}"))?;
        let writer = Arc::new(Mutex::new(Some(master)));
        let login_id = Uuid::new_v4().to_string();
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();

        {
            let mut st = self.state.lock().unwrap();
            st.provider_errors.remove(provider);
            st.login = LoginSnapshot {
                id: Some(login_id.clone()),
                provider: provider.to_string(),
                state: "pending".to_string(),
                method: method.as_str().to_string(),
                auth_url: None,
                verification_uri: None,
                user_code: None,
                instructions: None,
                error: None,
                updated_at_ms: now_epoch_ms(),
            };
            st.active = Some(ActiveLoginProcess {
                id: login_id.clone(),
                writer: Arc::clone(&writer),
                cancel_tx: Some(cancel_tx),
            });
        }

        let transcript = Arc::new(Mutex::new(String::new()));
        let reader_transcript = Arc::clone(&transcript);
        let reader_state = Arc::clone(&self.state);
        let reader_notify = Arc::clone(&self.login_notify);
        let reader_login_id = login_id.clone();
        let reader_writer = Arc::clone(&writer);

        tokio::task::spawn_blocking(move || {
            let mut f = master_reader;
            let mut buf = [0u8; 4096];
            let mut answered = 0;
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        let clean = strip_ansi(&chunk);
                        let full = {
                            let mut t = reader_transcript.lock().unwrap();
                            t.push_str(&clean);
                            if t.len() > 32 * 1024 {
                                let mut drain = t.len() - 32 * 1024;
                                while !t.is_char_boundary(drain) {
                                    drain += 1;
                                }
                                t.drain(..drain);
                            }
                            t.clone()
                        };
                        // questions Pi asks before it shows a link, answered with their defaults
                        while let Some(answer) = auto_answer(&full, answered) {
                            answered += 1;
                            if let Some(w) = reader_writer.lock().unwrap().as_mut() {
                                let _ = w.write_all(answer.as_bytes()).and_then(|()| w.flush());
                            }
                        }
                        update_login_snapshot_from_output(&reader_state, &reader_login_id, &full);
                        reader_notify.notify_waiters();
                    }
                    // On Linux, the PTY master returns EIO once the slave side closes.
                    Err(_) => break,
                }
            }
        });

        let watcher_state = Arc::clone(&self.state);
        let watcher_notify = Arc::clone(&self.login_notify);
        let watcher_transcript = Arc::clone(&transcript);
        let watcher_agent_dir = self.agent_dir.clone();
        let watcher_settings = Arc::clone(&self.settings);
        let watcher_writer = Arc::clone(&writer);
        let watcher_gen = Arc::clone(&self.auth_generation);
        let watcher_id = login_id.clone();
        let watcher_sub = sub.clone();

        tokio::spawn(async move {
            let sub = watcher_sub;
            let cancelled;
            let exit_status = tokio::select! {
                _ = &mut cancel_rx => {
                    cancelled = true;
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    None
                }
                res = child.wait() => {
                    cancelled = false;
                    res.ok()
                }
            };
            // Close PTY master writer to terminate reader task if still blocked.
            watcher_writer.lock().unwrap().take();

            let raw_output = watcher_transcript.lock().unwrap().clone();
            let secrets = collect_known_secrets(&watcher_agent_dir, &watcher_settings);
            let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();

            let callback = {
                let mut st = watcher_state.lock().unwrap();
                if st.active.as_ref().map(|a| a.id.as_str()) == Some(watcher_id.as_str()) {
                    st.active = None;
                }
                let mut fire_cb = None;
                if st.login.id.as_deref() == Some(watcher_id.as_str()) {
                    if cancelled {
                        st.login.state = "cancelled".to_string();
                        st.login.error = Some(format!("已取消 {sub}登录。"));
                        st.login.updated_at_ms = now_epoch_ms();
                    } else if exit_status.is_some_and(|s| s.success()) {
                        match inspect_auth_file(&watcher_agent_dir, provider) {
                            StoredCredentialSummary::OAuth { .. }
                            | StoredCredentialSummary::ApiKey { .. } => {
                                st.login.state = "succeeded".to_string();
                                st.login.error = None;
                                st.login.updated_at_ms = now_epoch_ms();
                                st.provider_errors.remove(provider);
                                watcher_gen.fetch_add(1, Ordering::AcqRel);
                                fire_cb = st.on_auth_changed.clone();
                                tracing::info!(provider, "Pi subscription login succeeded");
                            }
                            _ => {
                                let msg = format!(
                                    "Pi 登录进程已退出，但未在 auth.json 中检测到 {sub}凭据。"
                                );
                                st.login.state = "failed".to_string();
                                st.login.error = Some(msg.clone());
                                st.login.updated_at_ms = now_epoch_ms();
                                st.provider_errors.insert(provider.to_string(), msg);
                            }
                        }
                    } else {
                        let detail = extract_login_error(&raw_output, &secret_refs);
                        let msg = if detail.is_empty() {
                            format!(
                                "{sub}登录失败（退出码 {:?}）。",
                                exit_status.and_then(|s| s.code())
                            )
                        } else {
                            format!("{sub}登录失败：{detail}")
                        };
                        st.login.state = "failed".to_string();
                        st.login.error = Some(msg.clone());
                        st.login.updated_at_ms = now_epoch_ms();
                        st.provider_errors.insert(provider.to_string(), msg.clone());
                        tracing::warn!(provider, error = %msg, "Pi subscription login failed");
                    }
                }
                fire_cb
            };
            if let Some(cb) = callback {
                cb();
            }
            watcher_notify.notify_waiters();
        });

        // Wait briefly until Pi prints the auth URL / device code, or finishes/fails early.
        let deadline = Instant::now() + DEFAULT_LOGIN_BOOT_WAIT;
        loop {
            let done = {
                let st = self.state.lock().unwrap();
                st.login.id.as_deref() != Some(login_id.as_str())
                    || st.login.state != "pending"
                    || st.login.auth_url.is_some()
                    || st.login.user_code.is_some()
            };
            if done || Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(remaining, self.login_notify.notified()).await;
        }

        let snap = self.state.lock().unwrap().login.clone();
        if snap.state == "failed" {
            return Err(snap.error.unwrap_or_else(|| format!("{sub}登录失败")));
        }
        Ok(self.status_json())
    }

    /// Submit a pasted redirect URL or authorization code to an active browser login session.
    /// Never logs `input`.
    pub async fn submit_login_input(&self, input: &str) -> Result<Value, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("请粘贴浏览器回调地址或授权码。".to_string());
        }
        if trimmed.contains('\n') || trimmed.contains('\r') {
            return Err("回调地址或授权码不能包含换行符。".to_string());
        }

        let (login_id, writer_arc) = {
            let st = self.state.lock().unwrap();
            let Some(active) = st.active.as_ref() else {
                return Err("当前没有进行中的订阅登录会话，请先点击开始登录。".to_string());
            };
            (active.id.clone(), Arc::clone(&active.writer))
        };

        let payload = format!("{trimmed}\n");
        let write_res = tokio::task::spawn_blocking(move || {
            let mut guard = writer_arc.lock().unwrap();
            let Some(file) = guard.as_mut() else {
                return Err("登录终端已关闭".to_string());
            };
            file.write_all(payload.as_bytes())
                .and_then(|()| file.flush())
                .map_err(|e| format!("发送授权码失败：{e}"))
        })
        .await
        .map_err(|e| format!("提交授权码失败：{e}"))?;
        write_res?;

        // Wait until the login process completes or fails (or timeout so UI can keep polling).
        let deadline = Instant::now() + DEFAULT_SUBMIT_WAIT;
        loop {
            let finished = {
                let st = self.state.lock().unwrap();
                st.login.id.as_deref() != Some(login_id.as_str()) || st.login.state != "pending"
            };
            if finished || Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(remaining, self.login_notify.notified()).await;
        }

        let snap = self.state.lock().unwrap().login.clone();
        if snap.state == "failed" {
            return Err(snap.error.unwrap_or_else(|| "订阅登录失败".to_string()));
        }
        Ok(self.status_json())
    }

    /// Cancel any in-progress subscription login flow.
    pub async fn cancel_login(&self) -> Value {
        let _guard = self.op_lock.lock().await;
        self.cancel_active_locked();
        self.status_json()
    }

    fn cancel_active_locked(&self) {
        let mut st = self.state.lock().unwrap();
        if let Some(mut active) = st.active.take() {
            if let Some(tx) = active.cancel_tx.take() {
                let _ = tx.send(());
            }
            active.writer.lock().unwrap().take();
            if st.login.state == "pending" {
                let brand = pi_provider_spec(&st.login.provider).map_or("", |s| s.brand);
                st.login.state = "cancelled".to_string();
                st.login.error = Some(format!("已取消 {brand} 订阅登录。"));
                st.login.updated_at_ms = now_epoch_ms();
            }
        }
    }

    /// Log out of a subscription via `pi auth logout <provider>`.
    pub async fn logout(&self, provider: &str) -> Result<Value, String> {
        let spec = spec_of(provider)?;
        if spec.auth_type != "subscription" {
            return Err(format!("{} 没有登录可退出，删除它的 API key 即可。", spec.name));
        }
        let provider = spec.id;
        let sub = format!("{} 订阅", spec.brand);
        let _guard = self.op_lock.lock().await;
        self.cancel_active_locked();

        let pi_bin = self.pi_bin();
        let output = tokio::time::timeout(
            DEFAULT_LOGOUT_TIMEOUT,
            Command::new(&pi_bin)
                .arg("--agent-dir")
                .arg(&self.agent_dir)
                .arg("auth")
                .arg("logout")
                .arg(provider)
                .env("PI_CODING_AGENT_DIR", &self.agent_dir)
                .env("PI_OFFLINE", "1")
                .env("PI_TELEMETRY", "0")
                .env("PI_SKIP_VERSION_CHECK", "1")
                .output(),
        )
        .await
        .map_err(|_| format!("退出 {sub}登录超时。"))?
        .map_err(|e| format!("无法执行 Pi 退出登录（{}）：{e}", pi_bin.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let combined = format!("{stderr}\n{stdout}");
            let redacted = self.redact(combined.trim());
            let msg = format!("退出 {sub}登录失败：{redacted}");
            self.record_provider_error(provider, &msg);
            return Err(msg);
        }

        let callback = {
            let mut st = self.state.lock().unwrap();
            st.provider_errors.remove(provider);
            st.login = LoginSnapshot::default();
            st.on_auth_changed.clone()
        };
        self.bump_auth_generation();
        if let Some(cb) = callback {
            cb();
        }
        tracing::info!(provider, "Pi subscription logged out");
        Ok(self.status_json())
    }

    /// Actively check/verify authentication for any Pi provider.
    /// Never returns or logs raw secrets.
    pub async fn check_provider(
        &self,
        provider: &str,
        key_override: Option<&str>,
        base_url_override: Option<&str>,
        refresh_oauth: bool,
        verify_remote: bool,
    ) -> Result<Value, String> {
        let spec = spec_of(provider)?;
        match spec.auth_type {
            "subscription" => self.check_subscription(spec, refresh_oauth).await,
            "local" => {
                let mut status = self.status_json();
                status["check"] = status["providers"][provider].clone();
                Ok(status)
            }
            _ => {
                self.check_key(spec, key_override, base_url_override, verify_remote)
                    .await
            }
        }
    }

    async fn check_subscription(&self, spec: &PiProviderSpec, refresh_oauth: bool) -> Result<Value, String> {
        let provider = spec.id;
        let sub = format!("{} 订阅", spec.brand);
        let key = self.provider_key(spec, &self.settings.load());
        let pi_bin = self.pi_bin();
        let mut cmd = Command::new(&pi_bin);
        cmd.arg("--agent-dir")
            .arg(&self.agent_dir)
            .arg("auth")
            .arg("check")
            .arg("--provider")
            .arg(provider)
            .arg("--json");
        if !refresh_oauth {
            cmd.arg("--no-refresh");
        }
        cmd.env("PI_CODING_AGENT_DIR", &self.agent_dir)
            .env("PI_TELEMETRY", "0")
            .env("PI_SKIP_VERSION_CHECK", "1");
        if !key.trim().is_empty() {
            cmd.env(spec.env, &key);
        }
        if !refresh_oauth {
            cmd.env("PI_OFFLINE", "1");
        } else {
            cmd.env_remove("PI_OFFLINE");
        }

        let output = tokio::time::timeout(DEFAULT_CHECK_TIMEOUT, cmd.output())
            .await
            .map_err(|_| {
                let msg = format!("检查 {sub}认证状态超时。");
                self.record_provider_error(provider, &msg);
                msg
            })?
            .map_err(|e| {
                let msg = format!("无法执行 Pi 认证检查（{}）：{e}", pi_bin.display());
                self.record_provider_error(provider, &msg);
                msg
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let parsed: Option<Value> = serde_json::from_str(&stdout).ok();

        if let Some(ref val) = parsed {
            let st = val.get("status").and_then(Value::as_str).unwrap_or("");
            let reason = val.get("reason").and_then(Value::as_str).unwrap_or("");
            if st == "ready" {
                self.clear_provider_error(provider);
                let mut result = self.status_json();
                result["check"] = json!({
                    "provider": provider,
                    "ready": true,
                    "status": "ready",
                    "auth_type": val.get("authType").and_then(Value::as_str).unwrap_or("oauth"),
                    "message": format!("{sub}认证有效。"),
                });
                return Ok(result);
            }
            let message = match reason {
                "credentials_not_configured" => {
                    format!("尚未登录 {sub}，请先通过 Pi 订阅登录完成授权。")
                }
                "invalid_state" => format!("{sub}凭据无效或已损坏，请重新登录。"),
                "provider_not_found" => {
                    format!("当前 Pi 版本不支持 {provider}，请运行 scripts/install-pi.sh 升级 Pi。")
                }
                other if !other.is_empty() => {
                    format!("{sub}未就绪（{}），请重新登录。", self.redact(other))
                }
                _ => format!("{sub}认证未就绪，请重新登录。"),
            };
            self.record_provider_error(provider, &message);
            let mut result = self.status_json();
            result["check"] = json!({
                "provider": provider,
                "ready": false,
                "status": if st.is_empty() { "not_ready" } else { st },
                "reason": reason,
                "message": message,
            });
            return Ok(result);
        }

        let detail = self.redact(if !stderr.is_empty() { &stderr } else { &stdout });
        let msg = if detail.is_empty() {
            "Pi 认证检查失败（未返回有效状态）。".to_string()
        } else {
            format!("Pi 认证检查失败：{detail}")
        };
        self.record_provider_error(provider, &msg);
        Err(msg)
    }

    async fn check_key(
        &self,
        spec: &PiProviderSpec,
        key_override: Option<&str>,
        base_url_override: Option<&str>,
        verify_remote: bool,
    ) -> Result<Value, String> {
        let provider = spec.id;
        let brand = spec.brand;
        let override_trimmed = key_override.map(str::trim).filter(|s| !s.is_empty());
        let resolved_key = match override_trimmed {
            Some(k) => k.to_string(),
            None => self.provider_key(spec, &self.settings.load()),
        };
        let has_auth_file_key = matches!(
            inspect_auth_file(&self.agent_dir, provider),
            StoredCredentialSummary::ApiKey { .. }
        );
        let not_ready = |status: &str, reason: &str, msg: &str| {
            self.record_provider_error(provider, msg);
            let mut result = self.status_json();
            result["check"] = json!({
                "provider": provider,
                "ready": false,
                "status": status,
                "reason": reason,
                "message": msg,
            });
            Ok(result)
        };

        if resolved_key.trim().is_empty() && !has_auth_file_key {
            let msg = format!("未配置 {brand} API Key，请先填写 API Key 或设置 {}。", spec.env);
            return not_ready("not_ready", "credentials_not_configured", &msg);
        }

        // Step 1: Pi itself sees the key.
        let pi_bin = self.pi_bin();
        let mut cmd = Command::new(&pi_bin);
        cmd.arg("--agent-dir")
            .arg(&self.agent_dir)
            .arg("auth")
            .arg("check")
            .arg("--provider")
            .arg(provider)
            .arg("--json")
            .arg("--no-refresh")
            .env("PI_CODING_AGENT_DIR", &self.agent_dir)
            .env("PI_OFFLINE", "1")
            .env("PI_TELEMETRY", "0")
            .env("PI_SKIP_VERSION_CHECK", "1");
        if !resolved_key.trim().is_empty() {
            cmd.env(spec.env, &resolved_key);
        }

        let output = tokio::time::timeout(DEFAULT_CHECK_TIMEOUT, cmd.output())
            .await
            .map_err(|_| {
                let msg = format!("检查 {brand} Pi 认证状态超时。");
                self.record_provider_error(provider, &msg);
                msg
            })?
            .map_err(|e| {
                let msg = format!("无法执行 Pi 认证检查（{}）：{e}", pi_bin.display());
                self.record_provider_error(provider, &msg);
                msg
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let parsed: Option<Value> = serde_json::from_str(&stdout).ok();
        let pi_ready = parsed
            .as_ref()
            .and_then(|v| v.get("status"))
            .and_then(Value::as_str)
            == Some("ready");

        if !pi_ready {
            let reason = parsed
                .as_ref()
                .and_then(|v| v.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let detail = if !reason.is_empty() {
                reason.to_string()
            } else if !stderr.is_empty() {
                stderr
            } else {
                stdout
            };
            let msg = format!(
                "{brand} Pi 认证未就绪：{}",
                redact_secrets(&self.redact(&detail), &[resolved_key.as_str()])
            );
            return not_ready("invalid", reason, &msg);
        }

        // Step 2: optionally ask the provider's `/models` to catch invalid or revoked keys early.
        if verify_remote && !resolved_key.trim().is_empty() {
            let base = base_url_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.trim_end_matches('/').to_string())
                .unwrap_or_else(|| self.settings.base_url(spec.key, None));
            let url = format!("{base}/models");
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|e| format!("HTTP client error: {e}"))?;
            let request = if spec.key == "gemini" {
                client.get(&url).header("x-goog-api-key", &resolved_key)
            } else {
                client.get(&url).bearer_auth(&resolved_key)
            };
            match request.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    if !status.is_success() {
                        let snippet: String = body.chars().take(200).collect();
                        let redacted_snippet =
                            redact_secrets(&self.redact(&snippet), &[resolved_key.as_str()]);
                        let code = status.as_u16();
                        let msg = if code == 401 || code == 403 {
                            format!("{brand} API Key 无效或已失效（HTTP {code}）：{redacted_snippet}")
                        } else {
                            format!("{brand} API 校验失败（HTTP {code}）：{redacted_snippet}")
                        };
                        tracing::warn!(provider, http_status = code, "Pi API key verification failed");
                        return not_ready("invalid", &format!("http_{code}"), &msg);
                    }
                }
                Err(e) => {
                    let detail = redact_secrets(
                        &self.redact(&e.without_url().to_string()),
                        &[resolved_key.as_str()],
                    );
                    let msg = format!("无法连接 {brand} 接口：{detail}");
                    tracing::warn!(provider, error = %detail, "Pi API key verification network error");
                    return not_ready("invalid", "network_error", &msg);
                }
            }
        }

        self.clear_provider_error(provider);
        let mut result = self.status_json();
        result["check"] = json!({
            "provider": provider,
            "ready": true,
            "status": "ready",
            "auth_type": "api_key",
            "masked": mask_secret(&resolved_key),
            "message": format!("{brand} API Key 认证有效。"),
        });
        Ok(result)
    }

    /// The models Pi knows for `provider`, from its offline catalog: a provider shows up only once
    /// it has a login or a key. Each is (model id, sees pictures).
    pub async fn list_models(&self, provider: &str, key_override: Option<&str>) -> Result<Vec<(String, bool)>, String> {
        let spec = spec_of(provider)?;
        if spec.auth_type == "local" {
            let models = self.local_models();
            if models.is_empty() {
                return Err(LOCAL_MODEL_MISSING.to_string());
            }
            return Ok(models);
        }
        let key = key_override
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.provider_key(spec, &self.settings.load()));
        let pi_bin = self.pi_bin();
        let mut cmd = Command::new(&pi_bin);
        cmd.arg("--agent-dir")
            .arg(&self.agent_dir)
            .arg("--list-models")
            .env("PI_CODING_AGENT_DIR", &self.agent_dir)
            .env("PI_OFFLINE", "1")
            .env("PI_TELEMETRY", "0")
            .env("PI_SKIP_VERSION_CHECK", "1");
        if !key.trim().is_empty() {
            cmd.env(spec.env, &key);
        }
        let output = tokio::time::timeout(DEFAULT_CHECK_TIMEOUT, cmd.output())
            .await
            .map_err(|_| "Pi 列出模型超时。".to_string())?
            .map_err(|e| format!("无法执行 Pi（{}）：{e}", pi_bin.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Pi 列出模型失败：{}", self.redact(stderr.trim())));
        }
        let models = parse_model_list(&String::from_utf8_lossy(&output.stdout), provider);
        if models.is_empty() {
            return Err(if spec.auth_type == "subscription" && spec.key.is_empty() {
                format!("先完成 {} 订阅登录，Pi 才会列出它的模型。", spec.brand)
            } else {
                format!("先登录或填写 {} API Key，Pi 才会列出它的模型。", spec.brand)
            });
        }
        Ok(models)
    }
}

const LOCAL_MODEL_MISSING: &str =
    "请检查 Pi 的 models.json 中 providers.local 的本机地址和模型名。";

fn spec_of(provider: &str) -> Result<&'static PiProviderSpec, String> {
    pi_provider_spec(provider).ok_or_else(|| format!("不支持的 Pi 供应商：{provider}"))
}

/// Questions `pi auth login` asks before it shows a link, in the order asked, with the answer
/// that keeps the default. GitHub Copilot asks for an Enterprise domain (blank: github.com).
const AUTO_ANSWERS: &[(&str, &str)] = &[("GitHub Enterprise URL/domain", "\n")];

/// The next answer to send, once its question has appeared in `output`.
fn auto_answer(output: &str, answered: usize) -> Option<&'static str> {
    let mut asked = AUTO_ANSWERS.iter().filter(|(question, _)| output.contains(question));
    asked.nth(answered).map(|(_, answer)| *answer)
}

/// Rows of `pi --list-models` (provider, model, context, max-out, thinking, images) for `provider`.
pub fn parse_model_list(output: &str, provider: &str) -> Vec<(String, bool)> {
    output
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            (cols.len() >= 2 && cols[0] == provider)
                .then(|| (cols[1].to_string(), cols.last() == Some(&"yes")))
        })
        .collect()
}

fn open_pty() -> std::io::Result<(File, File)> {
    let master = OpenOptions::new().read(true).write(true).open("/dev/ptmx")?;
    let fd = master.as_raw_fd();
    unsafe {
        if grantpt(fd) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unlockpt(fd) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buf = [0 as c_char; 256];
        if ptsname_r(fd, buf.as_mut_ptr(), buf.len()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let path_str = CStr::from_ptr(buf.as_ptr())
            .to_str()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let slave = OpenOptions::new().read(true).write(true).open(path_str)?;
        Ok((master, slave))
    }
}

fn update_login_snapshot_from_output(
    state: &Arc<Mutex<AuthRuntimeState>>,
    login_id: &str,
    output: &str,
) {
    static AUTH_URL_RE: OnceLock<Regex> = OnceLock::new();
    static DEVICE_RE: OnceLock<Regex> = OnceLock::new();

    let auth_url_re = AUTH_URL_RE.get_or_init(|| {
        Regex::new(r"(?m)Open this URL to sign in:\s*\n\s*(https?://\S+)").unwrap()
    });
    let device_re = DEVICE_RE.get_or_init(|| {
        Regex::new(r"(?i)Open\s+(https?://\S+)\s+and enter code:\s*([A-Za-z0-9-]+)").unwrap()
    });

    let mut auth_url = auth_url_re
        .captures(output)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());
    let device_cap = device_re.captures(output);
    let verification_uri = device_cap
        .as_ref()
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());
    let user_code = device_cap
        .as_ref()
        .and_then(|c| c.get(2))
        .map(|m| m.as_str().trim().to_string());

    if auth_url.is_none() && verification_uri.is_some() {
        auth_url = verification_uri.clone();
    }

    let mut st = state.lock().unwrap();
    if st.login.id.as_deref() != Some(login_id) || st.login.state != "pending" {
        return;
    }
    let brand = pi_provider_spec(&st.login.provider).map_or("", |spec| spec.brand);
    let instructions = if user_code.is_some() {
        Some(format!("请在浏览器打开验证页面并输入上方一次性代码完成 {brand} 订阅登录。"))
    } else if auth_url.is_some() {
        Some(
            "请在浏览器打开上方登录链接完成授权；如果没有自动完成，把页面显示的授权码或最终跳转地址粘贴到下面提交。"
                .to_string(),
        )
    } else {
        None
    };
    if let Some(url) = auth_url {
        st.login.auth_url = Some(url);
        st.login.updated_at_ms = now_epoch_ms();
    }
    if let Some(uri) = verification_uri {
        st.login.verification_uri = Some(uri);
        st.login.updated_at_ms = now_epoch_ms();
    }
    if let Some(code) = user_code {
        st.login.user_code = Some(code);
        st.login.updated_at_ms = now_epoch_ms();
    }
    if let Some(inst) = instructions {
        st.login.instructions = Some(inst);
    }
}

fn extract_login_error(output: &str, known_secrets: &[&str]) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    // Prefer explicit failure lines emitted by pi auth login.
    for line in lines.iter().rev() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("failed")
            || lower.contains("error")
            || lower.contains("cancelled")
            || lower.contains("requires")
            || lower.contains("unknown")
            || lower.contains("mismatch")
            || lower.contains("missing")
            || lower.contains("invalid")
        {
            return redact_secrets(line, known_secrets);
        }
    }
    lines
        .last()
        .map(|l| redact_secrets(l, known_secrets))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_is_told_github_com_before_its_device_code() {
        let asked = "GitHub Enterprise URL/domain (blank for github.com) (company.ghe.com): ";
        assert_eq!(auto_answer(asked, 0), Some("\n"));
        assert_eq!(auto_answer(asked, 1), None, "answered once only");
        assert_eq!(auto_answer("Open https://x and enter code: AB-CD", 0), None);
    }

    #[test]
    fn model_list_keeps_one_provider_and_whether_it_sees_pictures() {
        let out = "provider       model           context  max-out  thinking  images\n\
                   openai-codex   gpt-6.1-terra   500K     128K     yes       yes\n\
                   moonshotai-cn  kimi-k3         256K     32K      yes       no\n\
                   moonshotai-cn  kimi-k2.6       128K     32K      no        no\n";
        assert_eq!(
            parse_model_list(out, "moonshotai-cn"),
            vec![("kimi-k3".to_string(), false), ("kimi-k2.6".to_string(), false)]
        );
        assert_eq!(parse_model_list(out, "openai-codex"), vec![("gpt-6.1-terra".to_string(), true)]);
    }

    #[test]
    fn every_pi_key_provider_names_a_settings_key_and_its_variable() {
        let settings_keys: Vec<&str> = crate::data::settings::key_names().collect();
        for spec in PI_PROVIDERS {
            assert!(!spec.brand.is_empty(), "{}", spec.id);
            assert!(
                matches!(spec.auth_type, "subscription" | "api_key" | "local"),
                "{}",
                spec.id
            );
            if spec.auth_type == "api_key" {
                assert!(!spec.key.is_empty(), "{} has neither a login nor a key", spec.id);
            }
            if !spec.key.is_empty() {
                assert!(settings_keys.contains(&spec.key), "{} uses unknown key {}", spec.id, spec.key);
                assert!(spec.env.ends_with("_API_KEY"), "{}", spec.id);
            }
        }
    }

    #[test]
    fn local_provider_needs_a_loopback_endpoint_and_the_selected_model() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsStore::new(dir.path().join("settings.json")));
        let auth = PiAuthManager::with_pi_bin(dir.path().into(), settings.clone(), "pi".into());
        settings
            .save(&json!({"pi": {"provider": "local", "model": "test"}}))
            .unwrap();
        for (url, model) in [
            ("https://example.org/v1", "test"),
            ("http://localhost/v1", "another"),
        ] {
            let config = json!({"providers": {"local": {
                "baseUrl": url, "api": "openai-completions", "apiKey": "local",
                "models": [{"id": model}]
            }}});
            fs::write(dir.path().join("models.json"), config.to_string()).unwrap();
            assert!(auth.ensure_provider_ready("local").is_err());
            assert_eq!(auth.status_json()["active_ready"], false);
        }
    }

    #[test]
    fn a_provider_signed_in_and_one_with_a_key_are_both_ready() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsStore::new(dir.path().join("settings.json")));
        let auth = PiAuthManager::with_pi_bin(dir.path().join("agent"), settings.clone(), "pi".into());
        let err = auth.ensure_provider_ready("kimi-coding").unwrap_err();
        assert!(err.contains("Kimi Code 订阅未登录"), "{err}");
        let err = auth.ensure_provider_ready("anthropic").unwrap_err();
        assert!(err.contains("Claude 订阅未登录"), "{err}");

        settings.save(&json!({"keys": {"anthropic": "sk-ant-test-123456", "moonshot": "sk-moon-1234567"}})).unwrap();
        auth.ensure_provider_ready("anthropic").expect("a Claude API key is enough");
        auth.ensure_provider_ready("moonshotai-cn").expect("the Kimi key from settings");
        let status = auth.status_json();
        assert_eq!(status["providers"]["anthropic"]["ready"], true);
        assert_eq!(status["providers"]["anthropic"]["auth_type"], "api_key");
        assert_eq!(status["providers"]["moonshotai-cn"]["source"], "settings");
        assert!(!status.to_string().contains("sk-ant-test-123456"), "no raw key in the status");
        assert!(auth.ensure_provider_ready("nobody").is_err());
    }
}
