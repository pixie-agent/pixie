pub mod acp;
pub mod builtin;
pub(crate) mod shared;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

pub use shared::{set_engine_model_config, truncate_text, MAX_TOOL_RESULT_CHARS};

/// Engines compiled into the app.
///
/// Every agent CLI runs through the ACP registry (`engine/acp.rs`) — those ids
/// are `acp/<key>`, data-driven, and validated by `normalize_engine_id` — so
/// the only id listed here is the in-process `builtin` engine.
pub const ENGINE_IDS: &[&str] = &["builtin"];

/// The registry key of the ACP agent that replaced a legacy native engine id
/// (`claude` → `acp/claude`, …). The native engines themselves are gone; this
/// exists so ids persisted before the switch — a conversation's `engine`
/// field, a scheduled or loop task, `config.json` — still resolve to the agent
/// that now runs them.
pub fn legacy_engine_acp_key(id: &str) -> Option<&'static str> {
    match id {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "codebuddy" => Some("codebuddy"),
        "cursor" => Some("cursor"),
        _ => None,
    }
}

/// Resolve an engine id to the one the backend executes: `builtin`, an
/// `acp/<key>` registry id, or a legacy native id mapped onto its ACP agent
/// (only when that agent is in the registry — `load_registry` always re-adds
/// the built-in ones). Unknown ids fail fast at the IPC boundary.
pub fn normalize_engine_id(id: &str) -> Result<&'static str> {
    if let Some(key) = legacy_engine_acp_key(id) {
        if acp::agent_by_key(key).is_some() {
            // SAFETY: registry keys are interned for the process lifetime
            // (same contract as the `acp/*` branch below).
            return Ok(Box::leak(acp::acp_engine_id(key).into_boxed_str()));
        }
        anyhow::bail!("engine {id} has no ACP agent in the registry");
    }
    match id {
        "builtin" => Ok("builtin"),
        other if acp::is_acp_engine_id(other) => {
            // Validate the registry key so typos fail fast at the IPC boundary.
            let key = acp::acp_key_of(other).context("invalid ACP engine id")?;
            if acp::agent_by_key(key).is_some() {
                // SAFETY: ids interned by the registry are static; registry
                // entries live for the process lifetime (leaked on first use
                // per key).
                Ok(Box::leak(other.to_string().into_boxed_str()))
            } else {
                anyhow::bail!("unknown ACP agent: {other}")
            }
        }
        other => anyhow::bail!("unknown engine: {other}"),
    }
}

pub fn engine_display_name(id: &str) -> String {
    match id {
        "builtin" => builtin::engine_display_name().to_string(),
        other if acp::is_acp_engine_id(other) => acp::display_name_for(other),
        _ => "Unknown".to_string(),
    }
}

/// How far an engine has been verified, beyond the cheap binary check.
///
/// `check_available` only confirms the agent's CLI is installed; it leaves
/// `auth_state` at `Unknown`. A real readiness probe (`probe_engine`) sends a
/// tiny "ping" turn and classifies the outcome:
/// - `Ready` — the ping returned a result; the engine is logged in and usable.
/// - `NotAuthenticated` — the ping failed with an auth-shaped error (heuristic
///   string match; not exact — see `classify_probe_error`).
/// - `RegionBlocked` — the engine's API rejected the request for network/geo
///   reasons (403 Cloudflare block page, or an explicit
///   `unsupported_country_region_territory` code). Credentials are fine —
///   re-login won't help; the user needs to route the CLI through a
///   supported-region network/proxy.
/// - `Error` — the ping failed for some other reason (the raw text is in
///   `EngineStatus::probe_error`).
/// - `NoResponse` — reserved for a probe that produced no terminal event
///   before its timeout (the ACP probe reports a timed-out handshake as
///   `Error` instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    #[default]
    Unknown,
    Ready,
    NotAuthenticated,
    RegionBlocked,
    Error,
    NoResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub id: String,
    pub display_name: String,
    pub available: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    pub error: Option<String>,
    /// Result of the readiness/auth probe. `Unknown` until `probe_engine` runs.
    #[serde(default)]
    pub auth_state: AuthState,
    /// Raw engine message accompanying a non-`Ready` probe outcome.
    #[serde(default)]
    pub probe_error: Option<String>,
    /// Verbatim probe transcript for the raw-output viewer.
    /// `None` if no probe ran (binary missing / never probed).
    #[serde(default)]
    pub probe_raw_output: Option<String>,
    /// One-click install command for the engine's CLI, when Pixie has a
    /// convention for it (npm global / vendor installer). Absent for agents
    /// the user installs from their own docs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_command: Option<String>,
    /// Command the user authenticates with after install (`engine_login`
    /// runs it detached where it can).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_command: Option<String>,
    /// Claude Code — the recommended agent: badged in Settings and the one
    /// the "nothing installed yet" reminder points to (not a list position).
    #[serde(default)]
    pub recommended: bool,
    /// The owner switched this agent off in Settings. Distinct from "not
    /// installed": never triggers an install reminder.
    #[serde(default)]
    pub disabled: bool,
    /// Where the registry entry came from (`builtin` / `catalog` / `custom`),
    /// for the Settings rows. Absent for the in-process `builtin` engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl EngineStatus {
    /// Build a status from the cheap binary/version check only (auth not probed).
    /// Centralizes the `auth_state = Unknown` default so engine modules don't
    /// repeat the new fields in every `check_available` arm.
    pub fn basic(
        id: &str,
        display_name: &str,
        available: bool,
        version: Option<String>,
        path: Option<String>,
        error: Option<String>,
    ) -> Self {
        Self {
            id: id.to_string(),
            display_name: display_name.to_string(),
            available,
            version,
            path,
            error,
            auth_state: AuthState::Unknown,
            probe_error: None,
            probe_raw_output: None,
            install_command: None,
            login_command: None,
            recommended: false,
            disabled: false,
            source: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Normalized stream events (engine-agnostic)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum ToolEventKind {
    Start {
        name: Option<String>,
        input: Option<String>,
    },
    /// Mid-execution partial output (ACP `tool_call_update` with
    /// `in_progress` status, or a client-managed terminal's live buffer).
    /// `content` is a REPLACEMENT snapshot, not an append — the agent
    /// replaces its whole content collection on each update.
    Update { content: String },
    Result {
        content: Option<String>,
        is_error: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ToolEvent {
    pub id: String,
    pub kind: ToolEventKind,
}

#[derive(Debug, Clone)]
pub struct UsageInfo {
    pub kind: &'static str,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    /// Context occupancy snapshot (input + cache_read + cache_creation) for
    /// "turn" events. Always None on "final" — those are run totals, not occupancy.
    pub context_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    pub num_turns: Option<u64>,
    pub model: Option<String>,
    pub stop_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub enum NormalizedEvent {
    TextDelta {
        text: String,
        event_type: &'static str,
    },
    ThinkingText {
        content: String,
    },
    Tool(ToolEvent),
    Usage(UsageInfo),
    /// Emitted when an engine assigns its own session id (the builtin engine
    /// hands out its conversation id this way).
    SessionEstablished {
        session_id: String,
    },
    /// The agent generated a title for its own session (ACP
    /// `session_info_update` carrying `title` — Claude Code's AI-written
    /// summary). Better than the page's first-words title, so the UI adopts
    /// it for the conversation unless the user renamed it.
    SessionTitle {
        title: String,
    },
    /// ACP ID-addressed compaction lifecycle (`compaction_update`): status
    /// transitions and the post-compaction summary the model retained.
    /// `status`: "in_progress" | "completed" | "failed" | "cancelled".
    CompactionStatus {
        status: String,
        summary: Option<String>,
        error: Option<String>,
    },
    /// ACP `plan` — the agent's execution plan as a complete entry list
    /// (each update replaces the whole plan per the spec).
    PlanUpdate {
        entries: Vec<PlanEntryEvent>,
    },
    /// ACP `notice` — a live, fire-and-forget user-facing message from the
    /// agent (severity hint: "info" | "warning" | "error").
    Notice {
        severity: String,
        title: String,
        description: Option<String>,
    },
    /// ACP subagents-RFD association patch (`subagent_update` on the parent
    /// session): title/description/state for a child session the parent owns.
    /// Fields follow patch semantics — `None` means "unchanged" at the
    /// protocol level; the frontend merges per field.
    SubagentUpdate {
        session_id: String,
        title: Option<String>,
        description: Option<String>,
        /// "running" | "requires_action" | "idle" | "unknown"
        state: Option<String>,
        /// stop_reason or error text carried by the state snapshot.
        state_detail: Option<String>,
    },
    /// An event belonging to a CHILD session (subagent), routed here because
    /// its `session/update` carried a different sessionId than the one Pixie
    /// prompted. `event` is the ordinary normalized mapping of the child's
    /// update — only text/thinking/tool kinds are consumed by the UI.
    SubagentChildEvent {
        session_id: String,
        event: Box<NormalizedEvent>,
    },
    Final {
        text: String,
    },
    Error {
        message: String,
    },
    /// The agent is requesting permission to run a tool (e.g. Bash command).
    PermissionRequest {
        id: String,
        tool_name: String,
        input: serde_json::Value,
    },
}

/// One entry of an ACP plan update. `status`: "pending" | "in_progress" |
/// "completed" (agents may send custom values).
#[derive(Debug, Clone)]
pub struct PlanEntryEvent {
    pub content: String,
    pub status: String,
    pub priority: Option<String>,
}

impl NormalizedEvent {
    pub fn streaming_text(&self) -> Option<String> {
        match self {
            NormalizedEvent::TextDelta { text, .. } => Some(text.clone()),
            _ => None,
        }
    }

    pub fn streaming_text_event_type(&self) -> Option<&'static str> {
        match self {
            NormalizedEvent::TextDelta { event_type, .. } => Some(event_type),
            _ => None,
        }
    }

    pub fn streaming_thinking(&self) -> Option<String> {
        match self {
            NormalizedEvent::ThinkingText { content } => Some(content.clone()),
            _ => None,
        }
    }

    pub fn tool_event(&self) -> Option<&ToolEvent> {
        match self {
            NormalizedEvent::Tool(te) => Some(te),
            _ => None,
        }
    }

    pub fn usage(&self) -> Option<&UsageInfo> {
        match self {
            NormalizedEvent::Usage(u) => Some(u),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn final_text(&self) -> Option<String> {
        match self {
            NormalizedEvent::Final { text } => Some(text.clone()),
            NormalizedEvent::Error { message } => Some(message.clone()),
            _ => None,
        }
    }

    pub fn session_id(&self) -> Option<String> {
        match self {
            NormalizedEvent::SessionEstablished { session_id } => Some(session_id.clone()),
            _ => None,
        }
    }
}

pub async fn check_engine(id: &str) -> EngineStatus {
    if acp::is_acp_engine_id(id) {
        let key = acp::acp_key_of(id).unwrap_or("");
        return match acp::agent_by_key(key) {
            Some(config) => acp::check_available(&config).await,
            None => EngineStatus::basic(
                id,
                &engine_display_name(id),
                false,
                None,
                None,
                Some(format!("unknown ACP agent: {id}")),
            ),
        };
    }
    match id {
        "builtin" => builtin::check_available().await,
        _ => EngineStatus::basic(
            id,
            &engine_display_name(id),
            false,
            None,
            None,
            Some(format!("unknown engine: {id}")),
        ),
    }
}

/// The engine grid: the in-process builtin engine, then every enabled or
/// disabled registry agent (Settings lists disabled ones so the owner can
/// re-enable them), in registry order — the owner's own agents first, the
/// bundled entries last (see `acp::registry_agents`). The grid's order is
/// what Settings renders; it is decided without regard to probe results so
/// it never shifts under the user while probes settle.
pub async fn check_all_engines() -> Vec<EngineStatus> {
    let mut out = Vec::with_capacity(ENGINE_IDS.len() + 4);
    for id in ENGINE_IDS {
        out.push(check_engine(id).await);
    }
    for agent in acp::registry_agents() {
        out.push(check_engine(&acp::acp_engine_id(&agent.key)).await);
    }
    out
}

// ---------------------------------------------------------------------------
// Readiness / auth probe
//
// Beyond the cheap binary check, we verify an agent actually works by sending
// a one-shot "ping" turn and classifying the result. This is the only reliable,
// engine-agnostic way to tell "logged in" from "not logged in": the credential
// stores differ per engine (Claude hides them in the macOS Keychain and may not
// even write `.credentials.json`), so we never inspect them — we just ask the
// engine to do something and watch what comes back.
// ---------------------------------------------------------------------------

/// Outcome of a readiness probe.
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub state: AuthState,
    pub error: Option<String>,
    /// Unmodified probe transcript (stdout stream + captured stderr) for the
    /// "view raw output" affordance. Never summarized — this is exactly what
    /// the engine printed. None when the probe never ran a child.
    pub raw_output: Option<String>,
}

impl ProbeOutcome {
    fn ready() -> Self {
        Self {
            state: AuthState::Ready,
            error: None,
            raw_output: None,
        }
    }

    /// Classify a free-text failure message (from an `error` stream event or
    /// captured stderr) into `NotAuthenticated` / `RegionBlocked` / `Error`,
    /// keeping a summarized text (HTML noise collapsed — see
    /// `summarize_probe_error`).
    pub(crate) fn from_message(msg: &str) -> Self {
        let cleaned = shared::strip_ansi_and_controls(msg);
        let trimmed = cleaned.trim();
        Self {
            state: classify_probe_error(trimmed),
            error: Some(summarize_probe_error(trimmed)),
            raw_output: None,
        }
    }
}

/// Heuristic: does this probe failure look like an auth/login problem?
///
/// The engines only give us free-text error messages (no structured code), so we
/// match against a keyword list. This is deliberately **best-effort** — a future
/// CLI version may rephrase an auth error, or a non-auth error may happen to
/// contain a keyword. Callers always surface the raw `probe_error` alongside the
/// label, so a misclassification stays recoverable for the user.
///
/// Region-block errors (403 + Cloudflare HTML, or OpenAI's explicit
/// `unsupported_country_region_territory`) are checked FIRST and separately:
/// they also contain "403"/"forbidden", but the fix is a proxy, not a re-login.
pub(crate) fn classify_probe_error(message: &str) -> AuthState {
    let lower = message.to_lowercase();

    // Geo/network rejection — checked before the auth list so a 403 block page
    // isn't misread as "go log in again".
    const REGION: &[&str] = &[
        "unsupported_country_region_territory",
        "country, region, or territory not supported",
    ];
    if REGION.iter().any(|k| lower.contains(k)) {
        return AuthState::RegionBlocked;
    }
    // A 403 whose body is a Cloudflare/CDN block page (bloated HTML with
    // viewport/style tags) is a network-level rejection, not a credential one.
    if lower.contains("403") && is_block_page_html(message) {
        return AuthState::RegionBlocked;
    }

    const EN: &[&str] = &[
        "auth",
        "credential",
        "unauthorized",
        "forbidden",
        "401",
        "403",
        "api key",
        "apikey",
        "api-key",
        "access token",
        "not logged in",
        "not signed in",
        "log in",
        "sign in",
        "login",
        "signin",
    ];
    const ZH: &[&str] = &[
        "鉴权",
        "未登录",
        "请登录",
        "请先登录",
        "登录",
        "凭证",
        "授权失败",
        "身份验证",
        "认证",
    ];
    if EN.iter().any(|k| lower.contains(k)) || ZH.iter().any(|k| message.contains(k)) {
        AuthState::NotAuthenticated
    } else {
        AuthState::Error
    }
}

/// Does this look like a CDN/WAF block page rather than a plain API error?
/// The codex CLI inlines the whole Cloudflare HTML (doctype, viewport meta,
/// inline CSS) into its error JSON; real API auth errors are short JSON text.
fn is_block_page_html(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("<html") && (lower.contains("viewport") || lower.contains("<style"))
}

/// Collapse a raw engine error into something a human can read in one line.
///
/// Region-block errors from codex inline an entire Cloudflare block page
/// (doctype + CSS, tens of KB) into the message. Keep the leading reason and
/// the target URL, drop the HTML soup: "unexpected status 403 Forbidden …,
/// url: https://chatgpt.com/backend-api/codex/responses, cf-ray: …".
pub fn summarize_probe_error(message: &str) -> String {
    if !is_block_page_html(message) {
        return message.trim().to_string();
    }

    // Strategy: keep only fragments that don't contain HTML tags, then keep the
    // informative ones (status line, url:, cf-ray: — including the token right
    // after "url:", which is the actual URL).
    let mut kept: Vec<String> = Vec::new();
    let mut keep_next = false;
    for part in message.split_whitespace() {
        if part.contains('<') && part.contains('>') {
            keep_next = false;
            continue; // HTML tag or tag-adjacent soup
        }
        let lower = part.to_lowercase();
        let informative = lower.starts_with("403")
            || lower.starts_with("forbidden")
            || lower.starts_with("unexpected")
            || lower.starts_with("status")
            || lower.starts_with("url:")
            || lower.starts_with("cf-ray:")
            || lower.contains("forbidden");
        if informative {
            kept.push(part.to_string());
            // "url:" is followed by the actual URL — capture that too.
            keep_next = lower.ends_with("url:");
        } else if keep_next {
            // The token right after "url:" — the URL itself (strip a trailing comma).
            kept.push(part.trim_end_matches(',').to_string());
            keep_next = false;
        }
    }

    if kept.is_empty() {
        // Fall back to the first tag-free run of the message.
        message.split('<').next().unwrap_or("").trim().to_string()
    } else {
        kept.join(" ")
    }
}

/// Probe a single engine's readiness: cheap-check first, and only if it is
/// available, send a real "ping" turn and classify the response.
pub async fn probe_engine(id: &str) -> EngineStatus {
    let mut status = check_engine(id).await;
    if !status.available {
        // CLI missing — nothing to probe; auth_state stays Unknown.
        return status;
    }
    if acp::is_acp_engine_id(id) {
        let key = acp::acp_key_of(id).unwrap_or("");
        let outcome = match acp::agent_by_key(key) {
            Some(config) => {
                let cwd = std::env::var("HOME").ok();
                acp::probe_agent(config, cwd.as_deref()).await
            }
            None => ProbeOutcome {
                state: AuthState::Error,
                error: Some(format!("unknown ACP agent: {id}")),
                raw_output: None,
            },
        };
        status.auth_state = outcome.state;
        status.probe_error = outcome.error;
        status.probe_raw_output = outcome.raw_output;
        return status;
    }
    if id == "builtin" {
        // For the builtin engine, "available" means the API key is set.
        status.auth_state = AuthState::Ready;
    }
    status
}

/// Spawn the agent's one-click login (opens a browser). Fire-and-forget —
/// the caller re-probes after the user completes login in the browser.
/// ACP agents log in through the native CLI their adapter drives
/// (`acp::spawn_login`); agents Pixie cannot drive are instructed instead.
pub async fn login(id: &str) -> Result<()> {
    match normalize_engine_id(id)? {
        "builtin" => {
            anyhow::bail!(
                "Pixie (the built-in engine) needs no login — set ANTHROPIC_API_KEY in Settings"
            )
        }
        other => acp::spawn_login(other).await,
    }
}

// ---------------------------------------------------------------------------
// One-click install
// ---------------------------------------------------------------------------

/// The shell command that installs an agent's CLI globally. Run via `sh -c` so
/// the cursor pipe (`curl ... | bash`) works. `acp::install_command_for` is
/// the single source; agents with no known install method are a hard "no" so
/// the UI never offers a button that cannot work.
///
/// Accepts `acp/<key>` ids and the legacy native ids (`claude`, …), like
/// [`login`] does — a stored task or old conversation naming `claude` installs
/// the same CLI as `acp/claude`.
pub fn install_command(id: &str) -> Result<&'static str> {
    let key = match id {
        // Builtin engine is built-in, no install needed
        "builtin" => anyhow::bail!("built-in, no installation required"),
        other => acp::acp_key_of(other)
            .or_else(|| legacy_engine_acp_key(other))
            .with_context(|| format!("{other} is not an agent with an installable CLI"))?,
    };
    acp::install_command_for(key).with_context(|| {
        format!(
            "No one-click install for {} — install it from the agent's own docs, then re-detect.",
            acp::display_name_for(&acp::acp_engine_id(key))
        )
    })
}

/// Result of a one-click install: whether the command exited 0, plus its
/// combined stdout/stderr (surfaced to the user on failure so they can debug —
/// e.g. missing npm/node, or a permissions error).
#[derive(Debug, Clone, Serialize)]
pub struct InstallOutcome {
    pub success: bool,
    pub output: String,
}

/// Run an engine's install command in the user's home dir, with the login-shell
/// environment (so npm/node on PATH — including nvm/homebrew — are found).
pub async fn install(id: &str) -> Result<InstallOutcome> {
    let cmd = install_command(id)?;
    let env = shared::get_shell_env().await.clone();
    let home = shared::home_dir();

    // `sh -c` on Unix (handles the cursor `curl … | bash` pipe), `cmd /C` on
    // Windows (where there's no sh and npm is `npm.cmd`). Note the cursor
    // install command is Unix-only (needs bash); on Windows it will fail and
    // surface that to the user.
    let mut c = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd.exe");
        c.arg("/C").arg(cmd);
        c
    } else {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(cmd);
        c
    };
    if let Some(home) = &home {
        c.current_dir(home);
    }
    for (k, v) in &env {
        c.env(k, v);
    }
    log::info!("[install] {id}: running `{cmd}` in {:?}", home);
    let output = c.output().await.context("failed to run install command")?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let combined = if stdout.trim().is_empty() {
        stderr
    } else if stderr.trim().is_empty() {
        stdout
    } else {
        format!("{stdout}\n{stderr}")
    };
    let success = output.status.success();
    log::info!(
        "[install] {id}: success={success}, {} output bytes",
        combined.len()
    );
    if success {
        // The installer may have added a bin dir to the shell profile; drop
        // the cached (pre-install) login-shell PATH so the re-detection that
        // follows sees the new CLI instead of the 10 s-old negative.
        shared::invalidate_login_shell_path();
    }
    Ok(InstallOutcome {
        success,
        output: combined,
    })
}

/// Fetch available models for a given engine.
/// Returns a list of (model_id, display_label) pairs.
pub async fn list_models(engine_id: &str) -> Vec<(String, String)> {
    if let Some(config) = acp::agent_by_engine_id(engine_id) {
        return acp::list_models_for_agent(config, None).await;
    }
    match engine_id {
        "builtin" => builtin::list_models().await,
        _ => vec![],
    }
}

/// Per-conversation engine binding + the agent-side session id to resume.
#[derive(Debug, Clone)]
pub struct ConversationEngineState {
    pub engine_id: String,
    pub external_session_id: Option<String>,
    /// Per-conversation model override (empty = use engine's global config).
    pub model: Option<String>,
}

pub type ConversationEngineMap = Arc<Mutex<HashMap<String, ConversationEngineState>>>;

pub fn init_conversation_engine_map() -> ConversationEngineMap {
    Arc::new(Mutex::new(HashMap::new()))
}

pub async fn resolve_session_id(map: &ConversationEngineMap, conversation_id: &str) -> String {
    let guard = map.lock().await;
    guard
        .get(conversation_id)
        .and_then(|s| s.external_session_id.clone())
        .unwrap_or_else(|| conversation_id.to_string())
}

pub async fn remember_session_id(
    map: &ConversationEngineMap,
    conversation_id: &str,
    engine_id: &str,
    session_id: &str,
) {
    let mut guard = map.lock().await;
    let entry =
        guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| ConversationEngineState {
                engine_id: engine_id.to_string(),
                external_session_id: None,
                model: None,
            });
    entry.engine_id = engine_id.to_string();
    entry.external_session_id = Some(session_id.to_string());
}

/// Drop the stored external session binding so the next spawn starts a fresh
/// CLI session (used by "new session" / context reset).
pub async fn clear_session_id(map: &ConversationEngineMap, conversation_id: &str) {
    let mut guard = map.lock().await;
    if let Some(entry) = guard.get_mut(conversation_id) {
        entry.external_session_id = None;
    }
}

pub async fn bind_conversation_engine(
    map: &ConversationEngineMap,
    conversation_id: &str,
    engine_id: &str,
) {
    let mut guard = map.lock().await;
    guard
        .entry(conversation_id.to_string())
        .or_insert_with(|| ConversationEngineState {
            engine_id: engine_id.to_string(),
            external_session_id: None,
            model: None,
        })
        .engine_id = engine_id.to_string();
}

pub async fn conversation_engine_id(
    map: &ConversationEngineMap,
    conversation_id: &str,
) -> Option<String> {
    let guard = map.lock().await;
    guard.get(conversation_id).map(|s| s.engine_id.clone())
}

pub async fn set_conversation_model(
    map: &ConversationEngineMap,
    conversation_id: &str,
    model: Option<String>,
) {
    let mut guard = map.lock().await;
    if let Some(entry) = guard.get_mut(conversation_id) {
        entry.model = model;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real shape captured from codex 0.151.0 hitting OpenAI's region block:
    /// the CLI inlines the whole Cloudflare HTML page into the error message.
    const CODEX_403_BLOCK: &str = "unexpected status 403 Forbidden: 19ea\r\n<html>\n  <head>\n    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n    <style global>body{font-family:Arial,Helvetica,sans-serif}.container{align-items:center}</style>\n  </head>\n  <body></body>\n</html>, url: https://chatgpt.com/backend-api/codex/responses, cf-ray: a359135e4ad9cbac-LAX";

    #[test]
    fn classifies_cloudflare_403_as_region_blocked() {
        assert_eq!(
            classify_probe_error(CODEX_403_BLOCK),
            AuthState::RegionBlocked
        );
    }

    #[test]
    fn classifies_explicit_region_code_as_region_blocked() {
        let msg = "403 Forbidden: {\"error\":{\"code\":\"unsupported_country_region_territory\",\"message\":\"Country, region, or territory not supported\"}}";
        assert_eq!(classify_probe_error(msg), AuthState::RegionBlocked);
    }

    #[test]
    fn plain_403_still_means_auth() {
        // A short JSON 403 without block-page HTML is a credential problem.
        assert_eq!(
            classify_probe_error("403 Forbidden: invalid api key"),
            AuthState::NotAuthenticated
        );
    }

    #[test]
    fn summarize_strips_block_page_html() {
        let out = summarize_probe_error(CODEX_403_BLOCK);
        assert!(out.contains("403"), "keeps the status: {out}");
        assert!(out.contains("https://chatgpt.com"), "keeps the url: {out}");
        assert!(!out.contains("<html"), "drops the html soup: {out}");
        assert!(!out.contains("font-family"), "drops css: {out}");
    }

    #[test]
    fn summarize_keeps_plain_errors_verbatim() {
        assert_eq!(summarize_probe_error("plain failure"), "plain failure");
    }

    #[test]
    fn install_command_covers_every_registry_agent() {
        assert_eq!(
            install_command("acp/claude").unwrap(),
            "npm install -g @anthropic-ai/claude-code"
        );
        assert_eq!(
            install_command("acp/claude-acp").unwrap(),
            install_command("acp/claude").unwrap(),
            "the catalog id installs the same CLI as the built-in entry"
        );
        assert_eq!(
            install_command("acp/gemini").unwrap(),
            "npm install -g @google/gemini-cli"
        );
        // No known install method: a hard error, never a placeholder string
        // the UI could mistake for a runnable command.
        let err = install_command("acp/opencode").unwrap_err().to_string();
        assert!(err.contains("No one-click install"), "{err}");
        // Nothing to install: the in-process engine and unknown ids.
        assert!(install_command("builtin").is_err());
        assert!(install_command("nonsense").is_err());
    }

    /// A stored task or old conversation may still name the legacy id; it
    /// installs the same CLI as its ACP agent (same contract as `login`).
    #[test]
    fn install_command_resolves_legacy_native_ids() {
        for legacy in ["claude", "codex", "codebuddy", "cursor"] {
            assert_eq!(
                install_command(legacy).unwrap(),
                install_command(&acp::acp_engine_id(legacy)).unwrap(),
                "{legacy} must install the same CLI as acp/{legacy}"
            );
        }
    }

    /// Every former native engine id resolves to the ACP agent that now runs
    /// it — the ids persisted in old conversations, tasks and config keep
    /// working instead of turning into "unknown engine".
    #[test]
    fn legacy_native_ids_resolve_to_their_acp_agents() {
        for (legacy, key) in [
            ("claude", "claude"),
            ("codex", "codex"),
            ("codebuddy", "codebuddy"),
            ("cursor", "cursor"),
        ] {
            assert_eq!(legacy_engine_acp_key(legacy), Some(key));
            assert_eq!(
                normalize_engine_id(legacy).unwrap(),
                acp::acp_engine_id(key),
                "{legacy} must execute through acp/{key}"
            );
        }
        assert_eq!(legacy_engine_acp_key("builtin"), None);
        assert_eq!(
            legacy_engine_acp_key("gemini"),
            None,
            "never a native engine id"
        );
    }

    #[test]
    fn normalize_keeps_canonical_ids_and_rejects_unknown_ones() {
        assert_eq!(normalize_engine_id("builtin").unwrap(), "builtin");
        assert_eq!(normalize_engine_id("acp/gemini").unwrap(), "acp/gemini");
        // Idempotent: a canonical id maps to itself.
        assert_eq!(normalize_engine_id("acp/claude").unwrap(), "acp/claude");
        assert!(normalize_engine_id("nonsense").is_err());
        assert!(normalize_engine_id("acp/nope").is_err());
    }

    #[test]
    fn display_name_prefers_the_registry_label() {
        assert_eq!(engine_display_name("acp/gemini"), "Gemini");
        assert_eq!(engine_display_name("builtin"), "Pixie");
        assert_eq!(engine_display_name("nonsense"), "Unknown");
    }

    #[tokio::test]
    async fn builtin_login_error_names_pixie() {
        let err = login("builtin").await.unwrap_err().to_string();
        assert!(err.contains("Pixie"), "{err}");
        assert!(err.contains("ANTHROPIC_API_KEY"), "{err}");
    }
}
