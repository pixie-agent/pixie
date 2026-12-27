pub mod cli;
mod cli_server;
mod companion;
mod engine;
mod pty;
pub mod remote;
mod search;
mod summarizer;
mod updater_guard;

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use engine::acp::{AcpSession, AcpSessionMap, TurnOutcome, IDLE_TIMEOUT, MAX_SESSIONS};
use engine::builtin::{init_builtin_sessions, BuiltinSession, BuiltinSessionMap};
use engine::{
    bind_conversation_engine, check_all_engines, clear_session_id, conversation_engine_id,
    init_conversation_engine_map, normalize_engine_id, remember_session_id, resolve_session_id,
    set_conversation_model, ConversationEngineMap, EngineStatus, NormalizedEvent,
};
use pty::PtyMap;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tokio::sync::Mutex;

// ---------------------------------------------------------------------------
// Data types shared with the frontend
// ---------------------------------------------------------------------------

/// Frontend app settings + workspace/session state, persisted as `config.json`.
/// Each field is optional/defaults so older files (or partial writes) still load.
/// `engine_model_configs` carries per-engine env overrides (incl. API keys) as an
/// opaque JSON blob — the frontend owns that schema.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub ui_scale: Option<f64>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Rich-rendering contract: when on, every interactive prompt gets a fixed
    /// output-contract appendix asking the agent to emit a `pixie-html` fenced
    /// block for data-heavy answers; MessageBubble renders those blocks as
    /// sandboxed cards. Defaults to on — config.json written by older builds
    /// simply lacks the field and deserializes to the default.
    #[serde(default = "default_true")]
    pub rich_render: bool,
    #[serde(default)]
    pub default_engine: Option<String>,
    #[serde(default)]
    pub engine_model_configs: serde_json::Value,
    #[serde(default)]
    pub workspaces: Vec<serde_json::Value>,
    #[serde(default)]
    pub active_workspace_id: Option<String>,
    /// Engine ids that have previously passed a readiness probe (logged in +
    /// working). The frontend uses this to skip a billable ping on launch for
    /// returning users, and removes an id when a later probe fails.
    #[serde(default)]
    pub known_ready_engines: Vec<String>,
    /// Per-engine probe-failure backoff bookkeeping (engine id → `{ at, state }`).
    /// Frontend-owned schema; stored opaquely so it round-trips untouched.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub engine_probe_failures: serde_json::Value,
    /// Path to the Obsidian vault directory. If unset, conversation summaries
    /// are skipped silently (no fallback to a hidden data-dir folder).
    #[serde(default)]
    pub vault_path: Option<String>,
    /// User-customizable keyboard shortcuts (action id → combo string). The
    /// frontend owns the schema; stored opaquely so it round-trips untouched.
    #[serde(default)]
    pub keyboard_shortcuts: serde_json::Value,
    /// ACP (Agent Client Protocol) agent registry entries — launch configs for
    /// protocol-compatible agents. Deserialized into `engine::acp::AcpAgentConfig`.
    /// Backend-owned: only `save_acp_agents` ever writes `Some`. Omitted from
    /// serialization when absent so a stale `null` never round-trips.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_agents: Option<serde_json::Value>,
    /// 远程办公设置（TURN 中继覆盖 + 云端信令站点/服务密钥）。Frontend-owned
    /// schema（`{ turn_url, turn_user, turn_password, cloud_url, signal_key }`），
    /// 存为不透明 blob 原样 round-trip。`signal_key` 是派生凭据的本地秘密：
    /// 不进 git / 文档 / 日志。空字段 = 用内置默认（免费公共 TURN / 公网信令站点）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_office: Option<serde_json::Value>,
}

/// Serde default for `AppConfig::rich_render` — the feature ships enabled.
fn default_true() -> bool {
    true
}

/// One-time migration: every agent CLI launches through the ACP registry, so
/// per-engine env vars belong to each registry agent's launch config — not a
/// separate `engine_model_configs` map keyed by a (since removed) native
/// engine id. Move any stored overrides onto the matching registry
/// entry (registry `env` wins on conflict: it is the more specific source) and
/// drop the moved keys from the old map. `builtin` stays where it is: it is
/// the one engine that never spawns a child process, so it has no registry
/// entry to receive env vars.
///
/// When a native key has no user registry entry yet (most users never edited
/// the registry — the alias lives in the built-in list), one is cloned from
/// the built-in config and added to `agents`, so the env has somewhere to land
/// and round-trips through `config.json`.
///
/// Runs at startup before the registry is handed to `load_registry`, and
/// rewrites `config.json` only when something actually moved. Returns the
/// (possibly emptied) remaining engine_model_configs blob for the caller to
/// persist.
///
/// A value that is already present in the registry entry's `env` wins (it is
/// the more specific source); the dropped legacy value is logged by NAME —
/// these maps carry API keys, so values never reach the log.
fn migrate_engine_env_into_acp_registry(
    mut engine_configs: serde_json::Value,
    agents: &mut Vec<engine::acp::AcpAgentConfig>,
) -> serde_json::Value {
    let Some(obj) = engine_configs.as_object_mut() else {
        return engine_configs;
    };
    let mut moved_total: Vec<(String, String, usize)> = Vec::new();
    for (engine_id, cfg) in obj.iter_mut() {
        let Some(map) = cfg.as_object_mut() else {
            continue;
        };
        if map.is_empty() {
            continue;
        }
        let Some(key) = engine::legacy_engine_acp_key(engine_id) else {
            continue; // builtin / unknown: leave untouched
        };
        // Land on the existing user entry, or clone the built-in alias entry
        // so the migrated env has a persistent home.
        if !agents.iter().any(|a| a.key == key) {
            if let Some(builtin) = engine::acp::builtin_acp_agents()
                .into_iter()
                .find(|a| a.key == key)
            {
                agents.push(builtin);
            } else {
                continue; // no built-in alias either; keep as legacy fallback
            }
        }
        let Some(agent) = agents.iter_mut().find(|a| a.key == key) else {
            continue;
        };
        // Non-empty values are moved; empty ones ("unset") are just dropped.
        // Every key of an aliased engine is drained — the map has no role for
        // ACP-executed engines after migration.
        let mut count = 0usize;
        let mut kept_from_registry: Vec<&str> = Vec::new();
        for (k, v) in map.iter() {
            let val = v.as_str().unwrap_or_default();
            if val.is_empty() {
                continue;
            }
            if agent.env.contains_key(k) {
                kept_from_registry.push(k);
            } else {
                agent.env.insert(k.clone(), val.to_string());
                count += 1;
            }
        }
        if !kept_from_registry.is_empty() {
            log::warn!(
                "[migrate] engine_model_configs.{engine_id}: registry env already sets {} — kept the registry value, dropped the legacy one",
                kept_from_registry.join(", ")
            );
        }
        map.clear();
        moved_total.push((engine_id.clone(), agent.key.clone(), count));
    }
    for (engine_id, agent_key, count) in &moved_total {
        log::info!(
            "[migrate] moved {count} env var(s) from engine_model_configs.{engine_id} to ACP agent '{agent_key}'"
        );
    }
    engine_configs
}

/// The registry state `config.json` yields at startup, before any engine
/// command can run.
struct StartupRegistry {
    /// Entries to hand to `engine::acp::load_registry`.
    entries: Vec<engine::acp::AcpAgentConfig>,
    /// The rewritten config to persist — `Some` only when the env migration
    /// actually moved something.
    rewritten: Option<AppConfig>,
}

/// Parse the persisted ACP registry, run the legacy-env migration against it,
/// and decide whether `config.json` needs rewriting. Pure (no I/O), so the
/// edge cases are unit-testable.
///
/// A registry blob this build cannot parse is left exactly as it is: the
/// migration is skipped for that file rather than persisting a registry
/// rebuilt from the built-in list over the user's (partly recoverable) entries,
/// and the legacy env stays in `engine_model_configs` until the blob is fixed.
fn prepare_startup_registry(mut cfg: AppConfig) -> StartupRegistry {
    let raw = cfg.acp_agents.take();
    let mut entries = match raw
        .as_ref()
        .map(|v| serde_json::from_value::<Vec<engine::acp::AcpAgentConfig>>(v.clone()))
    {
        // No registry blob yet (first run): start from the built-in list, and
        // let the migration seed the persisted one.
        None => Vec::new(),
        Some(Ok(entries)) => entries,
        Some(Err(_)) => {
            log::warn!(
                "[setup] acp_agents in config.json is not a valid agent list; keeping the file as is and skipping the legacy env migration"
            );
            return StartupRegistry {
                entries: Vec::new(),
                rewritten: None,
            };
        }
    };
    let original = cfg.engine_model_configs.clone();
    cfg.engine_model_configs =
        migrate_engine_env_into_acp_registry(cfg.engine_model_configs, &mut entries);
    if cfg.engine_model_configs == original {
        return StartupRegistry {
            entries,
            rewritten: None,
        };
    }
    // The receiving agent entries changed too — persist them together with
    // the drained map so the moved env survives restarts. If that cannot be
    // serialized, write nothing: a config with the map drained but the env
    // not saved would lose the keys.
    match serde_json::to_value(&entries) {
        Ok(v) => {
            cfg.acp_agents = Some(v);
            StartupRegistry {
                entries,
                rewritten: Some(cfg),
            }
        }
        Err(e) => {
            log::warn!(
                "[migrate] failed to serialize migrated ACP agents ({e}); config left unchanged"
            );
            StartupRegistry {
                entries,
                rewritten: None,
            }
        }
    }
}

/// One line of `history.jsonl`: a conversation (full, with messages) and the
/// workspace path it belongs to. The conversation is an opaque JSON value so the
/// frontend stays the single source of truth for the message schema — including
/// its `engine` field, which the frontend maps from legacy native ids onto the
/// matching ACP agent as it loads (see `canonicalEngineId` in `src/types.ts`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub workspace_id: String,
    pub conversation: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatusResponse {
    pub id: String,
    pub display_name: String,
    pub available: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub auth_state: engine::AuthState,
    #[serde(default)]
    pub probe_error: Option<String>,
    #[serde(default)]
    pub probe_raw_output: Option<String>,
    /// One-click install command for the engine's CLI (absent when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_command: Option<String>,
    /// Command the user authenticates with after install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_command: Option<String>,
    /// Claude Code — the recommended agent, listed first.
    #[serde(default)]
    pub recommended: bool,
    /// Switched off by the owner in Settings (not "not installed").
    #[serde(default)]
    pub disabled: bool,
    /// `builtin` / `catalog` / `custom` — where the registry entry came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl From<EngineStatus> for EngineStatusResponse {
    fn from(s: EngineStatus) -> Self {
        Self {
            id: s.id,
            display_name: s.display_name,
            available: s.available,
            version: s.version,
            path: s.path,
            error: s.error,
            auth_state: s.auth_state,
            probe_error: s.probe_error,
            probe_raw_output: s.probe_raw_output,
            install_command: s.install_command,
            login_command: s.login_command,
            recommended: s.recommended,
            disabled: s.disabled,
            source: s.source,
        }
    }
}

/// Reply of `check_engines_available`: the whole engine grid plus the one
/// agent the "nothing installed yet" reminder should point at (`None` once
/// any ACP-capable CLI is installed). The reminder is decided in the backend
/// (`engine::acp::install_reminder_target`, unit-tested) so every surface
/// that shows it agrees.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnginesStatusResponse {
    pub engines: Vec<EngineStatusResponse>,
    pub install_reminder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationAuthor {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationTemplateRef {
    pub id: String,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationField {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(default)]
    pub required: Option<bool>,
    #[serde(default)]
    pub default: Option<serde_json::Value>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub preview: Option<bool>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationAction {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub workflow: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationManifest {
    #[serde(default)]
    pub schema_version: Option<String>,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<PixieApplicationAuthor>,
    #[serde(default)]
    pub template: Option<PixieApplicationTemplateRef>,
    pub entry: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub inputs: Vec<PixieApplicationField>,
    #[serde(default)]
    pub outputs: Vec<PixieApplicationField>,
    #[serde(default)]
    pub actions: Vec<PixieApplicationAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationSource {
    #[serde(rename = "type", alias = "sourceType")]
    pub source_type: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub linked: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<PixieApplicationAuthor>,
    #[serde(default)]
    pub template: Option<PixieApplicationTemplateRef>,
    pub entry: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub inputs: Vec<PixieApplicationField>,
    #[serde(default)]
    pub outputs: Vec<PixieApplicationField>,
    #[serde(default)]
    pub actions: Vec<PixieApplicationAction>,
    pub source: PixieApplicationSource,
    pub install_path: String,
    pub data_path: String,
    pub installed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationRegistry {
    #[serde(default)]
    pub apps: Vec<PixieApplicationEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PixieApplicationRunRecord {
    pub id: String,
    pub app_id: String,
    pub app_name: String,
    pub app_version: Option<String>,
    pub source_commit: Option<String>,
    pub action_id: String,
    pub engine: String,
    #[serde(default)]
    pub model: Option<String>,
    pub inputs: serde_json::Value,
    pub outputs: serde_json::Value,
    pub raw_result: String,
    pub status: String,
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseChunk {
    pub conversation_id: String,
    pub content: String,
    pub event_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseDone {
    pub conversation_id: String,
    pub full_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseSession {
    pub conversation_id: String,
    pub session_id: String,
}

/// The title the agent generated for its own session (`session_info_update`
/// carrying `title`, e.g. Claude Code's AI-written summary). The page adopts
/// it for the conversation unless the user renamed it by hand.
#[derive(Debug, Clone, Serialize)]
pub struct ResponseSessionTitle {
    pub conversation_id: String,
    pub title: String,
}

/// A loaded session's whole history, replayed by the agent on `session/load`
/// and emitted once before the first live turn starts. The page already has
/// the turns it sent itself; what it is missing are the turns typed into this
/// session's native CLI terminal, which exist only in the agent's transcript.
/// The page finds where its own history ends inside `turns` and appends the
/// rest. Emitted only when there is something to replay.
#[derive(Debug, Clone, Serialize)]
pub struct ResponseHistoryReplay {
    pub conversation_id: String,
    pub turns: Vec<engine::acp::ReplayedTurn>,
}

/// Live tool-use activity (a tool starting or its result arriving) for real-time progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseTool {
    pub conversation_id: String,
    pub tool_use_id: String,
    /// "start" when a tool is invoked, "update" for mid-execution partial
    /// output, "result" when its output arrives.
    pub kind: String,
    pub name: Option<String>,
    /// Raw tool `input` as a JSON string (present on "start").
    pub input: Option<String>,
    /// Tool result text (present on "result"); on "update" a REPLACEMENT
    /// snapshot of the partial output so far.
    pub content: Option<String>,
    pub is_error: bool,
}

/// Token / cost usage for a stage. `kind` = "turn" (per assistant message, accumulate for a
/// live total) or "final" (authoritative totals + cost/duration/turns from the result event).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseUsage {
    pub conversation_id: String,
    pub kind: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    /// Context occupancy snapshot ("turn" only; None on "final" run totals).
    pub context_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    pub num_turns: Option<u64>,
    pub model: Option<String>,
    pub stop_reason: Option<String>,
}

/// ACP ID-addressed compaction lifecycle transitions (`compaction_update`):
/// in_progress → completed/failed/cancelled, with the retained summary on
/// completion. Lets the UI show "compacting…" and an expandable summary at
/// the chat divider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseCompactStatus {
    pub conversation_id: String,
    /// "in_progress" | "completed" | "failed" | "cancelled"
    pub status: String,
    /// Post-compaction summary text the model retained (on "completed").
    pub summary: Option<String>,
    /// Error details (on "failed").
    pub error: Option<String>,
}

/// ACP plan update — the agent's execution plan, a complete entry list the
/// frontend replaces wholesale on every update (per the ACP spec).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsePlanEntry {
    pub content: String,
    /// "pending" | "in_progress" | "completed" (agents may send custom values).
    pub status: String,
    pub priority: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsePlan {
    pub conversation_id: String,
    pub entries: Vec<ResponsePlanEntry>,
}

/// ACP notice — a live, fire-and-forget user-facing message from the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseNotice {
    pub conversation_id: String,
    /// "info" | "warning" | "error"
    pub severity: String,
    pub title: String,
    pub description: Option<String>,
}

/// ACP subagents-RFD association patch for one child session (`subagent_update`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseSubagent {
    pub conversation_id: String,
    /// The child (subagent) session id.
    pub session_id: String,
    pub title: Option<String>,
    pub description: Option<String>,
    /// "running" | "requires_action" | "idle" | "unknown"
    pub state: Option<String>,
    /// stop_reason or error text carried by the state snapshot.
    pub state_detail: Option<String>,
}

/// A live event belonging to a child (subagent) session: its own streamed
/// text, thinking, or tool activity, rendered inside the subagent card.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseSubagentActivity {
    pub conversation_id: String,
    /// The child (subagent) session id.
    pub session_id: String,
    /// "text" (assistant message delta) | "thinking" | "tool".
    pub kind: String,
    /// Present on "text" / "thinking": the streamed delta.
    pub content: Option<String>,
    /// Present on "tool": the child's tool start/update/result.
    pub tool: Option<ResponseTool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseError {
    pub conversation_id: String,
    pub error: String,
}

/// Permission request from the agent (it wants to run a tool and needs user approval).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsePermissionRequest {
    pub conversation_id: String,
    /// Unique ID of the permission request (from the CLI).
    pub request_id: String,
    /// Tool name (e.g. "Bash", "Edit", "Write").
    pub tool_name: String,
    /// Tool input as a JSON value.
    pub input: serde_json::Value,
}

/// A chunk of the model's private reasoning (extended thinking) text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseThinkingText {
    pub conversation_id: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub path: Option<String>,
    pub name: Option<String>,
}

// ---------------------------------------------------------------------------
// Scheduled tasks
// ---------------------------------------------------------------------------

/// A user-chosen schedule preset. Tagged so the frontend can build the literal
/// `{ type: "daily_time", hour, minute }` shape directly (mirrors ClaudeStreamEvent).
/// Fields are authored in the user's LOCAL time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScheduleSpec {
    /// Daily at HH:MM (24h, local).
    DailyTime { hour: u32, minute: u32 },
    /// Every N minutes.
    EveryNMinutes { minutes: u32 },
    /// Every N hours.
    EveryNHours { hours: u32 },
    /// Weekdays (Mon–Fri) at HH:MM.
    WeekdaysTime { hour: u32, minute: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledTask {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// Workspace folder path (WorkspaceState.path). Used as the agent process CWD.
    pub workspace: String,
    pub prompt: String,
    pub schedule: ScheduleSpec,
    pub enabled: bool,
    /// Engine to use for this task. Defaults to "builtin".
    #[serde(default = "default_task_engine")]
    pub engine: String,
    /// Model override for the task's engine. None/empty = the engine's default
    /// model (ACP: the CLI's --model equivalent; builtin: the library default).
    #[serde(default)]
    pub model: Option<String>,
    /// ISO-8601 (UTC) of the run we are currently waiting for. None when disabled.
    #[serde(default)]
    pub next_run: Option<String>,
    /// ISO-8601 (UTC) of the last successful fire, for display.
    #[serde(default)]
    pub last_run: Option<String>,
}

/// A completed (or failed) scheduled-task execution, persisted as the durable
/// "full AI execution record". The Rust `Conversation` struct intentionally does
/// not carry messages, so the result needs its own home on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRunRecord {
    /// Same id as the conversation_id used to run the task.
    pub id: String,
    pub task_id: String,
    pub task_name: String,
    pub workspace: String,
    pub prompt: String,
    /// Final assistant text (empty on error).
    pub result: String,
    /// "ok" | "error"
    pub status: String,
    /// ISO-8601 (UTC)
    pub started_at: String,
    /// ISO-8601 (UTC)
    pub finished_at: String,
    /// Why the run failed. Absent for successful runs and for records written
    /// before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Bots
// ---------------------------------------------------------------------------

/// A digital human (`Bot` in code and on disk): a named, personified agent you
/// chat with — identity (name / avatar / persona / tone) plus an engine and a
/// workspace. A SEPARATE concept from `ScheduledTask` (a timed one-shot job
/// with no identity): digital humans are conversational entities, tasks are
/// scheduled work, and neither subsumes the other. The persona reaches the
/// engine via the `send_message` `persona` parameter (builtin: system prompt at
/// session creation; ACP: prefixed onto the first prompt of a fresh session).
///
/// `greeting`, `starters` and `tone` were added later and are optional: a
/// `bots.json` written before they existed still loads, and an unset value of
/// those three is never written back, so such a file stays byte-identical
/// after a round trip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bot {
    pub id: String,
    pub name: String,
    /// Optional avatar (an emoji or short glyph) shown in the sidebar, on the
    /// home cards and in the chat. Absent renders as an initial-letter avatar.
    #[serde(default)]
    pub avatar: Option<String>,
    /// Persona text — who this digital human is and how it replies. The
    /// frontend composes it with the tone rule into the prompt that is
    /// injected as the engine system prompt (builtin: at session creation;
    /// ACP: prefixed onto the first prompt of a fresh session).
    #[serde(default)]
    pub persona: String,
    /// Workspace folder path (WorkspaceState.path). Used as the agent process CWD.
    pub workspace: String,
    /// Engine to use. Defaults to "builtin"; may hold a legacy native id,
    /// normalized like ScheduledTask.engine.
    #[serde(default = "default_task_engine")]
    pub engine: String,
    /// ISO-8601 (UTC) creation timestamp.
    #[serde(default = "default_created_at")]
    pub created_at: String,
    /// Opening line shown while a conversation with this digital human is
    /// still empty. Presentation only: the frontend shows it and never sends
    /// it to the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub greeting: Option<String>,
    /// Suggested opening questions (at most a handful); clicking one sends it
    /// as the user's message. Presentation only, like `greeting`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starters: Option<Vec<String>>,
    /// Tone preset id. The frontend owns the ids and turns the one it knows
    /// into a rule in the prompt; anything else reads as "no tone".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
}

// ---------------------------------------------------------------------------
// Generic observability events (consumed by the companion observer)
// ---------------------------------------------------------------------------

/// Emitted by `send_message` once the engine/workspace are resolved — the one
/// moment a new interactive turn becomes observable from outside. Generic:
/// any listener may subscribe; the companion uses it to open an activity record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseTurnStarted {
    pub conversation_id: String,
    pub engine: String,
    /// Resolved workspace path ("" when none).
    pub workspace: String,
}

/// Emitted when a headless scheduled task starts executing. Generic
/// observability counterpart to the existing `task-run-complete`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseTaskRunStarted {
    pub conversation_id: String,
    pub task_id: String,
    pub task_name: String,
    pub workspace: String,
    pub engine: String,
}

/// Emitted when the user deliberately stops a turn (stop_generation). The
/// stop path finalizes SILENTLY toward the frontend (no agent-done /
/// agent-error — the UI already marked the message done when stop was
/// clicked), so this is the only signal an observer gets that the activity
/// is no longer running. The companion uses it to close the record as
/// Stopped instead of leaving it Running forever (white sprite bug).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseStopped {
    pub conversation_id: String,
}

// ---------------------------------------------------------------------------
// Loop tasks: iterative agent cycles with exit conditions
// ---------------------------------------------------------------------------

/// An exit condition for a loop task. When any condition is met, the loop
/// terminates. Conditions are checked after each iteration completes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LoopExitCondition {
    /// Stop after `max` iterations.
    MaxIterations { max: u32 },
    /// Stop when the agent output does NOT match this regex (i.e. errors are
    /// gone, the output is "clean").
    NoErrorPattern { pattern: String },
    /// Stop when the agent output matches this regex (i.e. a success signal
    /// appeared — "all tests pass", "build succeeded", etc.).
    SuccessPattern { pattern: String },
    /// Stop after `streak` consecutive iterations produce no change in output
    /// (convergence / "no new findings"). The loop feeds each iteration's result
    /// into the next prompt, so an unchanged output means the agent made no
    /// progress. `streak = 1` stops on the first repeat.
    OutputUnchanged { streak: u32 },
    /// Only stop when the user manually pauses or stops the loop.
    ManualOnly,
}

/// Current lifecycle state of a loop task.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopTaskStatus {
    /// Waiting to be triggered (manually or by schedule).
    Idle,
    /// Currently executing an iteration.
    Running,
    /// User paused; will not start the next iteration until resumed.
    Paused,
    /// An exit condition was met; the loop has finished.
    Completed,
    /// User aborted the loop; can be re-enabled and restarted.
    Aborted,
    /// An unrecoverable error occurred.
    Error,
}

/// A loop task: an iterative agent cycle that feeds each iteration's result
/// back as context for the next one, until an exit condition is satisfied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopTask {
    pub id: String,
    pub name: String,
    /// Workspace folder path (same as ScheduledTask.workspace).
    pub workspace: String,
    /// Agent engine id for the iterations (`builtin`, `acp/<key>`; tasks
    /// written before the native engines were removed may still carry
    /// `claude` etc., which resolve onto the matching ACP agent).
    pub engine: String,
    /// Prompt for the first iteration.
    pub initial_prompt: String,
    /// Template for subsequent iterations. Use `{{previous_result}}` as a
    /// placeholder that gets replaced with the last iteration's output.
    pub result_template: String,
    /// Exit conditions — the loop stops when ANY one is satisfied.
    pub exit_conditions: Vec<LoopExitCondition>,
    /// How many iterations have been completed so far (0 = not started).
    #[serde(default)]
    pub iteration: u32,
    /// Current lifecycle state.
    #[serde(default = "default_loop_status")]
    pub status: LoopTaskStatus,
    /// The raw text output of the most recent iteration (used to build the
    /// next iteration's prompt via result_template).
    #[serde(default)]
    pub last_result: Option<String>,
    /// Consecutive iterations whose (normalized) output matched the previous
    /// one — convergence tracking for `OutputUnchanged`. Reset to 0 on change.
    #[serde(default)]
    pub unchanged_streak: u32,
    /// Optional schedule. When set, the loop starts automatically when due.
    #[serde(default)]
    pub schedule: Option<ScheduleSpec>,
    /// ISO-8601 (UTC) of the next scheduled fire. None when disabled or unscheduled.
    #[serde(default)]
    pub next_run: Option<String>,
    /// ISO-8601 (UTC) of the last scheduled fire.
    #[serde(default)]
    pub last_run: Option<String>,
    #[serde(default = "default_loop_enabled")]
    pub enabled: bool,
    /// ISO-8601 (UTC) creation timestamp.
    #[serde(default = "default_created_at")]
    pub created_at: String,
    /// Human-readable reason explaining why the loop was aborted or completed.
    /// For aborted: describes who stopped it (user/system) and why.
    /// For completed: describes which exit condition was satisfied.
    #[serde(default)]
    pub completion_reason: Option<String>,
    /// Summary of changes made during the loop (extracted from tool use events).
    /// Populated when the loop completes successfully.
    #[serde(default)]
    pub changes_summary: Option<String>,
}

fn default_loop_status() -> LoopTaskStatus {
    LoopTaskStatus::Idle
}

fn default_loop_enabled() -> bool {
    true
}

fn default_created_at() -> String {
    Utc::now().to_rfc3339()
}

fn default_task_engine() -> String {
    "builtin".to_string()
}

/// Record of a single iteration within a loop cycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopIterationRecord {
    /// Same id as the conversation_id used for this iteration.
    pub id: String,
    pub loop_task_id: String,
    /// 1-based iteration number.
    pub iteration: u32,
    /// The actual prompt sent to the agent (after template substitution).
    pub prompt: String,
    /// Full agent output text.
    pub result: String,
    /// "ok" | "error"
    pub status: String,
    /// ISO-8601 (UTC)
    pub started_at: String,
    /// ISO-8601 (UTC)
    pub finished_at: String,
    /// Whether any exit condition was satisfied after this iteration.
    pub exit_met: bool,
    /// Snapshot of PROGRESS.md from the workspace (if it exists).
    #[serde(default)]
    pub progress_snapshot: Option<String>,
}

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

/// conversation_id → child pid, so stop_generation can kill the running agent
/// process without contending for the streaming task's lock.
type KillRegistry = Arc<Mutex<HashMap<String, u32>>>;
/// conversation_ids whose current agent turn was intentionally stopped (via
/// `stop_generation` or a session reset). Lets the streaming task tell a
/// deliberate stop apart from a crash: a stopped turn finalizes silently
/// instead of emitting an error and tearing down any session a follow-up
/// message just respawned.
type StoppedSet = Arc<Mutex<HashSet<String>>>;
/// conversation_id → cancel token of the builtin turn currently in flight.
/// `stop_generation` cancels through THIS map instead of taking the
/// `builtin_sessions` lock — that lock is held for the whole turn, so a
/// stop that waited on it would queue behind the very turn it means to
/// cancel (stop "did nothing" with several sessions running). The map
/// mirrors ACTIVE_LOOP_BUILTIN_CANCELS, which exists for the same reason.
type BuiltinCancelMap = Arc<StdMutex<HashMap<String, tokio_util::sync::CancellationToken>>>;

pub struct AppState {
    /// conversation_id → engine binding + the agent-side session id to resume.
    conversation_engines: ConversationEngineMap,
    /// User-selected workspace directory
    workspace: Arc<Mutex<Option<String>>>,
    /// PTY sessions
    pty_map: PtyMap,
    /// Running agent child pids, for immediate stop without lock contention
    kill_registry: KillRegistry,
    /// Live ACP (Agent Client Protocol) sessions — one per conversation.
    acp_sessions: AcpSessionMap,
    /// Builtin engine sessions (in-process agent loop)
    builtin_sessions: BuiltinSessionMap,
    /// Conversations whose current ACP turn was deliberately stopped.
    stopped_convs: StoppedSet,
    /// In-flight builtin turn cancel tokens (see BuiltinCancelMap).
    builtin_cancels: BuiltinCancelMap,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// A Claude skill discovered on disk (user- or project-level), surfaced so the
/// input bar can offer a `/skill-name` picker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillEntry {
    /// Slash-invocable name, e.g. "skill-creator".
    pub name: String,
    /// One-line description (from SKILL.md frontmatter, or derived from the body).
    pub description: String,
    /// "user" (from ~/.claude) or "project" (from <workspace>/.claude).
    pub source: String,
    /// What gets inserted into the textarea, e.g. "/skill-creator ".
    pub invocation: String,
}

// ---------------------------------------------------------------------------
// Agent event emission (engine-agnostic)
// ---------------------------------------------------------------------------

const MAX_TOOL_RESULT_CHARS: usize = engine::MAX_TOOL_RESULT_CHARS;

fn truncate_for_ui(text: &str, max: usize) -> String {
    engine::truncate_text(text, max)
}

/// Poll client-managed ACP terminals and stream new output into the
/// conversation as tool `Update` snapshots so long-running commands show live
/// output in their tool card. Spawned for the duration of a turn; abort it
/// when the turn ends (background terminals keep buffering — the agent reads
/// them back via `terminal/output`, which any later turn answers).
fn spawn_acp_terminal_pump(
    app: AppHandle,
    conversation_id: String,
    terminals: engine::acp::AcpTerminalMap,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Bytes already emitted per terminal id. An Update's content is a
        // REPLACEMENT snapshot, so the full visible tail is re-sent — but only
        // when the buffer grew.
        let mut emitted: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let snapshot: Vec<(String, engine::acp::AcpTerminal)> = terminals
                .lock()
                .map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            for (id, term) in snapshot {
                let links = term.links.lock().map(|l| l.clone()).unwrap_or_default();
                // No linked tool card yet — don't advance the watermark, so
                // the full snapshot emits once a link appears.
                if links.is_empty() {
                    continue;
                }
                let len = term.output.lock().map(|b| b.len()).unwrap_or(0);
                let prev = emitted.entry(id).or_insert(0);
                if len == *prev {
                    continue;
                }
                *prev = len;
                let snap = engine::acp::terminal_snapshot(&term, MAX_TOOL_RESULT_CHARS);
                if snap.is_empty() {
                    continue;
                }
                for link in links {
                    let evt = if let Some(child) = &link.child_session {
                        NormalizedEvent::SubagentChildEvent {
                            session_id: child.clone(),
                            event: Box::new(NormalizedEvent::Tool(engine::ToolEvent {
                                id: link.tool_call_id.clone(),
                                kind: engine::ToolEventKind::Update {
                                    content: snap.clone(),
                                },
                            })),
                        }
                    } else {
                        NormalizedEvent::Tool(engine::ToolEvent {
                            id: link.tool_call_id.clone(),
                            kind: engine::ToolEventKind::Update {
                                content: snap.clone(),
                            },
                        })
                    };
                    emit_agent_events(&app, &conversation_id, &[evt]);
                }
            }
        }
    })
}

fn usage_is_empty(u: &engine::UsageInfo) -> bool {
    u.input_tokens == 0
        && u.output_tokens == 0
        && u.cache_read_tokens == 0
        && u.cache_creation_tokens == 0
        && u.cost_usd.is_none()
        && u.duration_ms.is_none()
        && u.num_turns.is_none()
        // ACP `usage_update` carries occupancy via context_tokens (+ the
        // __ctx__ window hint in the model slot) with all counters at 0 —
        // that is real signal, not an empty event.
        && u.context_tokens.is_none()
}

fn emit_agent_events(app: &AppHandle, conversation_id: &str, events: &[NormalizedEvent]) {
    emit_agent_events_for(app, conversation_id, events, None);
}

/// `agent-error` for a failed ACP turn, with the agent's identity attached
/// when the failure means something the user can act on. `reason` is
/// `"not_authenticated"` when the agent's own message is auth-shaped (the
/// same best-effort classifier the readiness probe uses), so the frontend says
/// "not logged in" and offers the login action instead of a generic crash.
/// Pure: the message and the agent's guidance decide everything.
fn turn_error_payload(
    conversation_id: &str,
    message: &str,
    agent: Option<&engine::acp::AcpAgentConfig>,
) -> AcpStartError {
    let login = engine::classify_probe_error(message) == engine::AuthState::NotAuthenticated;
    match agent {
        Some(config) if login => AcpStartError {
            conversation_id: conversation_id.to_string(),
            error: message.to_string(),
            reason: Some(NOT_AUTHENTICATED),
            agent: Some(config.display_name().to_string()),
            install_command: None,
            login_command: engine::acp::login_command_for(&config.key).map(str::to_string),
        },
        _ => AcpStartError {
            conversation_id: conversation_id.to_string(),
            error: message.to_string(),
            reason: None,
            agent: None,
            install_command: None,
            login_command: None,
        },
    }
}

/// [`emit_agent_events`] for a turn run by `agent` (None for the builtin
/// engine and headless paths): its error events carry what the frontend needs
/// to tell a login problem from a crash.
fn emit_agent_events_for(
    app: &AppHandle,
    conversation_id: &str,
    events: &[NormalizedEvent],
    agent: Option<&engine::acp::AcpAgentConfig>,
) {
    for evt in events {
        if let Some(text) = evt.streaming_text() {
            let event_type = evt
                .streaming_text_event_type()
                .unwrap_or("delta")
                .to_string();
            let _ = app.emit(
                "agent-response",
                ResponseChunk {
                    conversation_id: conversation_id.to_string(),
                    content: text,
                    event_type,
                },
            );
        }

        if let NormalizedEvent::SessionEstablished { session_id } = evt {
            let _ = app.emit(
                "agent-session",
                ResponseSession {
                    conversation_id: conversation_id.to_string(),
                    session_id: session_id.clone(),
                },
            );
        }

        if let NormalizedEvent::SessionTitle { title } = evt {
            let _ = app.emit(
                "agent-session-title",
                ResponseSessionTitle {
                    conversation_id: conversation_id.to_string(),
                    title: title.clone(),
                },
            );
        }

        if let Some(thinking) = evt.streaming_thinking() {
            let _ = app.emit(
                "agent-thinking-text",
                ResponseThinkingText {
                    conversation_id: conversation_id.to_string(),
                    content: thinking,
                },
            );
        }

        if let Some(te) = evt.tool_event() {
            let (kind, name, input, content, is_error) = match &te.kind {
                engine::ToolEventKind::Start { name, input } => {
                    ("start", name.clone(), input.clone(), None, false)
                }
                engine::ToolEventKind::Update { content } => (
                    "update",
                    None,
                    None,
                    Some(truncate_for_ui(content, MAX_TOOL_RESULT_CHARS)),
                    false,
                ),
                engine::ToolEventKind::Result { content, is_error } => {
                    let truncated = content
                        .as_ref()
                        .map(|c| truncate_for_ui(c, MAX_TOOL_RESULT_CHARS));
                    ("result", None, None, truncated, *is_error)
                }
            };
            let _ = app.emit(
                "agent-tool",
                ResponseTool {
                    conversation_id: conversation_id.to_string(),
                    tool_use_id: te.id.clone(),
                    kind: kind.to_string(),
                    name,
                    input,
                    content,
                    is_error,
                },
            );
        }

        if let Some(u) = evt.usage() {
            if u.kind == "turn" && usage_is_empty(u) {
                continue;
            }
            let _ = app.emit(
                "agent-usage",
                ResponseUsage {
                    conversation_id: conversation_id.to_string(),
                    kind: u.kind.to_string(),
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    cache_read_tokens: u.cache_read_tokens,
                    cache_creation_tokens: u.cache_creation_tokens,
                    context_tokens: u.context_tokens,
                    cost_usd: u.cost_usd,
                    duration_ms: u.duration_ms,
                    num_turns: u.num_turns,
                    model: u.model.clone(),
                    stop_reason: u.stop_reason.clone(),
                },
            );
        }

        if let NormalizedEvent::CompactionStatus {
            status,
            summary,
            error,
        } = evt
        {
            let _ = app.emit(
                "agent-compact-status",
                ResponseCompactStatus {
                    conversation_id: conversation_id.to_string(),
                    status: status.clone(),
                    summary: summary.clone(),
                    error: error.clone(),
                },
            );
        }

        if let NormalizedEvent::PlanUpdate { entries } = evt {
            let _ = app.emit(
                "agent-plan",
                ResponsePlan {
                    conversation_id: conversation_id.to_string(),
                    entries: entries
                        .iter()
                        .map(|e| ResponsePlanEntry {
                            content: e.content.clone(),
                            status: e.status.clone(),
                            priority: e.priority.clone(),
                        })
                        .collect(),
                },
            );
        }

        if let NormalizedEvent::Notice {
            severity,
            title,
            description,
        } = evt
        {
            let _ = app.emit(
                "agent-notice",
                ResponseNotice {
                    conversation_id: conversation_id.to_string(),
                    severity: severity.clone(),
                    title: title.clone(),
                    description: description.clone(),
                },
            );
        }

        if let NormalizedEvent::SubagentUpdate {
            session_id,
            title,
            description,
            state,
            state_detail,
        } = evt
        {
            let _ = app.emit(
                "agent-subagent",
                ResponseSubagent {
                    conversation_id: conversation_id.to_string(),
                    session_id: session_id.clone(),
                    title: title.clone(),
                    description: description.clone(),
                    state: state.clone(),
                    state_detail: state_detail.clone(),
                },
            );
        }

        // Child (subagent) session events: unwrap and emit as subagent
        // activity. Only text/thinking/tool kinds are meaningful in the card.
        if let NormalizedEvent::SubagentChildEvent { session_id, event } = evt {
            match event.as_ref() {
                NormalizedEvent::TextDelta { text, .. } => {
                    let _ = app.emit(
                        "agent-subagent-activity",
                        ResponseSubagentActivity {
                            conversation_id: conversation_id.to_string(),
                            session_id: session_id.clone(),
                            kind: "text".into(),
                            content: Some(text.clone()),
                            tool: None,
                        },
                    );
                }
                NormalizedEvent::ThinkingText { content } => {
                    let _ = app.emit(
                        "agent-subagent-activity",
                        ResponseSubagentActivity {
                            conversation_id: conversation_id.to_string(),
                            session_id: session_id.clone(),
                            kind: "thinking".into(),
                            content: Some(content.clone()),
                            tool: None,
                        },
                    );
                }
                NormalizedEvent::Tool(te) => {
                    let (kind, name, input, content, is_error) = match &te.kind {
                        engine::ToolEventKind::Start { name, input } => {
                            ("start", name.clone(), input.clone(), None, false)
                        }
                        engine::ToolEventKind::Update { content } => (
                            "update",
                            None,
                            None,
                            Some(truncate_for_ui(content, MAX_TOOL_RESULT_CHARS)),
                            false,
                        ),
                        engine::ToolEventKind::Result { content, is_error } => (
                            "result",
                            None,
                            None,
                            content
                                .as_ref()
                                .map(|c| truncate_for_ui(c, MAX_TOOL_RESULT_CHARS)),
                            *is_error,
                        ),
                    };
                    let _ = app.emit(
                        "agent-subagent-activity",
                        ResponseSubagentActivity {
                            conversation_id: conversation_id.to_string(),
                            session_id: session_id.clone(),
                            kind: "tool".into(),
                            content: None,
                            tool: Some(ResponseTool {
                                conversation_id: conversation_id.to_string(),
                                tool_use_id: te.id.clone(),
                                kind: kind.to_string(),
                                name,
                                input,
                                content,
                                is_error,
                            }),
                        },
                    );
                }
                _ => {}
            }
        }

        if let NormalizedEvent::Error { message } = evt {
            // Same wire shape as every other `agent-error` payload (the extra
            // keys are skipped when absent).
            let _ = app.emit(
                "agent-error",
                turn_error_payload(conversation_id, message, agent),
            );
        }

        if let NormalizedEvent::PermissionRequest {
            id,
            tool_name,
            input,
        } = evt
        {
            let _ = app.emit(
                "agent-permission-request",
                ResponsePermissionRequest {
                    conversation_id: conversation_id.to_string(),
                    request_id: id.clone(),
                    tool_name: tool_name.clone(),
                    input: input.clone(),
                },
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// The output contract appended to interactive prompts when `rich_render` is
/// on. Written in English deliberately: instruction-following for the agent
/// CLIs is steadier in English, and the contract is consumed by the agent —
/// never shown to the user. MessageBubble renders the resulting `pixie-html`
/// blocks as sandboxed cards; see `RichCard.tsx` for the render side.
const RENDERING_CONTRACT: &str = "[Output rendering contract]\n\
After your normal answer: when the reply contains data, comparisons, trends, rankings or step-by-step results, additionally emit ONE fenced code block labeled `pixie-html` containing a self-contained HTML fragment that renders that data as a compact visual card. Rules: inline CSS/JS only, no external resources, view-only interactivity (no side effects), do not repeat the full answer text inside the block. When there is nothing data-like to render, do not emit the block.";

/// Whether the rendering contract should be appended this turn. Read fresh
/// from `config.json` per turn: the file is small, and the frontend may flip
/// the setting between turns via `save_app_config`. Any read/parse failure
/// falls back to the feature default (enabled).
fn rich_render_enabled(app: &AppHandle) -> bool {
    match read_local_data_file_if_exists(app, APP_CONFIG_FILE, "config") {
        Ok(Some(content)) => serde_json::from_str::<AppConfig>(&content)
            .map(|c| c.rich_render)
            .unwrap_or(true),
        _ => true,
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri command: params + app/state boilerplate
async fn send_message(
    message: String,
    conversation_id: String,
    engine: Option<String>,
    is_continue: Option<bool>,
    model: Option<String>,
    session_id: Option<String>,
    persona: Option<String>,
    images: Option<Vec<String>>,
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let is_continue = is_continue.unwrap_or(false);
    // Legacy native ids (`claude`, …) from data written before every agent
    // moved to ACP resolve onto their ACP agent; the binding and the exec id
    // are the same canonical id.
    let engine_id = match engine.as_deref() {
        Some(e) => normalize_engine_id(e).map_err(|e| e.to_string())?,
        None => match conversation_engine_id(&state.conversation_engines, &conversation_id).await {
            Some(existing) => normalize_engine_id(&existing).map_err(|e| e.to_string())?,
            None => "builtin",
        },
    };

    bind_conversation_engine(&state.conversation_engines, &conversation_id, engine_id).await;
    if let Some(session_id) = session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        remember_session_id(
            &state.conversation_engines,
            &conversation_id,
            engine_id,
            session_id,
        )
        .await;
    }

    set_conversation_model(&state.conversation_engines, &conversation_id, model.clone()).await;

    log::info!(
        "[send_message] start: conv_id={}, engine={}, is_continue={}, model={:?}, msg_len={}",
        conversation_id,
        engine_id,
        is_continue,
        model,
        message.len()
    );

    let workspace = match state.workspace.lock().await.clone() {
        Some(path) => Some(
            ensure_directory_no_symlink(Path::new(&path), "Workspace")?
                .to_string_lossy()
                .to_string(),
        ),
        None => None,
    };

    // Generic observability: a new interactive turn is starting on a resolved
    // engine/workspace. (The companion subscribes to this.)
    let _ = app.emit(
        "agent-turn-started",
        ResponseTurnStarted {
            conversation_id: conversation_id.clone(),
            engine: engine_id.to_string(),
            workspace: workspace.clone().unwrap_or_default(),
        },
    );
    // Absolute paths of image attachments, sent as native image content blocks.
    let images_owned = images.unwrap_or_default();

    // Rendering contract: appended here — AFTER the persisted history was
    // written by the frontend and after the length log above — so the stored
    // user message stays exactly what the user typed and only the prompt the
    // agent sees carries the contract. Both engine paths below clone `prompt`.
    let prompt = if rich_render_enabled(&app) && !message.trim().is_empty() {
        format!("{}\n\n{}", message, RENDERING_CONTRACT)
    } else {
        message
    };

    // --- Builtin engine path (in-process agent loop) ---
    if engine_id == "builtin" {
        let builtin_sessions = state.builtin_sessions.clone();
        let builtin_cancels = state.builtin_cancels.clone();
        let app_handle = app.clone();
        let conv_id = conversation_id.clone();
        let message_owned = prompt.clone();
        let images_for_builtin = images_owned.clone();
        let workspace_owned = workspace.clone();
        let model_owned = model.clone();
        let persona_owned = persona.clone();

        tokio::spawn(async move {
            // Cancel token for THIS turn, registered in the shared map BEFORE
            // the sessions lock is taken: stop_generation cancels through this
            // map and must never queue behind the turn it means to cancel.
            let cancel_token = tokio_util::sync::CancellationToken::new();
            if let Ok(mut cancels) = builtin_cancels.lock() {
                cancels.insert(conv_id.clone(), cancel_token.clone());
            }

            // Get or create a builtin session
            let mut sessions = builtin_sessions.lock().await;
            let needs_create = !sessions.contains_key(&conv_id);
            if needs_create {
                let api_key = engine::builtin::get_api_key();
                if api_key.is_empty() {
                    if let Ok(mut cancels) = builtin_cancels.lock() {
                        cancels.remove(&conv_id);
                    }
                    let _ = app_handle.emit(
                        "agent-error",
                        ResponseError {
                            conversation_id: conv_id.clone(),
                            error: engine::builtin::NO_API_KEY_ERROR.to_string(),
                        },
                    );
                    return;
                }
                let base_url = engine::builtin::get_base_url();
                let cwd = workspace_owned.as_deref().unwrap_or(".");
                let session = BuiltinSession::new(
                    &conv_id,
                    model_owned.as_deref(),
                    // Bot persona / global system prompt (the frontend sends it
                    // on the first turn); consumed only at session creation.
                    persona_owned
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| !p.is_empty()),
                    cwd,
                    &api_key,
                    base_url.as_deref(),
                );
                sessions.insert(conv_id.clone(), session);
            }

            // Run the turn, emitting each event to the frontend IN REAL TIME via
            // the closure (not buffered in a channel) — so streaming deltas
            // appear as they arrive. The session lock is held for the turn —
            // this SERIALIZES builtin conversations, but the cancel map above
            // keeps stop immediate regardless.
            let result = {
                let session = sessions.get_mut(&conv_id).unwrap();
                let app_h = app_handle.clone();
                let conv_c = conv_id.clone();
                session
                    .run_turn_with_cancel_token(
                        &message_owned,
                        &images_for_builtin,
                        cancel_token.clone(),
                        |evt| {
                            emit_agent_events(&app_h, &conv_c, &[evt]);
                        },
                    )
                    .await
            };

            // Release the session lock.
            drop(sessions);

            let was_cancelled = cancel_token.is_cancelled();
            if let Ok(mut cancels) = builtin_cancels.lock() {
                cancels.remove(&conv_id);
            }

            match result {
                Ok((final_text, had_error)) => {
                    log::info!(
                        "[send_message] builtin done, total_len={}, had_error={}, cancelled={}",
                        final_text.len(),
                        had_error,
                        was_cancelled
                    );
                    if had_error || was_cancelled {
                        if was_cancelled {
                            let _ = app_handle.emit(
                                "agent-stopped",
                                ResponseStopped {
                                    conversation_id: conv_id.clone(),
                                },
                            );
                        }
                    } else {
                        let _ = app_handle.emit(
                            "agent-done",
                            ResponseDone {
                                conversation_id: conv_id.clone(),
                                full_text: final_text,
                            },
                        );
                    }
                }
                Err(e) => {
                    log::error!("[send_message] builtin error: {}", e);
                    let _ = app_handle.emit(
                        "agent-error",
                        ResponseError {
                            conversation_id: conv_id.clone(),
                            error: e.to_string(),
                        },
                    );
                }
            }
        });

        return Ok(());
    }

    // --- ACP (Agent Client Protocol) registry agents ---
    // Zed-style: one generic persistent-session path drives every registry
    // agent (launch config in the ACP registry, protocol handled by acp.rs).
    // Registry agents run through the ACP protocol.
    if engine::acp::is_acp_engine_id(engine_id) {
        let acp_sessions = state.acp_sessions.clone();
        let kill_registry = state.kill_registry.clone();
        let conversation_engines = state.conversation_engines.clone();
        let app_handle = app.clone();
        let conv_id = conversation_id.clone();
        let engine_id_owned = engine_id.to_string();
        // ACP has no system-prompt field in session/new, so a bot persona (or
        // the global prompt) is prefixed onto the prompt the agent sees — the
        // frontend sends it only on the first turn of a fresh session.
        let message_owned = with_persona_prefix(
            persona.as_deref().map(str::trim).filter(|p| !p.is_empty()),
            prompt,
        );
        let workspace_owned = workspace.clone();
        // The conversation's persisted model choice becomes the session's
        // initial config option (UNSTABLE initial-session configOptions) —
        // selecting a model behaves exactly like the CLI's --model flag. An
        // agent that doesn't know the id/value ignores it per spec.
        let initial_model_options: Vec<(String, serde_json::Value)> = model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| {
                vec![(
                    "model".to_string(),
                    serde_json::Value::String(m.to_string()),
                )]
            })
            .unwrap_or_default();

        tokio::spawn(async move {
            let mut sessions = acp_sessions.lock().await;

            // Reuse the live session, or spawn a fresh one. The ACP session id
            // is created by the agent on first `session/new`; later turns reuse
            // the same live process (no load needed). A resume (`is_continue`)
            // connects to a PREVIOUSLY remembered agent-side id instead.
            let needs_spawn = match sessions.get_mut(&conv_id) {
                Some(session) => {
                    if session.is_alive() {
                        log::info!("[send_message] reusing ACP session for {}", conv_id);
                        false
                    } else {
                        log::info!("[send_message] ACP session dead, will respawn");
                        sessions.remove(&conv_id);
                        true
                    }
                }
                None => true,
            };

            let prompt_id;
            // History the agent replayed while (re)connecting — see the spawn
            // branch below. Empty on a reused live session (it already streamed
            // everything) and on a fresh session/new.
            let mut replayed: Vec<engine::acp::ReplayedTurn> = Vec::new();
            if needs_spawn {
                let config = match engine::acp::agent_by_engine_id(&engine_id_owned) {
                    Some(c) => c,
                    None => {
                        let _ = app_handle.emit(
                            "agent-error",
                            ResponseError {
                                conversation_id: conv_id.clone(),
                                error: format!("Unknown ACP agent: {engine_id_owned}"),
                            },
                        );
                        return;
                    }
                };
                match AcpSession::spawn(config.clone(), workspace_owned.as_deref()).await {
                    Ok(mut session) => {
                        // resume: load the remembered agent-side session id.
                        // An empty id means "nothing usable" — resolve_session_id
                        // falls back to the conversation id, which is NOT an
                        // agent-side ACP id, so never feed that to session/load.
                        let resume_id = if is_continue {
                            let remembered =
                                resolve_session_id(&conversation_engines, &conv_id).await;
                            (remembered != conv_id).then_some(remembered)
                        } else {
                            None
                        };
                        let mut setup_result = session
                            .ensure_session(
                                workspace_owned.as_deref(),
                                resume_id.as_deref(),
                                &initial_model_options,
                            )
                            .await;
                        // Legacy-format session id (a conversation created
                        // before the ACP unification carries a stream-json
                        // transcript id the ACP agent can't load): fall back to
                        // a fresh session/new so the turn still proceeds.
                        if setup_result.is_err() && resume_id.is_some() {
                            log::warn!(
                                "[send_message] ACP session/load failed for {conv_id}; retrying with a fresh session"
                            );
                            session.acp_session_id = None;
                            setup_result = session
                                .ensure_session(
                                    workspace_owned.as_deref(),
                                    None,
                                    &initial_model_options,
                                )
                                .await;
                        }
                        // History the agent replayed on `session/load` (empty on
                        // `session/new`). The fallback above already replaced it
                        // with the fresh session's — nothing — so this is never
                        // an abandoned load's turns.
                        replayed = match setup_result {
                            Ok(replayed) => replayed,
                            Err(e) => {
                                let diagnosis = session.stderr_tail();
                                log::error!(
                                    "[send_message] ACP session setup failed: {} ({})",
                                    e,
                                    diagnosis
                                );
                                emit_acp_start_error(
                                    &app_handle,
                                    &conv_id,
                                    &config,
                                    format!("Failed to establish ACP session: {e}. {diagnosis}"),
                                )
                                .await;
                                return;
                            }
                        };
                        if let Err(e) = session.send_message(&message_owned, &images_owned).await {
                            log::error!("[send_message] ACP prompt send failed: {}", e);
                            let _ = app_handle.emit(
                                "agent-error",
                                ResponseError {
                                    conversation_id: conv_id.clone(),
                                    error: format!("Failed to send message: {e}"),
                                },
                            );
                            return;
                        }
                        if let Some(pid) = session.pid() {
                            log::info!("[send_message] ACP pid {} for conv {}", pid, conv_id);
                            kill_registry.lock().await.insert(conv_id.clone(), pid);
                        }
                        if let Some(sid) = session.acp_session_id.clone() {
                            // Remembered under the BOUND id so the stored key
                            // matches what resolve_session_id looks up.
                            remember_session_id(
                                &conversation_engines,
                                &conv_id,
                                &engine_id_owned,
                                &sid,
                            )
                            .await;
                        }
                        prompt_id = session.last_prompt_id();
                        sessions.insert(conv_id.clone(), session);
                    }
                    Err(e) => {
                        log::error!("[send_message] ACP spawn failed: {}", e);
                        emit_acp_start_error(
                            &app_handle,
                            &conv_id,
                            &config,
                            format!("Failed to start {engine_id_owned}: {e}"),
                        )
                        .await;
                        return;
                    }
                }
            } else {
                // Reused session: send the message through the live one.
                let session = sessions.get_mut(&conv_id).expect("checked above");
                if let Err(e) = session.send_message(&message_owned, &images_owned).await {
                    log::error!("[send_message] ACP prompt send failed on reuse: {}", e);
                    let _ = app_handle.emit(
                        "agent-error",
                        ResponseError {
                            conversation_id: conv_id.clone(),
                            error: format!("Failed to send message: {e}"),
                        },
                    );
                    return;
                }
                prompt_id = session.last_prompt_id();
            }

            let turn_ctx = sessions.get(&conv_id).map(|s| s.turn_ctx()).unwrap();
            let activity = sessions.get(&conv_id).map(|s| s.activity()).unwrap();
            drop(sessions);

            // Hand the page the turns that happened in the native CLI terminal
            // since it last spoke to this session — before the live stream
            // begins, so they land above the turn that is about to stream.
            if !replayed.is_empty() {
                log::info!(
                    "[send_message] {conv_id}: session replayed {} turn(s)",
                    replayed.len()
                );
                let _ = app_handle.emit(
                    "agent-history-replay",
                    ResponseHistoryReplay {
                        conversation_id: conv_id.clone(),
                        turns: replayed,
                    },
                );
            }

            // Stream client-managed terminal output (live Bash) into the tool
            // cards while the turn runs.
            let terminal_pump = spawn_acp_terminal_pump(
                app_handle.clone(),
                conv_id.clone(),
                engine::acp::AcpTerminalMap::clone(&turn_ctx.terminals),
            );

            let engines_after = conversation_engines.clone();
            let conv_id_after = conv_id.clone();
            let engine_for_stream = engine_id_owned.clone();
            // Identifies the agent on a failed turn (login guidance).
            let agent_for_stream = engine::acp::agent_by_engine_id(&engine_for_stream);

            // Clear any "stopped" marker left over from a PRIOR turn.
            {
                let stopped = state_stopped_ref(&app_handle);
                stopped.lock().await.remove(&conv_id);
            }

            let stopped_set = state_stopped_ref(&app_handle);
            let stopped_for_read = stopped_set.clone();
            let conv_for_stop = conv_id.clone();
            let got_output = Arc::new(std::sync::atomic::AtomicBool::new(false));

            // Build a temporary read-only view for read_acp_turn: it needs
            // stdout + pending map, not the whole session (which is owned by
            // the sessions map we just released).
            let read_result = {
                let session_ref = turn_ctx;
                let app_inner = app_handle.clone();
                let conv_inner = conv_id.clone();
                let engines_inner = engines_after.clone();
                let eng_inner = engine_for_stream.clone();
                let got = Arc::clone(&got_output);
                let outcome = engine::acp::read_acp_turn(
                    &session_ref,
                    prompt_id,
                    |events: &[NormalizedEvent]| {
                        got.store(true, std::sync::atomic::Ordering::Relaxed);
                        for evt in events {
                            if let Some(sid) = evt.session_id() {
                                let engines = engines_inner.clone();
                                let conv = conv_inner.clone();
                                let eng = eng_inner.clone();
                                tokio::spawn(async move {
                                    remember_session_id(&engines, &conv, &eng, &sid).await;
                                });
                            }
                        }
                        emit_agent_events_for(
                            &app_inner,
                            &conv_inner,
                            events,
                            agent_for_stream.as_ref(),
                        );
                    },
                    move || {
                        stopped_for_read
                            .try_lock()
                            .map(|g| g.contains(&conv_for_stop))
                            .unwrap_or(false)
                    },
                    move || {
                        if let Ok(mut t) = activity.lock() {
                            *t = std::time::Instant::now();
                        }
                    },
                )
                .await;
                outcome
            };
            terminal_pump.abort();

            kill_registry.lock().await.remove(&conv_id_after);

            match read_result {
                TurnOutcome::Done(full_text) => {
                    log::info!("[send_message] ACP done, total_len={}", full_text.len());
                    let _ = app_handle.emit(
                        "agent-done",
                        ResponseDone {
                            conversation_id: conv_id_after,
                            full_text,
                        },
                    );
                }
                TurnOutcome::Errored(_) => {
                    log::info!(
                        "[send_message] ACP turn ended with an error event for conv {}",
                        conv_id_after
                    );
                }
                TurnOutcome::Stopped { .. } => {
                    let _ = app_handle.emit(
                        "agent-stopped",
                        ResponseStopped {
                            conversation_id: conv_id_after.clone(),
                        },
                    );
                    log::info!(
                        "[send_message] ACP turn finalized as stopped for conv {}",
                        conv_id_after
                    );
                }
                TurnOutcome::Crashed { reason, .. } => {
                    // Tear down the dead session (a LIVE entry here is a
                    // different session that a follow-up already respawned).
                    {
                        let sessions_map = state_acp_sessions_ref(&app_handle);
                        let mut sessions = sessions_map.lock().await;
                        if let Some(s) = sessions.get_mut(&conv_id_after) {
                            if !s.is_alive() {
                                s.kill().await;
                                sessions.remove(&conv_id_after);
                            }
                        }
                    }
                    // A user stop manifests as EOF here too — drain the marker.
                    let was_stopped = stopped_set.lock().await.remove(&conv_id_after);
                    if was_stopped {
                        let _ = app_handle.emit(
                            "agent-stopped",
                            ResponseStopped {
                                conversation_id: conv_id_after,
                            },
                        );
                        return;
                    }
                    log::error!("[send_message] ACP stream failed: {}", reason);
                    let _ = app_handle.emit(
                        "agent-error",
                        ResponseError {
                            conversation_id: conv_id_after,
                            error: reason,
                        },
                    );
                }
            }
        });

        return Ok(());
    }

    Err(format!(
        "engine {engine_id} does not run agent turns (unknown engine)"
    ))
}

/// Helper to get the stopped-conversation set from the AppHandle (spawned
/// tasks have no `state` parameter).
fn state_stopped_ref(app: &AppHandle) -> StoppedSet {
    app.state::<AppState>().stopped_convs.clone()
}

/// Helper to get the ACP session map from the AppHandle (same rationale).
fn state_acp_sessions_ref(app: &AppHandle) -> AcpSessionMap {
    app.state::<AppState>().acp_sessions.clone()
}

#[tauri::command]
fn list_directory(path: String) -> Result<Vec<FileEntry>, String> {
    let dir = ensure_directory_no_symlink(Path::new(&path), "Directory")?;
    let entries =
        std::fs::read_dir(&dir).map_err(|e| format!("Failed to read directory: {}", e))?;
    let mut files: Vec<FileEntry> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read entry: {}", e))?;
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|e| format!("Failed to read metadata: {}", e))?;
        files.push(FileEntry {
            name: entry.file_name().to_string_lossy().to_string(),
            path: entry.path().to_string_lossy().to_string(),
            is_dir: metadata.is_dir() && !metadata.file_type().is_symlink(),
            size: metadata.len(),
        });
    }
    files.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(files)
}

#[tauri::command]
async fn run_command(command: String, cwd: String) -> Result<String, String> {
    let cwd = ensure_directory_no_symlink(Path::new(&cwd), "Command directory")?;
    let output = std::process::Command::new("sh")
        .args(["-c", &command])
        .current_dir(&cwd)
        .output()
        .map_err(|e| format!("Failed to run command: {}", e))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    Ok(format!("{}{}", stdout, stderr))
}

/// Open a URL (or other external target) in the user's system default
/// application via the platform's native opener. The in-app browser was
/// removed, so every external link is delegated to the OS instead.
#[tauri::command]
fn open_external(target: String) -> Result<(), String> {
    // Only let through URL schemes; block anything that looks like a path or
    // a dangerous scheme such as `file://` or `javascript:`.
    let lower = target.to_ascii_lowercase();
    let ok = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
        || lower.starts_with("obsidian://");
    if !ok {
        return Err(format!("Refusing to open non-URL target: {}", target));
    }

    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![&target])
    } else if cfg!(target_os = "windows") {
        ("cmd", vec!["/C", "start", "", &target])
    } else {
        ("xdg-open", vec![&target])
    };

    std::process::Command::new(program)
        .args(&args)
        .spawn()
        .map_err(|e| format!("Failed to open '{}': {}", target, e))?;
    Ok(())
}

fn open_file_external(path: &std::path::Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to inspect file '{}': {e}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!("File '{}' must not be a symlink", path.display()));
    }
    if !metadata.is_file() {
        return Err(format!("File '{}' does not exist", path.display()));
    }
    let path = path
        .canonicalize()
        .map_err(|e| format!("Failed to inspect file '{}': {e}", path.display()))?;
    let canonical_metadata = fs::symlink_metadata(&path)
        .map_err(|e| format!("Failed to inspect file '{}': {e}", path.display()))?;
    if canonical_metadata.file_type().is_symlink()
        || !canonical_metadata.is_file()
        || !same_file_identity(&metadata, &canonical_metadata)
    {
        return Err(format!(
            "File '{}' changed while being inspected",
            path.display()
        ));
    }
    let target = path.to_string_lossy().to_string();
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![&target])
    } else if cfg!(target_os = "windows") {
        ("cmd", vec!["/C", "start", "", &target])
    } else {
        ("xdg-open", vec![&target])
    };
    std::process::Command::new(program)
        .args(&args)
        .spawn()
        .map_err(|e| format!("Failed to open file '{}': {e}", path.display()))?;
    Ok(())
}

/// Wrap a card HTML fragment in a standalone document for opening in a
/// browser: no width/height constraints of our own — the fragment fills the
/// window, and any centering or max-width comes from the fragment itself.
/// Background follows the system color scheme. Used only when the card is a
/// fragment — a card that is already a full document (`<!doctype` / `<html`)
/// is written as-is.
const CARD_BROWSER_WRAP_HEAD: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Pixie card</title><style>
html, body { margin: 0; padding: 0; }
body { background: #f6f6f8; }
@media (prefers-color-scheme: dark) { body { background: #1c1c26; } }
/* same normalization as the in-app card frame: models emit fixed-width
   roots, force top-level elements to fill the window */
body > * { width: 100% !important; max-width: none !important; margin: 0 !important; }
</style></head><body>"#;
const CARD_BROWSER_WRAP_TAIL: &str = "</body></html>";

/// Write model-emitted card HTML to a fresh temp file and open it in the
/// system default browser. Only ever invoked from host chrome (the RichCard
/// header button) — the sandboxed card frame cannot reach Tauri commands, so
/// the user's click is the consent step that takes the content out of the
/// sandbox. Stale card files (>24 h old) are opportunistically removed.
#[tauri::command]
fn open_html_in_browser(html: String) -> Result<(), String> {
    const MAX_CARD_HTML_BYTES: usize = 10 * 1024 * 1024;
    if html.len() > MAX_CARD_HTML_BYTES {
        return Err(format!(
            "Card html too large to open externally: {} bytes",
            html.len()
        ));
    }
    let trimmed = html.trim_start();
    let lower = trimmed.get(..16).unwrap_or("").to_ascii_lowercase();
    let is_full_document = lower.starts_with("<!doctype") || lower.starts_with("<html");
    let content = if is_full_document {
        html
    } else {
        format!(
            "{}{}{}",
            CARD_BROWSER_WRAP_HEAD, html, CARD_BROWSER_WRAP_TAIL
        )
    };
    let now = std::time::SystemTime::now();
    if let Ok(entries) = fs::read_dir(std::env::temp_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("pixie-card-") && name.ends_with(".html")) {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .map(|d| d.as_secs() > 24 * 3600)
                .unwrap_or(false);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let path = std::env::temp_dir().join(format!("pixie-card-{}.html", uuid::Uuid::new_v4()));
    fs::write(&path, content).map_err(|e| format!("Failed to write card html: {e}"))?;
    open_file_external(&path)
}

fn create_dir_all_no_symlink(path: &Path, label: &str) -> Result<(), String> {
    walk_dir_no_symlink(path, label, true)
}

/// Inspect `path` component by component, ancestors first: none may be a
/// symlink or a non-directory. With `create`, a missing component is created
/// (and what was created is verified) — the behaviour of
/// [`ensure_directory_no_symlink`] for a path that does not exist yet. Without
/// it, a missing component is an error and nothing is touched. Both callers
/// share this walk so the symlink policy is defined in one place.
fn walk_dir_no_symlink(path: &Path, label: &str, create: bool) -> Result<(), String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if current.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(format!(
                        "{label} '{}' must not contain a symlink directory ('{}')",
                        path.display(),
                        current.display()
                    ));
                }
                if !metadata.is_dir() {
                    return Err(format!(
                        "{label} '{}' is not a directory",
                        current.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Err(format!("{label} '{}' does not exist", current.display()));
                }
                fs::create_dir(&current).map_err(|e| {
                    format!(
                        "Failed to create {label} directory '{}': {e}",
                        current.display()
                    )
                })?;
                let metadata = fs::symlink_metadata(&current).map_err(|e| {
                    format!(
                        "Failed to inspect created {label} directory '{}': {e}",
                        current.display()
                    )
                })?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(format!(
                        "{label} '{}' changed while being created",
                        current.display()
                    ));
                }
            }
            Err(e) => {
                return Err(format!(
                    "Failed to inspect {label} directory '{}': {e}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn ensure_directory_no_symlink(path: &Path, label: &str) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!(
                    "{label} '{}' must not be a symlink",
                    path.display()
                ));
            }
            if !metadata.is_dir() {
                return Err(format!("{label} '{}' is not a directory", path.display()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            create_dir_all_no_symlink(path, label)?;
        }
        Err(e) => {
            return Err(format!(
                "Failed to inspect {label} '{}': {e}",
                path.display()
            ))
        }
    }

    let metadata = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to inspect {label} '{}': {e}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "{label} '{}' must not be a symlink",
            path.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!("{label} '{}' is not a directory", path.display()));
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("Failed to inspect {label} '{}': {e}", path.display()))?;
    let canonical_metadata = fs::symlink_metadata(&canonical)
        .map_err(|e| format!("Failed to inspect {label} '{}': {e}", canonical.display()))?;
    if canonical_metadata.file_type().is_symlink()
        || !canonical_metadata.is_dir()
        || !same_file_identity(&metadata, &canonical_metadata)
    {
        return Err(format!(
            "{label} '{}' changed while being inspected",
            path.display()
        ));
    }
    Ok(canonical)
}

/// `fs::canonicalize` without Windows' `\\?\` verbatim prefix. For paths that
/// are stored and then compared as strings with the workspace list (a task's
/// workspace), so they keep the plain form.
pub(crate) fn canonicalize_plain(path: &Path) -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    {
        dunce::canonicalize(path)
    }
    #[cfg(not(windows))]
    {
        path.canonicalize()
    }
}

/// `ensure_directory_no_symlink` for a directory that must ALREADY exist: the
/// check a workspace gets when a task is CREATED (CLI `pixie task create`, the
/// panel's create command) instead of only when it runs. Deliberately stricter
/// than the run-time check, and it never creates anything — a typo or a path
/// through a symlink fails right away with an explanation, rather than as an
/// unexplained failed run at the scheduled time (or as a workspace directory
/// silently brought into existence by the scheduler). Returns the canonical
/// path, which is what gets stored.
pub(crate) fn existing_directory_no_symlink(path: &Path, label: &str) -> Result<PathBuf, String> {
    walk_dir_no_symlink(path, label, false)?;

    let metadata = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to inspect {label} '{}': {e}", path.display()))?;
    let canonical = canonicalize_plain(path)
        .map_err(|e| format!("Failed to inspect {label} '{}': {e}", path.display()))?;
    let canonical_metadata = fs::symlink_metadata(&canonical)
        .map_err(|e| format!("Failed to inspect {label} '{}': {e}", canonical.display()))?;
    if canonical_metadata.file_type().is_symlink()
        || !canonical_metadata.is_dir()
        || !same_file_identity(&metadata, &canonical_metadata)
    {
        return Err(format!(
            "{label} '{}' changed while being inspected",
            path.display()
        ));
    }
    Ok(canonical)
}

pub(crate) fn read_regular_text_file_no_symlink_limited(
    path: &Path,
    limit: usize,
) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to inspect file '{}': {e}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!("File '{}' must not be a symlink", path.display()));
    }
    if !metadata.is_file() {
        return Err(format!("File '{}' is not a regular file", path.display()));
    }
    let mut file = open_regular_file_no_symlink(path)?;
    let opened_metadata = file
        .metadata()
        .map_err(|e| format!("Failed to inspect opened file '{}': {e}", path.display()))?;
    if !opened_metadata.is_file() || !same_file_identity(&metadata, &opened_metadata) {
        return Err(format!(
            "File '{}' changed while being opened",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    io::Read::by_ref(&mut file)
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read file '{}': {e}", path.display()))?;
    let truncated = bytes.len() > limit;
    if truncated {
        bytes.truncate(limit);
    }
    let mut content = String::from_utf8_lossy(&bytes).to_string();
    if truncated {
        content.push_str("\n\n... (truncated)");
    }
    Ok(content)
}

pub(crate) fn ensure_vault_dir_no_symlink(path: &Path) -> Result<PathBuf, String> {
    ensure_directory_no_symlink(path, "Vault")
}

pub(crate) fn ensure_vault_pixie_dir_no_symlink(vault_path: &Path) -> Result<PathBuf, String> {
    let vault = ensure_vault_dir_no_symlink(vault_path)?;
    ensure_directory_no_symlink(&vault.join("Pixie"), "Vault Pixie directory")
}

/// Reveal a file/folder in the OS file manager (Finder / Explorer / etc).
/// Requires the target to be within the current workspace when `workspace_path`
/// is provided.
#[tauri::command]
fn reveal_in_file_manager(path: String, workspace_path: Option<String>) -> Result<(), String> {
    use std::path::{Path, PathBuf};

    let ws = workspace_path
        .as_deref()
        .ok_or_else(|| "workspace_path is required".to_string())?;
    let ws_canon = ensure_directory_no_symlink(Path::new(ws), "Workspace")?;

    let raw = PathBuf::from(&path);
    let abs: PathBuf = if raw.is_absolute() {
        raw
    } else {
        Path::new(ws).join(raw)
    };

    let meta = std::fs::symlink_metadata(&abs);
    let (target, is_dir) = match meta {
        Ok(m) => {
            if m.file_type().is_symlink() {
                return Err(format!(
                    "Refusing to reveal symlink path: {}",
                    abs.to_string_lossy()
                ));
            }
            (abs.clone(), m.is_dir())
        }
        Err(_) => {
            // Deleted / missing file: best effort, open its parent directory.
            let parent = abs
                .parent()
                .ok_or_else(|| format!("Path has no parent: {}", abs.to_string_lossy()))?;
            (parent.to_path_buf(), true)
        }
    };

    // Canonicalize the best-available existing path for safety checks.
    let check_path = std::fs::canonicalize(&target).map_err(|e| {
        format!(
            "Failed to canonicalize '{}': {}",
            target.to_string_lossy(),
            e
        )
    })?;
    if !check_path.starts_with(&ws_canon) {
        return Err(format!(
            "Refusing to reveal path outside workspace: {}",
            check_path.to_string_lossy()
        ));
    }
    let target = check_path;

    if cfg!(target_os = "macos") {
        if is_dir {
            std::process::Command::new("open")
                .arg(&target)
                .spawn()
                .map_err(|e| format!("Failed to open '{}': {}", target.to_string_lossy(), e))?;
        } else {
            std::process::Command::new("open")
                .args(["-R"])
                .arg(&target)
                .spawn()
                .map_err(|e| format!("Failed to reveal '{}': {}", target.to_string_lossy(), e))?;
        }
        return Ok(());
    }

    if cfg!(target_os = "windows") {
        let arg = if is_dir {
            target.to_string_lossy().to_string()
        } else {
            format!("/select,{}", target.to_string_lossy())
        };
        std::process::Command::new("explorer.exe")
            .arg(arg)
            .spawn()
            .map_err(|e| format!("Failed to open Explorer: {}", e))?;
        return Ok(());
    }

    // Linux: open directory (best effort).
    let to_open = if is_dir {
        target
    } else {
        target.parent().map(|p| p.to_path_buf()).unwrap_or(target)
    };
    std::process::Command::new("xdg-open")
        .arg(&to_open)
        .spawn()
        .map_err(|e| format!("Failed to open '{}': {}", to_open.to_string_lossy(), e))?;
    Ok(())
}

/// Spawn a PTY. Without `command` it runs the user's login shell (the side
/// panel terminal). With one, it runs that program directly — a conversation
/// opening an agent's native CLI. `command.env` is layered over the process
/// environment, which is how the agent's API keys reach its CLI.
#[tauri::command]
async fn pty_spawn(
    id: String,
    cwd: Option<String>,
    rows: Option<u16>,
    cols: Option<u16>,
    command: Option<PtySpawnCommand>,
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let cwd = match cwd {
        Some(path) => Some(
            ensure_directory_no_symlink(Path::new(&path), "PTY directory")?
                .to_string_lossy()
                .to_string(),
        ),
        None => None,
    };
    let pty_command = match command {
        Some(c) => pty::PtyCommand::program(c.program, c.args, c.env),
        None => pty::PtyCommand::shell(),
    };
    let result = pty::spawn_pty(
        &state.pty_map,
        &id,
        cwd.as_deref(),
        rows.unwrap_or(24),
        cols.unwrap_or(80),
        pty_command,
        app,
    );
    if let Err(e) = &result {
        log::warn!("[pty] spawn {id} failed: {e}");
    }
    result
}

/// A program the frontend asks a PTY to run directly (a native agent CLI).
#[derive(Debug, Clone, Deserialize)]
struct PtySpawnCommand {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<(String, String)>,
}

#[tauri::command]
async fn pty_write(
    id: String,
    data: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    pty::pty_write(&state.pty_map, &id, &data)
}

#[tauri::command]
async fn pty_resize(
    id: String,
    rows: u16,
    cols: u16,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    pty::pty_resize(&state.pty_map, &id, rows, cols)
}

#[tauri::command]
async fn pty_kill(id: String, state: tauri::State<'_, AppState>) -> Result<(), String> {
    pty::kill_pty(&state.pty_map, &id);
    Ok(())
}

/// How to launch an agent's native CLI inside a terminal, resolved the same
/// way a turn is: the binary is found on the login-shell PATH (so a
/// GUI-launched app sees CLIs installed in the user's shell profile) and the
/// process gets the agent's own environment (API keys, base URLs).
#[derive(Debug, Clone, Serialize)]
struct CliLaunch {
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    /// The agent's display name, so the terminal can title itself.
    label: String,
}

/// Resolve the interactive CLI for an ACP agent (`acp/claude` → `claude`).
/// The CLI always starts a NEW session: `new_session_id`, when the CLI
/// accepts a caller-chosen id, is what later lets [`cli_session_title`] fetch
/// the CLI's own generated title for it — nothing else depends on the id.
/// Errors when the agent has no interactive CLI of its own, or when its
/// binary is not installed — the message is what the terminal prints.
#[tauri::command]
async fn resolve_cli_launch(
    engine_id: String,
    new_session_id: Option<String>,
) -> Result<CliLaunch, String> {
    let key = engine::acp::acp_key_of(&engine_id).ok_or_else(|| "not an ACP agent".to_string())?;
    let config = engine::acp::agent_by_key(key);
    let label = config
        .as_ref()
        .map(|c| c.display_name().to_string())
        .unwrap_or_else(|| key.to_string());
    let (program, args) = engine::acp::interactive_cli_command(key)
        .ok_or_else(|| format!("{label} has no interactive CLI"))?;
    let names =
        engine::acp::native_cli_binary_names(engine::acp::native_cli_key(key).unwrap_or(program));
    // `interactive_cli_command` names one binary; the resolver also accepts
    // the agent's aliases (codebuddy/cbc, cursor-agent/agent).
    let binary = engine::shared::find_binary_with_shell(names, &label)
        .await
        .map_err(|e| format!("{e:#}"))?;
    let mut env_map = engine::shared::collect_env(
        key,
        engine::acp::env_prefixes_for(key),
        engine::shared::ENV_EXACT,
    )
    .await;
    if let Some(config) = &config {
        for (k, v) in &config.env {
            if !v.is_empty() {
                env_map.insert(k.clone(), v.clone());
            }
        }
    }
    let mut env: Vec<(String, String)> = env_map.into_iter().collect();
    env.sort_by(|a, b| a.0.cmp(&b.0));
    let mut args: Vec<String> = args.into_iter().map(str::to_string).collect();
    args.extend(engine::acp::interactive_new_session_args(
        key,
        new_session_id.as_deref().unwrap_or(""),
    ));
    Ok(CliLaunch {
        program: binary.to_string_lossy().to_string(),
        args,
        env,
        label,
    })
}

/// The title the CLI itself generated for its session, if any. Claude Code
/// writes an `ai-title` entry into the transcript a few seconds after the
/// first prompt; the native CLI terminal runs the CLI as a plain PTY with no
/// ACP connection, so reading the transcript afterwards is the only way to
/// learn it. Agents that do not generate titles return `None` — the page
/// keeps its own.
#[tauri::command]
async fn cli_session_title(
    engine_id: String,
    session_id: String,
) -> Result<Option<String>, String> {
    let key = engine::acp::acp_key_of(&engine_id).ok_or_else(|| "not an ACP agent".to_string())?;
    Ok(engine::acp::cli_session_title(key, &session_id))
}

#[tauri::command]
async fn git_status(path: String) -> Result<String, String> {
    let dir = ensure_directory_no_symlink(Path::new(&path), "Git directory")?;
    let output = std::process::Command::new("git")
        .args(["status", "--short"])
        .current_dir(&dir)
        .output()
        .map_err(|e| format!("Failed to run git: {}", e))?;
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[tauri::command]
async fn git_log(path: String, count: Option<usize>) -> Result<String, String> {
    let n = count.unwrap_or(20);
    let dir = ensure_directory_no_symlink(Path::new(&path), "Git directory")?;
    let output = std::process::Command::new("git")
        .args([
            "log",
            "--oneline",
            "--graph",
            "--decorate",
            format!("-{n}").as_str(),
        ])
        .current_dir(&dir)
        .output()
        .map_err(|e| format!("Failed to run git: {}", e))?;
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[tauri::command]
async fn git_diff(
    path: String,
    commit: Option<String>,
    staged: Option<bool>,
    context: Option<usize>,
) -> Result<String, String> {
    // --find-renames so rename detection runs for unstaged/commit diffs too,
    // surfacing `rename from`/`rename to` headers the viewer badges on.
    let mut args: Vec<String> = vec!["diff".into(), "--find-renames".into()];
    if staged.unwrap_or(false) {
        args.push("--staged".into());
    }
    // Unify context: Some(n) → `-U{n>` (0 hides unchanged context), None → git's default of 3.
    if let Some(n) = context {
        args.push(format!("-U{n}"));
    }
    if let Some(ref c) = commit {
        args.push(c.clone());
    }
    let dir = ensure_directory_no_symlink(Path::new(&path), "Git directory")?;
    let output = std::process::Command::new("git")
        .args(&args)
        .current_dir(&dir)
        .output()
        .map_err(|e| format!("Failed to run git: {}", e))?;
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[tauri::command]
fn read_file_content(path: String) -> Result<String, String> {
    read_regular_text_file_no_symlink_limited(Path::new(&path), 500_000)
}

// ---------------------------------------------------------------------------
// Skill discovery (user-level ~/.claude/skills + project-level .claude/skills)
// ---------------------------------------------------------------------------

/// Parse leading `---` YAML frontmatter from a SKILL.md body.
/// Returns `(name, description, body)`. When there is no frontmatter, the
/// whole text is returned as the body and both options are `None`. Line-based
/// (no byte-offset math) so it is safe on arbitrary UTF-8.
fn parse_frontmatter(text: &str) -> (Option<String>, Option<String>, String) {
    let mut lines = text.lines();
    let first = match lines.next() {
        Some(l) => l,
        None => return (None, None, String::new()),
    };
    if first.trim() != "---" {
        // No frontmatter: re-include the first line so description derivation
        // can read the document's first heading.
        let mut body = String::from(first);
        for l in lines {
            body.push('\n');
            body.push_str(l);
        }
        return (None, None, body);
    }

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut closed = false;
    let mut body = String::new();
    for line in lines {
        if !closed {
            if line.trim() == "---" {
                closed = true;
                continue;
            }
            if let Some(v) = line.strip_prefix("name:") {
                if name.is_none() {
                    name = Some(strip_scalar(v));
                }
            } else if let Some(v) = line.strip_prefix("description:") {
                if description.is_none() {
                    description = Some(strip_scalar(v));
                }
            }
        } else if !body.is_empty() {
            body.push('\n');
            body.push_str(line);
        } else {
            body.push_str(line);
        }
    }

    if closed {
        (name, description, body)
    } else {
        // Opening fence with no closing fence: treat as no frontmatter.
        (None, None, body)
    }
}

/// Trim a YAML scalar value, stripping surrounding quotes.
fn strip_scalar(v: &str) -> String {
    v.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

/// Derive a one-line description from the first meaningful markdown line.
fn derive_description(body: &str) -> String {
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let cleaned = t.trim_start_matches('#').trim().replace("**", "");
        let cleaned = cleaned.trim();
        if !cleaned.is_empty() {
            return truncate_str(cleaned, 160);
        }
    }
    String::new()
}

/// Truncate to `n` chars (UTF-8 safe) with an ellipsis.
fn truncate_str(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

/// Build a SkillEntry from a `<skills>/<name>/SKILL.md` path.
/// The skill name falls back to the parent directory's stem when the
/// frontmatter omits `name`.
fn skill_entry_from_file(skill_md: &std::path::Path, source: &str) -> Option<SkillEntry> {
    let text = read_regular_text_file_no_symlink_limited(skill_md, 500_000).ok()?;
    let (fm_name, fm_desc, body) = parse_frontmatter(&text);

    let name = fm_name.or_else(|| {
        skill_md
            .parent()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map(String::from)
    })?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return None;
    }

    Some(SkillEntry {
        name: name.clone(),
        description: truncate_str(&fm_desc.unwrap_or_else(|| derive_description(&body)), 200),
        source: source.to_string(),
        invocation: format!("/{} ", name),
    })
}

/// Scan `<root>/skills/*/SKILL.md` and append any entries found.
fn scan_skills(root: &std::path::Path, source: &str, out: &mut Vec<SkillEntry>) {
    let Ok(entries) = fs::read_dir(root.join("skills")) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let skill_md = dir.join("SKILL.md");
        let Ok(metadata) = fs::symlink_metadata(&skill_md) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        if let Some(skill) = skill_entry_from_file(&skill_md, source) {
            out.push(skill);
        }
    }
}

fn global_skills_cache() -> &'static StdMutex<Option<Vec<SkillEntry>>> {
    static CACHE: OnceLock<StdMutex<Option<Vec<SkillEntry>>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(None))
}

fn scan_global_skills() -> Vec<SkillEntry> {
    let mut entries = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let claude_root = std::path::Path::new(&home).join(".claude");
        scan_skills(&claude_root, "user", &mut entries);
        scan_plugin_skills(&claude_root.join("plugins"), &mut entries);
    }
    entries
}

/// Recursively walk a plugin tree and collect every `SKILL.md` found.
/// Used for `~/.claude/plugins`, whose layout is
/// `marketplaces/<mp>/(plugins|external_plugins)/<plugin>/skills/<skill>/SKILL.md`.
fn scan_plugin_skills(root: &std::path::Path, out: &mut Vec<SkillEntry>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            // Skip noisy / irrelevant trees (.git, .github, node_modules, ...).
            if name == "node_modules" || name.starts_with('.') {
                continue;
            }
            scan_plugin_skills(&path, out);
        } else if metadata.is_file() && name == "SKILL.md" {
            if let Some(skill) = skill_entry_from_file(&path, "plugin") {
                out.push(skill);
            }
        }
    }
}

/// List all discoverable skills: user-level (`~/.claude/skills`),
/// project-level (`<workspace>/.claude/skills`) and plugin skills
/// (`~/.claude/plugins/**/SKILL.md`). When names collide, project shadows
/// user, which shadows plugin.
#[tauri::command]
fn list_skills(workspace: Option<String>, force: Option<bool>) -> Result<Vec<SkillEntry>, String> {
    let refresh = force.unwrap_or(false);
    let mut entries = {
        let cache = global_skills_cache();
        let mut guard = cache
            .lock()
            .map_err(|_| "skills cache poisoned".to_string())?;
        if refresh {
            *guard = None;
        }
        match guard.as_ref() {
            Some(cached) => cached.clone(),
            None => {
                let scanned = scan_global_skills();
                *guard = Some(scanned.clone());
                scanned
            }
        }
    };

    if let Some(ws) = workspace {
        let ws = ws.trim();
        if !ws.is_empty() {
            let Ok(ws) = ensure_directory_no_symlink(std::path::Path::new(ws), "Workspace") else {
                return Ok(entries);
            };
            let project_root = ws.join(".claude");
            scan_skills(&project_root, "project", &mut entries);
        }
    }

    // Rank: project (0) > user (1) > plugin (2); then alphabetical by name.
    // dedup_by keeps the first of each name, so a project skill shadows a
    // same-named user skill, which shadows a plugin one.
    let rank = |s: &str| -> i32 {
        match s {
            "project" => 0,
            "user" => 1,
            _ => 2,
        }
    };
    entries.sort_by(|a, b| {
        rank(&a.source)
            .cmp(&rank(&b.source))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    entries.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));

    Ok(entries)
}

// ---------------------------------------------------------------------------
// Plugin / marketplace management (thin wrappers around `claude plugin ...`)
//
// Skills and marketplaces follow the Claude agent plugin standard, so these
// drive the `claude` CLI directly — a one-shot tool feature, not an agent
// turn. The binary is found on the login shell's PATH and given the Claude
// agent's environment (same prefixes as its ACP registry entry).
// ---------------------------------------------------------------------------

/// Run a `claude <args>` subcommand to completion and return its stdout.
async fn run_claude_plugin_command(args: Vec<String>) -> anyhow::Result<String> {
    let env_prefixes = engine::acp::env_prefixes_for("claude");
    let binary =
        engine::shared::find_binary_with_shell(&["claude"], "Claude Code CLI (claude plugin …)")
            .await?;
    let env = engine::shared::collect_env("claude", env_prefixes, engine::shared::ENV_EXACT).await;
    engine::shared::run_cli_command(&binary, &args, &env).await
}

/// `claude plugin marketplace list --json` — configured marketplaces, as the
/// raw JSON string for the frontend to parse.
#[tauri::command]
async fn plugin_marketplace_list() -> Result<String, String> {
    run_claude_plugin_command(vec![
        "plugin".into(),
        "marketplace".into(),
        "list".into(),
        "--json".into(),
    ])
    .await
    .map_err(|e| e.to_string())
}

/// `claude plugin list --json --available` — installed + available plugins across
/// all added marketplaces, as the raw JSON string for the frontend to parse.
#[tauri::command]
async fn plugin_available() -> Result<String, String> {
    run_claude_plugin_command(vec![
        "plugin".into(),
        "list".into(),
        "--json".into(),
        "--available".into(),
    ])
    .await
    .map_err(|e| e.to_string())
}

/// Add a marketplace from `owner/repo`, a git URL, or a local path.
#[tauri::command]
async fn plugin_marketplace_add(source: String, scope: Option<String>) -> Result<String, String> {
    let mut args = vec!["plugin".into(), "marketplace".into(), "add".into(), source];
    if let Some(s) = scope {
        args.push("--scope".into());
        args.push(s);
    }
    run_claude_plugin_command(args)
        .await
        .map_err(|e| e.to_string())
}

/// Remove a configured marketplace by name.
#[tauri::command]
async fn plugin_marketplace_remove(name: String) -> Result<String, String> {
    run_claude_plugin_command(vec![
        "plugin".into(),
        "marketplace".into(),
        "remove".into(),
        name,
    ])
    .await
    .map_err(|e| e.to_string())
}

/// Install a plugin; `plugin_id` is `name@marketplace`.
#[tauri::command]
async fn plugin_install(plugin_id: String) -> Result<String, String> {
    run_claude_plugin_command(vec!["plugin".into(), "install".into(), plugin_id])
        .await
        .map_err(|e| e.to_string())
}

/// Uninstall an installed plugin by name.
#[tauri::command]
async fn plugin_uninstall(name: String) -> Result<String, String> {
    run_claude_plugin_command(vec!["plugin".into(), "uninstall".into(), name])
        .await
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Pixie Applications (AI-native app manifest + local/GitHub installation)
// ---------------------------------------------------------------------------

const APPLICATION_MANIFEST: &str = "pixie.application.json";
const APPLICATION_REGISTRY: &str = "applications.json";
const APPLICATION_RUNS: &str = "application_runs.json";
const WORKSPACE_FILE: &str = "workspace.txt";
const DEFAULT_WORKSPACE_FILE: &str = "default_workspace.txt";
const APP_CONFIG_FILE: &str = "config.json";
const HISTORY_FILE: &str = "history.jsonl";
const SCHEDULED_TASKS_FILE: &str = "scheduled_tasks.json";
pub(crate) const TASK_RUNS_FILE: &str = "task_runs.json";
const LOOP_TASKS_FILE: &str = "loop_tasks.json";
pub(crate) const BOTS_FILE: &str = "bots.json";
const LOOP_ITERATIONS_FILE: &str = "loop_iterations.json";
const APPLICATION_SCHEMA_VERSION: &str = "0.1";
const APPLICATION_DEFAULT_TEMPLATE: &str = "single-action-form";
const APPLICATION_KNOWN_PERMISSIONS: &[&str] = &[
    "ai:model",
    "storage",
    "filesystem:workspace-read",
    "filesystem:workspace-write",
    "network",
    "shell",
    "clipboard:write",
    "file:read-selected",
];
const APPLICATION_INPUT_TYPES: &[&str] = &[
    "text", "textarea", "number", "boolean", "select", "file", "json",
];
const APPLICATION_OUTPUT_TYPES: &[&str] = &["text", "markdown", "json", "file", "html"];
const APPLICATION_ACTION_MODES: &[&str] = &["agent"];

fn application_registry_path(app: &AppHandle) -> Result<PathBuf, String> {
    ensure_application_data_file_path(&get_data_dir(app)?, APPLICATION_REGISTRY, "registry")
}

fn ensure_application_data_root_dir(
    data_dir: &std::path::Path,
    label: &str,
) -> Result<PathBuf, String> {
    match fs::symlink_metadata(data_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!(
                    "Application {label} root '{}' must not be a symlink",
                    data_dir.display()
                ));
            }
            if !metadata.is_dir() {
                return Err(format!(
                    "Application {label} root '{}' is not a directory",
                    data_dir.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            create_dir_all_no_symlink(data_dir, &format!("Application {label} root"))?;
        }
        Err(e) => {
            return Err(format!(
                "Failed to inspect application {label} root '{}': {e}",
                data_dir.display()
            ))
        }
    }
    let metadata = fs::symlink_metadata(data_dir).map_err(|e| {
        format!(
            "Failed to inspect application {label} root '{}': {e}",
            data_dir.display()
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Application {label} root '{}' must not be a symlink",
            data_dir.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!(
            "Application {label} root '{}' is not a directory",
            data_dir.display()
        ));
    }
    let canonical = data_dir.canonicalize().map_err(|e| {
        format!(
            "Failed to inspect application {label} root '{}': {e}",
            data_dir.display()
        )
    })?;
    let canonical_metadata = fs::symlink_metadata(&canonical).map_err(|e| {
        format!(
            "Failed to inspect application {label} root '{}': {e}",
            canonical.display()
        )
    })?;
    if canonical_metadata.file_type().is_symlink()
        || !canonical_metadata.is_dir()
        || !same_file_identity(&metadata, &canonical_metadata)
    {
        return Err(format!(
            "Application {label} root '{}' changed while being inspected",
            data_dir.display()
        ));
    }
    Ok(canonical)
}

fn ensure_application_data_subdir(
    data_dir: &std::path::Path,
    child: &str,
    label: &str,
) -> Result<PathBuf, String> {
    if std::path::Path::new(child).components().count() != 1 {
        return Err(format!("Application {label} directory name is invalid"));
    }
    let data_dir = ensure_application_data_root_dir(data_dir, label)?;
    let path = data_dir.join(child);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Application {label} directory must not be a symlink"
            ));
        }
    }
    create_dir_all_no_symlink(&path, &format!("Application {label} directory"))?;
    let path = verified_application_directory(&path, &format!("{label} directory"))?;
    if path.parent() != Some(data_dir.as_path()) {
        return Err(format!(
            "Application {label} directory escapes the application data root"
        ));
    }
    Ok(path)
}

fn application_install_root(app: &AppHandle) -> Result<PathBuf, String> {
    ensure_application_data_subdir(&get_data_dir(app)?, "applications", "install")
}

fn application_data_root(app: &AppHandle) -> Result<PathBuf, String> {
    ensure_application_data_subdir(&get_data_dir(app)?, "application-data", "storage")
}

fn application_runs_path(app: &AppHandle) -> Result<PathBuf, String> {
    ensure_application_data_file_path(&get_data_dir(app)?, APPLICATION_RUNS, "runs")
}

fn read_application_data_file_if_exists(
    path: &Path,
    label: &str,
) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!("Application {label} file must not be a symlink"));
            }
            if !metadata.is_file() {
                return Err(format!("Application {label} path is not a file"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "Failed to inspect application {label} file '{}': {e}",
                path.display()
            ))
        }
    }
    read_regular_file_no_symlink(path, label).map(Some)
}

fn local_data_file_path(app: &AppHandle, file_name: &str, label: &str) -> Result<PathBuf, String> {
    ensure_application_data_file_path(&get_data_dir(app)?, file_name, label)
}

fn read_local_data_file_if_exists(
    app: &AppHandle,
    file_name: &str,
    label: &str,
) -> Result<Option<String>, String> {
    let path = local_data_file_path(app, file_name, label)?;
    read_application_data_file_if_exists(&path, label)
}

fn ensure_application_root_dir(path: &Path) -> Result<PathBuf, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| {
        format!(
            "Failed to inspect application directory '{}': {e}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not be a symlink",
            path.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' does not exist",
            path.display()
        ));
    }
    let canonical = path.canonicalize().map_err(|e| {
        format!(
            "Failed to inspect application directory '{}': {e}",
            path.display()
        )
    })?;
    let canonical_metadata = fs::symlink_metadata(&canonical).map_err(|e| {
        format!(
            "Failed to inspect application directory '{}': {e}",
            canonical.display()
        )
    })?;
    if canonical_metadata.file_type().is_symlink()
        || !canonical_metadata.is_dir()
        || !same_file_identity(&metadata, &canonical_metadata)
    {
        return Err(format!(
            "Application directory '{}' changed while being inspected",
            path.display()
        ));
    }
    Ok(canonical)
}

fn ensure_application_data_file_path(
    data_dir: &std::path::Path,
    file_name: &str,
    label: &str,
) -> Result<PathBuf, String> {
    if std::path::Path::new(file_name).components().count() != 1 {
        return Err(format!("Application {label} file name is invalid"));
    }
    let data_dir = ensure_application_data_root_dir(data_dir, label)?;
    let path = data_dir.join(file_name);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err(format!("Application {label} file must not be a symlink"));
        }
        if !metadata.is_file() {
            return Err(format!("Application {label} path is not a file"));
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("Application {label} file has no parent directory"))?
        .canonicalize()
        .map_err(|e| format!("Failed to inspect application {label} directory: {e}"))?;
    if parent != data_dir {
        return Err(format!(
            "Application {label} file escapes the application data root"
        ));
    }
    Ok(path)
}

fn ensure_application_data_child_dir(
    data_root: &std::path::Path,
    id: &str,
    label: &str,
) -> Result<PathBuf, String> {
    let id = sanitize_application_id(id)?;
    let data_root = ensure_application_data_root_dir(data_root, label)?;
    let path = data_root.join(&id);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Application {label} directory '{}' must not be a symlink",
                path.display()
            ));
        }
    }
    create_dir_all_no_symlink(&path, &format!("Application {label} directory"))?;
    let path = verified_application_directory(&path, &format!("{label} directory"))?;
    if path.parent() != Some(data_root.as_path()) {
        return Err(format!(
            "Application {label} directory escapes the application data root"
        ));
    }
    Ok(path)
}

fn sanitize_application_id(id: &str) -> Result<String, String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err("Application id is required".to_string());
    }
    if trimmed.len() < 3 || trimmed.len() > 64 {
        return Err("Application id must be 3-64 characters".to_string());
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        Ok(trimmed.to_string())
    } else {
        Err(format!(
            "Application id '{trimmed}' may only contain letters, numbers, '.', '-' and '_'"
        ))
    }
}

fn stringish_field(value: &serde_json::Value, key: &str) -> Option<String> {
    let field = value.get(key)?;
    if let Some(s) = field.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    let obj = field.as_object()?;
    for nested in ["path", "file", "entry", "value", "name", "url"] {
        if let Some(s) = obj.get(nested).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn string_vec_field(value: &serde_json::Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::trim))
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_application_author(value: &serde_json::Value) -> Option<PixieApplicationAuthor> {
    let author = value.get("author")?;
    if let Some(name) = author.as_str() {
        let name = name.trim();
        return (!name.is_empty()).then(|| PixieApplicationAuthor {
            name: Some(name.to_string()),
            url: None,
        });
    }
    let obj = author.as_object()?;
    Some(PixieApplicationAuthor {
        name: obj
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        url: obj
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    })
}

fn parse_application_template(value: &serde_json::Value) -> Option<PixieApplicationTemplateRef> {
    let template = value.get("template")?;
    if let Some(id) = template.as_str() {
        let id = id.trim();
        return (!id.is_empty()).then(|| PixieApplicationTemplateRef {
            id: id.to_string(),
            version: None,
        });
    }
    let obj = template.as_object()?;
    let id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(PixieApplicationTemplateRef {
        id: id.to_string(),
        version: obj
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    })
}

fn parse_application_field(value: &serde_json::Value) -> Option<PixieApplicationField> {
    let id = stringish_field(value, "id")?;
    Some(PixieApplicationField {
        id,
        label: stringish_field(value, "label"),
        field_type: stringish_field(value, "type").unwrap_or_else(|| "text".to_string()),
        required: value.get("required").and_then(|v| v.as_bool()),
        default: value.get("default").cloned(),
        options: value.get("options").and_then(|v| {
            v.as_array().map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.as_str()
                            .map(str::to_string)
                            .or_else(|| stringish_field(item, "value"))
                    })
                    .collect()
            })
        }),
        schema: stringish_field(value, "schema"),
        path: stringish_field(value, "path"),
        preview: value.get("preview").and_then(|v| v.as_bool()),
        description: stringish_field(value, "description"),
    })
}

fn parse_application_action(value: &serde_json::Value) -> Option<PixieApplicationAction> {
    let id = stringish_field(value, "id")?;
    Some(PixieApplicationAction {
        id,
        label: stringish_field(value, "label"),
        description: stringish_field(value, "description"),
        inputs: string_vec_field(value, "inputs"),
        outputs: string_vec_field(value, "outputs"),
        mode: stringish_field(value, "mode"),
        workflow: stringish_field(value, "workflow"),
    })
}

fn parse_application_manifest_text(text: &str) -> Result<PixieApplicationManifest, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("Invalid {APPLICATION_MANIFEST}: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| format!("Invalid {APPLICATION_MANIFEST}: root must be an object"))?;
    let id =
        stringish_field(&value, "id").ok_or_else(|| "Application id is required".to_string())?;
    let name = stringish_field(&value, "name").unwrap_or_else(|| id.clone());
    let entry = stringish_field(&value, "entry")
        .ok_or_else(|| "Application entry is required".to_string())?;

    let parse_fields = |key: &str| -> Vec<PixieApplicationField> {
        obj.get(key)
            .and_then(|v| v.as_array())
            .map(|items| items.iter().filter_map(parse_application_field).collect())
            .unwrap_or_default()
    };
    let parse_actions = |key: &str| -> Vec<PixieApplicationAction> {
        obj.get(key)
            .and_then(|v| v.as_array())
            .map(|items| items.iter().filter_map(parse_application_action).collect())
            .unwrap_or_default()
    };

    Ok(PixieApplicationManifest {
        schema_version: stringish_field(&value, "schemaVersion"),
        id,
        name,
        version: stringish_field(&value, "version"),
        description: stringish_field(&value, "description"),
        author: parse_application_author(&value),
        template: parse_application_template(&value),
        entry,
        agent: stringish_field(&value, "agent"),
        permissions: string_vec_field(&value, "permissions"),
        inputs: parse_fields("inputs"),
        outputs: parse_fields("outputs"),
        actions: parse_actions("actions"),
    })
}

fn read_application_manifest(dir: &std::path::Path) -> Result<PixieApplicationManifest, String> {
    let manifest_path = validate_application_relative_file(dir, APPLICATION_MANIFEST, "manifest")?;
    let text = read_regular_file_no_symlink(&manifest_path, "manifest")?;
    let manifest = parse_application_manifest_text(&text)?;
    validate_application_manifest(dir, &manifest)?;
    Ok(manifest)
}

fn validate_application_relative_file(
    root: &Path,
    rel: &str,
    label: &str,
) -> Result<PathBuf, String> {
    let root = ensure_application_root_dir(root)?;
    let components = application_relative_components(rel, label)?;
    let mut path = root.clone();
    for (index, component) in components.iter().enumerate() {
        path.push(component);
        let metadata = fs::symlink_metadata(&path).map_err(|e| {
            format!(
                "Failed to inspect application {label} '{}': {e}",
                rel.trim()
            )
        })?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Application {label} '{}' must not contain symlinks",
                rel.trim()
            ));
        }
        if index + 1 == components.len() {
            if !metadata.is_file() {
                return Err(format!(
                    "Application {label} '{}' does not exist",
                    rel.trim()
                ));
            }
        } else if !metadata.is_dir() {
            return Err(format!(
                "Application {label} '{}' parent is not a directory",
                rel.trim()
            ));
        }
        let canonical = path.canonicalize().map_err(|e| {
            format!(
                "Failed to inspect application {label} '{}': {e}",
                rel.trim()
            )
        })?;
        let canonical_metadata = fs::symlink_metadata(&canonical).map_err(|e| {
            format!(
                "Failed to inspect application {label} '{}': {e}",
                rel.trim()
            )
        })?;
        if canonical_metadata.file_type().is_symlink()
            || !same_file_identity(&metadata, &canonical_metadata)
        {
            return Err(format!(
                "Application {label} '{}' changed while being inspected",
                rel.trim()
            ));
        }
        if !canonical.starts_with(&root) {
            return Err(format!(
                "Application {label} '{}' escapes the application directory",
                rel.trim()
            ));
        }
        path = canonical;
    }
    Ok(path)
}

fn application_relative_components(
    rel: &str,
    label: &str,
) -> Result<Vec<std::ffi::OsString>, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err(format!("Application {label} is required"));
    }
    let rel_path = std::path::Path::new(trimmed);
    if rel_path.is_absolute() {
        return Err(format!("Application {label} must be a relative path"));
    }
    let mut components = Vec::new();
    for component in rel_path.components() {
        match component {
            std::path::Component::Normal(part) => components.push(part.to_os_string()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(format!(
                    "Application {label} '{}' must not contain '..'",
                    trimmed
                ))
            }
            _ => {
                return Err(format!(
                    "Application {label} '{}' must be a relative path",
                    trimmed
                ))
            }
        }
    }
    if components.is_empty() {
        return Err(format!("Application {label} is required"));
    }
    Ok(components)
}

fn prepare_application_relative_file_for_write(
    root: &Path,
    rel: &str,
    label: &str,
) -> Result<PathBuf, String> {
    let root = ensure_application_root_dir(root)?;
    let components = application_relative_components(rel, label)?;
    let (file_name, parents) = components
        .split_last()
        .ok_or_else(|| format!("Application {label} is required"))?;
    let mut parent = root.clone();
    for component in parents {
        parent.push(component);
        match fs::symlink_metadata(&parent) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(format!(
                        "Application {label} '{}' must not contain symlinks",
                        rel.trim()
                    ));
                }
                if !metadata.is_dir() {
                    return Err(format!(
                        "Application {label} '{}' parent is not a directory",
                        rel.trim()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&parent)
                    .map_err(|e| format!("Failed to create application {label} directory: {e}"))?;
            }
            Err(e) => {
                return Err(format!(
                    "Failed to inspect application {label} directory '{}': {e}",
                    parent.display()
                ))
            }
        }
        let metadata = fs::symlink_metadata(&parent).map_err(|e| {
            format!(
                "Failed to inspect application {label} directory '{}': {e}",
                parent.display()
            )
        })?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Application {label} '{}' must not contain symlinks",
                rel.trim()
            ));
        }
        if !metadata.is_dir() {
            return Err(format!(
                "Application {label} '{}' parent is not a directory",
                rel.trim()
            ));
        }
        let canonical = parent.canonicalize().map_err(|e| {
            format!(
                "Failed to inspect application {label} directory '{}': {e}",
                parent.display()
            )
        })?;
        let canonical_metadata = fs::symlink_metadata(&canonical).map_err(|e| {
            format!(
                "Failed to inspect application {label} directory '{}': {e}",
                canonical.display()
            )
        })?;
        if canonical_metadata.file_type().is_symlink()
            || !canonical_metadata.is_dir()
            || !same_file_identity(&metadata, &canonical_metadata)
        {
            return Err(format!(
                "Application {label} '{}' changed while being inspected",
                rel.trim()
            ));
        }
        if !canonical.starts_with(&root) {
            return Err(format!(
                "Application {label} '{}' escapes the application directory",
                rel.trim()
            ));
        }
        parent = canonical;
    }
    let path = parent.join(file_name);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Application {label} '{}' must not contain symlinks",
                rel.trim()
            ));
        }
        if !metadata.is_file() {
            return Err(format!(
                "Application {label} '{}' is not a file",
                rel.trim()
            ));
        }
    }

    Ok(path)
}

fn validate_application_unique_id(
    seen: &mut HashSet<String>,
    id: &str,
    label: &str,
) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() {
        return Err(format!("Application {label} id is required"));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(format!(
            "Application {label} id '{id}' may only contain letters, numbers, '.', '-' and '_'"
        ));
    }
    if !seen.insert(id.to_string()) {
        return Err(format!("Duplicate application {label} id '{id}'"));
    }
    Ok(())
}

fn validate_application_manifest(
    dir: &std::path::Path,
    manifest: &PixieApplicationManifest,
) -> Result<(), String> {
    sanitize_application_id(&manifest.id)?;
    match manifest.schema_version.as_deref() {
        Some(APPLICATION_SCHEMA_VERSION) => {}
        Some(version) => {
            return Err(format!(
                "Unsupported application schemaVersion '{version}', expected '{APPLICATION_SCHEMA_VERSION}'"
            ))
        }
        None => return Err("Application schemaVersion is required".to_string()),
    }
    if manifest.name.trim().is_empty() {
        return Err("Application name is required".to_string());
    }
    let Some(template) = &manifest.template else {
        return Err("Application template is required".to_string());
    };
    if template.id != APPLICATION_DEFAULT_TEMPLATE {
        return Err(format!(
            "Unsupported application template '{}', expected '{}'",
            template.id, APPLICATION_DEFAULT_TEMPLATE
        ));
    }
    validate_application_relative_file(dir, &manifest.entry, "entry")?;
    let Some(agent) = &manifest.agent else {
        return Err("Application agent is required".to_string());
    };
    validate_application_relative_file(dir, agent, "agent")?;

    for permission in &manifest.permissions {
        if !APPLICATION_KNOWN_PERMISSIONS.contains(&permission.as_str()) {
            return Err(format!("Unknown application permission '{permission}'"));
        }
    }

    let mut input_ids = HashSet::new();
    for input in &manifest.inputs {
        validate_application_unique_id(&mut input_ids, &input.id, "input")?;
        if input
            .label
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            return Err(format!(
                "Application input '{}' label is required",
                input.id
            ));
        }
        if !APPLICATION_INPUT_TYPES.contains(&input.field_type.as_str()) {
            return Err(format!(
                "Unsupported application input type '{}' for '{}'",
                input.field_type, input.id
            ));
        }
        if input.field_type == "select" && input.options.as_ref().map(Vec::is_empty).unwrap_or(true)
        {
            return Err(format!(
                "Application select input '{}' must declare options",
                input.id
            ));
        }
    }

    let mut output_ids = HashSet::new();
    for output in &manifest.outputs {
        validate_application_unique_id(&mut output_ids, &output.id, "output")?;
        if output
            .label
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            return Err(format!(
                "Application output '{}' label is required",
                output.id
            ));
        }
        if !APPLICATION_OUTPUT_TYPES.contains(&output.field_type.as_str()) {
            return Err(format!(
                "Unsupported application output type '{}' for '{}'",
                output.field_type, output.id
            ));
        }
    }

    let mut action_ids = HashSet::new();
    for action in &manifest.actions {
        validate_application_unique_id(&mut action_ids, &action.id, "action")?;
        if action
            .label
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            return Err(format!(
                "Application action '{}' label is required",
                action.id
            ));
        }
        let mode = action.mode.as_deref().unwrap_or("agent");
        if !APPLICATION_ACTION_MODES.contains(&mode) {
            return Err(format!(
                "Unsupported application action mode '{}' for '{}'",
                mode, action.id
            ));
        }
        if action.inputs.is_empty() {
            return Err(format!(
                "Application action '{}' must reference at least one input",
                action.id
            ));
        }
        if action.outputs.is_empty() {
            return Err(format!(
                "Application action '{}' must reference at least one output",
                action.id
            ));
        }
        for input in &action.inputs {
            if !input_ids.contains(input) {
                return Err(format!(
                    "Application action '{}' references unknown input '{}'",
                    action.id, input
                ));
            }
        }
        for output in &action.outputs {
            if !output_ids.contains(output) {
                return Err(format!(
                    "Application action '{}' references unknown output '{}'",
                    action.id, output
                ));
            }
        }
    }

    if template.id == APPLICATION_DEFAULT_TEMPLATE
        && (manifest.inputs.is_empty()
            || manifest.outputs.is_empty()
            || manifest.actions.len() != 1)
    {
        return Err(format!(
            "Template '{}' requires at least one input, one output, and exactly one action",
            APPLICATION_DEFAULT_TEMPLATE
        ));
    }

    Ok(())
}

fn load_application_registry(app: &AppHandle) -> Result<PixieApplicationRegistry, String> {
    let path = application_registry_path(app)?;
    let Some(text) = read_application_data_file_if_exists(&path, "registry")? else {
        return Ok(PixieApplicationRegistry::default());
    };
    serde_json::from_str(&text).map_err(|e| format!("Failed to parse application registry: {e}"))
}

fn save_application_registry(
    app: &AppHandle,
    registry: &PixieApplicationRegistry,
) -> Result<(), String> {
    let path = application_registry_path(app)?;
    let json = serde_json::to_string_pretty(registry)
        .map_err(|e| format!("Failed to serialize application registry: {e}"))?;
    atomic_write(&path, &json).map_err(|e| format!("Failed to write application registry: {e}"))
}

fn ensure_path_within_application_source_root(
    path: &Path,
    source_root: &Path,
    label: &str,
) -> Result<PathBuf, String> {
    let source_root = verified_application_directory(source_root, "source root")?;
    let canonical = path.canonicalize().map_err(|e| {
        format!(
            "Failed to inspect application {label} '{}': {e}",
            path.display()
        )
    })?;
    if !canonical.starts_with(source_root) {
        return Err(format!(
            "Application {label} '{}' escapes the application directory",
            path.display()
        ));
    }
    Ok(canonical)
}

fn verified_application_directory(path: &Path, label: &str) -> Result<PathBuf, String> {
    let initial_metadata = fs::symlink_metadata(path).map_err(|e| {
        format!(
            "Failed to inspect application {label} '{}': {e}",
            path.display()
        )
    })?;
    if initial_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application {label} '{}' must not be a symlink",
            path.display()
        ));
    }
    if !initial_metadata.is_dir() {
        return Err(format!(
            "Application {label} '{}' is not a directory",
            path.display()
        ));
    }
    let canonical = path.canonicalize().map_err(|e| {
        format!(
            "Failed to inspect application {label} '{}': {e}",
            path.display()
        )
    })?;
    let canonical_metadata = fs::symlink_metadata(&canonical).map_err(|e| {
        format!(
            "Failed to inspect application {label} '{}': {e}",
            canonical.display()
        )
    })?;
    if canonical_metadata.file_type().is_symlink()
        || !canonical_metadata.is_dir()
        || !same_file_identity(&initial_metadata, &canonical_metadata)
    {
        return Err(format!(
            "Application {label} '{}' changed while being inspected",
            path.display()
        ));
    }
    Ok(canonical)
}

#[cfg(unix)]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(windows)]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    left.file_attributes() == right.file_attributes()
        && left.creation_time() == right.creation_time()
        && left.last_write_time() == right.last_write_time()
        && left.file_size() == right.file_size()
}

#[cfg(not(any(unix, windows)))]
fn same_file_identity(_left: &fs::Metadata, _right: &fs::Metadata) -> bool {
    true
}

fn copy_regular_file_no_symlink_with_root(
    from: &Path,
    to: &Path,
    source_root: &Path,
) -> Result<(), String> {
    let initial_metadata = fs::symlink_metadata(from).map_err(|e| {
        format!(
            "Failed to inspect application file '{}': {e}",
            from.display()
        )
    })?;
    if initial_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            from.display()
        ));
    }
    if !initial_metadata.is_file() {
        return Err(format!(
            "Application path '{}' is not a regular file",
            from.display()
        ));
    }
    let from = ensure_path_within_application_source_root(from, source_root, "file")?;
    let metadata = fs::symlink_metadata(&from).map_err(|e| {
        format!(
            "Failed to inspect application file '{}': {e}",
            from.display()
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            from.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!(
            "Application path '{}' is not a regular file",
            from.display()
        ));
    }
    if !same_file_identity(&initial_metadata, &metadata) {
        return Err(format!(
            "Application file '{}' changed while being inspected",
            from.display()
        ));
    }
    match fs::symlink_metadata(to) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!(
                    "Application install destination '{}' must not contain symlinks",
                    to.display()
                ));
            }
            return Err(format!(
                "Application install destination '{}' already exists",
                to.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Failed to inspect application install destination '{}': {e}",
                to.display()
            ))
        }
    }
    let mut source = open_regular_file_no_symlink(&from)?;
    let source_metadata = source.metadata().map_err(|e| {
        format!(
            "Failed to inspect opened application file '{}': {e}",
            from.display()
        )
    })?;
    if !source_metadata.is_file() {
        return Err(format!(
            "Application path '{}' is not a regular file",
            from.display()
        ));
    }
    if !same_file_identity(&metadata, &source_metadata) {
        return Err(format!(
            "Application file '{}' changed while being opened",
            from.display()
        ));
    }
    let mut dest = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(|e| format!("Failed to create application file '{}': {e}", to.display()))?;
    if let Err(e) = io::copy(&mut source, &mut dest) {
        let _ = fs::remove_file(to);
        return Err(format!(
            "Failed to copy '{}' to '{}': {e}",
            from.display(),
            to.display()
        ));
    }
    fs::set_permissions(to, source_metadata.permissions()).map_err(|e| {
        let _ = fs::remove_file(to);
        format!(
            "Failed to copy permissions from '{}' to '{}': {e}",
            from.display(),
            to.display()
        )
    })
}

#[cfg(unix)]
fn open_regular_file_no_symlink(path: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("Failed to open application file '{}': {e}", path.display()))
}

#[cfg(not(unix))]
fn open_regular_file_no_symlink(path: &Path) -> Result<fs::File, String> {
    fs::File::open(path)
        .map_err(|e| format!("Failed to open application file '{}': {e}", path.display()))
}

#[cfg(unix)]
fn open_new_file_no_symlink(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn open_new_file_no_symlink(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

fn read_regular_file_no_symlink(path: &Path, label: &str) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| {
        format!(
            "Failed to inspect application {label} '{}': {e}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Application {label} '{}' must not contain symlinks",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!(
            "Application {label} '{}' is not a regular file",
            path.display()
        ));
    }
    let mut file = open_regular_file_no_symlink(path)?;
    let opened_metadata = file.metadata().map_err(|e| {
        format!(
            "Failed to inspect opened application {label} '{}': {e}",
            path.display()
        )
    })?;
    if !opened_metadata.is_file() || !same_file_identity(&metadata, &opened_metadata) {
        return Err(format!(
            "Application {label} '{}' changed while being opened",
            path.display()
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| {
        format!(
            "Failed to read application {label} '{}': {e}",
            path.display()
        )
    })?;
    let after_read_metadata = file.metadata().map_err(|e| {
        format!(
            "Failed to inspect opened application {label} '{}': {e}",
            path.display()
        )
    })?;
    if !after_read_metadata.is_file() || !same_file_identity(&opened_metadata, &after_read_metadata)
    {
        return Err(format!(
            "Application {label} '{}' changed while being read",
            path.display()
        ));
    }
    Ok(text)
}

fn copy_dir_recursive_with_root(
    src: &std::path::Path,
    dest: &std::path::Path,
    source_root: &std::path::Path,
) -> Result<(), String> {
    let initial_metadata = fs::symlink_metadata(src)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", src.display()))?;
    if initial_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            src.display()
        ));
    }
    if !initial_metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' is not a directory",
            src.display()
        ));
    }
    let src = ensure_path_within_application_source_root(src, source_root, "directory")?;
    let source_metadata = fs::symlink_metadata(&src)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", src.display()))?;
    if source_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            src.display()
        ));
    }
    if !source_metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' is not a directory",
            src.display()
        ));
    }
    if !same_file_identity(&initial_metadata, &source_metadata) {
        return Err(format!(
            "Application directory '{}' changed while being inspected",
            src.display()
        ));
    }
    match fs::symlink_metadata(dest) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!(
                    "Application install destination '{}' must not contain symlinks",
                    dest.display()
                ));
            }
            if !metadata.is_dir() {
                return Err(format!(
                    "Application install destination '{}' is not a directory",
                    dest.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(dest).map_err(|e| {
                format!(
                    "Failed to create application directory '{}': {e}",
                    dest.display()
                )
            })?;
        }
        Err(e) => {
            return Err(format!(
                "Failed to inspect application install destination '{}': {e}",
                dest.display()
            ))
        }
    }
    let dest_metadata = fs::symlink_metadata(dest)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", dest.display()))?;
    if dest_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application install destination '{}' must not contain symlinks",
            dest.display()
        ));
    }
    if !dest_metadata.is_dir() {
        return Err(format!(
            "Application install destination '{}' is not a directory",
            dest.display()
        ));
    }
    let entries = fs::read_dir(&src)
        .map_err(|e| format!("Failed to read directory '{}': {e}", src.display()))?;
    let after_read_metadata = fs::symlink_metadata(&src)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", src.display()))?;
    if after_read_metadata.file_type().is_symlink()
        || !after_read_metadata.is_dir()
        || !same_file_identity(&source_metadata, &after_read_metadata)
    {
        return Err(format!(
            "Application directory '{}' changed while being read",
            src.display()
        ));
    }
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read directory entry: {e}"))?;
        let file_type = entry
            .file_type()
            .map_err(|e| format!("Failed to inspect directory entry: {e}"))?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if file_type.is_symlink() {
            return Err(format!(
                "Application directory '{}' must not contain symlinks",
                src.display()
            ));
        } else if file_type.is_dir() {
            copy_dir_recursive_with_root(&from, &to, source_root)?;
        } else if file_type.is_file() {
            copy_regular_file_no_symlink_with_root(&from, &to, source_root)?;
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &std::path::Path, dest: &std::path::Path) -> Result<(), String> {
    let initial_metadata = fs::symlink_metadata(src)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", src.display()))?;
    if initial_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            src.display()
        ));
    }
    if !initial_metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' is not a directory",
            src.display()
        ));
    }
    let source_root = src
        .canonicalize()
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", src.display()))?;
    let metadata = fs::symlink_metadata(src)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", src.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            src.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' is not a directory",
            src.display()
        ));
    }
    if !same_file_identity(&initial_metadata, &metadata) {
        return Err(format!(
            "Application directory '{}' changed while being inspected",
            src.display()
        ));
    }
    copy_dir_recursive_with_root(src, dest, &source_root)
}

fn ensure_application_file_has_no_symlink_with_root(
    path: &Path,
    source_root: &Path,
) -> Result<(), String> {
    let initial_metadata = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to inspect file '{}': {e}", path.display()))?;
    if initial_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            path.display()
        ));
    }
    if !initial_metadata.is_file() {
        return Err(format!(
            "Application path '{}' is not a regular file",
            path.display()
        ));
    }
    let path = ensure_path_within_application_source_root(path, source_root, "file")?;
    let metadata = fs::symlink_metadata(&path)
        .map_err(|e| format!("Failed to inspect file '{}': {e}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!(
            "Application path '{}' is not a regular file",
            path.display()
        ));
    }
    if !same_file_identity(&initial_metadata, &metadata) {
        return Err(format!(
            "Application file '{}' changed while being inspected",
            path.display()
        ));
    }
    Ok(())
}

fn ensure_application_dir_has_no_symlinks_with_root(
    dir: &Path,
    source_root: &Path,
) -> Result<(), String> {
    let initial_metadata = fs::symlink_metadata(dir)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", dir.display()))?;
    if initial_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            dir.display()
        ));
    }
    if !initial_metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' is not a directory",
            dir.display()
        ));
    }
    let dir = ensure_path_within_application_source_root(dir, source_root, "directory")?;
    let metadata = fs::symlink_metadata(&dir)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", dir.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            dir.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' is not a directory",
            dir.display()
        ));
    }
    if !same_file_identity(&initial_metadata, &metadata) {
        return Err(format!(
            "Application directory '{}' changed while being inspected",
            dir.display()
        ));
    }
    let entries = fs::read_dir(&dir)
        .map_err(|e| format!("Failed to read directory '{}': {e}", dir.display()))?;
    let after_read_metadata = fs::symlink_metadata(&dir)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", dir.display()))?;
    if after_read_metadata.file_type().is_symlink()
        || !after_read_metadata.is_dir()
        || !same_file_identity(&metadata, &after_read_metadata)
    {
        return Err(format!(
            "Application directory '{}' changed while being read",
            dir.display()
        ));
    }
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read directory entry: {e}"))?;
        let file_type = entry
            .file_type()
            .map_err(|e| format!("Failed to inspect directory entry: {e}"))?;
        if file_type.is_symlink() {
            return Err(format!(
                "Application directory '{}' must not contain symlinks",
                dir.display()
            ));
        }
        if file_type.is_dir() {
            ensure_application_dir_has_no_symlinks_with_root(&entry.path(), source_root)?;
        } else if file_type.is_file() {
            ensure_application_file_has_no_symlink_with_root(&entry.path(), source_root)?;
        }
    }
    Ok(())
}

fn ensure_application_dir_has_no_symlinks(dir: &std::path::Path) -> Result<(), String> {
    let initial_metadata = fs::symlink_metadata(dir)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", dir.display()))?;
    if initial_metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            dir.display()
        ));
    }
    if !initial_metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' is not a directory",
            dir.display()
        ));
    }
    let source_root = dir
        .canonicalize()
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", dir.display()))?;
    let metadata = fs::symlink_metadata(dir)
        .map_err(|e| format!("Failed to inspect directory '{}': {e}", dir.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Application directory '{}' must not contain symlinks",
            dir.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!(
            "Application directory '{}' is not a directory",
            dir.display()
        ));
    }
    if !same_file_identity(&initial_metadata, &metadata) {
        return Err(format!(
            "Application directory '{}' changed while being inspected",
            dir.display()
        ));
    }
    ensure_application_dir_has_no_symlinks_with_root(dir, &source_root)
}

fn application_install_tmp_path(install_root: &std::path::Path, id: &str) -> PathBuf {
    install_root.join(format!(
        ".tmp-{id}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ))
}

fn application_entry_from_manifest(
    app: &AppHandle,
    manifest: PixieApplicationManifest,
    install_path: PathBuf,
    source: PixieApplicationSource,
) -> Result<PixieApplicationEntry, String> {
    let id = sanitize_application_id(&manifest.id)?;
    let data_path =
        ensure_application_data_child_dir(&application_data_root(app)?, &id, "storage")?;
    Ok(PixieApplicationEntry {
        id,
        name: manifest.name,
        version: manifest.version,
        description: manifest.description,
        author: manifest.author,
        template: manifest.template,
        entry: manifest.entry,
        agent: manifest.agent,
        permissions: manifest.permissions,
        inputs: manifest.inputs,
        outputs: manifest.outputs,
        actions: manifest.actions,
        source,
        install_path: install_path.to_string_lossy().to_string(),
        data_path: data_path.to_string_lossy().to_string(),
        installed_at: Utc::now().to_rfc3339(),
    })
}

fn validate_managed_application_install_path(
    install_root: &std::path::Path,
    id: &str,
    install_path: &std::path::Path,
) -> Result<PathBuf, String> {
    let id = sanitize_application_id(id)?;
    let install_root = verified_application_directory(install_root, "install directory")?;
    if install_path.file_name().and_then(|s| s.to_str()) != Some(id.as_str()) {
        return Err(format!(
            "Registered application path '{}' does not match application id '{}'",
            install_path.display(),
            id
        ));
    }
    let canonical_install_path =
        verified_application_directory(install_path, "registered application path")?;
    let parent = install_path.parent().ok_or_else(|| {
        format!(
            "Registered application path '{}' has no parent directory",
            install_path.display()
        )
    })?;
    let parent = verified_application_directory(parent, "registered application parent")?;
    if parent != install_root {
        return Err(format!(
            "Registered application path '{}' escapes the application install directory",
            install_path.display()
        ));
    }
    let direct_install_path = install_root.join(&id);
    if install_path != direct_install_path {
        return Err(format!(
            "Registered application path '{}' must be the direct install path for application id '{}'",
            install_path.display(),
            id
        ));
    }
    if canonical_install_path != direct_install_path {
        return Err(format!(
            "Registered application path '{}' escapes the application install directory",
            install_path.display()
        ));
    }
    Ok(canonical_install_path)
}

fn remove_existing_managed_application_install(
    install_root: &std::path::Path,
    id: &str,
    install_path: &std::path::Path,
) -> Result<(), String> {
    match fs::symlink_metadata(install_path) {
        Ok(_) => {
            let install_path =
                validate_managed_application_install_path(install_root, id, install_path)?;
            fs::remove_dir_all(&install_path)
                .map_err(|e| format!("Failed to replace existing application '{id}': {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "Failed to inspect existing application '{}': {e}",
            install_path.display()
        )),
    }
}

fn registered_application_install_path(
    app: &AppHandle,
    entry: &PixieApplicationEntry,
) -> Result<PathBuf, String> {
    let install_path = PathBuf::from(entry.install_path.trim());
    if install_path.as_os_str().is_empty() {
        return Err(format!(
            "Registered application '{}' has an empty install path",
            entry.id
        ));
    }
    if entry.source.linked == Some(true) {
        if entry.source.source_type != "local-link" {
            return Err(format!(
                "Registered linked application '{}' has invalid source type '{}'",
                entry.id, entry.source.source_type
            ));
        }
        let source_path = entry.source.path.as_deref().ok_or_else(|| {
            format!(
                "Registered linked application '{}' has no source path",
                entry.id
            )
        })?;
        let source_path = PathBuf::from(source_path.trim());
        let source_path = ensure_application_root_dir(&source_path)?;
        let install_path = ensure_application_root_dir(&install_path)?;
        if install_path != source_path {
            return Err(format!(
                "Registered linked application '{}' install path does not match its source path",
                entry.id
            ));
        }
        ensure_application_dir_has_no_symlinks(&install_path)?;
        return Ok(install_path);
    }
    validate_managed_application_install_path(
        &application_install_root(app)?,
        &entry.id,
        &install_path,
    )
}

fn ensure_registered_manifest_id(
    expected_id: &str,
    manifest: &PixieApplicationManifest,
) -> Result<(), String> {
    let manifest_id = sanitize_application_id(&manifest.id)?;
    if manifest_id != expected_id {
        return Err(format!(
            "Installed application manifest id '{}' does not match registry id '{}'",
            manifest_id, expected_id
        ));
    }
    Ok(())
}

fn record_application_run(app: &AppHandle, record: PixieApplicationRunRecord) {
    let Ok(path) = application_runs_path(app) else {
        return;
    };
    let mut runs: Vec<PixieApplicationRunRecord> =
        read_application_data_file_if_exists(&path, "runs")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
    runs.retain(|r| r.id != record.id);
    runs.push(record);
    let keep_from = runs.len().saturating_sub(500);
    runs.drain(0..keep_from);
    if let Ok(json) = serde_json::to_string_pretty(&runs) {
        let _ = atomic_write(&path, &json);
    }
}

#[derive(Debug)]
struct ApplicationOutputParseResult {
    outputs: serde_json::Value,
    status: String,
    error: Option<String>,
}

fn json_fenced_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after_ticks = &rest[start + 3..];
        let language_end = after_ticks
            .find('\n')
            .or_else(|| after_ticks.find('\r'))
            .unwrap_or(after_ticks.len());
        let language = after_ticks[..language_end].trim();
        let after_lang = if language.eq_ignore_ascii_case("json") {
            &after_ticks[language_end..]
        } else if language.is_empty() {
            after_ticks
        } else {
            rest = after_ticks;
            continue;
        };
        let content = after_lang
            .strip_prefix("\r\n")
            .or_else(|| after_lang.strip_prefix('\n'))
            .unwrap_or(after_lang);
        if let Some(end) = content.find("```") {
            blocks.push(content[..end].trim());
            rest = &content[end + 3..];
            continue;
        }
        break;
    }
    blocks
}

fn parse_last_application_json(text: &str) -> Option<serde_json::Value> {
    for block in json_fenced_blocks(text).into_iter().rev() {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(block) {
            return Some(value);
        }
    }
    serde_json::from_str::<serde_json::Value>(text).ok()
}

fn application_action_output_ids(
    action: &PixieApplicationAction,
    manifest: &PixieApplicationManifest,
) -> Vec<String> {
    let manifest_output_ids: HashSet<&str> = manifest
        .outputs
        .iter()
        .map(|output| output.id.as_str())
        .collect();
    action
        .outputs
        .iter()
        .filter(|id| manifest_output_ids.contains(id.as_str()))
        .cloned()
        .collect()
}

fn parse_application_outputs(
    raw: &str,
    action: &PixieApplicationAction,
    manifest: &PixieApplicationManifest,
) -> ApplicationOutputParseResult {
    let declared_output_ids = application_action_output_ids(action, manifest);
    let parsed = parse_last_application_json(raw);
    if let Some(outputs) = parsed
        .as_ref()
        .and_then(|value| value.get("outputs"))
        .and_then(|value| value.as_object())
    {
        let filtered: serde_json::Map<String, serde_json::Value> = declared_output_ids
            .iter()
            .filter_map(|id| outputs.get(id).map(|value| (id.clone(), value.clone())))
            .collect();
        let missing: Vec<String> = declared_output_ids
            .iter()
            .filter(|id| !filtered.contains_key(id.as_str()))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return ApplicationOutputParseResult {
                outputs: serde_json::Value::Object(filtered),
                status: "output_contract_failed".to_string(),
                error: Some(format!(
                    "Application output contract failed: missing output id(s) {}",
                    missing.join(", ")
                )),
            };
        }
        return ApplicationOutputParseResult {
            outputs: serde_json::Value::Object(filtered),
            status: "ok".to_string(),
            error: None,
        };
    }

    let text_output = declared_output_ids.iter().find(|id| {
        manifest
            .outputs
            .iter()
            .find(|output| output.id == **id)
            .map(|output| matches!(output.field_type.as_str(), "markdown" | "text"))
            .unwrap_or(false)
    });
    let Some(id) = text_output else {
        return ApplicationOutputParseResult {
            outputs: serde_json::json!({}),
            status: "output_contract_failed".to_string(),
            error: Some(
                "Application output was not valid contract JSON and no markdown/text output is available for fallback"
                    .to_string(),
            ),
        };
    };
    ApplicationOutputParseResult {
        outputs: serde_json::json!({ id: raw }),
        status: "completed_with_parse_warning".to_string(),
        error: Some(
            "Application output was not valid contract JSON; stored raw result in the first text output"
                .to_string(),
        ),
    }
}

fn build_application_run_prompt(
    manifest: &PixieApplicationManifest,
    action: &PixieApplicationAction,
    agent_instructions: &str,
    inputs: &serde_json::Value,
    data_path: &std::path::Path,
    install_path: &std::path::Path,
) -> Result<String, String> {
    let manifest_json = serde_json::to_string_pretty(manifest)
        .map_err(|e| format!("Failed to serialize application manifest: {e}"))?;
    let inputs_json = serde_json::to_string_pretty(inputs)
        .map_err(|e| format!("Failed to serialize application inputs: {e}"))?;
    let outputs = application_action_output_ids(action, manifest);
    let outputs_json = serde_json::to_string_pretty(&outputs)
        .map_err(|e| format!("Failed to serialize application outputs: {e}"))?;
    Ok(format!(
        "Run Pixie Application action '{action_id}'.\n\n\
Application manifest:\n```json\n{manifest_json}\n```\n\n\
Application agent instructions:\n{agent_instructions}\n\n\
User inputs:\n```json\n{inputs_json}\n```\n\n\
Your working directory (application data path): {data_path}\n\
Application files (read-only reference): {install_path}\n\n\
The application's files are read-only while it is running for its user. \
Inspect them by absolute path if needed, but do not modify them; if you \
need to persist working data, write it under the data path.\n\n\
Return the final answer as exactly one JSON fenced block with this shape:\n```json\n{{\"outputs\": {{}}}}\n```\n\
The outputs object must include these output ids: {outputs_json}.",
        action_id = action.id,
        data_path = data_path.display(),
        install_path = install_path.display()
    ))
}

#[tauri::command]
fn application_ensure_studio_defaults(path: String) -> Result<PixieApplicationEntry, String> {
    let requested_app_dir = PathBuf::from(path.trim());
    let app_dir = ensure_application_root_dir(&requested_app_dir)?;

    let manifest_path =
        prepare_application_relative_file_for_write(&app_dir, APPLICATION_MANIFEST, "manifest")?;
    if !manifest_path.exists() {
        let id = app_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("pixie-application")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .to_string();
        let id = if id.is_empty() {
            "pixie-application".to_string()
        } else {
            id
        };
        let manifest = serde_json::json!({
            "schemaVersion": "0.1",
            "id": id,
            "name": "Pixie Application",
            "version": "0.1.0",
            "description": "An AI-driven application where data, intent, chat, and page state work together.",
            "template": {
                "id": APPLICATION_DEFAULT_TEMPLATE,
                "version": "0.1"
            },
            "entry": "ui/index.html",
            "agent": "agent/instructions.md",
            "permissions": ["ai:model", "storage", "file:read-selected"],
            "inputs": [
                {
                    "id": "sourceData",
                    "label": "Source data",
                    "type": "textarea",
                    "required": false
                },
                {
                    "id": "userIntent",
                    "label": "User intent",
                    "type": "textarea",
                    "required": true
                },
                {
                    "id": "chatMessage",
                    "label": "Chat message",
                    "type": "textarea",
                    "required": true
                },
                {
                    "id": "currentState",
                    "label": "Current app state",
                    "type": "json",
                    "required": false
                }
            ],
            "outputs": [
                {
                    "id": "appState",
                    "label": "Application state",
                    "type": "json",
                    "preview": true
                }
            ],
            "actions": [
                {
                    "id": "design",
                    "label": "Design with AI",
                    "description": "Understand the provided data and update the dynamic application page.",
                    "inputs": ["sourceData", "userIntent", "chatMessage", "currentState"],
                    "outputs": ["appState"],
                    "mode": "agent"
                }
            ]
        });
        let manifest_text = serde_json::to_string_pretty(&manifest)
            .map_err(|e| format!("Failed to serialize default application manifest: {e}"))?;
        atomic_write(&manifest_path, &manifest_text)
            .map_err(|e| format!("Failed to write default application manifest: {e}"))?;
    }

    let mut manifest = read_application_manifest(&app_dir).or_else(|_| {
        let text = read_regular_file_no_symlink(&manifest_path, "manifest")?;
        parse_application_manifest_text(&text)
    })?;
    if manifest.template.is_none() {
        let text = read_regular_file_no_symlink(&manifest_path, "manifest")?;
        let mut value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("Invalid {APPLICATION_MANIFEST}: {e}"))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "template".to_string(),
                serde_json::json!({
                    "id": APPLICATION_DEFAULT_TEMPLATE,
                    "version": "0.1"
                }),
            );
            let updated = serde_json::to_string_pretty(&value)
                .map_err(|e| format!("Failed to serialize application manifest: {e}"))?;
            atomic_write(&manifest_path, &updated)
                .map_err(|e| format!("Failed to update application manifest: {e}"))?;
            manifest.template = Some(PixieApplicationTemplateRef {
                id: APPLICATION_DEFAULT_TEMPLATE.to_string(),
                version: Some("0.1".to_string()),
            });
        }
    }

    let entry_path =
        prepare_application_relative_file_for_write(&app_dir, &manifest.entry, "entry")?;
    if !entry_path.exists() {
        let html = r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <title>Pixie AI Application</title>
    <style>
      :root { color-scheme: light; font-family: Inter, ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }
      * { box-sizing: border-box; }
      body { margin: 0; background: #f7f4ee; color: #23262d; }
      main { min-height: 100vh; display: grid; grid-template-columns: minmax(280px, 360px) 1fr; }
      aside { border-right: 1px solid #d8d1c4; background: #fffaf2; padding: 18px; display: flex; flex-direction: column; gap: 14px; }
      section { min-width: 0; padding: 28px; overflow: auto; }
      h1, h2, h3, p { margin: 0; }
      h1 { font-size: 22px; line-height: 1.15; font-weight: 720; letter-spacing: 0; }
      h2 { font-size: 28px; line-height: 1.15; font-weight: 740; letter-spacing: 0; }
      h3 { font-size: 15px; font-weight: 680; letter-spacing: 0; }
      p, textarea, input, button { font: inherit; }
      .muted { color: #6c6f78; line-height: 1.5; }
      .field { display: grid; gap: 7px; }
      label { font-size: 12px; font-weight: 680; color: #4a4d55; }
      textarea, input[type="file"] { width: 100%; border: 1px solid #d8d1c4; border-radius: 8px; background: #ffffff; color: #23262d; padding: 10px; outline: none; }
      textarea:focus { border-color: #246bfe; box-shadow: 0 0 0 3px rgba(36, 107, 254, 0.12); }
      textarea { min-height: 96px; resize: vertical; line-height: 1.45; }
      .chat { margin-top: auto; display: grid; gap: 8px; }
      .chat textarea { min-height: 86px; }
      button { border: 0; border-radius: 8px; background: #246bfe; color: #fff; padding: 10px 12px; font-weight: 680; cursor: pointer; }
      button:disabled { opacity: 0.55; cursor: not-allowed; }
      .status { min-height: 18px; font-size: 12px; color: #6c6f78; }
      .canvas { max-width: 1040px; margin: 0 auto; display: grid; gap: 22px; }
      .hero { border-bottom: 1px solid #d8d1c4; padding-bottom: 18px; display: grid; gap: 10px; }
      .grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 12px; }
      .card { border: 1px solid #d8d1c4; border-radius: 8px; background: #fffdf8; padding: 14px; display: grid; gap: 8px; min-height: 112px; }
      .section { display: grid; gap: 8px; padding: 16px 0; border-bottom: 1px solid #e2dacc; }
      .script { white-space: pre-wrap; background: #23262d; color: #f7f4ee; border-radius: 8px; padding: 14px; line-height: 1.55; }
      .chips { display: flex; flex-wrap: wrap; gap: 8px; }
      .chip { border: 1px solid #c7d7ff; background: #eef4ff; color: #174aaf; border-radius: 999px; padding: 6px 9px; font-size: 12px; }
      @media (max-width: 760px) {
        main { grid-template-columns: 1fr; }
        aside { border-right: 0; border-bottom: 1px solid #d8d1c4; }
        section { padding: 18px; }
        .grid { grid-template-columns: 1fr; }
      }
    </style>
  </head>
  <body>
    <main>
      <aside>
        <div>
          <h1>AI Application MVP</h1>
          <p class="muted">Add data, describe the outcome, then chat with AI to reshape the live page.</p>
        </div>
        <div class="field">
          <label for="file">Data file</label>
          <input id="file" type="file" />
        </div>
        <div class="field">
          <label for="data">Data preview</label>
          <textarea id="data" placeholder="Paste book text, notes, research, customer data, or any source material."></textarea>
        </div>
        <div class="field">
          <label for="intent">Application logic</label>
          <textarea id="intent" placeholder="Example: Help me share this book with friends through a beautiful guide, key ideas, quotes, and a short talk track."></textarea>
        </div>
        <div class="chat">
          <label for="message">Chat</label>
          <textarea id="message" placeholder="Ask AI to understand the data, design the page, or revise the content."></textarea>
          <button id="run">Ask AI</button>
          <div id="status" class="status"></div>
        </div>
      </aside>
      <section>
        <div class="canvas">
          <div class="hero">
            <h2 id="title">Untitled AI application</h2>
            <p id="brief" class="muted">The page will be generated from your data and chat instructions.</p>
          </div>
          <div id="cards" class="grid"></div>
          <div id="sections"></div>
          <div>
            <h3>Share script</h3>
            <div id="script" class="script">Ask AI to create a shareable narrative.</div>
          </div>
          <div>
            <h3>Next actions</h3>
            <div id="followups" class="chips"></div>
          </div>
        </div>
      </section>
    </main>
    <script>
      const state = {
        title: "Book sharing assistant",
        brief: "Upload or paste a book, describe how you want to share it, then ask AI to design this page.",
        cards: [
          { title: "Source", body: "Waiting for book content or notes." },
          { title: "Intent", body: "Tell the app who the sharing is for and what feeling it should create." }
        ],
        sections: [],
        shareScript: "Ask AI to create a shareable narrative.",
        followups: ["Extract key ideas", "Design a reading guide", "Write a 3-minute talk"]
      };

      const dataEl = document.getElementById("data");
      const intentEl = document.getElementById("intent");
      const messageEl = document.getElementById("message");
      const statusEl = document.getElementById("status");
      const runEl = document.getElementById("run");

      function applyState(next) {
        if (!next || typeof next !== "object") return;
        Object.assign(state, next);
        document.getElementById("title").textContent = state.title || "Untitled AI application";
        document.getElementById("brief").textContent = state.brief || "";
        document.getElementById("cards").innerHTML = (state.cards || []).map((card) =>
          `<article class="card"><h3>${escapeHtml(card.title || "")}</h3><p class="muted">${escapeHtml(card.body || "")}</p></article>`
        ).join("");
        document.getElementById("sections").innerHTML = (state.sections || []).map((item) =>
          `<div class="section"><h3>${escapeHtml(item.title || "")}</h3><p class="muted">${escapeHtml(item.body || "")}</p></div>`
        ).join("");
        document.getElementById("script").textContent = state.shareScript || "";
        document.getElementById("followups").innerHTML = (state.followups || []).map((item) =>
          `<span class="chip">${escapeHtml(String(item))}</span>`
        ).join("");
        try {
          localStorage.setItem("pixie-ai-app-state", JSON.stringify(state));
        } catch {
          // Sandboxed Pixie previews may not expose persistent browser storage.
        }
        reportState();
      }

      // Report the current state to the Pixie host so the system-level chat
      // can attach it as `currentState` for continuity across runs.
      function reportState() {
        try {
          window.parent.postMessage({ type: "pixie-application-state", state: state }, "*");
        } catch {
          // Host messaging unavailable — non-fatal.
        }
      }

      function escapeHtml(value) {
        return String(value).replace(/[&<>"']/g, (ch) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#039;" }[ch]));
      }

      document.getElementById("file").addEventListener("change", async (event) => {
        const file = event.target.files && event.target.files[0];
        if (!file) return;
        dataEl.value = await file.text();
      });

      runEl.addEventListener("click", () => {
        const requestId = `${Date.now()}-${Math.random().toString(16).slice(2)}`;
        runEl.disabled = true;
        statusEl.textContent = "AI is updating the application...";
        window.parent.postMessage({
          type: "pixie-application-run",
          requestId,
          actionId: "design",
          inputs: {
            sourceData: dataEl.value,
            userIntent: intentEl.value,
            chatMessage: messageEl.value,
            currentState: state
          }
        }, "*");
      });

      window.addEventListener("message", (event) => {
        const message = event.data || {};
        if (message.type === "pixie-application-state-update") {
          // A run triggered elsewhere (e.g. the system floating chat) produced
          // new outputs — merge them into the page state and re-render.
          try {
            const output = message.outputs && message.outputs.appState;
            applyState(typeof output === "string" ? JSON.parse(output) : output);
          } catch (error) {
            statusEl.textContent = `Could not apply the updated state: ${error}`;
          }
          return;
        }
        if (message.type !== "pixie-application-run-result") return;
        runEl.disabled = false;
        if (message.error) {
          statusEl.textContent = message.error;
          return;
        }
        try {
          const output = message.record && message.record.outputs && message.record.outputs.appState;
          applyState(typeof output === "string" ? JSON.parse(output) : output);
          statusEl.textContent = "Application updated.";
        } catch (error) {
          statusEl.textContent = `AI returned state that could not be rendered: ${error}`;
        }
      });

      try {
        const saved = localStorage.getItem("pixie-ai-app-state");
        applyState(JSON.parse(saved || "null") || state);
      } catch {
        applyState(state);
      }
    </script>
  </body>
</html>
"#;
        atomic_write(&entry_path, html)
            .map_err(|e| format!("Failed to write default application entry: {e}"))?;
    }

    if let Some(agent) = &manifest.agent {
        let agent_path = prepare_application_relative_file_for_write(&app_dir, agent, "agent")?;
        if !agent_path.exists() {
            let instructions = r#"# Pixie AI Application Agent

You power an AI-native application. The app is not a static page: it accepts user data, follows the user's intent, and updates a dynamic page state through chat.

When action `design` runs:
- Read `sourceData` as the user's uploaded or pasted data.
- Read `userIntent` as the product logic for how the data should be transformed or shared.
- Read `chatMessage` as the latest instruction.
- Read `currentState` as the page state you may preserve, revise, or replace.
- Return one JSON fenced block only, with `outputs.appState`.

`outputs.appState` must be an object with this shape:
- `title`: short page title
- `brief`: one paragraph explaining the generated experience
- `cards`: array of objects with `title` and `body`
- `sections`: array of objects with `title` and `body`
- `shareScript`: a practical narrative the user can share
- `followups`: array of short next actions the user can ask for

Favor concrete, useful output grounded in the provided data. If the data is thin, make the best useful first draft and ask for the next missing input through `followups`.
"#;
            atomic_write(&agent_path, instructions)
                .map_err(|e| format!("Failed to write default agent instructions: {e}"))?;
        }
    }

    ensure_application_dir_has_no_symlinks(&app_dir)?;
    let manifest = read_application_manifest(&app_dir)?;
    let source = PixieApplicationSource {
        source_type: "local-link".to_string(),
        url: None,
        path: Some(app_dir.to_string_lossy().to_string()),
        branch: None,
        commit: git_commit(&app_dir),
        linked: Some(true),
    };
    Ok(PixieApplicationEntry {
        id: sanitize_application_id(&manifest.id)?,
        name: manifest.name,
        version: manifest.version,
        description: manifest.description,
        author: manifest.author,
        template: manifest.template,
        entry: manifest.entry,
        agent: manifest.agent,
        permissions: manifest.permissions,
        inputs: manifest.inputs,
        outputs: manifest.outputs,
        actions: manifest.actions,
        source,
        install_path: app_dir.to_string_lossy().to_string(),
        data_path: app_dir.to_string_lossy().to_string(),
        installed_at: Utc::now().to_rfc3339(),
    })
}

#[tauri::command]
fn application_studio_entry_path(path: String) -> Result<String, String> {
    let app_dir = ensure_application_root_dir(&PathBuf::from(path.trim()))?;
    let manifest = read_application_manifest(&app_dir)?;
    let entry_path = validate_application_relative_file(&app_dir, &manifest.entry, "entry")?;
    Ok(entry_path.to_string_lossy().to_string())
}

fn upsert_application_registry(
    app: &AppHandle,
    entry: PixieApplicationEntry,
) -> Result<PixieApplicationEntry, String> {
    let mut registry = load_application_registry(app)?;
    registry.apps.retain(|a| a.id != entry.id);
    registry.apps.push(entry.clone());
    registry.apps.sort_by_key(|a| a.name.to_lowercase());
    save_application_registry(app, &registry)?;
    Ok(entry)
}

fn normalize_github_source(source: &str) -> Result<String, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("GitHub source is required".to_string());
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("git@")
    {
        return Ok(trimmed.to_string());
    }
    if trimmed.split('/').count() == 2 {
        return Ok(format!("https://github.com/{trimmed}.git"));
    }
    Err("Use a GitHub owner/repo, HTTPS git URL, or SSH git URL".to_string())
}

fn git_commit(path: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if commit.is_empty() {
        None
    } else {
        Some(commit)
    }
}

#[tauri::command]
fn application_list(app: AppHandle) -> Result<Vec<PixieApplicationEntry>, String> {
    Ok(load_application_registry(&app)?.apps)
}

#[tauri::command]
fn application_install_local(
    path: String,
    link: bool,
    app: AppHandle,
) -> Result<PixieApplicationEntry, String> {
    let source_path = ensure_application_root_dir(&PathBuf::from(path.trim()))?;
    let manifest = read_application_manifest(&source_path)?;
    ensure_application_dir_has_no_symlinks(&source_path)?;
    let id = sanitize_application_id(&manifest.id)?;
    let install_path = if link {
        source_path.clone()
    } else {
        let root = application_install_root(&app)?;
        let dest = root.join(&id);
        let tmp = application_install_tmp_path(&root, &id);
        if tmp.exists() {
            return Err(format!(
                "Temporary application install directory '{}' already exists",
                tmp.display()
            ));
        }
        if let Err(e) = copy_dir_recursive(&source_path, &tmp) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
        remove_existing_managed_application_install(&root, &id, &dest)?;
        fs::rename(&tmp, &dest).map_err(|e| {
            let _ = fs::remove_dir_all(&tmp);
            format!("Failed to install application '{id}': {e}")
        })?;
        dest
    };
    let source = PixieApplicationSource {
        source_type: if link { "local-link" } else { "local" }.to_string(),
        url: None,
        path: Some(source_path.to_string_lossy().to_string()),
        branch: None,
        commit: git_commit(&source_path),
        linked: Some(link),
    };
    let entry = application_entry_from_manifest(&app, manifest, install_path, source)?;
    upsert_application_registry(&app, entry)
}

#[tauri::command]
fn application_install_github(
    source: String,
    branch: Option<String>,
    app: AppHandle,
) -> Result<PixieApplicationEntry, String> {
    let repo = normalize_github_source(&source)?;
    let root = application_install_root(&app)?;
    let tmp = application_install_tmp_path(&root, "github");
    if tmp.exists() {
        return Err(format!(
            "Temporary application install directory '{}' already exists",
            tmp.display()
        ));
    }
    let mut args = vec!["clone".to_string(), "--depth".to_string(), "1".to_string()];
    if let Some(branch_name) = branch.as_ref().map(|b| b.trim()).filter(|b| !b.is_empty()) {
        args.push("--branch".to_string());
        args.push(branch_name.to_string());
    }
    args.push(repo.clone());
    args.push(tmp.to_string_lossy().to_string());
    let output = std::process::Command::new("git")
        .args(&args)
        .output()
        .map_err(|e| format!("Failed to run git clone: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("git clone failed: {}", stderr.trim()));
    }

    let manifest = match read_application_manifest(&tmp) {
        Ok(m) => m,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
    };
    let id = sanitize_application_id(&manifest.id)?;
    if let Err(e) = ensure_application_dir_has_no_symlinks(&tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    let dest = root.join(&id);
    remove_existing_managed_application_install(&root, &id, &dest)?;
    fs::rename(&tmp, &dest).map_err(|e| {
        let _ = fs::remove_dir_all(&tmp);
        format!("Failed to install application '{id}': {e}")
    })?;
    let source = PixieApplicationSource {
        source_type: "github".to_string(),
        url: Some(repo),
        path: None,
        branch,
        commit: git_commit(&dest),
        linked: Some(false),
    };
    let entry = application_entry_from_manifest(&app, manifest, dest, source)?;
    upsert_application_registry(&app, entry)
}

#[tauri::command]
fn application_uninstall(id: String, app: AppHandle) -> Result<(), String> {
    let id = sanitize_application_id(&id)?;
    let mut registry = load_application_registry(&app)?;
    let Some(existing) = registry.apps.iter().find(|a| a.id == id).cloned() else {
        return Ok(());
    };
    let install_path_to_remove = if existing.source.linked != Some(true) {
        let install_path = PathBuf::from(existing.install_path.trim());
        match fs::symlink_metadata(&install_path) {
            Ok(_) => Some(registered_application_install_path(&app, &existing)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(format!(
                    "Failed to inspect application install path '{}': {e}",
                    install_path.display()
                ))
            }
        }
    } else {
        None
    };
    registry.apps.retain(|a| a.id != id);
    save_application_registry(&app, &registry)?;
    if let Some(install_path) = install_path_to_remove {
        fs::remove_dir_all(&install_path)
            .map_err(|e| format!("Failed to remove application files: {e}"))?;
    }
    Ok(())
}

#[tauri::command]
fn application_open(id: String, app: AppHandle) -> Result<(), String> {
    let id = sanitize_application_id(&id)?;
    let registry = load_application_registry(&app)?;
    let entry = registry
        .apps
        .iter()
        .find(|a| a.id == id)
        .ok_or_else(|| format!("Application '{id}' is not installed"))?;
    let install_path = registered_application_install_path(&app, entry)?;
    let manifest = read_application_manifest(&install_path)?;
    ensure_registered_manifest_id(&id, &manifest)?;
    let entry_path = validate_application_relative_file(&install_path, &manifest.entry, "entry")?;
    open_file_external(&entry_path)
}

#[tauri::command]
fn application_entry_content(id: String, app: AppHandle) -> Result<String, String> {
    let id = sanitize_application_id(&id)?;
    let registry = load_application_registry(&app)?;
    let entry = registry
        .apps
        .iter()
        .find(|item| item.id == id)
        .ok_or_else(|| format!("Application '{id}' is not installed"))?;
    let install_path = registered_application_install_path(&app, entry)?;
    let manifest = read_application_manifest(&install_path)?;
    ensure_registered_manifest_id(&id, &manifest)?;
    let entry_path = validate_application_relative_file(&install_path, &manifest.entry, "entry")?;
    read_regular_text_file_no_symlink_limited(&entry_path, 2_000_000)
}

#[allow(clippy::too_many_arguments)] // engine + model overrides keep the two call sites uniform
/// A chat message is the user's complete instruction. Other required string
/// inputs the app declares (e.g. the default template's `userIntent`) have no
/// separate chat-side source, so the chat message stands in for any that are
/// missing or empty rather than failing validation on an empty filler.
fn satisfy_chat_required_inputs(
    action: &PixieApplicationAction,
    input_obj: &mut serde_json::Map<String, serde_json::Value>,
) {
    let Some(chat_message) = input_obj
        .get("chatMessage")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return;
    };
    for input_id in &action.inputs {
        if input_id == "chatMessage" || input_id == "currentState" {
            continue;
        }
        let is_empty_string = match input_obj.get(input_id) {
            None | Some(serde_json::Value::Null) => true,
            Some(serde_json::Value::String(s)) => s.trim().is_empty(),
            _ => false,
        };
        if is_empty_string {
            input_obj.insert(input_id.clone(), serde_json::json!(chat_message));
        }
    }
}

/// Resolve an action id to a manifest action. The reserved id "chat" picks
/// the action the system-level floating chat should drive: an explicit `chat`
/// action if declared, else the first action accepting a `chatMessage` input,
/// else the app's only action. Any other id must match exactly.
fn resolve_application_action(
    manifest: &PixieApplicationManifest,
    action_id: &str,
) -> Result<PixieApplicationAction, String> {
    if action_id != "chat" {
        return manifest
            .actions
            .iter()
            .find(|a| a.id == action_id)
            .cloned()
            .ok_or_else(|| format!("Application action '{action_id}' does not exist"));
    }
    let explicit = manifest.actions.iter().find(|a| a.id == "chat");
    if let Some(action) = explicit {
        return Ok(action.clone());
    }
    let has_chat_message = |action: &PixieApplicationAction| {
        action.inputs.iter().any(|i| i == "chatMessage")
            || manifest
                .inputs
                .iter()
                .any(|input| input.id == "chatMessage")
    };
    if let Some(action) = manifest.actions.iter().find(|a| has_chat_message(a)) {
        return Ok(action.clone());
    }
    if manifest.actions.len() == 1 {
        return Ok(manifest.actions[0].clone());
    }
    Err("Application has no action for chat".to_string())
}

/// Everything needed to run an action that is derived from locating the
/// installed application (as opposed to the caller-supplied run parameters).
struct ApplicationLoadContext {
    install_path: PathBuf,
    manifest: PixieApplicationManifest,
    source_commit: Option<String>,
}

async fn run_application_action(
    app: AppHandle,
    id: String,
    action_id: String,
    inputs: serde_json::Value,
    engine: Option<String>,
    model: Option<String>,
    load: ApplicationLoadContext,
) -> Result<PixieApplicationRunRecord, String> {
    let id = sanitize_application_id(&id)?;
    let action = resolve_application_action(&load.manifest, &action_id)?;
    let mut input_obj = inputs
        .as_object()
        .ok_or_else(|| "Application inputs must be an object".to_string())?
        .clone();
    if action_id == "chat" {
        satisfy_chat_required_inputs(&action, &mut input_obj);
    }
    for input_id in &action.inputs {
        let field = load
            .manifest
            .inputs
            .iter()
            .find(|input| &input.id == input_id)
            .ok_or_else(|| {
                format!(
                    "Application action '{}' references unknown input '{}'",
                    action.id, input_id
                )
            })?;
        if field.required.unwrap_or(false) {
            let missing = match input_obj.get(input_id) {
                None | Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::String(s)) => s.trim().is_empty(),
                Some(serde_json::Value::Array(items)) => items.is_empty(),
                _ => false,
            };
            if missing {
                return Err(format!("Application input '{}' is required", field.id));
            }
        }
    }

    let agent = load
        .manifest
        .agent
        .as_deref()
        .ok_or_else(|| "Application agent is required".to_string())?;
    let agent_path = validate_application_relative_file(&load.install_path, agent, "agent")?;
    let agent_instructions = read_regular_file_no_symlink(&agent_path, "agent")?;
    let run_id = uuid::Uuid::new_v4().to_string();
    let engine_id = normalize_engine_id(engine.as_deref().unwrap_or("builtin"))
        .map_err(|e| e.to_string())?
        .to_string();
    let model_override = model.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let data_path =
        ensure_application_data_child_dir(&application_data_root(&app)?, &id, "storage")?;
    let prompt = build_application_run_prompt(
        &load.manifest,
        &action,
        &agent_instructions,
        &serde_json::Value::Object(input_obj.clone()),
        &data_path,
        &load.install_path,
    )?;
    let started = Utc::now();
    // Use-mode runs are read-only: the agent works from the app's data
    // directory, never the install directory, so even an engine without a
    // read-only tool enforcement cannot rewrite the app itself.
    let data_path_string = data_path.to_string_lossy().to_string();

    let run_result: Result<String, String> = if engine_id == "builtin" {
        let api_key = engine::builtin::get_api_key();
        if api_key.is_empty() {
            Err(engine::builtin::NO_API_KEY_ERROR.to_string())
        } else {
            let base_url = engine::builtin::get_base_url();
            let mut session = BuiltinSession::new_readonly(
                &run_id,
                model_override,
                &data_path_string,
                &api_key,
                base_url.as_deref(),
            );
            // Stream progress to the caller — a 15+ second agent turn with a
            // silent spinner feels like a frozen page.
            let app_for_stream = app.clone();
            let run_id_for_stream = run_id.clone();
            let mut stream_text = String::new();
            let mut stream_error = false;
            let emit = |event: NormalizedEvent| {
                match &event {
                    NormalizedEvent::TextDelta { text, .. } => stream_text.push_str(text),
                    NormalizedEvent::Error { .. } => stream_error = true,
                    _ => {}
                }
                let _ = app_for_stream.emit(
                    "application-run-event",
                    serde_json::json!({
                        "run_id": run_id_for_stream,
                        "event": match &event {
                            NormalizedEvent::TextDelta { text, event_type } => serde_json::json!({
                                "kind": "text", "text": text, "event_type": event_type,
                            }),
                            NormalizedEvent::ThinkingText { content } => serde_json::json!({
                                "kind": "thinking", "text": content,
                            }),
                            NormalizedEvent::Tool(tool) => serde_json::json!({
                                "kind": "tool", "id": tool.id,
                            }),
                            NormalizedEvent::Error { message } => serde_json::json!({
                                "kind": "error", "message": message,
                            }),
                            _ => serde_json::json!({"kind": "other"}),
                        },
                    }),
                );
            };
            match session.run_turn(&prompt, &[], emit).await {
                Ok((text, false)) => Ok(text),
                Ok((_, true)) | Err(_) if stream_error && !stream_text.is_empty() => {
                    Ok(stream_text)
                }
                Ok((text, true)) => Err(if text.trim().is_empty() {
                    "Application agent returned an error event".to_string()
                } else {
                    text
                }),
                Err(e) => Err(e.to_string()),
            }
        }
    } else if engine::acp::is_acp_engine_id(&engine_id) {
        // ACP agent: run through the shared ACP session path. Read-only
        // enforcement isn't available over ACP; the cwd is the app data
        // directory, so the app's own files can't be rewritten.
        log::warn!(
            "[applications] engine {engine_id} has no read-only headless mode through ACP; \
             running with default permissions confined to the app data directory"
        );
        let app_for_stream = app.clone();
        let run_id_for_stream = run_id.clone();
        let mut stream_text = String::new();
        match run_acp_headless_turn(
            &app,
            &engine_id,
            &format!("application:{run_id}"),
            &prompt,
            Some(data_path_string.as_str()),
            None,
            |events| {
                for evt in events {
                    if let NormalizedEvent::TextDelta { text, .. } = evt {
                        stream_text.push_str(text);
                    }
                }
                let _ = app_for_stream.emit(
                    "application-run-event",
                    serde_json::json!({
                        "run_id": run_id_for_stream,
                        "events": events.iter().map(|evt| match evt {
                            NormalizedEvent::TextDelta { text, event_type } => serde_json::json!({
                                "kind": "text", "text": text, "event_type": event_type,
                            }),
                            NormalizedEvent::ThinkingText { content } => serde_json::json!({
                                "kind": "thinking", "text": content,
                            }),
                            NormalizedEvent::Tool(tool) => serde_json::json!({
                                "kind": "tool", "id": tool.id,
                            }),
                            NormalizedEvent::Error { message } => serde_json::json!({
                                "kind": "error", "message": message,
                            }),
                            _ => serde_json::json!({"kind": "other"}),
                        }).collect::<Vec<_>>(),
                    }),
                );
            },
        )
        .await
        {
            AcpHeadlessOutcome::Done(text) => Ok(text),
            AcpHeadlessOutcome::Errored(msg) => Err(msg),
            AcpHeadlessOutcome::Stopped => Err("Application agent turn was cancelled".to_string()),
        }
    } else {
        Err(format!(
            "Application agent engine '{engine_id}' is not an available agent"
        ))
    };

    let finished = Utc::now();
    let (mut status, raw_result, mut error) = match run_result {
        Ok(text) => ("ok".to_string(), text, None),
        Err(message) => ("error".to_string(), String::new(), Some(message)),
    };
    let outputs = if status == "ok" {
        let parsed_outputs = parse_application_outputs(&raw_result, &action, &load.manifest);
        status = parsed_outputs.status;
        error = parsed_outputs.error;
        parsed_outputs.outputs
    } else {
        serde_json::json!({})
    };
    let record = PixieApplicationRunRecord {
        id: run_id,
        app_id: id,
        app_name: load.manifest.name,
        app_version: load.manifest.version,
        source_commit: load.source_commit,
        action_id: action.id,
        engine: engine_id,
        model: model_override.map(str::to_string),
        inputs: serde_json::Value::Object(input_obj),
        outputs,
        raw_result,
        status,
        error,
        started_at: started.to_rfc3339(),
        finished_at: finished.to_rfc3339(),
    };
    record_application_run(&app, record.clone());
    Ok(record)
}

#[tauri::command]
async fn application_run(
    id: String,
    action_id: String,
    inputs: serde_json::Value,
    engine: Option<String>,
    model: Option<String>,
    app: AppHandle,
) -> Result<PixieApplicationRunRecord, String> {
    let id = sanitize_application_id(&id)?;
    let registry = load_application_registry(&app)?;
    let entry = registry
        .apps
        .iter()
        .find(|a| a.id == id)
        .cloned()
        .ok_or_else(|| format!("Application '{id}' is not installed"))?;
    let install_path = registered_application_install_path(&app, &entry)?;
    let manifest = read_application_manifest(&install_path)?;
    ensure_registered_manifest_id(&id, &manifest)?;
    let source_commit = git_commit(&install_path).or(entry.source.commit);
    run_application_action(
        app,
        id,
        action_id,
        inputs,
        engine,
        model,
        ApplicationLoadContext {
            install_path,
            manifest,
            source_commit,
        },
    )
    .await
}

#[tauri::command]
async fn application_studio_run(
    path: String,
    action_id: String,
    inputs: serde_json::Value,
    engine: Option<String>,
    model: Option<String>,
    app: AppHandle,
) -> Result<PixieApplicationRunRecord, String> {
    let app_dir = ensure_application_root_dir(&PathBuf::from(path.trim()))?;
    ensure_application_dir_has_no_symlinks(&app_dir)?;
    let manifest = read_application_manifest(&app_dir)?;
    let id = sanitize_application_id(&manifest.id)?;
    let source_commit = git_commit(&app_dir);
    run_application_action(
        app,
        id,
        action_id,
        inputs,
        engine,
        model,
        ApplicationLoadContext {
            install_path: app_dir,
            manifest,
            source_commit,
        },
    )
    .await
}

#[tauri::command]
fn application_runs(app: AppHandle) -> Result<Vec<PixieApplicationRunRecord>, String> {
    let path = application_runs_path(&app)?;
    let Some(text) = read_application_data_file_if_exists(&path, "runs")? else {
        return Ok(vec![]);
    };
    serde_json::from_str(&text).map_err(|e| format!("Invalid application runs: {e}"))
}

#[tauri::command]
async fn get_default_workspace_path(app: AppHandle) -> Result<String, String> {
    // A user-configured override (Settings) wins; otherwise default to ~/.pixie.
    if let Some(custom) = load_default_workspace_override(&app) {
        let dir = std::path::Path::new(&custom);
        let dir = ensure_directory_no_symlink(dir, "Default workspace")
            .map_err(|e| format!("cannot use '{custom}' as default workspace: {e}"))?;
        return Ok(dir.to_string_lossy().to_string());
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| "cannot determine home directory".to_string())?;
    let dir = std::path::Path::new(&home).join(".pixie");
    let dir = ensure_directory_no_symlink(&dir, "Default workspace")
        .map_err(|e| format!("failed to create ~/.pixie: {e}"))?;
    Ok(dir.to_string_lossy().to_string())
}

/// Configure the default working directory from Settings. `None` (or an empty
/// string) clears the override so the default falls back to `~/.pixie`. The
/// chosen folder is created if needed so it is usable as an agent CWD. This is
/// config-only: it does not move or modify existing workspaces.
#[tauri::command]
async fn set_default_workspace_path(path: Option<String>, app: AppHandle) -> Result<(), String> {
    match path {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                persist_default_workspace_override(&app, &None);
                return Ok(());
            }
            let dir = ensure_directory_no_symlink(Path::new(&trimmed), "Default workspace")
                .map_err(|e| format!("cannot use '{trimmed}' as default workspace: {e}"))?;
            persist_default_workspace_override(&app, &Some(dir.to_string_lossy().to_string()));
        }
        None => {
            persist_default_workspace_override(&app, &None);
        }
    }
    Ok(())
}

/// Open a native folder picker and return the chosen path, or `None` if the
/// user cancelled. Unlike `select_workspace`, it has no side effects.
#[tauri::command]
async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    Ok(app
        .dialog()
        .file()
        .blocking_pick_folder()
        .map(|d| d.to_string()))
}

#[tauri::command]
async fn set_active_workspace(
    path: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let path = ensure_directory_no_symlink(Path::new(&path), "Workspace")?
        .to_string_lossy()
        .to_string();
    let mut workspace = state.workspace.lock().await;
    *workspace = Some(path);
    Ok(())
}

#[tauri::command]
async fn set_engine_model_config(
    engine: String,
    config: HashMap<String, String>,
) -> Result<(), String> {
    engine::set_engine_model_config(&engine, config);
    Ok(())
}

/// Called by the frontend when the user changes the per-conversation model
/// override in the InputBar dropdown. Updates the backend model state and, for
/// an ACP agent with a live session, switches the model on it in place.
#[tauri::command]
async fn update_conversation_model(
    conversation_id: String,
    model: Option<String>,
    engine: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let engine_id = match engine.as_deref() {
        Some(e) => engine::normalize_engine_id(e).map_err(|e| e.to_string())?,
        None => normalize_engine_id(
            &conversation_engine_id(&state.conversation_engines, &conversation_id)
                .await
                .unwrap_or_else(|| "builtin".to_string()),
        )
        .map_err(|e| e.to_string())?,
    };

    // Update the engine binding first (ensures entry exists).
    bind_conversation_engine(&state.conversation_engines, &conversation_id, engine_id).await;

    // Store the model override.
    engine::set_conversation_model(&state.conversation_engines, &conversation_id, model.clone())
        .await;

    log::info!(
        "[set_conversation_model] conv_id={}, engine={}, model={:?}",
        conversation_id,
        engine_id,
        model
    );

    // ACP agents: apply the model on the LIVE session via
    // `session/set_config_option` — the ACP-native equivalent of typing /model
    // in the CLI. No kill/respawn: ACP sessions survive model switches. A
    // session that isn't up yet just persists the choice; the next
    // send_message applies it as the initial config option. If the live
    // application fails (agent rejected the value), keep the persisted choice
    // and let the respawn path retry, but surface the error.
    if engine::acp::is_acp_engine_id(engine_id) {
        if let Some(value) = model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            let mut sessions = state.acp_sessions.lock().await;
            if let Some(session) = sessions.get_mut(&conversation_id) {
                if session.is_alive() && session.acp_session_id.is_some() {
                    let wanted = serde_json::Value::String(value.to_string());
                    // Skip the round-trip when the agent already reports this
                    // value as current.
                    let already = session
                        .model_option()
                        .and_then(|m| m.current().cloned())
                        .map(|c| engine::acp::value_to_config_string(&c) == value)
                        .unwrap_or(false);
                    if !already {
                        session
                            .set_config_option("model", &wanted)
                            .await
                            .map_err(|e| {
                                log::warn!(
                                    "[set_conversation_model] live set_config_option failed for {conversation_id}: {e}"
                                );
                                e.to_string()
                            })?;
                        log::info!(
                            "[set_conversation_model] live model switch applied for conv {conversation_id}: {value}"
                        );
                    }
                }
            }
        }
        return Ok(());
    }

    // Builtin: nothing to tear down — the next turn creates/uses a session
    // with the stored model.
    Ok(())
}

#[tauri::command]
async fn stop_generation(
    conversation_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    // Builtin engine: cancel through the token map — NOT the sessions lock.
    // The turn task holds that lock for the entire turn, so a stop that
    // waited on it would queue behind the turn it means to cancel and only
    // "work" after the turn finished naturally. Cancelling the token makes
    // the in-flight agent stream abort immediately; the turn task detects
    // it (was_cancelled) and emits agent-stopped. The session stays in the
    // map so the conversation's transcript survives for the next turn.
    {
        let token = {
            let Ok(cancels) = state.builtin_cancels.lock() else {
                return Ok(());
            };
            cancels.get(&conversation_id).cloned()
        };
        if let Some(token) = token {
            log::info!(
                "[stop_generation] cancelling builtin turn for conv {}",
                conversation_id
            );
            token.cancel();
            return Ok(());
        }
    }

    // ACP agents: cancel the in-flight prompt turn via session/cancel, then
    // answer any pending permission requests with `cancelled` (spec-required).
    {
        let acp_sessions = state.acp_sessions.clone();
        let mut sessions = acp_sessions.lock().await;
        if let Some(session) = sessions.get_mut(&conversation_id) {
            log::info!(
                "[stop_generation] cancelling ACP turn for conv {}",
                conversation_id
            );
            // Mark the turn stopped BEFORE cancelling so the reader's EOF/crash
            // path finalizes silently.
            state
                .stopped_convs
                .lock()
                .await
                .insert(conversation_id.clone());
            if let Err(e) = session.cancel().await {
                log::warn!("[stop_generation] ACP session/cancel failed: {}", e);
            }
            session.cancel_pending_permissions().await;
            // The turn ends via the cancelled stopReason; kill_registry entry
            // is dropped by the turn task when the response arrives.
            return Ok(());
        }
    }

    Ok(())
}

/// Respond to a permission request from the agent.
/// When the agent sends `session/request_permission`, the frontend shows
/// a confirmation card. This command answers that pending request on the
/// live ACP session with the stored allow-ish / reject-ish option id — ACP
/// answers carry only the chosen option, there is no free-text field.
#[tauri::command]
async fn respond_permission(
    conversation_id: String,
    allow: bool,
    app: AppHandle,
) -> Result<(), String> {
    // ACP agents: answer the oldest pending session/request_permission with
    // the stored option id. (The frontend passes only the conversation id.)
    let acp_sessions = state_acp_sessions_ref(&app);
    if let Some(session) = acp_sessions.lock().await.get_mut(&conversation_id) {
        if !session.is_alive() {
            return Err("Session is no longer alive".to_string());
        }
        let request_id = session
            .first_pending_permission()
            .ok_or_else(|| "No pending ACP permission request".to_string())?;
        return session
            .respond_permission(request_id, allow)
            .await
            .map_err(|e| format!("Failed to send ACP permission response: {}", e));
    }
    Err(format!(
        "No live agent session found for conversation {conversation_id}"
    ))
}

/// Kill the conversation's live ACP session and drop its remembered
/// agent-side session id, so the next message starts with empty context while
/// the chat display/history stays intact. Returns None — the agent assigns a
/// new session id on the next spawn.
#[tauri::command]
async fn reset_session(
    app: AppHandle,
    conversation_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<Option<String>, String> {
    // Kill the ACP session (if any) and drop the entry so the next
    // send_message spawns fresh. The remembered agent-side ACP session id is
    // cleared too — resuming it would restore the very context the user asked
    // to discard. Mark any in-flight turn stopped so it finalizes silently on
    // the kill-induced EOF.
    {
        let mut acp_sessions = state.acp_sessions.lock().await;
        if let Some(session) = acp_sessions.get_mut(&conversation_id) {
            log::info!(
                "[reset_session] killing ACP session for conv {}",
                conversation_id
            );
            let _ = app.emit(
                "agent-stopped",
                ResponseStopped {
                    conversation_id: conversation_id.clone(),
                },
            );
            state
                .stopped_convs
                .lock()
                .await
                .insert(conversation_id.clone());
            session.kill().await;
            acp_sessions.remove(&conversation_id);
        }
    }
    state.kill_registry.lock().await.remove(&conversation_id);
    clear_session_id(&state.conversation_engines, &conversation_id).await;
    Ok(None)
}

#[tauri::command]
async fn select_workspace(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;

    let dir = app.dialog().file().blocking_pick_folder();
    match dir {
        Some(path) => {
            let path = ensure_directory_no_symlink(Path::new(&path.to_string()), "Workspace")?;
            let path_str = path.to_string_lossy().to_string();
            let mut workspace = state.workspace.lock().await;
            *workspace = Some(path_str.clone());
            // Persist
            persist_workspace(&app, &path_str);
            Ok(Some(path_str))
        }
        None => Ok(None),
    }
}

/// Open a multi-select file picker and return the chosen absolute paths.
/// Used by the composer's "attach file" button. Returns `None` if the user
/// cancelled, otherwise one string per picked file (in selection order).
#[tauri::command]
async fn pick_files(app: AppHandle) -> Result<Option<Vec<String>>, String> {
    use tauri_plugin_dialog::DialogExt;
    let files = app.dialog().file().blocking_pick_files();
    Ok(files.map(|vec| vec.into_iter().map(|f| f.to_string()).collect()))
}

/// Persist a pasted screenshot/image to disk and return its absolute path.
///
/// The webview can only hand us clipboard image data as bytes over IPC; to keep
/// that compact the frontend base64-encodes the Blob. We decode here, write it
/// under `<data_dir>/pasted-images/`, and hand the path back so the composer can
/// stage it as an attachment (→ `@mention`) exactly like a dragged-in file.
/// The path lives outside the workspace, so it is sent as an absolute `@mention`
/// (engines run with permissions bypassed, so reading it is allowed).
#[tauri::command]
async fn save_pasted_image(app: AppHandle, data: String, ext: String) -> Result<String, String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let bytes = STANDARD
        .decode(data.as_bytes())
        .map_err(|e| format!("Invalid base64 image data: {e}"))?;
    if bytes.is_empty() {
        return Err("Empty image data".to_string());
    }
    let dir =
        ensure_application_data_subdir(&get_data_dir(&app)?, "pasted-images", "pasted images")?;
    let safe_ext = {
        let e = ext.trim().trim_start_matches('.').to_lowercase();
        if e.is_empty() || e.len() > 12 || !e.chars().all(|c| c.is_ascii_alphanumeric()) {
            "png".to_string()
        } else {
            e
        }
    };
    let path = dir.join(format!("pasted-{}.{}", uuid::Uuid::new_v4(), safe_ext));
    let mut file = open_new_file_no_symlink(&path)
        .map_err(|e| format!("Failed to create pasted image '{}': {e}", path.display()))?;
    file.write_all(&bytes)
        .map_err(|e| format!("Failed to write pasted image '{}': {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("Failed to flush pasted image '{}': {e}", path.display()))?;
    Ok(path.to_string_lossy().to_string())
}

/// Interactive screen-region capture for the companion pet ("look at my
/// screen"): runs macOS `screencapture -i` so the USER draws the region —
/// the selection gesture is the authorization (no ambient full-screen
/// capture). The image lands under `<data_dir>/captures/` and the path is
/// returned to stage as an attachment, exactly like a dragged-in file.
/// `None` = the user pressed ESC / cancelled the selection.
#[tauri::command]
async fn capture_screen_region(app: AppHandle) -> Result<Option<String>, String> {
    let dir = ensure_application_data_subdir(&get_data_dir(&app)?, "captures", "captures")?;
    let path = dir.join(format!("capture-{}.png", uuid::Uuid::new_v4()));
    // -i interactive region selection; -x no shutter sound. Blocking is fine:
    // the command lives exactly as long as the user's selection gesture.
    let status = tokio::process::Command::new("screencapture")
        .arg("-i")
        .arg("-x")
        .arg(&path)
        .status()
        .await
        .map_err(|e| format!("Failed to launch screencapture: {e}"))?;
    if !status.success() || !path.exists() {
        // Cancelled selection leaves no file — a non-event, not an error.
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }
    Ok(Some(path.to_string_lossy().to_string()))
}

/// Read the system clipboard as plain text for the companion pet. Returns
/// `None` when the clipboard is empty or holds non-text content. Only
/// invoked from an explicit menu gesture — the pet never polls the
/// clipboard on its own.
#[tauri::command]
async fn read_clipboard_text() -> Result<Option<String>, String> {
    let output = tokio::process::Command::new("pbpaste")
        .output()
        .await
        .map_err(|e| format!("Failed to launch pbpaste: {e}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return Ok(None);
    }
    // Sanity bound: a giant clipboard dump would swamp the pet prompt.
    const MAX_CLIPBOARD_CHARS: usize = 8_000;
    Ok(Some(truncate_plain_chars(&text, MAX_CLIPBOARD_CHARS)))
}

/// Menu click-away state for the companion: (is the KEY window ours — i.e.
/// the companion window itself —, cursor is inside the companion window's
/// frame). The pet window is a borderless floater whose APP-level focus is
/// meaningless (the main window shares the bundle), so the "clicked
/// elsewhere" signal must be WINDOW-level: is the companion the key window,
/// and where is the cursor.
#[derive(serde::Serialize)]
#[cfg(target_os = "macos")]
pub struct MenuClickState {
    pub companion_is_key: bool,
    pub cursor_inside: bool,
}

#[tauri::command]
#[cfg(target_os = "macos")]
fn menu_click_state(app: AppHandle) -> Option<MenuClickState> {
    unsafe {
        if let Some(win) = app.get_webview_window("companion") {
            let ns_window: &objc2_app_kit::NSWindow = &*win.ns_window().ok()?.cast();
            let companion_is_key = ns_window.isKeyWindow();
            let mouse = objc2_app_kit::NSEvent::mouseLocation();
            let frame = ns_window.frame();
            let cursor_inside = mouse.x >= frame.origin.x
                && mouse.x <= frame.origin.x + frame.size.width
                && mouse.y >= frame.origin.y
                && mouse.y <= frame.origin.y + frame.size.height;
            Some(MenuClickState {
                companion_is_key,
                cursor_inside,
            })
        } else {
            None
        }
    }
}

#[tauri::command]
#[cfg(not(target_os = "macos"))]
fn menu_click_state(_app: AppHandle) -> Option<()> {
    None
}

/// Char-boundary-safe truncation for clipboard text (multi-byte safe).
fn truncate_plain_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

#[tauri::command]
async fn get_workspace(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<WorkspaceInfo, String> {
    let workspace = state.workspace.lock().await;
    match workspace.as_ref() {
        Some(path) => {
            let path = ensure_directory_no_symlink(Path::new(path), "Workspace")?
                .to_string_lossy()
                .to_string();
            let name = PathBuf::from(&path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string());
            Ok(WorkspaceInfo {
                path: Some(path),
                name,
            })
        }
        None => {
            // Try loading from persisted storage
            drop(workspace);
            let loaded = load_workspace(&app);
            if let Some(ref path) = loaded {
                let path = ensure_directory_no_symlink(Path::new(path), "Workspace")?
                    .to_string_lossy()
                    .to_string();
                let mut workspace = state.workspace.lock().await;
                *workspace = Some(path.clone());
                let name = PathBuf::from(&path)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string());
                Ok(WorkspaceInfo {
                    path: Some(path.clone()),
                    name,
                })
            } else {
                Ok(WorkspaceInfo {
                    path: None,
                    name: None,
                })
            }
        }
    }
}

/// Load `config.json`, or `None` when the file does not exist yet (first run).
#[tauri::command]
async fn load_app_config(app: AppHandle) -> Result<Option<AppConfig>, String> {
    let Some(content) = read_local_data_file_if_exists(&app, APP_CONFIG_FILE, "config")? else {
        return Ok(None);
    };
    // Tolerate a corrupted/partial file by falling back to defaults rather than
    // bricking the app on a bad read.
    let config: AppConfig = serde_json::from_str(&content).unwrap_or_default();
    Ok(Some(config))
}

/// Persist the full app config to `config.json` atomically.
///
/// `acp_agents` is backend-owned (written only by `save_acp_agents`, whose
/// payload always round-trips it), so a generic save that arrives without the
/// field — e.g. every frontend save, whose wire schema doesn't carry it — must
/// inherit the previously persisted value instead of clobbering it with `None`.
#[tauri::command]
async fn save_app_config(config: AppConfig, app: AppHandle) -> Result<(), String> {
    let path = local_data_file_path(&app, APP_CONFIG_FILE, "config")?;
    let mut config = config;
    if config.acp_agents.is_none() {
        if let Some(persisted) = read_local_data_file_if_exists(&app, APP_CONFIG_FILE, "config")?
            .and_then(|c| serde_json::from_str::<AppConfig>(&c).ok())
            .and_then(|c| c.acp_agents)
        {
            config.acp_agents = Some(persisted);
        }
    }
    let json = serde_json::to_string_pretty(&config)
        .map_err(|e| format!("Failed to serialize config: {e}"))?;
    atomic_write(&path, &json)
}

/// Fire-and-forget: summarize a conversation and write an Obsidian note.
/// Returns immediately after spawning a background task; errors are logged,
/// never surfaced to the caller.
#[tauri::command]
// Argument count is fixed by the IPC wire format shared with the frontend
// invoke() call sites (App.tsx / useChat.ts); folding them into a struct
// would change the command's serialized shape.
#[allow(clippy::too_many_arguments)]
async fn summarize_conversation(
    _app: AppHandle,
    conversation_id: String,
    workspace_path: Option<String>,
    title: Option<String>,
    vault_path: Option<String>,
    engine: Option<String>,
    transcript: String,
    force_overwrite: Option<bool>,
) -> Result<(), String> {
    let input = summarizer::SummarizeInput {
        conversation_id,
        vault_path,
        workspace_path,
        title_hint: title.unwrap_or_default(),
        engine,
        transcript,
        force_overwrite: force_overwrite.unwrap_or(false),
    };
    tokio::spawn(async move {
        if let Err(e) = summarizer::summarize_with_guard(input).await {
            log::error!("[summarize] top-level: {e:#}");
        }
    });
    Ok(())
}

/// Backfill: iterate history, find conversations without existing KB notes,
/// and return the list of (conversation_id, workspace_id, title) that need
/// summarization. The frontend then builds transcripts and calls
/// summarize_conversation for each one.
#[tauri::command]
async fn backfill_list(
    app: AppHandle,
    vault_path: Option<String>,
) -> Result<Vec<BackfillEntry>, String> {
    let data_dir = get_data_dir(&app)?;
    let vault = match vault_path.as_deref() {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => data_dir.join("kb"),
    };
    let pixie_dir = ensure_vault_pixie_dir_no_symlink(&vault)?;

    // Collect existing conversation IDs from the vault.
    let mut existing_ids = std::collections::HashSet::new();
    if pixie_dir.exists() {
        if let Ok(entries) = fs::read_dir(&pixie_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                // Extract convId from pattern *-<convId>.md
                if let Some(conv_id) = name
                    .strip_suffix(".md")
                    .and_then(|s| s.rsplit_once('-').map(|(_, id)| id.to_string()))
                {
                    existing_ids.insert(conv_id);
                }
            }
        }
    }

    // Load history and find missing entries.
    let mut missing = Vec::new();
    if let Some(content) = read_local_data_file_if_exists(&app, HISTORY_FILE, "history")? {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<HistoryEntry>(line) {
                let conv = &entry.conversation;
                let conv_id = conv.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let title = conv.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let _engine = conv
                    .get("engine")
                    .and_then(|v| v.as_str())
                    .unwrap_or("builtin");

                if conv_id.is_empty() || existing_ids.contains(conv_id) {
                    continue;
                }
                // Skip conversations with no messages.
                let msg_count = conv
                    .get("messages")
                    .and_then(|m| m.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                if msg_count == 0 {
                    continue;
                }

                missing.push(BackfillEntry {
                    conversation_id: conv_id.to_string(),
                    workspace_id: entry.workspace_id.clone(),
                    title: title.to_string(),
                });
            }
        }
    }

    Ok(missing)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackfillEntry {
    conversation_id: String,
    workspace_id: String,
    title: String,
}

/// Search the knowledge base with a BM25 query. Returns ranked results.
#[tauri::command]
async fn search_kb(
    _app: AppHandle,
    query: String,
    vault_path: Option<String>,
) -> Result<Vec<search::index::SearchResult>, String> {
    let vault = match vault_path.as_deref() {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => default_vault_dir(),
    };
    let vault = ensure_vault_dir_no_symlink(&vault)?;
    ensure_vault_pixie_dir_no_symlink(&vault)?;
    search::search(&query, &vault, 10)
        .await
        .map_err(|e| e.to_string())
}

/// Rebuild the search index (e.g. after new notes are written).
#[tauri::command]
async fn index_kb(
    _app: AppHandle,
    vault_path: Option<String>,
) -> Result<search::index::SearchIndexStats, String> {
    let vault = match vault_path.as_deref() {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => default_vault_dir(),
    };
    let vault = ensure_vault_dir_no_symlink(&vault)?;
    ensure_vault_pixie_dir_no_symlink(&vault)?;
    search::rebuild_index(&vault)
        .await
        .map_err(|e| e.to_string())
}

/// Return the effective vault path: the configured `vaultPath` if set, otherwise
/// the default `<data_dir>/kb`. Returns `None` if the data dir cannot be resolved.
#[tauri::command]
async fn get_default_vault_path(_app: AppHandle) -> Result<Option<String>, String> {
    // Place the default vault under the user's Documents directory so it's
    // visible in Finder and can be synced via iCloud.  Falls back to the
    // app data directory if Documents isn't available.
    let kb = default_vault_dir();
    let kb = ensure_vault_dir_no_symlink(&kb)?;
    Ok(Some(kb.to_string_lossy().into_owned()))
}

/// Initialize a knowledge-base vault directory — ensures `.obsidian/` metadata
/// exists so the folder is recognized as an Obsidian vault.  Call this when the
/// user changes the vault path in Settings, so the vault is ready before they
/// first click "Open in Obsidian" or save a conversation.
#[tauri::command]
async fn initialize_kb_vault(vault_path: Option<String>) -> Result<(), String> {
    let path = match vault_path.as_deref() {
        Some(p) if !p.trim().is_empty() => p.to_string(),
        _ => default_vault_dir().to_string_lossy().into_owned(),
    };
    // Write .obsidian/ metadata.
    ensure_obsidian_vault(&path)?;
    Ok(())
}

/// Open the vault's Pixie/ subdirectory in the system file manager.
#[tauri::command]
async fn open_vault_folder(_app: AppHandle, vault_path: Option<String>) -> Result<(), String> {
    let vault = match vault_path.as_deref() {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => default_vault_dir(),
    };
    let pixie_dir = ensure_vault_pixie_dir_no_symlink(&vault)?;
    // Ensure the directory exists so Finder/Explorer doesn't open a missing path.
    #[cfg(target_os = "macos")]
    {
        tokio::process::Command::new("open")
            .arg(&pixie_dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
    }
    #[cfg(target_os = "windows")]
    {
        tokio::process::Command::new("explorer")
            .arg(&pixie_dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
    }
    #[cfg(target_os = "linux")]
    {
        tokio::process::Command::new("xdg-open")
            .arg(&pixie_dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
    }
    Ok(())
}

/// Check whether Obsidian is installed on this machine.
#[tauri::command]
fn check_obsidian_installed() -> bool {
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/Applications/Obsidian.app").exists()
    }
    #[cfg(target_os = "windows")]
    {
        // Common install paths on Windows.
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        PathBuf::from(&local)
            .join("Obsidian")
            .join("Obsidian.exe")
            .exists()
            || PathBuf::from("C:\\Program Files\\Obsidian\\Obsidian.exe").exists()
    }
    #[cfg(target_os = "linux")]
    {
        // Check common Linux paths: AppImage, flatpak, or direct install.
        PathBuf::from("/usr/bin/obsidian").exists()
            || PathBuf::from("/usr/local/bin/obsidian").exists()
            || PathBuf::from("/opt/Obsidian/obsidian").exists()
            || PathBuf::from(
                "/var/lib/flatpak/app/md.obsidian.Obsidian/current/active/files/obsidian",
            )
            .exists()
    }
}

/// Open the vault in Obsidian by registering it in Obsidian's vault list and
/// then using the `obsidian://open?vault=<name>` URI.
///
/// Obsidian identifies vaults by name (typically the folder name), but it must
/// first know about the vault — the vault must be in Obsidian's vault registry
/// (`obsidian.json`).  This function ensures the vault is registered before
/// attempting to open it.
#[tauri::command]
async fn open_vault_in_obsidian(vault_path: Option<String>) -> Result<(), String> {
    if !check_obsidian_installed() {
        return Err("Obsidian is not installed. Download it from https://obsidian.md".to_string());
    }
    let vault_path = match vault_path.as_deref() {
        Some(p) if !p.trim().is_empty() => p.to_string(),
        _ => default_vault_dir().to_string_lossy().into_owned(),
    };

    // 1. Ensure .obsidian/ exists so Obsidian recognizes this as a valid vault.
    ensure_obsidian_vault(&vault_path)?;
    let vault_path = ensure_vault_dir_no_symlink(Path::new(&vault_path))?;
    let vault_name = vault_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Pixie".to_string());
    let vault_path = vault_path.to_string_lossy().to_string();

    // 2. Register the vault in Obsidian's vault list so it appears in the
    // vault switcher even after a restart.
    register_vault_in_obsidian(&vault_path, &vault_name).await?;

    // 3. Open the vault folder directly with Obsidian (by path, not by name).
    //    The obsidian://open?vault=<name> URL scheme relies on Obsidian's
    //    in-memory vault cache which may be stale if Obsidian is already
    //    running.  Opening the folder path directly is more reliable.
    #[cfg(target_os = "macos")]
    {
        tokio::process::Command::new("open")
            .arg(&vault_path)
            .arg("-a")
            .arg("Obsidian")
            .spawn()
            .map_err(|e| format!("Failed to open Obsidian: {e}"))?;
    }
    #[cfg(target_os = "windows")]
    {
        // On Windows, use Obsidian's executable path to open the vault folder.
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let obsidian_exe = PathBuf::from(&local).join("Obsidian").join("Obsidian.exe");
        let fallback = PathBuf::from("C:\\Program Files\\Obsidian\\Obsidian.exe");
        let exe = if obsidian_exe.exists() {
            obsidian_exe
        } else {
            fallback
        };
        tokio::process::Command::new(exe.to_string_lossy().as_ref())
            .arg(&vault_path)
            .spawn()
            .map_err(|e| format!("Failed to open Obsidian: {e}"))?;
    }
    #[cfg(target_os = "linux")]
    {
        tokio::process::Command::new("obsidian")
            .arg(&vault_path)
            .spawn()
            .map_err(|e| format!("Failed to open Obsidian: {e}"))?;
    }
    Ok(())
}

/// Ensure the vault directory has `.obsidian/` metadata so Obsidian recognizes
/// it as a valid vault.  Idempotent — safe to call multiple times; creates
/// `app.json` and `appearance.json` only when missing.
pub(crate) fn ensure_obsidian_vault(vault_path: &str) -> Result<(), String> {
    let vault = ensure_vault_dir_no_symlink(Path::new(vault_path))?;
    let obsidian_dir = vault.join(".obsidian");
    ensure_directory_no_symlink(&obsidian_dir, "Obsidian metadata directory")
        .map_err(|e| format!("Cannot create .obsidian: {e}"))?;

    let vault_name = vault
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Pixie".to_string());

    let app_json = obsidian_dir.join("app.json");
    match fs::symlink_metadata(&app_json) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "Cannot write symlink app.json: {}",
                app_json.display()
            ));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(format!("app.json is not a file: {}", app_json.display()));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            atomic_write(&app_json, &format!("{{\"vaultName\":\"{vault_name}\"}}"))
                .map_err(|e| format!("Cannot write app.json: {e}"))?;
        }
        Err(e) => return Err(format!("Cannot inspect app.json: {e}")),
    }
    let appearance_json = obsidian_dir.join("appearance.json");
    match fs::symlink_metadata(&appearance_json) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "Cannot write symlink appearance.json: {}",
                appearance_json.display()
            ));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(format!(
                "appearance.json is not a file: {}",
                appearance_json.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            atomic_write(&appearance_json, "{}")
                .map_err(|e| format!("Cannot write appearance.json: {e}"))?;
        }
        Err(e) => return Err(format!("Cannot inspect appearance.json: {e}")),
    }
    Ok(())
}

/// Read Obsidian's vault registry (`obsidian.json`), add our vault if it's
/// not already listed, and write the updated config back.
async fn register_vault_in_obsidian(vault_path: &str, _vault_name: &str) -> Result<(), String> {
    let base = directories::BaseDirs::new().ok_or("Cannot find home directory")?;

    // Obsidian stores its config in different locations per platform.
    #[cfg(target_os = "macos")]
    let obsidian_config = base
        .home_dir()
        .join("Library")
        .join("Application Support")
        .join("obsidian")
        .join("obsidian.json");
    #[cfg(target_os = "windows")]
    let obsidian_config = base.config_dir().join("obsidian").join("obsidian.json");
    #[cfg(target_os = "linux")]
    let obsidian_config = base.config_dir().join("obsidian").join("obsidian.json");

    // If obsidian.json doesn't exist (Obsidian never launched), create the
    // config directory and a minimal registry with our vault.  This avoids the
    // "vault not found" error that would otherwise occur when we try to open
    // via obsidian://open?vault=<name> without a registration entry.
    if fs::symlink_metadata(&obsidian_config)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(format!(
            "Cannot use symlink obsidian.json: {}",
            obsidian_config.display()
        ));
    }
    if !obsidian_config.exists() {
        if let Some(parent) = obsidian_config.parent() {
            ensure_directory_no_symlink(parent, "Obsidian config directory")?;
        }
        let vault_id = &uuid::Uuid::new_v4().to_string()[..16];
        let entry = serde_json::json!({
            "path": vault_path,
            "ts": chrono::Utc::now().timestamp(),
        });
        let config = serde_json::json!({
            "vaults": { vault_id: entry }
        });
        let content = serde_json::to_string_pretty(&config)
            .map_err(|e| format!("Cannot serialize obsidian.json: {e}"))?;
        atomic_write(&obsidian_config, &content)
            .map_err(|e| format!("Cannot create obsidian.json: {e}"))?;
        log::info!("[obsidian] created obsidian.json with vault registration");
        return Ok(());
    }

    let content = read_regular_file_no_symlink(&obsidian_config, "obsidian config")
        .map_err(|e| format!("Cannot read obsidian.json: {e}"))?;

    let mut config: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("Cannot parse obsidian.json: {e}"))?;

    // Check if our vault path is already in the vaults map.
    if let Some(vaults) = config.get("vaults").and_then(|v| v.as_object()) {
        let already_registered = vaults.values().any(|v| {
            v.get("path")
                .and_then(|p| p.as_str())
                .map(|p| p == vault_path)
                .unwrap_or(false)
        });
        if already_registered {
            return Ok(());
        }
    }

    // Generate a unique vault ID (16 hex chars, matching Obsidian's format).
    let vault_id = &uuid::Uuid::new_v4().to_string()[..16];

    let entry = serde_json::json!({
        "path": vault_path,
        "ts": chrono::Utc::now().timestamp(),
    });

    if let Some(vaults) = config.get_mut("vaults").and_then(|v| v.as_object_mut()) {
        vaults.insert(vault_id.to_string(), entry);
    } else {
        let mut vaults = serde_json::Map::new();
        vaults.insert(vault_id.to_string(), entry);
        config["vaults"] = serde_json::Value::Object(vaults);
    }

    let updated = serde_json::to_string_pretty(&config)
        .map_err(|e| format!("Cannot serialize obsidian.json: {e}"))?;

    atomic_write(&obsidian_config, &updated)
        .map_err(|e| format!("Cannot write obsidian.json: {e}"))?;

    Ok(())
}

/// Load every conversation from `history.jsonl`. The file is an append-only
/// log: each line is either a full `HistoryEntry` (upsert) or a tombstone
/// `{"delete": "<conversation-id>"}`. Lines are replayed in order (last write
/// wins), so history survives restarts even though saves only append the
/// conversations that CHANGED. Malformed lines are skipped so a single bad
/// line can't prevent startup.
#[tauri::command]
async fn load_history(app: AppHandle) -> Result<Vec<HistoryEntry>, String> {
    let Some(content) = read_local_data_file_if_exists(&app, HISTORY_FILE, "history")? else {
        return Ok(vec![]);
    };
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, HistoryEntry> = HashMap::new();
    let mut total_lines: usize = 0;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        total_lines += 1;
        // Tombstone line: `{"delete": "<conversation-id>"}`.
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(id) = v.get("delete").and_then(|x| x.as_str()) {
                by_id.remove(id);
                continue;
            }
        }
        if let Ok(entry) = serde_json::from_str::<HistoryEntry>(line) {
            if let Some(id) = entry.conversation.get("id").and_then(|x| x.as_str()) {
                if !by_id.contains_key(id) {
                    order.push(id.to_string());
                }
                by_id.insert(id.to_string(), entry);
            }
        }
    }
    let entries: Vec<HistoryEntry> = order.iter().filter_map(|id| by_id.remove(id)).collect();
    // Compact the log once more than 500 stale lines accumulate, so a
    // long-lived history file doesn't compound across sessions. Loading
    // already paid for the full read, so the rewrite here is amortized.
    if total_lines > entries.len() + 500 {
        let path = local_data_file_path(&app, HISTORY_FILE, "history")?;
        let mut out = String::new();
        for entry in &entries {
            let line = serde_json::to_string(entry)
                .map_err(|e| format!("Failed to serialize history entry: {e}"))?;
            out.push_str(&line);
            out.push('\n');
        }
        atomic_write(&path, &out)?;
    }
    Ok(entries)
}

/// Overwrite `history.jsonl` with one JSON line per entry (full snapshot).
/// Kept for the one-shot localStorage migration; the steady-state path is
/// `save_history_patch` (append-only), which avoids rewriting the entire file
/// on every turn.
#[tauri::command]
async fn save_history(entries: Vec<HistoryEntry>, app: AppHandle) -> Result<(), String> {
    let path = local_data_file_path(&app, HISTORY_FILE, "history")?;
    let mut out = String::new();
    for entry in &entries {
        let line = serde_json::to_string(entry)
            .map_err(|e| format!("Failed to serialize history entry: {e}"))?;
        out.push_str(&line);
        out.push('\n');
    }
    atomic_write(&path, &out)
}

/// Incremental history write: appends only the conversations that changed
/// (plus tombstones for deleted ids) instead of rewriting the whole file.
/// Compaction happens in `load_history` (replaying the log already paid for
/// the read, so the occasional rewrite there is amortized).
#[derive(Debug, Deserialize)]
struct HistoryPatch {
    #[serde(default)]
    upserts: Vec<HistoryEntry>,
    #[serde(default)]
    remove_ids: Vec<String>,
}

#[tauri::command]
async fn save_history_patch(patch: HistoryPatch, app: AppHandle) -> Result<(), String> {
    let out = render_history_patch(&patch)?;
    if out.is_empty() {
        return Ok(());
    }
    let path = local_data_file_path(&app, HISTORY_FILE, "history")?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
    file.write_all(out.as_bytes())
        .map_err(|e| format!("Failed to append to {}: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("Failed to flush {}: {e}", path.display()))
}

/// The lines `save_history_patch` appends: one upsert line per changed
/// conversation, then one `{"delete": "<id>"}` tombstone per removed id.
/// Empty when there is nothing to write.
fn render_history_patch(patch: &HistoryPatch) -> Result<String, String> {
    let mut out = String::new();
    for entry in &patch.upserts {
        let line = serde_json::to_string(entry)
            .map_err(|e| format!("Failed to serialize history entry: {e}"))?;
        out.push_str(&line);
        out.push('\n');
    }
    for id in &patch.remove_ids {
        let id = serde_json::to_string(id)
            .map_err(|e| format!("Failed to serialize history tombstone: {e}"))?;
        out.push_str(&format!("{{\"delete\":{id}}}\n"));
    }
    Ok(out)
}

#[cfg(test)]
mod history_patch_tests {
    use super::*;

    /// What Tauri does for `async fn save_history_patch(patch: HistoryPatch, ..)`:
    /// it takes `payload.get("patch")` and deserializes that value into
    /// `HistoryPatch` (`CommandItem::parse` + the blanket `CommandArg` impl).
    /// `CommandItem` wraps a live `InvokeMessage` (needs a webview), so the
    /// lookup is reproduced here rather than run through Tauri itself.
    fn extract_patch(payload: &serde_json::Value) -> Result<HistoryPatch, String> {
        match payload.get("patch") {
            Some(value) => serde_json::from_value(value.clone()).map_err(|e| e.to_string()),
            None => Err("command save_history_patch missing required key patch".to_string()),
        }
    }

    fn frontend_args() -> serde_json::Value {
        // Exactly what storage.ts `historyPatchArgs` sends.
        serde_json::json!({
            "patch": {
                "upserts": [
                    { "workspace_id": "/tmp/ws", "conversation": { "id": "c1", "title": "Hi" } },
                    { "workspace_id": "/tmp/ws2", "conversation": { "id": "c2" } }
                ],
                "remove_ids": ["c0"]
            }
        })
    }

    #[test]
    fn accepts_the_argument_object_the_frontend_sends() {
        let patch = extract_patch(&frontend_args()).expect("frontend payload must deserialize");
        assert_eq!(patch.upserts.len(), 2);
        assert_eq!(patch.upserts[0].workspace_id, "/tmp/ws");
        assert_eq!(patch.upserts[0].conversation["id"], "c1");
        assert_eq!(patch.upserts[1].conversation["id"], "c2");
        // The struct field is snake_case on the wire.
        assert_eq!(patch.remove_ids, vec!["c0".to_string()]);

        // And the command body renders it as appended log lines.
        assert_eq!(
            render_history_patch(&patch).unwrap(),
            concat!(
                r#"{"workspace_id":"/tmp/ws","conversation":{"id":"c1","title":"Hi"}}"#,
                "\n",
                r#"{"workspace_id":"/tmp/ws2","conversation":{"id":"c2"}}"#,
                "\n",
                r#"{"delete":"c0"}"#,
                "\n",
            )
        );
    }

    #[test]
    fn empty_patch_round_trips_and_writes_nothing() {
        for payload in [
            serde_json::json!({ "patch": {} }),
            serde_json::json!({ "patch": { "upserts": [], "remove_ids": [] } }),
            serde_json::json!({ "patch": { "upserts": [] } }),
        ] {
            let patch = extract_patch(&payload).expect("empty patch must deserialize");
            assert!(patch.upserts.is_empty());
            assert!(patch.remove_ids.is_empty());
            assert_eq!(render_history_patch(&patch).unwrap(), "");
        }
    }

    #[test]
    fn tombstones_only() {
        let payload = serde_json::json!({ "patch": { "upserts": [], "remove_ids": ["a", "b"] } });
        let patch = extract_patch(&payload).unwrap();
        assert_eq!(
            render_history_patch(&patch).unwrap(),
            "{\"delete\":\"a\"}\n{\"delete\":\"b\"}\n"
        );
    }

    /// The shape the frontend sent from 0d3168f to now: the fields at the top
    /// level. Tauri looks up `patch` and does not find it — this is the
    /// rejection that broke every incremental history save.
    #[test]
    fn flat_upserts_and_remove_ids_at_the_top_level_is_rejected() {
        let old = serde_json::json!({
            "upserts": [{ "workspace_id": "/tmp/ws", "conversation": { "id": "c1" } }],
            "removeIds": ["c0"]
        });
        let err = extract_patch(&old).unwrap_err();
        assert!(err.contains("missing required key patch"), "{err}");
        // Same fields, camelCase inside the patch: not what the struct reads.
        let camel = serde_json::json!({ "patch": { "upserts": [], "removeIds": ["c0"] } });
        let patch = extract_patch(&camel).unwrap();
        assert!(
            patch.remove_ids.is_empty(),
            "removeIds is not a known field"
        );
    }

    /// An entry is `workspace_id` + the conversation object as-is.
    #[test]
    fn upsert_entry_shape_matches_the_full_snapshot_path() {
        let entry: HistoryEntry = serde_json::from_value(serde_json::json!({
            "workspace_id": "/ws",
            "conversation": { "id": "c1", "messages": [], "engine": "acp/claude" }
        }))
        .unwrap();
        assert_eq!(entry.workspace_id, "/ws");
        assert_eq!(entry.conversation["engine"], "acp/claude");
        assert!(serde_json::from_value::<HistoryEntry>(
            serde_json::json!({ "workspaceId": "/ws", "conversation": {} })
        )
        .is_err());
    }
}

#[tauri::command]
async fn check_engines_available() -> Result<EnginesStatusResponse, String> {
    let statuses = check_all_engines().await;
    let install_reminder = engine::acp::install_reminder_target(&statuses).map(|s| s.id.clone());
    Ok(EnginesStatusResponse {
        engines: statuses
            .into_iter()
            .map(EngineStatusResponse::from)
            .collect(),
        install_reminder,
    })
}

#[tauri::command]
async fn check_engine_available(engine: String) -> Result<EngineStatusResponse, String> {
    Ok(engine::check_engine(&engine).await.into())
}

#[tauri::command]
async fn list_acp_agents() -> Result<Vec<engine::acp::AcpAgentConfig>, String> {
    Ok(engine::acp::registry_agents())
}

/// Fetch the official ACP registry (cdn.agentclientprotocol.com, hourly
/// updated, CI-verified) so Settings can offer one-click enablement of
/// npx/uvx-distributed agents instead of manual command entry. Binary-
/// distributed agents are also listed; their `command` is the leaf binary name
/// and `launchable` is true when that binary is already on the PATH.
#[tauri::command]
async fn list_acp_catalog() -> Result<Vec<engine::acp::AcpCatalogEntry>, String> {
    engine::acp::fetch_catalog()
        .await
        .map_err(|e| format!("Failed to fetch ACP catalog: {e:#}"))
}

/// Startup auto-enable: fetch the ACP catalog (best-effort) and enable any
/// installed binary agents that aren't already configured or explicitly
/// disabled, persisting the merged registry. Returns the registry so the
/// frontend can refresh engine lists immediately. A missing catalog (offline)
/// is not an error — built-in agents are unaffected.
#[tauri::command]
async fn auto_enable_installed_acp_agents(
    app: AppHandle,
) -> Result<Vec<engine::acp::AcpAgentConfig>, String> {
    // Startup runs this before the first engine list is read, so bound the
    // network fetch: offline/hung hosts fall back to the built-in registry
    // quickly instead of stalling the UI's engine list behind `reqwest`'s
    // (unbounded) connect timeout.
    let catalog = match tokio::time::timeout(
        std::time::Duration::from_secs(8),
        engine::acp::fetch_catalog(),
    )
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            log::debug!("[acp] startup auto-enable skipped (catalog unavailable): {e:#}");
            return Ok(engine::acp::registry_agents());
        }
        Err(_) => {
            log::debug!("[acp] startup auto-enable skipped (catalog fetch timed out)");
            return Ok(engine::acp::registry_agents());
        }
    };
    // Entries enabled from the catalog before `source` was recorded get it
    // now (pure registry edit below; persisted together with the additions).
    let reclassified = engine::acp::backfill_catalog_sources(&catalog);
    let additions = engine::acp::auto_enable_installed(&catalog).await;
    if additions.is_empty() && !reclassified {
        return Ok(engine::acp::registry_agents());
    }
    log::info!(
        "[acp] startup auto-enable: enabling {} installed agent(s){}",
        additions.len(),
        if reclassified {
            ", recording the catalog source of existing entries"
        } else {
            ""
        }
    );
    let mut agents = load_app_config(app.clone())
        .await?
        .and_then(|c| c.acp_agents)
        .and_then(|v| serde_json::from_value::<Vec<engine::acp::AcpAgentConfig>>(v).ok())
        .unwrap_or_default();
    if reclassified {
        // Mirror what the registry just decided onto the persisted entries.
        for agent in agents.iter_mut() {
            if agent.source.is_none() {
                agent.source = engine::acp::agent_by_key(&agent.key).and_then(|a| a.source);
            }
        }
    }
    for add in &additions {
        if !agents.iter().any(|a| a.key == add.key) {
            agents.push(add.clone());
        }
    }
    save_acp_agents(agents, app).await
}

/// Enable a catalog agent: install it into the user registry as a launch
/// config (npx/uvx resolve the binary at spawn time) and persist.
#[tauri::command]
async fn enable_acp_catalog_agent(
    entry: engine::acp::AcpCatalogEntry,
    env: Option<std::collections::HashMap<String, String>>,
    app: AppHandle,
) -> Result<Vec<engine::acp::AcpAgentConfig>, String> {
    if !entry.launchable {
        return Err(format!(
            "Agent '{}' is distributed as a binary — install it from the agent's own docs first, then add it manually.",
            entry.name
        ));
    }
    let mut agents = load_app_config(app.clone())
        .await?
        .and_then(|c| c.acp_agents)
        .and_then(|v| serde_json::from_value::<Vec<engine::acp::AcpAgentConfig>>(v).ok())
        .unwrap_or_default();
    if agents.iter().any(|a| a.key == entry.id) {
        return Err(format!("Agent '{}' is already enabled", entry.id));
    }
    agents.push(engine::acp::AcpAgentConfig {
        key: entry.id,
        label: entry.name,
        command: entry.command,
        args: entry.args,
        env: env.unwrap_or_default(),
        probe_message: "ping".to_string(),
        enabled: true,
        source: Some(engine::acp::SOURCE_CATALOG.into()),
    });
    save_acp_agents(agents, app).await
}

/// Replace the user-authored portion of the ACP registry (settings UI) and
/// persist it to config.json. Returns the merged registry.
#[tauri::command]
async fn save_acp_agents(
    agents: Vec<engine::acp::AcpAgentConfig>,
    app: AppHandle,
) -> Result<Vec<engine::acp::AcpAgentConfig>, String> {
    // Persist the user list (registry_agents() also contains built-ins; the
    // user blob is what round-trips — load_registry re-adds built-ins).
    //
    // Never replace a registry this build cannot read: every caller builds its
    // list from what the backend already parsed, so saving it over an
    // unparseable blob would silently drop whatever entries the blob holds.
    if let Some(blob) = load_app_config(app.clone())
        .await?
        .and_then(|c| c.acp_agents)
    {
        if serde_json::from_value::<Vec<engine::acp::AcpAgentConfig>>(blob).is_err() {
            return Err(
                "config.json has an `acp_agents` entry Pixie cannot read; fix or remove it before changing agents"
                    .to_string(),
            );
        }
    }
    let user_blob = serde_json::to_value(&agents).map_err(|e| e.to_string())?;
    engine::acp::load_registry(agents);
    let mut cfg = load_app_config(app.clone()).await?.unwrap_or_default();
    cfg.acp_agents = Some(user_blob);
    save_app_config(cfg, app.clone()).await?;
    Ok(engine::acp::registry_agents())
}

/// Probe one engine's readiness by sending a tiny "ping" turn and classifying
/// the outcome. Cheap-checks the binary first; if absent, returns immediately
/// with `available=false` (no probe). Otherwise this is a real, billable model
/// call, so callers should cache a `Ready` result rather than re-probing freely.
///
/// One probe per engine at a time, process-wide: a second caller while one is
/// in flight waits for and receives the same result instead of spawning another
/// agent process (a dev HMR remount re-runs the frontend effect that asked).
#[tauri::command]
async fn probe_engine(engine: String) -> Result<EngineStatusResponse, String> {
    let flight = probe_flight(&engine);
    // Either we own this probe (Some) or we are waiting on the owner's result.
    let (tx, mut rx) = flight;
    let Some(tx) = tx else {
        let _ = rx.changed().await;
        let status = rx
            .borrow()
            .clone()
            .ok_or_else(|| "probe was dropped before it finished".to_string())?;
        return Ok(status);
    };
    let status: EngineStatusResponse = engine::probe_engine(&engine).await.into();
    let _ = tx.send(Some(status.clone()));
    probe_flights()
        .lock()
        .expect("probe flights poisoned")
        .remove(&engine);
    Ok(status)
}

/// In-flight readiness probes, keyed by engine id. Each holds the watcher the
/// owner signals when done; see [`probe_flight`].
static PROBE_FLIGHTS: OnceLock<StdMutex<HashMap<String, ProbeWatch>>> = OnceLock::new();

type ProbeWatch = (ProbeWatchTx, ProbeWatchRx);
type ProbeWatchTx = tokio::sync::watch::Sender<Option<EngineStatusResponse>>;
type ProbeWatchRx = tokio::sync::watch::Receiver<Option<EngineStatusResponse>>;

fn probe_flights() -> &'static StdMutex<HashMap<String, ProbeWatch>> {
    PROBE_FLIGHTS.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Join the in-flight probe for `engine` (returns `(None, rx)`), or claim the
/// slot and return `(Some(tx), rx)`. The caller that got `Some` runs the probe.
fn probe_flight(engine: &str) -> (Option<ProbeWatchTx>, ProbeWatchRx) {
    let mut flights = probe_flights().lock().expect("probe flights poisoned");
    if let Some((_, rx)) = flights.get(engine) {
        return (None, rx.clone());
    }
    let (tx, rx) = tokio::sync::watch::channel(None);
    flights.insert(engine.to_string(), (tx.clone(), rx.clone()));
    (Some(tx), rx)
}

/// Spawn an engine's login command (e.g. `cursor-agent login`) detached so it
/// opens the browser for OAuth. Fire-and-forget; the frontend re-probes after
/// the user completes login.
#[tauri::command]
async fn engine_login(engine: String) -> Result<(), String> {
    engine::login(&engine).await.map_err(|e| e.to_string())
}

/// One-click install: run the engine's install command (npm/curl) in the user's
/// home dir with the login-shell env, and return success + combined output. The
/// frontend re-checks the engine after a successful install.
#[tauri::command]
async fn install_engine(engine: String) -> Result<engine::InstallOutcome, String> {
    engine::install(&engine).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_models(engine: String) -> Result<Vec<serde_json::Value>, String> {
    log::info!("[list_models] called for engine={engine}");
    let models = engine::list_models(&engine).await;
    log::info!(
        "[list_models] engine={engine} returned {} models",
        models.len()
    );
    Ok(models
        .into_iter()
        .map(|(id, label)| serde_json::json!({ "id": id, "label": label }))
        .collect())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `PIXIE_DATA_DIR` override for the app data directory, when set to a
/// non-empty path. It exists so a development build can run against a scratch
/// profile — `PIXIE_DATA_DIR=/tmp/pixie-scratch pnpm tauri dev` — without
/// reading or writing the installed app's `config.json` / `history.jsonl`
/// (which a running release copy may be writing at the same moment).
fn data_dir_override() -> Option<PathBuf> {
    std::env::var_os("PIXIE_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// App data directory (config.json, history.jsonl, the log, tasks). Everything
/// the app persists goes through here.
fn get_data_dir(_app: &AppHandle) -> Result<PathBuf, String> {
    data_dir()
}

/// App data directory, resolvable WITHOUT a Tauri AppHandle: the CLI mode
/// (`cli.rs`) reads and writes the exact same files the GUI does. `PIXIE_DATA_DIR`
/// wins so a dev app and a CLI invoked by its agents land on the same profile.
pub fn data_dir() -> Result<PathBuf, String> {
    if let Some(dir) = data_dir_override() {
        // An operator-provided path may not exist yet (a fresh scratch dir).
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create PIXIE_DATA_DIR {}: {e}", dir.display()))?;
        return Ok(dir);
    }
    let dirs = directories::ProjectDirs::from("com", "pixie", "Pixie")
        .ok_or_else(|| "Failed to determine app data directory".to_string())?;
    Ok(dirs.data_dir().to_path_buf())
}

/// Log files older than this are purged at startup (see `cleanup_old_logs`).
const LOG_RETENTION: std::time::Duration = std::time::Duration::from_secs(14 * 24 * 60 * 60);

/// Delete rotated/archived log files older than `LOG_RETENTION` so the log
/// directory can't grow without bound over time and across restarts.
///
/// Only files whose name starts with `prefix` and contains ".log" are touched —
/// this catches the active `pixie.log`, dated rotations (`pixie_<date>.log`),
/// and the `.bak` variants the rotator can leave behind. App data files
/// (config.json, history.jsonl, loop_tasks.json, …) never match. The active
/// `<prefix>.log` is always preserved regardless of age.
fn cleanup_old_logs(dir: &std::path::Path, prefix: &str, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let active = format!("{}.log", prefix);
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        // Bind the OsString first; borrowing the temporary from file_name()
        // directly would dangle at the end of the let-statement.
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with(prefix) || !name.contains(".log") || name == active {
            continue;
        }
        let Some(age) = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
        else {
            continue;
        };
        if age > max_age {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Default Obsidian vault directory: `~/Documents/Pixie` (or platform equivalent).
/// Falls back to `<app-data>/kb` if Documents isn't available.
pub(crate) fn default_vault_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| u.document_dir().map(|p| p.join("Pixie")))
        .unwrap_or_else(|| {
            // Fallback: app data directory.
            directories::ProjectDirs::from("com", "pixie", "Pixie")
                .map(|d| d.data_dir().join("kb"))
                .unwrap_or_else(|| PathBuf::from("Pixie"))
        })
}

/// Atomically replace `path` with `content`: write to a temp file in the SAME
/// directory, then rename over the target. On macOS `fs::rename` is atomic
/// within one volume (the data dir always is), so a crash mid-write leaves the
/// previous file intact instead of a truncated/corrupt one.
pub fn atomic_write(path: &std::path::Path, content: &str) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "target path has no parent".to_string())?;
    let canonical_dir = ensure_directory_no_symlink(dir, "Target directory")?;
    let file_name = path
        .file_name()
        .ok_or_else(|| "target path has no file name".to_string())?;
    let path = canonical_dir.join(file_name);
    let dir_metadata = fs::symlink_metadata(&canonical_dir).map_err(|e| {
        format!(
            "Failed to inspect target directory {}: {e}",
            canonical_dir.display()
        )
    })?;
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err(format!("Refusing to replace symlink {}", path.display()));
        }
    }
    let file_name = file_name.to_string_lossy();
    let tmp = canonical_dir.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("Failed to create {}: {e}", tmp.display()))?;
    file.write_all(content.as_bytes())
        .map_err(|e| format!("Failed to write {}: {e}", tmp.display()))?;
    file.sync_all()
        .map_err(|e| format!("Failed to flush {}: {e}", tmp.display()))?;
    let after_write_dir_metadata = fs::symlink_metadata(&canonical_dir).map_err(|e| {
        format!(
            "Failed to inspect target directory {}: {e}",
            canonical_dir.display()
        )
    })?;
    if after_write_dir_metadata.file_type().is_symlink()
        || !after_write_dir_metadata.is_dir()
        || !same_file_identity(&dir_metadata, &after_write_dir_metadata)
    {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "Target directory {} changed while writing",
            canonical_dir.display()
        ));
    }
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Refusing to replace symlink {}", path.display()));
        }
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to finalize {}: {e}", path.display()));
    }
    Ok(())
}

fn persist_workspace(app: &AppHandle, path: &str) {
    let Ok(file) = local_data_file_path(app, WORKSPACE_FILE, "workspace") else {
        return;
    };
    let _ = atomic_write(&file, path);
}

fn load_workspace(app: &AppHandle) -> Option<String> {
    read_local_data_file_if_exists(app, WORKSPACE_FILE, "workspace")
        .ok()
        .flatten()
}

/// The user-configured default working directory override (Settings), or `None`
/// when unset (fall back to `~/.pixie`). Stored next to `workspace.txt`.
fn load_default_workspace_override(app: &AppHandle) -> Option<String> {
    let raw = read_local_data_file_if_exists(app, DEFAULT_WORKSPACE_FILE, "default workspace")
        .ok()
        .flatten()?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Persist (`Some`) or clear (`None`) the default working directory override.
fn persist_default_workspace_override(app: &AppHandle, path: &Option<String>) {
    let Ok(file) = local_data_file_path(app, DEFAULT_WORKSPACE_FILE, "default workspace") else {
        return;
    };
    match path {
        Some(p) => {
            let _ = atomic_write(&file, p);
        }
        None => {
            let _ = fs::remove_file(file);
        }
    }
}

// ---------------------------------------------------------------------------
// Scheduled tasks: validation, scheduling, persistence, execution
// ---------------------------------------------------------------------------

/// In-flight task ids, so the same task is never run twice concurrently even if a
/// run outlasts the scheduler tick interval.
static RUNNING_TASKS: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
fn running_tasks() -> &'static Mutex<HashSet<String>> {
    RUNNING_TASKS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn validate_schedule(spec: &ScheduleSpec) -> Result<(), String> {
    match spec {
        ScheduleSpec::DailyTime { hour, minute } | ScheduleSpec::WeekdaysTime { hour, minute } => {
            if *hour > 23 {
                return Err("hour must be 0-23".into());
            }
            if *minute > 59 {
                return Err("minute must be 0-59".into());
            }
        }
        ScheduleSpec::EveryNMinutes { minutes } => {
            if *minutes < 1 {
                return Err("minutes must be >= 1".into());
            }
        }
        ScheduleSpec::EveryNHours { hours } => {
            if *hours < 1 {
                return Err("hours must be >= 1".into());
            }
        }
    }
    Ok(())
}

/// Find the next local HH:MM:00 occurrence strictly after `now_local` whose weekday
/// satisfies `day_ok`. Scans today first, then forward. Returns None if no valid
/// candidate exists within a bounded window (defence against hand-edited invalid JSON).
fn next_local_occurrence<F>(
    now_local: DateTime<Local>,
    hour: u32,
    minute: u32,
    day_ok: F,
) -> Option<DateTime<Local>>
where
    F: Fn(u32) -> bool,
{
    let mut date: NaiveDate = now_local.naive_local().date();
    for _ in 0..8 {
        if let Some(naive) = date.and_hms_opt(hour, minute, 0) {
            if let Some(t) = Local.from_local_datetime(&naive).single() {
                if t > now_local && day_ok(t.weekday().num_days_from_monday()) {
                    return Some(t);
                }
            }
        }
        date = date.succ_opt().unwrap_or(date);
    }
    None
}

/// Compute the next fire instant (as a UTC ISO-8601 string) for a schedule, relative to `now_utc`.
/// Schedule fields are interpreted in the user's LOCAL time.
pub(crate) fn compute_next_run(spec: &ScheduleSpec, now_utc: DateTime<Utc>) -> Option<String> {
    Some(next_fire_after(spec, now_utc)?.to_rfc3339())
}

/// The first fire of `spec` strictly after `from`. `next_local_occurrence`
/// already excludes `from` itself; the interval schedules add one period.
fn next_fire_after(spec: &ScheduleSpec, from: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let from_local = from.with_timezone(&Local);
    let next_local = match spec {
        ScheduleSpec::DailyTime { hour, minute } => {
            next_local_occurrence(from_local, *hour, *minute, |_| true)?
        }
        ScheduleSpec::WeekdaysTime { hour, minute } => {
            // Monday=1 .. Friday=5 in num_days_from_monday.
            next_local_occurrence(from_local, *hour, *minute, |wd| (1..=5).contains(&wd))?
        }
        ScheduleSpec::EveryNMinutes { minutes } => {
            from_local + chrono::Duration::minutes((*minutes).max(1) as i64)
        }
        ScheduleSpec::EveryNHours { hours } => {
            from_local + chrono::Duration::hours((*hours).max(1) as i64)
        }
    };
    Some(next_local.with_timezone(&Utc))
}

/// `compute_next_run` for a fire that has just come due: the schedule is
/// advanced from `due` — the instant that was being waited for — NOT from
/// `now`. A scheduler tick lands up to one interval after `due`, and anchoring
/// on `now` would carry that wake-up delay into every following fire, so an
/// every-N-minutes task was due at one tick but not at the next. Stepping from
/// `due` keeps the fires on their grid; instants already passed are skipped.
fn compute_next_run_after_due(
    spec: &ScheduleSpec,
    due: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<String> {
    let mut next = due;
    // The caller only fires a run that is a few minutes stale at most, so this
    // loops a handful of times; the bound guards against a hand-edited value.
    for _ in 0..1_000 {
        next = next_fire_after(spec, next)?;
        if next > now {
            break;
        }
    }
    Some(next.to_rfc3339())
}

fn load_scheduled_tasks(app: &AppHandle) -> Vec<ScheduledTask> {
    read_local_data_file_if_exists(app, SCHEDULED_TASKS_FILE, "scheduled tasks")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn persist_scheduled_tasks(app: &AppHandle, tasks: &[ScheduledTask]) -> Result<(), String> {
    let path = local_data_file_path(app, SCHEDULED_TASKS_FILE, "scheduled tasks")?;
    let json = serde_json::to_string_pretty(tasks)
        .map_err(|e| format!("Failed to serialize tasks: {}", e))?;
    atomic_write(&path, &json).map_err(|e| format!("Failed to write tasks: {}", e))
}

fn load_task_runs(app: &AppHandle) -> Vec<TaskRunRecord> {
    read_local_data_file_if_exists(app, TASK_RUNS_FILE, "task runs")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn record_task_run(app: &AppHandle, record: TaskRunRecord) {
    let Ok(path) = local_data_file_path(app, TASK_RUNS_FILE, "task runs") else {
        return;
    };
    let mut runs: Vec<TaskRunRecord> = read_application_data_file_if_exists(&path, "task runs")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // Dedupe by id (replace) then trim to the most recent 500.
    runs.retain(|r| r.id != record.id);
    runs.push(record);
    let keep_from = runs.len().saturating_sub(500);
    runs.drain(0..keep_from);
    if let Ok(json) = serde_json::to_string_pretty(&runs) {
        let _ = atomic_write(&path, &json);
    }
}

/// Persist a finished scheduled run and leave its `[scheduled]` log line: which
/// task ran, on which engine, and how it ended. Every run records its outcome
/// through here, so a failed run always has both a reason on disk and a line in
/// the log. `engine` is the engine that actually ran (or failed to start).
fn finish_task_run(app: &AppHandle, engine: &str, record: TaskRunRecord) {
    let seconds = DateTime::parse_from_rfc3339(&record.started_at)
        .ok()
        .zip(DateTime::parse_from_rfc3339(&record.finished_at).ok())
        .map(|(a, b)| (b - a).num_milliseconds() as f64 / 1000.0)
        .unwrap_or(0.0);
    if record.status == "ok" {
        let preview: String = record.result.chars().take(200).collect::<String>();
        log::info!(
            "[scheduled] '{}' (id={}) finished ok on {} in {:.1}s ({} chars): {}",
            record.task_name,
            record.task_id,
            engine,
            seconds,
            record.result.chars().count(),
            preview.replace('\n', " ")
        );
    } else {
        log::error!(
            "[scheduled] '{}' (id={}) failed on {} in {:.1}s: {}",
            record.task_name,
            record.task_id,
            engine,
            seconds,
            record.error.as_deref().unwrap_or("unknown error")
        );
    }
    record_task_run(app, record);
}

/// Trailing path segment, for short notification bodies.
fn basename(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.to_string())
}

/// Prefix a bot persona onto a prompt for engines that cannot take a system
/// prompt natively (ACP agents have no system-prompt field in `session/new`).
/// The user-visible message stays untouched — callers prefix only the copy
/// they hand the agent, exactly like the rich-render contract appendix.
fn with_persona_prefix(persona: Option<&str>, prompt: String) -> String {
    match persona.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!("[BOT PERSONA]\n{}\n[/BOT PERSONA]\n\n{}", p, prompt),
        None => prompt,
    }
}

fn load_bots(app: &AppHandle) -> Vec<Bot> {
    read_local_data_file_if_exists(app, BOTS_FILE, "bots")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn persist_bots(app: &AppHandle, bots: &[Bot]) -> Result<(), String> {
    let path = local_data_file_path(app, BOTS_FILE, "bots")?;
    let json = serde_json::to_string_pretty(bots)
        .map_err(|e| format!("Failed to serialize bots: {}", e))?;
    atomic_write(&path, &json).map_err(|e| format!("Failed to write bots: {}", e))
}

/// Outcome of a headless ACP turn (scheduled task / loop iteration).
enum AcpHeadlessOutcome {
    Done(String),
    Stopped,
    Errored(String),
}

/// Recorded as the error of a scheduled run whose agent turn was cancelled
/// before it finished (`AcpHeadlessOutcome::Stopped` carries no message).
const STOPPED_RUN_ERROR: &str = "Stopped: the agent turn was cancelled before it finished";

/// Run one headless ACP turn for a conversation id, reusing the same session
/// map as interactive `send_message` (so a live session keeps its process and
/// a dead one respawns with `session/load` when the agent supports it).
///
/// Permissions: there is no UI in the headless path, so requests are answered
/// automatically with the first allow-ish option (`allow_once` semantics —
/// scoped to this one tool call, never persisted as allow_always). This
/// matches the pre-existing security posture: headless engines run with
/// permissions bypassed inside the task's workspace, and the ACP agent is
/// additionally confined by the session cwd.
///
/// `on_events` receives every normalized event live (loop iterations stream
/// into their conversation; scheduled tasks pass a no-op).
/// `reason` carried by [`AcpStartError`] when the agent's CLI is missing.
const NOT_INSTALLED: &str = "not_installed";
/// `agent-error` reason for a turn that failed because the agent is signed out.
const NOT_AUTHENTICATED: &str = "not_authenticated";

/// Why an agent turn could not start, as the `agent-error` payload tells the
/// frontend. `reason: "not_installed"` with the agent's label and install
/// command lets the frontend show a localized "X is not installed" message
/// (the composer shows its install hint) instead of a generic crash message —
/// the frontend otherwise rewrites every backend error into one of its fixed
/// texts, so an explanation phrased in English here would never be seen.
#[derive(Debug, Clone, Serialize)]
struct AcpStartError {
    conversation_id: String,
    /// Full text: the not-installed explanation first, the raw failure (with
    /// its diagnosis) last.
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    install_command: Option<String>,
    /// With `reason: "not_authenticated"`: the command `engine_login` runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    login_command: Option<String>,
}

/// "X is not installed (…). Install it with `…` or from the agent's own docs,
/// then try again. (`base`)", with the agent's one-click install command.
/// An adapter can launch through `npx` while the `claude` it drives is absent —
/// the protocol error alone ("ACP session/new failed: …") does not tell the
/// user what to do. Pure, so the wording is unit-tested.
fn not_installed_message(
    label: &str,
    reason: &str,
    install_command: Option<&str>,
    base: &str,
) -> String {
    let hint = match install_command {
        Some(cmd) => {
            format!("Install it with `{cmd}` or from the agent's own docs, then try again.")
        }
        None => "Install it from the agent's own docs, then try again.".to_string(),
    };
    format!("{label} is not installed ({reason}). {hint} ({base})")
}

/// Detection says the agent's CLI is missing: the reason it reports. `None`
/// when every required binary resolves (the turn failed for another reason) or
/// the agent is switched off in Settings (then "not installed" would be wrong).
/// Only ever consulted on a failure path, so a working setup is never blocked
/// by a false negative.
async fn missing_cli_reason(config: &engine::acp::AcpAgentConfig) -> Option<String> {
    let status = engine::acp::check_available(config).await;
    if status.available || status.disabled {
        return None;
    }
    Some(status.error.unwrap_or_default())
}

fn install_command_of(config: &engine::acp::AcpAgentConfig) -> Option<&'static str> {
    engine::acp::install_command_for(&config.key)
}

/// `agent-error` for an ACP turn that could not start (the process failed to
/// spawn, or session setup failed). When the agent's CLI is missing the
/// payload explains that and is flagged `not_installed`; otherwise it is the
/// plain `base` failure.
async fn emit_acp_start_error(
    app: &AppHandle,
    conversation_id: &str,
    config: &engine::acp::AcpAgentConfig,
    base: String,
) {
    let payload = match missing_cli_reason(config).await {
        Some(reason) => AcpStartError {
            conversation_id: conversation_id.to_string(),
            error: not_installed_message(
                config.display_name(),
                &reason,
                install_command_of(config),
                &base,
            ),
            reason: Some(NOT_INSTALLED),
            agent: Some(config.display_name().to_string()),
            install_command: install_command_of(config).map(str::to_string),
            login_command: None,
        },
        None => AcpStartError {
            conversation_id: conversation_id.to_string(),
            error: base,
            reason: None,
            agent: None,
            install_command: None,
            login_command: None,
        },
    };
    let _ = app.emit("agent-error", payload);
}

/// The user-facing message for a failed ACP launch in the headless paths
/// (scheduled tasks, loop iterations), which carry it as a string: the same
/// explanation [`emit_acp_start_error`] gives the interactive path.
async fn acp_start_failure_message(config: &engine::acp::AcpAgentConfig, base: &str) -> String {
    match missing_cli_reason(config).await {
        Some(reason) => not_installed_message(
            config.display_name(),
            &reason,
            install_command_of(config),
            base,
        ),
        None => base.to_string(),
    }
}

async fn run_acp_headless_turn<F>(
    app: &AppHandle,
    engine_id: &str,
    conversation_id: &str,
    prompt: &str,
    workspace: Option<&str>,
    model: Option<&str>,
    mut on_events: F,
) -> AcpHeadlessOutcome
where
    F: FnMut(&[NormalizedEvent]),
{
    // The conversation's persisted model choice becomes the session's initial
    // config option — same contract as the interactive path (behaves like the
    // CLI's --model flag).
    let initial_model_options: Vec<(String, serde_json::Value)> = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| {
            vec![(
                "model".to_string(),
                serde_json::Value::String(m.to_string()),
            )]
        })
        .unwrap_or_default();
    let acp_sessions = state_acp_sessions_ref(app);
    let conversation_engines = app.state::<AppState>().conversation_engines.clone();
    let kill_registry = app.state::<AppState>().kill_registry.clone();

    // Serialize session setup with any concurrent turn on the same map, then
    // release before the (long) read, mirroring send_message's locking shape.
    let setup = {
        let mut sessions = acp_sessions.lock().await;
        let needs_spawn = match sessions.get_mut(conversation_id) {
            Some(session) => {
                if session.is_alive() {
                    false
                } else {
                    sessions.remove(conversation_id);
                    true
                }
            }
            None => true,
        };

        if needs_spawn {
            let config = match engine::acp::agent_by_engine_id(engine_id) {
                Some(c) => c,
                None => {
                    return AcpHeadlessOutcome::Errored(format!("Unknown ACP agent: {engine_id}"));
                }
            };
            // Cloned so the config stays available to explain a setup failure.
            match AcpSession::spawn(config.clone(), workspace).await {
                Ok(mut session) => {
                    // Resume a previously remembered agent-side id when there
                    // is one (loop continuity). Never feed the bare
                    // conversation id to session/load — only real ACP ids.
                    let remembered =
                        resolve_session_id(&conversation_engines, conversation_id).await;
                    let resume_id = (remembered != conversation_id).then_some(remembered);
                    let mut setup_result = session
                        .ensure_session(workspace, resume_id.as_deref(), &initial_model_options)
                        .await;
                    if setup_result.is_err() && resume_id.is_some() {
                        // Legacy-format id: start fresh (same fallback as the
                        // interactive path).
                        session.acp_session_id = None;
                        setup_result = session
                            .ensure_session(workspace, None, &initial_model_options)
                            .await;
                    }
                    if let Err(ref e) = setup_result {
                        let diagnosis = session.stderr_tail();
                        // Same explanation the interactive path shows: a
                        // missing CLI reads as "not installed", with the fix.
                        return AcpHeadlessOutcome::Errored(
                            acp_start_failure_message(
                                &config,
                                &format!("Failed to establish ACP session: {e}. {diagnosis}"),
                            )
                            .await,
                        );
                    }
                    if let Err(e) = session.send_message(prompt, &[]).await {
                        return AcpHeadlessOutcome::Errored(format!("Failed to send message: {e}"));
                    }
                    if let Some(pid) = session.pid() {
                        kill_registry
                            .lock()
                            .await
                            .insert(conversation_id.to_string(), pid);
                    }
                    if let Some(sid) = session.acp_session_id.clone() {
                        remember_session_id(
                            &conversation_engines,
                            conversation_id,
                            engine_id,
                            &sid,
                        )
                        .await;
                    }
                    sessions.insert(conversation_id.to_string(), session);
                }
                Err(e) => {
                    return AcpHeadlessOutcome::Errored(
                        acp_start_failure_message(
                            &config,
                            &format!("Failed to start {engine_id}: {e}"),
                        )
                        .await,
                    );
                }
            }
        } else if let Err(e) = sessions
            .get_mut(conversation_id)
            .expect("checked above")
            .send_message(prompt, &[])
            .await
        {
            return AcpHeadlessOutcome::Errored(format!("Failed to send message: {e}"));
        }

        let session = sessions.get(conversation_id).expect("present");
        (
            session.turn_ctx(),
            session.last_prompt_id(),
            session.activity(),
        )
    };

    let prompt_id = setup.1;
    let activity = setup.2;

    // Auto-allow: answer permission requests with the first allow-ish option
    // the moment they arrive, before forwarding the event (the forwarded
    // PermissionRequest is informational for the transcript; answering here
    // keeps the turn unattended).
    let ctx = setup.0;
    let ctx_for_events = ctx.clone();
    // Live tool output (client-managed terminals) streams into the loop
    // conversation's transcript too.
    let terminal_pump = spawn_acp_terminal_pump(
        app.clone(),
        conversation_id.to_string(),
        engine::acp::AcpTerminalMap::clone(&ctx.terminals),
    );
    let outcome = engine::acp::read_acp_turn(
        &ctx,
        prompt_id,
        |events: &[NormalizedEvent]| {
            // Auto-allow every permission request in this batch.
            for evt in events {
                if let NormalizedEvent::PermissionRequest { id, .. } = evt {
                    if let Ok(req_id) = id.parse::<i64>() {
                        let ctx = ctx_for_events.clone();
                        tokio::spawn(async move {
                            ctx.respond_allow(req_id).await;
                        });
                    }
                }
            }
            on_events(events);
        },
        || false,
        || {
            if let Ok(mut t) = activity.lock() {
                *t = std::time::Instant::now();
            }
        },
    )
    .await;
    terminal_pump.abort();

    kill_registry.lock().await.remove(conversation_id);

    match outcome {
        TurnOutcome::Done(text) => AcpHeadlessOutcome::Done(text),
        TurnOutcome::Stopped { .. } => AcpHeadlessOutcome::Stopped,
        TurnOutcome::Errored(msg) => AcpHeadlessOutcome::Errored(msg),
        TurnOutcome::Crashed { reason, .. } => {
            // Tear down the dead session so the next turn respawns fresh.
            let mut sessions = acp_sessions.lock().await;
            if let Some(s) = sessions.get_mut(conversation_id) {
                if !s.is_alive() {
                    s.kill().await;
                    sessions.remove(conversation_id);
                }
            }
            AcpHeadlessOutcome::Errored(reason)
        }
    }
}

/// Run a task's prompt against its workspace headlessly: fire a notification on start,
/// spawn a standalone BuiltinSession (isolated from interactive chat state), read the
/// full result, record it, fire a completion notification, and emit a `task-run-complete`
/// event so an open window can refresh. Does NOT advance the schedule (the scheduler loop
/// does that before spawning, and manual run-now must not advance).
async fn run_builtin_task_headless(
    app: AppHandle,
    mut task: ScheduledTask,
    conversation_id: String,
    started: DateTime<Utc>,
    title: String,
    persona: Option<&str>,
) {
    use tauri_plugin_notification::NotificationExt;

    let api_key = engine::builtin::get_api_key();
    if api_key.is_empty() {
        let error = engine::builtin::NO_API_KEY_ERROR.to_string();
        let _ = app
            .notification()
            .builder()
            .title(&title)
            .body(&error)
            .show();
        finish_task_run(
            &app,
            "builtin",
            TaskRunRecord {
                id: conversation_id.clone(),
                task_id: task.id.clone(),
                task_name: task.name.clone(),
                workspace: task.workspace.clone(),
                prompt: task.prompt.clone(),
                result: String::new(),
                status: "error".into(),
                started_at: started.to_rfc3339(),
                finished_at: Utc::now().to_rfc3339(),
                error: Some(error),
            },
        );
        let _ = app.emit(
            "task-run-complete",
            serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "error" }),
        );
        return;
    }

    let base_url = engine::builtin::get_base_url();
    let workspace = match ensure_directory_no_symlink(Path::new(&task.workspace), "Task workspace")
    {
        Ok(path) => path.to_string_lossy().to_string(),
        Err(e) => {
            let error = format!("Workspace unavailable: {e}");
            let _ = app
                .notification()
                .builder()
                .title(&title)
                .body(&error)
                .show();
            finish_task_run(
                &app,
                "builtin",
                TaskRunRecord {
                    id: conversation_id.clone(),
                    task_id: task.id.clone(),
                    task_name: task.name.clone(),
                    workspace: task.workspace.clone(),
                    prompt: task.prompt.clone(),
                    result: String::new(),
                    status: "error".into(),
                    started_at: started.to_rfc3339(),
                    finished_at: Utc::now().to_rfc3339(),
                    error: Some(error),
                },
            );
            let _ = app.emit(
                "task-run-complete",
                serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "error" }),
            );
            return;
        }
    };
    task.workspace = workspace;
    let mut session = BuiltinSession::new(
        &conversation_id,
        // The task's model choice; None/empty falls back to the library default.
        task.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty()),
        persona,
        &task.workspace,
        &api_key,
        base_url.as_deref(),
    );
    let result = session.run_turn(&task.prompt, &[], |_event| {}).await;
    let finished = Utc::now();

    match result {
        Ok((full_text, had_error)) if !had_error => {
            let preview = if full_text.is_empty() {
                "Completed (no output).".to_string()
            } else {
                full_text.chars().take(160).collect::<String>()
            };
            let _ = app
                .notification()
                .builder()
                .title(&title)
                .body(preview)
                .show();
            finish_task_run(
                &app,
                "builtin",
                TaskRunRecord {
                    id: conversation_id.clone(),
                    task_id: task.id.clone(),
                    task_name: task.name.clone(),
                    workspace: task.workspace.clone(),
                    prompt: task.prompt.clone(),
                    result: full_text,
                    status: "ok".into(),
                    started_at: started.to_rfc3339(),
                    finished_at: finished.to_rfc3339(),
                    error: None,
                },
            );
            let _ = app.emit(
                "task-run-complete",
                serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "ok" }),
            );
        }
        Ok((full_text, _)) => {
            let _ = app
                .notification()
                .builder()
                .title(&title)
                .body("Error: Pixie (built-in engine) returned an error event")
                .show();
            finish_task_run(
                &app,
                "builtin",
                TaskRunRecord {
                    id: conversation_id.clone(),
                    task_id: task.id.clone(),
                    task_name: task.name.clone(),
                    workspace: task.workspace.clone(),
                    prompt: task.prompt.clone(),
                    result: full_text,
                    status: "error".into(),
                    started_at: started.to_rfc3339(),
                    finished_at: finished.to_rfc3339(),
                    error: Some("Pixie (built-in engine) returned an error event".to_string()),
                },
            );
            let _ = app.emit(
                "task-run-complete",
                serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "error" }),
            );
        }
        Err(e) => {
            let message = e.to_string();
            let _ = app
                .notification()
                .builder()
                .title(&title)
                .body(format!("Error: {}", message))
                .show();
            finish_task_run(
                &app,
                "builtin",
                TaskRunRecord {
                    id: conversation_id.clone(),
                    task_id: task.id.clone(),
                    task_name: task.name.clone(),
                    workspace: task.workspace.clone(),
                    prompt: task.prompt.clone(),
                    result: String::new(),
                    status: "error".into(),
                    started_at: started.to_rfc3339(),
                    finished_at: finished.to_rfc3339(),
                    error: Some(message),
                },
            );
            let _ = app.emit(
                "task-run-complete",
                serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "error" }),
            );
        }
    }
}

async fn run_task_headless(
    app: AppHandle,
    mut task: ScheduledTask,
    conversation_id: String,
    persona: Option<&str>,
) {
    use tauri_plugin_notification::NotificationExt;

    let started = Utc::now();
    let title = format!("⚡ {}", task.name);
    let dir_label = basename(&task.workspace);

    // Notify: started.
    let _ = app
        .notification()
        .builder()
        .title(&title)
        .body(format!("Running in {}…", dir_label))
        .show();

    // Generic observability: the headless task run is starting. (The companion
    // subscribes to this.)
    let _ = app.emit(
        "task-run-started",
        ResponseTaskRunStarted {
            conversation_id: conversation_id.clone(),
            task_id: task.id.clone(),
            task_name: task.name.clone(),
            workspace: task.workspace.clone(),
            engine: task.engine.clone(),
        },
    );

    // Guard against a vanished or symlinked workspace before spawning.
    let workspace = match ensure_directory_no_symlink(Path::new(&task.workspace), "Task workspace")
    {
        Ok(path) => path.to_string_lossy().to_string(),
        Err(e) => {
            let error = format!("Workspace unavailable: {e}");
            let _ = app
                .notification()
                .builder()
                .title(&title)
                .body(&error)
                .show();
            finish_task_run(
                &app,
                &task.engine,
                TaskRunRecord {
                    id: conversation_id.clone(),
                    task_id: task.id.clone(),
                    task_name: task.name.clone(),
                    workspace: task.workspace.clone(),
                    prompt: task.prompt.clone(),
                    result: String::new(),
                    status: "error".into(),
                    started_at: started.to_rfc3339(),
                    finished_at: Utc::now().to_rfc3339(),
                    error: Some(error),
                },
            );
            let _ = app.emit(
            "task-run-complete",
            serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "error" }),
        );
            return;
        }
    };
    task.workspace = workspace;

    if task.engine == "builtin" {
        run_builtin_task_headless(app, task, conversation_id, started, title, persona).await;
        return;
    }

    // ACP agents (including legacy native ids mapped onto theirs) run through
    // the shared headless ACP turn.
    let exec_engine = engine::normalize_engine_id(&task.engine).ok();
    if let Some(exec_engine) = exec_engine.filter(|e| engine::acp::is_acp_engine_id(e)) {
        let engine_id_owned = exec_engine.to_string();
        let conv = conversation_id.clone();
        let workspace_owned = task.workspace.clone();
        let prompt_owned = with_persona_prefix(persona, task.prompt.clone());
        let app_for_run = app.clone();
        let model_owned = task.model.clone();
        let result = run_acp_headless_turn(
            &app_for_run,
            &engine_id_owned,
            &conv,
            &prompt_owned,
            Some(workspace_owned.as_str()),
            // The task's model choice becomes the session's initial config
            // option (same contract as the interactive path).
            model_owned
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty()),
            |_| {},
        )
        .await;
        let finished = Utc::now();
        match result {
            AcpHeadlessOutcome::Done(full_text) => {
                let preview = if full_text.is_empty() {
                    "Completed (no output).".to_string()
                } else {
                    full_text.chars().take(160).collect::<String>()
                };
                let _ = app
                    .notification()
                    .builder()
                    .title(&title)
                    .body(preview)
                    .show();
                finish_task_run(
                    &app,
                    exec_engine,
                    TaskRunRecord {
                        id: conversation_id.clone(),
                        task_id: task.id.clone(),
                        task_name: task.name.clone(),
                        workspace: task.workspace.clone(),
                        prompt: task.prompt.clone(),
                        result: full_text,
                        status: "ok".into(),
                        started_at: started.to_rfc3339(),
                        finished_at: finished.to_rfc3339(),
                        error: None,
                    },
                );
                let _ = app.emit(
                    "task-run-complete",
                    serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "ok" }),
                );
            }
            AcpHeadlessOutcome::Stopped => {
                finish_task_run(
                    &app,
                    exec_engine,
                    TaskRunRecord {
                        id: conversation_id.clone(),
                        task_id: task.id.clone(),
                        task_name: task.name.clone(),
                        workspace: task.workspace.clone(),
                        prompt: task.prompt.clone(),
                        result: String::new(),
                        status: "error".into(),
                        started_at: started.to_rfc3339(),
                        finished_at: finished.to_rfc3339(),
                        error: Some(STOPPED_RUN_ERROR.to_string()),
                    },
                );
                let _ = app.emit(
                    "task-run-complete",
                    serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "error" }),
                );
            }
            AcpHeadlessOutcome::Errored(message) => {
                let _ = app
                    .notification()
                    .builder()
                    .title(&title)
                    .body(format!("Error: {}", message))
                    .show();
                finish_task_run(
                    &app,
                    exec_engine,
                    TaskRunRecord {
                        id: conversation_id.clone(),
                        task_id: task.id.clone(),
                        task_name: task.name.clone(),
                        workspace: task.workspace.clone(),
                        prompt: task.prompt.clone(),
                        result: String::new(),
                        status: "error".into(),
                        started_at: started.to_rfc3339(),
                        finished_at: finished.to_rfc3339(),
                        error: Some(message),
                    },
                );
                let _ = app.emit(
                    "task-run-complete",
                    serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "error" }),
                );
            }
        }
        return;
    }

    // Not builtin and not a registry agent: the task names an engine that no
    // longer exists (removed native id with no ACP agent behind it).
    let message = format!("Unknown agent engine '{}'", task.engine);
    let _ = app
        .notification()
        .builder()
        .title(&title)
        .body(&message)
        .show();
    finish_task_run(
        &app,
        &task.engine,
        TaskRunRecord {
            id: conversation_id.clone(),
            task_id: task.id.clone(),
            task_name: task.name.clone(),
            workspace: task.workspace.clone(),
            prompt: task.prompt.clone(),
            result: String::new(),
            status: "error".into(),
            started_at: started.to_rfc3339(),
            finished_at: Utc::now().to_rfc3339(),
            error: Some(message),
        },
    );
    let _ = app.emit(
        "task-run-complete",
        serde_json::json!({ "task_id": task.id, "conversation_id": conversation_id, "status": "error" }),
    );
}

/// One scheduler tick: find enabled tasks whose next_run is due and fire them.
/// Skips catch-up (a task stale by more than 5 minutes only advances, never fires)
/// and guards against overlapping runs of the same task.
async fn check_and_run_due_tasks(app: &AppHandle) {
    let now = Utc::now();
    let mut tasks = load_scheduled_tasks(app);
    let mut changed = false;

    for task in tasks.iter_mut() {
        if !task.enabled {
            continue;
        }

        // Resolve the pending fire instant, computing it lazily if missing.
        let next: Option<DateTime<Utc>> = task
            .next_run
            .as_ref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
            .or_else(|| {
                compute_next_run(&task.schedule, now)
                    .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                    .map(|d| d.with_timezone(&Utc))
            });

        let Some(next) = next else {
            continue;
        };

        if next > now {
            // Not due yet — keep next_run populated for the panel display.
            if task.next_run.is_none() {
                task.next_run = Some(next.to_rfc3339());
                changed = true;
            }
            continue;
        }

        // Due. If it's stale by more than 5 minutes the app was closed across the
        // scheduled time: advance without firing (skip catch-up).
        let stale = now.signed_duration_since(next);
        if stale.num_minutes() > 5 {
            task.next_run = compute_next_run(&task.schedule, now);
            changed = true;
            continue;
        }

        // Re-entrancy guard: skip if this task is already running.
        {
            let mut running = running_tasks().lock().await;
            if running.contains(&task.id) {
                continue;
            }
            running.insert(task.id.clone());
        }

        // Advance next_run (and mark last_run) BEFORE spawning, persisted before the
        // async run, so a crash or fast re-tick never double-fires. Anchored on
        // the fire that just came due: see `compute_next_run_after_due`.
        task.last_run = Some(now.to_rfc3339());
        task.next_run = compute_next_run_after_due(&task.schedule, next, now);
        changed = true;

        let task_id = task.id.clone();
        log::info!(
            "[scheduled] firing '{}' (id={}, engine={}, workspace={})",
            task.name,
            task_id,
            task.engine,
            task.workspace
        );
        let to_run = task.clone();
        let conversation_id = uuid::Uuid::new_v4().to_string();
        let app_for_run = app.clone();
        tauri::async_runtime::spawn(async move {
            run_task_headless(app_for_run, to_run, conversation_id, None).await;
            running_tasks().lock().await.remove(&task_id);
        });
    }

    if changed {
        if let Err(e) = persist_scheduled_tasks(app, &tasks) {
            log::error!("[scheduler] persist failed: {}", e);
        }
    }
}

#[tauri::command]
async fn list_scheduled_tasks(app: AppHandle) -> Result<Vec<ScheduledTask>, String> {
    Ok(load_scheduled_tasks(&app))
}

/// A scheduled job created by an agent CLI (e.g. Claude Code's `CronCreate`)
/// inside one of our workspaces, discovered by reading that workspace's own
/// `.claude/scheduled_tasks.json`. Pixie does NOT execute these — the agent
/// runtime that wrote them does. We surface them read-only in the Scheduled
/// Tasks panel so agent-created jobs are not invisible to the user.
#[derive(Debug, Clone, Serialize)]
pub struct AgentCronTask {
    pub id: String,
    /// Raw 5-field cron expression, e.g. "3 9 * * *".
    pub cron: String,
    pub prompt: String,
    /// Milliseconds since the epoch (the agent CLI's own `createdAt`).
    pub created_at_ms: Option<u64>,
    pub recurring: bool,
    /// Workspace the job was found in.
    pub workspace: String,
}

/// Parse one workspace's agent cron file (Claude Code schema:
/// `{"tasks": [{id, cron, prompt, createdAt, recurring, …}]}`). Lenient by
/// design: unknown fields are ignored, entries missing id/cron/prompt are
/// skipped, and an unreadable file simply yields no jobs.
fn parse_agent_cron_tasks(workspace: &str, text: &str) -> Vec<AgentCronTask> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(entries) = v.get("tasks").and_then(|t| t.as_array()) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|t| {
            let id = t.get("id")?.as_str()?.to_string();
            Some(AgentCronTask {
                cron: t.get("cron")?.as_str()?.to_string(),
                prompt: t.get("prompt")?.as_str()?.to_string(),
                id,
                created_at_ms: t.get("createdAt").and_then(|x| x.as_u64()),
                recurring: t
                    .get("recurring")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
                workspace: workspace.to_string(),
            })
        })
        .collect()
}

/// Scan the given workspaces for agent-managed cron files and list every job
/// found, newest first. Read-only: nothing here writes to the agent's files.
#[tauri::command]
async fn list_agent_cron_tasks(workspaces: Vec<String>) -> Result<Vec<AgentCronTask>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for ws in workspaces {
        if ws.is_empty() || !seen.insert(ws.clone()) {
            continue;
        }
        let file = std::path::Path::new(&ws)
            .join(".claude")
            .join("scheduled_tasks.json");
        if let Ok(text) = tokio::fs::read_to_string(&file).await {
            out.extend(parse_agent_cron_tasks(&ws, &text));
        }
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.created_at_ms));
    Ok(out)
}

/// Remove one agent-created cron job from a workspace's
/// `.claude/scheduled_tasks.json`. Used by the Scheduled Tasks panel's delete
/// action, and after a successful "import into Pixie scheduled task". The file
/// is edited as raw JSON so fields we don't model are preserved verbatim.
/// Fails (and writes nothing) if the file or the job id doesn't exist.
#[tauri::command]
async fn delete_agent_cron_task(workspace: String, id: String) -> Result<(), String> {
    let file = std::path::Path::new(&workspace)
        .join(".claude")
        .join("scheduled_tasks.json");
    let text = tokio::fs::read_to_string(&file)
        .await
        .map_err(|e| format!("Agent cron file not readable ({}): {e}", file.display()))?;
    let mut v: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("Agent cron file is not valid JSON: {e}"))?;

    let Some(tasks) = v.get_mut("tasks").and_then(|t| t.as_array_mut()) else {
        return Err("Agent cron file has no tasks array".to_string());
    };
    let before = tasks.len();
    tasks.retain(|t| t.get("id").and_then(|x| x.as_str()) != Some(id.as_str()));
    if tasks.len() == before {
        return Err(format!(
            "Agent cron job '{id}' not found in {}",
            file.display()
        ));
    }

    let out = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
    // Blocking write in an async command is fine here: tiny file, rare action.
    atomic_write(&file, &out)
}

#[tauri::command]
async fn create_scheduled_task(
    app: AppHandle,
    mut task: ScheduledTask,
) -> Result<ScheduledTask, String> {
    validate_schedule(&task.schedule)?;
    // Same check as `pixie task create`: the workspace must exist now, so a bad
    // path fails here with an explanation instead of as an unexplained error at
    // the scheduled time. The canonical path is what gets stored.
    task.workspace = existing_directory_no_symlink(Path::new(&task.workspace), "Task workspace")?
        .to_string_lossy()
        .to_string();
    if task.id.is_empty() {
        task.id = uuid::Uuid::new_v4().to_string();
    }
    task.next_run = if task.enabled {
        compute_next_run(&task.schedule, Utc::now())
    } else {
        None
    };
    task.last_run = None;
    let mut tasks = load_scheduled_tasks(&app);
    tasks.push(task.clone());
    persist_scheduled_tasks(&app, &tasks)?;
    log::info!(
        "[scheduled] task '{}' created (id={}, {} total, next_run={:?})",
        task.name,
        task.id,
        tasks.len(),
        task.next_run
    );
    Ok(task)
}

#[tauri::command]
async fn update_scheduled_task(app: AppHandle, mut task: ScheduledTask) -> Result<(), String> {
    validate_schedule(&task.schedule)?;
    task.next_run = if task.enabled {
        compute_next_run(&task.schedule, Utc::now())
    } else {
        None
    };
    let mut tasks = load_scheduled_tasks(&app);
    if let Some(existing) = tasks.iter_mut().find(|t| t.id == task.id) {
        // Preserve last_run across edits.
        task.last_run = existing.last_run.clone();
        *existing = task;
    } else {
        return Err("Task not found".into());
    }
    persist_scheduled_tasks(&app, &tasks)
}

#[tauri::command]
async fn delete_scheduled_task(app: AppHandle, task_id: String) -> Result<(), String> {
    let mut tasks = load_scheduled_tasks(&app);
    tasks.retain(|t| t.id != task_id);
    persist_scheduled_tasks(&app, &tasks)
}

#[tauri::command]
async fn toggle_scheduled_task(
    app: AppHandle,
    task_id: String,
    enabled: bool,
) -> Result<(), String> {
    let mut tasks = load_scheduled_tasks(&app);
    if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) {
        t.enabled = enabled;
        t.next_run = if enabled {
            compute_next_run(&t.schedule, Utc::now())
        } else {
            None
        };
    } else {
        return Err("Task not found".into());
    }
    persist_scheduled_tasks(&app, &tasks)
}

/// Fire a task immediately (manual "Run now"). Does not advance next_run.
#[tauri::command]
async fn run_scheduled_task_now(app: AppHandle, task_id: String) -> Result<String, String> {
    let tasks = load_scheduled_tasks(&app);
    let task = tasks
        .into_iter()
        .find(|t| t.id == task_id)
        .ok_or_else(|| "Task not found".to_string())?;

    {
        let mut running = running_tasks().lock().await;
        if running.contains(&task_id) {
            return Err("Scheduled task is already running".into());
        }
        running.insert(task_id.clone());
    }

    let conversation_id = uuid::Uuid::new_v4().to_string();
    log::info!(
        "[scheduled] manual run of '{}' (id={}, engine={}, workspace={})",
        task.name,
        task_id,
        task.engine,
        task.workspace
    );
    let app_for_run = app.clone();
    let conv_for_ret = conversation_id.clone();
    let task_id_for_run = task_id.clone();
    tauri::async_runtime::spawn(async move {
        run_task_headless(app_for_run, task, conversation_id, None).await;
        running_tasks().lock().await.remove(&task_id_for_run);
    });
    Ok(conv_for_ret)
}

#[tauri::command]
async fn list_task_runs(app: AppHandle) -> Result<Vec<TaskRunRecord>, String> {
    Ok(load_task_runs(&app))
}

// ---------------------------------------------------------------------------
// Digital humans: persistence, CRUD, manual runs
// ---------------------------------------------------------------------------

/// Workspace value in a `create_bot` / `update_bot` payload meaning "give this
/// digital human a fresh dedicated folder". Same constant as `NEW_BOT_WORKSPACE`
/// in src/lib/humans.ts. It is resolved before anything is written, so it
/// never reaches `bots.json`.
const NEW_BOT_WORKSPACE: &str = "__new__";

/// Whether a bot payload asks for a fresh dedicated folder instead of naming
/// an existing one. A blank workspace counts as the same request: there is no
/// folder to run in, so the digital human gets its own.
fn wants_dedicated_workspace(workspace: &str) -> bool {
    let trimmed = workspace.trim();
    trimmed.is_empty() || trimmed == NEW_BOT_WORKSPACE
}

#[tauri::command]
async fn list_bots(app: AppHandle) -> Result<Vec<Bot>, String> {
    Ok(load_bots(&app))
}

#[tauri::command]
async fn create_bot(app: AppHandle, mut bot: Bot) -> Result<Bot, String> {
    let name = bot.name.trim();
    if name.is_empty() {
        return Err("Bot name must not be empty".into());
    }
    bot.name = name.to_string();
    if bot.id.is_empty() {
        bot.id = uuid::Uuid::new_v4().to_string();
    }
    // The dedicated folder is made only after the payload is known to be
    // valid, so a rejected create leaves no empty folder behind.
    if wants_dedicated_workspace(&bot.workspace) {
        bot.workspace = new_bot_workspace(&app, &bot.name)?;
    }
    bot.created_at = default_created_at();
    let mut bots = load_bots(&app);
    bots.push(bot.clone());
    persist_bots(&app, &bots)?;
    Ok(bot)
}

#[tauri::command]
async fn update_bot(app: AppHandle, mut bot: Bot) -> Result<(), String> {
    let name = bot.name.trim();
    if name.is_empty() {
        return Err("Bot name must not be empty".into());
    }
    bot.name = name.to_string();
    let mut bots = load_bots(&app);
    // Found first, folder second: an unknown id must not leave a fresh
    // dedicated folder behind.
    if let Some(existing) = bots.iter_mut().find(|b| b.id == bot.id) {
        if wants_dedicated_workspace(&bot.workspace) {
            bot.workspace = new_bot_workspace(&app, &bot.name)?;
        }
        *existing = bot;
    } else {
        return Err("Bot not found".into());
    }
    persist_bots(&app, &bots)
}

#[tauri::command]
async fn delete_bot(app: AppHandle, bot_id: String) -> Result<(), String> {
    let mut bots = load_bots(&app);
    bots.retain(|b| b.id != bot_id);
    persist_bots(&app, &bots)
}

/// Folder-name part of a digital human's dedicated workspace: letters, digits
/// (CJK included) and dashes are kept, everything else folds to '-', then the
/// name is trimmed and capped so it stays filesystem-friendly.
fn bot_workspace_folder_name(name: &str) -> String {
    let folded: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut clean: String = folded.trim_matches('-').chars().take(32).collect();
    if clean.is_empty() {
        clean = "bot".to_string();
    }
    clean
}

/// Create a fresh dedicated workspace directory for a digital human:
/// `<data_dir>/bot_workspaces/<sanitized name>-<id8>`. Digital humans default
/// to their own directory instead of reusing one of the user's existing
/// workspaces, so an agent driving one never reaches files outside its sandbox.
fn new_bot_workspace(app: &AppHandle, name: &str) -> Result<String, String> {
    let clean = bot_workspace_folder_name(name);
    let id8 = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dir = get_data_dir(app)?
        .join("bot_workspaces")
        .join(format!("{clean}-{id8}"));
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create bot workspace {}: {e}", dir.display()))?;
    // Same symlink guard the run path applies to task workspaces.
    let dir = ensure_directory_no_symlink(&dir, "Bot workspace")?;
    // Seed the agent guidance files so digital humans learn the `pixie` CLI
    // contract (scheduled tasks via `pixie task`, not their built-in cron tools).
    write_bot_guidance_files(&dir);
    Ok(dir.to_string_lossy().to_string())
}

/// Create a dedicated workspace on its own. The create wizard normally sends
/// `NEW_BOT_WORKSPACE` inside the `create_bot` payload instead; this command
/// remains for callers that want the folder first.
#[tauri::command]
async fn create_bot_workspace(app: AppHandle, name: String) -> Result<String, String> {
    new_bot_workspace(&app, &name)
}

/// Delimit the guidance block Pixie owns inside a bot workspace's `CLAUDE.md` /
/// `AGENTS.md`. Only the text between the two markers is ever rewritten (see
/// `merge_bot_guidance`), so whatever the agent or the user adds to those
/// files — around or outside the block — survives restarts and upgrades.
const BOT_GUIDANCE_BEGIN: &str = "<!-- pixie:bot-guidance:start -->";
const BOT_GUIDANCE_END: &str = "<!-- pixie:bot-guidance:end -->";

/// The guidance block seeded into each bot workspace's `CLAUDE.md` and
/// `AGENTS.md` (the files agent CLIs auto-read), markers included. A release
/// build names the currently-running binary so the `pixie install-cli`
/// fallback instruction is copy-pasteable even when the CLI is not on PATH yet.
fn bot_guidance_text() -> String {
    // A debug build must not end up as the system `pixie` (it would shadow the
    // release build's CLI), so its guidance names no binary to install.
    let install_hint = if cfg!(debug_assertions) {
        "If `pixie` is not found on PATH: this is a development build of Pixie.
Do NOT install its binary as the system `pixie`. Tell the user to install the
release build of Pixie, which provides the `pixie` command."
            .to_string()
    } else {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "pixie".to_string());
        format!(
            "If `pixie` is not found on PATH, tell the user to run this once:

    {exe} install-cli"
        )
    };
    format!(
        r#"{BOT_GUIDANCE_BEGIN}
# Pixie bot workspace

You are an agent hosted by Pixie, a desktop app. This folder is your sandbox.

## Scheduled / recurring tasks

Manage the user's SCHEDULED TASKS with the `pixie` CLI. Do NOT use your
built-in cron tools (CronCreate / CronList / CronDelete): Pixie's Scheduled
Tasks panel and scheduler cannot see jobs stored in your own
`.claude/scheduled_tasks.json`, and their results never reach the user's
sidebar. Tasks created through `pixie task` run on Pixie's scheduler — the
user sees them, edits them, and each run lands in the sidebar as a chat.

    pixie task list [--json]
    pixie task create --name "..." --workspace <dir> --prompt "..." \
        (--daily HH:MM | --weekdays HH:MM | --every-minutes N | --every-hours N) \
        [--engine ID] [--model ID] [--disabled]
    pixie task enable <id> | pixie task disable <id>
    pixie task delete <id>

Use this workspace as `--workspace` unless the user says otherwise. The
directory must already exist: `pixie task create` does not create it.

When `--engine` is omitted, the task runs on the engine of the bot that owns
this workspace.

{install_hint}
{BOT_GUIDANCE_END}
"#
    )
}

/// Put the guidance block into the current content of a guidance file without
/// losing anything that is not ours. A missing file becomes just the block; a
/// file without markers keeps all of its text and gets the block appended; a
/// file that already has the block has exactly that block swapped for the new
/// one. Merging the same block in again changes nothing, so startup re-seeds
/// touch no file. An unterminated block (end marker missing) runs to the end
/// of the file and is replaced as a whole.
fn merge_bot_guidance(existing: Option<&str>, block: &str) -> String {
    let Some(existing) = existing else {
        return block.to_string();
    };
    let Some(begin) = existing.find(BOT_GUIDANCE_BEGIN) else {
        // No block yet: keep everything that is there and append ours.
        let mut merged = existing.trim_end().to_string();
        if !merged.is_empty() {
            merged.push_str("\n\n");
        }
        merged.push_str(block);
        return merged;
    };
    let after_begin = begin + BOT_GUIDANCE_BEGIN.len();
    let Some(end) = existing[after_begin..].find(BOT_GUIDANCE_END) else {
        return format!("{}{}", &existing[..begin], block);
    };
    let after_end = after_begin + end + BOT_GUIDANCE_END.len();
    // The end marker owns its line break; whatever follows stays as written.
    let rest = &existing[after_end..];
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .unwrap_or(rest);
    format!("{}{}{}", &existing[..begin], block, rest)
}

/// Best-effort merge of the guidance block into a workspace's guidance files;
/// never fails the caller. A file is written only when its merged content
/// differs from what is on disk, and never when it could not be read.
fn write_bot_guidance_files(dir: &std::path::Path) {
    let block = bot_guidance_text();
    for name in ["CLAUDE.md", "AGENTS.md"] {
        let path = dir.join(name);
        let existing = match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                log::warn!("[bots] guidance read failed for {}: {e}", path.display());
                continue;
            }
        };
        let merged = merge_bot_guidance(existing.as_deref(), &block);
        if existing.as_deref() == Some(merged.as_str()) {
            continue;
        }
        if let Err(e) = atomic_write(&path, &merged) {
            log::warn!("[bots] guidance write failed for {}: {e}", path.display());
        }
    }
}

/// Startup hook: refresh the guidance block in every existing bot workspace so
/// bots created before this feature — and a guidance text that changed between
/// builds — stay current with the CLI contract. Only the marked block is
/// touched; the rest of each file is the agent's (or the user's).
fn ensure_bot_guidance_files(app: &AppHandle) {
    for bot in load_bots(app) {
        if bot.workspace.is_empty() {
            continue;
        }
        let dir = std::path::PathBuf::from(&bot.workspace);
        if dir.is_dir() {
            write_bot_guidance_files(&dir);
        }
    }
}

// ---------------------------------------------------------------------------
// Loop tasks: persistence, CRUD, iteration records
// ---------------------------------------------------------------------------

/// In-flight loop-task ids, so the same loop is never run twice concurrently.
static RUNNING_LOOPS: std::sync::OnceLock<StdMutex<HashSet<String>>> = std::sync::OnceLock::new();
/// task_id -> current loop iteration conversation_id. Used to cancel the active
/// child process when the user stops or discards a loop.
static ACTIVE_LOOP_CONVERSATIONS: std::sync::OnceLock<StdMutex<HashMap<String, String>>> =
    std::sync::OnceLock::new();
/// task_id -> builtin cancellation token for the current in-process iteration.
static ACTIVE_LOOP_BUILTIN_CANCELS: std::sync::OnceLock<
    StdMutex<HashMap<String, tokio_util::sync::CancellationToken>>,
> = std::sync::OnceLock::new();
const MAX_CONCURRENT_LOOPS: usize = 3;
/// Hard cap on iterations within a single cycle, independent of the task's own
/// exit conditions. `validate_exit_conditions` already requires a
/// `MaxIterations` guardrail (1-100) for new tasks, but tasks created before
/// that rule or hand-edited `loop_tasks.json` may lack one — this backstop
/// guarantees a cycle always terminates.
const MAX_LOOP_ITERATIONS: u32 = 200;

/// Serializes read-modify-write blocks on loop_tasks.json. Every mutation of
/// the task list must happen inside `with_loop_tasks` so a running cycle and
/// user commands (update/pause/stop) can never clobber each other's writes.
static LOOP_TASKS_MUTEX: std::sync::OnceLock<StdMutex<()>> = std::sync::OnceLock::new();

fn loop_tasks_mutex() -> &'static StdMutex<()> {
    LOOP_TASKS_MUTEX.get_or_init(|| StdMutex::new(()))
}

/// Run `f` with exclusive access to the loop-task store. `f` receives the
/// freshly loaded tasks and returns its result; if it reports changes (Ok(true)
/// or a value to persist), the mutated list is persisted before the lock is
/// released. Keep the closure free of `.await`s — the lock is a sync mutex and
/// must not be held across await points.
fn with_loop_tasks<T>(
    app: &AppHandle,
    f: impl FnOnce(&mut Vec<LoopTask>) -> Result<(T, bool), String>,
) -> Result<T, String> {
    let _guard = loop_tasks_mutex()
        .lock()
        .map_err(|_| "Loop task store is unavailable".to_string())?;
    let mut tasks = load_loop_tasks(app);
    let (value, changed) = f(&mut tasks)?;
    if changed {
        persist_loop_tasks(app, &tasks)?;
    }
    Ok(value)
}

fn running_loops() -> &'static StdMutex<HashSet<String>> {
    RUNNING_LOOPS.get_or_init(|| StdMutex::new(HashSet::new()))
}

fn active_loop_conversations() -> &'static StdMutex<HashMap<String, String>> {
    ACTIVE_LOOP_CONVERSATIONS.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn active_loop_builtin_cancels(
) -> &'static StdMutex<HashMap<String, tokio_util::sync::CancellationToken>> {
    ACTIVE_LOOP_BUILTIN_CANCELS.get_or_init(|| StdMutex::new(HashMap::new()))
}

struct RunningLoopGuard {
    task_id: String,
}

impl Drop for RunningLoopGuard {
    fn drop(&mut self) {
        if let Ok(mut running) = running_loops().lock() {
            running.remove(&self.task_id);
        }
        if let Ok(mut active) = active_loop_conversations().lock() {
            active.remove(&self.task_id);
        }
        if let Ok(mut cancels) = active_loop_builtin_cancels().lock() {
            cancels.remove(&self.task_id);
        }
    }
}

fn try_register_running_loop(task_id: &str) -> Result<RunningLoopGuard, String> {
    let mut running = running_loops()
        .lock()
        .map_err(|_| "Loop registry is unavailable".to_string())?;
    if running.contains(task_id) {
        return Err("Loop task is already running".into());
    }
    if running.len() >= MAX_CONCURRENT_LOOPS {
        return Err(format!(
            "Too many concurrent loops (max {})",
            MAX_CONCURRENT_LOOPS
        ));
    }
    running.insert(task_id.to_string());
    Ok(RunningLoopGuard {
        task_id: task_id.to_string(),
    })
}

fn load_loop_tasks(app: &AppHandle) -> Vec<LoopTask> {
    read_local_data_file_if_exists(app, LOOP_TASKS_FILE, "loop tasks")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn persist_loop_tasks(app: &AppHandle, tasks: &[LoopTask]) -> Result<(), String> {
    let path = local_data_file_path(app, LOOP_TASKS_FILE, "loop tasks")?;
    let json = serde_json::to_string_pretty(tasks)
        .map_err(|e| format!("Failed to serialize loop tasks: {}", e))?;
    atomic_write(&path, &json).map_err(|e| format!("Failed to write loop tasks: {}", e))
}

fn load_loop_iterations(app: &AppHandle) -> Vec<LoopIterationRecord> {
    read_local_data_file_if_exists(app, LOOP_ITERATIONS_FILE, "loop iterations")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn prune_loop_iterations(
    mut iterations: Vec<LoopIterationRecord>,
    task_id: &str,
) -> Vec<LoopIterationRecord> {
    let mut seen_for_task = 0usize;
    iterations = iterations
        .into_iter()
        .rev()
        .filter(|r| {
            if r.loop_task_id == task_id {
                seen_for_task += 1;
                seen_for_task <= 100
            } else {
                true
            }
        })
        .collect::<Vec<_>>();
    iterations.reverse();
    while iterations.len() > 1000 {
        let remove_idx = iterations
            .iter()
            .position(|r| r.loop_task_id != task_id)
            .unwrap_or(0);
        iterations.remove(remove_idx);
    }
    iterations
}

fn record_loop_iteration(app: &AppHandle, record: LoopIterationRecord) {
    let Ok(path) = local_data_file_path(app, LOOP_ITERATIONS_FILE, "loop iterations") else {
        return;
    };
    let mut iterations: Vec<LoopIterationRecord> =
        read_application_data_file_if_exists(&path, "loop iterations")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
    let task_id = record.loop_task_id.clone();
    iterations.retain(|r| r.id != record.id);
    iterations.push(record);
    iterations = prune_loop_iterations(iterations, &task_id);
    if let Ok(json) = serde_json::to_string_pretty(&iterations) {
        let _ = atomic_write(&path, &json);
    }
}

fn validate_exit_conditions(conditions: &[LoopExitCondition]) -> Result<(), String> {
    if conditions.is_empty() {
        return Err("At least one exit condition is required".into());
    }
    let has_iteration_cap = conditions
        .iter()
        .any(|c| matches!(c, LoopExitCondition::MaxIterations { .. }));
    if !has_iteration_cap {
        return Err("Loop tasks must include a max_iterations guardrail".into());
    }
    for c in conditions {
        match c {
            LoopExitCondition::MaxIterations { max } => {
                if *max < 1 || *max > 100 {
                    return Err("max iterations must be 1-100".into());
                }
            }
            LoopExitCondition::NoErrorPattern { pattern } => {
                regex::Regex::new(pattern)
                    .map_err(|e| format!("Invalid regex for no_error_pattern: {}", e))?;
            }
            LoopExitCondition::SuccessPattern { pattern } => {
                regex::Regex::new(pattern)
                    .map_err(|e| format!("Invalid regex for success_pattern: {}", e))?;
            }
            LoopExitCondition::OutputUnchanged { streak } => {
                if *streak < 1 || *streak > 20 {
                    return Err("output_unchanged streak must be 1-20".into());
                }
            }
            LoopExitCondition::ManualOnly => {}
        }
    }
    Ok(())
}

fn validate_loop_task(task: &LoopTask) -> Result<(), String> {
    if task.name.trim().is_empty() {
        return Err("Loop name is required".into());
    }
    if task.workspace.trim().is_empty() {
        return Err("Loop workspace is required".into());
    }
    if task.initial_prompt.trim().is_empty() {
        return Err("Initial prompt is required".into());
    }
    if task.result_template.trim().is_empty() {
        return Err("Result template is required".into());
    }
    if !task.result_template.contains("{{previous_result}}") {
        return Err("Result template must include {{previous_result}}".into());
    }
    validate_exit_conditions(&task.exit_conditions)?;
    if let Some(schedule) = task.schedule.as_ref() {
        validate_schedule(schedule)?;
    }
    Ok(())
}

/// Frontend edits replace the user-authored loop definition but must not reset
/// runtime state. Runtime fields are owned by the loop executor.
fn merge_loop_task_update(existing: &LoopTask, mut incoming: LoopTask) -> LoopTask {
    incoming.id = existing.id.clone();
    incoming.created_at = existing.created_at.clone();
    incoming.iteration = existing.iteration;
    incoming.status = existing.status.clone();
    incoming.last_result = existing.last_result.clone();
    incoming.unchanged_streak = existing.unchanged_streak;
    incoming.last_run = existing.last_run.clone();
    incoming.next_run = match (incoming.enabled, incoming.schedule.as_ref()) {
        (true, Some(schedule)) if !matches!(existing.status, LoopTaskStatus::Running) => {
            compute_next_run(schedule, Utc::now())
        }
        (true, Some(_)) => existing.next_run.clone(),
        _ => None,
    };
    incoming
}

/// Collapse all runs of whitespace to single spaces and trim — used to compare
/// two iterations' outputs for "no new findings" while ignoring formatting noise.
fn normalize_for_compare(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Check whether any exit condition is satisfied given the iteration count, the
/// agent's output text, and the current convergence streak.
fn check_exit_conditions(
    conditions: &[LoopExitCondition],
    iteration: u32,
    result: &str,
    unchanged_streak: u32,
) -> bool {
    for c in conditions {
        match c {
            LoopExitCondition::MaxIterations { max } => {
                if iteration >= *max {
                    return true;
                }
            }
            LoopExitCondition::NoErrorPattern { pattern } => {
                if let Ok(re) = regex::Regex::new(pattern) {
                    // "No error" means the pattern does NOT match — the output
                    // is clean.
                    if !re.is_match(result) {
                        return true;
                    }
                }
            }
            LoopExitCondition::SuccessPattern { pattern } => {
                if let Ok(re) = regex::Regex::new(pattern) {
                    if re.is_match(result) {
                        return true;
                    }
                }
            }
            LoopExitCondition::OutputUnchanged { streak } => {
                if unchanged_streak >= *streak {
                    return true;
                }
            }
            LoopExitCondition::ManualOnly => {
                // Never auto-exit; the user must pause/stop manually.
            }
        }
    }
    false
}

/// Format a human-readable description of which exit condition was met.
fn format_exit_condition_met(
    conditions: &[LoopExitCondition],
    iteration: u32,
    result: &str,
    unchanged_streak: u32,
) -> String {
    for cond in conditions {
        match cond {
            LoopExitCondition::MaxIterations { max } => {
                if iteration >= *max {
                    return format!("Reached maximum iteration count ({} iterations)", max);
                }
            }
            LoopExitCondition::NoErrorPattern { pattern } => {
                if let Ok(re) = regex::Regex::new(pattern) {
                    if !re.is_match(result) {
                        return format!("No errors matching pattern /{}/ found", pattern);
                    }
                }
            }
            LoopExitCondition::SuccessPattern { pattern } => {
                if let Ok(re) = regex::Regex::new(pattern) {
                    if re.is_match(result) {
                        return format!("Success pattern /{}/ matched", pattern);
                    }
                }
            }
            LoopExitCondition::OutputUnchanged { streak } => {
                if unchanged_streak >= *streak {
                    return format!("Output unchanged for {} consecutive iteration(s)", streak);
                }
            }
            LoopExitCondition::ManualOnly => {}
        }
    }
    "Exit condition met".to_string()
}

/// Extract a summary of changes from the agent output.
/// This parses tool use events like file edits to summarize what was changed.
fn extract_changes_summary(result: &str) -> Option<String> {
    let mut files_edited: Vec<String> = Vec::new();
    let mut files_created: Vec<String> = Vec::new();
    let mut commands_run: Vec<String> = Vec::new();

    for line in result.lines() {
        // Look for patterns indicating file operations
        if line.contains("Edit:") || line.contains("Editing") {
            if let Some(path) = extract_file_path(line) {
                files_edited.push(path);
            }
        }
        if line.contains("Write:") || line.contains("Writing") || line.contains("Created") {
            if let Some(path) = extract_file_path(line) {
                files_created.push(path);
            }
        }
        if line.contains("Bash:") || line.contains("Command:") || line.contains("Running") {
            if let Some(cmd) = extract_command(line) {
                commands_run.push(cmd);
            }
        }
    }

    if files_edited.is_empty() && files_created.is_empty() && commands_run.is_empty() {
        return None;
    }

    let mut summary_parts = Vec::new();
    if !files_edited.is_empty() {
        let unique: Vec<_> = files_edited.iter().map(|s| s.as_str()).collect();
        let unique: HashSet<_> = unique.into_iter().collect();
        if unique.len() == 1 {
            summary_parts.push("Edited 1 file".to_string());
        } else {
            summary_parts.push(format!("Edited {} files", unique.len()));
        }
    }
    if !files_created.is_empty() {
        let unique: Vec<_> = files_created.iter().map(|s| s.as_str()).collect();
        let unique: HashSet<_> = unique.into_iter().collect();
        if unique.len() == 1 {
            summary_parts.push("Created 1 file".to_string());
        } else {
            summary_parts.push(format!("Created {} files", unique.len()));
        }
    }
    if !commands_run.is_empty() {
        summary_parts.push(format!("Ran {} command(s)", commands_run.len()));
    }

    if summary_parts.is_empty() {
        None
    } else {
        Some(summary_parts.join(", "))
    }
}

/// Extract a file path from a line mentioning file operations.
fn extract_file_path(line: &str) -> Option<String> {
    // Look for patterns like "Edit: src/main.rs" or "Writing to file: /path/to/file.txt"
    let line = line.trim();
    if let Some(idx) = line.find(":") {
        let after = line[idx + 1..].trim();
        if !after.is_empty() && (after.contains("/") || after.contains("\\")) {
            Some(after.to_string())
        } else {
            line.split("file:")
                .nth(1)
                .map(|rest| rest.trim().to_string())
        }
    } else {
        None
    }
}

/// Extract a command from a line mentioning command execution.
fn extract_command(line: &str) -> Option<String> {
    if let Some(idx) = line.find("$") {
        Some(line[idx + 1..].trim().to_string())
    } else {
        line.split("Command:")
            .nth(1)
            .map(|rest| rest.trim().to_string())
    }
}

fn should_schedule_next_loop_cycle(status: &LoopTaskStatus, enabled: bool) -> bool {
    enabled && matches!(status, LoopTaskStatus::Completed)
}

fn ensure_loop_task_can_run(task: &LoopTask) -> Result<(), String> {
    if !task.enabled {
        return Err("Loop task is disabled".into());
    }
    Ok(())
}

/// Try to read PROGRESS.md from the workspace directory (State primitive).
fn read_progress_md(workspace: &str) -> Option<String> {
    let workspace = ensure_directory_no_symlink(Path::new(workspace), "Workspace").ok()?;
    let path = workspace.join("PROGRESS.md");
    read_regular_file_no_symlink(&path, "progress").ok()
}

async fn cancel_active_loop_iteration(app: &AppHandle, task_id: &str) {
    let conversation_id = active_loop_conversations()
        .lock()
        .ok()
        .and_then(|active| active.get(task_id).cloned());

    let Some(conversation_id) = conversation_id else {
        return;
    };

    if let Some(token) = active_loop_builtin_cancels()
        .lock()
        .ok()
        .and_then(|cancels| cancels.get(task_id).cloned())
    {
        log::info!(
            "[loop] cancelling builtin iteration for task {} conv {}",
            task_id,
            conversation_id
        );
        token.cancel();
        return;
    }

    // ACP iteration: cancel through the session (session/cancel + discharge
    // pending permissions), mirroring stop_generation's ACP branch. Marking
    // the conversation stopped FIRST makes the reader finalize silently; the
    // headless runner maps the resulting Stopped outcome to a failed
    // iteration without emitting a stray agent-error.
    {
        let acp_sessions = state_acp_sessions_ref(app);
        let mut sessions = acp_sessions.lock().await;
        if let Some(session) = sessions.get_mut(&conversation_id) {
            log::info!(
                "[loop] cancelling ACP iteration for task {} conv {}",
                task_id,
                conversation_id
            );
            app.state::<AppState>()
                .stopped_convs
                .lock()
                .await
                .insert(conversation_id.clone());
            if let Err(e) = session.cancel().await {
                log::warn!("[loop] ACP session/cancel failed: {}", e);
            }
            session.cancel_pending_permissions().await;
            return;
        }
    }

    let state = app.state::<AppState>();
    let pid = {
        let registry = state.kill_registry.lock().await;
        registry.get(&conversation_id).copied()
    };

    if let Some(pid) = pid {
        log::info!(
            "[loop] killing active iteration pid {} for task {} conv {}",
            pid,
            task_id,
            conversation_id
        );
        let _ = tokio::process::Command::new("kill")
            .arg(pid.to_string())
            .kill_on_drop(true)
            .output()
            .await;
    }
}

#[tauri::command]
async fn list_loop_tasks(app: AppHandle) -> Result<Vec<LoopTask>, String> {
    Ok(load_loop_tasks(&app))
}

#[tauri::command]
async fn create_loop_task(app: AppHandle, mut task: LoopTask) -> Result<LoopTask, String> {
    validate_loop_task(&task)?;
    if task.id.is_empty() {
        task.id = uuid::Uuid::new_v4().to_string();
    }
    if task.created_at.is_empty() {
        task.created_at = Utc::now().to_rfc3339();
    }
    task.iteration = 0;
    task.status = LoopTaskStatus::Idle;
    task.last_result = None;
    task.unchanged_streak = 0;
    task.next_run = None;
    // If scheduled + enabled, compute first next_run.
    if task.enabled {
        if let Some(sched) = task.schedule.as_ref() {
            task.next_run = compute_next_run(sched, Utc::now());
        }
    }
    let created = task.clone();
    with_loop_tasks(&app, |tasks| {
        tasks.push(created.clone());
        Ok(((), true))
    })?;
    Ok(task)
}

#[tauri::command]
async fn update_loop_task(app: AppHandle, task: LoopTask) -> Result<(), String> {
    validate_loop_task(&task)?;
    let cancel_id = with_loop_tasks(&app, |tasks| {
        let Some(idx) = tasks.iter().position(|t| t.id == task.id) else {
            return Err("Loop task not found".to_string());
        };
        let should_cancel = matches!(tasks[idx].status, LoopTaskStatus::Running) && !task.enabled;
        tasks[idx] = merge_loop_task_update(&tasks[idx], task);
        if should_cancel {
            tasks[idx].status = LoopTaskStatus::Aborted;
        }
        Ok((should_cancel.then(|| tasks[idx].id.clone()), true))
    })?;
    if let Some(task_id) = cancel_id {
        let _ = app.emit(
            "loop-cycle-complete",
            serde_json::json!({ "task_id": task_id.clone(), "status": "aborted" }),
        );
        cancel_active_loop_iteration(&app, &task_id).await;
    }
    Ok(())
}

#[tauri::command]
async fn delete_loop_task(app: AppHandle, task_id: String) -> Result<(), String> {
    cancel_active_loop_iteration(&app, &task_id).await;
    let mut tasks = load_loop_tasks(&app);
    tasks.retain(|t| t.id != task_id);
    persist_loop_tasks(&app, &tasks)?;
    // Also remove iterations for this task.
    let mut iterations = load_loop_iterations(&app);
    iterations.retain(|r| r.loop_task_id != task_id);
    let Ok(path) = local_data_file_path(&app, LOOP_ITERATIONS_FILE, "loop iterations") else {
        return Ok(());
    };
    if let Ok(json) = serde_json::to_string_pretty(&iterations) {
        let _ = atomic_write(&path, &json);
    }
    Ok(())
}

#[tauri::command]
async fn toggle_loop_task(app: AppHandle, task_id: String, enabled: bool) -> Result<(), String> {
    let should_cancel = with_loop_tasks(&app, |tasks| {
        let Some(task) = tasks.iter_mut().find(|t| t.id == task_id) else {
            return Err("Loop task not found".to_string());
        };
        let should_cancel = !enabled && matches!(task.status, LoopTaskStatus::Running);
        task.enabled = enabled;
        if should_cancel {
            task.status = LoopTaskStatus::Aborted;
        }
        task.next_run = match (enabled, task.schedule.as_ref()) {
            (true, Some(sched)) => compute_next_run(sched, Utc::now()),
            _ => None,
        };
        Ok((should_cancel, true))
    })?;
    if should_cancel {
        let _ = app.emit(
            "loop-cycle-complete",
            serde_json::json!({ "task_id": task_id.clone(), "status": "aborted" }),
        );
        cancel_active_loop_iteration(&app, &task_id).await;
    }
    Ok(())
}

#[tauri::command]
async fn list_loop_iterations(
    app: AppHandle,
    task_id: String,
) -> Result<Vec<LoopIterationRecord>, String> {
    let iterations = load_loop_iterations(&app);
    Ok(iterations
        .into_iter()
        .filter(|r| r.loop_task_id == task_id)
        .collect())
}

/// All iteration records across every loop task. Used at frontend load time to
/// reconstruct loop-iteration conversations from durable backend data (so they
/// survive app restarts regardless of the chat-history debounce).
#[tauri::command]
async fn list_all_loop_iterations(app: AppHandle) -> Result<Vec<LoopIterationRecord>, String> {
    Ok(load_loop_iterations(&app))
}

// ---------------------------------------------------------------------------
// Loop execution engine
// ---------------------------------------------------------------------------

/// Run a single loop iteration: construct the prompt, spawn headless, read
/// the result, check exit conditions, and record the iteration.
struct LoopIterationOutcome {
    prompt: String,
    result: String,
    status: String,
    exit_met: bool,
    unchanged_streak: u32,
}

async fn run_loop_iteration(
    app: &AppHandle,
    task: &LoopTask,
    conversation_id: String,
) -> LoopIterationOutcome {
    let started = Utc::now();

    // Construct the prompt for this iteration.
    let prompt = if task.iteration == 0 {
        task.initial_prompt.clone()
    } else {
        let prev = task
            .last_result
            .as_deref()
            .unwrap_or("(no previous result)");
        task.result_template.replace("{{previous_result}}", prev)
    };

    // Resolve the task's engine: legacy native ids map onto their ACP agent.
    // An unresolvable one is handled AFTER `loop-iteration-started` below, so
    // the iteration's conversation exists by the time its agent-error arrives.
    let resolved_engine = engine::normalize_engine_id(&task.engine);
    let workspace = match ensure_directory_no_symlink(Path::new(&task.workspace), "Loop workspace")
    {
        Ok(path) => path.to_string_lossy().to_string(),
        Err(e) => {
            let message = format!("Workspace unavailable: {}", e);
            log::error!("[loop] workspace check failed for '{}': {}", task.name, e);
            let _ = app.emit(
                "agent-error",
                ResponseError {
                    conversation_id: conversation_id.clone(),
                    error: message.clone(),
                },
            );
            record_loop_iteration(
                app,
                LoopIterationRecord {
                    id: conversation_id,
                    loop_task_id: task.id.clone(),
                    iteration: task.iteration + 1,
                    prompt: prompt.clone(),
                    result: message,
                    status: "error".into(),
                    started_at: started.to_rfc3339(),
                    finished_at: Utc::now().to_rfc3339(),
                    exit_met: false,
                    progress_snapshot: None,
                },
            );
            return LoopIterationOutcome {
                prompt,
                result: String::new(),
                status: "error".into(),
                exit_met: false,
                unchanged_streak: 0,
            };
        }
    };

    if let Ok(mut active) = active_loop_conversations().lock() {
        active.insert(task.id.clone(), conversation_id.clone());
    }

    log::info!(
        "[loop] '{}' iter {}: spawning {} (prompt_len={}, prev_result_len={})",
        task.name,
        task.iteration + 1,
        resolved_engine
            .as_ref()
            .copied()
            .unwrap_or(task.engine.as_str()),
        prompt.len(),
        task.last_result.as_deref().map(str::len).unwrap_or(0),
    );

    // Tell the frontend to open a real (streaming) conversation for this
    // iteration, so the user can watch it execute like a normal chat — folded
    // under the loop in the sidebar. Emitted before spawn so the conversation
    // exists before the first agent-* event arrives.
    let _ = app.emit(
        "loop-iteration-started",
        serde_json::json!({
            "task_id": task.id,
            "task_name": task.name,
            "iteration": task.iteration + 1,
            "conversation_id": conversation_id,
            "workspace": workspace,
            // The stored id when it no longer resolves, so the conversation
            // still carries what the task asked for.
            "engine": resolved_engine.as_ref().copied().unwrap_or(task.engine.as_str()),
            "prompt": prompt,
        }),
    );

    let engine_id: &str = match resolved_engine {
        Ok(id) => id,
        Err(e) => {
            // A task naming an engine that no longer exists (a removed native
            // id with no ACP agent behind it): fail the iteration, loudly.
            let message = format!("Unknown agent engine '{}': {e}", task.engine);
            log::error!("[loop] '{}': {}", task.name, message);
            let _ = app.emit(
                "agent-error",
                ResponseError {
                    conversation_id: conversation_id.clone(),
                    error: message.clone(),
                },
            );
            record_loop_iteration(
                app,
                LoopIterationRecord {
                    id: conversation_id,
                    loop_task_id: task.id.clone(),
                    iteration: task.iteration + 1,
                    prompt: prompt.clone(),
                    result: message,
                    status: "error".into(),
                    started_at: started.to_rfc3339(),
                    finished_at: Utc::now().to_rfc3339(),
                    exit_met: false,
                    progress_snapshot: None,
                },
            );
            return LoopIterationOutcome {
                prompt,
                result: String::new(),
                status: "error".into(),
                exit_met: false,
                unchanged_streak: 0,
            };
        }
    };

    if engine_id == "builtin" {
        return run_builtin_loop_iteration(app, task, &workspace, conversation_id, prompt, started)
            .await;
    }

    // ACP agents: events stream live into the iteration's conversation, like
    // an interactive turn.
    if engine::acp::is_acp_engine_id(engine_id) {
        let engine_id_owned = engine_id.to_string();
        let app_for_stream = app.clone();
        let conv_id_for_stream = conversation_id.clone();
        let mut stream_had_error = false;
        let result = run_acp_headless_turn(
            &app_for_stream,
            &engine_id_owned,
            &conversation_id,
            &prompt,
            Some(workspace.as_str()),
            None, // LoopTask carries no per-task model choice yet
            |events| {
                for evt in events {
                    if matches!(evt, NormalizedEvent::Error { .. }) {
                        stream_had_error = true;
                    }
                }
                emit_agent_events(&app_for_stream, &conv_id_for_stream, events);
            },
        )
        .await;

        app.state::<AppState>()
            .kill_registry
            .lock()
            .await
            .remove(&conversation_id);
        if let Ok(mut active) = active_loop_conversations().lock() {
            active.remove(&task.id);
        }

        let (full_text, status) = match result {
            AcpHeadlessOutcome::Done(text) if !stream_had_error => {
                let _ = app.emit(
                    "agent-done",
                    ResponseDone {
                        conversation_id: conversation_id.clone(),
                        full_text: text.clone(),
                    },
                );
                (text, "ok")
            }
            AcpHeadlessOutcome::Done(text) => (text, "error"),
            AcpHeadlessOutcome::Stopped => (String::new(), "error"),
            AcpHeadlessOutcome::Errored(message) => {
                let _ = app.emit(
                    "agent-error",
                    ResponseError {
                        conversation_id: conversation_id.clone(),
                        error: message.clone(),
                    },
                );
                (message, "error")
            }
        };

        let finished = Utc::now();
        let prev = normalize_for_compare(task.last_result.as_deref().unwrap_or(""));
        let new_streak: u32 =
            if status == "ok" && !prev.is_empty() && prev == normalize_for_compare(&full_text) {
                task.unchanged_streak.saturating_add(1)
            } else {
                0
            };
        let exit_met = check_exit_conditions(
            &task.exit_conditions,
            task.iteration + 1,
            &full_text,
            new_streak,
        );
        log::info!(
            "[loop] '{}' iter {} (acp): status={}, result_len={}, unchanged_streak={}, exit_met={}",
            task.name,
            task.iteration + 1,
            status,
            full_text.len(),
            new_streak,
            exit_met,
        );
        let progress_snapshot = read_progress_md(&workspace);
        let truncated: String = full_text.chars().take(50_000).collect();
        record_loop_iteration(
            app,
            LoopIterationRecord {
                id: conversation_id,
                loop_task_id: task.id.clone(),
                iteration: task.iteration + 1,
                prompt: prompt.clone(),
                result: truncated.clone(),
                status: status.into(),
                started_at: started.to_rfc3339(),
                finished_at: finished.to_rfc3339(),
                exit_met,
                progress_snapshot,
            },
        );
        return LoopIterationOutcome {
            prompt,
            result: truncated,
            status: status.into(),
            exit_met,
            unchanged_streak: new_streak,
        };
    }

    // Not builtin and not a registry agent — unreachable after the engine
    // resolution above (normalize_engine_id already rejected unknown ids).
    LoopIterationOutcome {
        prompt,
        result: String::new(),
        status: "error".into(),
        exit_met: false,
        unchanged_streak: 0,
    }
}

async fn run_builtin_loop_iteration(
    app: &AppHandle,
    task: &LoopTask,
    workspace: &str,
    conversation_id: String,
    prompt: String,
    started: DateTime<Utc>,
) -> LoopIterationOutcome {
    let api_key = engine::builtin::get_api_key();
    if api_key.is_empty() {
        let error = engine::builtin::NO_API_KEY_ERROR.to_string();
        let _ = app.emit(
            "agent-error",
            ResponseError {
                conversation_id: conversation_id.clone(),
                error: error.clone(),
            },
        );
        record_loop_iteration(
            app,
            LoopIterationRecord {
                id: conversation_id,
                loop_task_id: task.id.clone(),
                iteration: task.iteration + 1,
                prompt: prompt.clone(),
                result: error,
                status: "error".into(),
                started_at: started.to_rfc3339(),
                finished_at: Utc::now().to_rfc3339(),
                exit_met: false,
                progress_snapshot: None,
            },
        );
        if let Ok(mut active) = active_loop_conversations().lock() {
            active.remove(&task.id);
        }
        return LoopIterationOutcome {
            prompt,
            result: String::new(),
            status: "error".into(),
            exit_met: false,
            unchanged_streak: 0,
        };
    }

    let token = tokio_util::sync::CancellationToken::new();
    if let Ok(mut cancels) = active_loop_builtin_cancels().lock() {
        cancels.insert(task.id.clone(), token.clone());
    }

    let base_url = engine::builtin::get_base_url();
    let mut session = BuiltinSession::new(
        &conversation_id,
        None,
        None,
        workspace,
        &api_key,
        base_url.as_deref(),
    );
    let app_for_stream = app.clone();
    let conv_id_for_stream = conversation_id.clone();
    let mut stream_had_error = false;
    let result = session
        .run_turn_with_cancel_token(&prompt, &[], token, |evt| {
            if matches!(evt, NormalizedEvent::Error { .. }) {
                stream_had_error = true;
            }
            emit_agent_events(&app_for_stream, &conv_id_for_stream, &[evt]);
        })
        .await;

    if let Ok(mut cancels) = active_loop_builtin_cancels().lock() {
        cancels.remove(&task.id);
    }
    if let Ok(mut active) = active_loop_conversations().lock() {
        active.remove(&task.id);
    }

    let finished = Utc::now();
    let (full_text, status) = match result {
        Ok((text, had_error)) if !had_error && !stream_had_error => {
            let _ = app.emit(
                "agent-done",
                ResponseDone {
                    conversation_id: conversation_id.clone(),
                    full_text: text.clone(),
                },
            );
            (text, "ok")
        }
        Ok((text, _)) => (text, "error"),
        Err(e) => {
            let message = e.to_string();
            let _ = app.emit(
                "agent-error",
                ResponseError {
                    conversation_id: conversation_id.clone(),
                    error: message.clone(),
                },
            );
            (message, "error")
        }
    };

    let prev = normalize_for_compare(task.last_result.as_deref().unwrap_or(""));
    let new_streak: u32 =
        if status == "ok" && !prev.is_empty() && prev == normalize_for_compare(&full_text) {
            task.unchanged_streak.saturating_add(1)
        } else {
            0
        };
    let exit_met = check_exit_conditions(
        &task.exit_conditions,
        task.iteration + 1,
        &full_text,
        new_streak,
    );
    let progress_snapshot = read_progress_md(&task.workspace);
    let truncated: String = full_text.chars().take(50_000).collect();

    record_loop_iteration(
        app,
        LoopIterationRecord {
            id: conversation_id,
            loop_task_id: task.id.clone(),
            iteration: task.iteration + 1,
            prompt: prompt.clone(),
            result: truncated.clone(),
            status: status.into(),
            started_at: started.to_rfc3339(),
            finished_at: finished.to_rfc3339(),
            exit_met,
            progress_snapshot,
        },
    );

    LoopIterationOutcome {
        prompt,
        result: truncated,
        status: status.into(),
        exit_met,
        unchanged_streak: new_streak,
    }
}

/// Run a complete loop cycle: iterate until an exit condition is met, the loop
/// is paused/stopped externally, or an error occurs.
async fn run_loop_cycle(app: AppHandle, task_id: String, _guard: RunningLoopGuard) {
    // Set initial status to Running and send a notification.
    {
        let header = with_loop_tasks(&app, |tasks| {
            let Some(task) = tasks.iter_mut().find(|t| t.id == task_id) else {
                return Err("disappeared before cycle start".to_string());
            };
            if !task.enabled
                || matches!(
                    task.status,
                    LoopTaskStatus::Paused
                        | LoopTaskStatus::Aborted
                        | LoopTaskStatus::Completed
                        | LoopTaskStatus::Error
                )
            {
                return Err("not startable (disabled or in a terminal state)".to_string());
            }
            task.status = LoopTaskStatus::Running;
            let header = (
                task.name.clone(),
                task.workspace.clone(),
                task.engine.clone(),
                task.exit_conditions.len(),
            );
            let _ = persist_loop_tasks(&app, tasks);
            Ok((header, true))
        });
        match header {
            Ok((task_name, workspace, engine, exit_count)) => {
                let dir_label = basename(&workspace);
                log::info!(
                    "[loop] '{}' cycle started: workspace={}, engine={:?}, {} exit condition(s), hard cap {} iterations",
                    task_name,
                    workspace,
                    engine,
                    exit_count,
                    MAX_LOOP_ITERATIONS
                );

                use tauri_plugin_notification::NotificationExt;
                let title = format!("🔄 {}", task_name);
                let _ = app
                    .notification()
                    .builder()
                    .title(&title)
                    .body(format!("Loop starting in {}…", dir_label))
                    .show();
            }
            Err(e) => {
                log::error!("[loop] task {} {}", task_id, e);
                return;
            }
        }
    }

    let _ = app.emit(
        "loop-cycle-started",
        serde_json::json!({ "task_id": task_id.clone() }),
    );

    // Main iteration loop.
    loop {
        // Reload task to check for external pause/stop.
        let fresh_tasks = load_loop_tasks(&app);
        let fresh_task = fresh_tasks.iter().find(|t| t.id == task_id).cloned();

        let Some(fresh_task) = fresh_task else {
            log::error!("[loop] task {} disappeared during cycle", task_id);
            break;
        };

        // If the task was paused, aborted, or disabled externally, stop iterating.
        if matches!(
            fresh_task.status,
            LoopTaskStatus::Paused
                | LoopTaskStatus::Aborted
                | LoopTaskStatus::Completed
                | LoopTaskStatus::Error
        ) || !fresh_task.enabled
        {
            break;
        }

        // Backstop: even if the task's exit conditions never fire (legacy data
        // without a MaxIterations guardrail, or outputs that keep changing
        // slightly), a cycle must not run forever.
        if fresh_task.iteration >= MAX_LOOP_ITERATIONS {
            log::warn!(
                "[loop] '{}' hit the hard iteration cap ({}) — completing",
                fresh_task.name,
                MAX_LOOP_ITERATIONS
            );
            let cap_reason = format!(
                "Reached hard iteration cap ({} iterations) before an exit condition fired",
                MAX_LOOP_ITERATIONS
            );
            with_loop_tasks(&app, |tasks| {
                if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) {
                    if matches!(t.status, LoopTaskStatus::Running) {
                        t.status = LoopTaskStatus::Completed;
                        t.completion_reason = Some(cap_reason.clone());
                    }
                }
                Ok(((), true))
            })
            .ok();
            let _ = app.emit(
                "loop-cycle-complete",
                serde_json::json!({
                    "task_id": task_id.clone(),
                    "status": "completed",
                    "reason": cap_reason,
                }),
            );
            break;
        }

        // If the workspace no longer exists or is symlinked, stop with an error.
        if ensure_directory_no_symlink(Path::new(&fresh_task.workspace), "Loop workspace").is_err()
        {
            log::error!("[loop] workspace vanished for '{}'", fresh_task.name);
            with_loop_tasks(&app, |tasks| {
                if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) {
                    t.status = LoopTaskStatus::Error;
                }
                Ok(((), true))
            })
            .ok();
            break;
        }

        let conversation_id = uuid::Uuid::new_v4().to_string();
        let outcome = run_loop_iteration(&app, &fresh_task, conversation_id.clone()).await;

        // Update the task's iteration count, last_result, and convergence streak.
        let outcome_applied = with_loop_tasks(&app, |tasks| {
            let mut applied = false;
            if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) {
                if matches!(t.status, LoopTaskStatus::Running | LoopTaskStatus::Idle) && t.enabled {
                    t.iteration += 1;
                    t.last_result = Some(outcome.result.clone());
                    t.unchanged_streak = outcome.unchanged_streak;
                    applied = true;
                }
            }
            Ok((applied, applied))
        })
        .unwrap_or(false);

        let _ = app.emit(
            "loop-iteration-complete",
            serde_json::json!({
                "task_id": task_id.clone(),
                "task_name": fresh_task.name.clone(),
                "iteration": fresh_task.iteration + 1,
                "conversation_id": conversation_id.clone(),
                "workspace": fresh_task.workspace.clone(),
                "engine": fresh_task.engine.clone(),
                "prompt": outcome.prompt.clone(),
                "result": outcome.result.clone(),
                "status": outcome.status.clone(),
                "exit_met": outcome.exit_met,
            }),
        );

        if outcome.status != "ok" {
            let error_reason = format!(
                "Iteration failed: {}",
                outcome.result.chars().take(200).collect::<String>()
            );
            let should_emit_error = with_loop_tasks(&app, |tasks| {
                let mut emit = false;
                if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) {
                    if outcome_applied {
                        t.status = LoopTaskStatus::Error;
                        t.completion_reason = Some(error_reason.clone());
                        emit = true;
                    }
                }
                Ok((emit, emit))
            })
            .unwrap_or(false);
            if should_emit_error {
                let _ = app.emit(
                    "loop-cycle-complete",
                    serde_json::json!({ "task_id": task_id.clone(), "status": "error", "reason": error_reason }),
                );
            }
            break;
        }

        if !outcome_applied {
            break;
        }

        if outcome.exit_met {
            // Exit condition satisfied — mark completed.
            use tauri_plugin_notification::NotificationExt;
            let title = format!("🔄 {}", fresh_task.name);
            let preview: String = outcome.result.chars().take(160).collect();
            let exit_reason = format_exit_condition_met(
                &fresh_task.exit_conditions,
                fresh_task.iteration + 1,
                &outcome.result,
                outcome.unchanged_streak,
            );
            {
                with_loop_tasks(&app, |tasks| {
                    if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) {
                        t.status = LoopTaskStatus::Completed;
                        t.completion_reason = Some(exit_reason.clone());
                        t.changes_summary = extract_changes_summary(&outcome.result);
                    }
                    Ok(((), true))
                })
                .ok();
            }
            let _ = app
                .notification()
                .builder()
                .title(&title)
                .body(format!("Loop completed: {}", preview))
                .show();
            let _ = app.emit(
                "loop-cycle-complete",
                serde_json::json!({ "task_id": task_id.clone(), "status": "completed", "reason": exit_reason }),
            );
            break;
        }

        // Check again if task was paused/aborted externally after the iteration.
        let tasks = load_loop_tasks(&app);
        if let Some(t) = tasks.iter().find(|t| t.id == task_id) {
            if matches!(
                t.status,
                LoopTaskStatus::Paused
                    | LoopTaskStatus::Aborted
                    | LoopTaskStatus::Completed
                    | LoopTaskStatus::Error
            ) || !t.enabled
            {
                break;
            }
        }
    }

    // Final state cleanup: if the loop exited because of an external status
    // change (Paused / Aborted), those states are already on disk — don't
    // overwrite them.  Only fix up the Running→Aborted case where no explicit
    // stop command was received (e.g. scheduler killed the process).
    {
        let end = with_loop_tasks(&app, |tasks| {
            let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) else {
                return Ok((None, false));
            };
            if matches!(t.status, LoopTaskStatus::Running) {
                // The async task exited without an explicit pause/stop —
                // this can happen if the app was shutting down. Mark as
                // Aborted so the user can restart.
                t.status = LoopTaskStatus::Aborted;
                t.completion_reason = Some("Loop interrupted by system shutdown".to_string());
            }
            // Only successfully completed scheduled loops should be queued for
            // their next cycle. Preserve explicit Paused/Aborted/Error states.
            if should_schedule_next_loop_cycle(&t.status, t.enabled) {
                if let Some(sched) = t.schedule.as_ref() {
                    t.next_run = compute_next_run(sched, Utc::now());
                    t.last_run = Some(Utc::now().to_rfc3339());
                }
            }
            // Snapshot fields before the immutable borrow in persist_loop_tasks.
            let end = (t.name.clone(), t.status.clone(), t.iteration);
            Ok((Some(end), true))
        });
        if let Ok(Some((end_name, end_status, end_iters))) = end {
            log::info!(
                "[loop] '{}' cycle ended: final_status={:?}, iterations={}",
                end_name,
                end_status,
                end_iters
            );
        }
    }
}

#[tauri::command]
async fn start_loop_task(app: AppHandle, task_id: String) -> Result<String, String> {
    let guard = try_register_running_loop(&task_id)?;

    // Validate + reset task state for a fresh cycle under the store lock, so
    // the status check and the write cannot race with another starter.
    let result = with_loop_tasks(&app, |tasks| {
        let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) else {
            return Err("Loop task not found".to_string());
        };
        let snapshot = t.clone();
        if matches!(snapshot.status, LoopTaskStatus::Running) {
            return Err("Loop task is already running".to_string());
        }
        ensure_loop_task_can_run(&snapshot)?;
        t.iteration = 0;
        t.last_result = None;
        t.unchanged_streak = 0;
        t.status = LoopTaskStatus::Idle; // run_loop_cycle will set Running
        Ok(((), true))
    });
    if let Err(e) = result {
        // Validation failed — releasing the guard unregisters the loop slot.
        drop(guard);
        return Err(e);
    }

    let app_for_run = app.clone();
    let task_id_for_spawn = task_id.clone();
    tauri::async_runtime::spawn(async move {
        run_loop_cycle(app_for_run, task_id_for_spawn, guard).await;
    });

    Ok(task_id)
}

#[tauri::command]
async fn pause_loop_task(app: AppHandle, task_id: String) -> Result<(), String> {
    with_loop_tasks(&app, |tasks| {
        let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) else {
            return Err("Loop task not found".to_string());
        };
        if !matches!(t.status, LoopTaskStatus::Running) {
            return Err("Loop task is not running".to_string());
        }
        t.status = LoopTaskStatus::Paused;
        Ok(((), true))
    })?;
    cancel_active_loop_iteration(&app, &task_id).await;
    Ok(())
}

#[tauri::command]
async fn resume_loop_task(app: AppHandle, task_id: String) -> Result<(), String> {
    let guard = try_register_running_loop(&task_id)?;

    // Validate and flip back to Idle under the store lock (run_loop_cycle
    // will immediately set Running).
    let result = with_loop_tasks(&app, |tasks| {
        let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) else {
            return Err("Loop task not found".to_string());
        };
        let snapshot = t.clone();
        if !matches!(snapshot.status, LoopTaskStatus::Paused) {
            return Err("Loop task is not paused".to_string());
        }
        ensure_loop_task_can_run(&snapshot)?;
        t.status = LoopTaskStatus::Idle;
        Ok(((), true))
    });
    if let Err(e) = result {
        drop(guard);
        return Err(e);
    }

    let app_for_run = app.clone();
    let task_id_for_spawn = task_id.clone();
    tauri::async_runtime::spawn(async move {
        run_loop_cycle(app_for_run, task_id_for_spawn, guard).await;
    });

    Ok(())
}

#[tauri::command]
async fn stop_loop_task(app: AppHandle, task_id: String) -> Result<(), String> {
    with_loop_tasks(&app, |tasks| {
        let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) else {
            return Err("Loop task not found".to_string());
        };
        t.status = LoopTaskStatus::Aborted;
        t.completion_reason = Some("Stopped by user".to_string());
        // Keep enabled so the user can restart if desired.
        // next_run is cleared because the current cycle is cancelled.
        t.next_run = None;
        Ok(((), true))
    })?;
    let _ = app.emit(
        "loop-cycle-complete",
        serde_json::json!({ "task_id": task_id.clone(), "status": "aborted", "reason": "Stopped by user" }),
    );
    cancel_active_loop_iteration(&app, &task_id).await;
    Ok(())
}

/// Resume a paused loop, injecting an extra user prompt before continuing.
/// The user's message is appended to the result_template output, so the next
/// iteration sees both the previous result and the human's added note.
#[tauri::command]
async fn resume_loop_task_with_prompt(
    app: AppHandle,
    task_id: String,
    user_prompt: String,
) -> Result<(), String> {
    let guard = try_register_running_loop(&task_id)?;

    // Validate, inject the user's prompt (appended to last_result so the next
    // iteration's result_template sees both the previous result and the human
    // note), and flip back to Idle — all under the store lock.
    let result = with_loop_tasks(&app, |tasks| {
        let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) else {
            return Err("Loop task not found".to_string());
        };
        let snapshot = t.clone();
        if !matches!(snapshot.status, LoopTaskStatus::Paused) {
            return Err("Loop task is not paused".to_string());
        }
        ensure_loop_task_can_run(&snapshot)?;

        let enriched_result = match snapshot.last_result {
            Some(prev) => format!("{}\n\n---\nHuman note:\n{}", prev, user_prompt),
            None => format!("Human note:\n{}", user_prompt),
        };
        t.last_result = Some(enriched_result);
        t.status = LoopTaskStatus::Idle; // run_loop_cycle will set Running
        Ok(((), true))
    });
    if let Err(e) = result {
        drop(guard);
        return Err(e);
    }

    let app_for_run = app.clone();
    let task_id_for_spawn = task_id.clone();
    tauri::async_runtime::spawn(async move {
        run_loop_cycle(app_for_run, task_id_for_spawn, guard).await;
    });

    Ok(())
}

/// Discard a loop task entirely — mark as Aborted + disabled, no restart.
#[tauri::command]
async fn discard_loop_task(app: AppHandle, task_id: String) -> Result<(), String> {
    with_loop_tasks(&app, |tasks| {
        let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) else {
            return Err("Loop task not found".to_string());
        };
        t.status = LoopTaskStatus::Aborted;
        t.enabled = false;
        t.completion_reason = Some("Discarded by user".to_string());
        t.next_run = None;
        Ok(((), true))
    })?;
    let _ = app.emit(
        "loop-cycle-complete",
        serde_json::json!({ "task_id": task_id.clone(), "status": "aborted", "reason": "Discarded by user" }),
    );
    cancel_active_loop_iteration(&app, &task_id).await;
    Ok(())
}

/// Check scheduled loop tasks whose next_run is due and fire them.
async fn check_and_run_due_loops(app: &AppHandle) {
    let now = Utc::now();
    let starts = with_loop_tasks(app, |tasks| {
        let mut starts: Vec<(String, RunningLoopGuard)> = Vec::new();
        let mut changed = false;

        for task in tasks.iter_mut() {
            if !task.enabled {
                continue;
            }
            // Owned copy so later `task` mutations don't conflict with the borrow.
            let Some(sched) = task.schedule.clone() else {
                continue;
            };
            // Only fire idle or completed tasks.
            if !matches!(
                task.status,
                LoopTaskStatus::Idle | LoopTaskStatus::Completed
            ) {
                continue;
            }

            let next: Option<DateTime<Utc>> = task
                .next_run
                .as_ref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
                .or_else(|| {
                    compute_next_run(&sched, now)
                        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                        .map(|d| d.with_timezone(&Utc))
                });

            let Some(next) = next else { continue };

            if next > now {
                if task.next_run.is_none() {
                    task.next_run = Some(next.to_rfc3339());
                    changed = true;
                }
                continue;
            }

            // Stale by >5 min — advance without firing (skip catch-up).
            let stale = now.signed_duration_since(next);
            if stale.num_minutes() > 5 {
                task.next_run = compute_next_run(&sched, now);
                changed = true;
                continue;
            }

            let Ok(guard) = try_register_running_loop(&task.id) else {
                continue;
            };

            // Reset for a fresh cycle and advance schedule.
            task.iteration = 0;
            task.last_result = None;
            task.unchanged_streak = 0;
            task.status = LoopTaskStatus::Idle;
            task.next_run = None;
            changed = true;

            starts.push((task.id.clone(), guard));
        }

        Ok((starts, changed))
    })
    .unwrap_or_else(|e| {
        // Persist failed (or the store is unavailable) — don't fire anything,
        // matching the pre-mutex behavior of bailing out on persist errors.
        log::error!("[loop scheduler] failed to update tasks: {}", e);
        Vec::new()
    });

    for (task_id, guard) in starts {
        let app_for_run = app.clone();
        tauri::async_runtime::spawn(async move {
            run_loop_cycle(app_for_run, task_id, guard).await;
        });
    }
}

// ---------------------------------------------------------------------------
// App updates (stable channel + beta channel) — see also `updater_guard`.

/// Shared install flow for both update entry points: refuse to start when the
/// running app can't be replaced in place (not on the same volume as the
/// updater's temp dir — see `updater_guard`), check the endpoint, download
/// (emitting `update-download-progress` { downloaded, total }) and install.
/// A residual cross-device (EXDEV) install failure — e.g. a volume swapped in
/// between guard and install — is mapped to `updater_guard::NOT_IN_PLACE_ERROR`
/// instead of a raw OS error so the frontend can show its localized message.
/// Returns `Ok(Some(version))` after installing, `Ok(None)` if already on the
/// latest version of the updater's endpoints.
async fn install_with_updater(
    app: &AppHandle,
    updater: tauri_plugin_updater::Updater,
) -> Result<Option<String>, String> {
    if updater_guard::update_blocked_in_place() {
        return Err(updater_guard::NOT_IN_PLACE_ERROR.to_string());
    }

    let update = match updater.check().await {
        Ok(Some(update)) => update,
        Ok(None) => return Ok(None), // already up-to-date on this channel
        Err(e) => return Err(format!("Update check failed: {}", e)),
    };

    let version = update.version.clone();
    let app_for_progress = app.clone();
    update
        .download_and_install(
            move |downloaded, total| {
                let _ = app_for_progress.emit(
                    "update-download-progress",
                    serde_json::json!({ "downloaded": downloaded as u64, "total": total }),
                );
            },
            || {},
        )
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if updater_guard::is_cross_device_error(&msg) {
                updater_guard::NOT_IN_PLACE_ERROR.to_string()
            } else {
                format!("Download/install failed: {}", msg)
            }
        })?;

    log::info!("[updater] installed update, now version {}", version);
    Ok(Some(version))
}

/// Install an update from an explicit manifest endpoint (used by the "Install
/// beta" flow — the frontend discovers the latest beta release's `latest.json`
/// URL and passes it here). See `install_with_updater` for the shared flow.
#[tauri::command]
async fn install_update_from_endpoint(
    app: AppHandle,
    endpoint: String,
) -> Result<Option<String>, String> {
    use tauri_plugin_updater::UpdaterExt;

    let url = url::Url::parse(&endpoint).map_err(|e| format!("Invalid endpoint URL: {}", e))?;
    let updater = app
        .updater_builder()
        .endpoints(vec![url])
        .map_err(|e| format!("Failed to build updater: {}", e))?
        .build()
        .map_err(|e| format!("Failed to build updater: {}", e))?;

    install_with_updater(&app, updater).await
}

/// Install an update from the endpoints configured in `tauri.conf.json`
/// (stable channel). The frontend calls this instead of the JS plugin's
/// `downloadAndInstall` so every install error goes through the same guard
/// and mapping as the beta path — in particular EXDEV, which the plugin
/// otherwise surfaces raw as "Cross-device link (os error 18)" when Pixie
/// runs from a mounted .dmg or an external drive.
#[tauri::command]
async fn install_configured_update(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = app
        .updater_builder()
        .build()
        .map_err(|e| format!("Failed to build updater: {}", e))?;

    install_with_updater(&app, updater).await
}

// ---------------------------------------------------------------------------
// Application entry point
// ---------------------------------------------------------------------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(
            // remote 办公桥（剪贴板/文件落盘/验收上报），以 inlined plugin 暴露，
            // 权限只授予 remote-view 窗口（见 capabilities/remote-view.json）。
            tauri::plugin::Builder::<tauri::Wry>::new("remote-bridge")
                .invoke_handler(tauri::generate_handler![
                    remote::commands::remote_clipboard_read,
                    remote::commands::remote_clipboard_write,
                    remote::commands::remote_downloads_path,
                    remote::commands::remote_file_begin,
                    remote::commands::remote_file_data,
                    remote::commands::remote_file_end,
                    remote::commands::remote_file_fail,
                    remote::commands::remote_m0_report,
                ])
                .build(),
        )
        .setup(|app| {
            // Logging comes FIRST: the registry load and the legacy-env
            // migration below report what they did (and what they refused to
            // do) through `log`, and a logger installed later would drop it.
            // Always write to a rotating file in the app data dir (alongside
            // config.json / loop_tasks.json) so every run — including release
            // and scheduled loops — is observable. Debug builds also mirror to
            // stdout for the `pnpm tauri dev` terminal.
            {
                let mut targets: Vec<tauri_plugin_log::Target> = Vec::new();
                let mut log_path: Option<PathBuf> = None;
                if let Ok(log_dir) = get_data_dir(app.handle()) {
                    // Purge archived log files older than the retention window
                    // before (re)opening the active log.
                    cleanup_old_logs(&log_dir, "pixie", LOG_RETENTION);
                    log_path = Some(log_dir.join("pixie.log"));
                    targets.push(tauri_plugin_log::Target::new(
                        tauri_plugin_log::TargetKind::Folder {
                            path: log_dir,
                            file_name: Some("pixie".to_string()),
                        },
                    ));
                }
                if cfg!(debug_assertions) {
                    targets.push(tauri_plugin_log::Target::new(
                        tauri_plugin_log::TargetKind::Stdout,
                    ));
                }
                if !targets.is_empty() {
                    let _ = app.handle().plugin(
                        tauri_plugin_log::Builder::new()
                            // RUST_LOG 优先（冒烟/排障时临时拉高 webrtc_ice 等内部日志），默认 Info
                            .level(std::env::var("RUST_LOG").ok().and_then(|v| v.parse().ok()).unwrap_or(log::LevelFilter::Info))
                            .targets(targets)
                            .max_file_size(5_000_000) // rotate at ~5 MB
                            .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(3))
                            .build(),
                    );
                    if let Some(p) = log_path {
                        log::info!("[startup] logging to {}", p.display());
                    }
                }
            }

            // Load the ACP agent registry from config.json (user-defined launch
            // configs) before any engine command can reference an acp/* id.
            let startup = match read_local_data_file_if_exists(app.handle(), APP_CONFIG_FILE, "config")
            {
                Ok(Some(content)) => prepare_startup_registry(
                    serde_json::from_str(&content).unwrap_or_default(),
                ),
                Ok(None) => prepare_startup_registry(AppConfig::default()),
                Err(e) => {
                    log::warn!("[setup] failed to read config for ACP registry: {e}");
                    prepare_startup_registry(AppConfig::default())
                }
            };
            engine::acp::load_registry(startup.entries);
            log::info!(
                "[setup] ACP registry loaded: {} agents",
                engine::acp::registry_agents().len()
            );
            // Persist a legacy-env migration so it runs only once.
            if let Some(cfg) = startup.rewritten {
                if let Ok(json) = serde_json::to_string_pretty(&cfg) {
                    match local_data_file_path(app.handle(), APP_CONFIG_FILE, "config") {
                        Ok(path) => {
                            if let Err(e) = atomic_write(&path, &json) {
                                log::warn!("[migrate] failed to persist config: {e}");
                            }
                        }
                        Err(e) => log::warn!("[migrate] failed to resolve config path: {e}"),
                    }
                }
            }

            // --- Startup: reconcile stale loop states ---
            // Any loop task marked "running" on disk is a leftover from a
            // previous session that crashed or was killed — no async task is
            // actually running for it.  Reset them to "aborted" so the UI
            // shows the correct state and the user can restart if desired.
            {
                let app_handle = app.handle().clone();
                let mut tasks = load_loop_tasks(&app_handle);
                let mut changed = false;
                for task in tasks.iter_mut() {
                    if matches!(task.status, LoopTaskStatus::Running) {
                        log::warn!(
                            "[startup] loop '{}' was 'running' on disk but no process exists — resetting to 'aborted'",
                            task.name
                        );
                        task.status = LoopTaskStatus::Aborted;
                        changed = true;
                    }
                }
                if changed {
                    if let Err(e) = persist_loop_tasks(&app_handle, &tasks) {
                        log::error!("[startup] persist loop reconciliation failed: {}", e);
                    }
                }
            }

            // --- Bot workspace guidance re-seed ---
            // Keep every bot workspace's CLAUDE.md/AGENTS.md current with the
            // `pixie` CLI contract (idempotent: only rewrites on drift).
            ensure_bot_guidance_files(app.handle());

            // --- Command-line control channel (pixie remote …) ---
            // Same-account local IPC; failures only warn — a broken CLI
            // channel must never take the GUI down.
            tauri::async_runtime::spawn(crate::cli_server::serve(app.handle().clone()));

            // --- Scheduled tasks background loop ---
            // Tick every 60s and fire any enabled task whose next_run is due.
            let scheduler_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
                // The first tick fires immediately — run once on startup to catch up,
                // then settle into the 60s cadence.
                loop {
                    ticker.tick().await;
                    check_and_run_due_tasks(&scheduler_handle).await;
                    check_and_run_due_loops(&scheduler_handle).await;
                }
            });

            // --- Idle ACP session cleanup ---
            // Kill agent sessions idle too long, and enforce the maximum
            // concurrent session limit (least recently used first).
            {
                let acp_sessions: engine::acp::AcpSessionMap = app
                    .state::<AppState>()
                    .acp_sessions
                    .clone();
                tauri::async_runtime::spawn(async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
                    loop {
                        interval.tick().await;
                        let mut sessions = acp_sessions.lock().await;
                        let idle_keys: Vec<String> = sessions
                            .iter()
                            .filter(|(_, s)| {
                                let active = s
                                    .activity()
                                    .lock()
                                    .map(|t| *t)
                                    .unwrap_or_else(|_| std::time::Instant::now());
                                active.elapsed() > IDLE_TIMEOUT
                            })
                            .map(|(k, _)| k.clone())
                            .collect();
                        for key in idle_keys {
                            log::info!("[cleanup] idle timeout: closing ACP session for {key}");
                            if let Some(mut s) = sessions.remove(&key) {
                                s.kill().await;
                            }
                        }
                        if sessions.len() > MAX_SESSIONS {
                            let mut entries: Vec<(String, std::time::Instant)> = sessions
                                .iter()
                                .map(|(k, s)| {
                                    let active = s
                                        .activity()
                                        .lock()
                                        .map(|t| *t)
                                        .unwrap_or_else(|_| std::time::Instant::now());
                                    (k.clone(), active)
                                })
                                .collect();
                            entries.sort_by_key(|(_, t)| *t);
                            while sessions.len() > MAX_SESSIONS {
                                if let Some((oldest_id, _)) = entries.first() {
                                    if let Some(mut s) = sessions.remove(oldest_id) {
                                        log::info!(
                                            "[cleanup] evicting LRU ACP session for {}",
                                            oldest_id
                                        );
                                        s.kill().await;
                                    }
                                }
                            }
                        }
                    }
                });
            }

            // --- System tray (keeps the app resident when the window is hidden) ---
            // Companion ("小精灵") observer: manages its own state, listens to
            // existing events, and owns the floating pet window. self-contained.
            companion::init(app.handle());

            let show_item = MenuItem::with_id(app, "show", "Show Pixie", true, None::<&str>)?;
            // 远程办公：托盘入口（被控端开关 + 控制端连接都在设置页的区块里）
            let remote_item = MenuItem::with_id(
                app,
                "remote-office",
                "Remote Office…",
                true,
                None::<&str>,
            )?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit Pixie", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &remote_item, &quit_item])?;

            let icon = app
                .default_window_icon()
                .cloned()
                .ok_or_else(|| "no default window icon for tray".to_string())?;

            TrayIconBuilder::with_id("main-tray")
                .icon(icon)
                .tooltip("Pixie")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                    "remote-office" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                        // 前端收到后打开设置页的远程办公区块
                        let _ = app.emit("remote-office-open", ());
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(win) = app.get_webview_window("main") {
                            if win.is_visible().unwrap_or(false) {
                                let _ = win.hide();
                            } else {
                                let _ = win.show();
                                let _ = win.set_focus();
                            }
                        }
                    }
                })
                .build(app)?;

            // 远程办公（M0 验收/冒烟开发钩子）：设了 PIXIE_REMOTE_VIEW_URL
            // 就自动开控制端查看窗口。
            remote::viewer::auto_open_from_env(app.handle());
            remote::viewer::host_autostart_from_env(app.handle());

            Ok(())
        })
        .manage(AppState {
            conversation_engines: init_conversation_engine_map(),
            workspace: Arc::new(Mutex::new(None)),
            pty_map: pty::init_pty_map(),
            kill_registry: Arc::new(Mutex::new(HashMap::new())),
            acp_sessions: engine::acp::init_acp_session_map(),
            builtin_sessions: init_builtin_sessions(),
            stopped_convs: Arc::new(Mutex::new(HashSet::new())),
            builtin_cancels: Arc::new(StdMutex::new(HashMap::new())),
        })
        .on_window_event(|window, event| {
            // Close button hides to tray instead of quitting, so scheduled tasks keep firing.
            // 远程查看窗口例外：关掉 = 断开这条远程会话，不该藏进托盘。
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == remote::viewer::WINDOW_LABEL {
                    return;
                }
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            send_message,
            set_engine_model_config,
            list_directory,
            read_file_content,
            open_external,
            open_html_in_browser,
            reveal_in_file_manager,
            list_skills,
            plugin_marketplace_list,
            plugin_available,
            plugin_marketplace_add,
            plugin_marketplace_remove,
            plugin_install,
            plugin_uninstall,
            application_list,
            application_ensure_studio_defaults,
            application_studio_entry_path,
            application_install_local,
            application_install_github,
            application_uninstall,
            application_open,
            application_entry_content,
            application_run,
            application_studio_run,
            application_runs,
            git_status,
            git_log,
            git_diff,
            run_command,
            pty_spawn,
            pty_write,
            pty_resize,
            pty_kill,
            resolve_cli_launch,
            cli_session_title,
            stop_generation,
            respond_permission,
            reset_session,
            get_default_workspace_path,
            set_default_workspace_path,
            pick_folder,
            select_workspace,
            pick_files,
            save_pasted_image,
            capture_screen_region,
            read_clipboard_text,
            menu_click_state,
            get_workspace,
            set_active_workspace,
            load_app_config,
            save_app_config,
            load_history,
            save_history,
            save_history_patch,
            check_engines_available,
            check_engine_available,
            list_acp_agents,
            save_acp_agents,
            list_acp_catalog,
            enable_acp_catalog_agent,
            auto_enable_installed_acp_agents,
            probe_engine,
            engine_login,
            install_engine,
            list_models,
            update_conversation_model,
            list_scheduled_tasks,
            list_agent_cron_tasks,
            delete_agent_cron_task,
            create_scheduled_task,
            update_scheduled_task,
            delete_scheduled_task,
            toggle_scheduled_task,
            run_scheduled_task_now,
            list_task_runs,
            list_bots,
            create_bot,
            update_bot,
            delete_bot,
            create_bot_workspace,
            list_loop_tasks,
            create_loop_task,
            update_loop_task,
            delete_loop_task,
            toggle_loop_task,
            start_loop_task,
            pause_loop_task,
            resume_loop_task,
            stop_loop_task,
            resume_loop_task_with_prompt,
            discard_loop_task,
            list_loop_iterations,
            list_all_loop_iterations,
            install_update_from_endpoint,
            install_configured_update,
            summarize_conversation,
            get_default_vault_path,
            initialize_kb_vault,
            open_vault_folder,
            open_vault_in_obsidian,
            check_obsidian_installed,
            search_kb,
            index_kb,
            backfill_list,
            companion::get_companion_state,
            companion::set_companion_prefs,
            companion::focus_conversation,
            companion::reset_companion_chat,
            companion::companion_ask,
            // 远程办公：主窗口（设置页 RemoteOffice / 托盘）直接调用的命令。
            // 这些原先只注册在 remote-bridge 插件里，主窗口按裸命令名 invoke 会报
            // "Command remote_host_pair_info not found"（2026-12-27 真机实测）——
            // 插件的命令只能以 plugin:remote-bridge|… 调用，所以挪到主 handler。
            remote::commands::remote_host_start,
            remote::commands::remote_host_stop,
            remote::commands::remote_host_status,
            remote::commands::remote_host_rotate_code,
            remote::commands::remote_host_set_control,
            remote::commands::remote_host_pair_info,
            remote::commands::remote_view_open,
            // 权限引导（2026-12-28）：屏幕录制「去授权」（会触发系统弹窗或开
            // 系统设置面板）与辅助功能「去授权」（开面板）。
            remote::commands::remote_host_request_screen_permission,
            remote::commands::remote_host_request_accessibility_permission,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // The close button hides the main window to tray instead of
            // quitting. Clicking the macOS dock icon then fires Reopen —
            // bring the window back so the dock icon never feels dead.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (&app, &event);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact JSON the frontend's `useScheduledTasks.create` sends to
    /// `create_scheduled_task` (serde-rejecting this is the "missing field"
    /// class of bug — the command body would never even run).
    #[test]
    fn create_scheduled_task_payload_from_frontend_deserializes() {
        let wire = r#"{
            "id": "",
            "name": "测试任务-自测",
            "workspace": "/tmp",
            "prompt": "自测 payload",
            "schedule": { "type": "daily_time", "hour": 14, "minute": 30 },
            "enabled": true,
            "engine": "builtin",
            "next_run": null,
            "last_run": null
        }"#;
        let task: ScheduledTask =
            serde_json::from_str(wire).expect("frontend payload must deserialize");
        assert_eq!(task.name, "测试任务-自测");
        assert_eq!(task.workspace, "/tmp");
        assert_eq!(
            task.schedule,
            ScheduleSpec::DailyTime {
                hour: 14,
                minute: 30
            }
        );
        assert!(task.enabled);
        assert_eq!(task.engine, "builtin");
        assert_eq!(task.id, "");

        // A payload without the explicit nulls/empty id (a sloppy caller)
        // must also deserialize — the fields have serde defaults.
        let minimal = r#"{"name":"x","workspace":"/tmp","prompt":"p","schedule":{"type":"every_n_minutes","minutes":5},"enabled":false}"#;
        let task: ScheduledTask =
            serde_json::from_str(minimal).expect("minimal payload must deserialize");
        assert_eq!(task.engine, "builtin");
        assert_eq!(task.next_run, None);
    }

    #[test]
    fn persona_prefix_wraps_and_preserves_the_prompt() {
        let prefixed = with_persona_prefix(Some("你是猫娘"), "hello world".into());
        assert_eq!(
            prefixed,
            "[BOT PERSONA]\n你是猫娘\n[/BOT PERSONA]\n\nhello world"
        );

        // No persona / blank persona: the prompt passes through untouched.
        assert_eq!(with_persona_prefix(None, "hello".into()), "hello");
        assert_eq!(with_persona_prefix(Some("   "), "hello".into()), "hello");
    }

    #[test]
    fn bot_loads_without_the_optional_digital_human_fields_and_writes_back_the_same() {
        // bots.json as a build before greeting / starters / tone wrote it.
        let legacy = r#"{"id":"b1","name":"小狐","avatar":"🦊","persona":"你是一只狐狸","workspace":"/tmp/ws","engine":"builtin","created_at":"2026-12-21T08:00:00+00:00"}"#;
        let bot: Bot = serde_json::from_str(legacy).expect("legacy bot must load");
        assert_eq!(bot.greeting, None);
        assert_eq!(bot.starters, None);
        assert_eq!(bot.tone, None);
        // Nothing is added on write, so the round trip reproduces the object.
        let rewritten = serde_json::to_value(&bot).unwrap();
        let original: serde_json::Value = serde_json::from_str(legacy).unwrap();
        assert_eq!(rewritten, original);

        // An explicit null is an unset value, not a stored one.
        let nulled: Bot = serde_json::from_str(
            r#"{"id":"b1","name":"n","workspace":"/w","greeting":null,"starters":null,"tone":null}"#,
        )
        .unwrap();
        assert_eq!(nulled.greeting, None);
        assert_eq!(nulled.starters, None);
        assert_eq!(nulled.tone, None);
        let json = serde_json::to_string(&nulled).unwrap();
        assert!(!json.contains("greeting"));
        assert!(!json.contains("starters"));
        assert!(!json.contains("tone"));
    }

    #[test]
    fn bot_keeps_the_digital_human_fields_across_a_round_trip() {
        let bot: Bot = serde_json::from_str(
            r#"{"id":"b1","name":"小狐","persona":"你是一只狐狸","workspace":"/tmp/ws",
                "created_at":"2026-12-21T08:00:00+00:00",
                "greeting":"你好呀","starters":["你是谁","会什么"],"tone":"warm"}"#,
        )
        .unwrap();
        assert_eq!(bot.greeting.as_deref(), Some("你好呀"));
        assert_eq!(
            bot.starters.as_deref(),
            Some(["你是谁".to_string(), "会什么".to_string()].as_slice())
        );
        assert_eq!(bot.tone.as_deref(), Some("warm"));

        let back: Bot = serde_json::from_str(&serde_json::to_string(&bot).unwrap()).unwrap();
        assert_eq!(back.greeting, bot.greeting);
        assert_eq!(back.starters, bot.starters);
        assert_eq!(back.tone, bot.tone);
    }

    #[test]
    fn a_bot_payload_asks_for_a_dedicated_folder_with_the_sentinel_or_a_blank_workspace() {
        assert!(wants_dedicated_workspace(NEW_BOT_WORKSPACE));
        assert!(wants_dedicated_workspace(""));
        assert!(wants_dedicated_workspace("   "));
        // An existing folder is used as named. The sentinel is matched as a
        // whole value: the same letters inside a real path stay a real path.
        assert!(!wants_dedicated_workspace("/Users/me/project"));
        assert!(!wants_dedicated_workspace("/tmp/__new__/x"));
    }

    #[test]
    fn bot_workspace_folder_name_stays_filesystem_friendly() {
        assert_eq!(bot_workspace_folder_name("小狐"), "小狐");
        assert_eq!(bot_workspace_folder_name("Code Buddy"), "Code-Buddy");
        assert_eq!(bot_workspace_folder_name("  a/b\\c:d  "), "a-b-c-d");
        assert_eq!(
            bot_workspace_folder_name("under_score-kept"),
            "under_score-kept"
        );
        // Nothing usable in the name: the generic one.
        assert_eq!(bot_workspace_folder_name("///"), "bot");
        assert_eq!(bot_workspace_folder_name(""), "bot");
        // Capped at 32 characters — characters, not bytes.
        assert_eq!(
            bot_workspace_folder_name(&"狐".repeat(40)).chars().count(),
            32
        );
    }

    #[test]
    fn task_run_record_carries_the_failure_reason() {
        // A record written before the field existed still loads.
        let old: TaskRunRecord = serde_json::from_str(
            r#"{"id":"c1","task_id":"t1","task_name":"n","workspace":"/tmp","prompt":"p",
                "result":"","status":"error",
                "started_at":"2026-12-20T15:37:32.403309+00:00",
                "finished_at":"2026-12-20T15:37:32.409000+00:00"}"#,
        )
        .unwrap();
        assert_eq!(old.error, None);

        // A failed run keeps its reason, and it round-trips through the file format.
        let failed = TaskRunRecord {
            error: Some("No Anthropic API key configured".to_string()),
            ..old.clone()
        };
        let json = serde_json::to_string(&failed).unwrap();
        assert!(json.contains(r#""error":"No Anthropic API key configured""#));
        let loaded: Vec<TaskRunRecord> = serde_json::from_str(&format!("[{json}]")).unwrap();
        assert_eq!(
            loaded[0].error.as_deref(),
            Some("No Anthropic API key configured")
        );

        // A successful run does not grow an `error` key (neither does any
        // record without a reason — old files stay byte-identical on re-save).
        let ok = TaskRunRecord {
            status: "ok".to_string(),
            error: None,
            ..old
        };
        assert!(!serde_json::to_string(&ok).unwrap().contains(r#""error":"#));
        let unexplained = TaskRunRecord { error: None, ..ok };
        assert!(!serde_json::to_string(&unexplained)
            .unwrap()
            .contains(r#""error":"#));
    }

    #[test]
    fn next_run_is_anchored_on_the_fire_that_came_due() {
        fn utc(s: &str) -> DateTime<Utc> {
            DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
        }

        let every_minute = ScheduleSpec::EveryNMinutes { minutes: 1 };
        // Created at :13.45 — the first fire is due one minute later.
        let created = utc("2026-12-20T15:36:13.450000+00:00");
        let first_due = utc(&compute_next_run(&every_minute, created).unwrap());
        assert_eq!(first_due, created + chrono::Duration::minutes(1));

        // The tick that fires it wakes 19s late (as observed end to end). The
        // next fire stays on the grid instead of inheriting that delay …
        let late_tick = first_due + chrono::Duration::seconds(19);
        let next = utc(&compute_next_run_after_due(&every_minute, first_due, late_tick).unwrap());
        assert_eq!(next, first_due + chrono::Duration::minutes(1));

        // … so the following tick, only 5s late, still finds it due. Anchored
        // on the tick clock it would have been 14s further out — and missed.
        let next_tick = first_due + chrono::Duration::seconds(65);
        assert!(
            next <= next_tick,
            "next fire {next} must be due at {next_tick}"
        );
        let now_anchored = utc(&compute_next_run(&every_minute, late_tick).unwrap());
        assert!(now_anchored > next_tick);

        // Several fires passed while nothing ticked (still under the skip
        // threshold): they are not replayed; the first future one is kept.
        let stalled = first_due + chrono::Duration::minutes(4);
        let next = utc(&compute_next_run_after_due(&every_minute, first_due, stalled).unwrap());
        assert_eq!(next, first_due + chrono::Duration::minutes(5));

        // Same rule, hours.
        let hourly = ScheduleSpec::EveryNHours { hours: 1 };
        let due = utc("2026-12-20T15:00:00+00:00");
        let next =
            utc(
                &compute_next_run_after_due(&hourly, due, due + chrono::Duration::seconds(19))
                    .unwrap(),
            );
        assert_eq!(next, due + chrono::Duration::hours(1));

        // Wall-clock schedules behave exactly as `compute_next_run` from the
        // due instant: the next day's occurrence.
        let daily = ScheduleSpec::DailyTime {
            hour: 9,
            minute: 30,
        };
        let due = utc(&compute_next_run(&daily, utc("2026-12-18T00:00:00+00:00")).unwrap());
        let advanced =
            compute_next_run_after_due(&daily, due, due + chrono::Duration::seconds(30)).unwrap();
        let next = utc(&advanced);
        assert_eq!(next, utc(&compute_next_run(&daily, due).unwrap()));
        assert_eq!(next - due, chrono::Duration::days(1));
    }

    #[test]
    fn guidance_block_keeps_what_is_not_ours() {
        let block = bot_guidance_text();
        // The block is delimited, top to bottom.
        assert!(block.starts_with(BOT_GUIDANCE_BEGIN));
        assert!(block.trim_end().ends_with(BOT_GUIDANCE_END));

        // No file yet: just the block.
        assert_eq!(merge_bot_guidance(None, &block), block);
        assert_eq!(merge_bot_guidance(Some(""), &block), block);

        // A file without the block keeps everything and gets it appended.
        let mine = "# My notes\n\nKeep this line.\n";
        let merged = merge_bot_guidance(Some(mine), &block);
        assert!(merged.starts_with("# My notes\n\nKeep this line.\n\n"));
        assert!(merged.ends_with(&block));
        // Seeding again is a no-op.
        assert_eq!(merge_bot_guidance(Some(&merged), &block), merged);

        // Updated guidance replaces ONLY the block.
        let newer = format!("{BOT_GUIDANCE_BEGIN}\nnew text\n{BOT_GUIDANCE_END}\n");
        let updated = merge_bot_guidance(Some(&merged), &newer);
        assert_eq!(updated, format!("# My notes\n\nKeep this line.\n\n{newer}"));

        // Text after the block survives too, on its own line.
        let with_tail = format!("{merged}\nWritten later.\n");
        let updated = merge_bot_guidance(Some(&with_tail), &newer);
        assert_eq!(
            updated,
            format!("# My notes\n\nKeep this line.\n\n{newer}\nWritten later.\n")
        );

        // An unterminated block (its end marker removed) is replaced to the end.
        let truncated = format!("{BOT_GUIDANCE_BEGIN}\nold\n");
        assert_eq!(merge_bot_guidance(Some(&truncated), &block), block);

        // A development build must not hand out a command that would install
        // its own binary as the system `pixie`.
        if cfg!(debug_assertions) {
            assert!(!block.contains("install-cli"), "{block}");
        }
    }

    #[test]
    fn guidance_files_keep_agent_edits_across_reseeds() {
        // Canonical: atomic_write refuses a symlinked parent (macOS: /var).
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("pixie-guidance-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "# The agent's own notes\n").unwrap();
        // No AGENTS.md yet.

        write_bot_guidance_files(&dir);
        let claude = std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap();
        assert!(claude.starts_with("# The agent's own notes\n\n"));
        assert!(claude.ends_with(&bot_guidance_text()));
        assert_eq!(
            std::fs::read_to_string(dir.join("AGENTS.md")).unwrap(),
            bot_guidance_text()
        );

        // The agent adds to the file; the next startup's re-seed leaves it be.
        let edited = format!("{claude}\n- learned today\n");
        std::fs::write(dir.join("CLAUDE.md"), &edited).unwrap();
        write_bot_guidance_files(&dir);
        assert_eq!(
            std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap(),
            edited
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_cron_parser_reads_claude_code_files_leniently() {
        // Real shape of a Claude Code per-project cron file (from a bot workspace).
        let wire = r#"{
            "tasks": [
                {
                    "id": "166ffdc0",
                    "cron": "3 9 * * *",
                    "prompt": "每日新闻推送",
                    "createdAt": 1797321610071,
                    "recurring": true,
                    "maxAgeMs": 2592000000
                },
                { "id": "broken", "prompt": "no cron field — skipped" },
                { "cron": "0 8 * * *", "prompt": "no id — skipped" }
            ]
        }"#;
        let tasks = parse_agent_cron_tasks("/tmp/ws", wire);
        assert_eq!(tasks.len(), 1, "only complete entries survive: {tasks:?}");
        let t = &tasks[0];
        assert_eq!(t.id, "166ffdc0");
        assert_eq!(t.cron, "3 9 * * *");
        assert_eq!(t.prompt, "每日新闻推送");
        assert_eq!(t.created_at_ms, Some(1797321610071));
        assert!(t.recurring);
        assert_eq!(t.workspace, "/tmp/ws");

        // Unparseable files and non-task JSON yield nothing, never an error.
        assert!(parse_agent_cron_tasks("/tmp/ws", "not json at all").is_empty());
        assert!(parse_agent_cron_tasks("/tmp/ws", r#"{"other": []}"#).is_empty());
    }

    #[test]
    fn not_installed_message_names_the_agent_the_reason_and_the_fix() {
        let msg = not_installed_message(
            "Gemini CLI",
            "gemini not found (looked for gemini)",
            Some("npm install -g @google/gemini-cli"),
            "Failed to start acp/gemini: spawn failed",
        );
        assert!(
            msg.starts_with(
                "Gemini CLI is not installed (gemini not found (looked for gemini)). \
                 Install it with `npm install -g @google/gemini-cli` or from the agent's own docs, \
                 then try again."
            ),
            "{msg}"
        );
        // The raw failure is kept last, so the diagnosis is not lost.
        assert!(
            msg.ends_with("(Failed to start acp/gemini: spawn failed)"),
            "{msg}"
        );
    }

    #[test]
    fn not_installed_message_without_a_known_install_command() {
        let msg = not_installed_message("pi ACP", "pi-acp not found", None, "base");
        assert!(
            msg.starts_with(
                "pi ACP is not installed (pi-acp not found). \
                 Install it from the agent's own docs, then try again."
            ),
            "{msg}"
        );
    }

    #[test]
    fn acp_start_error_serializes_the_reason_only_when_not_installed() {
        let plain = AcpStartError {
            conversation_id: "c1".into(),
            error: "Failed to start acp/claude: x".into(),
            reason: None,
            agent: None,
            install_command: None,
            login_command: None,
        };
        let json = serde_json::to_value(&plain).unwrap();
        // Same shape as every other `agent-error` payload: no extra keys.
        assert_eq!(json["error"], "Failed to start acp/claude: x");
        assert!(json.get("reason").is_none());
        assert!(json.get("agent").is_none());
        assert!(json.get("install_command").is_none());
    }

    #[test]
    fn a_signed_out_turn_error_is_flagged_for_the_login_action() {
        let claude = engine::acp::builtin_acp_agents()
            .into_iter()
            .find(|a| a.key == "claude")
            .unwrap();
        let payload = turn_error_payload(
            "c1",
            "ACP prompt failed: Not logged in: please run `claude login`",
            Some(&claude),
        );
        assert_eq!(payload.reason, Some(NOT_AUTHENTICATED));
        assert_eq!(payload.agent.as_deref(), Some("Claude Code"));
        assert_eq!(payload.login_command.as_deref(), Some("claude auth login"));
        assert!(payload.install_command.is_none());
        // Same failure without a known agent, or not auth-shaped: a plain
        // error — the raw text is kept for the frontend to translate.
        let plain = turn_error_payload("c1", "ACP prompt failed: rate limited", Some(&claude));
        assert_eq!((plain.reason, plain.agent.clone()), (None, None));
        let no_agent = turn_error_payload("c1", "not logged in", None);
        assert_eq!(no_agent.reason, None);
    }

    #[test]
    fn one_probe_per_engine_and_waiters_share_its_result() {
        let (owner, rx1) = probe_flight("acp/test-flight");
        assert!(owner.is_some(), "first caller owns the probe");
        // A second caller joins instead of starting another probe.
        let (joined, rx2) = probe_flight("acp/test-flight");
        assert!(joined.is_none());
        // Another engine is independent.
        assert!(probe_flight("acp/test-flight-2").0.is_some());
        owner
            .unwrap()
            .send(Some(EngineStatusResponse {
                id: "acp/test-flight".into(),
                display_name: "Test".into(),
                available: true,
                version: None,
                path: None,
                error: None,
                auth_state: engine::AuthState::Ready,
                probe_error: None,
                probe_raw_output: None,
                install_command: None,
                login_command: None,
                recommended: false,
                disabled: false,
                source: None,
            }))
            .unwrap();
        // A watch channel keeps the latest value: both receivers read it.
        assert!(rx1.has_changed().is_ok());
        assert_eq!(
            rx2.borrow().as_ref().unwrap().auth_state,
            engine::AuthState::Ready
        );
        // Once the owner is done the slot is free again.
        probe_flights().lock().unwrap().clear();
        assert!(probe_flight("acp/test-flight").0.is_some());
        probe_flights().lock().unwrap().clear();
    }

    #[test]
    fn migrate_moves_env_vars_into_matching_registry_agents() {
        let engine_configs = serde_json::json!({
            "claude": {
                "ANTHROPIC_BASE_URL": "https://relay.example.com",
                "ANTHROPIC_MODEL": "",
                "OLD_KEY": "v"
            },
            "builtin": { "ANTHROPIC_API_KEY": "sk-stays" },
            "cursor": {}
        });
        let mut agents = vec![engine::acp::AcpAgentConfig {
            key: "claude".into(),
            label: "Claude Code".into(),
            command: "npx".into(),
            args: vec![],
            // Pre-existing registry env wins over the migrated value.
            env: [(
                "ANTHROPIC_BASE_URL".to_string(),
                "https://kept.example.com".to_string(),
            )]
            .into_iter()
            .collect(),
            probe_message: "ping".into(),
            enabled: true,
            source: None,
        }];
        let out = migrate_engine_env_into_acp_registry(engine_configs, &mut agents);
        let claude_agent = agents.iter().find(|a| a.key == "claude").unwrap();
        assert_eq!(
            claude_agent.env.get("ANTHROPIC_BASE_URL").unwrap(),
            "https://kept.example.com"
        );
        assert_eq!(claude_agent.env.get("OLD_KEY").unwrap(), "v");
        let obj = out.as_object().unwrap();
        let claude_map = obj.get("claude").unwrap().as_object().unwrap();
        assert!(claude_map.is_empty(), "moved keys must be removed");
        // builtin has no registry key — untouched.
        assert_eq!(
            obj.get("builtin")
                .unwrap()
                .get("ANTHROPIC_API_KEY")
                .unwrap(),
            "sk-stays"
        );
    }

    #[test]
    fn migrate_ignores_non_object_and_empty_maps() {
        let mut no_agents: Vec<engine::acp::AcpAgentConfig> = vec![];
        let out =
            migrate_engine_env_into_acp_registry(serde_json::json!("garbage"), &mut no_agents);
        assert_eq!(out, serde_json::json!("garbage"));
        let out = migrate_engine_env_into_acp_registry(
            serde_json::json!({ "claude": {} }),
            &mut no_agents,
        );
        assert!(out.as_object().unwrap().contains_key("claude"));
    }

    fn agent(key: &str, env: &[(&str, &str)]) -> engine::acp::AcpAgentConfig {
        engine::acp::AcpAgentConfig {
            key: key.into(),
            label: key.into(),
            command: format!("{key}-acp"),
            args: vec![],
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            probe_message: "ping".into(),
            enabled: true,
            source: None,
        }
    }

    /// Keys that are neither `builtin` nor a legacy native id have nowhere to
    /// go; they are left on disk untouched rather than silently dropped.
    #[test]
    fn migrate_leaves_unknown_engine_keys_alone() {
        let engine_configs = serde_json::json!({
            "some-old-engine": { "API_KEY": "keep-me" },
            "gemini": { "GEMINI_API_KEY": "never-a-native-id" },
            "claude": { "ANTHROPIC_API_KEY": "sk-move" }
        });
        let mut agents = vec![];
        let out = migrate_engine_env_into_acp_registry(engine_configs, &mut agents);
        let obj = out.as_object().unwrap();
        assert_eq!(obj.get("some-old-engine").unwrap()["API_KEY"], "keep-me");
        assert_eq!(
            obj.get("gemini").unwrap()["GEMINI_API_KEY"],
            "never-a-native-id"
        );
        assert!(obj.get("claude").unwrap().as_object().unwrap().is_empty());
    }

    /// No user entry for the legacy key yet: the built-in alias is cloned so
    /// the migrated env has a persistent home.
    #[test]
    fn migrate_clones_the_builtin_entry_when_the_user_has_none() {
        let mut agents = vec![];
        let out = migrate_engine_env_into_acp_registry(
            serde_json::json!({ "codex": { "OPENAI_BASE_URL": "https://relay" } }),
            &mut agents,
        );
        assert!(out["codex"].as_object().unwrap().is_empty());
        let codex = agents
            .iter()
            .find(|a| a.key == "codex")
            .expect("codex entry cloned from the built-in list");
        assert_eq!(
            codex.env.get("OPENAI_BASE_URL").map(String::as_str),
            Some("https://relay")
        );
        assert_eq!(
            codex.command, "npx",
            "cloned from the built-in launch config"
        );
    }

    /// Registry env is the more specific source, so it wins; the legacy value
    /// is dropped (by name in the log) and the key is still drained.
    #[test]
    fn migrate_registry_env_wins_over_legacy_value() {
        let mut agents = vec![agent(
            "claude",
            &[("ANTHROPIC_BASE_URL", "https://registry")],
        )];
        let out = migrate_engine_env_into_acp_registry(
            serde_json::json!({ "claude": { "ANTHROPIC_BASE_URL": "https://legacy" } }),
            &mut agents,
        );
        assert!(out["claude"].as_object().unwrap().is_empty());
        assert_eq!(
            agents[0].env.get("ANTHROPIC_BASE_URL").map(String::as_str),
            Some("https://registry")
        );
    }

    fn config_with(
        acp_agents: Option<serde_json::Value>,
        engine_model_configs: serde_json::Value,
    ) -> AppConfig {
        AppConfig {
            acp_agents,
            engine_model_configs,
            ..AppConfig::default()
        }
    }

    /// Startup with no registry blob + a legacy claude key: the migration
    /// clones the built-in entry, moves the key there and asks for a rewrite.
    #[test]
    fn startup_migrates_legacy_env_into_a_fresh_registry_entry() {
        let startup = prepare_startup_registry(config_with(
            None,
            serde_json::json!({ "claude": { "ANTHROPIC_API_KEY": "sk-moved" } }),
        ));
        assert!(startup.rewritten.is_some(), "config must be rewritten");
        let claude = startup
            .entries
            .iter()
            .find(|a| a.key == "claude")
            .expect("claude entry");
        assert_eq!(
            claude.env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-moved")
        );
        let cfg = startup.rewritten.unwrap();
        assert!(cfg.engine_model_configs["claude"]
            .as_object()
            .unwrap()
            .is_empty());
        assert_eq!(cfg.acp_agents.unwrap()[0]["key"], "claude");
    }

    /// Nothing to migrate: the config is not rewritten (so a user blob is
    /// never re-serialized needlessly).
    #[test]
    fn startup_does_not_rewrite_when_nothing_moved() {
        let blob = serde_json::json!([{ "key": "myagent", "command": "my-agent-bin" }]);
        let startup = prepare_startup_registry(config_with(
            Some(blob.clone()),
            serde_json::json!({ "builtin": { "ANTHROPIC_API_KEY": "sk" } }),
        ));
        assert!(startup.rewritten.is_none());
        assert!(startup.entries.iter().any(|a| a.key == "myagent"));
    }

    /// A registry this build cannot parse must not be overwritten by a list
    /// rebuilt without its entries — the migration is skipped for that file.
    #[test]
    fn startup_skips_the_migration_when_the_registry_is_unreadable() {
        let startup = prepare_startup_registry(config_with(
            // `command` is mandatory: this entry does not deserialize.
            Some(serde_json::json!([{ "key": "hand-edited" }])),
            serde_json::json!({ "claude": { "ANTHROPIC_API_KEY": "sk-stays-put" } }),
        ));
        assert!(startup.rewritten.is_none(), "config.json must stay as is");
        assert!(startup.entries.is_empty());
    }

    /// A hand-edited entry without a label must not make the whole blob
    /// unreadable (`load_registry` fills the label in from the key).
    #[test]
    fn agent_config_label_defaults_so_a_partly_valid_registry_still_parses() {
        let agents: Vec<engine::acp::AcpAgentConfig> = serde_json::from_value(serde_json::json!([
            { "key": "custom", "command": "custom-acp", "args": ["--acp"] }
        ]))
        .expect("parses without a label");
        assert_eq!(agents[0].label, "");
        assert!(agents[0].enabled);
    }

    #[test]
    fn application_run_record_deserializes_without_model_field() {
        // Records persisted before the model field existed must still load.
        let legacy = serde_json::json!({
            "id": "run-1",
            "appId": "daily-report",
            "appName": "Daily Report",
            "appVersion": "0.1.0",
            "sourceCommit": null,
            "actionId": "run",
            "engine": "claude",
            "inputs": {},
            "outputs": {},
            "rawResult": "done",
            "status": "ok",
            "error": null,
            "startedAt": "2026-08-15T10:00:00Z",
            "finishedAt": "2026-08-15T10:00:01Z"
        });
        let record: PixieApplicationRunRecord =
            serde_json::from_value(legacy).expect("legacy run record must deserialize");
        assert_eq!(record.model, None);
    }

    #[test]
    fn application_run_record_roundtrips_model() {
        let record = PixieApplicationRunRecord {
            id: "run-2".into(),
            app_id: "daily-report".into(),
            app_name: "Daily Report".into(),
            app_version: Some("0.1.0".into()),
            source_commit: None,
            action_id: "run".into(),
            engine: "codex".into(),
            model: Some("gpt-5.5".into()),
            inputs: serde_json::json!({}),
            outputs: serde_json::json!({}),
            raw_result: "done".into(),
            status: "ok".into(),
            error: None,
            started_at: "2026-08-15T10:00:00Z".into(),
            finished_at: "2026-08-15T10:00:01Z".into(),
        };
        let wire = serde_json::to_value(&record).unwrap();
        assert_eq!(wire["model"], "gpt-5.5");
        let back: PixieApplicationRunRecord = serde_json::from_value(wire).unwrap();
        assert_eq!(back.model.as_deref(), Some("gpt-5.5"));
    }

    #[test]
    fn frontmatter_name_and_description() {
        let text = "---\nname: my-skill\ndescription: Does a thing.\n---\n# Body\n";
        let (name, desc, body) = parse_frontmatter(text);
        assert_eq!(name.as_deref(), Some("my-skill"));
        assert_eq!(desc.as_deref(), Some("Does a thing."));
        assert!(body.contains("# Body"));
    }

    #[test]
    fn frontmatter_absent_returns_whole_body() {
        // Mirrors the project's workflows/*.md (no frontmatter).
        let text = "# AI Chat Desktop App\n\nSome content";
        let (name, desc, body) = parse_frontmatter(text);
        assert!(name.is_none());
        assert!(desc.is_none());
        assert!(body.starts_with("# AI Chat Desktop App"));
    }

    #[test]
    fn every_skill_has_name_and_invocation() {
        // Integration check against the real host. Passes on any machine
        // (just asserts invariants on whatever was found); reports the count.
        let skills = list_skills(None, None).unwrap_or_default();
        let plugin_count = skills.iter().filter(|s| s.source == "plugin").count();
        eprintln!(
            "list_skills(None) -> {} skills ({} plugin)",
            skills.len(),
            plugin_count
        );
        for s in &skills {
            assert!(!s.name.is_empty(), "empty name: {:?}", s);
            assert!(
                s.invocation.starts_with('/') && s.invocation.ends_with(' '),
                "bad invocation: {:?}",
                s
            );
        }
    }

    fn write_test_application(manifest: serde_json::Value) -> (PathBuf, impl FnOnce()) {
        let dir =
            std::env::temp_dir().join(format!("pixie-application-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("ui")).unwrap();
        std::fs::create_dir_all(dir.join("agent")).unwrap();
        std::fs::write(dir.join("ui/index.html"), "<!doctype html><html></html>").unwrap();
        std::fs::write(dir.join("agent/instructions.md"), "# Agent\n").unwrap();
        std::fs::write(
            dir.join(APPLICATION_MANIFEST),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let cleanup_dir = dir.clone();
        (dir, move || {
            let _ = std::fs::remove_dir_all(cleanup_dir);
        })
    }

    fn valid_application_manifest_json() -> serde_json::Value {
        serde_json::json!({
            "schemaVersion": "0.1",
            "id": "com.example.daily-report",
            "name": "Daily Report",
            "version": "0.1.0",
            "template": {
                "id": "single-action-form",
                "version": "0.1"
            },
            "entry": "ui/index.html",
            "agent": "agent/instructions.md",
            "permissions": ["ai:model", "storage"],
            "inputs": [
                {
                    "id": "goal",
                    "label": "Goal",
                    "type": "textarea",
                    "required": true
                }
            ],
            "outputs": [
                {
                    "id": "result",
                    "label": "Result",
                    "type": "markdown",
                    "preview": true
                }
            ],
            "actions": [
                {
                    "id": "run",
                    "label": "Run",
                    "inputs": ["goal"],
                    "outputs": ["result"],
                    "mode": "agent"
                }
            ]
        })
    }

    #[test]
    fn application_manifest_validator_accepts_valid_single_action_form() {
        let (dir, cleanup) = write_test_application(valid_application_manifest_json());
        let manifest = read_application_manifest(&dir).unwrap();
        cleanup();
        assert_eq!(manifest.id, "com.example.daily-report");
        assert_eq!(manifest.template.unwrap().id, "single-action-form");
    }

    #[test]
    fn application_manifest_validator_rejects_path_escape_and_bad_references() {
        let mut path_escape = valid_application_manifest_json();
        path_escape["entry"] = serde_json::json!("../outside.html");
        let (dir, cleanup) = write_test_application(path_escape);
        let err = read_application_manifest(&dir).unwrap_err();
        cleanup();
        assert!(err.contains("must not contain '..'"));

        let mut bad_ref = valid_application_manifest_json();
        bad_ref["actions"][0]["inputs"] = serde_json::json!(["missing"]);
        let (dir, cleanup) = write_test_application(bad_ref);
        let err = read_application_manifest(&dir).unwrap_err();
        cleanup();
        assert!(err.contains("references unknown input 'missing'"));
    }

    #[cfg(unix)]
    #[test]
    fn application_manifest_validator_rejects_symlink_application_root() {
        let (target, cleanup_target) = write_test_application(valid_application_manifest_json());
        let link = std::env::temp_dir().join(format!(
            "pixie-application-root-link-{}",
            uuid::Uuid::new_v4()
        ));
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = read_application_manifest(&link).unwrap_err();

        let _ = std::fs::remove_file(&link);
        cleanup_target();
        assert!(err.contains("must not be a symlink"));
    }

    #[test]
    fn application_studio_defaults_rejects_escape_before_writing_files() {
        let escaped_name = format!("pixie-escaped-{}.html", uuid::Uuid::new_v4());
        let mut manifest_json = valid_application_manifest_json();
        manifest_json["entry"] = serde_json::json!(format!("../{escaped_name}"));
        let (dir, cleanup) = write_test_application(manifest_json);
        let outside = dir.parent().unwrap().join(&escaped_name);
        assert!(!outside.exists());

        let err =
            application_ensure_studio_defaults(dir.to_string_lossy().to_string()).unwrap_err();

        cleanup();
        assert!(err.contains("must not contain '..'"));
        assert!(!outside.exists());
    }

    /// A fresh directory gets the default template, whose runtime script must
    /// participate in the system-chat protocol: report state to the host and
    /// apply state updates pushed from runs triggered elsewhere.
    #[test]
    fn application_studio_default_entry_supports_system_chat_protocol() {
        let dir =
            std::env::temp_dir().join(format!("pixie-application-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let entry = application_ensure_studio_defaults(dir.to_string_lossy().to_string()).unwrap();

        let html =
            std::fs::read_to_string(std::path::Path::new(&entry.install_path).join(&entry.entry))
                .unwrap();
        assert!(html.contains("pixie-application-state"));
        assert!(html.contains("pixie-application-state-update"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The chat message stands in for required string inputs the chat can't
    /// source separately, so chatting to an app never trips "input is
    /// required" validation.
    #[test]
    fn chat_run_satisfies_required_inputs_with_the_message() {
        let action = PixieApplicationAction {
            id: "design".into(),
            label: None,
            description: None,
            inputs: vec![
                "sourceData".into(),
                "userIntent".into(),
                "chatMessage".into(),
                "currentState".into(),
            ],
            outputs: vec![],
            mode: None,
            workflow: None,
        };
        let mut inputs = serde_json::Map::new();
        inputs.insert("chatMessage".into(), serde_json::json!("你好"));

        satisfy_chat_required_inputs(&action, &mut inputs);

        assert_eq!(inputs["chatMessage"], serde_json::json!("你好"));
        assert_eq!(
            inputs["userIntent"],
            serde_json::json!("你好"),
            "required userIntent falls back to the chat message"
        );
        assert_eq!(
            inputs["sourceData"],
            serde_json::json!("你好"),
            "missing optional string also falls back so the agent has context"
        );
        assert!(
            !inputs.contains_key("currentState"),
            "state is never fabricated"
        );
    }

    /// Use-mode runs tell the agent the app files are read-only and point its
    /// working directory at the data path, not the install path.
    #[test]
    fn application_run_prompt_marks_app_files_read_only() {
        let manifest: PixieApplicationManifest =
            serde_json::from_value(valid_application_manifest_json()).unwrap();
        let action = manifest.actions[0].clone();
        let prompt = build_application_run_prompt(
            &manifest,
            &action,
            "# Agent\n",
            &serde_json::json!({"goal": "hi"}),
            std::path::Path::new("/data/storage"),
            std::path::Path::new("/apps/demo"),
        )
        .unwrap();
        assert!(prompt.contains("read-only reference): /apps/demo"));
        assert!(prompt.contains("data path): /data/storage"));
        assert!(prompt.contains("files are read-only while it is running"));
    }

    #[cfg(unix)]
    #[test]
    fn application_studio_defaults_rejects_symlink_parent_before_writing_entry() {
        let dir =
            std::env::temp_dir().join(format!("pixie-application-test-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dir.join("agent")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(dir.join("agent/instructions.md"), "# Agent\n").unwrap();
        std::fs::write(
            dir.join(APPLICATION_MANIFEST),
            serde_json::to_string_pretty(&valid_application_manifest_json()).unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("ui")).unwrap();
        let outside_entry = outside.join("index.html");
        assert!(!outside_entry.exists());

        let err =
            application_ensure_studio_defaults(dir.to_string_lossy().to_string()).unwrap_err();

        assert!(!outside_entry.exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("must not contain symlinks"));
    }

    #[cfg(unix)]
    #[test]
    fn application_studio_defaults_rejects_broken_symlink_entry_before_writing() {
        let dir =
            std::env::temp_dir().join(format!("pixie-application-test-{}", uuid::Uuid::new_v4()));
        let outside_entry = std::env::temp_dir().join(format!(
            "pixie-application-outside-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dir.join("ui")).unwrap();
        std::fs::create_dir_all(dir.join("agent")).unwrap();
        std::fs::write(dir.join("agent/instructions.md"), "# Agent\n").unwrap();
        std::fs::write(
            dir.join(APPLICATION_MANIFEST),
            serde_json::to_string_pretty(&valid_application_manifest_json()).unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_entry, dir.join("ui/index.html")).unwrap();
        assert!(!outside_entry.exists());

        let err =
            application_ensure_studio_defaults(dir.to_string_lossy().to_string()).unwrap_err();

        assert!(!outside_entry.exists());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.contains("must not contain symlinks"));
    }

    #[cfg(unix)]
    #[test]
    fn application_studio_defaults_rejects_broken_symlink_manifest_before_writing() {
        let dir =
            std::env::temp_dir().join(format!("pixie-application-test-{}", uuid::Uuid::new_v4()));
        let outside_manifest = std::env::temp_dir().join(format!(
            "pixie-application-outside-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&outside_manifest, dir.join(APPLICATION_MANIFEST)).unwrap();
        assert!(!outside_manifest.exists());

        let err =
            application_ensure_studio_defaults(dir.to_string_lossy().to_string()).unwrap_err();

        assert!(!outside_manifest.exists());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.contains("must not contain symlinks"));
    }

    #[cfg(unix)]
    #[test]
    fn application_manifest_validator_rejects_symlink_entry_inside_application() {
        let (dir, cleanup) = write_test_application(valid_application_manifest_json());
        std::fs::rename(dir.join("ui/index.html"), dir.join("ui/real-index.html")).unwrap();
        std::os::unix::fs::symlink("real-index.html", dir.join("ui/index.html")).unwrap();

        let err = read_application_manifest(&dir).unwrap_err();

        cleanup();
        assert!(err.contains("must not contain symlinks"));
    }

    #[cfg(unix)]
    #[test]
    fn application_file_reader_rejects_symlink_after_validation() {
        let dir =
            std::env::temp_dir().join(format!("pixie-application-reader-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-reader-outside-{}.md",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("instructions.md")).unwrap();

        let err = read_regular_file_no_symlink(&dir.join("instructions.md"), "agent").unwrap_err();

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("must not contain symlinks"));
    }

    #[cfg(unix)]
    #[test]
    fn application_studio_defaults_rejects_symlink_parent_without_creating_external_dirs() {
        let dir =
            std::env::temp_dir().join(format!("pixie-application-test-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-{}",
            uuid::Uuid::new_v4()
        ));
        let mut manifest_json = valid_application_manifest_json();
        manifest_json["entry"] = serde_json::json!("ui/nested/index.html");
        std::fs::create_dir_all(dir.join("agent")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(dir.join("agent/instructions.md"), "# Agent\n").unwrap();
        std::fs::write(
            dir.join(APPLICATION_MANIFEST),
            serde_json::to_string_pretty(&manifest_json).unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("ui")).unwrap();

        let err =
            application_ensure_studio_defaults(dir.to_string_lossy().to_string()).unwrap_err();

        assert!(!outside.join("nested").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("must not contain symlinks"));
    }

    #[test]
    fn managed_application_install_path_rejects_path_outside_install_root() {
        let root = std::env::temp_dir().join(format!(
            "pixie-application-install-root-{}",
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-root-{}",
            uuid::Uuid::new_v4()
        ));
        let id = "com.example.daily-report";
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(outside.join(id)).unwrap();

        let err =
            validate_managed_application_install_path(&root, id, &outside.join(id)).unwrap_err();

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("escapes the application install directory"));
    }

    #[test]
    fn managed_application_install_path_rejects_unsanitized_id() {
        let root = std::env::temp_dir().join(format!(
            "pixie-application-install-root-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(root.join("daily-report")).unwrap();

        let err = validate_managed_application_install_path(
            &root,
            "../daily-report",
            &root.join("daily-report"),
        )
        .unwrap_err();

        let _ = std::fs::remove_dir_all(&root);
        assert!(err.contains("may only contain"));
    }

    #[cfg(unix)]
    #[test]
    fn managed_application_install_path_rejects_symlink_install_dir() {
        let root = std::env::temp_dir().join(format!(
            "pixie-application-install-root-{}",
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-root-{}",
            uuid::Uuid::new_v4()
        ));
        let id = "com.example.daily-report";
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(id)).unwrap();

        let err = validate_managed_application_install_path(&root, id, &root.join(id)).unwrap_err();

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn managed_application_install_path_rejects_symlink_parent_alias() {
        let root = std::env::temp_dir().join(format!(
            "pixie-application-install-root-{}",
            uuid::Uuid::new_v4()
        ));
        let id = "com.example.daily-report";
        std::fs::create_dir_all(root.join(id)).unwrap();
        std::os::unix::fs::symlink(&root, root.join("alias")).unwrap();

        let err =
            validate_managed_application_install_path(&root, id, &root.join("alias").join(id))
                .unwrap_err();

        let _ = std::fs::remove_dir_all(&root);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn managed_application_install_path_rejects_symlink_install_root() {
        let real_root = std::env::temp_dir().join(format!(
            "pixie-application-real-install-root-{}",
            uuid::Uuid::new_v4()
        ));
        let link_root = std::env::temp_dir().join(format!(
            "pixie-application-link-install-root-{}",
            uuid::Uuid::new_v4()
        ));
        let id = "com.example.daily-report";
        std::fs::create_dir_all(real_root.join(id)).unwrap();
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();

        let err = validate_managed_application_install_path(&link_root, id, &link_root.join(id))
            .unwrap_err();

        let _ = std::fs::remove_file(&link_root);
        let _ = std::fs::remove_dir_all(&real_root);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_data_subdir_rejects_symlink_data_root() {
        let real_data_dir = std::env::temp_dir().join(format!(
            "pixie-application-real-data-root-{}",
            uuid::Uuid::new_v4()
        ));
        let link_data_dir = std::env::temp_dir().join(format!(
            "pixie-application-link-data-root-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&real_data_dir).unwrap();
        std::os::unix::fs::symlink(&real_data_dir, &link_data_dir).unwrap();

        let err =
            ensure_application_data_subdir(&link_data_dir, "applications", "install").unwrap_err();

        let _ = std::fs::remove_file(&link_data_dir);
        let _ = std::fs::remove_dir_all(&real_data_dir);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_data_subdir_rejects_symlink_child_directory() {
        let data_dir = std::env::temp_dir().join(format!(
            "pixie-application-data-root-{}",
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-root-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, data_dir.join("applications")).unwrap();

        let err = ensure_application_data_subdir(&data_dir, "applications", "install").unwrap_err();

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_data_file_rejects_symlink_data_root() {
        let real_data_dir = std::env::temp_dir().join(format!(
            "pixie-application-real-data-root-{}",
            uuid::Uuid::new_v4()
        ));
        let link_data_dir = std::env::temp_dir().join(format!(
            "pixie-application-link-data-root-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&real_data_dir).unwrap();
        std::os::unix::fs::symlink(&real_data_dir, &link_data_dir).unwrap();

        let err =
            ensure_application_data_file_path(&link_data_dir, APPLICATION_REGISTRY, "registry")
                .unwrap_err();

        let _ = std::fs::remove_file(&link_data_dir);
        let _ = std::fs::remove_dir_all(&real_data_dir);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_data_file_rejects_symlink_registry() {
        let data_dir = std::env::temp_dir().join(format!(
            "pixie-application-data-root-{}",
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(&outside, "{}").unwrap();
        std::os::unix::fs::symlink(&outside, data_dir.join(APPLICATION_REGISTRY)).unwrap();

        let err = ensure_application_data_file_path(&data_dir, APPLICATION_REGISTRY, "registry")
            .unwrap_err();

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_data_file_reader_rejects_symlink_registry() {
        let data_dir = std::env::temp_dir().join(format!(
            "pixie-application-data-root-{}",
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(&outside, "{}").unwrap();
        std::os::unix::fs::symlink(&outside, data_dir.join(APPLICATION_REGISTRY)).unwrap();

        let path = data_dir.join(APPLICATION_REGISTRY);
        let err = read_application_data_file_if_exists(&path, "registry").unwrap_err();

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("must not be a symlink"));
    }

    #[test]
    fn application_data_file_reader_returns_none_for_missing_file() {
        let data_dir = std::env::temp_dir().join(format!(
            "pixie-application-data-root-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();

        let result =
            read_application_data_file_if_exists(&data_dir.join(APPLICATION_RUNS), "runs").unwrap();

        let _ = std::fs::remove_dir_all(&data_dir);
        assert!(result.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn application_storage_dir_rejects_symlink_storage_root() {
        let real_data_root = std::env::temp_dir().join(format!(
            "pixie-application-real-storage-root-{}",
            uuid::Uuid::new_v4()
        ));
        let link_data_root = std::env::temp_dir().join(format!(
            "pixie-application-link-storage-root-{}",
            uuid::Uuid::new_v4()
        ));
        let id = "com.example.daily-report";
        std::fs::create_dir_all(&real_data_root).unwrap();
        std::os::unix::fs::symlink(&real_data_root, &link_data_root).unwrap();

        let err = ensure_application_data_child_dir(&link_data_root, id, "storage").unwrap_err();

        let _ = std::fs::remove_file(&link_data_root);
        let _ = std::fs::remove_dir_all(&real_data_root);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_storage_dir_rejects_symlink_app_directory() {
        let data_root = std::env::temp_dir().join(format!(
            "pixie-application-storage-root-{}",
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-root-{}",
            uuid::Uuid::new_v4()
        ));
        let id = "com.example.daily-report";
        std::fs::create_dir_all(&data_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, data_root.join(id)).unwrap();

        let err = ensure_application_data_child_dir(&data_root, id, "storage").unwrap_err();

        let _ = std::fs::remove_dir_all(&data_root);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_install_replace_rejects_symlink_destination() {
        let root = std::env::temp_dir().join(format!(
            "pixie-application-install-root-{}",
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-root-{}",
            uuid::Uuid::new_v4()
        ));
        let id = "com.example.daily-report";
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(id)).unwrap();

        let err =
            remove_existing_managed_application_install(&root, id, &root.join(id)).unwrap_err();

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_copy_rejects_symlink_entries() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let dest =
            std::env::temp_dir().join(format!("pixie-application-copy-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-{}.txt",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, source.join("ui/outside-link.txt")).unwrap();

        let err = copy_dir_recursive(&source, &dest).unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_dir_all(&dest);
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("must not contain symlinks"));
    }

    #[cfg(unix)]
    #[test]
    fn application_copy_rejects_symlink_destination_root() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let link = std::env::temp_dir().join(format!(
            "pixie-application-copy-link-{}",
            uuid::Uuid::new_v4()
        ));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-copy-outside-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let err = copy_dir_recursive(&source, &link).unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("must not contain symlinks"));
    }

    #[cfg(unix)]
    #[test]
    fn application_copy_rejects_symlink_destination_file_without_overwriting_target() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let dest =
            std::env::temp_dir().join(format!("pixie-application-copy-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-copy-outside-{}.html",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dest.join("ui")).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("ui/index.html")).unwrap();

        let err = copy_dir_recursive(&source.join("ui"), &dest.join("ui")).unwrap_err();

        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
        cleanup_source();
        let _ = std::fs::remove_dir_all(&dest);
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("must not contain symlinks"));
    }

    #[test]
    fn application_copy_rejects_regular_directory_outside_source_root() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let source_root = source.canonicalize().unwrap();
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-copy-outside-{}",
            uuid::Uuid::new_v4()
        ));
        let dest =
            std::env::temp_dir().join(format!("pixie-application-copy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("index.html"), "outside").unwrap();

        let err = copy_dir_recursive_with_root(&outside, &dest, &source_root).unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&dest);
        assert!(err.contains("escapes the application directory"));
    }

    #[test]
    fn application_copy_rejects_regular_file_outside_source_root() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let source_root = source.canonicalize().unwrap();
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-copy-outside-{}.html",
            uuid::Uuid::new_v4()
        ));
        let dest =
            std::env::temp_dir().join(format!("pixie-application-copy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(&outside, "outside").unwrap();

        let err = copy_regular_file_no_symlink_with_root(
            &outside,
            &dest.join("index.html"),
            &source_root,
        )
        .unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dest);
        assert!(err.contains("escapes the application directory"));
    }

    #[cfg(unix)]
    #[test]
    fn application_copy_rejects_symlink_source_root_constraint() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let source_root_link = std::env::temp_dir().join(format!(
            "pixie-application-source-root-link-{}",
            uuid::Uuid::new_v4()
        ));
        let dest =
            std::env::temp_dir().join(format!("pixie-application-copy-{}", uuid::Uuid::new_v4()));
        std::os::unix::fs::symlink(&source, &source_root_link).unwrap();

        let err = copy_dir_recursive_with_root(&source, &dest, &source_root_link).unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_file(&source_root_link);
        let _ = std::fs::remove_dir_all(&dest);
        assert!(err.contains("source root"));
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn application_symlink_scan_rejects_nested_symlink_entries() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-outside-{}.txt",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, source.join("agent/outside-link.txt")).unwrap();

        let err = ensure_application_dir_has_no_symlinks(&source).unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("must not contain symlinks"));
    }

    #[cfg(unix)]
    #[test]
    fn application_symlink_scan_rejects_symlink_root() {
        let (target, cleanup_target) = write_test_application(valid_application_manifest_json());
        let link = std::env::temp_dir().join(format!(
            "pixie-application-root-link-{}",
            uuid::Uuid::new_v4()
        ));
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = ensure_application_dir_has_no_symlinks(&link).unwrap_err();

        let _ = std::fs::remove_file(&link);
        cleanup_target();
        assert!(err.contains("must not contain symlinks"));
    }

    #[test]
    fn application_symlink_scan_rejects_regular_directory_outside_source_root() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let source_root = source.canonicalize().unwrap();
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-scan-outside-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("index.html"), "outside").unwrap();

        let err =
            ensure_application_dir_has_no_symlinks_with_root(&outside, &source_root).unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("escapes the application directory"));
    }

    #[test]
    fn application_symlink_scan_rejects_regular_file_outside_source_root() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let source_root = source.canonicalize().unwrap();
        let outside = std::env::temp_dir().join(format!(
            "pixie-application-scan-outside-{}.html",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&outside, "outside").unwrap();

        let err =
            ensure_application_file_has_no_symlink_with_root(&outside, &source_root).unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("escapes the application directory"));
    }

    #[cfg(unix)]
    #[test]
    fn application_symlink_scan_rejects_symlink_source_root_constraint() {
        let (source, cleanup_source) = write_test_application(valid_application_manifest_json());
        let source_root_link = std::env::temp_dir().join(format!(
            "pixie-application-source-root-link-{}",
            uuid::Uuid::new_v4()
        ));
        std::os::unix::fs::symlink(&source, &source_root_link).unwrap();

        let err = ensure_application_dir_has_no_symlinks_with_root(&source, &source_root_link)
            .unwrap_err();

        cleanup_source();
        let _ = std::fs::remove_file(&source_root_link);
        assert!(err.contains("source root"));
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_rejects_symlink_target() {
        let dir =
            std::env::temp_dir().join(format!("pixie-atomic-write-test-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-atomic-write-outside-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("target.json")).unwrap();

        let err = atomic_write(&dir.join("target.json"), "inside").unwrap_err();

        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("Refusing to replace symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_rejects_symlink_parent_directory() {
        let real_dir =
            std::env::temp_dir().join(format!("pixie-atomic-write-real-{}", uuid::Uuid::new_v4()));
        let link_dir =
            std::env::temp_dir().join(format!("pixie-atomic-write-link-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let err = atomic_write(&link_dir.join("target.json"), "inside").unwrap_err();

        assert!(!real_dir.join("target.json").exists());
        let _ = std::fs::remove_file(&link_dir);
        let _ = std::fs::remove_dir_all(&real_dir);
        assert!(err.contains("symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn open_new_file_no_symlink_rejects_symlink_target() {
        let dir =
            std::env::temp_dir().join(format!("pixie-open-new-file-test-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-open-new-file-outside-{}.png",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("target.png")).unwrap();

        let err = open_new_file_no_symlink(&dir.join("target.png")).unwrap_err();

        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::Other
            ) || err.raw_os_error() == Some(libc::ELOOP)
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_directory_no_symlink_rejects_symlink_directory() {
        let real_dir =
            std::env::temp_dir().join(format!("pixie-verified-dir-real-{}", uuid::Uuid::new_v4()));
        let link_dir =
            std::env::temp_dir().join(format!("pixie-verified-dir-link-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let err = ensure_directory_no_symlink(&link_dir, "Directory").unwrap_err();

        let _ = std::fs::remove_file(&link_dir);
        let _ = std::fs::remove_dir_all(&real_dir);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_directory_no_symlink_rejects_symlink_parent_component() {
        let real_dir = std::env::temp_dir().join(format!(
            "pixie-verified-dir-parent-real-{}",
            uuid::Uuid::new_v4()
        ));
        let link_dir = std::env::temp_dir().join(format!(
            "pixie-verified-dir-parent-link-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let err = ensure_directory_no_symlink(&link_dir.join("nested"), "Directory").unwrap_err();

        assert!(!real_dir.join("nested").exists());
        let _ = std::fs::remove_file(&link_dir);
        let _ = std::fs::remove_dir_all(&real_dir);
        assert!(err.contains("symlink directory"));
    }

    /// A fresh directory outside any symlinked ancestor (macOS: `temp_dir()`
    /// sits behind `/var`), removed when the test is done with it.
    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("pixie-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn existing_directory_no_symlink_accepts_an_existing_directory() {
        let root = scratch_dir("existing-dir");
        std::fs::create_dir(root.join("nested")).unwrap();

        let canonical =
            existing_directory_no_symlink(&root.join("nested"), "Task workspace").unwrap();
        assert_eq!(canonical, root.join("nested"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn existing_directory_no_symlink_refuses_a_missing_directory_and_creates_nothing() {
        let root = scratch_dir("missing-dir");
        let missing = root.join("missing").join("deeper");

        let err = existing_directory_no_symlink(&missing, "Task workspace").unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
        // `ensure_directory_no_symlink` would have created it; this must not.
        assert!(!root.join("missing").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn existing_directory_no_symlink_refuses_a_symlinked_ancestor() {
        let root = scratch_dir("existing-link");
        let real_dir = root.join("real");
        std::fs::create_dir_all(real_dir.join("nested")).unwrap();
        let link_dir = root.join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        // The run-time check accepts an existing directory reached through a
        // symlinked ancestor; the creation-time check does not.
        assert!(ensure_directory_no_symlink(&link_dir.join("nested"), "Directory").is_ok());
        let err =
            existing_directory_no_symlink(&link_dir.join("nested"), "Task workspace").unwrap_err();

        let _ = std::fs::remove_file(&link_dir);
        let _ = std::fs::remove_dir_all(&root);
        assert!(err.contains("symlink directory"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_text_file_limited_rejects_symlink_target() {
        let dir =
            std::env::temp_dir().join(format!("pixie-read-text-test-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-read-text-outside-{}.txt",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("target.txt")).unwrap();

        let err = read_regular_text_file_no_symlink_limited(&dir.join("target.txt"), 500_000)
            .unwrap_err();

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_obsidian_vault_rejects_symlink_metadata_file() {
        let vault =
            std::env::temp_dir().join(format!("pixie-obsidian-vault-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-obsidian-outside-{}.json",
            uuid::Uuid::new_v4()
        ));
        let obsidian = vault.join(".obsidian");
        std::fs::create_dir_all(&obsidian).unwrap();
        std::fs::write(&outside, "{\"vaultName\":\"outside\"}").unwrap();
        std::os::unix::fs::symlink(&outside, obsidian.join("app.json")).unwrap();

        let err = ensure_obsidian_vault(&vault.to_string_lossy()).unwrap_err();

        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "{\"vaultName\":\"outside\"}"
        );
        let _ = std::fs::remove_dir_all(&vault);
        let _ = std::fs::remove_file(&outside);
        assert!(err.contains("symlink app.json"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_obsidian_vault_rejects_symlink_vault_root() {
        let real_vault =
            std::env::temp_dir().join(format!("pixie-obsidian-real-{}", uuid::Uuid::new_v4()));
        let link_vault =
            std::env::temp_dir().join(format!("pixie-obsidian-link-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&real_vault).unwrap();
        std::os::unix::fs::symlink(&real_vault, &link_vault).unwrap();

        let err = ensure_obsidian_vault(&link_vault.to_string_lossy()).unwrap_err();

        assert!(!real_vault.join(".obsidian").exists());
        let _ = std::fs::remove_file(&link_vault);
        let _ = std::fs::remove_dir_all(&real_vault);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_vault_pixie_dir_rejects_symlink_child_directory() {
        let vault = std::env::temp_dir().join(format!("pixie-vault-root-{}", uuid::Uuid::new_v4()));
        let outside =
            std::env::temp_dir().join(format!("pixie-vault-outside-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, vault.join("Pixie")).unwrap();

        let err = ensure_vault_pixie_dir_no_symlink(&vault).unwrap_err();

        assert!(!outside.join(".pixie_index.json").exists());
        let _ = std::fs::remove_dir_all(&vault);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn search_index_save_rejects_symlink_index_file() {
        let dir = std::env::temp_dir().join(format!("pixie-index-save-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!(
            "pixie-index-save-outside-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(".pixie_index.json")).unwrap();

        let err = search::index::SearchIndex::default()
            .save_to_disk(&dir.join(".pixie_index.json"))
            .unwrap_err();

        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
        assert!(err.to_string().contains("Refusing to replace symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn search_index_save_rejects_symlink_parent_component() {
        let real_dir = std::env::temp_dir().join(format!(
            "pixie-index-save-parent-real-{}",
            uuid::Uuid::new_v4()
        ));
        let link_dir = std::env::temp_dir().join(format!(
            "pixie-index-save-parent-link-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let err = search::index::SearchIndex::default()
            .save_to_disk(&link_dir.join("Pixie/.pixie_index.json"))
            .unwrap_err();

        assert!(!real_dir.join("Pixie/.pixie_index.json").exists());
        let _ = std::fs::remove_file(&link_dir);
        let _ = std::fs::remove_dir_all(&real_dir);
        assert!(err.to_string().contains("symlink directory"));
    }

    #[test]
    fn application_studio_entry_path_returns_validated_entry() {
        let (dir, cleanup) = write_test_application(valid_application_manifest_json());
        let entry = application_studio_entry_path(dir.to_string_lossy().to_string()).unwrap();
        cleanup();
        assert!(entry.ends_with("ui/index.html"));
    }

    #[test]
    fn application_output_parser_reads_json_fenced_outputs() {
        let manifest: PixieApplicationManifest =
            serde_json::from_value(valid_application_manifest_json()).unwrap();
        let action = manifest.actions[0].clone();
        let raw = "Done\n```json\n{\"outputs\":{\"result\":\"Report ready\"}}\n```";
        let parsed = parse_application_outputs(raw, &action, &manifest);
        let outputs = parsed.outputs;
        assert_eq!(parsed.status, "ok");
        assert_eq!(outputs["result"], "Report ready");
    }

    #[test]
    fn application_output_parser_accepts_spaced_json_fence_and_filters_unknown_outputs() {
        let manifest: PixieApplicationManifest =
            serde_json::from_value(valid_application_manifest_json()).unwrap();
        let action = manifest.actions[0].clone();
        let raw =
            "Done\n``` JSON \n{\"outputs\":{\"result\":\"Report ready\",\"unknown\":\"ignore me\"}}\n```";
        let outputs = parse_application_outputs(raw, &action, &manifest).outputs;
        assert_eq!(outputs["result"], "Report ready");
        assert!(outputs.get("unknown").is_none());
    }

    #[test]
    fn application_output_parser_uses_last_valid_json_fence() {
        let manifest: PixieApplicationManifest =
            serde_json::from_value(valid_application_manifest_json()).unwrap();
        let action = manifest.actions[0].clone();
        let raw = "Earlier\n```json\nnot json\n```\nLater\n```json\n{\"outputs\":{\"result\":\"Final report\"}}\n```";
        let parsed = parse_application_outputs(raw, &action, &manifest);
        assert_eq!(parsed.status, "ok");
        assert_eq!(parsed.outputs["result"], "Final report");
    }

    #[test]
    fn application_output_parser_marks_missing_declared_output() {
        let manifest: PixieApplicationManifest =
            serde_json::from_value(valid_application_manifest_json()).unwrap();
        let action = manifest.actions[0].clone();
        let raw = "Done\n```json\n{\"outputs\":{}}\n```";
        let parsed = parse_application_outputs(raw, &action, &manifest);
        assert_eq!(parsed.status, "output_contract_failed");
        assert!(parsed
            .error
            .unwrap()
            .contains("missing output id(s) result"));
    }

    #[test]
    fn application_output_parser_falls_back_to_first_output() {
        let manifest: PixieApplicationManifest =
            serde_json::from_value(valid_application_manifest_json()).unwrap();
        let action = manifest.actions[0].clone();
        let parsed = parse_application_outputs("plain result", &action, &manifest);
        assert_eq!(parsed.status, "completed_with_parse_warning");
        assert_eq!(parsed.outputs["result"], "plain result");
    }

    #[test]
    fn application_output_parser_rejects_parse_fallback_without_text_output() {
        let mut manifest_json = valid_application_manifest_json();
        manifest_json["outputs"][0]["type"] = serde_json::json!("json");
        let manifest: PixieApplicationManifest = serde_json::from_value(manifest_json).unwrap();
        let action = manifest.actions[0].clone();
        let parsed = parse_application_outputs("plain result", &action, &manifest);
        assert_eq!(parsed.status, "output_contract_failed");
        assert_eq!(parsed.outputs, serde_json::json!({}));
        assert!(parsed
            .error
            .unwrap()
            .contains("no markdown/text output is available"));
    }

    #[test]
    fn cleanup_old_logs_purges_old_keeps_recent_and_data() {
        use std::time::{Duration, SystemTime};
        let dir = std::env::temp_dir().join(format!("pixie-log-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Write a file and backdate its modification time.
        let touch_old = |name: &str, age_secs: u64| {
            let path = dir.join(name);
            std::fs::write(&path, "x").unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
                .unwrap();
        };

        touch_old("pixie.log", 10); // active log → always kept
        touch_old("pixie_2025-01-01.log", 30 * 86400); // old rotation → purged
        touch_old("pixie_2025-01-01.log.bak", 30 * 86400); // old .bak → purged
        touch_old("pixie_2099-01-01.log", 1); // recent rotation → kept
        touch_old("config.json", 30 * 86400); // old data file → untouched

        cleanup_old_logs(&dir, "pixie", LOG_RETENTION);

        assert!(
            dir.join("pixie.log").exists(),
            "active log must be preserved"
        );
        assert!(
            !dir.join("pixie_2025-01-01.log").exists(),
            "old rotated log must be purged"
        );
        assert!(
            !dir.join("pixie_2025-01-01.log.bak").exists(),
            "old .bak log must be purged"
        );
        assert!(
            dir.join("pixie_2099-01-01.log").exists(),
            "recent rotated log must be kept"
        );
        assert!(
            dir.join("config.json").exists(),
            "non-log data file must never be touched"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn output_unchanged_exit_condition_respects_streak() {
        use LoopExitCondition::OutputUnchanged;
        let one = OutputUnchanged { streak: 1 };
        let two = OutputUnchanged { streak: 2 };

        // streak 0 → not yet converged → keep going.
        assert!(!check_exit_conditions(
            std::slice::from_ref(&one),
            5,
            "anything",
            0
        ));
        // streak meets threshold → stop.
        assert!(check_exit_conditions(&[one], 5, "anything", 1));
        assert!(!check_exit_conditions(
            std::slice::from_ref(&two),
            5,
            "anything",
            1
        ));
        assert!(check_exit_conditions(&[two], 5, "anything", 2));
    }

    #[test]
    fn normalize_for_compare_ignores_whitespace() {
        // Formatting differences alone must not count as "new findings".
        assert_eq!(normalize_for_compare("a  b\n\nc"), "a b c");
        assert_eq!(normalize_for_compare("  x y  "), "x y");
        assert_eq!(
            normalize_for_compare("hello"),
            normalize_for_compare("hello\n")
        );
        assert_ne!(normalize_for_compare("foo"), normalize_for_compare("bar"));
    }

    fn loop_record(task_id: &str, n: usize) -> LoopIterationRecord {
        LoopIterationRecord {
            id: format!("{task_id}-{n}"),
            loop_task_id: task_id.to_string(),
            iteration: n as u32,
            prompt: format!("prompt {n}"),
            result: format!("result {n}"),
            status: "ok".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: "2026-01-01T00:00:01Z".into(),
            exit_met: false,
            progress_snapshot: None,
        }
    }

    fn loop_task(id: &str) -> LoopTask {
        LoopTask {
            id: id.to_string(),
            name: "Test loop".to_string(),
            workspace: std::env::temp_dir().to_string_lossy().to_string(),
            engine: "builtin".to_string(),
            initial_prompt: "Run the first pass".to_string(),
            result_template: "Continue from:\n{{previous_result}}".to_string(),
            exit_conditions: vec![LoopExitCondition::MaxIterations { max: 5 }],
            iteration: 0,
            status: LoopTaskStatus::Idle,
            last_result: None,
            unchanged_streak: 0,
            schedule: None,
            next_run: None,
            last_run: None,
            enabled: true,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            completion_reason: None,
            changes_summary: None,
        }
    }

    #[test]
    fn loop_validation_requires_bounded_iteration_guardrail() {
        let mut task = loop_task("guardrail");
        task.exit_conditions = vec![LoopExitCondition::ManualOnly];

        let err = validate_loop_task(&task).expect_err("unbounded loops must be rejected");
        assert!(
            err.contains("max_iterations"),
            "unexpected validation error: {err}"
        );
    }

    #[test]
    fn loop_validation_requires_previous_result_placeholder() {
        let mut task = loop_task("template");
        task.result_template = "Continue without the previous output".to_string();

        let err = validate_loop_task(&task).expect_err("invalid template must be rejected");
        assert!(
            err.contains("previous_result"),
            "unexpected validation error: {err}"
        );
    }

    #[test]
    fn disabled_loop_task_cannot_run() {
        let mut task = loop_task("disabled");
        task.enabled = false;

        let err = ensure_loop_task_can_run(&task).expect_err("disabled loops must not run");
        assert!(
            err.contains("disabled"),
            "unexpected validation error: {err}"
        );
    }

    #[test]
    fn loop_task_update_preserves_runtime_state() {
        let mut existing = loop_task("preserve");
        existing.status = LoopTaskStatus::Running;
        existing.iteration = 7;
        existing.last_result = Some("current result".to_string());
        existing.unchanged_streak = 2;
        existing.last_run = Some("2026-01-01T00:00:00Z".to_string());

        let mut incoming = loop_task("preserve");
        incoming.name = "Renamed loop".to_string();
        incoming.iteration = 0;
        incoming.status = LoopTaskStatus::Idle;
        incoming.last_result = None;
        incoming.unchanged_streak = 0;

        let merged = merge_loop_task_update(&existing, incoming);

        assert_eq!(merged.name, "Renamed loop");
        assert!(matches!(merged.status, LoopTaskStatus::Running));
        assert_eq!(merged.iteration, 7);
        assert_eq!(merged.last_result.as_deref(), Some("current result"));
        assert_eq!(merged.unchanged_streak, 2);
        assert_eq!(merged.last_run.as_deref(), Some("2026-01-01T00:00:00Z"));
    }

    #[test]
    fn loop_task_update_clears_next_run_when_schedule_removed() {
        let mut existing = loop_task("unschedule");
        existing.schedule = Some(ScheduleSpec::EveryNHours { hours: 1 });
        existing.next_run = Some("2026-01-01T01:00:00Z".to_string());

        let mut incoming = existing.clone();
        incoming.schedule = None;

        let merged = merge_loop_task_update(&existing, incoming);

        assert!(merged.schedule.is_none());
        assert!(merged.next_run.is_none());
    }

    #[test]
    fn disabled_loop_task_update_clears_next_run_even_with_schedule() {
        let mut existing = loop_task("disable-scheduled");
        existing.schedule = Some(ScheduleSpec::EveryNHours { hours: 1 });
        existing.next_run = Some("2026-01-01T01:00:00Z".to_string());

        let mut incoming = existing.clone();
        incoming.enabled = false;

        let merged = merge_loop_task_update(&existing, incoming);

        assert!(!merged.enabled);
        assert!(merged.schedule.is_some());
        assert!(merged.next_run.is_none());
    }

    #[test]
    fn disabling_running_loop_update_marks_aborted() {
        let mut existing = loop_task("disable-running");
        existing.status = LoopTaskStatus::Running;

        let mut incoming = existing.clone();
        incoming.enabled = false;

        let should_cancel = matches!(existing.status, LoopTaskStatus::Running) && !incoming.enabled;
        let mut merged = merge_loop_task_update(&existing, incoming);
        if should_cancel {
            merged.status = LoopTaskStatus::Aborted;
        }

        assert!(should_cancel);
        assert!(!merged.enabled);
        assert!(matches!(merged.status, LoopTaskStatus::Aborted));
    }

    #[test]
    fn running_loop_guard_rejects_duplicate_and_releases_on_drop() {
        let task_id = format!("loop-{}", uuid::Uuid::new_v4());
        let guard = try_register_running_loop(&task_id).expect("first registration should work");
        assert!(
            try_register_running_loop(&task_id).is_err(),
            "duplicate registration must be rejected"
        );
        drop(guard);
        let second = try_register_running_loop(&task_id)
            .expect("registration should be available after guard drop");
        drop(second);
    }

    #[test]
    fn scheduled_loop_cycle_is_requeued_only_after_completion() {
        assert!(should_schedule_next_loop_cycle(
            &LoopTaskStatus::Completed,
            true
        ));
        assert!(!should_schedule_next_loop_cycle(
            &LoopTaskStatus::Completed,
            false
        ));
        assert!(!should_schedule_next_loop_cycle(
            &LoopTaskStatus::Aborted,
            true
        ));
        assert!(!should_schedule_next_loop_cycle(
            &LoopTaskStatus::Paused,
            true
        ));
        assert!(!should_schedule_next_loop_cycle(
            &LoopTaskStatus::Error,
            true
        ));
    }

    #[test]
    fn prune_loop_iterations_keeps_recent_records_per_task_and_global_cap() {
        let mut records = Vec::new();
        for n in 0..130 {
            records.push(loop_record("target", n));
        }
        for n in 0..930 {
            records.push(loop_record("other", n));
        }

        let pruned = prune_loop_iterations(records, "target");
        assert_eq!(pruned.len(), 1000, "global cap should be enforced");
        let target: Vec<_> = pruned
            .iter()
            .filter(|r| r.loop_task_id == "target")
            .collect();
        assert_eq!(target.len(), 100, "per-task cap should be enforced");
        assert_eq!(target.first().unwrap().iteration, 30);
        assert_eq!(target.last().unwrap().iteration, 129);
    }
}
