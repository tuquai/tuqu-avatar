use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use url::Url;

pub const MAX_KEY: usize = 300;
pub const MAX_URL: usize = 300;
pub const THINKING: &[&str] = &["off", "low", "medium", "high"];
pub const THINKING_ROLES: &[&str] = &["chat", "read", "work", "persona"];
pub const LIVE_ROLES: &[&str] = &["chat", "read", "vision", "search", "emotion", "work", "persona"];
pub const HOST_MODES: &[&str] = &["api", "pi"];
pub const PI_TOOL_NAMES: &[&str] = &["web_search", "bash", "read", "edit", "write"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HostMode {
    #[default]
    Api,
    Pi,
}

impl HostMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Pi => "pi",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "api" => Some(Self::Api),
            "pi" => Some(Self::Pi),
            _ => None,
        }
    }
}

pub const VIDEO_QUALITIES: &[&str] = &["high", "medium", "low", "off"];

/// How much of the machine the avatar's picture may take (settings page 画质): lower tiers are for
/// GPUs and CPUs that cannot keep up with the full picture. Each tier's choices are here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoQuality {
    #[default]
    High,
    Medium,
    Low,
    /// no lip-sync: the clips play with the voice, the mouth does not follow it
    Off,
}

/// Which speech frames Ditto renders a mouth for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LipSync {
    EveryFrame,
    /// half of Ditto's rendering: a skipped frame shows the mouth of the frame before
    EveryOtherFrame,
    Off,
}

impl VideoQuality {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
            Self::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// GPU: Ditto's rendering
    pub fn lip_sync(self) -> LipSync {
        match self {
            Self::High => LipSync::EveryFrame,
            Self::Medium | Self::Low => LipSync::EveryOtherFrame,
            Self::Off => LipSync::Off,
        }
    }

    /// CPU: the frame's skin detail put back into the pasted mouth (services/paste.rs)
    pub fn mouth_detail(self) -> bool {
        matches!(self, Self::High | Self::Medium)
    }

    /// GPU: RIFE in-between frames when the motion cuts; otherwise a crossfade
    pub fn rife(self) -> bool {
        self == Self::High
    }

    /// network and encoding: the cap on a viewer's video bitrate (kbps); None keeps the config's
    pub fn max_kbps(self) -> Option<i64> {
        match self {
            Self::High => None,
            Self::Medium => Some(2500),
            Self::Low | Self::Off => Some(1500),
        }
    }
}

/// A provider Pi can run the host on. `id` is Pi's own provider id.
#[derive(Debug, Clone)]
pub struct PiProviderSpec {
    pub id: &'static str,
    pub name: &'static str,
    /// short name for messages: "{brand} 订阅", "{brand} API Key"
    pub brand: &'static str,
    /// "subscription": `pi auth login <id>`; "api_key": a key only; "local": Pi models.json
    pub auth_type: &'static str,
    /// the settings key (as in `keys`) handed to Pi as `env`; "" when it has none.
    /// A subscription provider with a key is ready with either.
    pub key: &'static str,
    pub env: &'static str,
    /// its models see pictures, so "看画面" can go through Pi
    pub vision: bool,
    /// shown before Pi lists the provider's models (it lists only signed-in providers)
    pub models: &'static [&'static str],
}

const fn pi_login(id: &'static str, name: &'static str, brand: &'static str, vision: bool) -> PiProviderSpec {
    PiProviderSpec { id, name, brand, auth_type: "subscription", key: "", env: "", vision, models: &[] }
}

const fn pi_key(
    id: &'static str,
    name: &'static str,
    brand: &'static str,
    key: &'static str,
    env: &'static str,
    vision: bool,
) -> PiProviderSpec {
    PiProviderSpec { id, name, brand, auth_type: "api_key", key, env, vision, models: &[] }
}

pub const PI_PROVIDERS: &[PiProviderSpec] = &[
    PiProviderSpec {
        id: "deepseek",
        name: "DeepSeek API",
        brand: "DeepSeek",
        auth_type: "api_key",
        key: "deepseek",
        env: "DEEPSEEK_API_KEY",
        vision: false,
        models: &["deepseek-flash", "deepseek-v4-pro", "deepseek-chat", "deepseek-reasoner"],
    },
    PiProviderSpec {
        id: "openai-codex",
        name: "OpenAI 订阅",
        brand: "OpenAI",
        auth_type: "subscription",
        key: "",
        env: "",
        vision: true,
        models: &[
            "gpt-6-sol",
            "gpt-6.1-terra",
            "gpt-5.6-terra",
            "gpt-6.2-sol",
            "gpt-6.1-sol",
            "gpt-6-astra",
            "gpt-6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-luna",
        ],
    },
    PiProviderSpec {
        key: "anthropic",
        env: "ANTHROPIC_API_KEY",
        ..pi_login("anthropic", "Claude 订阅（Pro/Max，或 API key）", "Claude", true)
    },
    pi_login("github-copilot", "GitHub Copilot 订阅", "GitHub Copilot", true),
    PiProviderSpec {
        key: "xai",
        env: "XAI_API_KEY",
        ..pi_login("xai", "xAI Grok 订阅（或 API key）", "xAI", true)
    },
    pi_login("kimi-coding", "Kimi Code 订阅", "Kimi Code", false),
    PiProviderSpec {
        key: "openrouter",
        env: "OPENROUTER_API_KEY",
        ..pi_login("openrouter", "OpenRouter 登录（或 API key）", "OpenRouter", true)
    },
    pi_login("meta", "Meta Muse 订阅", "Meta", false),
    pi_login("radius", "Radius 订阅", "Radius", false),
    pi_key("openai", "OpenAI API", "OpenAI", "openai", "OPENAI_API_KEY", true),
    pi_key("google", "Gemini API", "Gemini", "gemini", "GEMINI_API_KEY", true),
    pi_key("moonshotai-cn", "Kimi API（月之暗面）", "Kimi", "moonshot", "MOONSHOT_API_KEY", false),
    pi_key("minimax-cn", "MiniMax API", "MiniMax", "minimax", "MINIMAX_CN_API_KEY", false),
    pi_key("mistral", "Mistral API", "Mistral", "mistral", "MISTRAL_API_KEY", false),
    pi_key("groq", "Groq API", "Groq", "groq", "GROQ_API_KEY", false),
    PiProviderSpec {
        id: "local",
        name: "本地模型（OpenAI 兼容）",
        brand: "本地模型",
        auth_type: "local",
        key: "",
        env: "",
        vision: false,
        models: &[],
    },
];

pub fn pi_provider_spec(id: &str) -> Option<&'static PiProviderSpec> {
    PI_PROVIDERS.iter().find(|p| p.id == id)
}

#[derive(Debug, Clone)]
pub struct PiToolSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub hint: &'static str,
    pub dangerous: bool,
}

pub const PI_TOOL_SPECS: &[PiToolSpec] = &[
    PiToolSpec {
        id: "web_search",
        name: "网络搜索",
        hint: "允许 Pi 通过 SearXNG 搜索实时网络信息，并打开搜到的公网网页读正文（不能访问内网和本机）。",
        dangerous: false,
    },
    PiToolSpec {
        id: "bash",
        name: "本地命令执行",
        hint: "允许 Pi 执行本机 shell 命令（仍受命令黑名单与审批守卫约束）。",
        dangerous: true,
    },
    PiToolSpec {
        id: "read",
        name: "读取文件",
        hint: "允许 Pi 读取工作目录内的本地文件内容。",
        dangerous: false,
    },
    PiToolSpec {
        id: "edit",
        name: "编辑文件",
        hint: "允许 Pi 修改已有本地文件内容。",
        dangerous: true,
    },
    PiToolSpec {
        id: "write",
        name: "写入文件",
        hint: "允许 Pi 创建或覆盖本地文件。",
        dangerous: true,
    },
];

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiToolsSettings {
    #[serde(default = "default_true")]
    pub web_search: bool,
    #[serde(default)]
    pub bash: bool,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub edit: bool,
    #[serde(default)]
    pub write: bool,
}

impl Default for PiToolsSettings {
    fn default() -> Self {
        Self {
            web_search: true,
            bash: false,
            read: false,
            edit: false,
            write: false,
        }
    }
}

impl PiToolsSettings {
    /// Active Pi tool names in canonical order; empty means `--no-tools`.
    pub fn enabled_tool_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.read {
            out.push("read".to_string());
        }
        if self.bash {
            out.push("bash".to_string());
        }
        if self.edit {
            out.push("edit".to_string());
        }
        if self.write {
            out.push("write".to_string());
        }
        if self.web_search {
            // web_read opens what web_search finds: one switch, the same extension.
            out.push("web_search".to_string());
            out.push("web_read".to_string());
        }
        out
    }

    fn set_by_name(&mut self, name: &str, value: bool) -> Result<(), String> {
        match name {
            "web_search" => self.web_search = value,
            "bash" => self.bash = value,
            "read" => self.read = value,
            "edit" => self.edit = value,
            "write" => self.write = value,
            _ => return Err(format!("不认识的 Pi 工具权限：{name}")),
        }
        Ok(())
    }
}

fn default_pi_provider() -> String {
    "deepseek".to_string()
}

fn default_pi_model() -> String {
    "deepseek-flash".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiSettings {
    #[serde(default = "default_pi_provider")]
    pub provider: String,
    #[serde(default = "default_pi_model")]
    pub model: String,
    #[serde(default)]
    pub tools: PiToolsSettings,
}

impl Default for PiSettings {
    fn default() -> Self {
        Self {
            provider: default_pi_provider(),
            model: default_pi_model(),
            tools: PiToolsSettings::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub base_url: &'static str,
    pub env: &'static str,
    pub url_env: &'static str,
    pub models: &'static [&'static str],
    pub vision: bool,
    pub search: bool,
    pub thinking: &'static [&'static str],
    pub keys_url: &'static str,
    /// A plain OpenAI-compatible Chat Completions endpoint: requests carry only standard fields
    /// (`max_tokens`, no `reasoning_effort` or DeepSeek's `thinking`), which every such server accepts.
    pub compatible: bool,
    /// Where it is listed in settings: "国内", "海外" or "自定义".
    pub region: &'static str,
}

/// A compatible provider: models come from its `/models` (or are typed in), so none are listed here.
const fn compatible(
    id: &'static str,
    name: &'static str,
    base_url: &'static str,
    env: &'static str,
    url_env: &'static str,
    vision: bool,
    keys_url: &'static str,
    region: &'static str,
) -> ProviderSpec {
    ProviderSpec {
        id,
        name,
        base_url,
        env,
        url_env,
        models: &[],
        vision,
        search: false,
        thinking: &[],
        keys_url,
        compatible: true,
        region,
    }
}

pub const PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        id: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        env: "DEEPSEEK_API_KEY",
        url_env: "DEEPSEEK_BASE_URL",
        models: &["deepseek-flash", "deepseek-chat", "deepseek-reasoner"],
        vision: false,
        search: true,
        thinking: &["off", "high"],
        keys_url: "https://platform.deepseek.com/api_keys",
        compatible: false,
        region: "国内",
    },
    ProviderSpec {
        id: "openai",
        name: "OpenAI",
        base_url: "https://api.openai.com/v1",
        env: "OPENAI_API_KEY",
        url_env: "OPENAI_BASE_URL",
        models: &["gpt-6-sol", "gpt-6.1-terra", "gpt-5.6-terra", "gpt-4o", "gpt-4o-mini"],
        vision: true,
        search: true,
        thinking: &["off", "low", "medium", "high"],
        keys_url: "https://platform.openai.com/api-keys",
        compatible: false,
        region: "海外",
    },
    ProviderSpec {
        id: "gemini",
        name: "Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        env: "GEMINI_API_KEY",
        url_env: "GEMINI_BASE_URL",
        models: &[
            "gemini-3.5-flash",
            "gemini-3.8-flash",
            "gemini-3.5-flash-lite",
            "gemini-3.1-pro-preview",
        ],
        vision: true,
        search: true,
        thinking: &[],
        keys_url: "https://aistudio.google.com/apikey",
        compatible: false,
        region: "海外",
    },
    // OpenAI-compatible providers. Base URLs checked 2026-12-13: /models and /chat/completions answer
    // 401 without a key (OpenRouter lists models without one).
    compatible("qwen", "通义千问", "https://dashscope.aliyuncs.com/compatible-mode/v1", "DASHSCOPE_API_KEY",
        "DASHSCOPE_BASE_URL", false, "https://bailian.console.aliyun.com/?apiKey=1", "国内"),
    compatible("moonshot", "Kimi", "https://api.moonshot.cn/v1", "MOONSHOT_API_KEY", "MOONSHOT_BASE_URL",
        false, "https://platform.moonshot.cn/console/api-keys", "国内"),
    compatible("zhipu", "智谱 GLM", "https://open.bigmodel.cn/api/paas/v4", "ZHIPU_API_KEY", "ZHIPU_BASE_URL",
        false, "https://open.bigmodel.cn/usercenter/apikeys", "国内"),
    compatible("doubao", "豆包（火山方舟）", "https://ark.cn-beijing.volces.com/api/v3", "ARK_API_KEY",
        "ARK_BASE_URL", false, "https://console.volcengine.com/ark", "国内"),
    compatible("siliconflow", "硅基流动", "https://api.siliconflow.cn/v1", "SILICONFLOW_API_KEY",
        "SILICONFLOW_BASE_URL", false, "https://cloud.siliconflow.cn/account/ak", "国内"),
    compatible("minimax", "MiniMax", "https://api.minimaxi.com/v1", "MINIMAX_API_KEY", "MINIMAX_BASE_URL",
        false, "https://platform.minimaxi.com/user-center/basic-information/interface-key", "国内"),
    compatible("anthropic", "Claude", "https://api.anthropic.com/v1", "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL", true, "https://console.anthropic.com/settings/keys", "海外"),
    compatible("openrouter", "OpenRouter", "https://openrouter.ai/api/v1", "OPENROUTER_API_KEY",
        "OPENROUTER_BASE_URL", true, "https://openrouter.ai/keys", "海外"),
    compatible("xai", "xAI Grok", "https://api.x.ai/v1", "XAI_API_KEY", "XAI_BASE_URL", true,
        "https://console.x.ai", "海外"),
    compatible("mistral", "Mistral", "https://api.mistral.ai/v1", "MISTRAL_API_KEY", "MISTRAL_BASE_URL",
        false, "https://console.mistral.ai/api-keys", "海外"),
    compatible("groq", "Groq", "https://api.groq.com/openai/v1", "GROQ_API_KEY", "GROQ_BASE_URL", false,
        "https://console.groq.com/keys", "海外"),
    // Ollama, LM Studio, vLLM, a gateway: the owner gives the address (local servers accept any key).
    compatible("custom", "自定义（OpenAI 兼容）", "", "CUSTOM_LLM_API_KEY", "CUSTOM_LLM_BASE_URL", false,
        "https://platform.openai.com/docs/api-reference/chat", "自定义"),
];

/// Names a key may be saved under: every provider, plus tuqu.ai's.
pub fn key_names() -> impl Iterator<Item = &'static str> {
    PROVIDERS.iter().map(|p| p.id).chain(["tuqu", "cloudflare"])
}

pub fn is_key_name(name: &str) -> bool {
    key_names().any(|n| n == name)
}

pub const TUQU_ENV: &str = "TUQU_API_KEY";
pub const CLOUDFLARE_ENV: &str = "CLOUDFLARE_API_TOKEN";

/// The environment variable a key falls back to when the settings page has none.
fn key_env(name: &str) -> &'static str {
    match name {
        "cloudflare" => CLOUDFLARE_ENV,
        _ => provider_spec(name).map(|p| p.env).unwrap_or(TUQU_ENV),
    }
}
pub const TUQU_SIGNUP_URL: &str = "https://tuqu.ai/login?mode=register";
pub const TUQU_KEYS_URL: &str = "https://tuqu.ai/keys";

pub fn provider_spec(id: &str) -> Option<&'static ProviderSpec> {
    PROVIDERS.iter().find(|p| p.id == id)
}

pub fn role_name(role: &str) -> Option<&'static str> {
    match role {
        "chat" => Some("直播回复"),
        "read" => Some("照稿朗读编排"),
        "vision" => Some("看画面"),
        "search" => Some("联网搜索"),
        "emotion" => Some("情绪判断"),
        "work" => Some("文件处理"),
        "persona" => Some("角色档案"),
        _ => None,
    }
}

pub fn role_hint(role: &str) -> &'static str {
    match role {
        "chat" => "直播间的回复、冷场搭话、对手势和画面的回应。要快，建议不思考。",
        "read" => "口播视频的「AI 拆成提示词」和照稿朗读的「AI 编排」：不改字，按内容插入情绪、动作、动效和停顿。录制前做，不赶时间，建议思考。",
        "vision" => "摄像头画面：场景描述和看图回答。只能选能看图的服务商。",
        "search" => "回复需要实时信息时联网搜索。",
        "emotion" => "没有配置 TypeSafe 时，判断每句台词的情绪来切换动作。",
        "work" => "观众在聊天里发来文件或图片、要你整理、总结、翻译、提取时用它，结果以文字发到聊天里。要质量，建议思考；能看图的模型会直接看图。",
        "persona" => "生成或修订角色扮演用的背景档案。",
        _ => "",
    }
}

pub fn not_for(model: &str) -> &'static [&'static str] {
    match model {
        "gpt-5.6-terra" | "gpt-4o" | "gpt-4o-mini" => &["search"],
        "deepseek-reasoner" => &["emotion"],
        _ => &[],
    }
}

pub fn can_do(provider: &str, model: &str, role: &str) -> bool {
    let Some(spec) = provider_spec(provider) else {
        return false;
    };
    match role {
        "vision" if !spec.vision => return false,
        "search" if !spec.search => return false,
        _ => {}
    }
    !not_for(model).contains(&role)
}

pub fn mask_secret(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() > 10 {
        let head: String = chars[..3].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    } else {
        "…".to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleConfig {
    pub provider: String,
    pub model: String,
    pub thinking: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsData {
    pub keys: IndexMap<String, String>,
    pub base_urls: IndexMap<String, String>,
    pub roles: IndexMap<String, RoleConfig>,
    /// What viewers may not get a reaction to and the host may not say (settings page).
    #[serde(default)]
    pub block_words: Vec<String>,
    /// Whether live/console host turns run on the existing API provider or through Pi.
    #[serde(default)]
    pub host_mode: HostMode,
    /// Non-sensitive Pi runtime settings (provider, model, and tool permission toggles).
    #[serde(default)]
    pub pi: PiSettings,
    /// 画质 on the settings page: what the picture may take of the GPU and CPU.
    #[serde(default)]
    pub video_quality: VideoQuality,
    /// The VoxCPM speech service on the settings page; empty uses VOXCPM_URL or the local port.
    #[serde(default)]
    pub voxcpm_url: String,
}

impl SettingsData {
    pub fn defaults() -> Self {
        let def = |p: &str, m: &str, t: &str| RoleConfig {
            provider: p.to_string(),
            model: m.to_string(),
            thinking: t.to_string(),
        };
        let mut roles = IndexMap::new();
        roles.insert("chat".into(), def("deepseek", "deepseek-flash", "off"));
        roles.insert("read".into(), def("deepseek", "deepseek-flash", "off"));
        roles.insert("vision".into(), def("openai", "gpt-5.6-terra", "off"));
        roles.insert("search".into(), def("gemini", "gemini-3.5-flash", "off"));
        roles.insert("emotion".into(), def("deepseek", "deepseek-flash", "off"));
        roles.insert("work".into(), def("deepseek", "deepseek-flash", "high"));
        roles.insert("persona".into(), def("deepseek", "deepseek-flash", "high"));
        Self {
            keys: IndexMap::new(),
            base_urls: IndexMap::new(),
            roles,
            block_words: Vec::new(),
            host_mode: HostMode::Api,
            pi: PiSettings::default(),
            video_quality: VideoQuality::High,
            voxcpm_url: String::new(),
        }
    }
}

pub struct SettingsStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl SettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where speech goes: the settings page's address, else VOXCPM_URL, else the local port.
    pub fn voxcpm_url(&self) -> String {
        let saved = self.load().voxcpm_url;
        crate::services::voxcpm::pick_voxcpm_url(
            Some(saved.as_str()).filter(|s| !s.is_empty()),
            env::var("VOXCPM_URL").ok(),
        )
    }

    pub fn load(&self) -> SettingsData {
        let mut out = SettingsData::defaults();
        let raw_val: Value = fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));

        if let Some(keys) = raw_val.get("keys").and_then(|v| v.as_object()) {
            for (k, v) in keys {
                if is_key_name(k) {
                    if let Some(s) = v.as_str() {
                        if !s.is_empty() {
                            out.keys.insert(k.clone(), s.to_string());
                        }
                    }
                }
            }
        }
        if let Some(urls) = raw_val.get("base_urls").and_then(|v| v.as_object()) {
            for (k, v) in urls {
                if provider_spec(k).is_some() {
                    if let Some(s) = v.as_str() {
                        if !s.is_empty() {
                            out.base_urls.insert(k.clone(), s.to_string());
                        }
                    }
                }
            }
        }
        if let Some(words) = raw_val.get("block_words").and_then(|v| v.as_array()) {
            out.block_words = unique_words(words.iter().filter_map(|w| w.as_str()));
        }
        if let Some(mode) = raw_val
            .get("host_mode")
            .and_then(|v| v.as_str())
            .and_then(HostMode::parse)
        {
            out.host_mode = mode;
        }
        if let Some(quality) = raw_val
            .get("video_quality")
            .and_then(|v| v.as_str())
            .and_then(VideoQuality::parse)
        {
            out.video_quality = quality;
        }
        if let Some(url) = raw_val.get("voxcpm_url").and_then(|v| v.as_str()) {
            out.voxcpm_url = check_voxcpm_url(url).unwrap_or_default();
        }
        if let Some(pi_obj) = raw_val.get("pi").and_then(|v| v.as_object()) {
            if let Some(p) = pi_obj.get("provider").and_then(|v| v.as_str()) {
                if pi_provider_spec(p).is_some() {
                    out.pi.provider = p.to_string();
                }
            }
            if let Some(m) = pi_obj.get("model").and_then(|v| v.as_str()) {
                let m = m.trim();
                if !m.is_empty() && m.chars().count() <= 100 && !m.chars().any(|c| c.is_whitespace()) {
                    out.pi.model = m.to_string();
                }
            }
            if let Some(tools_obj) = pi_obj.get("tools").and_then(|v| v.as_object()) {
                for (name, val) in tools_obj {
                    if let Some(enabled) = val.as_bool() {
                        let _ = out.pi.tools.set_by_name(name, enabled);
                    }
                }
            }
        }
        if let Some(saved_roles) = raw_val.get("roles").and_then(|v| v.as_object()) {
            let mut merged = saved_roles.clone();
            if merged.contains_key("host") && !merged.contains_key("chat") {
                if let Some(host_cfg) = merged.get("host").cloned() {
                    merged.insert("chat".into(), host_cfg);
                }
            }
            for (role, cfg) in merged {
                if let Some(target) = out.roles.get_mut(&role) {
                    if let Some(obj) = cfg.as_object() {
                        if let Some(p) = obj.get("provider").and_then(|v| v.as_str()) {
                            target.provider = p.to_string();
                        }
                        if let Some(m) = obj.get("model").and_then(|v| v.as_str()) {
                            target.model = m.to_string();
                        }
                        if let Some(t) = obj.get("thinking").and_then(|v| v.as_str()) {
                            target.thinking = t.to_string();
                        }
                    }
                }
            }
        }
        out
    }

    pub fn key(&self, name: &str, settings: Option<&SettingsData>) -> String {
        let owned;
        let s = match settings {
            Some(s) => s,
            None => {
                owned = self.load();
                &owned
            }
        };
        if let Some(v) = s.keys.get(name) {
            if !v.is_empty() {
                return v.clone();
            }
        }
        env::var(key_env(name)).unwrap_or_default()
    }

    pub fn base_url(&self, provider: &str, settings: Option<&SettingsData>) -> String {
        let owned;
        let s = match settings {
            Some(s) => s,
            None => {
                owned = self.load();
                &owned
            }
        };
        let Some(spec) = provider_spec(provider) else {
            return String::new();
        };
        let raw = s
            .base_urls
            .get(provider)
            .cloned()
            .filter(|v| !v.is_empty())
            .or_else(|| env::var(spec.url_env).ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| spec.base_url.to_string());
        raw.trim_end_matches('/').to_string()
    }

    pub fn role(&self, name: &str, settings: Option<&SettingsData>) -> RoleConfig {
        let owned;
        let s = match settings {
            Some(s) => s,
            None => {
                owned = self.load();
                &owned
            }
        };
        s.roles
            .get(name)
            .cloned()
            .unwrap_or_else(|| RoleConfig {
                provider: "deepseek".into(),
                model: "deepseek-flash".into(),
                thinking: "off".into(),
            })
    }

    /// The blocked words: the settings page's, then any of `SPEECH_BLOCK_WORDS` (comma separated).
    pub fn block_words(&self) -> Vec<String> {
        let mut words = self.load().block_words;
        for word in env_block_words() {
            if !words.contains(&word) {
                words.push(word);
            }
        }
        words
    }

    pub fn host_mode(&self, settings: Option<&SettingsData>) -> HostMode {
        match settings {
            Some(s) => s.host_mode,
            None => self.load().host_mode,
        }
    }

    pub fn pi(&self, settings: Option<&SettingsData>) -> PiSettings {
        match settings {
            Some(s) => s.pi.clone(),
            None => self.load().pi,
        }
    }

    pub fn masked(&self) -> Value {
        let settings = self.load();
        let mut keys = Map::new();
        for name in key_names() {
            let own = settings.keys.get(name).map(|s| s.as_str()).unwrap_or("");
            let value = self.key(name, Some(&settings));
            let from = if !own.is_empty() {
                "settings"
            } else if !value.is_empty() {
                "env"
            } else {
                ""
            };
            keys.insert(
                name.to_string(),
                json!({
                    "set": !value.is_empty(),
                    "masked": mask_secret(&value),
                    "from": from,
                }),
            );
        }

        let mut base_urls = Map::new();
        let mut providers = Map::new();
        for (order, spec) in PROVIDERS.iter().enumerate() {
            base_urls.insert(
                spec.id.to_string(),
                Value::String(self.base_url(spec.id, Some(&settings))),
            );
            providers.insert(
                spec.id.to_string(),
                json!({
                    "name": spec.name,
                    "models": spec.models,
                    "vision": spec.vision,
                    "search": spec.search,
                    "thinking": spec.thinking,
                    "keys_url": spec.keys_url,
                    "base_url": spec.base_url,
                    "compatible": spec.compatible,
                    "region": spec.region,
                    // a JSON object loses this order: the page sorts by it
                    "order": order,
                }),
            );
        }

        let mut role_names = Map::new();
        let mut role_hints = Map::new();
        for &r in LIVE_ROLES {
            role_names.insert(r.to_string(), Value::String(role_name(r).unwrap().to_string()));
            role_hints.insert(r.to_string(), Value::String(role_hint(r).to_string()));
        }

        let mut pi_providers = Map::new();
        for (order, spec) in PI_PROVIDERS.iter().enumerate() {
            pi_providers.insert(
                spec.id.to_string(),
                json!({
                    "name": spec.name,
                    "brand": spec.brand,
                    "auth_type": spec.auth_type,
                    "key": spec.key,
                    "env": spec.env,
                    "vision": spec.vision,
                    "models": spec.models,
                    "order": order,
                }),
            );
        }
        let pi_tools: Vec<Value> = PI_TOOL_SPECS
            .iter()
            .map(|spec| {
                json!({
                    "id": spec.id,
                    "name": spec.name,
                    "hint": spec.hint,
                    "dangerous": spec.dangerous,
                })
            })
            .collect();

        json!({
            "keys": keys,
            "block_words": settings.block_words,
            "block_words_env": env_block_words(),
            "host_mode": settings.host_mode.as_str(),
            "host_modes": HOST_MODES,
            "video_quality": settings.video_quality.as_str(),
            "video_qualities": VIDEO_QUALITIES,
            "voxcpm_url": settings.voxcpm_url,
            "voxcpm_url_default": crate::services::voxcpm::default_voxcpm_url(),
            "pi": settings.pi,
            "pi_providers": pi_providers,
            "pi_tools": pi_tools,
            "roles": settings.roles,
            "base_urls": base_urls,
            "providers": providers,
            "role_names": role_names,
            "role_groups": {
                "live": LIVE_ROLES,
            },
            "role_hints": role_hints,
            "thinking_roles": THINKING_ROLES,
            "needs": {
                "vision": "vision",
                "search": "search",
            },
            "not_for": {
                "gpt-5.6-terra": ["search"],
                "gpt-4o": ["search"],
                "gpt-4o-mini": ["search"],
                "deepseek-reasoner": ["emotion"],
            },
            "thinking": THINKING,
            "tuqu": {
                "signup_url": TUQU_SIGNUP_URL,
                "keys_url": TUQU_KEYS_URL,
            },
        })
    }

    pub fn live_roles(&self) -> Vec<Value> {
        let settings = self.load();
        LIVE_ROLES
            .iter()
            .map(|&r| {
                let cfg = self.role(r, Some(&settings));
                let provider_name = provider_spec(&cfg.provider).map(|p| p.name).unwrap_or("");
                let ready = !self.key(&cfg.provider, Some(&settings)).is_empty();
                json!({
                    "id": r,
                    "name": role_name(r).unwrap_or(r),
                    "provider": cfg.provider,
                    "model": cfg.model,
                    "thinking": cfg.thinking,
                    "provider_name": provider_name,
                    "ready": ready,
                })
            })
            .collect()
    }

    pub fn save(&self, update: &Value) -> Result<SettingsData, String> {
        let _guard = self.lock.lock().unwrap();
        let current = self.load();
        let mut keys = current.keys.clone();
        let mut urls = current.base_urls.clone();
        let mut roles = current.roles.clone();
        let mut block_words = current.block_words.clone();
        let mut host_mode = current.host_mode;
        let mut pi = current.pi.clone();
        let mut video_quality = current.video_quality;
        let mut voxcpm_url = current.voxcpm_url.clone();

        if let Some(url_val) = update.get("voxcpm_url") {
            voxcpm_url = check_voxcpm_url(&value_to_trimmed_str(url_val))?;
        }

        if let Some(quality_val) = update.get("video_quality") {
            video_quality = quality_val
                .as_str()
                .and_then(VideoQuality::parse)
                .ok_or_else(|| format!("画质只能是 {}", VIDEO_QUALITIES.join("、")))?;
        }

        if let Some(mode_val) = update.get("host_mode") {
            let raw = mode_val
                .as_str()
                .ok_or_else(|| format!("主播运行模式只能是 {}", HOST_MODES.join(" 或 ")))?;
            host_mode = HostMode::parse(raw)
                .ok_or_else(|| format!("主播运行模式只能是 {}", HOST_MODES.join(" 或 ")))?;
        }

        if let Some(pi_val) = update.get("pi") {
            let pi_obj = pi_val.as_object().ok_or("Pi 设置必须是对象")?;
            let prev_provider = pi.provider.clone();
            if let Some(provider_val) = pi_obj.get("provider") {
                let provider = provider_val
                    .as_str()
                    .map(str::trim)
                    .ok_or("Pi 供应商必须是字符串")?;
                if pi_provider_spec(provider).is_none() {
                    return Err(format!("不支持的 Pi 供应商：{provider}"));
                }
                pi.provider = provider.to_string();
            }
            if let Some(model_val) = pi_obj.get("model") {
                let model = model_val
                    .as_str()
                    .map(str::trim)
                    .ok_or("Pi 模型必须是字符串")?;
                if model.is_empty()
                    || model.chars().count() > 100
                    || model.chars().any(|c| c.is_whitespace())
                {
                    return Err("Pi 模型格式不对".to_string());
                }
                pi.model = model.to_string();
            } else if pi.provider != prev_provider {
                let spec = pi_provider_spec(&pi.provider).expect("checked above");
                pi.model = spec
                    .models
                    .first()
                    .map(|m| (*m).to_string())
                    .ok_or_else(|| format!("请为 Pi 的 {} 选一个模型", spec.name))?;
            }
            if let Some(tools_val) = pi_obj.get("tools") {
                let tools_obj = tools_val.as_object().ok_or("Pi 工具权限必须是对象")?;
                for (name, val) in tools_obj {
                    let enabled = val
                        .as_bool()
                        .ok_or_else(|| format!("Pi 工具权限 {name} 必须是开关（true/false）"))?;
                    pi.tools.set_by_name(name, enabled)?;
                }
            }
        }

        if let Some(list) = update.get("block_words") {
            let list = list.as_array().ok_or("屏蔽词必须是一组词")?;
            if list.len() > MAX_BLOCK_WORDS {
                return Err(format!("屏蔽词最多 {MAX_BLOCK_WORDS} 个"));
            }
            let mut words = Vec::new();
            for word in list {
                let word = word.as_str().ok_or("屏蔽词必须是文字")?;
                if word.trim().chars().count() > MAX_BLOCK_WORD_CHARS {
                    return Err(format!("屏蔽词每个不超过 {MAX_BLOCK_WORD_CHARS} 字：{}", word.trim()));
                }
                words.push(word);
            }
            block_words = unique_words(words.into_iter());
        }

        if let Some(bu) = update.get("base_urls").and_then(|v| v.as_object()) {
            for (name, val) in bu {
                if provider_spec(name).is_none() {
                    return Err(format!("不认识的服务商：{name}"));
                }
                if val.is_null() {
                    urls.shift_remove(name);
                } else {
                    let s = value_to_trimmed_str(val);
                    if s.is_empty() {
                        urls.shift_remove(name);
                    } else {
                        urls.insert(name.clone(), check_url(name, &s)?);
                    }
                }
            }
        }

        if let Some(ks) = update.get("keys").and_then(|v| v.as_object()) {
            for (name, val) in ks {
                if !is_key_name(name) {
                    return Err(format!("不认识的 key：{name}"));
                }
                if val.is_null() {
                    keys.shift_remove(name);
                } else {
                    let s = value_to_trimmed_str(val);
                    if !s.is_empty() {
                        if s.chars().count() > MAX_KEY || s.chars().any(|c| c.is_whitespace()) {
                            return Err(format!("{name} 的 key 格式不对"));
                        }
                        keys.insert(name.clone(), s);
                    }
                }
            }
        }

        if let Some(rs) = update.get("roles").and_then(|v| v.as_object()) {
            for (role, cfg_val) in rs {
                if role_name(role).is_none() {
                    return Err(format!("不认识的角色：{role}"));
                }
                let base = roles.get(role).cloned().unwrap_or_else(|| RoleConfig {
                    provider: "deepseek".into(),
                    model: "deepseek-flash".into(),
                    thinking: "off".into(),
                });
                let obj = cfg_val
                    .as_object()
                    .ok_or_else(|| format!("角色 {role} 配置必须是对象"))?;
                let provider = obj
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or(base.provider);
                let model = obj
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or(base.model);
                let thinking = obj
                    .get("thinking")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or(base.thinking);
                let checked = check_role(role, &provider, &model, &thinking)?;
                roles.insert(role.clone(), checked);
            }
        }

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("无法创建设置目录：{e}"))?;
        }
        let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
        let payload = SettingsData {
            keys,
            base_urls: urls,
            roles,
            block_words,
            host_mode,
            pi,
            video_quality,
            voxcpm_url,
        };
        let encoded = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("序列化设置失败：{e}"))?;
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("写入设置失败：{e}"))?;
        f.write_all(encoded.as_bytes())
            .map_err(|e| format!("写入设置失败：{e}"))?;
        f.sync_all().map_err(|e| format!("同步设置失败：{e}"))?;
        drop(f);
        fs::rename(&tmp, &self.path).map_err(|e| format!("保存设置失败：{e}"))?;

        Ok(self.load())
    }
}

const MAX_BLOCK_WORDS: usize = 500;
const MAX_BLOCK_WORD_CHARS: usize = 30;

/// Trimmed, without empties and repeats, in their order.
fn unique_words<'a>(words: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in words.map(str::trim).filter(|w| !w.is_empty()) {
        if !out.iter().any(|w| w == word) {
            out.push(word.to_owned());
        }
    }
    out
}

fn env_block_words() -> Vec<String> {
    unique_words(env::var("SPEECH_BLOCK_WORDS").unwrap_or_default().split(','))
}

fn value_to_trimmed_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Null => String::new(),
        other => other.to_string().trim().to_string(),
    }
}

pub fn check_url(provider: &str, value: &str) -> Result<String, String> {
    let spec = provider_spec(provider).ok_or_else(|| format!("不认识的服务商：{provider}"))?;
    let v = value.trim().trim_end_matches('/');
    let ok = v.chars().count() <= MAX_URL
        && !v.chars().any(|c| c.is_whitespace())
        && Url::parse(v)
            .ok()
            .map(|u| (u.scheme() == "http" || u.scheme() == "https") && u.host_str().is_some())
            .unwrap_or(false);
    if !ok {
        return Err(format!(
            "{} 的接口地址要以 http:// 或 https:// 开头，例如 {}",
            spec.name, spec.base_url
        ));
    }
    Ok(v.to_string())
}

/// Empty clears the saved address; anything else must be an http(s) URL, kept without a trailing /.
fn check_voxcpm_url(value: &str) -> Result<String, String> {
    let v = value.trim().trim_end_matches('/');
    if v.is_empty() {
        return Ok(String::new());
    }
    let ok = v.chars().count() <= MAX_URL
        && !v.chars().any(|c| c.is_whitespace())
        && Url::parse(v)
            .ok()
            .map(|u| (u.scheme() == "http" || u.scheme() == "https") && u.host_str().is_some())
            .unwrap_or(false);
    if !ok {
        return Err("语音合成服务地址要以 http:// 或 https:// 开头，例如 http://127.0.0.1:18808".to_string());
    }
    Ok(v.to_string())
}

fn check_role(role: &str, provider: &str, model: &str, thinking: &str) -> Result<RoleConfig, String> {
    let rname = role_name(role).ok_or_else(|| format!("不认识的角色：{role}"))?;
    let spec = provider_spec(provider)
        .ok_or_else(|| format!("{rname}：不认识的服务商 '{provider}'"))?;
    let model = model.trim();
    if model.is_empty() || model.chars().count() > 100 || model.chars().any(|c| c.is_whitespace()) {
        return Err(format!("{rname}：请选择模型"));
    }
    if !can_do(provider, model, role) {
        return Err(format!("{rname}：{} {model} 做不了这件事", spec.name));
    }
    let mut thinking = if thinking.is_empty() { "off" } else { thinking }.to_string();
    if !THINKING.contains(&thinking.as_str()) {
        return Err(format!("{rname}：思考档位只能是 {}", THINKING.join("/")));
    }
    if !THINKING_ROLES.contains(&role) || spec.thinking.is_empty() {
        thinking = "off".to_string();
    }
    Ok(RoleConfig {
        provider: provider.to_string(),
        model: model.to_string(),
        thinking,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, SettingsStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path().join("settings.json"));
        (dir, store)
    }

    #[test]
    fn every_provider_can_hold_a_key_and_compatible_ones_skip_search() {
        let (_dir, store) = store();
        for spec in PROVIDERS {
            assert!(is_key_name(spec.id), "{} cannot hold a key", spec.id);
            if spec.compatible {
                assert!(!spec.search, "{} claims web search", spec.id);
                assert!(spec.thinking.is_empty(), "{} claims thinking levels", spec.id);
            }
        }
        assert!(is_key_name("tuqu") && !is_key_name("nobody"));
        store.save(&json!({"keys": {"moonshot": "sk-test-1234567890"}})).unwrap();
        assert_eq!(store.key("moonshot", None), "sk-test-1234567890");
        assert_eq!(store.masked()["keys"]["moonshot"]["from"], "settings");
    }

    #[test]
    fn a_role_may_use_any_model_name_of_a_compatible_provider() {
        let checked = check_role("chat", "qwen", "qwen-plus-latest", "high").unwrap();
        assert_eq!(checked.thinking, "off", "compatible providers have no thinking levels");
        assert!(check_role("vision", "qwen", "qwen-vl", "off").is_err(), "qwen is not marked as seeing");
        assert!(check_role("search", "moonshot", "kimi", "off").is_err(), "no built-in web search");
        assert!(check_role("vision", "anthropic", "claude-x", "off").is_ok());
    }

    #[test]
    fn video_quality_is_high_until_one_is_chosen() {
        let (_dir, store) = store();
        assert_eq!(store.load().video_quality, VideoQuality::High);
        assert_eq!(store.masked()["video_quality"], "high");
    }

    #[test]
    fn a_chosen_video_quality_is_read_back() {
        let (_dir, store) = store();
        store.save(&json!({ "video_quality": "low" })).unwrap();
        assert_eq!(store.load().video_quality, VideoQuality::Low);
        assert_eq!(store.masked()["video_quality"], "low");
    }

    #[test]
    fn an_unknown_video_quality_is_refused() {
        let (_dir, store) = store();
        assert!(store.save(&json!({ "video_quality": "ultra" })).is_err());
        assert_eq!(store.load().video_quality, VideoQuality::High);
    }

    #[test]
    fn saving_other_settings_keeps_the_video_quality() {
        let (_dir, store) = store();
        store.save(&json!({ "video_quality": "medium" })).unwrap();
        store.save(&json!({ "block_words": ["广告"] })).unwrap();
        assert_eq!(store.load().video_quality, VideoQuality::Medium);
    }

    #[test]
    fn each_lower_quality_takes_less_of_the_machine() {
        use VideoQuality::*;
        let plan = |q: VideoQuality| (q.lip_sync(), q.mouth_detail(), q.rife(), q.max_kbps());
        assert_eq!(plan(High), (LipSync::EveryFrame, true, true, None));
        assert_eq!(
            plan(Medium),
            (LipSync::EveryOtherFrame, true, false, Some(2500))
        );
        assert_eq!(
            plan(Low),
            (LipSync::EveryOtherFrame, false, false, Some(1500))
        );
        assert_eq!(plan(Off), (LipSync::Off, false, false, Some(1500)));
    }
}
