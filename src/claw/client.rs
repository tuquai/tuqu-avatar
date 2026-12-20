use std::{
    collections::BTreeMap,
    env, fmt, fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::http::{HeaderMap, HeaderValue};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::data::settings::{SettingsStore, pi_provider_spec};

use super::{
    pi_auth::{self, PiAuthManager},
    pi_client::{
        AskResult, ExtensionUiHandler, PiError, PiImage, PiProgress, PiRoleConfig, PiRolePool,
        PiRolePoolConfig, SystemPromptMode,
    },
    pi_extensions, pi_workspace,
    prompts::Prompts,
    workspace,
};

const LINK_OWNER: &str = "link-owner-";
const OWNER_PREFIX: &str = "openclaw/owner-";

/// Pi roles that do one job at a time for the app (an AI design, a timeline), not a host's talk.
pub const TASK_PREFIX: &str = "task-";

/// A task role's whole system prompt: pi's own is a coding assistant's.
pub(crate) const TASK_SYSTEM: &str = "你按用户消息里的要求完成一件事。只输出要求的内容：要求输出 JSON 就只输出 JSON，不寒暄，不解释，不提问。";

/// The Pi role that does the jobs of settings role `role` ("persona", "read", ...).
/// Hands Pi the provider's API key from settings (or its environment variable), so a key typed
/// on the settings page works without Pi storing it.
fn add_provider_key(config: &mut PiRoleConfig, settings: &SettingsStore, provider: &str) {
    let Some(spec) = pi_provider_spec(provider).filter(|spec| !spec.key.is_empty()) else {
        return;
    };
    let key = settings.key(spec.key, None);
    if !key.trim().is_empty() {
        config.extra_env.insert(spec.env.to_string(), key);
    }
}

pub fn task_agent(role: &str) -> String {
    format!("{TASK_PREFIX}{role}")
}

/// The task role that looks things up: it gets the web tools (SearXNG search and public page
/// reading, pi_extensions/web-search.ts) and nothing else.
pub const SEARCH_TASK_ROLE: &str = "search";

/// Makes `config` a task role: its own system prompt, no tools, extensions, MCP or context
/// files, and no saved session (each task starts afresh: [`PiRolePool::ask_task`]). The search
/// role is the one exception: it may search the web.
pub fn prepare_task_role(config: &mut PiRoleConfig) -> Result<(), PiError> {
    prepare_task_prompt(config, TASK_SYSTEM)
}

fn prepare_task_prompt(config: &mut PiRoleConfig, system: &str) -> Result<(), PiError> {
    let failed = |e: std::io::Error| PiError::Config(format!("task role {}: {e}", config.name));
    fs::create_dir_all(&config.role_dir).map_err(failed)?;
    let prompt = config.role_dir.join("SYSTEM.md");
    workspace::write_if_changed(&prompt, system).map_err(failed)?;
    config.system_prompt_path = Some(prompt);
    config.system_prompt_mode = SystemPromptMode::Replace;
    if config.name == task_agent(SEARCH_TASK_ROLE) {
        config.tools = Some(pi_extensions::WEB_TOOLS.map(str::to_owned).to_vec());
        config.extensions = vec![pi_extensions::web_search_path()];
    } else {
        config.tools = Some(Vec::new());
        config.extensions = Vec::new();
    }
    config.no_session = true;
    config.no_mcp = true;
    config.no_context_files = true;
    Ok(())
}
const OWNER_TOKEN_HEADER: &str = "x-pi-owner-token";

pub struct PiHarness {
    pub prompts: Arc<Prompts>,
    enabled: bool,
    strict: bool,
    owner_model: String,
    owner_token: Option<HeaderValue>,
    workspaces_dir: Option<PathBuf>,
    pi_auth: Option<Arc<PiAuthManager>>,
    seen_auth_gen: AtomicU64,
    ui_handler: Arc<Mutex<Option<ExtensionUiHandler>>>,
    extra_env: Arc<Mutex<BTreeMap<String, String>>>,
    /// each unlocked link's owner agent → the host (or role) agent whose personality it keeps
    link_personas: Arc<Mutex<BTreeMap<String, String>>>,
    pool: PiRolePool,
}

#[derive(Debug, Clone, Default)]
pub struct HostProfile<'a> {
    pub name: &'a str,
    pub intro: &'a str,
    pub system_prompt: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiFallback {
    pub agent: String,
    pub reason: String,
}

#[derive(Debug)]
pub enum HostPiOutcome {
    Reply(AskResult),
    Fallback(PiFallback),
}

#[derive(Debug)]
pub struct NotRunning(String);

impl fmt::Display for NotRunning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "NotRunning: {}", self.0)
    }
}

impl std::error::Error for NotRunning {}

impl PiHarness {
    pub fn from_env(repo_root: &Path) -> Self {
        let settings = Arc::new(SettingsStore::new(repo_root.join("data/settings.json")));
        Self::from_env_with_settings(repo_root, settings)
    }

    pub fn from_env_with_settings(repo_root: &Path, settings: Arc<SettingsStore>) -> Self {
        let pi_auth = Arc::new(PiAuthManager::new(
            pi_auth::resolve_pi_agent_dir(repo_root),
            Arc::clone(&settings),
        ));
        Self::from_env_with_settings_and_auth(repo_root, settings, pi_auth)
    }

    pub fn from_env_with_settings_and_auth(
        repo_root: &Path,
        settings: Arc<SettingsStore>,
        pi_auth: Arc<PiAuthManager>,
    ) -> Self {
        Self::try_from_env_with_settings_and_auth(repo_root, settings, pi_auth)
            .expect("读取 data/pi/prompts.json")
    }

    pub(crate) fn try_from_env_with_settings_and_auth(
        repo_root: &Path,
        settings: Arc<SettingsStore>,
        pi_auth: Arc<PiAuthManager>,
    ) -> Result<Self, String> {
        let root = repo_root.join("data/pi");
        let prompts = Arc::new(Prompts::load(&root)?);
        let runtime = prompts.clone();
        let workspaces = root.join("workspaces");
        let workspaces_for_factory = workspaces.clone();
        let owner_model =
            env::var("PI_OWNER_MODEL").unwrap_or_else(|_| "openclaw/owner-console".into());
        let link_prompt = owner_model
            .strip_prefix("openclaw/")
            .filter(|name| {
                name.starts_with("owner-") && workspace::validate_agent_name(name).is_ok()
            })
            .unwrap_or("owner-console")
            .to_owned();
        let owner_pi_home = env::var_os("PI_HOME").filter(|v| !v.is_empty());
        let auth_for_factory = Arc::clone(&pi_auth);
        let ui_handler: Arc<Mutex<Option<ExtensionUiHandler>>> = Arc::new(Mutex::new(None));
        let ui_for_factory = Arc::clone(&ui_handler);
        let extra_env: Arc<Mutex<BTreeMap<String, String>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let extra_env_for_factory = Arc::clone(&extra_env);
        let link_personas: Arc<Mutex<BTreeMap<String, String>>> = Arc::default();
        let personas_for_factory = Arc::clone(&link_personas);

        let pool = PiRolePool::new(PiRolePoolConfig::default(), move |agent| {
            if let Some(role) = agent.strip_prefix(TASK_PREFIX) {
                let pi_cfg = settings.pi(None);
                auth_for_factory
                    .ensure_provider_ready(&pi_cfg.provider)
                    .map_err(PiError::Config)?;
                let mut config = PiRoleConfig::new(agent, workspaces_for_factory.join(agent));
                config.pi_bin = auth_for_factory.pi_bin();
                config.pi_home = Some(auth_for_factory.agent_dir().to_path_buf());
                if !pi_cfg.provider.is_empty() {
                    config.provider = Some(pi_cfg.provider.clone());
                }
                if !pi_cfg.model.is_empty() {
                    config.model = Some(pi_cfg.model.clone());
                }
                add_provider_key(&mut config, &settings, &pi_cfg.provider);
                if pi_cfg.provider == "deepseek" {
                    pi_auth::sync_deepseek_models_override(auth_for_factory.agent_dir(), &settings)
                        .map_err(PiError::Config)?;
                }
                prepare_task_prompt(&mut config, &runtime.text("tasks", role, TASK_SYSTEM))?;
                return Ok(config);
            }
            // Each unlock has a separate process and no persisted conversation. It keeps the
            // personality of its link's host (SOUL, IDENTITY) and takes the owner instructions
            // (AGENTS, USER); the host's own instructions never become the owner's.
            let link = agent.starts_with(LINK_OWNER);
            let is_owner = agent.starts_with("owner-");
            let persona = if link { personas_for_factory.lock().unwrap().get(agent).cloned() } else { None };
            let source = if link { link_prompt.as_str() } else { agent };
            if workspace::read(&workspaces_for_factory, source)?.is_empty() {
                if is_owner || link {
                    let host = source.replacen("owner-", "host-", 1);
                    workspace::sync_owner(&workspaces_for_factory, &host, source)
                        .map_err(PiError::Config)?;
                } else {
                    workspace::ensure_host(&workspaces_for_factory, agent, agent, "", "")
                        .map_err(PiError::Config)?;
                }
            }
            let sources = workspace::read(&workspaces_for_factory, source)?;
            let mut files = runtime.files(source, sources);
            if let Some(persona) = &persona {
                let host = runtime.files(persona, workspace::read(&workspaces_for_factory, persona)?);
                for key in pi_workspace::SYSTEM_FILES {
                    match host.get(key) {
                        Some(text) => files.insert(key.to_owned(), text.clone()),
                        None => files.remove(key),
                    };
                }
            }
            // one folder per host: unlocks of different links run side by side
            let folder = match &persona {
                Some(persona) => format!("{LINK_OWNER}{persona}"),
                None if link => "link-owner".to_owned(),
                None => agent.to_owned(),
            };
            let dir = pi_workspace::build_from_files(&folder, &root, &files)?;
            let mut config = PiRoleConfig::new(agent, dir);
            if is_owner {
                if let Some(home) = &owner_pi_home {
                    config.pi_home = Some(home.into());
                }
            } else {
                let pi_cfg = settings.pi(None);
                auth_for_factory
                    .ensure_provider_ready(&pi_cfg.provider)
                    .map_err(PiError::Config)?;

                config.pi_bin = auth_for_factory.pi_bin();
                config.pi_home = Some(auth_for_factory.agent_dir().to_path_buf());
                config.system_prompt_mode = SystemPromptMode::Replace;
                config.no_mcp = true;
                if !pi_cfg.provider.is_empty() {
                    config.provider = Some(pi_cfg.provider.clone());
                }
                if !pi_cfg.model.is_empty() {
                    config.model = Some(pi_cfg.model.clone());
                }
                let enabled_tools = pi_cfg.tools.enabled_tool_names();
                config.tools = Some(enabled_tools.clone());
                config.extensions = pi_extensions::host_extensions(pi_cfg.tools.web_search);
                config
                    .extra_env
                    .insert("PI_ALLOWED_TOOLS".to_string(), enabled_tools.join(","));
                config.ui_handler = ui_for_factory.lock().unwrap().clone();
                for (k, v) in extra_env_for_factory.lock().unwrap().iter() {
                    config.extra_env.insert(k.clone(), v.clone());
                }

                add_provider_key(&mut config, &settings, &pi_cfg.provider);
                if pi_cfg.provider == "deepseek" {
                    pi_auth::sync_deepseek_models_override(auth_for_factory.agent_dir(), &settings)
                        .map_err(PiError::Config)?;
                }
            }
            if is_owner || link {
                config.system_prompt_mode = if runtime.text("owner", "mode", "append") == "replace"
                {
                    SystemPromptMode::Replace
                } else {
                    SystemPromptMode::Append
                };
                config.tools = Some(
                    pi_extensions::OWNER_TOOLS
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                );
                config.extensions = pi_extensions::default_extensions();
            }
            if link {
                config.no_session = true;
                config.extra_env.insert(
                    "PI_ALLOWED_TOOLS".into(),
                    pi_extensions::OWNER_TOOLS.join(","),
                );
            }
            Ok(config)
        });

        let initial_gen = pi_auth.auth_generation();
        let mut harness = Self::new(
            env::var("PI_HARNESS").as_deref() == Ok("1"),
            env::var("PI_HARNESS_STRICT").as_deref() == Ok("1"),
            owner_model,
            env::var("PI_OWNER_TOKEN")
                .ok()
                .filter(|raw| !raw.trim().is_empty())
                .and_then(|raw| raw.parse().ok()),
            pool,
        )
        .with_workspaces_dir(workspaces);
        harness.prompts = prompts;
        harness.pi_auth = Some(pi_auth);
        harness.seen_auth_gen.store(initial_gen, Ordering::Release);
        harness.ui_handler = ui_handler;
        harness.extra_env = extra_env;
        harness.link_personas = link_personas;
        Ok(harness)
    }

    pub fn new(
        enabled: bool,
        strict: bool,
        owner_model: String,
        mut owner_token: Option<HeaderValue>,
        pool: PiRolePool,
    ) -> Self {
        if let Some(token) = &mut owner_token {
            token.set_sensitive(true);
        }
        Self {
            enabled,
            strict,
            owner_model,
            owner_token,
            prompts: Arc::new(Prompts::default()),
            workspaces_dir: None,
            pi_auth: None,
            seen_auth_gen: AtomicU64::new(0),
            ui_handler: Arc::new(Mutex::new(None)),
            extra_env: Arc::new(Mutex::new(BTreeMap::new())),
            link_personas: Arc::default(),
            pool,
        }
    }

    pub fn with_workspaces_dir(mut self, dir: PathBuf) -> Self {
        self.workspaces_dir = Some(dir);
        self
    }

    pub fn set_strict(&mut self, strict: bool) {
        self.strict = strict;
    }

    /// Install or clear an `ExtensionUiHandler` (used by `tool-guard.ts` `ctx.ui.confirm`).
    pub fn set_ui_handler(&self, handler: Option<ExtensionUiHandler>) {
        *self.ui_handler.lock().unwrap() = handler;
    }

    /// Set an additional environment variable passed to spawned host Pi processes.
    pub fn set_extra_env(&self, key: impl Into<String>, value: impl Into<String>) {
        self.extra_env
            .lock()
            .unwrap()
            .insert(key.into(), value.into());
    }

    pub fn strict(&self) -> bool {
        self.strict
    }

    pub(crate) fn owner_agent(&self) -> &str {
        self.owner_model
            .strip_prefix("openclaw/")
            .filter(|name| {
                name.starts_with("owner-") && workspace::validate_agent_name(name).is_ok()
            })
            .unwrap_or("owner-console")
    }

    pub(crate) async fn reload_prompts<'a>(
        &self,
        group: &str,
        keys: impl Iterator<Item = &'a String>,
    ) {
        if group == "owner" || group == self.owner_agent() {
            for name in self.pool.known_agents().await {
                if name.starts_with(LINK_OWNER) {
                    self.pool.remove(&name).await;
                }
            }
        }
        match group {
            "tasks" => {
                for role in keys {
                    self.pool.remove(&task_agent(role)).await;
                }
            }
            "hosts" => {
                for name in self.pool.known_agents().await {
                    if name.starts_with("host-") || name.starts_with("role-") {
                        self.pool.remove(&name).await;
                    }
                }
            }
            "owner" => {
                self.pool.remove(self.owner_agent()).await;
            }
            "live" | "format" => {}
            _ => {
                self.pool.remove(group).await;
            }
        }
    }

    /// An unlocked link's owner agent speaks with the personality of `persona`, its link's host
    /// (or role) agent. Called before the agent's first turn starts its process.
    pub(crate) fn start_link_owner(&self, agent: &str, persona: String) {
        self.link_personas.lock().unwrap().insert(agent.to_owned(), persona);
    }

    pub(crate) fn end_link_owner(self: &Arc<Self>, agent: String) {
        self.link_personas.lock().unwrap().remove(&agent);
        let harness = self.clone();
        tokio::spawn(async move {
            harness.pool.remove(&agent).await;
        });
    }

    pub async fn stop_all(&self) {
        self.pool.stop_all().await;
    }

    pub fn authorized_model(&self, headers: &HeaderMap) -> Option<&str> {
        let expected = self.owner_token.as_ref()?;
        let supplied = headers.get(OWNER_TOKEN_HEADER)?;
        let expected = expected.as_bytes();
        let supplied = supplied.as_bytes();
        let matches = !expected.is_empty()
            && expected.len() == supplied.len()
            && expected
                .iter()
                .zip(supplied)
                .fold(0, |diff, (a, b)| diff | (a ^ b))
                == 0;
        if matches && self.agent(&self.owner_model, None).is_some() {
            Some(&self.owner_model)
        } else {
            None
        }
    }

    pub(crate) fn agent<'a>(&self, model: &'a str, tools: Option<&[Value]>) -> Option<&'a str> {
        if !self.enabled || !tools.unwrap_or_default().is_empty() {
            return None;
        }
        let suffix = model.strip_prefix(OWNER_PREFIX)?;
        let agent = model.strip_prefix("openclaw/")?;
        if suffix.is_empty()
            || suffix.contains(['/', '\\'])
            || workspace::validate_agent_name(agent).is_err()
        {
            return None;
        }
        Some(agent)
    }

    /// Returns None to select the configured Rust provider once.
    pub async fn complete(
        &self,
        model: &str,
        prompt: &str,
        tools: Option<&[Value]>,
        timeout: Duration,
    ) -> Result<Option<AskResult>, NotRunning> {
        self.ask(model, prompt, tools, timeout, |_| {}).await
    }

    /// Forward Pi's deltas as they arrive and complete the final message on success.
    /// A later failure can still trigger provider fallback.
    pub(crate) async fn stream(
        &self,
        model: &str,
        prompt: &str,
        tools: Option<&[Value]>,
        timeout: Duration,
        text: &UnboundedSender<String>,
    ) -> Result<Option<AskResult>, NotRunning> {
        self.ask(model, prompt, tools, timeout, |progress| {
            if let PiProgress::Text(chunk) = progress
                && !chunk.is_empty()
            {
                let _ = text.send(chunk.to_owned());
            }
        })
        .await
    }

    /// Run a host dialogue turn on the Pi role pipeline (used when `settings.host_mode == "pi"`).
    pub async fn complete_host(
        &self,
        agent: &str,
        profile: &HostProfile<'_>,
        prompt: &str,
        timeout: Duration,
    ) -> Result<HostPiOutcome, NotRunning> {
        self.ask_host(agent, profile, prompt, timeout, |_| {}).await
    }

    /// Stream a host dialogue turn through the Pi role pipeline: its text to `text`, and the
    /// name of each tool it starts to `tool_starts`.
    pub(crate) async fn stream_host(
        &self,
        agent: &str,
        profile: &HostProfile<'_>,
        prompt: &str,
        timeout: Duration,
        text: &UnboundedSender<String>,
        tool_starts: Option<&UnboundedSender<String>>,
    ) -> Result<HostPiOutcome, NotRunning> {
        self.ask_host(agent, profile, prompt, timeout, |progress| match progress {
            PiProgress::Text(chunk) if !chunk.is_empty() => {
                let _ = text.send(chunk.to_owned());
            }
            PiProgress::ToolStart(name) => {
                if let Some(tx) = tool_starts {
                    let _ = tx.send(name.to_owned());
                }
            }
            PiProgress::Text(_) => {}
        })
        .await
    }

    async fn ask(
        &self,
        model: &str,
        prompt: &str,
        tools: Option<&[Value]>,
        timeout: Duration,
        on_progress: impl FnMut(PiProgress<'_>) + Send,
    ) -> Result<Option<AskResult>, NotRunning> {
        let Some(agent) = self.agent(model, tools) else {
            return Ok(None);
        };
        let reason = match self
            .pool
            .ask_with_progress(agent, prompt, Some(timeout), on_progress)
            .await
        {
            Ok(reply) if reply.aborted => "Pi turn was aborted".into(),
            Ok(reply) if reply.text.trim().is_empty() => "Pi returned an empty answer".into(),
            Ok(reply) => return Ok(Some(reply)),
            Err(error) => error.to_string(),
        };
        tracing::warn!(agent, strict = self.strict, %reason, "PI_HARNESS request failed");
        if self.strict {
            return Err(NotRunning(reason));
        }
        Ok(None)
    }

    /// Pi roles started before a login or logout still hold the old credentials: start them again.
    async fn restart_on_new_login(&self) {
        if let Some(auth) = &self.pi_auth {
            let current_gen = auth.auth_generation();
            if self.seen_auth_gen.swap(current_gen, Ordering::AcqRel) != current_gen {
                self.pool.stop_all().await;
            }
        }
    }

    /// One job for the app on settings role `role`'s task role ([`TASK_PREFIX`]), with pictures
    /// sent along. No fallback here: the caller decides where to go next (services::llm_route).
    pub async fn complete_task(
        &self,
        role: &str,
        prompt: &str,
        images: &[PiImage],
        timeout: Duration,
    ) -> Result<String, String> {
        self.restart_on_new_login().await;
        let agent = task_agent(role);
        let reason = match self
            .pool
            .ask_task(&agent, prompt, images, Some(timeout))
            .await
        {
            Ok(reply) if reply.aborted => "Pi turn was aborted".to_string(),
            Ok(reply) if reply.text.trim().is_empty() => "Pi returned an empty answer".to_string(),
            Ok(reply) => return Ok(reply.text),
            Err(error) => error.to_string(),
        };
        let reason = match &self.pi_auth {
            Some(auth) => auth.redact(&reason),
            None => pi_auth::redact_secrets(&reason, &[]),
        };
        tracing::warn!(agent, %reason, "Pi task failed");
        Err(reason)
    }

    async fn ask_host(
        &self,
        agent: &str,
        profile: &HostProfile<'_>,
        prompt: &str,
        timeout: Duration,
        on_progress: impl FnMut(PiProgress<'_>) + Send,
    ) -> Result<HostPiOutcome, NotRunning> {
        if let Err(err) = workspace::validate_agent_name(agent) {
            let reason = err.to_string();
            tracing::warn!(
                agent,
                mode = "pi",
                strict = self.strict,
                fallback = !self.strict,
                %reason,
                "host Pi request rejected invalid agent name"
            );
            if self.strict {
                return Err(NotRunning(reason));
            }
            return Ok(HostPiOutcome::Fallback(PiFallback {
                agent: agent.to_string(),
                reason,
            }));
        }
        self.restart_on_new_login().await;
        let link_owner = agent.starts_with(LINK_OWNER);
        // a link owner keeps its host's personality: that host may not have spoken through Pi yet
        let persona = if link_owner {
            self.link_personas.lock().unwrap().get(agent).cloned()
        } else {
            Some(agent.to_owned())
        };
        if let (Some(ws), Some(persona)) = (&self.workspaces_dir, persona) {
            if let Err(err) = workspace::ensure_host(
                ws,
                &persona,
                profile.name,
                profile.intro,
                profile.system_prompt,
            ) {
                tracing::warn!(agent, %err, "failed to prepare host Pi workspace");
            }
        }
        let raw_reason = match self
            .pool
            .ask_with_progress(agent, prompt, Some(timeout), on_progress)
            .await
        {
            Ok(reply) if reply.aborted => "Pi turn was aborted".into(),
            Ok(reply) if reply.text.trim().is_empty() => "Pi returned an empty answer".into(),
            Ok(reply) => {
                tracing::info!(
                    agent,
                    mode = "pi",
                    backend = "pi",
                    fallback = false,
                    "host Pi turn completed"
                );
                return Ok(HostPiOutcome::Reply(reply));
            }
            Err(error) => error.to_string(),
        };
        let reason = match &self.pi_auth {
            Some(auth) => auth.redact(&raw_reason),
            None => pi_auth::redact_secrets(&raw_reason, &[]),
        };
        tracing::warn!(
            agent,
            mode = "pi",
            strict = self.strict || link_owner,
            fallback = !self.strict && !link_owner,
            %reason,
            "host Pi turn failed"
        );
        if self.strict || link_owner {
            return Err(NotRunning(reason));
        }
        Ok(HostPiOutcome::Fallback(PiFallback {
            agent: agent.to_string(),
            reason,
        }))
    }
}
