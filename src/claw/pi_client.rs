//! Pi RPC client (`PiRole`) and per-role process pool (`PiRolePool`).
//!
//! Implements §3.3 item 2 of the pi vs OpenClaw harness report for `tuqu-avatar`:
//! - Spawns `pi --mode rpc` with raw binary stdin/stdout/stderr pipes.
//! - Reads stdout strictly as a byte stream split only on LF (`\n`, stripping an optional
//!   preceding `\r`), never treating Unicode line/paragraph separators (`U+2028`/`U+2029`)
//!   inside JSON strings as record boundaries.
//! - Streams and collects `message_update` (`text_delta`), `message_end`,
//!   `tool_execution_start`, `tool_execution_end`, and `agent_settled` events (and honors
//!   `prompt` responses with `data.disposition == "handled"`).
//! - Handles the `extension_ui_request` -> host callback -> `extension_ui_response` subprotocol.
//! - Supports `start`, `get_state`, `ask`, `stream`, `stop`, `restart`, `alive`, `poll`, and
//!   kills + reaps the subprocess on timeout.
//! - `PiRolePool` lazily starts, reuses, health-checks, reaps, and bounds per-role processes.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Instant as TokioInstant, sleep, timeout, timeout_at};

const MAX_STDERR_BYTES: usize = 16 * 1024;
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(3);

/// Error returned by [`PiRole`] and [`PiRolePool`] operations.
#[derive(Debug)]
pub enum PiError {
    Io(std::io::Error),
    NotStarted,
    Timeout {
        role: String,
        operation: String,
        timeout: Duration,
        stderr: String,
    },
    ProcessExited {
        role: String,
        status: Option<ExitStatus>,
        stderr: String,
    },
    RpcError {
        role: String,
        command: String,
        error: String,
    },
    Protocol {
        role: String,
        detail: String,
    },
    PoolLimitReached {
        max_roles: usize,
        active: usize,
    },
    Config(String),
}

impl fmt::Display for PiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PiError::Io(e) => write!(f, "pi I/O error: {e}"),
            PiError::NotStarted => write!(f, "pi role process is not started"),
            PiError::Timeout {
                role,
                operation,
                timeout,
                stderr,
            } => {
                write!(
                    f,
                    "pi role '{role}' timed out during {operation} after {} ms",
                    timeout.as_millis()
                )?;
                if !stderr.trim().is_empty() {
                    write!(f, "; stderr: {}", stderr.trim())?;
                }
                Ok(())
            }
            PiError::ProcessExited {
                role,
                status,
                stderr,
            } => {
                write!(f, "pi role '{role}' exited unexpectedly ({status:?})")?;
                if !stderr.trim().is_empty() {
                    write!(f, "; stderr: {}", stderr.trim())?;
                }
                Ok(())
            }
            PiError::RpcError {
                role,
                command,
                error,
            } => write!(f, "pi role '{role}' RPC '{command}' failed: {error}"),
            PiError::Protocol { role, detail } => {
                write!(f, "pi role '{role}' protocol error: {detail}")
            }
            PiError::PoolLimitReached { max_roles, active } => write!(
                f,
                "pi role pool limit reached ({active}/{max_roles} active roles)"
            ),
            PiError::Config(msg) => write!(f, "pi config error: {msg}"),
        }
    }
}

impl std::error::Error for PiError {}

impl From<std::io::Error> for PiError {
    fn from(value: std::io::Error) -> Self {
        PiError::Io(value)
    }
}

/// How `<role>/SYSTEM.md` is passed to pi.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemPromptMode {
    /// `--system-prompt <path>` (replaces pi's default coding-assistant prompt; use for hosts).
    Replace,
    /// `--append-system-prompt <path>` (appends to pi's default prompt; use for owner/coding roles).
    Append,
    /// Do not pass a system prompt flag.
    None,
}

/// Request received from pi's `extension_ui_request` RPC subprotocol.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionUiRequest {
    pub id: String,
    pub method: String,
    pub raw: Value,
}

impl ExtensionUiRequest {
    /// Dialog methods block pi until the host writes an `extension_ui_response` with matching `id`.
    pub fn is_dialog(&self) -> bool {
        matches!(
            self.method.as_str(),
            "select" | "confirm" | "input" | "editor"
        )
    }

    pub fn title(&self) -> Option<&str> {
        self.raw.get("title").and_then(Value::as_str)
    }

    pub fn message(&self) -> Option<&str> {
        self.raw.get("message").and_then(Value::as_str)
    }

    pub fn options(&self) -> Vec<String> {
        self.raw
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Host decision returned by an [`ExtensionUiHandler`] for an [`ExtensionUiRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionUiReply {
    /// For `confirm` dialogs (`{"type":"extension_ui_response","id":...,"confirmed":bool}`).
    Confirmed(bool),
    /// For `select`, `input`, and `editor` dialogs (`{"type":"extension_ui_response","id":...,"value":...}`).
    Value(String),
    /// Dismiss any dialog (`{"type":"extension_ui_response","id":...,"cancelled":true}`).
    Cancelled,
    /// For fire-and-forget methods (`notify`, `setStatus`, ...); writes nothing to stdin.
    Ignore,
}

type UiHandlerFuture = Pin<Box<dyn Future<Output = ExtensionUiReply> + Send>>;

/// Host callback invoked whenever pi emits an `extension_ui_request`.
#[derive(Clone)]
pub struct ExtensionUiHandler {
    func: Arc<dyn Fn(ExtensionUiRequest) -> UiHandlerFuture + Send + Sync>,
}

impl ExtensionUiHandler {
    /// Create a synchronous UI callback.
    pub fn sync<F>(f: F) -> Self
    where
        F: Fn(ExtensionUiRequest) -> ExtensionUiReply + Send + Sync + 'static,
    {
        let f = Arc::new(f);
        Self {
            func: Arc::new(move |req| {
                let f = Arc::clone(&f);
                Box::pin(async move { f(req) })
            }),
        }
    }

    /// Create an async UI callback (useful when awaiting a console confirmation channel).
    pub fn async_fn<F, Fut>(f: F) -> Self
    where
        F: Fn(ExtensionUiRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ExtensionUiReply> + Send + 'static,
    {
        let f = Arc::new(f);
        Self {
            func: Arc::new(move |req| Box::pin(f(req))),
        }
    }

    pub async fn handle(&self, req: ExtensionUiRequest) -> ExtensionUiReply {
        (self.func)(req).await
    }
}

impl fmt::Debug for ExtensionUiHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ExtensionUiHandler(..)")
    }
}

/// Launch configuration for one [`PiRole`] subprocess.
#[derive(Debug, Clone)]
pub struct PiRoleConfig {
    pub name: String,
    pub role_dir: PathBuf,
    pub pi_bin: PathBuf,
    /// Optional arguments placed before `--mode rpc` (e.g. a Python script path when `pi_bin` is `python3`).
    pub prefix_args: Vec<String>,
    pub pi_home: Option<PathBuf>,
    pub session_dir: Option<PathBuf>,
    pub no_session: bool,
    pub system_prompt_mode: SystemPromptMode,
    pub system_prompt_path: Option<PathBuf>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// `None`: omit flag; `Some(empty)`: `--no-tools`; `Some(non_empty)`: `--tools a,b`.
    pub tools: Option<Vec<String>>,
    pub extensions: Vec<PathBuf>,
    pub offline: bool,
    pub no_extensions_discovery: bool,
    pub no_skills: bool,
    pub no_prompt_templates: bool,
    pub no_themes: bool,
    pub no_context_files: bool,
    pub no_approve: bool,
    pub no_mcp: bool,
    pub extra_args: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    pub start_timeout: Duration,
    pub default_ask_timeout: Duration,
    pub stop_grace: Duration,
    pub ui_handler: Option<ExtensionUiHandler>,
}

impl PiRoleConfig {
    /// Default configuration rooted at `role_dir` (e.g. produced by `pi_workspace::build`).
    pub fn new(name: impl Into<String>, role_dir: impl Into<PathBuf>) -> Self {
        let role_dir = role_dir.into();
        let pi_bin = super::pi_auth::resolve_pi_bin();
        Self {
            name: name.into(),
            pi_home: Some(role_dir.join("pi-home")),
            session_dir: Some(role_dir.join("sessions")),
            system_prompt_path: Some(role_dir.join("SYSTEM.md")),
            role_dir,
            pi_bin,
            prefix_args: Vec::new(),
            no_session: false,
            system_prompt_mode: SystemPromptMode::Replace,
            provider: None,
            model: None,
            tools: None,
            extensions: Vec::new(),
            offline: true,
            no_extensions_discovery: true,
            no_skills: true,
            no_prompt_templates: true,
            no_themes: true,
            no_context_files: false,
            no_approve: true,
            no_mcp: false,
            extra_args: Vec::new(),
            extra_env: BTreeMap::new(),
            start_timeout: Duration::from_secs(20),
            default_ask_timeout: Duration::from_secs(120),
            stop_grace: Duration::from_secs(3),
            ui_handler: None,
        }
    }

    /// Build the CLI argument list for spawning `pi --mode rpc`.
    pub fn build_args(&self) -> Vec<String> {
        let mut args = self.prefix_args.clone();
        args.push("--mode".to_string());
        args.push("rpc".to_string());

        if let Some(ref provider) = self.provider {
            args.push("--provider".to_string());
            args.push(provider.clone());
        }
        if let Some(ref model) = self.model {
            args.push("--model".to_string());
            args.push(model.clone());
        }
        if let Some(ref pi_home) = self.pi_home {
            args.push("--agent-dir".to_string());
            args.push(pi_home.to_string_lossy().into_owned());
        }
        if self.no_session {
            args.push("--no-session".to_string());
        } else if let Some(ref session_dir) = self.session_dir {
            args.push("--session-dir".to_string());
            args.push(session_dir.to_string_lossy().into_owned());
        }

        if let Some(ref prompt_path) = self.system_prompt_path {
            if prompt_path.is_file() {
                match self.system_prompt_mode {
                    SystemPromptMode::Replace => {
                        args.push("--system-prompt".to_string());
                        args.push(prompt_path.to_string_lossy().into_owned());
                    }
                    SystemPromptMode::Append => {
                        args.push("--append-system-prompt".to_string());
                        args.push(prompt_path.to_string_lossy().into_owned());
                    }
                    SystemPromptMode::None => {}
                }
            }
        }

        if let Some(ref tools) = self.tools {
            if tools.is_empty() {
                args.push("--no-tools".to_string());
            } else {
                args.push("--tools".to_string());
                args.push(tools.join(","));
            }
        }

        if self.no_extensions_discovery {
            args.push("--no-extensions".to_string());
        }
        for ext in &self.extensions {
            args.push("-e".to_string());
            args.push(ext.to_string_lossy().into_owned());
        }
        if self.no_skills {
            args.push("--no-skills".to_string());
        }
        if self.no_prompt_templates {
            args.push("--no-prompt-templates".to_string());
        }
        if self.no_themes {
            args.push("--no-themes".to_string());
        }
        if self.no_context_files {
            args.push("--no-context-files".to_string());
        }
        if self.no_approve {
            args.push("--no-approve".to_string());
        }
        if self.no_mcp {
            args.push("--no-mcp".to_string());
        }
        if self.offline {
            args.push("--offline".to_string());
        }

        args.extend(self.extra_args.iter().cloned());
        args
    }

    /// Build environment overrides for the subprocess, ensuring `NO_PROXY` covers loopback.
    pub fn build_env(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        if let Some(ref pi_home) = self.pi_home {
            out.insert(
                "PI_CODING_AGENT_DIR".to_string(),
                pi_home.to_string_lossy().into_owned(),
            );
        }
        if self.offline {
            out.insert("PI_OFFLINE".to_string(), "1".to_string());
        }
        out.insert("PI_TELEMETRY".to_string(), "0".to_string());
        out.insert("PI_SKIP_VERSION_CHECK".to_string(), "1".to_string());

        let existing = env::var("NO_PROXY")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| env::var("no_proxy").ok().filter(|v| !v.is_empty()))
            .unwrap_or_default();
        let merged_no_proxy = merge_no_proxy(&existing, &["127.0.0.1", "localhost"]);
        out.insert("NO_PROXY".to_string(), merged_no_proxy.clone());
        out.insert("no_proxy".to_string(), merged_no_proxy);

        for (k, v) in &self.extra_env {
            out.insert(k.clone(), v.clone());
        }
        out
    }
}

fn merge_no_proxy(existing: &str, required: &[&str]) -> String {
    let mut items: Vec<String> = existing
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    for &entry in required {
        if !items.iter().any(|it| it.eq_ignore_ascii_case(entry)) {
            items.push(entry.to_string());
        }
    }
    items.join(",")
}

/// RPC command response record (`type == "response"`).
#[derive(Debug, Clone)]
pub struct RpcResponse {
    pub id: Option<String>,
    pub command: String,
    pub success: bool,
    pub data: Value,
    pub error: Option<String>,
    pub raw: Value,
    pub elapsed: Duration,
}

/// One tool execution observed during a prompt turn.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolExecution {
    pub tool_call_id: String,
    pub tool_name: String,
    pub args: Value,
    pub result: Option<Value>,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
}

/// What a turn reports while it runs, to the callback of [`PiRolePool::ask_with_progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiProgress<'a> {
    /// A piece of the assistant's text.
    Text(&'a str),
    /// A tool (its name) starts running.
    ToolStart(&'a str),
}

/// How much longer than its timeout a turn that uses tools may run: each tool start gives the
/// turn its full timeout again (a search, then reading a page, then the answer each need a model
/// round), but never more than this many timeouts in all.
pub const TOOL_TURN_TIMEOUTS: u32 = 3;

/// Streamed event yielded by [`PiRole::stream`].
#[derive(Debug, Clone)]
pub enum PiEvent {
    TextDelta {
        content_index: Option<u64>,
        delta: String,
    },
    MessageEnd {
        role: String,
        text: Option<String>,
        stop_reason: Option<String>,
        error_message: Option<String>,
        raw: Value,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: Value,
        is_error: bool,
        duration_ms: Option<u64>,
    },
    ExtensionUiRequest(ExtensionUiRequest),
    PromptHandled {
        disposition: String,
        data: Value,
    },
    AgentSettled {
        aborted: bool,
    },
    Other(Value),
}

/// A picture sent with a prompt (pi's `ImageContent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiImage {
    pub mime: String,
    /// base64
    pub data: String,
}

impl PiImage {
    fn to_json(&self) -> Value {
        json!({"type": "image", "data": self.data, "mimeType": self.mime})
    }
}

/// Aggregated result returned by [`PiRole::ask`].
#[derive(Debug, Clone)]
pub struct AskResult {
    pub role: String,
    /// Authoritative final assistant text (from `message_end`, falling back to `delta_text`).
    pub text: String,
    /// Concatenation of all `message_update/text_delta` chunks received in the turn.
    pub delta_text: String,
    /// Individual `text_delta` chunks in arrival order.
    pub deltas: Vec<String>,
    pub tools: Vec<ToolExecution>,
    pub ui_requests: Vec<ExtensionUiRequest>,
    pub disposition: Option<String>,
    pub aborted: bool,
    pub elapsed: Duration,
}

enum ReaderMsg {
    Record(Value),
    Malformed(String),
    Eof,
}

struct ChildSlot {
    child: Option<Child>,
    pid: Option<u32>,
    last_exit_status: Option<ExitStatus>,
}

impl ChildSlot {
    fn new() -> Self {
        Self {
            child: None,
            pid: None,
            last_exit_status: None,
        }
    }

    fn poll(&mut self) -> Option<ExitStatus> {
        if let Some(ref mut child) = self.child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.last_exit_status = Some(status);
                    self.child = None;
                }
                Ok(None) => return None,
                Err(_) => {
                    self.child = None;
                }
            }
        }
        self.last_exit_status
    }

    fn alive(&mut self) -> bool {
        if self.child.is_none() {
            return false;
        }
        self.poll().is_none() && self.child.is_some()
    }
}

struct IoHandles {
    stdin: Option<ChildStdin>,
    stdout_rx: mpsc::UnboundedReceiver<ReaderMsg>,
    stdout_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
}

/// Single long-lived `pi --mode rpc` subprocess bound to one role.
pub struct PiRole {
    config: PiRoleConfig,
    child_slot: Arc<StdMutex<ChildSlot>>,
    stderr_buf: Arc<StdMutex<Vec<u8>>>,
    io: Arc<AsyncMutex<Option<IoHandles>>>,
    op_lock: Arc<AsyncMutex<()>>,
    seq: AtomicU64,
    busy: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    last_used: Arc<StdMutex<Instant>>,
}

impl fmt::Debug for PiRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PiRole")
            .field("name", &self.config.name)
            .field("pid", &self.pid())
            .field("alive", &self.alive())
            .finish()
    }
}

impl PiRole {
    /// Construct a new (not yet started) role client.
    pub fn new(config: PiRoleConfig) -> Self {
        Self {
            config,
            child_slot: Arc::new(StdMutex::new(ChildSlot::new())),
            stderr_buf: Arc::new(StdMutex::new(Vec::new())),
            io: Arc::new(AsyncMutex::new(None)),
            op_lock: Arc::new(AsyncMutex::new(())),
            seq: AtomicU64::new(1),
            busy: Arc::new(AtomicBool::new(false)),
            dirty: Arc::new(AtomicBool::new(false)),
            last_used: Arc::new(StdMutex::new(Instant::now())),
        }
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub fn config(&self) -> &PiRoleConfig {
        &self.config
    }

    /// Timestamp of the most recent start, pool checkout, or RPC turn completion.
    pub fn last_used(&self) -> Instant {
        *self.last_used.lock().unwrap()
    }

    pub(crate) fn touch(&self) {
        *self.last_used.lock().unwrap() = Instant::now();
    }

    /// PID of the currently running (or last started) child process.
    pub fn pid(&self) -> Option<u32> {
        let mut slot = self.child_slot.lock().unwrap();
        let _ = slot.poll();
        slot.pid
    }

    /// Non-blocking exit status check (mirrors `subprocess.Popen.poll()`).
    ///
    /// Returns `None` while the process is running (or before `start`), and `Some(ExitStatus)`
    /// once it has exited or been killed.
    pub fn poll(&self) -> Option<ExitStatus> {
        let mut slot = self.child_slot.lock().unwrap();
        slot.poll()
    }

    /// Returns `true` iff the child process has been started and has not exited yet.
    pub fn alive(&self) -> bool {
        let mut slot = self.child_slot.lock().unwrap();
        slot.alive()
    }

    /// Returns `true` when an `ask`/`stream` turn is currently in progress.
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// Recent diagnostic text captured from the child's stderr.
    pub fn stderr_tail(&self) -> String {
        let guard = self.stderr_buf.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
    }

    fn next_id(&self, prefix: &str) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{n}")
    }

    /// Start the `pi --mode rpc` subprocess and verify readiness with `get_state`.
    ///
    /// If the process is already alive, this is a no-op returning `Ok(())`.
    pub async fn start(&self) -> Result<(), PiError> {
        let _op = self.op_lock.lock().await;
        self.start_locked().await
    }

    async fn start_locked(&self) -> Result<(), PiError> {
        if self.alive() {
            return Ok(());
        }

        // Clean up any leftover handles from a previous exited run before respawning.
        self.cleanup_io_locked().await;

        std::fs::create_dir_all(&self.config.role_dir)?;
        if let Some(ref pi_home) = self.config.pi_home {
            std::fs::create_dir_all(pi_home)?;
        }
        if !self.config.no_session {
            if let Some(ref session_dir) = self.config.session_dir {
                std::fs::create_dir_all(session_dir)?;
            }
        }

        {
            let mut stderr = self.stderr_buf.lock().unwrap();
            stderr.clear();
        }

        let mut cmd = Command::new(&self.config.pi_bin);
        cmd.args(self.config.build_args())
            .current_dir(&self.config.role_dir)
            .envs(self.config.build_env())
            .env_remove("PI_OWNER_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| PiError::Config("failed to open binary stdin pipe".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PiError::Config("failed to open binary stdout pipe".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| PiError::Config("failed to open binary stderr pipe".into()))?;

        let (tx, rx) = mpsc::unbounded_channel();
        let stdout_task = tokio::spawn(run_lf_stdout_reader(stdout, tx));
        let stderr_buf = Arc::clone(&self.stderr_buf);
        let stderr_task = tokio::spawn(run_stderr_drain(stderr, stderr_buf));

        {
            let mut slot = self.child_slot.lock().unwrap();
            slot.child = Some(child);
            slot.pid = pid;
            slot.last_exit_status = None;
        }
        {
            let mut io = self.io.lock().await;
            *io = Some(IoHandles {
                stdin: Some(stdin),
                stdout_rx: rx,
                stdout_task: Some(stdout_task),
                stderr_task: Some(stderr_task),
            });
        }
        self.dirty.store(false, Ordering::Release);

        // Verify RPC readiness with `get_state`.
        if let Err(err) = self
            .send_command_locked("get_state", None, Some(self.config.start_timeout))
            .await
        {
            self.force_kill_and_reap().await;
            return Err(err);
        }

        self.touch();
        Ok(())
    }

    /// Issue a `get_state` RPC command and await the correlated response.
    pub async fn get_state(&self, req_timeout: Option<Duration>) -> Result<RpcResponse, PiError> {
        let _op = self.op_lock.lock().await;
        if self.dirty.swap(false, Ordering::AcqRel) {
            self.recover_dirty_locked(false).await?;
        }
        self.send_command_locked("get_state", None, req_timeout).await
    }

    /// Issue a `new_session` RPC command to reset the conversation history in-place.
    pub async fn new_session(&self, req_timeout: Option<Duration>) -> Result<RpcResponse, PiError> {
        let _op = self.op_lock.lock().await;
        if self.dirty.swap(false, Ordering::AcqRel) {
            self.recover_dirty_locked(false).await?;
        }
        self.send_command_locked("new_session", None, req_timeout).await
    }

    /// Issue an `abort` RPC command and wait for the session to become idle.
    pub async fn abort(&self, req_timeout: Option<Duration>) -> Result<RpcResponse, PiError> {
        let _op = self.op_lock.lock().await;
        self.dirty.store(false, Ordering::Release);
        self.send_command_locked("abort", None, req_timeout).await
    }

    async fn send_command_locked(
        &self,
        cmd_type: &str,
        extra: Option<Value>,
        req_timeout: Option<Duration>,
    ) -> Result<RpcResponse, PiError> {
        if !self.alive() {
            return Err(PiError::NotStarted);
        }
        let dur = req_timeout.unwrap_or(self.config.start_timeout);
        let started = Instant::now();
        let deadline = TokioInstant::now() + dur;
        let req_id = self.next_id(cmd_type);

        self.drain_stale_records().await;
        let mut payload = json!({ "id": req_id, "type": cmd_type });
        if let (Some(dst), Some(Value::Object(src))) = (payload.as_object_mut(), extra) {
            for (k, v) in src {
                dst.insert(k, v);
            }
        }
        self.write_json_line(&payload).await?;

        loop {
            let msg = match timeout_at(deadline, self.recv_reader_msg()).await {
                Ok(Some(m)) => m,
                Ok(None) => {
                    let status = self.wait_reap_after_eof().await;
                    return Err(PiError::ProcessExited {
                        role: self.config.name.clone(),
                        status,
                        stderr: self.stderr_tail(),
                    });
                }
                Err(_) => {
                    self.force_kill_and_reap().await;
                    return Err(PiError::Timeout {
                        role: self.config.name.clone(),
                        operation: cmd_type.to_string(),
                        timeout: dur,
                        stderr: self.stderr_tail(),
                    });
                }
            };

            match msg {
                ReaderMsg::Eof => {
                    let status = self.wait_reap_after_eof().await;
                    return Err(PiError::ProcessExited {
                        role: self.config.name.clone(),
                        status,
                        stderr: self.stderr_tail(),
                    });
                }
                ReaderMsg::Malformed(raw) => {
                    tracing::warn!(role = %self.config.name, raw = %raw, "ignoring malformed JSONL line from pi stdout");
                    continue;
                }
                ReaderMsg::Record(val) => {
                    if val.get("type").and_then(Value::as_str) == Some("extension_ui_request") {
                        self.handle_extension_ui_record(&val).await?;
                        continue;
                    }
                    if val.get("type").and_then(Value::as_str) == Some("response") {
                        let resp_id = val.get("id").and_then(Value::as_str).map(ToString::to_string);
                        let cmd = val
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let matches = resp_id.as_deref() == Some(req_id.as_str())
                            || (resp_id.is_none() && cmd == cmd_type);
                        if matches {
                            let success =
                                val.get("success").and_then(Value::as_bool).unwrap_or(false);
                            let error = val
                                .get("error")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                            let data = val.get("data").cloned().unwrap_or(Value::Null);
                            if !success {
                                return Err(PiError::RpcError {
                                    role: self.config.name.clone(),
                                    command: cmd,
                                    error: error.unwrap_or_else(|| "unknown error".to_string()),
                                });
                            }
                            self.touch();
                            return Ok(RpcResponse {
                                id: resp_id,
                                command: cmd,
                                success,
                                data,
                                error,
                                raw: val,
                                elapsed: started.elapsed(),
                            });
                        }
                    }
                }
            }
        }
    }

    /// Clean up an interrupted `PiEventStream` that was dropped before `agent_settled`.
    ///
    /// First drains buffered records; if `agent_settled` had not already arrived, sends an `abort`
    /// command and waits up to `stop_grace` for idle confirmation. If the process does not respond
    /// in time and `restart_on_failure` is `true`, restarts it cleanly.
    async fn recover_dirty_locked(&self, restart_on_failure: bool) -> Result<(), PiError> {
        if !self.alive() {
            return Ok(());
        }

        let mut already_settled = false;
        {
            let mut io = self.io.lock().await;
            if let Some(ref mut handles) = *io {
                while let Ok(msg) = handles.stdout_rx.try_recv() {
                    if let ReaderMsg::Record(val) = msg {
                        if val.get("type").and_then(Value::as_str) == Some("agent_settled") {
                            already_settled = true;
                        }
                    }
                }
            }
        }
        if already_settled {
            return Ok(());
        }

        let abort_id = self.next_id("abort");
        if self
            .write_json_line(&json!({ "id": abort_id, "type": "abort" }))
            .await
            .is_err()
        {
            if restart_on_failure {
                self.force_kill_and_reap().await;
                return self.start_locked().await;
            }
            return Ok(());
        }

        let deadline = TokioInstant::now() + self.config.stop_grace;
        loop {
            match timeout_at(deadline, self.recv_reader_msg()).await {
                Ok(Some(ReaderMsg::Record(val))) => {
                    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
                    if kind == "extension_ui_request" {
                        let req = parse_extension_ui_request(&val);
                        if req.is_dialog() {
                            let resp =
                                build_extension_ui_response(&req.id, ExtensionUiReply::Cancelled);
                            let _ = self.write_json_line(&resp).await;
                        }
                        continue;
                    }
                    if kind == "response" {
                        let resp_id = val.get("id").and_then(Value::as_str);
                        let cmd = val.get("command").and_then(Value::as_str).unwrap_or("");
                        if resp_id == Some(abort_id.as_str())
                            || (resp_id.is_none() && cmd == "abort")
                        {
                            self.drain_stale_records().await;
                            return Ok(());
                        }
                    }
                }
                Ok(Some(ReaderMsg::Malformed(_))) => continue,
                Ok(Some(ReaderMsg::Eof)) | Ok(None) | Err(_) => {
                    self.force_kill_and_reap().await;
                    if restart_on_failure {
                        return self.start_locked().await;
                    }
                    return Err(PiError::ProcessExited {
                        role: self.config.name.clone(),
                        status: self.poll(),
                        stderr: self.stderr_tail(),
                    });
                }
            }
        }
    }

    /// Send a prompt and return an event stream that yields [`PiEvent`] items as they arrive.
    ///
    /// Automatically dispatches `extension_ui_request` callbacks and kills + reaps the subprocess
    /// if the turn exceeds `req_timeout`.
    pub async fn stream(
        &self,
        message: &str,
        req_timeout: Option<Duration>,
    ) -> Result<PiEventStream, PiError> {
        self.stream_with_images(message, &[], req_timeout).await
    }

    /// [`Self::stream`] with pictures sent along with the prompt.
    pub async fn stream_with_images(
        &self,
        message: &str,
        images: &[PiImage],
        req_timeout: Option<Duration>,
    ) -> Result<PiEventStream, PiError> {
        let guard = Arc::clone(&self.op_lock).lock_owned().await;
        if !self.alive() {
            return Err(PiError::NotStarted);
        }
        if self.dirty.swap(false, Ordering::AcqRel) {
            self.recover_dirty_locked(true).await?;
        } else {
            self.drain_stale_records().await;
        }

        let dur = req_timeout.unwrap_or(self.config.default_ask_timeout);
        let req_id = self.next_id("ask");
        let mut prompt = json!({
            "id": req_id,
            "type": "prompt",
            "message": message,
        });
        if !images.is_empty() {
            prompt["images"] = images.iter().map(PiImage::to_json).collect();
        }
        self.write_json_line(&prompt).await?;

        self.touch();
        self.busy.store(true, Ordering::Release);
        Ok(PiEventStream {
            guard: Some(guard),
            role_name: self.config.name.clone(),
            req_id,
            base_timeout: dur,
            timeout_dur: dur,
            started: TokioInstant::now(),
            deadline: TokioInstant::now() + dur,
            finished: false,
            child_slot: Arc::clone(&self.child_slot),
            stderr_buf: Arc::clone(&self.stderr_buf),
            io: Arc::clone(&self.io),
            ui_handler: self.config.ui_handler.clone(),
            busy: Arc::clone(&self.busy),
            dirty: Arc::clone(&self.dirty),
            last_used: Arc::clone(&self.last_used),
        })
    }

    /// Send a prompt and collect the full turn result until `agent_settled` (or `handled`).
    pub async fn ask(
        &self,
        message: &str,
        req_timeout: Option<Duration>,
    ) -> Result<AskResult, PiError> {
        self.ask_with_progress(message, &[], req_timeout, |_| {}).await
    }

    /// A job on its own: the conversation so far is dropped first, so one task never sees another.
    pub async fn ask_task(
        &self,
        message: &str,
        images: &[PiImage],
        req_timeout: Option<Duration>,
    ) -> Result<AskResult, PiError> {
        self.new_session(Some(self.config.start_timeout)).await?;
        self.ask_with_progress(message, images, req_timeout, |_| {})
            .await
    }

    async fn ask_with_progress(
        &self,
        message: &str,
        images: &[PiImage],
        req_timeout: Option<Duration>,
        mut on_progress: impl FnMut(PiProgress<'_>) + Send,
    ) -> Result<AskResult, PiError> {
        let started = Instant::now();
        let mut stream = self
            .stream_with_images(message, images, req_timeout)
            .await?;

        let mut deltas: Vec<String> = Vec::new();
        let mut delta_text = String::new();
        let mut message_delta_start = 0;
        let mut final_assistant_text = None;
        let mut last_provider_error: Option<String> = None;
        let mut tools: Vec<ToolExecution> = Vec::new();
        let mut ui_requests: Vec<ExtensionUiRequest> = Vec::new();
        let mut disposition: Option<String> = None;
        let mut aborted = false;

        while let Some(ev) = stream.next().await {
            match ev? {
                PiEvent::TextDelta { delta, .. } => {
                    on_progress(PiProgress::Text(&delta));
                    delta_text.push_str(&delta);
                    deltas.push(delta);
                }
                PiEvent::MessageEnd {
                    role,
                    text,
                    stop_reason,
                    error_message,
                    ..
                } => {
                    if role == "assistant" {
                        if stop_reason.as_deref() == Some("error") {
                            final_assistant_text = None;
                            last_provider_error = Some(
                                error_message
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "assistant turn ended with stopReason=error".to_string()),
                            );
                        } else {
                            last_provider_error = None;
                            if let Some(t) = text {
                                if !t.is_empty() {
                                    final_assistant_text =
                                        Some((t, message_delta_start..delta_text.len()));
                                }
                            }
                        }
                        message_delta_start = delta_text.len();
                    }
                }
                PiEvent::ToolExecutionStart {
                    tool_call_id,
                    tool_name,
                    args,
                } => {
                    on_progress(PiProgress::ToolStart(&tool_name));
                    tools.push(ToolExecution {
                        tool_call_id,
                        tool_name,
                        args,
                        result: None,
                        is_error: false,
                        duration_ms: None,
                    });
                }
                PiEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error,
                    duration_ms,
                } => {
                    if let Some(existing) = tools
                        .iter_mut()
                        .rev()
                        .find(|t| !tool_call_id.is_empty() && t.tool_call_id == tool_call_id)
                    {
                        existing.result = Some(result);
                        existing.is_error = is_error;
                        existing.duration_ms = duration_ms;
                    } else {
                        tools.push(ToolExecution {
                            tool_call_id,
                            tool_name,
                            args: Value::Null,
                            result: Some(result),
                            is_error,
                            duration_ms,
                        });
                    }
                }
                PiEvent::ExtensionUiRequest(req) => {
                    ui_requests.push(req);
                }
                PiEvent::PromptHandled {
                    disposition: disp, ..
                } => {
                    disposition = Some(disp);
                }
                PiEvent::AgentSettled { aborted: ab } => {
                    aborted = ab;
                }
                PiEvent::Other(_) => {}
            }
        }

        if let Some(err) = last_provider_error {
            return Err(PiError::RpcError {
                role: self.config.name.clone(),
                command: "prompt".to_string(),
                error: err,
            });
        }

        let text = if let Some((text, message_deltas)) = final_assistant_text {
            // Reconcile the final snapshot with deltas from that same assistant message.
            if !aborted && !text.trim().is_empty() {
                let sent = &delta_text[message_deltas];
                let remaining = match text.strip_prefix(sent) {
                    Some(tail) => tail,
                    None if sent.ends_with(&text) => "",
                    None => &text,
                };
                if !remaining.is_empty() {
                    on_progress(PiProgress::Text(remaining));
                }
            }
            text
        } else {
            delta_text.clone()
        };
        Ok(AskResult {
            role: self.config.name.clone(),
            text,
            delta_text,
            deltas,
            tools,
            ui_requests,
            disposition,
            aborted,
            elapsed: started.elapsed(),
        })
    }

    /// Gracefully stop the subprocess: close stdin for orderly shutdown, then kill & reap if
    /// it does not exit within `stop_grace`.
    pub async fn stop(&self) {
        let _op = self.op_lock.lock().await;
        self.stop_locked().await;
    }

    async fn stop_locked(&self) {
        // 1. Close stdin to request orderly shutdown per pi rpc.md.
        {
            let mut io = self.io.lock().await;
            if let Some(ref mut handles) = *io {
                handles.stdin.take();
            }
        }

        // 2. Wait up to `stop_grace` for graceful exit.
        let grace_deadline = TokioInstant::now() + self.config.stop_grace;
        while self.alive() && TokioInstant::now() < grace_deadline {
            sleep(Duration::from_millis(10)).await;
        }

        // 3. Force kill and reap if still alive.
        if self.alive() {
            self.force_kill_and_reap().await;
        } else {
            self.cleanup_io_locked().await;
        }
    }

    /// Stop the subprocess (if running) and start a fresh one.
    pub async fn restart(&self) -> Result<(), PiError> {
        let _op = self.op_lock.lock().await;
        self.stop_locked().await;
        self.start_locked().await
    }

    async fn write_json_line(&self, value: &Value) -> Result<(), PiError> {
        let mut bytes = serde_json::to_vec(value).map_err(|e| PiError::Protocol {
            role: self.config.name.clone(),
            detail: format!("failed to serialize RPC command: {e}"),
        })?;
        bytes.push(b'\n');

        let mut io = self.io.lock().await;
        let handles = io.as_mut().ok_or(PiError::NotStarted)?;
        let stdin = handles.stdin.as_mut().ok_or(PiError::NotStarted)?;
        stdin.write_all(&bytes).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn drain_stale_records(&self) {
        let mut io = self.io.lock().await;
        if let Some(ref mut handles) = *io {
            while handles.stdout_rx.try_recv().is_ok() {}
        }
    }

    async fn recv_reader_msg(&self) -> Option<ReaderMsg> {
        let mut io = self.io.lock().await;
        let handles = io.as_mut()?;
        handles.stdout_rx.recv().await
    }

    async fn handle_extension_ui_record(&self, val: &Value) -> Result<ExtensionUiRequest, PiError> {
        let req = parse_extension_ui_request(val);
        let reply = match &self.config.ui_handler {
            Some(handler) => handler.handle(req.clone()).await,
            None => {
                if req.is_dialog() {
                    ExtensionUiReply::Cancelled
                } else {
                    ExtensionUiReply::Ignore
                }
            }
        };
        if req.is_dialog() {
            let resp = build_extension_ui_response(&req.id, reply);
            self.write_json_line(&resp).await?;
        }
        Ok(req)
    }

    async fn cleanup_io_locked(&self) {
        let handles = {
            let mut io = self.io.lock().await;
            io.take()
        };
        if let Some(mut h) = handles {
            h.stdin.take();
            if let Some(t) = h.stdout_task.take() {
                t.abort();
            }
            if let Some(t) = h.stderr_task.take() {
                t.abort();
            }
        }
    }

    async fn wait_reap_after_eof(&self) -> Option<ExitStatus> {
        wait_reap_after_eof_shared(&self.child_slot, &self.io).await
    }

    async fn force_kill_and_reap(&self) {
        force_kill_and_reap_shared(&self.child_slot, &self.io).await;
    }
}

/// Async stream of [`PiEvent`] items produced by [`PiRole::stream`].
pub struct PiEventStream {
    guard: Option<OwnedMutexGuard<()>>,
    role_name: String,
    req_id: String,
    /// the turn's own timeout
    base_timeout: Duration,
    /// how long the turn may run now: longer than `base_timeout` once tools ran
    timeout_dur: Duration,
    started: TokioInstant,
    deadline: TokioInstant,
    finished: bool,
    child_slot: Arc<StdMutex<ChildSlot>>,
    stderr_buf: Arc<StdMutex<Vec<u8>>>,
    io: Arc<AsyncMutex<Option<IoHandles>>>,
    ui_handler: Option<ExtensionUiHandler>,
    busy: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    last_used: Arc<StdMutex<Instant>>,
}

impl PiEventStream {
    /// Receive the next event in the turn, or `None` once the turn has ended.
    pub async fn next(&mut self) -> Option<Result<PiEvent, PiError>> {
        if self.finished {
            return None;
        }

        loop {
            let recv_fut = async {
                let mut io = self.io.lock().await;
                match io.as_mut() {
                    Some(handles) => handles.stdout_rx.recv().await,
                    None => None,
                }
            };

            let msg = match timeout_at(self.deadline, recv_fut).await {
                Ok(Some(m)) => m,
                Ok(None) => {
                    self.finish(false);
                    let status = wait_reap_after_eof_shared(&self.child_slot, &self.io).await;
                    return Some(Err(PiError::ProcessExited {
                        role: self.role_name.clone(),
                        status,
                        stderr: read_stderr_tail(&self.stderr_buf),
                    }));
                }
                Err(_) => {
                    self.finish(false);
                    force_kill_and_reap_shared(&self.child_slot, &self.io).await;
                    return Some(Err(PiError::Timeout {
                        role: self.role_name.clone(),
                        operation: "prompt".to_string(),
                        timeout: self.timeout_dur,
                        stderr: read_stderr_tail(&self.stderr_buf),
                    }));
                }
            };

            match msg {
                ReaderMsg::Eof => {
                    self.finish(false);
                    let status = wait_reap_after_eof_shared(&self.child_slot, &self.io).await;
                    return Some(Err(PiError::ProcessExited {
                        role: self.role_name.clone(),
                        status,
                        stderr: read_stderr_tail(&self.stderr_buf),
                    }));
                }
                ReaderMsg::Malformed(raw) => {
                    tracing::warn!(role = %self.role_name, raw = %raw, "ignoring malformed JSONL line from pi stdout");
                    continue;
                }
                ReaderMsg::Record(val) => {
                    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "response" => {
                            let resp_id = val.get("id").and_then(Value::as_str);
                            let cmd = val.get("command").and_then(Value::as_str).unwrap_or("");
                            if resp_id == Some(self.req_id.as_str())
                                || (resp_id.is_none() && cmd == "prompt")
                            {
                                let success = val
                                    .get("success")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                if !success {
                                    self.finish(false);
                                    let error = val
                                        .get("error")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown prompt error")
                                        .to_string();
                                    return Some(Err(PiError::RpcError {
                                        role: self.role_name.clone(),
                                        command: cmd.to_string(),
                                        error,
                                    }));
                                }
                                let disposition = val
                                    .get("data")
                                    .and_then(|d| d.get("disposition"))
                                    .and_then(Value::as_str);
                                if disposition == Some("handled") {
                                    self.finish(false);
                                    return Some(Ok(PiEvent::PromptHandled {
                                        disposition: "handled".to_string(),
                                        data: val.get("data").cloned().unwrap_or(Value::Null),
                                    }));
                                }
                                // Otherwise ("started" / "queued"): continue reading events.
                                continue;
                            }
                            continue;
                        }
                        "message_update" => {
                            if let Some(ev) = parse_text_delta(&val) {
                                return Some(Ok(ev));
                            }
                            return Some(Ok(PiEvent::Other(val)));
                        }
                        "message_end" => {
                            let msg_obj = val.get("message").unwrap_or(&Value::Null);
                            let role = msg_obj
                                .get("role")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let stop_reason = msg_obj
                                .get("stopReason")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                            let error_message = msg_obj
                                .get("errorMessage")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                            let text = extract_message_text(msg_obj);
                            return Some(Ok(PiEvent::MessageEnd {
                                role,
                                text,
                                stop_reason,
                                error_message,
                                raw: val,
                            }));
                        }
                        "tool_execution_start" => {
                            let tool_call_id = val
                                .get("toolCallId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let tool_name = val
                                .get("toolName")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let args = val.get("args").cloned().unwrap_or(Value::Null);
                            self.allow_tool_time();
                            return Some(Ok(PiEvent::ToolExecutionStart {
                                tool_call_id,
                                tool_name,
                                args,
                            }));
                        }
                        "tool_execution_end" => {
                            let tool_call_id = val
                                .get("toolCallId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let tool_name = val
                                .get("toolName")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let result = val.get("result").cloned().unwrap_or(Value::Null);
                            let is_error = val
                                .get("isError")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let duration_ms = val.get("durationMs").and_then(Value::as_u64);
                            return Some(Ok(PiEvent::ToolExecutionEnd {
                                tool_call_id,
                                tool_name,
                                result,
                                is_error,
                                duration_ms,
                            }));
                        }
                        "extension_ui_request" => {
                            let req = parse_extension_ui_request(&val);
                            let handler_fut = async {
                                match &self.ui_handler {
                                    Some(handler) => handler.handle(req.clone()).await,
                                    None => {
                                        if req.is_dialog() {
                                            ExtensionUiReply::Cancelled
                                        } else {
                                            ExtensionUiReply::Ignore
                                        }
                                    }
                                }
                            };
                            let reply = match timeout_at(self.deadline, handler_fut).await {
                                Ok(r) => r,
                                Err(_) => {
                                    self.finish(false);
                                    force_kill_and_reap_shared(&self.child_slot, &self.io).await;
                                    return Some(Err(PiError::Timeout {
                                        role: self.role_name.clone(),
                                        operation: "extension_ui_request".to_string(),
                                        timeout: self.timeout_dur,
                                        stderr: read_stderr_tail(&self.stderr_buf),
                                    }));
                                }
                            };
                            if req.is_dialog() {
                                let resp = build_extension_ui_response(&req.id, reply);
                                if let Err(err) =
                                    write_json_line_shared(&self.io, &self.role_name, &resp).await
                                {
                                    self.finish(false);
                                    return Some(Err(err));
                                }
                            }
                            return Some(Ok(PiEvent::ExtensionUiRequest(req)));
                        }
                        "agent_settled" => {
                            let aborted = val
                                .get("aborted")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            self.finish(false);
                            return Some(Ok(PiEvent::AgentSettled { aborted }));
                        }
                        _ => return Some(Ok(PiEvent::Other(val))),
                    }
                }
            }
        }
    }

    /// A tool starts: the rest of the turn gets the turn's full timeout again, up to
    /// [`TOOL_TURN_TIMEOUTS`] timeouts from the start.
    fn allow_tool_time(&mut self) {
        let cap = self.started + self.base_timeout * TOOL_TURN_TIMEOUTS;
        let wanted = (TokioInstant::now() + self.base_timeout).min(cap);
        if wanted > self.deadline {
            self.deadline = wanted;
            self.timeout_dur = wanted - self.started;
        }
    }

    fn finish(&mut self, mark_dirty: bool) {
        self.finished = true;
        *self.last_used.lock().unwrap() = Instant::now();
        if mark_dirty {
            self.dirty.store(true, Ordering::Release);
        }
        self.busy.store(false, Ordering::Release);
        self.guard.take();
    }
}

impl Drop for PiEventStream {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(true);
        }
    }
}

/// Strictly reads raw bytes from `stdout`, splitting JSONL records ONLY on LF (`0x0A`).
///
/// Strips an optional preceding CR (`0x0D`) to tolerate CRLF. Never splits on `U+2028`,
/// `U+2029`, or partial chunk boundaries.
async fn run_lf_stdout_reader(
    stdout: tokio::process::ChildStdout,
    tx: mpsc::UnboundedSender<ReaderMsg>,
) {
    let mut reader = BufReader::new(stdout);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);

    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => {
                let _ = tx.send(ReaderMsg::Eof);
                break;
            }
            Ok(_) => {
                let ended_with_lf = buf.last() == Some(&b'\n');
                if ended_with_lf {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                if buf.is_empty() {
                    continue;
                }
                match serde_json::from_slice::<Value>(&buf) {
                    Ok(val) => {
                        if tx.send(ReaderMsg::Record(val)).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let lossy = String::from_utf8_lossy(&buf).into_owned();
                        if tx.send(ReaderMsg::Malformed(lossy)).is_err() {
                            break;
                        }
                    }
                }
                if !ended_with_lf {
                    let _ = tx.send(ReaderMsg::Eof);
                    break;
                }
            }
            Err(_) => {
                let _ = tx.send(ReaderMsg::Eof);
                break;
            }
        }
    }
}

async fn run_stderr_drain(
    mut stderr: tokio::process::ChildStderr,
    buf: Arc<StdMutex<Vec<u8>>>,
) {
    let mut chunk = [0u8; 2048];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut guard = buf.lock().unwrap();
                guard.extend_from_slice(&chunk[..n]);
                if guard.len() > MAX_STDERR_BYTES {
                    let excess = guard.len() - MAX_STDERR_BYTES;
                    guard.drain(..excess);
                }
            }
        }
    }
}

fn read_stderr_tail(buf: &StdMutex<Vec<u8>>) -> String {
    let guard = buf.lock().unwrap();
    String::from_utf8_lossy(&guard).into_owned()
}

async fn write_json_line_shared(
    io: &AsyncMutex<Option<IoHandles>>,
    role_name: &str,
    value: &Value,
) -> Result<(), PiError> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| PiError::Protocol {
        role: role_name.to_string(),
        detail: format!("failed to serialize JSON record: {e}"),
    })?;
    bytes.push(b'\n');

    let mut guard = io.lock().await;
    let handles = guard.as_mut().ok_or(PiError::NotStarted)?;
    let stdin = handles.stdin.as_mut().ok_or(PiError::NotStarted)?;
    stdin.write_all(&bytes).await?;
    stdin.flush().await?;
    Ok(())
}

async fn force_kill_and_reap_shared(
    child_slot: &StdMutex<ChildSlot>,
    io: &AsyncMutex<Option<IoHandles>>,
) {
    // Close stdin & abort reader tasks first.
    let handles = {
        let mut guard = io.lock().await;
        guard.take()
    };
    if let Some(mut h) = handles {
        h.stdin.take();
        if let Some(t) = h.stdout_task.take() {
            t.abort();
        }
        if let Some(t) = h.stderr_task.take() {
            t.abort();
        }
    }

    let child = {
        let mut slot = child_slot.lock().unwrap();
        let _ = slot.poll();
        slot.child.take()
    };

    if let Some(mut child) = child {
        let _ = child.start_kill();
        if let Ok(Ok(status)) = timeout(KILL_REAP_TIMEOUT, child.wait()).await {
            let mut slot = child_slot.lock().unwrap();
            slot.last_exit_status = Some(status);
        } else if let Ok(Some(status)) = child.try_wait() {
            let mut slot = child_slot.lock().unwrap();
            slot.last_exit_status = Some(status);
        }
    }
}

async fn wait_reap_after_eof_shared(
    child_slot: &StdMutex<ChildSlot>,
    io: &AsyncMutex<Option<IoHandles>>,
) -> Option<ExitStatus> {
    let handles = {
        let mut guard = io.lock().await;
        guard.take()
    };
    if let Some(mut h) = handles {
        h.stdin.take();
        if let Some(t) = h.stdout_task.take() {
            t.abort();
        }
        if let Some(t) = h.stderr_task.take() {
            t.abort();
        }
    }
    let child = {
        let mut slot = child_slot.lock().unwrap();
        if let Some(status) = slot.poll() {
            return Some(status);
        }
        slot.child.take()
    };
    if let Some(mut child) = child {
        let status = match timeout(KILL_REAP_TIMEOUT, child.wait()).await {
            Ok(Ok(s)) => Some(s),
            _ => {
                let _ = child.start_kill();
                child.wait().await.ok()
            }
        };
        let mut slot = child_slot.lock().unwrap();
        if let Some(s) = status {
            slot.last_exit_status = Some(s);
        }
        return slot.last_exit_status;
    }
    let mut slot = child_slot.lock().unwrap();
    slot.poll()
}

fn parse_text_delta(val: &Value) -> Option<PiEvent> {
    let ame = val.get("assistantMessageEvent")?;
    if ame.get("type").and_then(Value::as_str) != Some("text_delta") {
        return None;
    }
    let delta = ame.get("delta").and_then(Value::as_str)?.to_string();
    let content_index = ame.get("contentIndex").and_then(Value::as_u64);
    Some(PiEvent::TextDelta {
        content_index,
        delta,
    })
}

fn extract_message_text(msg: &Value) -> Option<String> {
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let arr = content.as_array()?;
    let mut out = String::new();
    let mut found = false;
    for block in arr {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(t) = block.get("text").and_then(Value::as_str) {
                out.push_str(t);
                found = true;
            }
        }
    }
    if found { Some(out) } else { None }
}

fn parse_extension_ui_request(val: &Value) -> ExtensionUiRequest {
    ExtensionUiRequest {
        id: val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        method: val
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        raw: val.clone(),
    }
}

fn build_extension_ui_response(id: &str, reply: ExtensionUiReply) -> Value {
    match reply {
        ExtensionUiReply::Confirmed(confirmed) => json!({
            "type": "extension_ui_response",
            "id": id,
            "confirmed": confirmed,
        }),
        ExtensionUiReply::Value(value) => json!({
            "type": "extension_ui_response",
            "id": id,
            "value": value,
        }),
        ExtensionUiReply::Cancelled | ExtensionUiReply::Ignore => json!({
            "type": "extension_ui_response",
            "id": id,
            "cancelled": true,
        }),
    }
}

// ============================================================================
// PiRolePool
// ============================================================================

/// What [`PiRolePool::get`] should do when `max_roles` live roles are already active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolOverflowPolicy {
    /// Return [`PiError::PoolLimitReached`].
    Reject,
    /// Stop and evict the least-recently-used non-busy role to make room.
    EvictLruIdle,
}

/// Configuration for [`PiRolePool`].
#[derive(Debug, Clone)]
pub struct PiRolePoolConfig {
    /// Maximum number of concurrently live role subprocesses.
    pub max_roles: usize,
    /// Optional idle TTL; [`PiRolePool::reap`] stops non-busy roles idle longer than this.
    pub idle_timeout: Option<Duration>,
    /// Policy when `max_roles` is reached.
    pub overflow_policy: PoolOverflowPolicy,
    /// Optional limit on concurrent `ask` invocations dispatched through [`PiRolePool::ask`].
    pub max_concurrent_asks: Option<usize>,
}

impl Default for PiRolePoolConfig {
    fn default() -> Self {
        Self {
            max_roles: 8,
            idle_timeout: None,
            overflow_policy: PoolOverflowPolicy::Reject,
            max_concurrent_asks: None,
        }
    }
}

/// Summary returned by [`PiRolePool::reap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReapReport {
    pub dead_reaped: usize,
    pub idle_reaped: usize,
    pub remaining: usize,
}

struct PoolEntry {
    role: Arc<PiRole>,
}

struct PoolState {
    entries: HashMap<String, PoolEntry>,
    in_flight_starts: usize,
}

type RoleConfigFactory = Arc<dyn Fn(&str) -> Result<PiRoleConfig, PiError> + Send + Sync>;

/// Lazy-starting, health-checking, bounded process pool of [`PiRole`] instances.
pub struct PiRolePool {
    config: PiRolePoolConfig,
    factory: RoleConfigFactory,
    state: AsyncMutex<PoolState>,
    key_locks: AsyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    ask_semaphore: Option<Arc<Semaphore>>,
    total_reaped: AtomicUsize,
}

impl PiRolePool {
    pub fn new<F>(config: PiRolePoolConfig, factory: F) -> Self
    where
        F: Fn(&str) -> Result<PiRoleConfig, PiError> + Send + Sync + 'static,
    {
        let max_roles = config.max_roles.max(1);
        let ask_semaphore = config
            .max_concurrent_asks
            .map(|n| Arc::new(Semaphore::new(n.max(1))));
        let config = PiRolePoolConfig {
            max_roles,
            ..config
        };
        Self {
            config,
            factory: Arc::new(factory),
            state: AsyncMutex::new(PoolState {
                entries: HashMap::new(),
                in_flight_starts: 0,
            }),
            key_locks: AsyncMutex::new(HashMap::new()),
            ask_semaphore,
            total_reaped: AtomicUsize::new(0),
        }
    }

    async fn key_lock(&self, agent: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.key_locks.lock().await;
        Arc::clone(
            locks
                .entry(agent.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Lazily start or reuse a healthy [`PiRole`] for `agent`.
    ///
    /// - Calling `get` repeatedly for the same live role returns the exact same process (same PID).
    /// - If the previous process has exited, its old handle is reaped and a fresh process is
    ///   started (returning a new PID).
    pub async fn get(&self, agent: &str) -> Result<Arc<PiRole>, PiError> {
        let key_lock = self.key_lock(agent).await;
        let _key_guard = key_lock.lock().await;

        let mut dead_to_reap: Vec<Arc<PiRole>> = Vec::new();
        let mut evicted_to_stop: Option<Arc<PiRole>> = None;

        {
            let mut state = self.state.lock().await;

            // Fast path: existing healthy role.
            if let Some(entry) = state.entries.get(agent) {
                if entry.role.alive() {
                    entry.role.touch();
                    return Ok(Arc::clone(&entry.role));
                }
                if let Some(old) = state.entries.remove(agent) {
                    dead_to_reap.push(old.role);
                }
            }

            // Sweep any other dead roles so exited processes do not consume pool capacity.
            let dead_keys: Vec<String> = state
                .entries
                .iter()
                .filter(|(_, e)| !e.role.alive())
                .map(|(k, _)| k.clone())
                .collect();
            for k in dead_keys {
                if let Some(old) = state.entries.remove(&k) {
                    dead_to_reap.push(old.role);
                }
            }

            // Enforce `max_roles` limit atomically across concurrent starts.
            if state.entries.len() + state.in_flight_starts >= self.config.max_roles {
                match self.config.overflow_policy {
                    PoolOverflowPolicy::Reject => {
                        let active = state.entries.len() + state.in_flight_starts;
                        drop(state);
                        self.reap_roles(dead_to_reap).await;
                        return Err(PiError::PoolLimitReached {
                            max_roles: self.config.max_roles,
                            active,
                        });
                    }
                    PoolOverflowPolicy::EvictLruIdle => {
                        let victim_key = state
                            .entries
                            .iter()
                            .filter(|(_, e)| !e.role.is_busy())
                            .min_by_key(|(_, e)| e.role.last_used())
                            .map(|(k, _)| k.clone());
                        match victim_key {
                            Some(k) => {
                                evicted_to_stop = state.entries.remove(&k).map(|e| e.role);
                            }
                            None => {
                                let active = state.entries.len() + state.in_flight_starts;
                                drop(state);
                                self.reap_roles(dead_to_reap).await;
                                return Err(PiError::PoolLimitReached {
                                    max_roles: self.config.max_roles,
                                    active,
                                });
                            }
                        }
                    }
                }
            }

            state.in_flight_starts += 1;
        }

        // Reap dead / evicted handles outside the map lock.
        self.reap_roles(dead_to_reap).await;
        if let Some(evicted) = evicted_to_stop {
            evicted.stop().await;
            self.total_reaped.fetch_add(1, Ordering::Relaxed);
        }

        // Build & start the new role process.
        let build_res = (self.factory)(agent);
        let role = match build_res {
            Ok(cfg) => {
                let role = Arc::new(PiRole::new(cfg));
                match role.start().await {
                    Ok(()) => role,
                    Err(err) => {
                        let mut state = self.state.lock().await;
                        state.in_flight_starts = state.in_flight_starts.saturating_sub(1);
                        return Err(err);
                    }
                }
            }
            Err(err) => {
                let mut state = self.state.lock().await;
                state.in_flight_starts = state.in_flight_starts.saturating_sub(1);
                return Err(err);
            }
        };

        let mut state = self.state.lock().await;
        state.in_flight_starts = state.in_flight_starts.saturating_sub(1);
        state.entries.insert(
            agent.to_string(),
            PoolEntry {
                role: Arc::clone(&role),
            },
        );
        Ok(role)
    }

    /// Convenience wrapper that enforces `max_concurrent_asks` (if configured), acquires the role,
    /// and executes `ask`.
    pub async fn ask(
        &self,
        agent: &str,
        message: &str,
        req_timeout: Option<Duration>,
    ) -> Result<AskResult, PiError> {
        self.ask_with_progress(agent, message, req_timeout, |_| {})
            .await
    }

    /// [`Self::ask`] that reports the turn's text and tool starts to `on_progress` as they come.
    pub async fn ask_with_progress(
        &self,
        agent: &str,
        message: &str,
        req_timeout: Option<Duration>,
        on_progress: impl FnMut(PiProgress<'_>) + Send,
    ) -> Result<AskResult, PiError> {
        let _permit = match &self.ask_semaphore {
            Some(sem) => Some(sem.acquire().await.expect("pool semaphore never closed")),
            None => None,
        };
        let role = self.get(agent).await?;
        role.ask_with_progress(message, &[], req_timeout, on_progress).await
    }

    /// [`PiRole::ask_task`] on `agent`'s role, within `max_concurrent_asks`.
    pub async fn ask_task(
        &self,
        agent: &str,
        message: &str,
        images: &[PiImage],
        req_timeout: Option<Duration>,
    ) -> Result<AskResult, PiError> {
        let _permit = match &self.ask_semaphore {
            Some(sem) => Some(sem.acquire().await.expect("pool semaphore never closed")),
            None => None,
        };
        let role = self.get(agent).await?;
        role.ask_task(message, images, req_timeout).await
    }

    /// Reap all exited role handles (and any non-busy roles past `idle_timeout`).
    pub async fn reap(&self) -> ReapReport {
        let mut dead: Vec<Arc<PiRole>> = Vec::new();
        let mut idle: Vec<Arc<PiRole>> = Vec::new();
        let remaining;

        {
            let mut state = self.state.lock().await;
            let keys: Vec<String> = state.entries.keys().cloned().collect();
            for k in keys {
                let remove_kind = if let Some(entry) = state.entries.get(&k) {
                    if !entry.role.alive() {
                        Some(true)
                    } else if let Some(ttl) = self.config.idle_timeout {
                        if !entry.role.is_busy() && entry.role.last_used().elapsed() >= ttl {
                            Some(false)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(is_dead) = remove_kind {
                    if let Some(entry) = state.entries.remove(&k) {
                        if is_dead {
                            dead.push(entry.role);
                        } else {
                            idle.push(entry.role);
                        }
                    }
                }
            }
            remaining = state.entries.len();
        }

        let dead_reaped = dead.len();
        let idle_reaped = idle.len();
        self.reap_roles(dead).await;
        self.reap_roles(idle).await;

        ReapReport {
            dead_reaped,
            idle_reaped,
            remaining,
        }
    }

    /// Include processes that are still starting. remove() waits on their per-agent lock.
    pub(crate) async fn known_agents(&self) -> Vec<String> {
        self.key_locks.lock().await.keys().cloned().collect()
    }

    /// Stop and remove a single role from the pool.
    pub async fn remove(&self, agent: &str) -> bool {
        let key_lock = self.key_lock(agent).await;
        let _key_guard = key_lock.lock().await;

        let removed = {
            let mut state = self.state.lock().await;
            state.entries.remove(agent)
        };
        if let Some(entry) = removed {
            entry.role.stop().await;
            self.total_reaped.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// Stop and remove all roles currently in the pool.
    pub async fn stop_all(&self) {
        let all: Vec<Arc<PiRole>> = {
            let mut state = self.state.lock().await;
            state.entries.drain().map(|(_, e)| e.role).collect()
        };
        self.reap_roles(all).await;
    }

    /// Number of entries currently registered in the pool.
    pub async fn len(&self) -> usize {
        self.state.lock().await.entries.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Snapshot of currently alive role names -> PIDs.
    pub async fn active_pids(&self) -> BTreeMap<String, u32> {
        let state = self.state.lock().await;
        state
            .entries
            .iter()
            .filter_map(|(name, e)| {
                if e.role.alive() {
                    e.role.pid().map(|pid| (name.clone(), pid))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Cumulative count of dead/idle/evicted handles reaped by `get`, `reap`, `remove`, or `stop_all`.
    pub fn total_reaped(&self) -> usize {
        self.total_reaped.load(Ordering::Relaxed)
    }

    async fn reap_roles(&self, roles: Vec<Arc<PiRole>>) {
        for role in roles {
            role.stop().await;
            self.total_reaped.fetch_add(1, Ordering::Relaxed);
        }
    }
}
