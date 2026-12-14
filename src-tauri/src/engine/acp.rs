//! ACP (Agent Client Protocol) engine — the "meta-engine".
//!
//! Following Zed's `agent_servers` design: there is **no per-agent code**. Every
//! ACP-compatible agent (Claude Code adapter, Gemini CLI, Codex adapter, Pi,
//! OpenCode, Cursor, ...) is a launch configuration (command + args + env) in
//! the agent registry; one generic implementation drives all of them over
//! newline-delimited JSON-RPC on stdio (the protocol's only transport today).
//!
//! Wire map (ACP v1, schema 1.29.x):
//! - `initialize` handshake -> version + capability negotiation
//! - `session/new` (or `session/load` when `loadSession` is advertised) -> agent-owned session id
//! - `session/prompt` request -> streamed `session/update` notifications -> response `{stopReason}`
//! - `session/update` variants -> [`NormalizedEvent`] (message/thought chunks,
//!   tool calls, `usage_update`, ...)
//! - `session/request_permission` (agent -> client request) -> interactive approval
//! - `session/cancel` notification -> graceful turn cancellation
//!
//! This is the only agent execution path besides the in-process `builtin`
//! engine: the per-CLI stream-json adapters (claude/codex/cursor/codebuddy and
//! their persistent sessions) were removed once every agent ran through ACP.

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;

use super::shared::{self, detach_from_controlling_terminal, truncate_text, MAX_TOOL_RESULT_CHARS};
use super::{
    AuthState, EngineStatus, NormalizedEvent, PlanEntryEvent, ProbeOutcome, ToolEvent,
    ToolEventKind, UsageInfo,
};

// ---------------------------------------------------------------------------
// Agent registry — launch configurations, not code (Zed's agent_servers.rs)
// ---------------------------------------------------------------------------

/// How to launch an ACP agent. Registry entries are data, so adding a new
/// engine is a new entry — never a new code path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpAgentConfig {
    /// Stable engine id used everywhere ("acp/<key>").
    pub key: String,
    /// Stored display name. What the owner sees is [`AcpAgentConfig::display_name`]:
    /// the stored name with any transport suffix removed ("Kiro CLI" → "Kiro").
    /// For a bundled key this is always the shipped label ([`load_registry`]).
    /// Defaults to the key (`load_registry` fills it in), so a hand-edited
    /// entry without a label does not make the whole registry blob fail to parse.
    #[serde(default)]
    pub label: String,
    /// Binary to launch. Either a bare name resolved on PATH (like the other
    /// engines do) or an absolute path.
    pub command: String,
    /// Arguments appended after `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables for the agent process.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Probe message used by the readiness check (sent as the first prompt).
    #[serde(default = "default_probe_message")]
    pub probe_message: String,
    /// Whether the agent is selectable in Pixie. Defaults to true; the owner
    /// can flip it off in Settings, which is an explicit choice that startup
    /// auto-enable never overrides (`false` is only ever written by the user —
    /// availability, not this flag, tracks "is the binary installed").
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Where the entry came from — `builtin` (shipped by Pixie), `catalog`
    /// (enabled from the ACP catalog) or `custom` (hand-added in Settings).
    /// Presentation metadata only: every source is launched the same way.
    /// Absent on entries persisted before the field existed; [`agent_source`]
    /// then derives it from the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// `source` value for the entries Pixie ships.
pub const SOURCE_BUILTIN: &str = "builtin";
/// `source` value for an agent enabled from the ACP catalog.
pub const SOURCE_CATALOG: &str = "catalog";
/// `source` value for an agent added by hand in Settings.
pub const SOURCE_CUSTOM: &str = "custom";

fn default_probe_message() -> String {
    "ping".to_string()
}

fn default_enabled() -> bool {
    true
}

/// Built-in registry entries — the agents Pixie offers out of the box. These
/// wrap the well-known community adapters so the feature works with no setup;
/// users can add more via `acp_agents` in `config.json` (the Settings UI
/// edits the same blob).
///
/// The first four keys (`claude`, `codex`, `codebuddy`, `cursor`) are also the
/// targets of the legacy-id mapping: conversations, tasks and config written
/// before the native engines were removed store `claude` etc. as the engine
/// id, and `engine::legacy_engine_acp_key` resolves those onto `acp/<key>`
/// here. Keep the keys in sync with that function.
///
/// They are ordinary ACP agents — nothing but a launch config — and are
/// listed **after** the agents the owner added (see [`registry_agents`]), so
/// the picker reads as "builtin, your agents, the bundled defaults" rather
/// than as a set of special built-in engines.
///
/// The `label` of a bundled entry is owned by this code: it is a plain
/// product name with no transport suffix ("Gemini", not "Gemini CLI") — the
/// owner asked for one clean list of agent names. A persisted copy of a
/// bundled entry that still carries an older label is relabelled on load
/// ([`load_registry`]); an owner-authored label on a custom agent is never
/// touched (see [`tidy_agent_name`] for how those are displayed).
pub fn builtin_acp_agents() -> Vec<AcpAgentConfig> {
    vec![
        AcpAgentConfig {
            key: "claude".into(),
            label: "Claude Code".into(),
            command: "npx".into(),
            args: vec![
                "-y".into(),
                "@agentclientprotocol/claude-agent-acp@latest".into(),
            ],
            env: HashMap::new(),
            probe_message: "ping".into(),
            enabled: true,
            source: Some(SOURCE_BUILTIN.into()),
        },
        AcpAgentConfig {
            key: "codex".into(),
            label: "Codex".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "@agentclientprotocol/codex-acp@latest".into()],
            env: HashMap::new(),
            probe_message: "ping".into(),
            enabled: true,
            source: Some(SOURCE_BUILTIN.into()),
        },
        AcpAgentConfig {
            key: "codebuddy".into(),
            label: "CodeBuddy".into(),
            command: "npx".into(),
            args: vec![
                "-y".into(),
                "@tencent-ai/codebuddy-code@latest".into(),
                "--acp".into(),
            ],
            env: HashMap::new(),
            probe_message: "ping".into(),
            enabled: true,
            source: Some(SOURCE_BUILTIN.into()),
        },
        AcpAgentConfig {
            key: "cursor".into(),
            label: "Cursor".into(),
            command: "cursor-agent".into(),
            args: vec!["acp".into()],
            env: HashMap::new(),
            probe_message: "ping".into(),
            enabled: true,
            source: Some(SOURCE_BUILTIN.into()),
        },
        AcpAgentConfig {
            key: "gemini".into(),
            label: "Gemini".into(),
            command: "gemini".into(),
            args: vec!["--experimental-acp".into()],
            env: HashMap::new(),
            probe_message: "ping".into(),
            enabled: true,
            source: Some(SOURCE_BUILTIN.into()),
        },
    ]
}

/// Is this the key of one of the entries Pixie ships ([`builtin_acp_agents`])?
/// True for the key, wherever the entry is stored: an owner who edits the
/// bundled Claude Code entry in Settings gets a copy in their own list that is
/// still the bundled agent.
pub fn is_builtin_key(key: &str) -> bool {
    builtin_acp_agents().iter().any(|a| a.key == key)
}

impl AcpAgentConfig {
    /// The name the owner sees: the stored label with its transport suffix
    /// removed ([`tidy_agent_name`]). The stored value is left as it is, so an
    /// edit round-trips and nothing the owner wrote is rewritten on disk.
    pub fn display_name(&self) -> &str {
        tidy_agent_name(&self.label)
    }
}

/// Transport suffixes a display name may end with. How an agent is reached
/// (a CLI, the ACP protocol) is not part of its name: the owner asked for one
/// clean list of agents, and "Kiro CLI" / "pi ACP" read as two different kinds
/// of thing next to "Claude Code".
const NAME_TRANSPORT_SUFFIXES: [&str; 6] = [" acp", "(acp)", " cli", "(cli)", "-cli", "-acp"];

/// One suffix removed from the end of a name (case-insensitive), else `None`.
/// ASCII-only lowering keeps byte offsets identical to `name`, so the stem
/// can be sliced out of the original string.
fn strip_transport_suffix(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    NAME_TRANSPORT_SUFFIXES
        .iter()
        .find_map(|suffix| lower.strip_suffix(suffix).map(|stem| &name[..stem.len()]))
}

/// The name an agent is shown under: every trailing transport suffix removed
/// ("pi ACP" → "pi", "Kiro CLI" → "Kiro", "Crow (CLI)" → "Crow"), repeatedly
/// ("Foo CLI ACP" → "Foo"), with surrounding whitespace trimmed. A name that
/// is nothing but a suffix ("CLI") is kept whole rather than emptied. Pure.
pub fn tidy_agent_name(label: &str) -> &str {
    let trimmed = label.trim();
    let mut name = trimmed;
    while let Some(stem) = strip_transport_suffix(name) {
        name = stem.trim_end();
    }
    if name.is_empty() {
        trimmed
    } else {
        name
    }
}

// ---------------------------------------------------------------------------
// Engine-id plumbing
// ---------------------------------------------------------------------------

/// The namespace prefix for every registry-backed engine id.
pub const ACP_PREFIX: &str = "acp/";

pub fn is_acp_engine_id(id: &str) -> bool {
    id.starts_with(ACP_PREFIX)
}

/// Extract the registry key from an engine id ("acp/gemini" -> "gemini").
pub fn acp_key_of(id: &str) -> Option<&str> {
    id.strip_prefix(ACP_PREFIX)
}

/// Build an engine id from a registry key.
pub fn acp_engine_id(key: &str) -> String {
    format!("{ACP_PREFIX}{key}")
}

/// Env-prefix sets naming which process/login-shell variables an agent's
/// launch inherits — per-agent API keys and endpoints live in these
/// (`ANTHROPIC_API_KEY`, `OPENAI_BASE_URL`, …). Keyed by registry key;
/// `gemini` forwards everything with a GEMINI_/GOOGLE_ prefix.
pub fn env_prefixes_for(key: &str) -> &'static [&'static str] {
    match key {
        "claude" => &[
            "ANTHROPIC_",
            "CLAUDE",
            "AWS_",
            "GOOGLE_",
            "VERTEX_",
            "OPENAI_",
            "AZURE_",
        ],
        "codex" => &["CODEX_", "OPENAI_", "GITHUB_"],
        "codebuddy" => &["CODEBUDDY_", "CBC_"],
        "cursor" => &["CURSOR_"],
        "gemini" => &["GEMINI_", "GOOGLE_"],
        _ => &[],
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC framing
// ---------------------------------------------------------------------------

/// One JSON-RPC message going out (request or notification).
#[derive(Debug, Clone, Serialize)]
struct OutgoingMessage {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

/// One incoming JSON-RPC envelope, method-agnostic.
#[derive(Debug, Clone, Deserialize)]
struct IncomingEnvelope {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
}

/// Monotonic id counter shared by all requests on one connection.
#[derive(Debug, Default)]
struct RequestIdCounter(AtomicI64);

impl RequestIdCounter {
    fn next(&self) -> i64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// A pending `session/request_permission` from the agent: the option ids to
/// select when the user allows or denies. Lookup is per-session (each
/// conversation owns its own AcpSession, hence its own pending map).
#[derive(Debug, Clone)]
pub struct PendingPermission {
    pub allow_option_id: String,
    pub reject_option_id: String,
}

/// Pending agent->client permission requests we must answer, keyed by the
/// JSON-RPC request id the agent used.
pub type PendingPermissions = Arc<StdMutex<HashMap<i64, PendingPermission>>>;

/// Capabilities the agent advertised during `initialize` (subset we consume).
#[derive(Debug, Clone, Default)]
pub struct AgentCapabilities {
    pub load_session: bool,
    pub supports_image_prompt: bool,
    /// `sessionCapabilities.options`: the agent supports `session/options` —
    /// model/mode config can be listed WITHOUT creating a session (used by
    /// the model picker to avoid spawning a process per list_models call).
    pub session_options: bool,
}

/// One selectable choice inside a [`SessionConfigOption`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionConfigOptionChoice {
    pub value: Value,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// A `configOptions` entry from `session/new` / `session/options` /
/// `session/set_config_option`. The model picker consumes the entry with
/// `category: "model"`; the values serialize as strings (or booleans for
/// boolean-typed options).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionConfigOption {
    /// Stable id ("model", "thought_level", ...). `set_config_option` targets it.
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// "mode" | "model" | "model_config" | "thought_level" | custom string.
    #[serde(default)]
    pub category: Option<String>,
    /// "select" | "boolean".
    #[serde(rename = "type")]
    pub kind: String,
    /// Currently active value (string or bool).
    #[serde(default)]
    pub current_value: Option<Value>,
    #[serde(default)]
    pub options: Vec<SessionConfigOptionChoice>,
}

impl SessionConfigOption {
    /// The currently-selected value, when known.
    pub fn current(&self) -> Option<&Value> {
        self.current_value.as_ref()
    }
}

/// Whether the session turn has seen a terminal stop.
#[derive(Debug)]
struct TurnState {
    stop_reason: Option<String>,
    errored: bool,
    error_message: Option<String>,
    final_text: String,
}

impl TurnState {
    fn new() -> Self {
        Self {
            stop_reason: None,
            errored: false,
            error_message: None,
            final_text: String::new(),
        }
    }
}

/// One past turn of an ACP session, as replayed by the agent on
/// `session/load`. Agents that advertise `loadSession` restore a session by
/// streaming its whole history as `session/update` notifications BEFORE the
/// `session/load` response — the same shape as a live turn, just already
/// finished. The Claude adapter does exactly that (one `user_message_chunk`
/// per turn, then that turn's thought / text / tool-call updates).
///
/// This is the bridge that makes a session shared with the native CLI
/// terminal bidirectional: turns typed in the terminal exist only in the
/// agent's transcript, and this is how they reach the page.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ReplayedTurn {
    /// The user's prompt for this turn.
    pub user: String,
    /// The agent's reply (all `agent_message_chunk` text concatenated).
    pub assistant: String,
    /// The agent's reasoning, when the agent replays it.
    pub thinking: Option<String>,
    /// Tool calls made during the turn, in order. Only the final state per
    /// tool call id is kept (title / raw input / result), so a replayed turn
    /// renders like a completed live one.
    pub tools: Vec<ReplayedTool>,
}

/// A tool call seen in a replayed turn, in its finished state.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ReplayedTool {
    pub id: String,
    pub name: Option<String>,
    pub input: Option<String>,
    pub result: Option<String>,
    pub is_error: bool,
}

/// Fold one `session/update` notification into the history being replayed.
///
/// Returns `true` when the envelope was consumed (it was a `session/update`,
/// mapped or deliberately ignored), `false` when it is something else — a
/// response or an agent->client request the caller must handle itself.
fn collect_replayed_update(envelope: &IncomingEnvelope, history: &mut Vec<ReplayedTurn>) -> bool {
    let Some(params) = envelope.params.as_ref() else {
        return false;
    };
    if envelope.method.as_deref() != Some("session/update") {
        return false;
    }
    let Some(update) = params.get("update") else {
        return true;
    };
    let kind = update.get("sessionUpdate").and_then(Value::as_str);
    match kind {
        Some("user_message_chunk") => {
            let text = content_block_text(update.get("content")).unwrap_or_default();
            if text.is_empty() {
                return true;
            }
            // A user message that arrives after the agent has already replied
            // (or acted) opens a new turn; consecutive user chunks with no
            // agent activity between them are one message split in pieces.
            let opens_turn = history
                .last()
                .map(|last| {
                    !last.assistant.is_empty() || !last.tools.is_empty() || last.thinking.is_some()
                })
                .unwrap_or(true);
            if opens_turn {
                history.push(ReplayedTurn {
                    user: text,
                    ..Default::default()
                });
            } else {
                history.last_mut().expect("checked").user.push_str(&text);
            }
            true
        }
        Some("agent_message_chunk") => {
            let text = content_block_text(update.get("content")).unwrap_or_default();
            if !text.is_empty() {
                if let Some(last) = history.last_mut() {
                    last.assistant.push_str(&text);
                }
            }
            true
        }
        Some("agent_thought_chunk") => {
            let text = content_block_text(update.get("content")).unwrap_or_default();
            if !text.is_empty() {
                if let Some(last) = history.last_mut() {
                    last.thinking
                        .get_or_insert_with(String::new)
                        .push_str(&text);
                }
            }
            true
        }
        Some("tool_call") => {
            let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
                return true;
            };
            // ACP agents may omit `name` and only send a human-readable
            // `title` (or a `kind`). Prefer the programmatic name, fall back
            // to title/kind so the UI never renders a bare "tool".
            let name = update
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    update
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .or_else(|| {
                    update
                        .get("kind")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let input = update
                .get("rawInput")
                .cloned()
                .filter(|v| !v.is_null())
                .map(|v| v.to_string());
            if let Some(last) = history.last_mut() {
                last.tools.push(ReplayedTool {
                    id: id.to_string(),
                    name,
                    input,
                    result: None,
                    is_error: false,
                });
            }
            true
        }
        Some("tool_call_update") => {
            let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
                return true;
            };
            let status = update.get("status").and_then(Value::as_str);
            match status {
                Some("completed") | Some("failed") => {
                    let content = tool_result_text(update.get("content"));
                    if let Some(last) = history.last_mut() {
                        if let Some(tool) = last.tools.iter_mut().rev().find(|t| t.id == id) {
                            tool.result = content;
                            tool.is_error = status == Some("failed");
                        }
                    }
                }
                // `pending` / `in_progress` carry no finished result; a
                // replayed turn is over, so the terminal update is the one
                // that matters.
                _ => {}
            }
            true
        }
        // Everything else a live turn also drops or that has no history
        // meaning (usage, plan, notices, available commands).
        _ => true,
    }
}

/// Read envelopes until the `session/load` (or `session/new`) response for
/// `id` arrives, folding every `session/update` that arrives first into
/// `history`. Returns the response's `sessionId`.
///
/// On `session/load` the agent replays the loaded session's history as those
/// updates (see [`ReplayedTurn`]); on `session/new` nothing is replayed and
/// the history comes back empty. Either way the notifications are consumed
/// here so they never leak into the first live turn's read loop.
async fn read_session_response(
    session: &mut AcpSession,
    id: i64,
    history: &mut Vec<ReplayedTurn>,
) -> Result<(String, Value)> {
    loop {
        let envelope = session.read_envelope().await?;
        if collect_replayed_update(&envelope, history) {
            continue;
        }
        if envelope.id.as_ref().and_then(as_i64) == Some(id) {
            if let Some(err) = envelope.error {
                anyhow::bail!("ACP session/new failed: {err}");
            }
            let result = envelope.result.unwrap_or(Value::Null);
            let session_id = result
                .get("sessionId")
                .and_then(Value::as_str)
                .context("ACP session/new response missing sessionId")?
                .to_string();
            return Ok((session_id, result));
        }
        // An agent->client request (e.g. a permission ask) that arrives during
        // setup cannot be answered yet — no session exists to route it to.
        // Leave it pending; the agent's own timeout handles it.
    }
}

// ---------------------------------------------------------------------------
// AcpSession — the persistent, bidirectional agent connection
// ---------------------------------------------------------------------------

/// One long-lived ACP agent subprocess (kept alive across turns, killed on
/// idle by the session-reaper loop). It speaks JSON-RPC: writes are
/// requests/notifications, reads interleave `session/update` notifications
/// with responses and agent->client requests.
pub struct AcpSession {
    /// Engine id ("acp/<key>"); used for logs and diagnostics.
    pub engine_id: String,
    /// Agent-owned session id (returned by `session/new`), distinct from the
    /// Pixie conversation id. Remembered via `remember_session_id`.
    pub acp_session_id: Option<String>,
    /// Config options (modes/model/thought level) captured from the most
    /// recent `session/new` / `session/load` / `set_config_option` response,
    /// kept current by `config_option_update` pushes. Shared with the turn
    /// reader so mid-turn pushes land in the same cache the model picker
    /// reads (`category: "model"` entry).
    pub config_options: Arc<StdMutex<Vec<SessionConfigOption>>>,
    #[allow(dead_code)] // retained for diagnostics/logging on crash paths
    pub agent_config: AcpAgentConfig,
    pub capabilities: AgentCapabilities,
    /// Last evidence of activity (any stdout line or stdin write). Shared with
    /// the turn reader so the idle reaper sees streaming turns as active.
    pub last_active: Arc<StdMutex<Instant>>,
    /// Working directory the agent process was launched with (fallback cwd
    /// for `terminal/create`).
    pub launch_cwd: Option<PathBuf>,
    /// Client-managed terminals created by the agent this session.
    pub terminals: AcpTerminalMap,

    child: Child,
    /// Stdin is behind a shared Mutex: `send_message` (caller holds &mut) and
    /// the turn reader's error/permission responses (&self) both write, and
    /// interleaving at frame boundaries is safe — each write is one line.
    stdin: Arc<Mutex<ChildStdin>>,
    stdout: Arc<Mutex<BufReader<ChildStdout>>>,
    next_request_id: Arc<RequestIdCounter>,
    /// Request id of the most recent `session/prompt` sent — the response
    /// `read_acp_turn` treats as the turn terminator.
    last_prompt_id: i64,
    /// Agent->client permission requests awaiting the user's decision.
    pub pending: PendingPermissions,
    stderr_tail: Arc<StdMutex<String>>,
}

impl AcpSession {
    /// Spawn the agent process and run the `initialize` handshake.
    ///
    /// Does NOT create the ACP session yet — that happens lazily in
    /// [`ensure_session`](Self::ensure_session) on the first message, because
    /// `session/new` needs the workspace cwd, which `send_message` resolves.
    pub async fn spawn(config: AcpAgentConfig, cwd: Option<&str>) -> Result<Self> {
        let binary = shared::find_binary_with_shell(&[&config.command], &config.label).await?;
        let mut env = shared::collect_env(
            &config.key,
            env_prefixes_for(&config.key),
            shared::ENV_EXACT,
        )
        .await;
        for (k, v) in &config.env {
            if !v.is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }

        let mut cmd = shared::engine_command(&binary);
        cmd.args(&config.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in &env {
            cmd.env(k, v);
        }
        detach_from_controlling_terminal(&mut cmd);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ACP agent {}", config.command))?;

        let stdin = child.stdin.take().context("ACP agent stdin not captured")?;
        let stdout = child
            .stdout
            .take()
            .context("ACP agent stdout not captured")?;
        let stderr_tail = Arc::new(StdMutex::new(String::new()));
        if let Some(stderr) = child.stderr.take() {
            spawn_stderr_drain(stderr, Arc::clone(&stderr_tail));
        }

        let mut session = Self {
            engine_id: acp_engine_id(&config.key),
            acp_session_id: None,
            config_options: Arc::new(StdMutex::new(Vec::new())),
            agent_config: config,
            capabilities: AgentCapabilities::default(),
            last_active: Arc::new(StdMutex::new(Instant::now())),
            launch_cwd: cwd.map(PathBuf::from),
            terminals: Arc::new(StdMutex::new(HashMap::new())),
            child,
            stdin: Arc::new(Mutex::new(stdin)),
            stdout: Arc::new(Mutex::new(BufReader::new(stdout))),
            next_request_id: Arc::new(RequestIdCounter::default()),
            last_prompt_id: 0,
            pending: Arc::new(StdMutex::new(HashMap::new())),
            stderr_tail,
        };
        session.initialize_handshake().await?;
        Ok(session)
    }

    /// Read frames until the `initialize` response arrives, storing the
    /// negotiated capabilities. Agent->client requests cannot happen before
    /// a session exists, so nothing needs answering here.
    async fn initialize_handshake(&mut self) -> Result<()> {
        let request = OutgoingMessage {
            jsonrpc: "2.0",
            id: Some(self.next_request_id.next()),
            method: "initialize".into(),
            params: Some(json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    // Client-managed terminals: the agent delegates running
                    // commands (Bash) to Pixie and reads exit status back.
                    // Live output streams into the tool card (`acp.rs`
                    // terminal handlers + the per-turn pump in `lib.rs`).
                    "terminal": true,
                    // ID-addressed compaction lifecycle (status + retained
                    // summary) and live `notice` session updates.
                    "session": {"compaction": {}, "notices": {}},
                    // RFD-1992 native subagents (claude-code-acp gates its
                    // `subagent_update` + child-session event routing on
                    // this object being present).
                    "subagents": {},
                },
                "clientInfo": {"name": "Pixie", "version": env!("CARGO_PKG_VERSION")},
            })),
        };
        let id = request.id.expect("initialize has an id");
        self.write_message(&request).await?;

        loop {
            let envelope = self.read_envelope().await?;
            if envelope.id.as_ref().and_then(as_i64) == Some(id) {
                if let Some(err) = envelope.error {
                    anyhow::bail!("ACP initialize failed: {err}");
                }
                let result = envelope.result.unwrap_or(Value::Null);
                self.capabilities = AgentCapabilities {
                    load_session: result
                        .pointer("/agentCapabilities/loadSession")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    supports_image_prompt: result
                        .pointer("/agentCapabilities/promptCapabilities/image")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    session_options: result
                        .pointer("/agentCapabilities/sessionCapabilities/options")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                log::info!(
                    "[acp] {} initialized: loadSession={}, image={}, sessionOptions={}",
                    self.engine_id,
                    self.capabilities.load_session,
                    self.capabilities.supports_image_prompt,
                    self.capabilities.session_options
                );
                return Ok(());
            }
            // Stray notifications/responses before initialize completes are
            // protocol noise — ignore them (nothing to answer: no session yet).
        }
    }

    /// Create (or load) the ACP session with the workspace as cwd. When
    /// `resume_id` is Some, calls `session/load` with that agent-side id
    /// (requires the agent's `loadSession` capability); otherwise `session/new`.
    ///
    /// Returns the history the agent replayed while loading, one
    /// [`ReplayedTurn`] per past turn in order — empty on `session/new`, or
    /// for an agent that does not replay. The page already shows the turns it
    /// sent itself; what it does not have are the turns typed into the
    /// session's native CLI terminal, which exist only in the agent's
    /// transcript. Those are in here.
    ///
    /// `config_options` are the initial session config selections (UNSTABLE
    /// `InitialSessionConfigOption`) — e.g. the conversation's persisted model
    /// choice, applied on `session/new` in order. Agents ignore unknown
    /// ids/values per spec, so a stale persisted model never blocks setup.
    /// The response's `configOptions` (full set incl. the model entry) is
    /// captured into the session for the model picker.
    pub async fn ensure_session(
        &mut self,
        cwd: Option<&str>,
        resume_id: Option<&str>,
        config_options: &[(String, Value)],
    ) -> Result<Vec<ReplayedTurn>> {
        if self.acp_session_id.is_some() {
            return Ok(Vec::new());
        }
        let cwd = cwd
            .map(PathBuf::from)
            .or_else(shared::home_dir)
            .context("ACP session/new requires a working directory")?;
        let cwd = cwd.to_string_lossy().to_string();

        let mut base = match resume_id.filter(|_| self.capabilities.load_session) {
            Some(sid) => json!({"cwd": cwd, "mcpServers": [], "sessionId": sid}),
            None => json!({"cwd": cwd, "mcpServers": []}),
        };
        if !config_options.is_empty() {
            if let Some(obj) = base.as_object_mut() {
                // Resume never replays config options: session/load restores
                // the loaded session's own state (an old model choice would
                // fight the loaded one).
                if resume_id.is_none() {
                    obj.insert(
                        "configOptions".into(),
                        Value::Array(
                            config_options
                                .iter()
                                .map(|(config_id, value)| {
                                    json!({"configId": config_id.as_str(), "value": value})
                                })
                                .collect(),
                        ),
                    );
                }
            }
        }
        let request = OutgoingMessage {
            jsonrpc: "2.0",
            id: Some(self.next_request_id.next()),
            method: if resume_id
                .filter(|_| self.capabilities.load_session)
                .is_some()
            {
                "session/load".into()
            } else {
                "session/new".into()
            },
            params: Some(base),
        };
        let id = request.id.expect("session/new has an id");
        self.write_message(&request).await?;

        let mut history = Vec::new();
        let (session_id, result) = read_session_response(self, id, &mut history).await?;
        if let Ok(mut cached) = self.config_options.lock() {
            *cached = result
                .get("configOptions")
                .and_then(|c| serde_json::from_value::<Vec<SessionConfigOption>>(c.clone()).ok())
                .unwrap_or_default();
        }
        log::info!(
            "[acp] {} session established: {} ({} replayed turns)",
            self.engine_id,
            session_id,
            history.len()
        );
        self.acp_session_id = Some(session_id);
        Ok(history)
    }

    /// List the session's config options without creating one, via the
    /// UNSTABLE `session/options` request (requires the agent's
    /// `sessionCapabilities.options` capability). Returns None when the
    /// capability is missing or the request fails — callers fall back to the
    /// options captured at `ensure_session` time.
    pub async fn list_session_options(
        &mut self,
        cwd: Option<&str>,
    ) -> Result<Option<Vec<SessionConfigOption>>> {
        if !self.capabilities.session_options {
            return Ok(None);
        }
        let cwd = cwd
            .map(PathBuf::from)
            .or_else(shared::home_dir)
            .context("session/options requires a working directory")?;
        let mut params = json!({"cwd": cwd.to_string_lossy().to_string()});
        if let Some(sid) = &self.acp_session_id {
            params["sessionId"] = json!(sid);
        }
        let request = OutgoingMessage {
            jsonrpc: "2.0",
            id: Some(self.next_request_id.next()),
            method: "session/options".into(),
            params: Some(params),
        };
        let id = request.id.expect("session/options has an id");
        self.write_message(&request).await?;

        loop {
            let envelope = self.read_envelope().await?;
            if envelope.id.as_ref().and_then(as_i64) == Some(id) {
                if let Some(err) = envelope.error {
                    log::warn!("[acp] {} session/options failed: {err}", self.engine_id);
                    return Ok(None);
                }
                let result = envelope.result.unwrap_or(Value::Null);
                let options = result.get("configOptions").and_then(|c| {
                    serde_json::from_value::<Vec<SessionConfigOption>>(c.clone()).ok()
                });
                return Ok(options);
            }
        }
    }

    /// Change one session config option (`session/set_config_option`), e.g.
    /// switching the model on the live session. Returns the full updated
    /// `configOptions` set (and caches it), mirroring the response contract.
    pub async fn set_config_option(
        &mut self,
        config_id: &str,
        value: &Value,
    ) -> Result<Vec<SessionConfigOption>> {
        let session_id = self
            .acp_session_id
            .clone()
            .context("ACP session not established")?;
        let request = OutgoingMessage {
            jsonrpc: "2.0",
            id: Some(self.next_request_id.next()),
            method: "session/set_config_option".into(),
            params: Some(json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value,
            })),
        };
        let id = request.id.expect("set_config_option has an id");
        self.write_message(&request).await?;

        loop {
            let envelope = self.read_envelope().await?;
            if envelope.id.as_ref().and_then(as_i64) == Some(id) {
                if let Some(err) = envelope.error {
                    anyhow::bail!("ACP set_config_option({config_id}) failed: {err}");
                }
                let result = envelope.result.unwrap_or(Value::Null);
                let options = result
                    .get("configOptions")
                    .and_then(|c| {
                        serde_json::from_value::<Vec<SessionConfigOption>>(c.clone()).ok()
                    })
                    .unwrap_or_default();
                if !options.is_empty() {
                    if let Ok(mut cached) = self.config_options.lock() {
                        *cached = options.clone();
                    }
                }
                log::info!(
                    "[acp] {} set_config_option({config_id}) applied",
                    self.engine_id
                );
                return Ok(options);
            }
        }
    }

    /// The model config option, if the agent exposed one (category "model" or
    /// the well-known id "model").
    pub fn model_option(&self) -> Option<SessionConfigOption> {
        self.config_options
            .lock()
            .ok()?
            .iter()
            .find(|o| o.category.as_deref() == Some("model") || o.id == "model")
            .cloned()
    }

    /// Send the user turn. Content blocks: native image blocks when the
    /// agent advertised the `image` prompt capability, `@<path>` mentions
    /// otherwise.
    pub async fn send_message(&mut self, message: &str, images: &[String]) -> Result<i64> {
        let session_id = self
            .acp_session_id
            .clone()
            .context("ACP session not established")?;
        let mut prompt: Vec<Value> = Vec::new();
        if !message.is_empty() {
            prompt.push(json!({"type": "text", "text": message}));
        }
        for path in images {
            if self.capabilities.supports_image_prompt {
                if let Some(block) = image_block(path) {
                    prompt.push(block);
                    continue;
                }
            }
            prompt.push(json!({"type": "text", "text": format!("@{path}")}));
        }
        if prompt.is_empty() {
            prompt.push(json!({"type": "text", "text": ""}));
        }
        let prompt_id = self.next_request_id.next();
        self.last_prompt_id = prompt_id;
        let request = OutgoingMessage {
            jsonrpc: "2.0",
            id: Some(prompt_id),
            method: "session/prompt".into(),
            params: Some(json!({"sessionId": session_id, "prompt": prompt})),
        };
        self.write_message(&request).await?;
        Ok(prompt_id)
    }

    /// Cancel the in-flight turn (`session/cancel` notification).
    pub async fn cancel(&mut self) -> Result<()> {
        let session_id = self
            .acp_session_id
            .clone()
            .context("ACP session not established")?;
        let notification = OutgoingMessage {
            jsonrpc: "2.0",
            id: None,
            method: "session/cancel".into(),
            params: Some(json!({"sessionId": session_id})),
        };
        self.write_message(&notification).await
    }

    /// JSON-RPC id of the oldest pending permission request, if any. The
    /// frontend's respond_permission carries only the conversation id, so the
    /// oldest pending request is the one being answered (agents ask one at a
    /// time — they block the turn on the response).
    pub fn first_pending_permission(&self) -> Option<i64> {
        self.pending
            .lock()
            .expect("pending poisoned")
            .keys()
            .copied()
            .min()
    }

    /// Respond to a pending `session/request_permission` from the agent.
    /// `allow` selects the stored allow-ish/reject-ish option id.
    pub async fn respond_permission(&mut self, request_id: i64, allow: bool) -> Result<()> {
        let choice = self
            .pending
            .lock()
            .expect("pending poisoned")
            .get(&request_id)
            .cloned()
            .context("no pending permission request with that id")?;
        let selected = if allow {
            choice.allow_option_id
        } else {
            choice.reject_option_id
        };
        self.pending
            .lock()
            .expect("pending poisoned")
            .remove(&request_id);
        log::info!("[respond_permission] ACP request {request_id}: allow={allow}");
        self.respond(
            request_id,
            json!({"outcome": {"outcome": "selected", "optionId": selected}}),
        )
        .await
    }

    /// Answer every pending permission request with `cancelled`. The ACP spec
    /// requires clients to do this when the turn is cancelled.
    pub async fn cancel_pending_permissions(&mut self) {
        self.turn_ctx().cancel_pending_permissions().await;
    }

    /// Write a JSON-RPC response to an agent->client request.
    async fn respond(&self, id: i64, result: Value) -> Result<()> {
        let msg = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let line = serde_json::to_string(&msg)?;
        self.write_line(&line).await
    }

    async fn write_message(&self, msg: &OutgoingMessage) -> Result<()> {
        let line = serde_json::to_string(msg)?;
        self.write_line(&line).await
    }

    async fn write_line(&self, line: &str) -> Result<()> {
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .context("failed to write to ACP agent stdin")?;
        stdin
            .write_all(b"\n")
            .await
            .context("failed to write newline")?;
        stdin.flush().await.context("failed to flush ACP stdin")?;
        self.touch();
        Ok(())
    }

    /// The request id `send_message` last allocated for its `session/prompt`
    /// — the response `read_acp_turn` must wait for.
    pub fn last_prompt_id(&self) -> i64 {
        self.last_prompt_id
    }

    fn touch(&self) {
        if let Ok(mut t) = self.last_active.lock() {
            *t = Instant::now();
        }
    }

    /// Read one JSON-RPC envelope (line-delimited).
    async fn read_envelope(&self) -> Result<IncomingEnvelope> {
        let mut guard = self.stdout.lock().await;
        let mut line = String::new();
        let n = guard.read_line(&mut line).await?;
        if n == 0 {
            anyhow::bail!("ACP agent stdout closed (EOF)");
        }
        self.touch();
        serde_json::from_str(line.trim())
            .with_context(|| format!("invalid JSON-RPC from ACP agent: {line:.200}"))
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn activity(&self) -> Arc<StdMutex<Instant>> {
        Arc::clone(&self.last_active)
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    }

    pub async fn kill(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        if let Some(id) = self.child.id() {
            #[cfg(unix)]
            unsafe {
                libc::kill(id as i32, libc::SIGTERM);
            }
        }
    }
}

/// Drain agent stderr into a bounded tail (startup failures are usually only
/// visible there).
fn spawn_stderr_drain(stderr: tokio::process::ChildStderr, tail: Arc<StdMutex<String>>) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(mut t) = tail.lock() {
                        t.push_str(line.trim_end());
                        t.push('\n');
                        let len = t.len();
                        if len > 8 * 1024 {
                            t.drain(..len - 8 * 1024);
                        }
                    }
                }
            }
        }
    });
}

/// Build a native image content block for an attachment path (base64 data URL
/// style — ACP uses the MCP content shape). Falls back to None when unreadable
/// or the extension has no MIME mapping (caller degrades to @mention).
fn image_block(path: &str) -> Option<Value> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    };
    let bytes = std::fs::read(path).ok()?;
    Some(json!({
        "type": "image",
        "data": STANDARD.encode(&bytes),
        "mimeType": mime,
    }))
}

fn as_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_u64().map(|u| u as i64))
}

// ---------------------------------------------------------------------------
// Client-managed terminals (ACP `terminal/*` methods)
//
// With the `terminal` client capability advertised, agents (notably
// claude-code-acp's Bash) delegate running commands to Pixie: the agent asks
// the client to spawn the process (`terminal/create`), displays live output in
// the tool card via the client, and reads the exit status back
// (`terminal/wait_for_exit` / `terminal/output`). Pixie runs the process with
// piped stdio (no interactive PTY in v1) and streams its output into the
// linked tool card as partial `ToolEventKind::Update` snapshots.
// ---------------------------------------------------------------------------

/// One tool-card link to a terminal. `child_session` is set when the linked
/// tool call belongs to a subagent session rather than the main transcript.
#[derive(Debug, Clone)]
pub struct AcpTerminalLink {
    pub tool_call_id: String,
    /// Child (subagent) session the tool call belongs to, if any.
    pub child_session: Option<String>,
}

/// Terminal exit status: (exit code, signal name). Both None when the
/// process terminated without a usable status.
pub type TerminalExit = (Option<u64>, Option<String>);

/// A process spawned on behalf of the agent via `terminal/create`. All state
/// is Arc'd: the turn reader answers the agent's `terminal/*` requests, a
/// per-turn pump task in `lib.rs` streams new output to the UI, and drain
/// tasks collect stdout/stderr into the bounded buffer.
#[derive(Clone)]
pub struct AcpTerminal {
    pub pid: Option<u32>,
    /// Accumulated stdout+stderr, truncated from the front to honor the
    /// agent's `outputByteLimit` (default 64 KiB).
    pub output: Arc<StdMutex<String>>,
    pub byte_limit: usize,
    /// Set once the process exits: (exitCode, signal).
    pub exit: Arc<StdMutex<Option<TerminalExit>>>,
    /// Tool cards rendering this terminal (learned from `terminal` content
    /// blocks on the agent's tool_call / tool_call_update).
    pub links: Arc<StdMutex<Vec<AcpTerminalLink>>>,
}

/// Session-scoped terminal registry. Lives on `AcpSession`, cloned into every
/// `AcpTurnCtx`, so a terminal created during one turn can be read or released
/// during a later one (background commands outlive their turn).
pub type AcpTerminalMap = Arc<StdMutex<HashMap<String, AcpTerminal>>>;

/// Default retained output when the agent omits `outputByteLimit`.
const DEFAULT_TERMINAL_BYTE_LIMIT: usize = 64 * 1024;

/// Signal name for the common termination causes (exit-status reporting).
#[cfg(unix)]
fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        3 => "SIGQUIT".into(),
        6 => "SIGABRT".into(),
        9 => "SIGKILL".into(),
        13 => "SIGPIPE".into(),
        15 => "SIGTERM".into(),
        n => format!("signal {n}"),
    }
}

/// Hard-kill a process by pid (used by `terminal/kill`; the reaper task owns
/// the `Child`, so the handle itself is not reachable).
fn kill_pid(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .spawn();
    }
}

/// Append `chunk` to the terminal buffer, truncating from the front once the
/// agent's byte limit is exceeded (the spec's truncation contract).
fn push_terminal_output(term: &AcpTerminal, chunk: &str) {
    if chunk.is_empty() {
        return;
    }
    if let Ok(mut buf) = term.output.lock() {
        buf.push_str(chunk);
        let limit = term.byte_limit;
        if buf.len() > limit {
            // Truncate at a char boundary so the buffer stays valid UTF-8.
            let cut = buf.len() - limit;
            let start = buf
                .char_indices()
                .map(|(i, _)| i)
                .find(|&i| i >= cut)
                .unwrap_or(buf.len());
            buf.drain(..start);
        }
    }
}

/// Terminal output snapshot for UI emission / terminal/output responses.
pub fn terminal_snapshot(term: &AcpTerminal, cap: usize) -> String {
    term.output
        .lock()
        .map(|buf| truncate_text(&buf, cap))
        .unwrap_or_default()
}

/// `terminal/create` — spawn the agent-requested process, register it, and
/// start the drain/reaper tasks. Responds with the new terminalId.
async fn handle_terminal_create(ctx: &AcpTurnCtx, req_id: i64, envelope: &IncomingEnvelope) {
    let params = envelope.params.clone().unwrap_or(Value::Null);
    let Some(command) = params.get("command").and_then(Value::as_str) else {
        let _ = respond_error(ctx, req_id, "terminal/create requires a command").await;
        return;
    };
    let args: Vec<String> = params
        .get("args")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let byte_limit = params
        .get("outputByteLimit")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_TERMINAL_BYTE_LIMIT)
        .max(1024);

    let mut cmd = tokio::process::Command::new(command);
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(cwd) = params.get("cwd").and_then(Value::as_str) {
        if !cwd.is_empty() {
            cmd.current_dir(cwd);
        }
    } else if let Some(dir) = &ctx.launch_cwd {
        cmd.current_dir(dir);
    }
    if let Some(env) = params.get("env").and_then(Value::as_array) {
        for var in env {
            let name = var.get("name").and_then(Value::as_str).unwrap_or_default();
            let value = var.get("value").and_then(Value::as_str).unwrap_or_default();
            if !name.is_empty() {
                cmd.env(name, value);
            }
        }
    }

    let spawned = cmd
        .spawn()
        .with_context(|| format!("terminal/create failed to spawn `{command}`"));
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            log::warn!("[acp] {}: terminal/create spawn error: {e}", ctx.engine_id);
            let _ = respond_error(ctx, req_id, &format!("failed to spawn: {e}")).await;
            return;
        }
    };
    let pid = child.id();
    log::info!(
        "[acp] {}: terminal/create `{command}` pid={pid:?}",
        ctx.engine_id
    );

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let term = AcpTerminal {
        pid,
        output: Arc::new(StdMutex::new(String::new())),
        byte_limit,
        exit: Arc::new(StdMutex::new(None)),
        links: Arc::new(StdMutex::new(Vec::new())),
    };

    // Drain tasks: append chunks to the bounded buffer as they arrive.
    let streams: Vec<Box<dyn tokio::io::AsyncRead + Unpin + Send>> = [
        stdout.map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        stderr.map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
    ]
    .into_iter()
    .flatten()
    .collect();
    for mut reader in streams {
        let term = term.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            use tokio::io::AsyncReadExt;
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                        push_terminal_output(&term, &chunk);
                    }
                }
            }
        });
    }

    // Reaper task: owns the Child, records the exit status when it lands.
    {
        let exit = Arc::clone(&term.exit);
        tokio::spawn(async move {
            let status = child.wait().await.ok();
            let recorded: Option<(Option<u64>, Option<String>)> = status.and_then(|s| {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(sig) = s.signal() {
                        return Some((None, Some(signal_name(sig))));
                    }
                    s.code().map(|c| (Some(c as u64), None))
                }
                #[cfg(not(unix))]
                {
                    s.code().map(|c| (Some(c as u64), None))
                }
            });
            if let Ok(mut slot) = exit.lock() {
                *slot = Some(recorded.unwrap_or((None, None)));
            }
        });
    }

    let terminal_id = uuid::Uuid::new_v4().to_string();
    if let Ok(mut map) = ctx.terminals.lock() {
        map.insert(terminal_id.clone(), term);
    }
    let _ = ctx
        .respond(req_id, json!({"terminalId": terminal_id}))
        .await;
}

/// `terminal/output` — respond with the accumulated output and exit status.
async fn handle_terminal_output(ctx: &AcpTurnCtx, req_id: i64, envelope: &IncomingEnvelope) {
    let params = envelope.params.as_ref();
    let terminal_id = params
        .and_then(|p| p.get("terminalId"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(term) = lookup_terminal(ctx, terminal_id) else {
        let _ = respond_error(ctx, req_id, "unknown terminalId").await;
        return;
    };
    let output = terminal_snapshot(&term, term.byte_limit);
    let exit = term
        .exit
        .lock()
        .ok()
        .and_then(|s| s.as_ref().cloned())
        .map(|(code, sig)| json!({"exitCode": code, "signal": sig}));
    let _ = ctx
        .respond(
            req_id,
            json!({"output": output, "truncated": false, "exitStatus": exit}),
        )
        .await;
}

/// `terminal/wait_for_exit` — the response must not block the turn reader
/// (permission requests and other notifications still flow), so a task waits
/// for the reaper to land the status and answers asynchronously.
fn handle_terminal_wait(ctx: &AcpTurnCtx, req_id: i64, envelope: &IncomingEnvelope) {
    let params = envelope.params.as_ref();
    let terminal_id = params
        .and_then(|p| p.get("terminalId"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(term) = lookup_terminal(ctx, terminal_id) else {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let _ = ctx
                .respond(
                    req_id,
                    json!({"exitCode": None::<u64>, "signal": None::<String>}),
                )
                .await;
        });
        return;
    };
    let exit = Arc::clone(&term.exit);
    let ctx = ctx.clone();
    tokio::spawn(async move {
        loop {
            let landed = exit.lock().ok().and_then(|s| s.as_ref().cloned());
            if let Some((code, sig)) = landed {
                let _ = ctx
                    .respond(req_id, json!({"exitCode": code, "signal": sig}))
                    .await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
}

/// `terminal/kill` — hard-kill the process (the reaper records the status).
async fn handle_terminal_kill(ctx: &AcpTurnCtx, req_id: i64, envelope: &IncomingEnvelope) {
    let params = envelope.params.as_ref();
    let terminal_id = params
        .and_then(|p| p.get("terminalId"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(term) = lookup_terminal(ctx, terminal_id) else {
        let _ = respond_error(ctx, req_id, "unknown terminalId").await;
        return;
    };
    if let Some(pid) = term.pid {
        kill_pid(pid);
    }
    let _ = ctx.respond(req_id, json!({})).await;
}

/// `terminal/release` — forget the terminal. A still-running process is
/// killed: the spec frames release as freeing the terminal's resources.
async fn handle_terminal_release(ctx: &AcpTurnCtx, req_id: i64, envelope: &IncomingEnvelope) {
    let params = envelope.params.as_ref();
    let terminal_id = params
        .and_then(|p| p.get("terminalId"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let removed = ctx
        .terminals
        .lock()
        .ok()
        .and_then(|mut map| map.remove(terminal_id));
    if let Some(term) = &removed {
        if let (Some(pid), Ok(exit)) = (term.pid, term.exit.lock()) {
            if exit.is_none() {
                kill_pid(pid);
            }
        }
    }
    let _ = ctx.respond(req_id, json!({})).await;
}

fn lookup_terminal(ctx: &AcpTurnCtx, terminal_id: &str) -> Option<AcpTerminal> {
    ctx.terminals.lock().ok()?.get(terminal_id).cloned()
}

/// Answer an agent request with a JSON-RPC error (does not end the turn —
/// the agent decides how to proceed).
async fn respond_error(ctx: &AcpTurnCtx, req_id: i64, message: &str) -> Result<()> {
    let err =
        json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": message}});
    let line = serde_json::to_string(&err)?;
    ctx.write_line_raw(&line).await
}

/// Scan a session/update `tool_call` / `tool_call_update` for `terminal`
/// content blocks and remember which tool card renders each terminal. The
/// pump task in `lib.rs` uses these links to stream live output into the UI.
fn record_terminal_links(
    ctx: &AcpTurnCtx,
    envelope: &IncomingEnvelope,
    child_session: Option<&str>,
) {
    let Some(blocks) = envelope
        .params
        .as_ref()
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("content"))
        .and_then(Value::as_array)
        .cloned()
    else {
        return;
    };
    let Some(tool_call_id) = envelope
        .params
        .as_ref()
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("toolCallId"))
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    for block in &blocks {
        if block.get("type").and_then(Value::as_str) == Some("terminal") {
            if let Some(tid) = block.get("terminalId").and_then(Value::as_str) {
                if let Ok(mut map) = ctx.terminals.lock() {
                    if let Some(term) = map.get_mut(tid) {
                        if let Ok(mut links) = term.links.lock() {
                            if !links.iter().any(|l| l.tool_call_id == tool_call_id) {
                                links.push(AcpTerminalLink {
                                    tool_call_id: tool_call_id.clone(),
                                    child_session: child_session.map(str::to_string),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Turn reading — interleaved notifications, responses, and agent requests
// ---------------------------------------------------------------------------

/// The subset of an [`AcpSession`] the turn reader needs. The session is owned
/// by the sessions map while a turn is being read, so the reader borrows this
/// lightweight view (cloned Arcs) instead of the session itself.
#[derive(Clone)]
pub struct AcpTurnCtx {
    pub engine_id: String,
    pub stdout: Arc<Mutex<BufReader<ChildStdout>>>,
    pub stdin: Arc<Mutex<ChildStdin>>,
    pub pending: PendingPermissions,
    /// Shared config-options cache (`session/update` `config_option_update`
    /// pushes replace its contents; the model picker reads the same Arc).
    pub config_options: Arc<StdMutex<Vec<SessionConfigOption>>>,
    /// The agent-owned session id this turn prompts. `session/update`
    /// notifications carrying a DIFFERENT sessionId are child (subagent)
    /// sessions and get routed into the subagent card instead of the main
    /// transcript.
    pub session_id: Option<String>,
    /// Client-managed terminal registry (`terminal/create` etc.). The per-turn
    /// pump task in `lib.rs` streams linked terminals' output to the UI.
    pub terminals: AcpTerminalMap,
    /// Working directory the agent process was launched with — the fallback
    /// cwd for `terminal/create` when the agent omits one.
    pub launch_cwd: Option<PathBuf>,
}

impl AcpTurnCtx {
    async fn write_line_raw(&self, line: &str) -> Result<()> {
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn respond(&self, id: i64, result: Value) -> Result<()> {
        let msg = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let line = serde_json::to_string(&msg)?;
        self.write_line_raw(&line).await
    }

    /// Answer every pending permission request with `cancelled` (spec
    /// requirement when the client cancels a turn).
    pub async fn cancel_pending_permissions(&self) {
        let ids: Vec<i64> = {
            let pending = self.pending.lock().expect("pending poisoned");
            pending.keys().copied().collect()
        };
        for id in ids {
            let _ = self
                .respond(id, json!({"outcome": {"outcome": "cancelled"}}))
                .await;
            self.pending.lock().expect("pending poisoned").remove(&id);
        }
    }

    /// Auto-approve a pending permission request with the stored allow-ish
    /// option (`allow_once` semantics — one tool call, never persisted).
    /// Headless turns (scheduled tasks / loop iterations) have no UI to answer
    /// with; silently answering keeps them unattended. A no-longer-pending id
    /// (already cancelled by a stop) is a no-op.
    pub async fn respond_allow(&self, request_id: i64) {
        let choice = {
            let mut pending = self.pending.lock().expect("pending poisoned");
            pending.remove(&request_id)
        };
        let Some(choice) = choice else {
            return;
        };
        log::info!("[acp] auto-allowing permission request {request_id} (headless)");
        let _ = self
            .respond(
                request_id,
                json!({"outcome": {"outcome": "selected", "optionId": choice.allow_option_id}}),
            )
            .await;
    }
}

impl AcpSession {
    /// Snapshot the turn-reading view of this session.
    pub fn turn_ctx(&self) -> AcpTurnCtx {
        AcpTurnCtx {
            engine_id: self.engine_id.clone(),
            stdout: Arc::clone(&self.stdout),
            stdin: Arc::clone(&self.stdin),
            pending: Arc::clone(&self.pending),
            config_options: Arc::clone(&self.config_options),
            session_id: self.acp_session_id.clone(),
            terminals: Arc::clone(&self.terminals),
            launch_cwd: self.launch_cwd.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Turn outcome + session policy
//
// Shared by the interactive turn reader, the headless (scheduled task / loop)
// turns and the readiness probe.
// ---------------------------------------------------------------------------

/// How long a single `read_line` may block before we consider the stream
/// stalled. A healthy agent emits updates frequently, so a silence longer than
/// this strongly implies the process is wedged (OOM, network partition, OS
/// suspend/resume, etc.). On timeout we re-check whether the child is still
/// alive before treating it as a crash.
pub const READ_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(180);

/// How many consecutive heartbeat timeouts (each `READ_HEARTBEAT_TIMEOUT` long)
/// we tolerate before declaring an alive-but-silent process wedged and
/// treating it as a crash. With the defaults (180s x 3) a genuinely-thinking
/// agent gets ~9 minutes of silence before we give up — far beyond any normal
/// tool/think duration — while a truly stuck process is recovered in bounded
/// time.
pub const MAX_HEARTBEAT_TIMEOUTS: usize = 3;

/// Idle sessions are shut down after this duration.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(1800); // 30 minutes

/// Maximum number of agent sessions kept alive simultaneously.
pub const MAX_SESSIONS: usize = 10;

/// A structured outcome of one turn read, so the caller can distinguish a
/// clean final result from an explicit error, a user stop, and a crash.
#[derive(Debug)]
#[allow(dead_code)]
pub enum TurnOutcome {
    /// The turn completed normally (the prompt response arrived).
    Done(String),
    /// The agent emitted an explicit error event and then ended the turn. This
    /// is a *terminal* outcome (the model/agent gave up — e.g. rate limit,
    /// content filter, upstream API error) — it must NOT emit `agent-done`,
    /// because the error event was already forwarded to the frontend via
    /// `on_events` (which emitted `agent-error` and marked the message as
    /// errored). The streamed partial text is preserved for callers that
    /// want to surface it.
    Errored(String),
    /// The user deliberately stopped this turn (session/cancel). The streamed
    /// partial output is preserved in `partial`.
    Stopped { partial: String },
    /// The agent process died unexpectedly mid-turn. `partial` holds whatever
    /// was streamed before the crash; `reason` is a human-readable diagnosis
    /// (exit code / EOF / read error) suitable for logs and the UI.
    Crashed { partial: String, reason: String },
}

/// Read one ACP turn: consumes stdout until the `session/prompt` response for
/// `prompt_id` arrives, forwarding `session/update` notifications as
/// [`NormalizedEvent`]s and answering/discharging agent->client requests.
///
/// Heartbeat timeout, stop polling and activity refresh guard the read loop;
/// the terminal condition is the prompt *response*, whose `stopReason`
/// classifies the outcome:
/// - `end_turn` / `max_tokens` / `max_turn_requests` / `refusal` → Done
///   (refusal text is surfaced via the final text, not an error — the turn
///   did complete)
/// - `cancelled` → Stopped
/// - prompt response carrying a JSON-RPC error → Errored
pub async fn read_acp_turn<F, S, A>(
    ctx: &AcpTurnCtx,
    prompt_id: i64,
    mut on_events: F,
    is_stopped: S,
    mut on_activity: A,
) -> TurnOutcome
where
    F: FnMut(&[NormalizedEvent]),
    S: Fn() -> bool,
    A: FnMut(),
{
    let mut guard = ctx.stdout.lock().await;
    let mut state = TurnState::new();
    let mut consecutive_heartbeat_timeouts = 0usize;
    let engine_id = ctx.engine_id.clone();

    // The session exists by now (`ensure_session` ran), so announce it before
    // the first update: the backend remembers it for the next resume, and the
    // frontend stores it on the conversation — which is what lets the native
    // CLI terminal reopen THIS session rather than a new one.
    if let Some(sid) = ctx.session_id.as_deref() {
        on_events(&[NormalizedEvent::SessionEstablished {
            session_id: sid.to_string(),
        }]);
    }

    loop {
        if is_stopped() {
            return TurnOutcome::Stopped {
                partial: std::mem::take(&mut state.final_text),
            };
        }

        let mut line = String::new();
        // No wall-clock ceiling on the turn itself — long tasks may legitimately
        // run for hours; only the consecutive-silence detector (below) decides
        // a process is wedged.
        let read_result =
            tokio::time::timeout(READ_HEARTBEAT_TIMEOUT, guard.read_line(&mut line)).await;
        match read_result {
            Err(_) => {
                consecutive_heartbeat_timeouts += 1;
                if consecutive_heartbeat_timeouts >= MAX_HEARTBEAT_TIMEOUTS {
                    log::error!("[acp] {engine_id}: stdout stalled for {consecutive_heartbeat_timeouts} heartbeats; treating as crash");
                    return TurnOutcome::Crashed {
                        partial: std::mem::take(&mut state.final_text),
                        reason:
                            "agent produced no output for an extended period (process appears hung)"
                                .into(),
                    };
                }
                continue;
            }
            Ok(Ok(0)) => {
                return TurnOutcome::Crashed {
                    partial: std::mem::take(&mut state.final_text),
                    reason: "ACP agent stdout closed unexpectedly (EOF)".into(),
                };
            }
            Ok(Ok(_)) => {
                consecutive_heartbeat_timeouts = 0;
                on_activity();
            }
            Ok(Err(e)) => {
                return TurnOutcome::Crashed {
                    partial: std::mem::take(&mut state.final_text),
                    reason: format!("error reading ACP agent stdout: {e}"),
                };
            }
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let envelope: IncomingEnvelope = match serde_json::from_str(trimmed) {
            Ok(e) => e,
            Err(e) => {
                log::warn!("[acp] {engine_id}: dropping malformed line: {e} ({line:.200})");
                continue;
            }
        };

        // --- Agent -> client request (must be answered) ---
        if let (Some(req_id), Some(method)) = (
            envelope.id.as_ref().and_then(as_i64),
            envelope.method.as_deref(),
        ) {
            match method {
                "session/request_permission" => {
                    handle_permission_request(ctx, req_id, &envelope, &mut on_events);
                }
                "terminal/create" => {
                    handle_terminal_create(ctx, req_id, &envelope).await;
                }
                "terminal/output" => {
                    handle_terminal_output(ctx, req_id, &envelope).await;
                }
                "terminal/wait_for_exit" => {
                    handle_terminal_wait(ctx, req_id, &envelope);
                }
                "terminal/kill" => {
                    handle_terminal_kill(ctx, req_id, &envelope).await;
                }
                "terminal/release" => {
                    handle_terminal_release(ctx, req_id, &envelope).await;
                }
                "fs/read_text_file" | "fs/write_text_file" | "elicitation/create" => {
                    // We advertise none of these capabilities, so agents MUST
                    // not call them; answer with a JSON-RPC error so the turn
                    // can continue (a silent drop would deadlock the agent).
                    log::warn!("[acp] {engine_id}: refusing unsupported agent request {method}");
                    let err = json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": format!("Pixie does not support {method}")}});
                    if let Ok(l) = serde_json::to_string(&err) {
                        let _ = ctx.write_line_raw(&l).await;
                    }
                }
                _ => {
                    log::warn!("[acp] {engine_id}: unknown agent request {method}; erroring");
                    let err = json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": format!("unknown method {method}")}});
                    if let Ok(l) = serde_json::to_string(&err) {
                        let _ = ctx.write_line_raw(&l).await;
                    }
                }
            }
            continue;
        }

        // --- Response to one of OUR requests ---
        if envelope.method.is_none() && envelope.id.is_some() {
            let id = envelope.id.as_ref().and_then(as_i64);
            if id == Some(prompt_id) {
                // Terminal: this response ends the turn.
                if let Some(err) = envelope.error {
                    state.errored = true;
                    state.error_message = Some(format!("ACP prompt failed: {err}"));
                } else {
                    let reason = envelope
                        .result
                        .as_ref()
                        .and_then(|r| r.get("stopReason"))
                        .and_then(Value::as_str)
                        .unwrap_or("end_turn")
                        .to_string();
                    state.stop_reason = Some(reason.clone());
                    if reason == "cancelled" {
                        return TurnOutcome::Stopped {
                            partial: std::mem::take(&mut state.final_text),
                        };
                    }
                }
                break;
            }
            // Response to session/new or something else in-turn — ignore.
            continue;
        }

        // --- Notification ---
        if envelope.method.as_deref() == Some("session/update") {
            // A `session/update` carrying a DIFFERENT sessionId than the one
            // this turn prompted belongs to a CHILD (subagent) session — the
            // RFD delivers child events on the parent's connection. Route
            // them into the subagent card instead of the main transcript.
            let update_sid = envelope
                .params
                .as_ref()
                .and_then(|p| p.get("sessionId"))
                .and_then(Value::as_str);
            let is_child = match (update_sid, ctx.session_id.as_deref()) {
                (Some(u), Some(own)) => u != own,
                _ => false,
            };
            let child_sid = if is_child {
                update_sid.map(str::to_string)
            } else {
                None
            };

            // Remember which tool card renders each client-managed terminal
            // (its `terminal` content block) — the pump task in `lib.rs`
            // streams the terminal's live output through these links.
            record_terminal_links(ctx, &envelope, child_sid.as_deref());

            // A `config_option_update` push (e.g. the agent switched models)
            // refreshes the shared cache the model picker reads. No normalized
            // event exists for it — the cache IS the consumption. Only the
            // OWN session's pushes apply (child config is the agent's business).
            if !is_child {
                if let Some(update) = envelope.params.as_ref().and_then(|p| p.get("update")) {
                    if update.get("sessionUpdate").and_then(Value::as_str)
                        == Some("config_option_update")
                    {
                        if let Ok(new_options) = serde_json::from_value::<Vec<SessionConfigOption>>(
                            update.get("configOptions").cloned().unwrap_or(Value::Null),
                        ) {
                            if let Ok(mut cached) = ctx.config_options.lock() {
                                *cached = new_options;
                            }
                        }
                        continue;
                    }
                }
            }
            if let Some(mut events) = map_session_update(&envelope) {
                fill_terminal_results(ctx, &mut events);
                if let Some(sid) = &child_sid {
                    // Child-session events are wrapped: the UI renders them in
                    // the subagent's card, and they must NOT accumulate into
                    // this turn's final text.
                    let wrapped: Vec<NormalizedEvent> = events
                        .into_iter()
                        .map(|e| NormalizedEvent::SubagentChildEvent {
                            session_id: sid.clone(),
                            event: Box::new(e),
                        })
                        .collect();
                    on_events(&wrapped);
                } else {
                    // The prompt response carries only a stopReason — no final
                    // text payload — so the turn's final text is the accumulation
                    // of streamed `agent_message_chunk` deltas.
                    for evt in &events {
                        if let NormalizedEvent::TextDelta { text, .. } = evt {
                            state.final_text.push_str(text);
                        }
                    }
                    on_events(&events);
                }
            }
            continue;
        }
        // Other notifications (logging etc.) — ignore.
    }

    if state.errored {
        TurnOutcome::Errored(
            state
                .error_message
                .unwrap_or_else(|| "ACP turn failed".into()),
        )
    } else {
        TurnOutcome::Done(state.final_text)
    }
}

/// Parse a `session/request_permission` request, forward it to the frontend
/// as `NormalizedEvent::PermissionRequest`, and remember the option ids so
/// `respond_permission` can answer later.
fn handle_permission_request<F>(
    ctx: &AcpTurnCtx,
    req_id: i64,
    envelope: &IncomingEnvelope,
    on_events: &mut F,
) where
    F: FnMut(&[NormalizedEvent]),
{
    let Some(params) = envelope.params.as_ref() else {
        return;
    };
    let tool_call = params.get("toolCall").cloned().unwrap_or(Value::Null);
    let tool_name = tool_call
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            // Fall back to the title's first word when no programmatic name.
            tool_call
                .get("title")
                .and_then(Value::as_str)
                .and_then(|t| t.split_whitespace().next())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "tool".to_string());

    // Pick the first allow-ish and reject-ish option by kind.
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut allow_id: Option<String> = None;
    let mut reject_id: Option<String> = None;
    for opt in &options {
        let kind = opt.get("kind").and_then(Value::as_str).unwrap_or("");
        let id = opt.get("optionId").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            continue;
        }
        if kind == "allow_once" || kind == "allow_always" {
            allow_id.get_or_insert(id.to_string());
        } else if kind == "reject_once" || kind == "reject_always" {
            reject_id.get_or_insert(id.to_string());
        }
    }
    // Degenerate option lists: fall back to first option = allow, or synthesize.
    let allow_id = allow_id.unwrap_or_else(|| {
        options
            .first()
            .and_then(|o| o.get("optionId"))
            .and_then(Value::as_str)
            .unwrap_or("allow")
            .to_string()
    });
    let reject_id = reject_id.unwrap_or_else(|| "reject".to_string());

    let input = tool_call.get("rawInput").cloned().unwrap_or(Value::Null);

    ctx.pending.lock().expect("pending poisoned").insert(
        req_id,
        PendingPermission {
            allow_option_id: allow_id,
            reject_option_id: reject_id,
        },
    );
    on_events(&[NormalizedEvent::PermissionRequest {
        id: req_id.to_string(),
        tool_name,
        input,
    }]);
}

/// Backfill a tool Result with its linked terminal's output when the agent
/// sent no content of its own (the client ran the command, so Pixie is the
/// only one holding the output).
fn fill_terminal_results(ctx: &AcpTurnCtx, events: &mut [NormalizedEvent]) {
    for evt in events {
        let NormalizedEvent::Tool(te) = evt else {
            continue;
        };
        let ToolEventKind::Result {
            content: None,
            is_error,
        } = &te.kind
        else {
            continue;
        };
        let term = ctx.terminals.lock().ok().and_then(|map| {
            map.values()
                .find(|t| {
                    t.links
                        .lock()
                        .map(|l| l.iter().any(|link| link.tool_call_id == te.id))
                        .unwrap_or(false)
                })
                .cloned()
        });
        let Some(term) = term else { continue };
        let snap = terminal_snapshot(&term, MAX_TOOL_RESULT_CHARS);
        if !snap.is_empty() {
            te.kind = ToolEventKind::Result {
                content: Some(snap),
                is_error: *is_error,
            };
        }
    }
}

/// Convert a `session/update` notification into normalized events.
fn map_session_update(envelope: &IncomingEnvelope) -> Option<Vec<NormalizedEvent>> {
    let update = envelope.params.as_ref()?.get("update")?;
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;

    match kind {
        "agent_message_chunk" => {
            let text = content_block_text(update.get("content"))?;
            (!text.is_empty()).then(|| {
                vec![NormalizedEvent::TextDelta {
                    text,
                    event_type: "delta",
                }]
            })
        }
        "agent_thought_chunk" => {
            let text = content_block_text(update.get("content"))?;
            (!text.is_empty()).then(|| vec![NormalizedEvent::ThinkingText { content: text }])
        }
        "tool_call" => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)?
                .to_string();
            // ACP agents may omit `name` and only send a human-readable
            // `title` (or a `kind`). Prefer the programmatic name, fall back
            // to title/kind so the UI never renders a bare "tool".
            let name = update
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    update
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .or_else(|| {
                    update
                        .get("kind")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let input = update.get("rawInput").cloned().filter(|v| !v.is_null());
            let input_str = input.as_ref().map(|v| v.to_string());
            Some(vec![NormalizedEvent::Tool(ToolEvent {
                id,
                kind: ToolEventKind::Start {
                    name,
                    input: input_str,
                },
            })])
        }
        "tool_call_update" => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)?
                .to_string();
            let status = update.get("status").and_then(Value::as_str);
            match status {
                Some("completed") | Some("failed") => {
                    let is_error = status == Some("failed");
                    let content = tool_result_text(update.get("content"));
                    Some(vec![NormalizedEvent::Tool(ToolEvent {
                        id,
                        kind: ToolEventKind::Result { content, is_error },
                    })])
                }
                // `pending` means the input is still streaming or we are
                // awaiting approval — nothing to show yet.
                Some("pending") => None,
                // `in_progress` (or a status-less content patch, e.g. a
                // client-managed terminal's live output reference): surface
                // the partial output as a REPLACEMENT snapshot.
                _ => {
                    let content = tool_result_text(update.get("content"))?;
                    Some(vec![NormalizedEvent::Tool(ToolEvent {
                        id,
                        kind: ToolEventKind::Update { content },
                    })])
                }
            }
        }
        "usage_update" => {
            let used = update.get("used").and_then(Value::as_u64).unwrap_or(0);
            let size = update.get("size").and_then(Value::as_u64).unwrap_or(0);
            let cost = update.pointer("/cost/amount").and_then(Value::as_f64);
            Some(vec![NormalizedEvent::Usage(UsageInfo {
                kind: "turn",
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                context_tokens: Some(used),
                cost_usd: cost,
                duration_ms: None,
                num_turns: None,
                // Report the window size through the model slot so the
                // frontend's occupancy indicator can compute used/size.
                model: Some(format!("__ctx__{used}/{size}")),
                stop_reason: None,
            })])
        }
        "compaction_update" => {
            // ID-addressed lifecycle (gated on the session.compaction
            // capability): in_progress -> terminal status, with the retained
            // summary riding on the terminal update (claude-code-acp).
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !matches!(
                status.as_str(),
                "in_progress" | "completed" | "failed" | "cancelled"
            ) {
                return None;
            }
            let summary = update
                .get("summary")
                .and_then(Value::as_array)
                .and_then(|blocks| content_block_text(Some(&Value::Array(blocks.clone()))));
            let error = update
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(vec![NormalizedEvent::CompactionStatus {
                status,
                summary,
                error,
            }])
        }
        "plan" => {
            // The agent's execution plan: a COMPLETE entry list each update
            // (the client replaces the whole plan per the spec).
            let entries = update.get("entries")?.as_array()?;
            let mapped: Vec<PlanEntryEvent> = entries
                .iter()
                .filter_map(|e| {
                    let content = e.get("content").and_then(Value::as_str)?.to_string();
                    let status = e
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("pending")
                        .to_string();
                    let priority = e
                        .get("priority")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    Some(PlanEntryEvent {
                        content,
                        status,
                        priority,
                    })
                })
                .collect();
            Some(vec![NormalizedEvent::PlanUpdate { entries: mapped }])
        }
        "notice" => {
            // Live fire-and-forget agent message (gated on the
            // session.notices capability).
            let severity = update
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("info")
                .to_string();
            let title = update.get("title").and_then(Value::as_str)?.to_string();
            let description = update
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(vec![NormalizedEvent::Notice {
                severity,
                title,
                description,
            }])
        }
        "subagent_update" => {
            // RFD-1992 association patch on the PARENT session: title /
            // description / state for a child session the parent owns.
            // Fields are patch-semantics (None = unchanged); the frontend
            // merges per field, keyed by the child session id.
            let session_id = update.get("sessionId").and_then(Value::as_str)?.to_string();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string);
            let description = update
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            let state = update
                .pointer("/state/state")
                .and_then(Value::as_str)
                .map(str::to_string);
            let state_detail = update
                .pointer("/state/error")
                .or_else(|| update.pointer("/state/stopReason"))
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(vec![NormalizedEvent::SubagentUpdate {
                session_id,
                title,
                description,
                state,
                state_detail,
            }])
        }
        "session_info_update" => {
            // The agent's own session metadata. The interesting field is a
            // generated `title` (Claude Code's AI-written summary, pushed a
            // few seconds into the session) — better than the page's
            // first-words title, so the UI adopts it. Updates without a title
            // (mode/state pushes, replay-end markers) map to nothing.
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            title.map(|title| vec![NormalizedEvent::SessionTitle { title }])
        }
        "user_message_chunk"
        | "available_commands_update"
        | "current_mode_update"
        | "compaction_summary_chunk"
        | "session_message"
        | "session_message_chunk" => {
            // Not modeled by Pixie's normalized event set. `session_message`
            // / `session_message_chunk` (inter-session messages of the
            // subagents RFD) are covered by the child-session event routing
            // and the Task tool result; `compaction_summary_chunk` streams
            // the summary that the terminal `compaction_update` carries in
            // full. Left explicit rather than silently dropped.
            None
        }
        _ => None,
    }
}

/// Concatenate text out of an ACP content block (single or array form).
fn content_block_text(block: Option<&Value>) -> Option<String> {
    let block = block?;
    match block {
        Value::Array(blocks) => {
            let mut buf = String::new();
            for b in blocks {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(t);
                }
            }
            Some(buf)
        }
        Value::Object(_) => block
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// Flatten a tool call's content array into a single result string for the
/// tool-result UI. `diff` content renders as a short "modified <path>" note
/// (Pixie's DiffViewer consumes diffs from dedicated events, not tool results).
fn tool_result_text(content: Option<&Value>) -> Option<String> {
    let blocks = match content {
        Some(Value::Array(a)) => a.clone(),
        Some(b @ Value::Object(_)) => vec![b.clone()],
        _ => return None,
    };
    let mut buf = String::new();
    for block in &blocks {
        let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
        match btype {
            "content" => {
                if let Some(t) = block.pointer("/content/text").and_then(Value::as_str) {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(t);
                }
            }
            "diff" => {
                let path = block.get("path").and_then(Value::as_str).unwrap_or("");
                if !buf.is_empty() {
                    buf.push('\n');
                }
                buf.push_str(&format!("[diff] {path}"));
            }
            _ => {}
        }
    }
    if buf.is_empty() {
        None
    } else {
        Some(truncate_text(&buf, MAX_TOOL_RESULT_CHARS))
    }
}

/// conversation_id -> live ACP agent subprocess. Lives in AppState; reaped
/// by the idle-reaper loop.
pub type AcpSessionMap = Arc<Mutex<HashMap<String, AcpSession>>>;

pub fn init_acp_session_map() -> AcpSessionMap {
    Arc::new(Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------------------
// Remote catalog — the official ACP registry (cdn.agentclientprotocol.com)
// ---------------------------------------------------------------------------

/// One agent entry fetched from the official registry. `npx` / `uvx` entries
/// are directly launchable (the package manager resolves the binary); `binary`
/// entries carry the leaf binary name and are marked launchable when that
/// binary is already present on the login shell's PATH.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpCatalogEntry {
    /// Registry id (used as the engine key: "acp/<id>").
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub icon: String,
    /// Normalized launch: command program + args. For binary entries this is
    /// the leaf binary name (e.g. `opencode`), resolved to the absolute path
    /// only at spawn time via the login-shell-aware binary discovery.
    pub command: String,
    pub args: Vec<String>,
    /// true when Pixie can launch it directly (npx/uvx are always launchable;
    /// binary entries are launchable when their binary is found on PATH).
    pub launchable: bool,
    /// Claude Code — listed first in Settings and badged as the recommended
    /// agent to install.
    #[serde(default)]
    pub recommended: bool,
}

/// URL of the official, hourly-updated registry index. JetBrains/Zed consume
/// the same feed; agents there are CI-verified to return valid authMethods.
pub const REGISTRY_CATALOG_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

/// Registry platform key for the host (e.g. `darwin-aarch64`), when known.
fn current_catalog_platform() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "darwin-aarch64",
        ("macos", "x86_64") => "darwin-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("linux", "x86_64") => "linux-x86_64",
        ("windows", "x86_64") => "windows-x86_64",
        ("windows", "aarch64") => "windows-arm64",
        _ => return None,
    })
}

/// Pick the binary `cmd` for the current platform out of a catalog
/// `binary` distribution map. Prefers the exact platform key, then any key
/// sharing the host OS prefix, then any key at all.
fn catalog_binary_cmd(dist: &Value) -> Option<String> {
    let binaries = dist.get("binary")?.as_object()?;
    if let Some(key) = current_catalog_platform() {
        if let Some(cmd) = binaries
            .get(key)
            .and_then(|v| v.get("cmd"))
            .and_then(Value::as_str)
        {
            return Some(cmd.to_string());
        }
    }
    let os_prefix = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    if let Some((_, spec)) = binaries.iter().find(|(k, _)| k.starts_with(os_prefix)) {
        if let Some(cmd) = spec.get("cmd").and_then(Value::as_str) {
            return Some(cmd.to_string());
        }
    }
    binaries
        .values()
        .next()
        .and_then(|v| v.get("cmd"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Bare binary name(s) to probe for a catalog `cmd` string. Registry `cmd`s
/// point into archives (`./bin/devin`, `.\dist-package\cursor-agent`,
/// `./coco-1.0.73+…/cortex`) or carry a platform extension (`amp-acp.exe`);
/// strip those down to a leaf NAME that `find_binary*` can look up on PATH.
fn catalog_binary_names(cmd: &str) -> Vec<String> {
    let trimmed = cmd
        .trim()
        .trim_start_matches("./")
        .trim_start_matches(".\\");
    let leaf = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    let leaf = leaf
        .strip_suffix(".exe")
        .or_else(|| leaf.strip_suffix(".cmd"))
        .unwrap_or(leaf);
    if leaf.is_empty() {
        Vec::new()
    } else {
        vec![leaf.to_string()]
    }
}

/// Download and normalize the official registry into launch configs.
/// Network-free failure returns an empty list (caller keeps the last one).
pub async fn fetch_catalog() -> Result<Vec<AcpCatalogEntry>> {
    let body = reqwest::get(REGISTRY_CATALOG_URL)
        .await
        .context("failed to reach the ACP registry")?
        .error_for_status()
        .context("ACP registry returned an error status")?
        .text()
        .await
        .context("failed to read the ACP registry body")?;

    let raw: Value = serde_json::from_str(&body).context("ACP registry returned invalid JSON")?;
    let agents = raw
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::with_capacity(agents.len());
    for a in agents {
        let id = a
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if id.is_empty() {
            continue;
        }
        let name = a
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| id.clone());
        // The catalog's own names carry transport suffixes ("Kiro CLI",
        // "pi ACP"): what the owner reads in the catalog list — and what a
        // newly enabled entry is stored as — is the tidy product name.
        let name = tidy_agent_name(&name).to_string();
        let dist = a.get("distribution").cloned().unwrap_or(Value::Null);
        // npx: {"npx": {"package": "...@1.2.3", "args": [...]}}
        // uvx: {"uvx": {"package": "...", "args": [...]}}
        let (command, args, launchable) =
            if let Some(spec) = dist.get("npx").or_else(|| dist.get("uvx")) {
                let package = spec
                    .get("package")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if package.is_empty() {
                    continue;
                }
                let mut args: Vec<String> = spec
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let runner = if dist.get("npx").is_some() {
                    "npx"
                } else {
                    "uvx"
                };
                args.insert(0, package);
                (runner.to_string(), args, true)
            } else if let Some(cmd) = catalog_binary_cmd(&dist) {
                // Binary distributions CAN be launched and auto-detected when
                // the binary is installed out of band: probe the login shell's
                // PATH (a Finder-launched macOS app has a minimal launchd PATH)
                // so an already-installed binary is a positive, not a false
                // negative shown as "install yourself".
                let names = catalog_binary_names(&cmd);
                let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
                let launchable = if name_refs.is_empty() {
                    false
                } else {
                    shared::find_binary_with_shell(&name_refs, &name)
                        .await
                        .is_ok()
                };
                (
                    names.first().cloned().unwrap_or_default(),
                    Vec::new(),
                    launchable,
                )
            } else {
                (String::new(), Vec::new(), false)
            };
        out.push(AcpCatalogEntry {
            name,
            id: id.clone(),
            description: a
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            version: a
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            icon: a
                .get("icon")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            command,
            args,
            launchable,
            recommended: is_recommended_key(&id),
        });
    }
    sort_recommended_first(&mut out, |e| e.recommended);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Registry loading + engine plumbing for mod.rs
// ---------------------------------------------------------------------------

static REGISTRY: std::sync::OnceLock<StdMutex<Vec<AcpAgentConfig>>> = std::sync::OnceLock::new();

fn registry() -> &'static StdMutex<Vec<AcpAgentConfig>> {
    REGISTRY.get_or_init(|| StdMutex::new(builtin_acp_agents()))
}

/// Replace the user registry (called at startup with config.json contents).
/// Built-in entries are always (re)added so a user config can't disable them
/// by omission; user entries with the same key override the built-ins' env.
///
/// The label of a bundled key is code-owned: a stored copy that still carries
/// an older shipped label ("Cursor Agent", "Gemini CLI") comes back under the
/// current one, so an old config cannot bring a stale name back. The owner's
/// own labels (custom agents) are kept exactly as stored.
pub fn load_registry(user_entries: Vec<AcpAgentConfig>) {
    let mut reg = registry().lock().expect("acp registry poisoned");
    let mut merged: Vec<AcpAgentConfig> = Vec::new();
    let shipped = builtin_acp_agents();
    for mut user in user_entries {
        // A key that is blank after trimming is as unusable as a missing one.
        user.key = user.key.trim().to_string();
        if user.key.is_empty() || user.command.is_empty() {
            continue;
        }
        if let Some(builtin) = shipped.iter().find(|a| a.key == user.key) {
            user.label = builtin.label.clone();
        } else if user.label.is_empty() {
            user.label = user.key.clone();
        }
        // agent_by_key finds the first match, so drop later duplicates — the
        // registry state and the persisted blob otherwise diverge silently.
        if merged.iter().any(|a| a.key == user.key) {
            continue;
        }
        merged.push(user);
    }
    for builtin in shipped {
        if !merged.iter().any(|a| a.key == builtin.key) {
            merged.push(builtin);
        }
    }
    *reg = merged;
}

/// All configured agents (for check_all_engines / engine enumeration), in
/// presentation order: the agents the owner added (catalog / custom) in
/// registry order first, then the bundled entries ([`builtin_acp_agents`]).
/// The in-process `builtin` engine is not an agent; its callers list it
/// first themselves.
///
/// The order is what every picker and the Settings rows render. Being
/// recommended (Claude Code) is a badge in Settings and the target of the
/// "nothing installed yet" reminder — it no longer moves an entry to the
/// front, so the owner's own agents are what they see first.
pub fn registry_agents() -> Vec<AcpAgentConfig> {
    let mut agents = registry().lock().expect("acp registry poisoned").clone();
    sort_user_added_first(&mut agents, |a| &a.key);
    agents
}

/// Bundled entries last, in their shipped order; everything else keeps its
/// relative order (stable). Decided by key so a copy of a bundled entry stored
/// in the owner's list (an edited env, say) sorts with the bundled ones.
pub fn sort_user_added_first<T>(items: &mut [T], key: impl Fn(&T) -> &str) {
    let shipped = builtin_acp_agents();
    items.sort_by_key(|item| {
        let k = key(item);
        // Non-bundled keys share one rank, so the stable sort keeps their order.
        let rank = shipped
            .iter()
            .position(|a| a.key == k)
            .unwrap_or(usize::MAX);
        (rank != usize::MAX, rank)
    });
}

/// Where an entry came from, for display: one of the `SOURCE_*` values. An
/// entry without a stored source is the bundled agent when its key is one of
/// the bundled keys, otherwise custom.
pub fn agent_source(agent: &AcpAgentConfig) -> &'static str {
    inferred_source(&agent.key, agent.source.as_deref(), false)
}

/// The source to give an entry that has none: its stored value when present,
/// `builtin` for a bundled key, `catalog` when `in_catalog` says the key is
/// an id of the current catalog, else `custom`.
pub fn inferred_source(key: &str, stored: Option<&str>, in_catalog: bool) -> &'static str {
    if let Some(s) = stored {
        return match s {
            SOURCE_BUILTIN => SOURCE_BUILTIN,
            SOURCE_CATALOG => SOURCE_CATALOG,
            _ => SOURCE_CUSTOM,
        };
    }
    if is_builtin_key(key) {
        SOURCE_BUILTIN
    } else if in_catalog {
        SOURCE_CATALOG
    } else {
        SOURCE_CUSTOM
    }
}

/// Startup backfill: entries persisted before `source` existed and whose key
/// is an id of the current catalog are marked `catalog` (a non-bundled key is
/// never guessed to be bundled). Returns whether anything changed; the
/// caller persists the reclassified entries.
pub fn backfill_catalog_sources(catalog: &[AcpCatalogEntry]) -> bool {
    let mut reg = registry().lock().expect("acp registry poisoned");
    let mut changed = false;
    for agent in reg.iter_mut() {
        if agent.source.is_some() || is_builtin_key(&agent.key) {
            continue;
        }
        if catalog.iter().any(|e| e.id == agent.key) {
            agent.source = Some(SOURCE_CATALOG.into());
            changed = true;
        }
    }
    changed
}

/// Look up one agent by full engine id ("acp/gemini").
pub fn agent_by_engine_id(engine_id: &str) -> Option<AcpAgentConfig> {
    acp_key_of(engine_id).and_then(agent_by_key)
}

/// Look up one agent by registry key.
pub fn agent_by_key(key: &str) -> Option<AcpAgentConfig> {
    registry()
        .lock()
        .expect("acp registry poisoned")
        .iter()
        .find(|a| a.key == key)
        .cloned()
}

/// Display name for an engine id ("acp/gemini" -> "Gemini"): the registry
/// entry's label without a transport suffix ([`tidy_agent_name`]).
pub fn display_name_for(engine_id: &str) -> String {
    acp_key_of(engine_id)
        .and_then(agent_by_key)
        .map(|a| a.display_name().to_string())
        .unwrap_or_else(|| engine_id.to_string())
}

// ---------------------------------------------------------------------------
// Startup auto-enable — detect installed agents and enable them
// ---------------------------------------------------------------------------

/// npx/uvx-distributed catalog agents resolve their package on demand, so
/// "installed" has no meaning for them — auto-enabling every one of them would
/// flood the picker with agents the user never touched.
fn is_package_runner(command: &str) -> bool {
    command == "npx" || command == "uvx"
}

/// Fold auto-detected, installed binary catalog agents into the registry —
/// without resurrecting an agent the owner explicitly disabled.
///
/// Pure decision function (unit-tested): the async wrapper does the network
/// fetch + binary probing, and this just decides which entries to add.
///
/// - `catalog`: the current catalog. Only `launchable` binary entries with a
///   non-empty `command` are candidates — npx/uvx agents are launchable on
///   demand and are never auto-enabled.
/// - `existing`: the current registry. A key already present keeps its stored
///   `enabled` flag — an `enabled:false` entry is the owner's explicit choice
///   and wins over auto-enable.
/// - `installed`: catalog commands found on PATH by the caller.
pub fn catalog_auto_enable_entries(
    catalog: &[AcpCatalogEntry],
    existing: &[AcpAgentConfig],
    installed: &HashSet<String>,
) -> Vec<AcpAgentConfig> {
    let existing_keys: HashSet<&str> = existing.iter().map(|a| a.key.as_str()).collect();
    let mut additions = Vec::new();
    for e in catalog {
        if e.command.is_empty() || !e.launchable || is_package_runner(&e.command) {
            continue;
        }
        if existing_keys.contains(e.id.as_str()) {
            continue; // already enabled OR explicitly disabled — never override
        }
        if !installed.contains(&e.command) {
            continue;
        }
        additions.push(AcpAgentConfig {
            key: e.id.clone(),
            label: e.name.clone(),
            command: e.command.clone(),
            args: e.args.clone(),
            env: HashMap::new(),
            probe_message: "ping".into(),
            enabled: true,
            source: Some(SOURCE_CATALOG.into()),
        });
    }
    additions
}

/// Startup auto-enable: given an already-fetched catalog (best-effort; callers
/// pass the last-known catalog or none), return the registry entries for
/// installed, not-yet-configured binary agents the owner hasn't disabled. The
/// caller merges these into the registry and persists them.
pub async fn auto_enable_installed(catalog: &[AcpCatalogEntry]) -> Vec<AcpAgentConfig> {
    let existing = registry_agents();
    let mut installed: HashSet<String> = HashSet::new();
    for e in catalog {
        if e.command.is_empty() || !e.launchable || is_package_runner(&e.command) {
            continue;
        }
        // Re-probe (cheap: the login-shell PATH lookup is TTL-cached in shared)
        // so a binary installed between the catalog fetch and now still shows.
        if shared::find_binary_with_shell(&[&e.command], &e.name)
            .await
            .is_ok()
        {
            installed.insert(e.command.clone());
        }
    }
    catalog_auto_enable_entries(catalog, &existing, &installed)
}

// ---------------------------------------------------------------------------
// Install / login guidance — "is the CLI installed, and how do I get it?"
//
// Every ACP agent is driven by a CLI the user must have on the machine. The
// functions here are pure and answer the three questions the UI asks: which
// binaries count as "installed", what one-click install command gets them,
// and which agent to recommend when nothing is installed yet.
// ---------------------------------------------------------------------------

/// The native CLI an ACP registry key stands for (`claude` for the Claude
/// Agent SDK adapter, `codex` for Codex ACP, …). Covers the built-in entries
/// and the official catalog's ids for the same agents, so `acp/claude-acp`
/// (enabled from the catalog) gets the same install/login guidance as
/// `acp/claude`. `None` for every other agent. The returned name keys the
/// install command, the login command and the binary names below.
pub fn native_cli_key(key: &str) -> Option<&'static str> {
    match key {
        "claude" | "claude-acp" => Some("claude"),
        "codex" | "codex-acp" => Some("codex"),
        "codebuddy" | "codebuddy-code" => Some("codebuddy"),
        "cursor" => Some("cursor"),
        "gemini" => Some("gemini"),
        _ => None,
    }
}

/// Binary names that resolve to a native agent CLI (see [`native_cli_key`]).
pub fn native_cli_binary_names(engine_id: &str) -> &'static [&'static str] {
    match engine_id {
        "claude" => &["claude"],
        "codex" => &["codex"],
        "codebuddy" => &["codebuddy", "cbc"],
        "cursor" => &["cursor-agent", "agent"],
        "gemini" => &["gemini"],
        _ => &[],
    }
}

/// The command a terminal runs to open the agent's own interactive CLI, as
/// `(program, args)`. This is the raw TUI — not the ACP adapter — so the
/// terminal gets every capability the CLI has (slash commands, its own
/// permission prompts, plan mode) that the ACP session cannot surface.
///
/// `None` for agents that have no interactive CLI of their own: an
/// `npx`-launched adapter is a protocol bridge, and running it in a terminal
/// would just start another ACP server that nothing is speaking to.
pub fn interactive_cli_command(key: &str) -> Option<(&'static str, Vec<&'static str>)> {
    match native_cli_key(key) {
        Some("claude") => Some(("claude", vec![])),
        Some("codex") => Some(("codex", vec![])),
        Some("codebuddy") => Some(("codebuddy", vec![])),
        Some("cursor") => Some(("cursor-agent", vec![])),
        _ => match key {
            "gemini" => Some(("gemini", vec![])),
            _ => None,
        },
    }
}

/// The title the CLI itself generated for its session, if any.
///
/// Claude Code writes an `ai-title` entry into the transcript JSONL a few
/// seconds after the first prompt ({"type":"ai-title","aiTitle":…}). The
/// native CLI terminal runs the CLI as a plain PTY with no ACP connection,
/// so reading the transcript afterwards is the only way to learn the title.
/// Over ACP the same title arrives live as a `session_info_update`; this
/// covers the terminal path. No transcript convention is known for the other
/// CLIs — they return `None` and the page keeps its own title.
pub fn cli_session_title(key: &str, session_id: &str) -> Option<String> {
    let Some("claude") = native_cli_key(key) else {
        return None;
    };
    let id = session_id.trim();
    if id.is_empty() {
        return None;
    }
    let home = shared::home_dir();
    let root = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".claude")))
        .map(|p| p.join("projects"))?;
    let transcript = format!("{id}.jsonl");
    let entries = std::fs::read_dir(&root).ok()?;
    // The entry is written once; the LAST one wins (the CLI does not rewrite
    // it, but scanning to the end costs nothing for the sizes involved).
    let mut title: Option<String> = None;
    for entry in entries.flatten() {
        let path = entry.path().join(&transcript);
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in content.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) == Some("ai-title") {
                if let Some(t) = v.get("aiTitle").and_then(Value::as_str) {
                    let t = t.trim();
                    if !t.is_empty() {
                        title = Some(t.to_string());
                    }
                }
            }
        }
    }
    title
}

/// Whether the CLI lets its caller name a brand-new session (`--session-id`).
/// The terminal mints the id up front so [`cli_session_title`] can find the
/// CLI's own generated title afterwards. Codex and Cursor only name ids they
/// minted themselves; for them the id is theirs and no title is fetched.
pub fn interactive_accepts_session_id(key: &str) -> bool {
    matches!(
        native_cli_key(key),
        Some("claude") | Some("codebuddy") | Some("gemini")
    )
}

/// Argv that starts a NEW session under a caller-chosen id. Empty when the CLI
/// cannot be told which id to use (see [`interactive_accepts_session_id`]).
pub fn interactive_new_session_args(key: &str, session_id: &str) -> Vec<String> {
    let id = session_id.trim();
    if id.is_empty() || !interactive_accepts_session_id(key) {
        return Vec::new();
    }
    vec!["--session-id".to_string(), id.to_string()]
}

/// One-click install command for an agent's CLI, or `None` when Pixie has no
/// convention for it (the agent's own docs then say how): npm global for the
/// npm-distributed CLIs, the vendor's installer script for Cursor. Gemini is
/// npm-distributed too, so it takes the npm global convention.
pub fn install_command_for(key: &str) -> Option<&'static str> {
    match native_cli_key(key) {
        Some("claude") => Some("npm install -g @anthropic-ai/claude-code"),
        Some("codex") => Some("npm install -g @openai/codex"),
        Some("codebuddy") => Some("npm install -g @tencent-ai/codebuddy-code"),
        Some("cursor") => Some("curl https://cursor.com/install -fsS | bash"),
        Some("gemini") => Some("npm install -g @google/gemini-cli"),
        _ => None,
    }
}

/// The command the user runs to authenticate the CLI after install. For the
/// agents with a native CLI ([`native_cli_key`]) [`spawn_login`] spawns it
/// detached (it opens a browser); every other agent gets it as a hint to run
/// in a terminal.
pub fn login_command_for(key: &str) -> Option<&'static str> {
    match native_cli_key(key) {
        Some("claude") => Some("claude auth login"),
        Some("codex") => Some("codex login"),
        Some("codebuddy") => Some("codebuddy login"),
        Some("cursor") => Some("cursor-agent login"),
        Some("gemini") => Some("gemini"),
        _ => None,
    }
}

/// Claude Code is the recommended agent: badged in Settings, and the one the
/// "nothing installed yet" reminder points to. It is not moved to the front
/// of the picker (see [`registry_agents`]); only the catalog listing, where
/// the owner is choosing what to install, puts it first.
pub fn is_recommended_key(key: &str) -> bool {
    native_cli_key(key) == Some("claude")
}

/// Recommended entries first; everything else keeps its relative order
/// (stable sort).
pub fn sort_recommended_first<T>(items: &mut [T], is_recommended: impl Fn(&T) -> bool) {
    items.sort_by_key(|item| !is_recommended(item));
}

/// Groups of binary names, every group of which must resolve before the agent
/// can run: its launch `command` first (that's the path a status reports),
/// plus — for adapter-launched agents — the native CLI the adapter drives and
/// the user logs in with (`claude` for the Claude Agent SDK adapter, `codex`
/// for Codex ACP, …). Without that CLI the agent may still
/// *launch* through `npx`, but it cannot be logged into from Pixie, so it is
/// reported as not installed rather than as "installed, not ready".
pub fn required_binary_groups(key: &str, command: &str) -> Vec<Vec<String>> {
    let mut groups = vec![vec![command.to_string()]];
    if let Some(cli) = native_cli_key(key) {
        let names: Vec<String> = native_cli_binary_names(cli)
            .iter()
            .map(|n| n.to_string())
            .collect();
        if !names.iter().any(|n| n == command) {
            groups.push(names);
        }
    }
    groups
}

/// Which agent the "nothing installed yet" reminder should point to, given
/// the full engine grid.
///
/// `Some(status)` only while **no** ACP agent is installed — once any CLI is there the reminder is noise.
/// Among the not-installed, installable agents the recommended one (Claude
/// Code) wins, then the first in list order. Disabled agents are never
/// picked: their owner opted out in Settings.
pub fn install_reminder_target(statuses: &[EngineStatus]) -> Option<&EngineStatus> {
    let acp_capable = |s: &EngineStatus| is_acp_engine_id(&s.id);
    if statuses.iter().any(|s| acp_capable(s) && s.available) {
        return None;
    }
    let mut candidates = statuses
        .iter()
        .filter(|s| acp_capable(s) && !s.available && !s.disabled && s.install_command.is_some());
    // `find` consumes up to and past a non-match, so scan a clone for the
    // recommended row and only then fall back to the first candidate.
    candidates
        .clone()
        .find(|s| s.recommended)
        .or_else(|| candidates.next())
}

/// Instruction shown when an agent's login cannot be driven from Pixie.
pub fn login_hint(key: &str, display_name: &str) -> String {
    let login = login_command_for(key).unwrap_or("its login command");
    let name = tidy_agent_name(display_name);
    format!("{name} signs in interactively — run `{login}` in a terminal, then re-detect.")
}

/// Spawn an ACP agent's login command detached so it can open the browser for
/// OAuth (`claude auth login`, `codex login`, …). Fire-and-forget: the
/// frontend re-probes once the user finishes in the browser.
///
/// Runs the native CLI the agent's adapter drives, found on the login-shell
/// PATH and given the same environment as an agent turn (login-shell vars +
/// the registry entry's env, where migrated API keys and base URLs live).
/// Agents whose login only works in an interactive TUI are a hard error
/// carrying the instruction the UI shows — nothing is spawned.
///
/// `gemini` signs in inside its own TUI, so it has no detached login: the
/// caller gets [`login_hint`] and the user runs it from a terminal instead.
pub async fn spawn_login(engine_id: &str) -> Result<()> {
    let key = acp_key_of(engine_id).context("not an ACP agent id")?;
    let config = agent_by_key(key);
    let display_name = config
        .as_ref()
        .map(|c| c.display_name().to_string())
        .unwrap_or_else(|| key.to_string());
    // Only CLIs whose login is a non-interactive browser flow can be spawned
    // detached. Gemini's login lives inside its TUI (`login_command_for`
    // returns the bare program), so it falls through to the hint.
    let Some(cli) = native_cli_key(key).filter(|cli| *cli != "gemini") else {
        anyhow::bail!("{}", login_hint(key, &display_name));
    };
    let names = native_cli_binary_names(cli);
    let binary = shared::find_binary_with_shell(names, cli).await?;
    let mut env = shared::collect_env(key, env_prefixes_for(key), shared::ENV_EXACT).await;
    if let Some(config) = &config {
        for (k, v) in &config.env {
            if !v.is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
    }
    // The command's own word is the program (resolved above); the rest are
    // its arguments — e.g. "claude auth login" → `claude` + ["auth", "login"].
    let args: Vec<String> = login_command_for(cli)
        .unwrap_or("login")
        .split_whitespace()
        .skip(1)
        .map(str::to_string)
        .collect();
    shared::spawn_detached(binary, &args, &env).await
}

// ---------------------------------------------------------------------------
// Availability check + probe
// ---------------------------------------------------------------------------

/// Cheap check: the agent's CLI is installed. Every binary group from
/// [`required_binary_groups`] must resolve through the login-shell-aware
/// discovery, so a CLI installed in the user's shell profile counts and a
/// freshly installed one (post-install cache invalidation) is seen at once.
/// Full readiness probing (a real ping turn) reuses the interactive path; so
/// availability is binary-level and `auth_state` flips to Ready after the
/// first successful session.
///
/// Never cached negatively: each call re-probes, and the status also carries
/// the install/login guidance the Settings and picker hints render.
pub async fn check_available(config: &AcpAgentConfig) -> EngineStatus {
    let id = acp_engine_id(&config.key);
    let name = config.display_name();
    let with_guidance = |mut status: EngineStatus| {
        status.install_command = install_command_for(&config.key).map(str::to_string);
        status.login_command = login_command_for(&config.key).map(str::to_string);
        status.recommended = is_recommended_key(&config.key);
        status.source = Some(agent_source(config).to_string());
        status
    };
    if !config.enabled {
        let mut status = EngineStatus::basic(
            &id,
            name,
            false,
            None,
            None,
            Some("disabled in Settings (enable it to make it selectable)".into()),
        );
        status.disabled = true;
        return with_guidance(status);
    }
    let mut launch_path = None;
    for (i, names) in required_binary_groups(&config.key, &config.command)
        .into_iter()
        .enumerate()
    {
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        match shared::find_binary_with_shell(&name_refs, &config.label).await {
            Ok(path) => {
                if i == 0 {
                    launch_path = Some(path.to_string_lossy().to_string());
                }
            }
            Err(e) => {
                return with_guidance(EngineStatus::basic(
                    &id,
                    name,
                    false,
                    None,
                    None,
                    Some(e.to_string()),
                ));
            }
        }
    }
    with_guidance(EngineStatus::basic(
        &id,
        name,
        true,
        None, // ACP has no --version convention; skip.
        launch_path,
        None,
    ))
}

/// Budget for `initialize` + `session/new`. A healthy agent finishes in
/// 1–3 s; an npx-distributed one can take ~10 s to start cold. Anything still
/// handshaking after this is treated as hung rather than kept waiting.
pub const PROBE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(25);

/// Budget for the ping turn itself, once a session is open. Logged-in agents
/// answer in 1–15 s; an agent that accepted the session but never completes
/// the turn (codex-acp, kiro-cli on this machine) is cut off here.
pub const PROBE_TURN_TIMEOUT: Duration = Duration::from_secs(20);

/// Whole-probe deadline: the two phase budgets plus slack for the spawn and
/// teardown. The hard stop — an agent that accepts `initialize` but never
/// answers `session/new` would otherwise hang the probe forever and leak the
/// child.
pub const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_secs(50);

/// Spawn the agent, run initialize + session/new + a tiny prompt, and classify
/// the outcome. Real readiness probe for the ACP path.
pub async fn probe_agent(config: AcpAgentConfig, cwd: Option<&str>) -> ProbeOutcome {
    let start = Instant::now();
    log::info!("[probe] acp/{}: starting", config.key);
    // The session lives inside the timed future so a timeout drops it (Drop
    // sends SIGTERM to the direct child). Wrappers like `npm exec` die with
    // that SIGTERM but orphan the real agent, so the timeout path also
    // SIGKILLs the probe's whole process group (every session spawns via
    // `setsid`, so pgid == child pid). Never match processes by command line
    // here: live chat sessions run the exact same command and would die too.
    let probe_pid: Arc<StdMutex<Option<u32>>> = Arc::new(StdMutex::new(None));
    let outcome = match tokio::time::timeout(
        PROBE_TOTAL_TIMEOUT,
        probe_agent_inner(config.clone(), cwd, Arc::clone(&probe_pid)),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => {
            kill_probe_process_group(&probe_pid);
            ProbeOutcome {
                state: AuthState::Error,
                error: Some(format!(
                    "probe timed out after {}s (agent never completed the ACP handshake)",
                    PROBE_TOTAL_TIMEOUT.as_secs()
                )),
                raw_output: None,
            }
        }
    };
    log::info!(
        "[probe] acp/{}: {:?} after {}ms",
        config.key,
        outcome.state,
        start.elapsed().as_millis()
    );
    outcome
}

/// SIGKILL the probe's process group on timeout. The probe child called
/// `setsid()` before exec (see `detach_from_controlling_terminal`), so it is
/// its own group leader and pgid == its pid; every descendant it spawned
/// (npm wrappers, the real agent) inherited that group. Killing the group
/// therefore reaps orphaned grandchildren without touching other sessions —
/// they run in their own groups. Best-effort: a recycled/absent pgid just
/// errors on `kill` and is ignored.
#[cfg(unix)]
fn kill_probe_process_group(probe_pid: &StdMutex<Option<u32>>) {
    let pid = *probe_pid.lock().expect("probe pid poisoned");
    if let Some(pid) = pid {
        log::warn!("[probe] timeout: killing probe process group {pid}");
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_probe_process_group(_probe_pid: &StdMutex<Option<u32>>) {}

/// A phase budget ran out: SIGKILL the probe's process group (npx/npm
/// wrappers orphan the real agent on a plain SIGTERM) and reap the child.
async fn abort_hung_probe(session: &mut AcpSession, probe_pid: &StdMutex<Option<u32>>, key: &str) {
    log::warn!("[probe] acp/{key}: phase timed out, killing its process group");
    kill_probe_process_group(probe_pid);
    session.kill().await;
}

/// A timed-out probe always settles as `Error` — never `Unknown` — so a row
/// cannot stay on "checking" once the budget is spent. Shared by the two
/// phase timeouts; `phase` names where the time went.
fn probe_timeout(phase: &str, budget: Duration) -> ProbeOutcome {
    ProbeOutcome {
        state: AuthState::Error,
        error: Some(format!(
            "probe timed out after {}s in the {} (agent did not answer)",
            budget.as_secs(),
            phase
        )),
        raw_output: None,
    }
}

async fn probe_agent_inner(
    config: AcpAgentConfig,
    cwd: Option<&str>,
    probe_pid: Arc<StdMutex<Option<u32>>>,
) -> ProbeOutcome {
    // Record the child pid as soon as it exists so the timeout path can kill
    // the group even while the handshake is still in flight.
    *probe_pid.lock().expect("probe pid poisoned") = None;
    let mut session = match AcpSession::spawn(config.clone(), cwd).await {
        Ok(s) => {
            *probe_pid.lock().expect("probe pid poisoned") = s.pid();
            s
        }
        Err(e) => {
            return ProbeOutcome {
                state: AuthState::Error,
                error: Some(format!("failed to start: {e}")),
                raw_output: None,
            };
        }
    };
    // Phase 1 — the handshake (initialize + session/new) under its own, short
    // budget, so a hung handshake costs seconds, not the whole probe window.
    let setup = match tokio::time::timeout(
        PROBE_HANDSHAKE_TIMEOUT,
        session.ensure_session(cwd, None, &[]),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            abort_hung_probe(&mut session, &probe_pid, &config.key).await;
            return probe_timeout("ACP handshake", PROBE_HANDSHAKE_TIMEOUT);
        }
    };
    if let Err(e) = setup {
        let diagnosis = session.stderr_tail();
        session.kill().await;
        // Most CLIs refuse session/new when signed out ("please run `login`"),
        // which classifies as NotAuthenticated; a setup failure for any other
        // reason is an Error, not a request to log in again.
        return ProbeOutcome::from_message(&format!("session setup failed: {e}. {diagnosis}"));
    }
    let prompt_id = match session.send_message(&config.probe_message, &[]).await {
        Ok(id) => id,
        Err(e) => {
            session.kill().await;
            return ProbeOutcome {
                state: AuthState::Error,
                error: Some(format!("probe send failed: {e}")),
                raw_output: None,
            };
        }
    };
    // Phase 2 — the ping turn, under its own budget.
    let ctx = session.turn_ctx();
    let outcome = match tokio::time::timeout(
        PROBE_TURN_TIMEOUT,
        read_acp_turn(&ctx, prompt_id, |_| {}, || false, || {}),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => {
            ctx.cancel_pending_permissions().await;
            abort_hung_probe(&mut session, &probe_pid, &config.key).await;
            return probe_timeout("ping turn", PROBE_TURN_TIMEOUT);
        }
    };
    ctx.cancel_pending_permissions().await;
    session.kill().await;

    match outcome {
        TurnOutcome::Done(_) => ProbeOutcome::ready(),
        // A session that opened but whose turn failed with an auth-shaped
        // message is "installed, not logged in" — the same reading the
        // frontend gives this state.
        TurnOutcome::Errored(msg) => ProbeOutcome::from_message(&msg),
        TurnOutcome::Stopped { .. } => ProbeOutcome::ready(),
        TurnOutcome::Crashed { reason, .. } => ProbeOutcome {
            state: AuthState::Error,
            error: Some(reason),
            raw_output: None,
        },
    }
}

/// Fetch the model list for an ACP agent — the real model picker data, exactly
/// what the CLI itself would offer. Spawns a throwaway session and reads the
/// `configOptions` entry with `category: "model"` (id "model"); falls back to
/// the UNSTABLE `session/options` request when the agent supports it without
/// a session (still one spawn, but no prompt round-trip).
///
/// Returns (value, label) pairs; empty when the agent exposes no model option
/// (callers then show just "Auto").
pub async fn list_models_for_agent(
    config: AcpAgentConfig,
    cwd: Option<&str>,
) -> Vec<(String, String)> {
    let start = Instant::now();
    log::info!("[list_models] acp/{}: probing model options", config.key);
    let mut session = match AcpSession::spawn(config.clone(), cwd).await {
        Ok(s) => s,
        Err(e) => {
            log::warn!("[list_models] acp/{}: spawn failed: {e}", config.key);
            return vec![];
        }
    };

    // Prefer the capability-gated no-session options listing: cheaper (no
    // session/new round-trip) and it works even when sessions are unavailable.
    let model = if session.capabilities.session_options {
        match session.list_session_options(cwd).await {
            Ok(Some(options)) => options
                .into_iter()
                .find(|o| o.category.as_deref() == Some("model") || o.id == "model"),
            Ok(None) => None,
            Err(e) => {
                log::warn!(
                    "[list_models] acp/{}: session/options failed: {e}",
                    config.key
                );
                None
            }
        }
    } else {
        None
    };

    // Fall back to (or first-time) session setup: session/new returns the
    // full configOptions set.
    let model = match model {
        Some(m) => Some(m),
        None => match session.ensure_session(cwd, None, &[]).await {
            // A fresh session/new replays nothing.
            Ok(_) => session.model_option(),
            Err(e) => {
                let diagnosis = session.stderr_tail();
                log::warn!(
                    "[list_models] acp/{}: session setup failed: {e}. {diagnosis}",
                    config.key
                );
                session.kill().await;
                return vec![];
            }
        },
    };

    session.kill().await;
    let models: Vec<(String, String)> = model
        .map(|m| {
            m.options
                .iter()
                .map(|c| (value_to_config_string(&c.value), c.name.clone()))
                .collect()
        })
        .unwrap_or_default();
    log::info!(
        "[list_models] acp/{}: {} models after {}ms",
        config.key,
        models.len(),
        start.elapsed().as_millis()
    );
    models
}

/// Canonical string form of a config-option value (the model picker and
/// `set_config_option` both speak plain strings; booleans serialize as
/// "true"/"false").
pub fn value_to_config_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Tests — wire mapping (no subprocess; pure serde/mapping logic)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::normalize_engine_id;

    fn envelope(params: Value) -> IncomingEnvelope {
        serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": params,
        }))
        .expect("envelope")
    }

    #[test]
    fn maps_agent_message_chunk_to_text_delta() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "hello world"},
        }}));
        let events = map_session_update(&env).expect("events");
        assert_eq!(events.len(), 1);
        match &events[0] {
            NormalizedEvent::TextDelta { text, .. } => assert_eq!(text, "hello world"),
            other => panic!("expected TextDelta, got {other:?}"),
        }
    }

    /// One `session/update` notification as the adapter replays it.
    fn replay(kind: &str, update: Value) -> IncomingEnvelope {
        let mut inner = update;
        inner
            .as_object_mut()
            .expect("object")
            .insert("sessionUpdate".into(), Value::String(kind.to_string()));
        envelope(json!({ "update": inner }))
    }

    fn fold(history: &mut Vec<ReplayedTurn>, envelopes: &[IncomingEnvelope]) {
        for env in envelopes {
            assert!(
                collect_replayed_update(env, history),
                "not a session/update"
            );
        }
    }

    /// The raw `session/update` notifications the Claude adapter
    /// (@agentclientprotocol/claude-agent-acp) sent for `session/load` of a
    /// real two-turn session, verbatim off the wire, response omitted. The
    /// first turn was sent from the page, the second from the native CLI
    /// terminal — the case the replay exists for.
    const CLAUDE_REPLAY_RAW: &str = r#"{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "7403c100-9271-4480-b7d3-efb1c796d421", "update": {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "今天星期几"}, "messageId": "b924e664-6cbc-441d-ad88-96320a45b828"}}}
{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "7403c100-9271-4480-b7d3-efb1c796d421", "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "The user asks \"今天星期几\" (What day of the week is it today?). I know today's date is 2026-12-03 from the environment. Let me compute the day of the week.\n\n2026-12-03. Let me compute. January 1, 2026 is a Thursday. (2025-01-01 was Wednesday; 2025 is not a leap year, so 2026-01-01 is Thursday.)\n\nNow day of year for Dec 3, 2026: Jan 31, Feb 28, Mar 31, Apr 30, May 31, Jun 30, Jul 31, Aug 31, Sep 30, Oct 31, Nov 30 = 31+28=59, +31=90, +30=120, +31=151, +30=181, +31=212, +31=243, +30=273, +31=304, +30=334. So Dec 1 is day 335, Dec 3 is day 337.\n\nOffset from Jan 1: 337 - 1 = 336 days. 336 mod 7 = 0. So Dec 3, 2026 is the same weekday as Jan 1, 2026: Thursday.\n\nVerify Jan 1, 2026 is Thursday: Jan 1, 2025 was Wednesday (I recall 2025-01-01 was Wednesday). 2024-01-01 was Monday; 2024 is leap year (366 days), 366 mod 7 = 2, so 2025-01-01 = Wednesday. 2025 has 365 days, mod 7 = 1, so 2026-01-01 = Thursday. Good.\n\nAlso cross-check: 2026-12-03 Thursday. Known: 2026-12-25 is a Friday (Christmas 2026 is on Friday). Dec 25 - Dec 3 = 22 days, 22 mod 7 = 1, so Dec 3 is Thursday. Consistent.\n\nI could verify with a shell command, but it's a simple calculation. I'm confident. But the user's memory says they prefer a friendly tone with humor, like friends, not cheesy; and be crisp with work. The language is Chinese, so respond in Chinese.\n\nShould I verify with Bash? It's cheap — `date +%A` would give the system's local date. But the system date could differ from \"today's date\" given... Actually the environment says today's date is 2026-12-03. The machine's date might be the same. A quick check is cheap, but unnecessary — I've double-computed it. I'll just answer.\n\nAnswer: 星期四, 2026年12月3日."}, "messageId": "msg_64d4a608e3ae11e89e9a963e"}}}
{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "7403c100-9271-4480-b7d3-efb1c796d421", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "今天星期四（2026 年 12 月 3 日），这周已经过半了。"}, "messageId": "msg_64d4a608e3ae11e89e9a963e"}}}
{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "7403c100-9271-4480-b7d3-efb1c796d421", "update": {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "这么快"}, "messageId": "d54cc50e-6a3f-4e0e-b244-c58a6496b8ec"}}}
{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "7403c100-9271-4480-b7d3-efb1c796d421", "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "The user says \"这么快\" — \"so fast\" — reacting to the week being half over already. Casual chat. Memory says: friend-like tone, light humor, not clingy; work crisply.\n\nJust respond casually in Chinese. No tools needed."}, "messageId": "msg_7a8f3e6a09dfb1dbdc7adc3a"}}}
{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "7403c100-9271-4480-b7d3-efb1c796d421", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "是啊，周一还没缓过神，一晃就周四了。再撑一天就周末，胜利在望 🎉"}, "messageId": "msg_7a8f3e6a09dfb1dbdc7adc3a"}}}"#;

    #[test]
    fn replay_folds_the_claude_adapters_real_wire_output() {
        let mut history = Vec::new();
        for line in CLAUDE_REPLAY_RAW.lines() {
            let env: IncomingEnvelope = serde_json::from_str(line).expect("envelope");
            assert!(collect_replayed_update(&env, &mut history));
        }
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].user, "今天星期几");
        assert_eq!(
            history[0].assistant,
            "今天星期四（2026 年 12 月 3 日），这周已经过半了。"
        );
        // The terminal's turn — the one the page did not have.
        assert_eq!(history[1].user, "这么快");
        assert_eq!(
            history[1].assistant,
            "是啊，周一还没缓过神，一晃就周四了。再撑一天就周末，胜利在望 🎉"
        );
        assert!(history[0]
            .thinking
            .as_deref()
            .unwrap_or("")
            .starts_with("The user asks"));
        assert!(history.iter().all(|t| t.tools.is_empty()));
    }

    #[test]
    fn maps_session_info_title_to_session_title() {
        // The adapter pushes the AI-written title as
        // { sessionUpdate: "session_info_update", title } (session-titles.js).
        let env = envelope(json!({"update": {
            "sessionUpdate": "session_info_update",
            "title": "军师版每日新闻",
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::SessionTitle { title } => assert_eq!(title, "军师版每日新闻"),
            other => panic!("expected SessionTitle, got {other:?}"),
        }
        // Title-less info pushes (mode/state, replay-end markers) map to nothing.
        let bare = envelope(json!({"update": {"sessionUpdate": "session_info_update"}}));
        assert!(map_session_update(&bare).is_none());
        let blank = envelope(json!({"update": {
            "sessionUpdate": "session_info_update",
            "title": "   ",
        }}));
        assert!(map_session_update(&blank).is_none());
    }

    #[test]
    fn replay_folds_turns_the_way_the_claude_adapter_sends_them() {
        // The exact shape observed from the Claude adapter on session/load:
        // per turn one user chunk, then thought chunks, then text chunks.
        let mut history = Vec::new();
        fold(
            &mut history,
            &[
                replay(
                    "user_message_chunk",
                    json!({"content": {"type": "text", "text": "今天星期几"}}),
                ),
                replay(
                    "agent_thought_chunk",
                    json!({"content": {"type": "text", "text": "The user asks "}}),
                ),
                replay(
                    "agent_thought_chunk",
                    json!({"content": {"type": "text", "text": "the date."}}),
                ),
                replay(
                    "agent_message_chunk",
                    json!({"content": {"type": "text", "text": "今天星期四，"}}),
                ),
                replay(
                    "agent_message_chunk",
                    json!({"content": {"type": "text", "text": "这周已经过半了。"}}),
                ),
                replay(
                    "user_message_chunk",
                    json!({"content": {"type": "text", "text": "这么快"}}),
                ),
                replay(
                    "agent_message_chunk",
                    json!({"content": {"type": "text", "text": "是啊。"}}),
                ),
            ],
        );
        assert_eq!(
            history,
            vec![
                ReplayedTurn {
                    user: "今天星期几".into(),
                    assistant: "今天星期四，这周已经过半了。".into(),
                    thinking: Some("The user asks the date.".into()),
                    tools: vec![],
                },
                ReplayedTurn {
                    user: "这么快".into(),
                    assistant: "是啊。".into(),
                    thinking: None,
                    tools: vec![],
                },
            ]
        );
    }

    #[test]
    fn replay_joins_a_user_message_split_across_chunks() {
        // Consecutive user chunks with no agent activity between them are
        // one message, not two turns with an unanswered first one.
        let mut history = Vec::new();
        fold(
            &mut history,
            &[
                replay(
                    "user_message_chunk",
                    json!({"content": {"type": "text", "text": "fix "}}),
                ),
                replay(
                    "user_message_chunk",
                    json!({"content": {"type": "text", "text": "the bug"}}),
                ),
                replay(
                    "agent_message_chunk",
                    json!({"content": {"type": "text", "text": "done"}}),
                ),
            ],
        );
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].user, "fix the bug");
        assert_eq!(history[0].assistant, "done");
    }

    #[test]
    fn replay_keeps_a_turn_that_only_ran_tools() {
        let mut history = Vec::new();
        fold(
            &mut history,
            &[
                replay(
                    "user_message_chunk",
                    json!({"content": {"type": "text", "text": "list files"}}),
                ),
                replay(
                    "tool_call",
                    json!({"toolCallId": "t1", "name": "Bash", "rawInput": {"command": "ls"}}),
                ),
                replay(
                    "tool_call_update",
                    json!({"toolCallId": "t1", "status": "completed", "content": {"type": "content", "content": {"type": "text", "text": "a.txt"}}}),
                ),
                replay(
                    "agent_message_chunk",
                    json!({"content": {"type": "text", "text": "one file"}}),
                ),
                // A second turn: the tool activity above ended the first.
                replay(
                    "user_message_chunk",
                    json!({"content": {"type": "text", "text": "again"}}),
                ),
                replay(
                    "tool_call",
                    json!({"toolCallId": "t2", "title": "Read", "status": "pending"}),
                ),
                replay(
                    "tool_call_update",
                    json!({"toolCallId": "t2", "status": "failed"}),
                ),
            ],
        );
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].tools.len(), 1);
        assert_eq!(
            history[0].tools[0],
            ReplayedTool {
                id: "t1".into(),
                name: Some("Bash".into()),
                input: Some("{\"command\":\"ls\"}".into()),
                result: Some("a.txt".into()),
                is_error: false,
            }
        );
        // `title` stands in when the agent sends no `name`.
        assert_eq!(history[1].tools[0].name.as_deref(), Some("Read"));
        assert!(history[1].tools[0].is_error);
    }

    #[test]
    fn replay_ignores_updates_that_carry_no_history() {
        let mut history = Vec::new();
        fold(
            &mut history,
            &[
                replay(
                    "user_message_chunk",
                    json!({"content": {"type": "text", "text": "hi"}}),
                ),
                replay(
                    "agent_message_chunk",
                    json!({"content": {"type": "text", "text": "hello"}}),
                ),
                // Observed right after the load response; a response is not an update.
                envelope(
                    json!({"update": {"sessionUpdate": "available_commands_update", "commands": []}}),
                ),
            ],
        );
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].assistant, "hello");
        // A response envelope is left for the caller to handle.
        let response = serde_json::from_value::<IncomingEnvelope>(
            json!({"jsonrpc": "2.0", "id": 1, "result": {"sessionId": "s"}}),
        )
        .expect("envelope");
        assert!(!collect_replayed_update(&response, &mut history));
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn maps_thought_chunk_to_thinking_text() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "thinking..."},
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::ThinkingText { content } => assert_eq!(content, "thinking..."),
            other => panic!("expected ThinkingText, got {other:?}"),
        }
    }

    #[test]
    fn maps_tool_call_to_tool_start() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "call_1",
            "name": "Bash",
            "rawInput": {"command": "ls"},
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::Tool(ToolEvent {
                id,
                kind: ToolEventKind::Start { name, input },
            }) => {
                assert_eq!(id, "call_1");
                assert_eq!(name.as_deref(), Some("Bash"));
                let input = input.as_deref().expect("input");
                assert!(input.contains("\"command\""));
            }
            other => panic!("expected Tool Start, got {other:?}"),
        }
    }

    #[test]
    fn maps_tool_call_update_completed_to_result() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_1",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "file list"}}],
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::Tool(ToolEvent {
                kind: ToolEventKind::Result { content, is_error },
                ..
            }) => {
                assert!(!*is_error);
                assert_eq!(content.as_deref(), Some("file list"));
            }
            other => panic!("expected Tool Result, got {other:?}"),
        }
    }

    #[test]
    fn drops_in_progress_tool_updates() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_1",
            "status": "in_progress",
        }}));
        assert!(map_session_update(&env).is_none());
    }

    #[test]
    fn maps_failed_tool_update_with_error_flag() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_2",
            "status": "failed",
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::Tool(ToolEvent {
                kind: ToolEventKind::Result { is_error, .. },
                ..
            }) => assert!(*is_error),
            other => panic!("expected Tool Result, got {other:?}"),
        }
    }

    #[test]
    fn maps_usage_update_with_context_occupancy() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "usage_update",
            "used": 45_000,
            "size": 200_000,
            "cost": {"amount": 0.42, "currency": "USD"},
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::Usage(u) => {
                assert_eq!(u.kind, "turn");
                assert_eq!(u.context_tokens, Some(45_000));
                assert_eq!(u.cost_usd, Some(0.42));
                // Window size rides in the model slot as "__ctx__used/size".
                assert_eq!(u.model.as_deref(), Some("__ctx__45000/200000"));
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn maps_compaction_completed_to_status_with_summary() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "compaction_update",
            "compactionId": "c1",
            "status": "completed",
            "summary": [{"type": "text", "text": "kept the plan"}],
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::CompactionStatus {
                status,
                summary,
                error,
            } => {
                assert_eq!(status, "completed");
                assert_eq!(summary.as_deref(), Some("kept the plan"));
                assert!(error.is_none());
            }
            other => panic!("expected CompactionStatus, got {other:?}"),
        }
    }

    #[test]
    fn maps_compaction_in_progress() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "compaction_update",
            "compactionId": "c1",
            "status": "in_progress",
        }}));
        let events = map_session_update(&env).expect("events");
        assert_eq!(
            events.len(),
            1,
            "in_progress carries no boundary: {events:?}"
        );
        match &events[0] {
            NormalizedEvent::CompactionStatus { status, .. } => {
                assert_eq!(status, "in_progress");
            }
            other => panic!("expected CompactionStatus, got {other:?}"),
        }
    }

    #[test]
    fn maps_plan_update_with_entries() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "plan",
            "entries": [
                {"content": "Read the schema", "priority": "high", "status": "completed"},
                {"content": "Write the mapper", "priority": "medium", "status": "in_progress"},
            ],
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::PlanUpdate { entries } => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].content, "Read the schema");
                assert_eq!(entries[0].status, "completed");
                assert_eq!(entries[1].status, "in_progress");
            }
            other => panic!("expected PlanUpdate, got {other:?}"),
        }
    }

    #[test]
    fn maps_notice_with_severity() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "notice",
            "severity": "warning",
            "title": "Context nearly full",
            "description": "Consider /compact",
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::Notice {
                severity,
                title,
                description,
            } => {
                assert_eq!(severity, "warning");
                assert_eq!(title, "Context nearly full");
                assert_eq!(description.as_deref(), Some("Consider /compact"));
            }
            other => panic!("expected Notice, got {other:?}"),
        }
    }

    #[test]
    fn maps_subagent_update_patch() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "subagent_update",
            "sessionId": "child-1",
            "title": "Explore agent",
            "state": {"state": "running"},
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::SubagentUpdate {
                session_id,
                title,
                state,
                ..
            } => {
                assert_eq!(session_id, "child-1");
                assert_eq!(title.as_deref(), Some("Explore agent"));
                assert_eq!(state.as_deref(), Some("running"));
            }
            other => panic!("expected SubagentUpdate, got {other:?}"),
        }
    }

    #[test]
    fn maps_tool_call_in_progress_content_as_update() {
        let env = envelope(json!({"update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-1",
            "status": "in_progress",
            "content": [{"type": "content", "content": {"type": "text", "text": "partial out"}}],
        }}));
        let events = map_session_update(&env).expect("events");
        match &events[0] {
            NormalizedEvent::Tool(ToolEvent {
                kind: ToolEventKind::Update { content },
                ..
            }) => assert_eq!(content, "partial out"),
            other => panic!("expected Tool Update, got {other:?}"),
        }
    }

    #[test]
    fn ignores_unmodeled_updates() {
        for kind in [
            "user_message_chunk",
            "available_commands_update",
            "session_message",
            "session_message_chunk",
        ] {
            let env = envelope(json!({"update": {"sessionUpdate": kind}}));
            assert!(map_session_update(&env).is_none(), "{kind} must be ignored");
        }
    }

    /// The registry is process-global: the tests that replace it with
    /// `load_registry` take turns, or one test's entries vanish mid-assert.
    static REGISTRY_TEST_LOCK: StdMutex<()> = StdMutex::new(());

    #[test]
    fn registry_merges_user_over_builtin_and_rejects_invalid() {
        let _guard = REGISTRY_TEST_LOCK.lock().expect("registry test lock");
        load_registry(vec![
            AcpAgentConfig {
                key: "  ".into(),
                label: "".into(),
                command: "noop".into(),
                args: vec![],
                env: HashMap::new(),
                probe_message: "ping".into(),
                enabled: true,
                source: None,
            },
            // An edited copy of a bundled entry, stored ahead of its siblings.
            AcpAgentConfig {
                key: "gemini".into(),
                label: "Gemini CLI".into(),
                command: "gemini".into(),
                args: vec!["--experimental-acp".into()],
                env: HashMap::new(),
                probe_message: "ping".into(),
                enabled: true,
                source: Some(SOURCE_BUILTIN.into()),
            },
            AcpAgentConfig {
                key: "myagent".into(),
                label: "".into(), // falls back to key
                command: "my-agent-bin".into(),
                args: vec!["--acp".into()],
                env: HashMap::new(),
                probe_message: "ping".into(),
                enabled: true,
                source: None,
            },
        ]);
        let agents = registry_agents();
        assert!(agents
            .iter()
            .any(|a| a.key == "myagent" && a.label == "myagent"));
        // builtin gemini is always re-added
        assert!(agents.iter().any(|a| a.key == "gemini"));
        // The owner's agent is listed first; the bundled entries — including
        // the recommended Claude Code — follow in their shipped order.
        let keys: Vec<&str> = agents.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(keys[0], "myagent");
        assert_eq!(
            keys[1..],
            ["claude", "codex", "codebuddy", "cursor", "gemini"]
        );
        // normalize resolves registry ids
        assert!(normalize_engine_id("acp/myagent").is_ok());
        assert!(normalize_engine_id("acp/nonexistent").is_err());
    }

    fn stored(key: &str, label: &str, command: &str) -> AcpAgentConfig {
        AcpAgentConfig {
            key: key.into(),
            label: label.into(),
            command: command.into(),
            args: vec![],
            env: HashMap::new(),
            probe_message: "ping".into(),
            enabled: true,
            source: Some(SOURCE_BUILTIN.into()),
        }
    }

    #[test]
    fn tidy_name_strips_transport_suffixes() {
        assert_eq!(tidy_agent_name("pi ACP"), "pi");
        assert_eq!(tidy_agent_name("Kiro CLI"), "Kiro");
        assert_eq!(tidy_agent_name("Gemini CLI"), "Gemini");
        assert_eq!(tidy_agent_name("crow-cli"), "crow");
        assert_eq!(tidy_agent_name("Crow (CLI)"), "Crow");
        assert_eq!(tidy_agent_name("Foo (ACP)"), "Foo");
        assert_eq!(tidy_agent_name("Foo CLI ACP"), "Foo");
        assert_eq!(tidy_agent_name("  Kiro CLI  "), "Kiro");
        // Plain product names are left alone — including the ones that
        // merely contain a transport word in the middle.
        assert_eq!(tidy_agent_name("Claude Code"), "Claude Code");
        assert_eq!(tidy_agent_name("OpenAI Codex"), "OpenAI Codex");
        assert_eq!(tidy_agent_name("Codex CLI Extra"), "Codex CLI Extra");
        // A name that is nothing but a suffix is kept whole, never emptied.
        assert_eq!(tidy_agent_name("CLI"), "CLI");
        assert_eq!(tidy_agent_name(" ACP "), "ACP");
    }

    #[test]
    fn bundled_labels_are_code_owned_custom_labels_are_not() {
        let _guard = REGISTRY_TEST_LOCK.lock().expect("registry test lock");
        load_registry(vec![
            // Stored copies of bundled entries, written by an older build
            // under their older shipped names.
            stored("gemini", "Gemini CLI", "gemini"),
            stored("cursor", "Cursor Agent", "cursor-agent"),
            // The owner's own agents keep the label they were given.
            stored("kiro", "Kiro CLI", "kiro-cli"),
            stored("pi-acp", "pi ACP", "npx"),
        ]);
        let by_key = |k: &str| agent_by_key(k).expect("in registry");
        assert_eq!(by_key("gemini").label, "Gemini");
        assert_eq!(by_key("cursor").label, "Cursor");
        assert_eq!(by_key("codex").label, "Codex");
        assert_eq!(by_key("claude").label, "Claude Code");
        // Stored as written; shown tidy.
        assert_eq!(by_key("kiro").label, "Kiro CLI");
        assert_eq!(by_key("kiro").display_name(), "Kiro");
        assert_eq!(by_key("pi-acp").label, "pi ACP");
        assert_eq!(by_key("pi-acp").display_name(), "pi");
        // Every name the status grid carries is tidy.
        assert_eq!(display_name_for("acp/kiro"), "Kiro");
        assert_eq!(display_name_for("acp/gemini"), "Gemini");
    }

    #[test]
    fn bundled_agents_are_enabled_from_an_empty_config() {
        let _guard = REGISTRY_TEST_LOCK.lock().expect("registry test lock");
        // Cold start with no network and no catalog: the bundled agents are
        // in the registry, enabled, under their tidy names — so every one
        // whose CLI is found is selectable without any auto-enable step.
        load_registry(Vec::new());
        for a in builtin_acp_agents() {
            let loaded = agent_by_key(&a.key).expect("bundled agent is always in the registry");
            assert!(loaded.enabled, "{} must start enabled", a.key);
            assert_eq!(loaded.label, a.label);
            assert_eq!(loaded.display_name(), a.label, "{} is shipped tidy", a.key);
        }
        // The decision function adds nothing when the catalog is empty, and
        // leaves every existing `enabled` flag exactly as it is.
        let existing = registry_agents();
        assert!(catalog_auto_enable_entries(&[], &existing, &HashSet::new()).is_empty());
        assert!(registry_agents().iter().all(|a| a.enabled));
        // An explicit owner disable survives the auto-enable pass.
        let mut disabled = agent("kiro", "kiro-cli", false);
        disabled.source = Some(SOURCE_CATALOG.into());
        let catalog = vec![catalog_entry("kiro", "kiro-cli", true)];
        let additions =
            catalog_auto_enable_entries(&catalog, &[disabled], &["kiro-cli".into()].into());
        assert!(additions.is_empty());
    }

    #[test]
    fn permission_option_selection_prefers_allow_and_reject_kinds() {
        // Simulate handle_permission_request's option-picking logic directly.
        let options = vec![
            json!({"optionId": "opt_yes", "name": "Allow", "kind": "allow_once"}),
            json!({"optionId": "opt_no", "name": "Reject", "kind": "reject_once"}),
        ];
        let mut allow_id: Option<String> = None;
        let mut reject_id: Option<String> = None;
        for opt in &options {
            let kind = opt.get("kind").and_then(Value::as_str).unwrap_or("");
            let id = opt.get("optionId").and_then(Value::as_str).unwrap_or("");
            if kind == "allow_once" || kind == "allow_always" {
                allow_id.get_or_insert(id.to_string());
            } else if kind == "reject_once" || kind == "reject_always" {
                reject_id.get_or_insert(id.to_string());
            }
        }
        assert_eq!(allow_id.as_deref(), Some("opt_yes"));
        assert_eq!(reject_id.as_deref(), Some("opt_no"));
    }

    #[test]
    fn engine_id_roundtrip() {
        assert!(is_acp_engine_id("acp/gemini"));
        assert!(!is_acp_engine_id("claude"));
        assert_eq!(acp_key_of("acp/gemini"), Some("gemini"));
        assert_eq!(acp_engine_id("gemini"), "acp/gemini");
    }

    fn agent(key: &str, command: &str, enabled: bool) -> AcpAgentConfig {
        AcpAgentConfig {
            key: key.into(),
            label: key.into(),
            command: command.into(),
            args: vec![],
            env: HashMap::new(),
            probe_message: "ping".into(),
            enabled,
            source: None,
        }
    }

    fn catalog_entry(id: &str, command: &str, launchable: bool) -> AcpCatalogEntry {
        AcpCatalogEntry {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            version: String::new(),
            icon: String::new(),
            command: command.into(),
            args: vec![],
            launchable,
            recommended: is_recommended_key(id),
        }
    }

    /// A grid row with the cheap-check fields the reminder decision reads.
    fn row(id: &str, available: bool, install: bool) -> super::EngineStatus {
        let mut s = super::EngineStatus::basic(id, id, available, None, None, None);
        s.install_command = install.then(|| format!("install {id}"));
        s.recommended = acp_key_of(id).is_some_and(is_recommended_key);
        s
    }

    #[test]
    fn auto_enable_adds_installed_catalog_agent() {
        let catalog = vec![catalog_entry("opencode", "opencode", true)];
        let existing: Vec<AcpAgentConfig> = vec![];
        let installed: HashSet<String> = ["opencode".to_string()].into();
        let additions = catalog_auto_enable_entries(&catalog, &existing, &installed);
        assert_eq!(additions.len(), 1);
        assert_eq!(additions[0].key, "opencode");
        assert!(additions[0].enabled);
    }

    #[test]
    fn auto_enable_skips_not_installed_and_not_launchable() {
        let catalog = vec![
            catalog_entry("opencode", "opencode", true),
            catalog_entry("devin", "devin", false),
            catalog_entry("goose", "goose", true),
        ];
        let existing: Vec<AcpAgentConfig> = vec![];
        let installed: HashSet<String> = ["opencode".to_string()].into();
        let additions = catalog_auto_enable_entries(&catalog, &existing, &installed);
        let keys: Vec<&str> = additions.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(keys, vec!["opencode"]);
    }

    #[test]
    fn auto_enable_skips_package_runners() {
        // npx/uvx agents are launchable on demand; auto-enabling all of them
        // would flood the picker. They must never be auto-enabled.
        let catalog = vec![
            catalog_entry("bob", "npx", true),
            catalog_entry("dirac", "uvx", true),
            catalog_entry("opencode", "opencode", true),
        ];
        let existing: Vec<AcpAgentConfig> = vec![];
        let installed: HashSet<String> =
            ["npx".to_string(), "uvx".to_string(), "opencode".to_string()].into();
        let additions = catalog_auto_enable_entries(&catalog, &existing, &installed);
        let keys: Vec<&str> = additions.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(keys, vec!["opencode"]);
    }

    #[test]
    fn auto_enable_respects_explicit_disable() {
        // The owner previously disabled `opencode`; it must NOT be re-enabled at
        // startup even though the binary is on PATH.
        let catalog = vec![catalog_entry("opencode", "opencode", true)];
        let existing = vec![agent("opencode", "opencode", false)];
        let installed: HashSet<String> = ["opencode".to_string()].into();
        let additions = catalog_auto_enable_entries(&catalog, &existing, &installed);
        assert!(
            additions.is_empty(),
            "disabled agent must not be resurrected"
        );
    }

    #[test]
    fn auto_enable_respects_enabled_existing_entry() {
        // Already-configured (enabled) entries are never duplicated.
        let catalog = vec![catalog_entry("opencode", "opencode", true)];
        let existing = vec![agent("opencode", "opencode", true)];
        let installed: HashSet<String> = ["opencode".to_string()].into();
        assert!(catalog_auto_enable_entries(&catalog, &existing, &installed).is_empty());
    }

    // -----------------------------------------------------------------
    // Install / login guidance
    // -----------------------------------------------------------------

    #[test]
    fn required_binaries_include_the_native_cli_for_adapter_launches() {
        // The Claude alias launches through `npx`, but the adapter drives the
        // Claude Code CLI the user logs in with — both must be present.
        assert_eq!(
            required_binary_groups("claude", "npx"),
            vec![vec!["npx".to_string()], vec!["claude".to_string()]]
        );
        assert_eq!(
            required_binary_groups("claude-acp", "npx"),
            vec![vec!["npx".to_string()], vec!["claude".to_string()]],
            "the catalog id of the same agent gets the same requirement"
        );
        assert_eq!(
            required_binary_groups("codebuddy", "npx"),
            vec![
                vec!["npx".to_string()],
                vec!["codebuddy".to_string(), "cbc".to_string()]
            ]
        );
        // A bare binary launch config is its own requirement, listed once.
        // Gemini's CLI is its launch command, so it needs nothing else.
        assert_eq!(
            required_binary_groups("gemini", "gemini"),
            vec![vec!["gemini".to_string()]]
        );
        assert_eq!(
            required_binary_groups("bob", "npx"),
            vec![vec!["npx".to_string()]]
        );
    }

    #[test]
    fn interactive_cli_is_the_native_program_not_the_adapter() {
        // The terminal runs the CLI itself. The ACP adapter (`npx …`) is a
        // protocol bridge and is not something a terminal can talk to.
        assert_eq!(interactive_cli_command("claude"), Some(("claude", vec![])));
        assert_eq!(
            interactive_cli_command("claude-acp"),
            Some(("claude", vec![]))
        );
        assert_eq!(interactive_cli_command("codex"), Some(("codex", vec![])));
        assert_eq!(
            interactive_cli_command("cursor"),
            Some(("cursor-agent", vec![]))
        );
        assert_eq!(interactive_cli_command("gemini"), Some(("gemini", vec![])));
        assert_eq!(interactive_cli_command("opencode"), None);
        assert_eq!(interactive_cli_command("bob"), None);
    }

    #[test]
    fn interactive_new_session_pins_the_id_only_where_the_cli_allows_it() {
        assert_eq!(
            interactive_new_session_args("claude", "abc"),
            vec!["--session-id".to_string(), "abc".to_string()]
        );
        assert_eq!(
            interactive_new_session_args("codebuddy", "abc"),
            vec!["--session-id".to_string(), "abc".to_string()]
        );
        // Gemini names a session with --session-id too.
        assert_eq!(
            interactive_new_session_args("gemini", "abc"),
            vec!["--session-id".to_string(), "abc".to_string()]
        );
        // Codex and Cursor mint their own ids; nothing may be passed.
        assert!(interactive_new_session_args("codex", "abc").is_empty());
        assert!(interactive_new_session_args("cursor", "abc").is_empty());
        assert!(interactive_new_session_args("claude", "  ").is_empty());
        assert!(interactive_new_session_args("opencode", "abc").is_empty());
    }

    #[test]
    fn cli_session_title_reads_the_ai_title_entry() {
        // Claude's format, verified off a real transcript:
        // {"type":"ai-title","aiTitle":"…","sessionId":…}
        let dir = std::env::temp_dir().join(format!(
            "pixie-title-test-{}-{}",
            std::process::id(),
            line!()
        ));
        let projects = dir.join("projects").join("-tmp-somewhere");
        std::fs::create_dir_all(&projects).expect("mkdir projects");
        let sid = "11111111-2222-3333-4444-555555555555";
        let transcript = projects.join(format!("{sid}.jsonl"));
        std::fs::write(
            &transcript,
            "{\"type\":\"user\",\"message\":{}}\n\
             {\"type\":\"ai-title\",\"aiTitle\":\"军师版每日新闻\",\"sessionId\":\
             \"11111111-2222-3333-4444-555555555555\"}\n",
        )
        .expect("write transcript");

        // SAFETY: no other test in this file writes `CLAUDE_CONFIG_DIR`, and
        // it is restored before this test returns — also on a failed assert.
        let prev = std::env::var_os("CLAUDE_CONFIG_DIR");
        unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &dir) };
        let result = std::panic::catch_unwind(|| {
            assert_eq!(
                cli_session_title("claude", sid).as_deref(),
                Some("军师版每日新闻")
            );
            // Whitespace around the id is tolerated, like the CLI's own args.
            assert_eq!(
                cli_session_title("claude", &format!("  {sid} ")).as_deref(),
                Some("军师版每日新闻")
            );
            // No ai-title entry yet (written a few seconds after the first
            // prompt) — no title, and the page keeps its own.
            let other = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
            std::fs::write(
                projects.join(format!("{other}.jsonl")),
                "{\"type\":\"user\",\"message\":{}}\n",
            )
            .expect("write plain transcript");
            assert_eq!(cli_session_title("claude", other), None);
            assert_eq!(cli_session_title("claude", "missing"), None);
            // Empty and whitespace-only titles are not adopted.
            let blank = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
            std::fs::write(
                projects.join(format!("{blank}.jsonl")),
                "{\"type\":\"ai-title\",\"aiTitle\":\"   \"}\n",
            )
            .expect("write blank title");
            assert_eq!(cli_session_title("claude", blank), None);
            // Other CLIs have no known title convention.
            assert_eq!(cli_session_title("codex", sid), None);
            assert_eq!(cli_session_title("codebuddy", ""), None);
        });
        match prev {
            Some(v) => unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", v) },
            None => unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") },
        }
        let _ = std::fs::remove_dir_all(&dir);
        result.expect("assertions held");
    }

    #[test]
    fn install_command_follows_the_native_convention() {
        // Same command `install_engine` always ran for the native engine.
        assert_eq!(
            install_command_for("claude"),
            Some("npm install -g @anthropic-ai/claude-code")
        );
        assert_eq!(
            install_command_for("claude-acp"),
            install_command_for("claude"),
            "catalog id and alias install the same CLI"
        );
        assert_eq!(
            install_command_for("cursor"),
            Some("curl https://cursor.com/install -fsS | bash")
        );
        // No prior convention in the repo: npm-distributed, so it takes the
        // Claude Code convention (npm global).
        assert_eq!(
            install_command_for("gemini"),
            Some("npm install -g @google/gemini-cli")
        );
        assert_eq!(install_command_for("opencode"), None);
        assert_eq!(install_command_for("bob"), None);
    }

    #[test]
    fn recommended_is_claude_code() {
        assert!(is_recommended_key("claude"));
        assert!(is_recommended_key("claude-acp"));
        assert!(!is_recommended_key("codex"));
        assert!(!is_recommended_key("gemini"));
    }

    #[test]
    fn user_added_agents_sort_before_the_bundled_ones() {
        // Bundled copies stored out of order still land in shipped order.
        let mut keys = vec!["gemini", "claude", "kiro", "pi-acp", "codebuddy"];
        sort_user_added_first(&mut keys, |k| k);
        // Registry order is kept within each group; a bundled key sorts last
        // wherever it was stored.
        assert_eq!(
            keys,
            vec!["kiro", "pi-acp", "claude", "codebuddy", "gemini"]
        );
        let mut custom_only = vec!["kiro", "pi-acp"];
        sort_user_added_first(&mut custom_only, |k| k);
        assert_eq!(custom_only, vec!["kiro", "pi-acp"]);
    }

    #[test]
    fn agent_source_derives_from_the_key_when_not_recorded() {
        // Recorded values win.
        assert_eq!(
            inferred_source("pi-acp", Some(SOURCE_CUSTOM), true),
            SOURCE_CUSTOM
        );
        // Not recorded: the bundled keys are bundled.
        assert_eq!(inferred_source("claude", None, false), SOURCE_BUILTIN);
        assert_eq!(inferred_source("pi-acp", None, true), SOURCE_CATALOG);
        assert_eq!(inferred_source("kiro", None, false), SOURCE_CUSTOM);
        // A catalog id never makes a bundled key "catalog".
        assert_eq!(inferred_source("claude-acp", None, true), SOURCE_CATALOG);
        // agent_source on a real entry.
        let mut e = agent("pi-acp", "npx", true);
        assert_eq!(agent_source(&e), SOURCE_CUSTOM);
        e.source = Some(SOURCE_CATALOG.into());
        assert_eq!(agent_source(&e), SOURCE_CATALOG);
    }

    #[test]
    fn catalog_auto_enable_records_the_catalog_source() {
        let catalog = vec![catalog_entry("opencode", "opencode", true)];
        let additions =
            catalog_auto_enable_entries(&catalog, &[], &["opencode".to_string()].into());
        assert_eq!(additions[0].source.as_deref(), Some(SOURCE_CATALOG));
    }

    #[test]
    fn a_timed_out_probe_settles_as_an_error() {
        let outcome = probe_timeout("ping turn", PROBE_TURN_TIMEOUT);
        assert_eq!(outcome.state, AuthState::Error);
        let msg = outcome.error.unwrap();
        assert!(msg.contains("20s") && msg.contains("ping turn"), "{msg}");
        // The phase budgets fit inside the whole-probe deadline.
        assert!(PROBE_HANDSHAKE_TIMEOUT + PROBE_TURN_TIMEOUT < PROBE_TOTAL_TIMEOUT);
    }

    #[test]
    fn recommended_sorting_moves_claude_first_and_keeps_the_rest() {
        let mut keys = vec!["gemini", "codex", "claude-acp", "opencode", "claude"];
        sort_recommended_first(&mut keys, |k| is_recommended_key(k));
        assert_eq!(
            keys,
            vec!["claude-acp", "claude", "gemini", "codex", "opencode"]
        );
        // Already first: a no-op.
        let mut ordered = vec!["claude", "gemini"];
        sort_recommended_first(&mut ordered, |k| is_recommended_key(k));
        assert_eq!(ordered, vec!["claude", "gemini"]);
    }

    #[test]
    fn reminder_points_to_claude_when_nothing_is_installed() {
        let grid = vec![
            row("builtin", true, false),
            row("acp/gemini", false, true),
            row("acp/codex", false, true),
            row("acp/claude", false, true),
        ];
        let target = install_reminder_target(&grid).expect("a reminder is due");
        assert_eq!(
            target.id, "acp/claude",
            "Claude Code is the recommended install"
        );
    }

    #[test]
    fn reminder_is_silent_once_any_acp_cli_is_installed() {
        // Gemini is there: the user has an agent; no nudge. (Builtin alone
        // does not count — it is not an ACP agent.)
        let grid = vec![
            row("builtin", true, false),
            row("acp/gemini", true, false),
            row("acp/claude", false, true),
        ];
        assert!(install_reminder_target(&grid).is_none());
    }

    #[test]
    fn reminder_skips_disabled_agents_and_falls_back_to_first_installable() {
        // The owner switched Claude off: never nudge them back to it; point
        // at the next installable agent instead.
        let mut claude = row("acp/claude", false, true);
        claude.disabled = true;
        let grid = vec![
            row("builtin", true, false),
            claude,
            row("acp/custom", false, false),
            row("acp/gemini", false, true),
        ];
        let target = install_reminder_target(&grid).expect("gemini is installable");
        assert_eq!(target.id, "acp/gemini");
    }

    #[test]
    fn reminder_has_nothing_to_say_without_an_installable_agent() {
        // Only user-added agents without a known install method: nothing to
        // offer, so no reminder (the row itself still explains the state).
        let grid = vec![row("builtin", true, false), row("acp/custom", false, false)];
        assert!(install_reminder_target(&grid).is_none());
        assert!(install_reminder_target(&[]).is_none());
    }

    #[test]
    fn catalog_binary_names_strip_archive_dir_and_extension() {
        assert_eq!(catalog_binary_names("./bin/devin"), vec!["devin"]);
        assert_eq!(
            catalog_binary_names(".\\dist-package\\cursor-agent"),
            vec!["cursor-agent"]
        );
        assert_eq!(catalog_binary_names("amp-acp.exe"), vec!["amp-acp"]);
        assert_eq!(
            catalog_binary_names("./coco-1.0.73+180523.e6179a031de9-darwin-arm64/cortex"),
            vec!["cortex"]
        );
        assert!(catalog_binary_names("").is_empty());
    }

    // -------------------------------------------------------------------
    // Live end-to-end tests against a real ACP agent. These spawn the
    // actual `claude-agent-acp` wrapper (which shells out to a real
    // Claude backend) and drive Pixie's full Rust path: AcpSession::spawn
    // → initialize handshake → ensure_session → send_message →
    // read_acp_turn event mapping. They are #[ignore]d so `cargo test`
    // stays offline/deterministic; run with:
    //   cargo test -p pixie_lib acp_e2e -- --ignored --nocapture
    // -------------------------------------------------------------------

    #[cfg(test)]
    mod acp_e2e {
        use super::*;
        use std::sync::Arc;
        use tokio::sync::Mutex as TokioMutex;

        fn live_agent() -> AcpAgentConfig {
            AcpAgentConfig {
                key: "claude".into(),
                label: "Claude Agent (ACP)".into(),
                command: "npx".into(),
                args: vec![
                    "-y".into(),
                    "@agentclientprotocol/claude-agent-acp@latest".into(),
                ],
                env: HashMap::new(),
                probe_message: "ping".into(),
                enabled: true,
                source: None,
            }
        }

        fn cwd_tmp() -> Option<String> {
            Some(std::env::temp_dir().to_string_lossy().to_string())
        }

        async fn collect_turn(
            session: &mut AcpSession,
            message: &str,
        ) -> (Vec<NormalizedEvent>, TurnOutcome) {
            session
                .ensure_session(cwd_tmp().as_deref(), None, &[])
                .await
                .expect("ensure_session");
            let prompt_id = session
                .send_message(message, &[])
                .await
                .expect("send_message");
            let ctx = session.turn_ctx();
            let events: Arc<TokioMutex<Vec<NormalizedEvent>>> = Arc::default();
            let sink = Arc::clone(&events);
            let outcome = read_acp_turn(
                &ctx,
                prompt_id,
                move |evs| {
                    if let Ok(mut q) = sink.try_lock() {
                        q.extend_from_slice(evs);
                    }
                },
                || false,
                || {},
            )
            .await;
            let collected = Arc::try_unwrap(events)
                .map(|m| m.into_inner())
                .unwrap_or_default();
            (collected, outcome)
        }

        /// Full happy path: spawn → handshake → session → prompt → events.
        /// Asserts the real wire produced text, thinking, usage-with-window,
        /// and a clean `end_turn`.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a real agent process and spends real tokens"]
        async fn acp_e2e_full_turn() {
            let mut session = AcpSession::spawn(live_agent(), cwd_tmp().as_deref())
                .await
                .expect("spawn + initialize");
            assert!(
                session.capabilities.load_session,
                "claude-agent-acp advertises loadSession"
            );

            let (events, outcome) =
                collect_turn(&mut session, "Reply with exactly: PIXIE-E2E-OK").await;

            match &outcome {
                TurnOutcome::Done(final_text) => {
                    assert!(
                        final_text.contains("PIXIE-E2E-OK"),
                        "final text: {final_text:?}"
                    );
                }
                other => panic!("expected Done, got {other:?}"),
            }

            let text: String = events
                .iter()
                .filter_map(|e| match e {
                    NormalizedEvent::TextDelta { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            assert!(text.contains("PIXIE-E2E-OK"), "streamed text: {text:?}");
            // Thinking is model-behavior dependent — the agent may skip it on a
            // trivial prompt. Absence is not a failure (the offline mapping
            // tests already cover thought-chunk → ThinkingText); just report
            // what arrived.
            let thinking_chunks = events
                .iter()
                .filter(|e| matches!(e, NormalizedEvent::ThinkingText { .. }))
                .count();
            println!("thinking chunks seen: {thinking_chunks}");
            let usage = events
                .iter()
                .filter_map(|e| match e {
                    NormalizedEvent::Usage(u) if u.kind == "turn" => Some(u.clone()),
                    _ => None,
                })
                .next_back();
            let usage = usage.expect("expected a turn usage event");
            assert!(usage.context_tokens.unwrap_or(0) > 0, "usage: {usage:?}");
            assert!(
                usage.model.as_deref().unwrap_or("").starts_with("__ctx__"),
                "context window rides in model slot: {usage:?}"
            );

            // Second turn on the SAME process: session is kept, context grows.
            let (events2, outcome2) = collect_turn(
                &mut session,
                "What did I ask you to reply with? One short sentence.",
            )
            .await;
            assert!(
                matches!(outcome2, TurnOutcome::Done(_)),
                "turn 2: {outcome2:?}"
            );
            let text2: String = events2
                .iter()
                .filter_map(|e| match e {
                    NormalizedEvent::TextDelta { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            assert!(
                text2.to_uppercase().contains("E2E") || text2.to_uppercase().contains("PIXIE"),
                "turn 2 should recall turn 1 via session/load-free continuity: {text2:?}"
            );
        }

        /// `cancel()` mid-turn must surface as `TurnOutcome::Stopped`.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a real agent process"]
        async fn acp_e2e_cancel_mid_turn() {
            let mut session = AcpSession::spawn(live_agent(), cwd_tmp().as_deref())
                .await
                .expect("spawn + initialize");
            session
                .ensure_session(cwd_tmp().as_deref(), None, &[])
                .await
                .expect("ensure_session");
            let prompt_id = session
                .send_message(
                    "Count from 1 to 500, one number per line, starting at 1. Do not skip ahead and do not summarize; just the numbers.",
                    &[],
                )
                .await
                .expect("send_message");
            let ctx = session.turn_ctx();
            // Write session/cancel with the true session id mid-turn, exactly
            // what AcpSession::cancel does, while the turn reader is running.
            // Cancel as soon as the first streamed output arrives so the
            // request reliably lands mid-turn (a fixed delay races a fast
            // model and can land after `end_turn`).
            let cancel_session_id = session.acp_session_id.clone().expect("session id");
            let ctx2 = session.turn_ctx();
            let (notify_tx, notify_rx) = tokio::sync::oneshot::channel::<()>();
            let notify_tx = std::sync::Mutex::new(Some(notify_tx));
            let writer = tokio::spawn(async move {
                let _ = notify_rx.await;
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                let msg = OutgoingMessage {
                    jsonrpc: "2.0",
                    id: None,
                    method: "session/cancel".into(),
                    params: Some(json!({"sessionId": cancel_session_id})),
                };
                let line = serde_json::to_string(&msg).unwrap();
                let mut stdin = ctx2.stdin.lock().await;
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(line.as_bytes()).await;
                let _ = stdin.write_all(b"\n").await;
                let _ = stdin.flush().await;
            });
            let outcome = read_acp_turn(
                &ctx,
                prompt_id,
                |_| {
                    if let Ok(mut guard) = notify_tx.lock() {
                        if let Some(tx) = guard.take() {
                            let _ = tx.send(());
                        }
                    }
                },
                || false,
                || {},
            )
            .await;
            writer.await.ok();
            assert!(
                matches!(outcome, TurnOutcome::Stopped { .. }),
                "cancel should yield Stopped, got {outcome:?}"
            );
        }

        /// The tool-call path: ask the agent to run a tool (it may request
        /// permission — the turn reader auto-answers, we assert a Tool event
        /// with real content arrives).
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a real agent process and spends real tokens"]
        async fn acp_e2e_tool_call() {
            let mut session = AcpSession::spawn(live_agent(), cwd_tmp().as_deref())
                .await
                .expect("spawn + initialize");
            let dir = std::env::temp_dir().join("pixie-acp-e2e");
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(dir.join("e2e-marker.txt"), "pixie-marker-12345").expect("write");
            let dir_s = dir.to_string_lossy().to_string();
            session
                .ensure_session(Some(&dir_s), None, &[])
                .await
                .expect("ensure_session");
            let prompt_id = session
                .send_message(
                    "Read the file e2e-marker.txt in the current directory and reply with its exact contents.",
                    &[],
                )
                .await
                .expect("send_message");
            let ctx = session.turn_ctx();
            let events: Arc<TokioMutex<Vec<NormalizedEvent>>> = Arc::default();
            let sink = Arc::clone(&events);
            let outcome = read_acp_turn(
                &ctx,
                prompt_id,
                move |evs| {
                    if let Ok(mut q) = sink.try_lock() {
                        q.extend_from_slice(evs);
                    }
                },
                || false,
                || {},
            )
            .await;
            let collected = Arc::try_unwrap(events)
                .map(|m| m.into_inner())
                .unwrap_or_default();
            assert!(matches!(outcome, TurnOutcome::Done(_)), "{outcome:?}");
            assert!(
                collected
                    .iter()
                    .any(|e| matches!(e, NormalizedEvent::Tool(_))),
                "expected at least one tool event; got {collected:?}"
            );
            let text: String = collected
                .iter()
                .filter_map(|e| match e {
                    NormalizedEvent::TextDelta { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            assert!(text.contains("pixie-marker-12345"), "text: {text:?}");
        }
    }
}
