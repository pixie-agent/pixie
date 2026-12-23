import { tidyAgentName } from "./lib/agentName";

export interface ToolStep {
  id: string;
  name: string;
  status: "running" | "done" | "error";
  input?: unknown;
  rawInput?: string;
  result?: string;
  /** Live partial output while the tool is still running (ACP
   * `tool_call_update` in_progress, or a client-managed terminal's streamed
   * buffer). REPLACEMENT snapshot, not an append. */
  liveOutput?: string;
}

export interface MessageUsage {
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  /** Context occupancy snapshot (input + cache_read + cache_creation of the
   *  latest API call). Snapshot, never accumulated; undefined until the first
   *  turn usage arrives or right after a compaction. */
  contextTokens?: number;
  /** Real context window size in tokens, reported by the agent (ACP
   *  `usage_update.size` carried in the `__ctx__used/size` model hint).
   *  Occupancy indicators use this over static engine tables when present. */
  contextWindow?: number;
  costUsd?: number;
  durationMs?: number;
  numTurns?: number;
  model?: string;
  stopReason?: string;
  /** true while still streaming (running totals), false once authoritative final arrives */
  live?: boolean;
}

export interface Message {
  id: string;
  role: "user" | "assistant" | "system";
  content: string;
  /** Absolute paths of image attachments sent with this user message. Rendered
   *  as thumbnails in the bubble; sent to the engine as image content blocks. */
  images?: string[];
  timestamp: number;
  status?: "sending" | "streaming" | "done" | "error";
  /** Friendly, localized failure explanation shown inline when status is "error".
 *  Set by the agent-error listener / send_message catch so the failure is
 *  visible in the conversation itself (with a retry affordance), not just in
 *  the transient global error banner. */
  errorText?: string;
  tools?: ToolStep[];
  usage?: MessageUsage;
  thinking?: string;
  /** Pending permission requests from the agent (tool calls needing user approval). */
  pendingPermissions?: PendingPermission[];
  /** The agent's execution plan (ACP `plan`), replaced wholesale on every
   * update. Rendered as a live checklist under the message. */
  plan?: PlanEntry[];
  /** Live agent notices (ACP `notice`), newest last; each renders as a toast-
   * style inline banner attached to this message. */
  notices?: MessageNotice[];
  /** Subagent cards (ACP subagents RFD), keyed by child session id. */
  subagents?: Record<string, SubagentState>;
}

/** One entry of the agent's execution plan. */
export interface PlanEntry {
  content: string;
  status: string;
  priority?: string;
}

/** A live fire-and-forget agent notice. */
export interface MessageNotice {
  severity: string;
  title: string;
  description?: string;
}

/** A subagent (child session) tracked in the conversation. */
export interface SubagentState {
  /** Child session id (the map key). */
  id: string;
  title?: string;
  description?: string;
  /** "running" | "requires_action" | "idle" | "unknown" */
  state?: string;
  /** stop_reason or error text carried by the state snapshot. */
  stateDetail?: string;
  /** Streamed child transcript: assistant text deltas. */
  text: string;
  /** Streamed child thinking (kept separate from text). */
  thinking?: string;
  /** Child tool steps, same shape as the main transcript's. */
  tools: ToolStep[];
}

/** A pending permission request from the agent. */
export interface PendingPermission {
  requestId: string;
  toolName: string;
  input: unknown;
}

export interface Conversation {
  id: string;
  title: string;
  messages: Message[];
  createdAt: number;
  updatedAt: number;
  /** Agent engine bound to this session. Defaults to claude for legacy data. */
  engine: AgentEngineId;
  /** Per-conversation model override. When empty/undefined, uses the engine's global config. */
  model?: string;
  /** Engine-owned session/thread id, used by engines whose id differs from Pixie's conversation id. */
  externalSessionId?: string;
  /** Workspace selected for a new empty conversation; committed on the first send. */
  pendingWorkspaceId?: string;
  /** When present, this conversation is a loop iteration and belongs to the
   *  loop task with this id. The sidebar uses this to group iterations under their parent. */
  loopTaskId?: string;
  /** Where the title came from. `"user"`: renamed by hand — agent-generated
   *  titles (`session_info_update`, the CLI's own ai-title) never overwrite
   *  it. Absent: derived automatically and replaceable by a better title. */
  titleSource?: "user";
  /** Display name of the parent loop task (for sidebar grouping header). */
  loopTaskName?: string;
  /** When present, this conversation chats with the digital human (bot) of
   *  this id — the bot's persona is injected on the first turn and the sidebar
   *  groups the conversation under it. */
  botId?: string;
  /** Display name of the digital human (sidebar, chat header). */
  botName?: string;
  /** Prompt stamped from the digital human when the conversation was created:
   *  its persona plus tone rule (`botPrompt`). Sent to the backend on the
   *  first turn of each fresh session (builtin: system prompt at session
   *  creation; ACP: first-prompt prefix). A snapshot, used as the fallback —
   *  while the bot still exists, the first turn takes its CURRENT prompt, so
   *  an edit made before the conversation starts always applies. */
  botPersona?: string;
  /** Digital human avatar emoji, stamped at creation for the sidebar. */
  botAvatar?: string;
  /** Product-level mode marker. Keeps specialized sessions stable even if users rename them. */
  mode?: "application-studio" | string;
  /** Application Studio workspace path. */
  applicationPath?: string;
  /** Application Studio template id used when the session was created. */
  templateId?: string;
  /** Set when the companion pet dispatched this conversation (task proposal
   * accepted in the pet's action card). Sidebar shows a paw badge. */
  origin?: "companion";
  /** When `terminal`, this conversation also shows its agent's interactive CLI
   *  in a pane under the chat. The page (messages, composer, workspace and
   *  engine) stays. Absent means chat only, which is every conversation stored
   *  before the field existed. `builtin` has no CLI, so the pane cannot open. */
  interaction?: "acp" | "terminal";
  /** One-shot: the next send spawns a fresh CLI session instead of resuming
   *  (set by "new session"); cleared after the first successful turn. */
  freshSession?: boolean;
  /** Timestamp of the last context compaction (manual /compact or engine
   *  auto-compact); ChatView renders a divider before the first message at/after it. */
  compactedAt?: number;
  /** Retained-summary text of the last compaction (ACP `compaction_update`),
   * shown as expandable detail at the divider. */
  compactSummary?: string;
  /** true while an ACP compaction is in progress ("compacting…" state). */
  compacting?: boolean;
}

/** Engine ids are the in-process `builtin` engine plus `acp/<key>` for every
 *  ACP (Agent Client Protocol) registry agent. The former native engines
 *  (claude/cursor/codebuddy/codex) were removed: each now runs as the ACP agent
 *  with the same key. Old ids still surface in persisted data and are mapped by
 *  `canonicalEngineId` (frontend) / `normalize_engine_id` (backend). */
export type AgentEngineId = "builtin" | `acp/${string}`;

/** True for ACP (Agent Client Protocol) registry agents ("acp/<key>"). They are
 *  data-driven launch configs, not compiled engines, so every per-engine switch
 *  in the UI falls back to the ACP branch instead of enumerating ids. */
export function isAcpEngineId(id: string): id is Extract<AgentEngineId, `acp/${string}`> {
  return id.startsWith("acp/");
}

/** Registry key of the ACP agent that replaced a removed native engine id
 *  (same key, so `claude` → `acp/claude`). Mirrors the backend's
 *  `engine::legacy_engine_acp_key`. */
export function legacyNativeEngineAcpKey(id: string): string | null {
  switch (id) {
    case "claude":
    case "cursor":
    case "codebuddy":
    case "codex":
      return id;
    default:
      return null;
  }
}

/** Canonical engine id for anything persisted or received: a removed native
 *  id becomes its ACP agent id, everything else is returned unchanged (the
 *  caller validates). */
export function canonicalEngineId(id: string): string {
  const key = legacyNativeEngineAcpKey(id);
  return key ? acpEngineId(key) : id;
}

/** A model entry returned by the backend's list_models command. */
export interface ModelEntry {
  id: string;
  label: string;
}

/** Engines compiled into the app (not registry-driven): only `builtin`, shown
 *  to the user as "Pixie" (id unchanged — it is in persisted data). */
export const AGENT_ENGINES: { id: AgentEngineId; label: string }[] = [
  { id: "builtin", label: "Pixie" },
];

/** An ACP registry entry — mirrors the Rust `AcpAgentConfig` (snake_case wire
 *  format via serde). Users manage these in Settings → Engines. */
export interface AcpAgentConfig {
  key: string;
  label: string;
  command: string;
  args: string[];
  env: Record<string, string>;
  probe_message: string;
  /** Whether the agent is selectable. `false` is an explicit user disable
   *  (from Settings) that startup auto-enable never overrides. */
  enabled: boolean;
  /** Where the entry came from. Absent on entries persisted before the
   *  field existed; the backend derives it for the status rows. */
  source?: AcpAgentSource;
}

/** Origin of a registry entry — presentation only, every source launches
 *  the same way. `builtin` entries are the agents Pixie ships. */
export type AcpAgentSource = "builtin" | "catalog" | "custom";

/** Engine id for an ACP registry entry. */
export const acpEngineId = (key: string): `acp/${string}` => `acp/${key}`;

/** One entry from the official ACP registry (cdn.agentclientprotocol.com) —
 *  mirrors the Rust `AcpCatalogEntry`. `launchable` = Pixie can run it
 *  directly (npx/uvx); binary distributions require out-of-band install. */
export interface AcpCatalogEntry {
  id: string;
  name: string;
  description: string;
  version: string;
  icon: string;
  command: string;
  args: string[];
  launchable: boolean;
  /** Claude Code — listed first and badged as the recommended install. */
  recommended: boolean;
}

/** Build the full engine list: the builtin engine + every enabled ACP
 *  registry entry, under their display names ([`tidyAgentName`]). Disabled
 *  agents stay out of engine pickers; the Settings editor still lists them so
 *  the owner can re-enable. */
export function allEngines(acpAgents: AcpAgentConfig[]): { id: AgentEngineId; label: string }[] {
  return [
    ...AGENT_ENGINES,
    ...acpAgents
      .filter((a) => a.enabled !== false)
      .map((a) => ({ id: acpEngineId(a.key), label: tidyAgentName(a.label) })),
  ];
}

/** Readiness/auth state of an engine, set by the backend probe. Mirrors the
 *  Rust `AuthState` enum (serde `snake_case`). `unknown` until a probe runs. */
export type AuthState =
  | "unknown"
  | "ready"
  | "not_authenticated"
  | "region_blocked"
  | "error"
  | "no_response";

/** One recorded readiness-probe failure. Persisted so the auto-probe effect can
 *  back off instead of re-running an expensive (billable, up-to-60s) probe on
 *  every launch for an engine that keeps failing. */
export interface EngineProbeFailure {
  /** Epoch milliseconds of the failed probe. */
  at: number;
  /** The auth_state the failed probe concluded with. */
  state: AuthState;
}

/** engine id → last probe failure. Frontend-owned schema; stored opaquely by the
 *  backend so it round-trips untouched through config.json. */
export type EngineProbeFailures = Record<string, EngineProbeFailure>;

export interface EngineStatus {
  id: AgentEngineId;
  display_name: string;
  available: boolean;
  version?: string;
  path?: string;
  error?: string;
  /** Result of the readiness ping probe. Absent on older cached values. */
  auth_state?: AuthState;
  /** Raw engine message for a non-`ready` probe outcome. */
  probe_error?: string | null;
  /** Verbatim probe transcript (stdout + stderr) for the raw-output viewer. */
  probe_raw_output?: string | null;
  /** One-click install command for the engine's CLI, when Pixie knows one
   *  (npm global / vendor installer). Absent for agents installed from their
   *  own docs. */
  install_command?: string;
  /** Command the user authenticates with after install (`engine_login` runs
   *  it detached where it can). */
  login_command?: string;
  /** Claude Code — the recommended agent: listed first and the one the
   *  "nothing installed yet" reminder points to. */
  recommended?: boolean;
  /** Switched off by the owner in Settings (distinct from "not installed"). */
  disabled?: boolean;
  /** `builtin` / `catalog` / `custom` — where the registry entry came from.
   *  Absent for the in-process `builtin` engine. */
  source?: AcpAgentSource;
}

/** Reply of `check_engines_available`: the engine grid plus the engine id the
 *  "no agent CLI installed yet" reminder should point at (null once any
 *  ACP-capable CLI is installed). Decided in the backend. */
export interface EnginesStatus {
  engines: EngineStatus[];
  installReminder: string | null;
}

/** True for engines that run through an agent CLI (`acp/*`). `builtin` is
 *  in-process and never counts as an installed agent. */
export function isCliEngine(id: string): boolean {
  return isAcpEngineId(id);
}

/** Cheap-check state of an engine's CLI, as the install/login hints render it.
 *  `unconfigured` is the in-process engine alone: nothing to install, it only
 *  lacks its API key — so it is never "not installed". */
export type EngineInstallState =
  | "disabled"
  | "not-installed"
  | "unconfigured"
  | "checking"
  | "unchecked"
  | "ready"
  | "needs-login"
  | "error";

/** Classify one engine status for the "is the CLI installed / logged in"
 *  hints. Pure: `knownReady` is the persisted ready memory (`readyEngineIds`
 *  membership) so a cached-ready engine isn't asked to log in again, and
 *  `probing` says a readiness ping is in flight right now. An installed agent
 *  that was never probed is `unchecked` — probes are lazy (at most the
 *  current agent's, or on request), so "unknown" is a resting state, not a
 *  promise that a result is coming; only `probing` renders as "checking". */
export function engineInstallState(
  status: EngineStatus | undefined,
  knownReady: boolean,
  probing = false,
): EngineInstallState {
  if (!status) return "checking";
  if (status.disabled) return "disabled";
  if (!status.available) {
    // Pixie is compiled in: unavailable means "no API key configured", a
    // different state from a CLI that is not on this machine.
    return canonicalEngineId(status.id) === "builtin" ? "unconfigured" : "not-installed";
  }
  switch (status.auth_state ?? "unknown") {
    case "ready":
      return "ready";
    case "not_authenticated":
      return knownReady ? "ready" : "needs-login";
    case "unknown":
      return knownReady ? "ready" : probing ? "checking" : "unchecked";
    // region_blocked / error / no_response: re-login won't help; the row shows
    // the probe error.
    default:
      return knownReady ? "ready" : "error";
  }
}

/** Note the engine picker appends to an agent it lists. `null` = plain.
 *  `needs-config` is Pixie without its API key (still selectable). */
export type EnginePickNote = "not-installed" | "needs-config" | "needs-login" | "disabled" | null;

/** What to mark an installed-or-listed agent with in the picker. An installed
 *  agent is always selectable — readiness is shown, never a gate. Pure. */
export function enginePickNote(
  status: EngineStatus | undefined,
  knownReady: boolean,
): EnginePickNote {
  if (!status) return null;
  if (status.disabled) return "disabled";
  if (!status.available) {
    return canonicalEngineId(status.id) === "builtin" ? "needs-config" : "not-installed";
  }
  if (status.auth_state === "not_authenticated" && !knownReady) return "needs-login";
  return null;
}

export interface SelectableEngine {
  id: AgentEngineId;
  /** Display name (`tidyAgentName` applied — no "CLI"/"ACP" suffix). */
  label: string;
  status: EngineStatus | undefined;
  note: EnginePickNote;
}

/** The engines a conversation can run on right now, in picker order (the
 *  registry order the backend sends): the in-process `builtin` engine, then
 *  every enabled agent whose CLI is installed. Readiness is NOT a filter — an
 *  installed agent is selectable before any probe has run. Pure.
 *
 *  Before the first status grid arrives (`statuses` null) only `builtin` is
 *  known to exist. */
export function selectableEngines(
  allEngines: { id: AgentEngineId; label: string }[],
  statuses: EngineStatus[] | null | undefined,
  knownReady: readonly AgentEngineId[] = [],
): SelectableEngine[] {
  const byId = new Map<string, EngineStatus>((statuses ?? []).map((s) => [s.id, s]));
  const out: SelectableEngine[] = [];
  for (const e of allEngines) {
    const status = byId.get(e.id);
    const selectable = !isCliEngine(e.id) || (!!status && status.available && !status.disabled);
    if (!selectable) continue;
    out.push({
      id: e.id,
      label: tidyAgentName(e.label),
      status,
      note: enginePickNote(status, knownReady.includes(e.id)),
    });
  }
  return out;
}

/** The engine picker's option list: every selectable engine (installed, in
 *  picker order) — and, only when it is the conversation's own agent, one
 *  that is not selectable (e.g. its CLI was removed, or it was switched off in
 *  Settings meanwhile), so the select can show the current choice. Not-
 *  installed agents are otherwise NOT listed: what the owner can use is what
 *  is installed, and "not installed" belongs to the Settings rows and the
 *  reminder row under the composer. Pure. */
export function enginePickerOptions(
  allEngines: { id: AgentEngineId; label: string }[],
  statuses: EngineStatus[] | null | undefined,
  knownReady: readonly AgentEngineId[],
  current: string | undefined,
): SelectableEngine[] {
  const out = selectableEngines(allEngines, statuses, knownReady);
  if (current && !out.some((e) => e.id === current)) {
    const own = allEngines.find((e) => e.id === current);
    if (own) {
      const status = (statuses ?? []).find((s) => s.id === current);
      out.push({
        id: own.id,
        label: tidyAgentName(own.label),
        status,
        note: enginePickNote(status, knownReady.includes(own.id)),
      });
    }
  }
  return out;
}

/** Engine ids selectable right now, from the status grid alone: the in-process
 *  `builtin` engine, then every agent whose CLI is installed and that is not
 *  switched off — in the grid's (registry) order. Pure. */
export function installedEngineIds(
  statuses: EngineStatus[] | null | undefined,
): AgentEngineId[] {
  return [
    "builtin",
    ...(statuses ?? [])
      .filter((s) => isCliEngine(s.id) && s.available && !s.disabled)
      .map((s) => s.id as AgentEngineId),
  ];
}

/** Engine a brand-new conversation starts on: the stored preference when it
 *  is selectable right now, else the first selectable agent in picker order,
 *  else `builtin`. "Installed" is the test, not "probe passed". Pure. */
export function pickDefaultEngine(
  preferred: AgentEngineId,
  selectable: readonly AgentEngineId[],
): AgentEngineId {
  if (selectable.includes(preferred)) return preferred;
  return selectable.find((id) => isCliEngine(id)) ?? "builtin";
}

/** Probe policy. A readiness ping is a real prompt: it costs usage, takes
 *  2–15 s on a healthy agent and holds a CLI process. So the app never probes
 *  on its own except for ONE agent — the one the active conversation runs on —
 *  and only while its readiness is genuinely unknown: an agent remembered as
 *  ready from an earlier session is never re-pinged, and one that recently
 *  failed for a non-login reason is left alone for the backoff period.
 *  Everything else is probed on request (Settings → 检测) or proves itself the
 *  first time a real turn completes. Pure. */
export function shouldAutoProbe(
  status: EngineStatus | undefined,
  knownReady: boolean,
  backedOff: boolean,
): boolean {
  if (!status || !isCliEngine(status.id)) return false;
  if (!status.available || status.disabled) return false;
  if (knownReady || backedOff) return false;
  return (status.auth_state ?? "unknown") === "unknown";
}

export interface ResponseChunk {
  conversation_id: string;
  content: string;
  event_type: string;
}

export interface ResponseDone {
  conversation_id: string;
  full_text: string;
}

export interface ResponseSession {
  conversation_id: string;
  session_id: string;
}

/** The title the agent generated for its own session (`session_info_update`
 *  carrying `title`, e.g. Claude Code's AI-written summary). Adopted for the
 *  conversation unless the user renamed it (`titleSource: "user"`). */
export interface ResponseSessionTitle {
  conversation_id: string;
  title: string;
}

/** A tool call in a replayed turn, in its finished state. */
export interface ReplayedTool {
  id: string;
  name?: string | null;
  input?: string | null;
  result?: string | null;
  is_error: boolean;
}

/** One past turn of the loaded ACP session, as the agent replayed it on
 *  `session/load`. Turns typed in the native CLI terminal exist only there. */
export interface ReplayedTurn {
  user: string;
  assistant: string;
  thinking?: string | null;
  tools: ReplayedTool[];
}

/** Emitted once before the first live turn of a (re)connected ACP session,
 *  carrying the session's whole history. The page appends the turns after the
 *  last one it already shows. */
export interface ResponseHistoryReplay {
  conversation_id: string;
  turns: ReplayedTurn[];
}

export interface ResponseTool {
  conversation_id: string;
  tool_use_id: string;
  kind: "start" | "update" | "result";
  name?: string;
  input?: string;
  content?: string;
  is_error: boolean;
}

export interface ResponseUsage {
  conversation_id: string;
  kind: "turn" | "final";
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_creation_tokens: number;
  /** Context occupancy snapshot ("turn" only; absent on "final" run totals). */
  context_tokens?: number;
  cost_usd?: number;
  duration_ms?: number;
  num_turns?: number;
  model?: string;
  stop_reason?: string;
}

/** ACP ID-addressed compaction lifecycle (`compaction_update`): status
 * transitions and the retained summary on completion. */
export interface ResponseCompactStatus {
  conversation_id: string;
  status: "in_progress" | "completed" | "failed" | "cancelled" | string;
  summary?: string;
  error?: string;
}

/** ACP plan update (complete entry list each time). */
export interface ResponsePlan {
  conversation_id: string;
  entries: { content: string; status: string; priority?: string }[];
}

/** ACP notice. */
export interface ResponseNotice {
  conversation_id: string;
  severity: string;
  title: string;
  description?: string;
}

/** ACP subagent association patch (`subagent_update` on the parent). */
export interface ResponseSubagent {
  conversation_id: string;
  session_id: string;
  title?: string;
  description?: string;
  state?: string;
  state_detail?: string;
}

/** A live event belonging to a child (subagent) session. */
export interface ResponseSubagentActivity {
  conversation_id: string;
  session_id: string;
  kind: "text" | "thinking" | "tool";
  content?: string;
  tool?: ResponseTool;
}

export interface ResponseThinkingText {
  conversation_id: string;
  content: string;
}

export interface ResponseError {
  conversation_id: string;
  error: string;
  /** `"not_installed"` when the backend's own detection says the agent's CLI
   *  is missing and the turn could not start; `agent` then names it (the
   *  registry label) so the message can be localized in the frontend.
   *  `"not_authenticated"` when a turn failed with a login-shaped error. */
  reason?: "not_installed" | "not_authenticated";
  agent?: string;
  install_command?: string;
  /** With `not_authenticated`: the command `engine_login` runs. */
  login_command?: string;
}

/** Permission request from the agent (it wants to run a tool and needs user approval). */
export interface ResponsePermissionRequest {
  conversation_id: string;
  /** Unique ID of the permission request (from the CLI). */
  request_id: string;
  /** Tool name (e.g. "Bash", "Edit", "Write"). */
  tool_name: string;
  /** Tool input as a JSON value. */
  input: unknown;
}

export interface WorkspaceInfo {
  path?: string | null;
  name?: string | null;
}

export interface WorkspaceState {
  id: string;
  path: string;
  name: string;
}

/** Env overrides for the builtin engine — the only engine that never spawns a
 *  child process, so it is the one entry left in the old per-engine config
 *  map. Every CLI agent launches through the ACP registry, whose entries carry
 *  their own launch `env` (Settings → ACP agents → manual launch config). */
export interface BuiltinModelConfig {
  /** Anthropic API key */
  ANTHROPIC_API_KEY?: string;
  /** Custom Anthropic API base URL */
  ANTHROPIC_BASE_URL?: string;
  /** Model override for builtin engine */
  ANTHROPIC_MODEL?: string;
}

export type EngineModelConfigs = BuiltinModelConfig;

export interface FileEntry {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
}

/** An agent skill discovered on disk (user-, project- or plugin-level). Uses the Claude agent skills standard (SKILL.md + frontmatter). */
export interface SkillEntry {
  name: string;
  description: string;
  source: "user" | "project" | "plugin";
  /** Text inserted into the input when picked, e.g. "/skill-name ". */
  invocation: string;
}

/** A configured plugin marketplace (Claude agent standard; `claude plugin marketplace list --json`). */
export interface MarketplaceInfo {
  name: string;
  source: string;
  repo: string;
  installLocation: string;
}

/** A plugin entry from `claude plugin list --json --available`. Fields beyond
 *  name/pluginId/marketplaceName/description are optional for resilience. */
export interface PluginInfo {
  pluginId: string;
  name: string;
  description: string;
  marketplaceName: string;
  version?: string;
  source?: string;
  installCount?: number;
}

export interface PluginCatalog {
  installed: PluginInfo[];
  available: PluginInfo[];
}

export type PixieApplicationSourceType = "github" | "local" | "local-link";

export interface PixieApplicationSource {
  type: PixieApplicationSourceType;
  url?: string;
  path?: string;
  branch?: string;
  commit?: string;
  linked?: boolean;
}

export interface PixieApplicationField {
  id: string;
  label?: string;
  type: string;
  required?: boolean;
  default?: unknown;
  options?: string[];
  schema?: string;
  path?: string;
  preview?: boolean;
  description?: string;
}

export interface PixieApplicationTemplateRef {
  id: string;
  version?: string;
}

export interface PixieApplicationAction {
  id: string;
  label?: string;
  description?: string;
  inputs?: string[];
  outputs?: string[];
  mode?: "agent" | "workflow" | "ui" | "tool" | string;
  workflow?: string;
}

export interface PixieApplicationManifest {
  schemaVersion?: string;
  id: string;
  name: string;
  version?: string;
  description?: string;
  author?: {
    name?: string;
    url?: string;
  };
  template?: PixieApplicationTemplateRef;
  entry: string;
  agent?: string;
  permissions?: string[];
  inputs?: PixieApplicationField[];
  outputs?: PixieApplicationField[];
  actions?: PixieApplicationAction[];
}

export interface PixieApplicationEntry {
  id: string;
  name: string;
  version?: string;
  description?: string;
  author?: PixieApplicationManifest["author"];
  template?: PixieApplicationTemplateRef;
  entry: string;
  agent?: string;
  permissions: string[];
  inputs: PixieApplicationField[];
  outputs: PixieApplicationField[];
  actions: PixieApplicationAction[];
  source: PixieApplicationSource;
  installPath: string;
  dataPath: string;
  installedAt: string;
}

export interface PixieApplicationRunRecord {
  id: string;
  appId: string;
  appName: string;
  appVersion?: string;
  sourceCommit?: string;
  actionId: string;
  engine: AgentEngineId | string;
  model?: string;
  inputs: Record<string, unknown>;
  outputs: Record<string, unknown>;
  rawResult: string;
  status: "ok" | "error" | "output_contract_failed" | "completed_with_parse_warning" | string;
  error?: string;
  startedAt: string;
  finishedAt: string;
}

/** A preview-open request (what callers pass to the handler). */
export type PreviewRequest =
  | { kind: "file"; path: string }
  | { kind: "url"; url: string };

/** PreviewRequest plus a nonce so the panel can re-open the same target. */
export type PreviewTarget = PreviewRequest & { nonce: number };

// ---------------------------------------------------------------------------
// Scheduled tasks
// ---------------------------------------------------------------------------

/** A schedule preset. `type` discriminant matches the Rust `#[serde(tag="type")]` enum.
 * Fields are authored in the user's LOCAL time. */
export type ScheduleSpec =
  | { type: "daily_time"; hour: number; minute: number }
  | { type: "every_n_minutes"; minutes: number }
  | { type: "every_n_hours"; hours: number }
  | { type: "weekdays_time"; hour: number; minute: number };

export interface ScheduledTask {
  id: string;
  name: string;
  /** Workspace folder path (= WorkspaceState.id/path). Used as the agent CWD. */
  workspace: string;
  prompt: string;
  schedule: ScheduleSpec;
  enabled: boolean;
  /** Engine to use for this task. Defaults to 'builtin'. May hold a removed
   *  native id in older data; mapped to the ACP agent on read. */
  engine: AgentEngineId | string;
  /** Model override for the engine. null/undefined = the engine's default. */
  model?: string | null;
  /** ISO-8601 (UTC) of the next pending fire, or null when disabled. */
  next_run: string | null;
  /** ISO-8601 (UTC) of the last fire. */
  last_run: string | null;
}

/** A completed (or failed) scheduled-task execution record. */
export interface TaskRunRecord {
  id: string;
  task_id: string;
  task_name: string;
  workspace: string;
  prompt: string;
  result: string;
  status: "ok" | "error";
  /** Why the run failed. Absent on successful runs and on records written
   *  before the backend started recording it. */
  error?: string | null;
  started_at: string;
  finished_at: string;
}

/** A cron job an agent CLI (e.g. Claude Code's CronCreate) wrote into a
 *  workspace's own `.claude/scheduled_tasks.json`. Pixie does NOT run these —
 *  the agent runtime that wrote them does — they are surfaced read-only in the
 *  Scheduled Tasks panel so agent-created jobs stay visible. */
export interface AgentCronTask {
  id: string;
  /** Raw 5-field cron expression, e.g. "3 9 * * *". */
  cron: string;
  prompt: string;
  /** Milliseconds since the epoch (the agent CLI's own createdAt). */
  created_at_ms?: number;
  recurring: boolean;
  /** Workspace the job was found in. */
  workspace: string;
}

// ---------------------------------------------------------------------------
// Bots
// ---------------------------------------------------------------------------

/** Tone presets a digital human can speak in. Ids only — the label and the
 *  rule each one adds to the prompt live in i18n (`humans.tones.<id>`). */
export type BotTone = "professional" | "warm" | "concise" | "humorous" | "patient";

/** Every tone preset, in picker order. */
export const BOT_TONES: readonly BotTone[] = [
  "professional",
  "warm",
  "concise",
  "humorous",
  "patient",
];

/** True for a value that names a tone preset this build knows (anything else
 *  read from disk — a newer build's id, a typo — is treated as "no tone"). */
export function isBotTone(v: unknown): v is BotTone {
  return typeof v === "string" && (BOT_TONES as readonly string[]).includes(v);
}

/** A digital human: a named, personified agent you chat with — identity plus
 *  an engine and a workspace. SEPARATE from ScheduledTask (a timed one-shot
 *  job with no identity): digital humans are conversational entities, tasks
 *  are scheduled work. The persona reaches the engine on the first turn of
 *  each fresh session (builtin: system prompt; ACP: first-prompt prefix).
 *  Stored as `Bot` in `bots.json`; every field after `created_at` is optional
 *  and absent from files written before it existed. */
export interface Bot {
  id: string;
  name: string;
  /** Avatar emoji (or a short glyph) shown in the sidebar, cards and chat.
   *  Null/absent renders as an initial-letter avatar. */
  avatar?: string | null;
  /** Persona text — who this digital human is and how it replies. Composed
   *  with the tone rule into the prompt (`botPrompt` in lib/humans). */
  persona: string;
  /** Workspace folder path (= WorkspaceState.id/path). Agent CWD. */
  workspace: string;
  /** Engine to use. Defaults to 'builtin'. May hold a removed native id in
   *  older data; mapped to the ACP agent on read. */
  engine: AgentEngineId | string;
  /** ISO-8601 (UTC) creation timestamp. */
  created_at: string;
  /** Opening line shown while a conversation with this digital human is
   *  still empty. Display only — never sent to the model. */
  greeting?: string | null;
  /** Up to three suggested opening questions; clicking one sends it. */
  starters?: string[] | null;
  /** Tone preset id (see `BotTone`), or null for the model's own voice. */
  tone?: BotTone | null;
}

// ---------------------------------------------------------------------------
// Loop tasks
// ---------------------------------------------------------------------------

/** An exit condition for a loop task. The loop terminates when ANY condition is met. */
export type LoopExitCondition =
  | { type: "max_iterations"; max: number }
  | { type: "no_error_pattern"; pattern: string }
  | { type: "success_pattern"; pattern: string }
  | { type: "output_unchanged"; streak: number }
  | { type: "manual_only" };

/** Current lifecycle state of a loop task. */
export type LoopTaskStatus = "idle" | "running" | "paused" | "completed" | "aborted" | "error";

/** A loop task: an iterative agent cycle that feeds each iteration's result
 *  back as context for the next one, until an exit condition is satisfied. */
export interface LoopTask {
  id: string;
  name: string;
  workspace: string;
  /** May hold a removed native id in older data; mapped to the ACP agent on read. */
  engine: AgentEngineId | string;
  /** Prompt for the first iteration. */
  initial_prompt: string;
  /** Template for subsequent iterations. `{{previous_result}}` is replaced
   *  with the last iteration's output. */
  result_template: string;
  /** Exit conditions — loop stops when ANY one is satisfied. */
  exit_conditions: LoopExitCondition[];
  /** Iterations completed so far (0 = not started). */
  iteration: number;
  status: LoopTaskStatus;
  /** Raw output of the most recent iteration. */
  last_result: string | null;
  /** Consecutive unchanged outputs for output_unchanged convergence tracking. */
  unchanged_streak: number;
  /** Optional schedule for automatic triggering. */
  schedule?: ScheduleSpec | null;
  next_run: string | null;
  last_run: string | null;
  enabled: boolean;
  created_at: string;
  /** Human-readable reason explaining why the loop was aborted or completed.
   *  For aborted: describes who stopped it (user/system) and why.
   *  For completed: describes which exit condition was satisfied. */
  completion_reason: string | null;
  /** Summary of changes made during the loop (extracted from tool use events).
   *  Populated when the loop completes successfully. */
  changes_summary: string | null;
}

/** Record of a single iteration within a loop cycle. */
export interface LoopIterationRecord {
  id: string;
  loop_task_id: string;
  iteration: number;
  /** The actual prompt sent (after template substitution). */
  prompt: string;
  result: string;
  status: "ok" | "error";
  started_at: string;
  finished_at: string;
  /** Whether any exit condition was satisfied after this iteration. */
  exit_met: boolean;
  /** Snapshot of PROGRESS.md from the workspace (if it exists). */
  progress_snapshot?: string | null;
}

export type DiffLineType = "context" | "add" | "delete";

export interface DiffLine {
  type: DiffLineType;
  /** Line content with the leading +/-/space prefix already stripped. */
  text: string;
  /** 1-based line number in the NEW file (undefined on pure deletions). */
  newNumber?: number;
  /** 1-based line number in the OLD file (undefined on pure additions). */
  oldNumber?: number;
  /** True when the original line had no trailing newline ("\ No newline..."). */
  noNewline?: boolean;
}

export interface DiffHunk {
  /** Header, e.g. "@@ -10,5 +10,7 @@". */
  header: string;
  lines: DiffLine[];
}

export type DiffFileStatus = "added" | "modified" | "deleted" | "renamed";

export interface DiffFile {
  /** Display path (the new path, or the old path for deletions). */
  path: string;
  /** Previous path when the file was renamed/moved. */
  oldPath?: string;
  status: DiffFileStatus;
  /** True for binary changes (no textual hunks). */
  binary: boolean;
  hunks: DiffHunk[];
  /** Added line count across all hunks. */
  additions: number;
  /** Removed line count across all hunks. */
  deletions: number;
}

export interface ParsedDiff {
  files: DiffFile[];
  /** True when no `diff --git` blocks could be parsed. */
  empty: boolean;
}

/** Render mode for the diff viewer. */
export type DiffViewMode = "unified" | "split";

/** BM25 search result from the knowledge base. */
export interface KbSearchResult {
  title: string;
  conversation_id: string;
  path: string;
  snippet: string;
  tags: string[];
  created: string;
  score: number;
}

/** Statistics about the search index. */
export interface SearchIndexStats {
  doc_count: number;
  term_count: number;
}
