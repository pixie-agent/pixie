# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Pixie is a **Tauri v2** desktop shell for pluggable agent CLIs (Claude Code, Codex, CodeBuddy, Cursor, Gemini, …) plus an in-process `builtin` engine. It ships no model of its own for the CLI agents — it spawns an external agent process speaking **ACP** (Agent Client Protocol, JSON-RPC over stdio), and renders it as a native app. A React 19 + TypeScript frontend talks to a Rust (tokio) backend over the Tauri IPC bridge.

The `README.md` documents product usage and high-level architecture, but is **stale** — trust this file over the README for:
1. **Every CLI agent runs through ACP** (`acp/<key>`); the old native engines (`claude`, `cursor`, `codebuddy`, `codex` ids) were removed and only exist as legacy ids in persisted data.
2. **State is file-backed**, not in `localStorage` (see Persistence below).

## Commands

```bash
# Frontend (pnpm is the package manager; Node 18+, Rust stable)
pnpm install
pnpm tauri dev            # full app with hot reload (primary dev loop)
PIXIE_DATA_DIR=/tmp/pixie-scratch pnpm tauri dev   # same, against a scratch app-data dir
pnpm dev                  # Vite frontend only, no Tauri shell
pnpm build                # tsc -b && vite build
pnpm lint                 # ESLint (flat config, eslint.config.js)

# Backend (run from src-tauri/)
cd src-tauri
cargo check               # type-check
cargo fmt                 # format
cargo clippy -- -D warnings   # lint (treat warnings as errors per CONTRIBUTING)
cargo test                # all Rust unit tests
cargo test frontmatter    # a single test by name substring

# Bundles
pnpm tauri build                  # all formats for the host OS
pnpm tauri build --debug --bundles app   # quick debug .app / executable
```

There is **no frontend test runner** — only Rust unit tests (in `src-tauri/src/lib.rs` `#[cfg(test)]`).

Logging is **always on** (debug and release) at `info` level via `tauri-plugin-log`, writing to a rotating `pixie.log` in the app data dir (5 MB rotation, keeps 3, purges files older than 14 days at startup); debug builds also mirror to stdout (the `pnpm tauri dev` terminal). Backend logs are essential when debugging streaming, scheduling, or loops — `tail -f` that file (`~/Library/Application Support/com.pixie.Pixie/pixie.log` on macOS). Loop iterations tag their lines with `[loop]`.

## Architecture

### Engine abstraction (`src-tauri/src/engine/`)

There are exactly two engine kinds; `engine::normalize_engine_id` is the single place an engine id is resolved:

- **ACP agents** (`engine/acp.rs`, ids `acp/<key>`) — every external CLI. The registry is **data-driven**: `AcpAgentConfig { key, label, command, args, env, probe_message, enabled }`, persisted in `config.json`, with `builtin_acp_agents()` (Claude Code, Codex, CodeBuddy, Cursor, Gemini) always re-added by `load_registry`. **To add an agent** you add a registry entry (built-in list in `acp.rs`, or at runtime from the ACP catalog / Settings → ACP agents) — no Rust dispatch changes, and the frontend lists it automatically through `allEngines()` in `src/types.ts`. Agent-specific conventions (install command, login command + hint, recommended badge, env prefixes) live in `acp.rs` (`install_command_for`, `login_command_for`, `is_recommended_key`, `env_prefixes_for`), keyed by registry key.
- **`builtin`** (`engine/builtin/`) — an in-process agent loop on the `pixie-pi` library. The only engine in `ENGINE_IDS` / `AGENT_ENGINES`, the only one with entries in the old per-engine model config map (`BuiltinModelConfig`).

**Legacy ids**: conversations, tasks and config written by older builds may carry `claude` / `codex` / `codebuddy` / `cursor`. Both sides map them onto the ACP agent with the same key — backend `engine::legacy_engine_acp_key` + `normalize_engine_id`, frontend `canonicalEngineId` in `src/types.ts` (applied at load in `storage.ts`/`useChat.ts` and when editing a task). Nothing is deleted; the canonical id is rewritten on the next save.

The `NormalizedEvent` enum (`mod.rs`) is the lingua franca — `acp.rs` maps ACP notifications onto it and `builtin/` maps `pixie_pi::AgentEvent`s onto it. `lib.rs::emit_agent_events` then translates those into the unified `agent-*` Tauri events the frontend subscribes to.

### Agent process model

`send_message` (in `lib.rs`) runs one of two paths based on the resolved engine id:

- **ACP persistent sessions** — one CLI process per conversation is kept alive (`AcpSession`), and subsequent turns are sent as `session/prompt` JSON-RPC over its stdin (`AppState.acp_sessions`, capped at `MAX_SESSIONS = 10` LRU, idle-reaped after `IDLE_TIMEOUT = 30 min`; a background loop in `run()` setup enforces those limits). `send_message` reuses a live session or spawns a new one and binds the returned ACP session id in `AppState.conversation_engines`. Turn results are `TurnOutcome::{Done, Errored, Stopped, Crashed}` (`acp.rs`); `agent-session` carries the external session id to the frontend.
- **`builtin` sessions** — `BuiltinSession` per conversation in `AppState.builtin_sessions`, driven over an mpsc channel with a per-turn `CancellationToken` in `builtin_cancels`.

Scheduled tasks and loop iterations use the same two paths headlessly.

### Streaming → frontend

Backend emits these events (frontend `useChat` routes each by `conversation_id`, so parallel sessions stay independent):
`agent-response` (text delta), `agent-tool` (start/result), `agent-thinking-text`, `agent-usage`, `agent-plan`, `agent-notice`, `agent-subagent*`, `agent-compact-status` (ACP `compaction_update`), `agent-session`, `agent-done`, `agent-error`, `agent-permission-request`.

- `stop_generation` cancels the builtin turn's token or sends `session/cancel` on the ACP session (`kill_registry` is only a fallback for the child PID).
- `agent-permission-request` ↔ `respond_permission` is the interactive approval channel (answers the pending `session/request_permission`).
- Tool-result text is truncated to `MAX_TOOL_RESULT_CHARS` (8 000) before emission.

### Digital humans (built from bots)

A **digital human** is a `Bot` — an agent given a name, a look, a persona, a tone, an opening line and opening questions — and it is the product's primary object. The UI never says "bot": the home screen, the first section of the sidebar and the first-run guide are all digital humans, and the project-level tools (applications, scheduled tasks, loops, workspaces) sit in a compact row below them.

- `src/lib/humans.ts` is the pure core: the role templates (`HUMAN_TEMPLATES`), draft ↔ `Bot` converters, `botPrompt` (persona + tone rule + a note naming it — sent as `persona` on a conversation's first turn), default greeting / starters, and the ordering shared by the sidebar and the home gallery (`sortHumans`).
- `src/components/HumanHome.tsx` is what the main column shows when no conversation is open: the first-run guide (pick a role) while there is no digital human, else the gallery (continue, new conversation, edit, delete). A plain agent chat stays one click away, below. **Startup opens no conversation**, whatever the history — every launch lands here (`ensureDefault` in `useChat.ts` only restores the workspace).
- `src/components/HumanStudio.tsx` is the create wizard and the editor (template → look & name → persona → abilities, with a live preview). An unfinished visit is kept in memory by `App` (`studioResume`) and offered again next time; it is not persisted.
- A conversation belongs to a digital human through `botId` plus a snapshot (`botName`, `botAvatar`, `botPersona`), so the chat still says whose it is after the digital human is deleted. The prompt is read from the live digital human when a conversation starts, so edits apply to new conversations only.
- `greeting`, `starters` and `tone` are optional in `bots.json`: a file written by an older build loads unchanged and gets the defaults. A blank workspace, or the sentinel `__new__`, makes the backend give a new digital human a folder of its own under `<data_dir>/bot_workspaces/` rather than a project's.

### Managed state (`AppState`, registered via `.manage()`)

`conversation_engines` (engine binding + external session id), `acp_sessions`, `builtin_sessions`, `stopped_convs`, `builtin_cancels`, `workspace` (active working dir), `pty_map` (terminals), `kill_registry` (conv→pid). Every `#[tauri::command]` is registered in the single `generate_handler!` list at the bottom of `run()`.

### Persistence (file-backed, not localStorage)

`config.json` (settings + workspaces + per-engine model config) and `history.jsonl` (one conversation per line) live in the OS app-data dir, written by the `load_app_config` / `save_app_config` / `load_history` / `save_history` Tauri commands. Setting `PIXIE_DATA_DIR` redirects that dir: a development build can run against a scratch profile without touching the installed app's files (which a running release copy may be writing at the same time). `src/lib/storage.ts` is the frontend's single source of truth: an in-memory module singleton plus a **coalesced, serialized writer** (config debounced 300 ms, history 50 ms) that re-reads live state at flush time so two writers in the same tick never clobber each other. `localStorage` is used **only** for a one-shot migration on first launch.

Scheduled tasks and run history (`TaskRunRecord`) are persisted separately under the app-data dir.

### Scheduler & tray

- A tokio task ticks every 60s (`check_and_run_due_tasks`) and fires enabled tasks whose `next_run` is due, via the headless auto-approve path. Tasks overdue by more than ~5 min are skipped to avoid catch-up bursts.
- The window close button is intercepted (`on_window_event`) to **hide to tray** rather than quit, so scheduled tasks keep firing while the app is resident.

### Adding a Tauri command (typed end-to-end IPC convention)

Per `CONTRIBUTING.md`: write `#[tauri::command] async fn` in `lib.rs`, register it in the `generate_handler!` list, and use `serde`-derive structs. Mirror the payload as an interface in `src/types.ts`, then call it from a hook with `invoke<T>("command_name", { args })`. The Rust wire format is `snake_case`; `storage.ts` has the wire↔`camelCase` converters (follow that pattern for new persisted types).

## Security posture

Agents run headless within the active workspace; each ACP agent's own launch args (registry `args`) decide how it treats permissions, and a `session/request_permission` from the agent is surfaced to the user through `respond_permission`. **Only point Pixie at folders you trust the agent to read and modify.** If you change anything about how permissions are approved or how the agent is confined to a workspace, treat it as security-sensitive.

## Release process

Use the `/release` skill (or follow `docs/releasing.md`). Non-obvious gotchas:
- **Bump 4 version files in sync**: `package.json`, `src-tauri/Cargo.toml`, `src-tauri/tauri.conf.json`, **and** the `pixie` entry in `src-tauri/Cargo.lock`. The new version must be **strictly greater** than the last published one, or the in-app updater reports "up to date".
- Tag **`app-vX.Y.Z`** (the `app-` prefix is what triggers CI — `vX.Y.Z` alone does nothing).
- CI publishes a **draft** GitHub Release; you must run `gh release edit app-vX.Y.Z --draft=false` (or publish on the web) before users see the update.
- The updater signing key lives at `~/.tauri/pixie.key` — back it up; losing it permanently breaks updates for every already-installed copy.
