// Disk-backed persistence for Pixie: chat history (history.jsonl, one
// conversation per line) and app config (config.json). Both files live in the
// app data dir and are written by Rust commands; this module is the frontend's
// single source of truth for what gets written.
//
// Why a module singleton + coalesced writers:
//  - Both App.tsx and useChat.ts mutate config (different fields). updateConfig
//    MERGES into one in-memory object, so two writers in the same tick never
//    clobber each other.
//  - The flush re-reads the live state at drain time (not a snapshot queued
//    earlier), so an update landing between queue and flush is never lost.
//  - Only one invoke is ever in flight per file; the drain loop guarantees the
//    NEWEST snapshot is written last, closing the out-of-order-completion race
//    where an older save resolves after a newer one.

import { invoke } from "@tauri-apps/api/core";
import type {
  AgentEngineId,
  AuthState,
  Conversation,
  EngineModelConfigs,
  EngineProbeFailures,
  WorkspaceState,
} from "../types";
import { canonicalEngineId, isAcpEngineId, legacyNativeEngineAcpKey } from "../types";
import { DEFAULT_SHORTCUTS, normalizeShortcuts, type ShortcutsConfig } from "./shortcuts";

export type AppTheme = "dark" | "light" | "cyber-teal" | "paper-mint";
export const UI_SCALE_OPTIONS = [0.9, 1, 1.1, 1.25] as const;
export type UiScale = (typeof UI_SCALE_OPTIONS)[number];

export interface AppConfig {
  theme: AppTheme;
  uiScale: UiScale;
  systemPrompt: string;
  /** Rich-rendering contract: when on, Pixie appends a fixed output contract
   *  to every interactive prompt so agents emit `pixie-html` blocks for
   *  data-heavy answers; MessageBubble renders those as sandboxed cards
   *  (RichCard). Default true — mirrors AppConfig::rich_render in lib.rs. */
  richRender: boolean;
  defaultEngine: AgentEngineId;
  engineModelConfigs: EngineModelConfigs;
  workspaces: WorkspaceState[];
  activeWorkspaceId: string | null;
  /** Engine ids that have passed a readiness probe before, so returning users
   *  skip a billable ping on launch. Cleared for an engine when a probe fails. */
  knownReadyEngines: AgentEngineId[];
  /** engine id → last readiness-probe failure, so the auto-probe effect backs
   *  off instead of re-running an expensive probe for a persistently failing
   *  engine on every launch. Cleared for an engine when a probe succeeds. */
  engineProbeFailures: EngineProbeFailures;
  /** Path to the Obsidian vault directory. If null, conversation summaries are skipped. */
  vaultPath: string | null;
  /** User-customizable keyboard shortcuts (action id → combo string).
 *  Always complete: invalid/missing entries fall back to DEFAULT_SHORTCUTS. */
  keyboardShortcuts: ShortcutsConfig;
  /** 远程办公设置（config.json `remote_office` blob 的类型化子集）。
   *  cloudEnabled=false = 显式关掉公网信令（只挂局域网）；cloudUrl 是自建站点覆盖。 */
  remoteOffice: RemoteOfficePrefs;
}

export interface RemoteOfficePrefs {
  /** 公网信令开关。缺省开（通用连接）；关 = 只有同一局域网的设备能连。 */
  cloudEnabled: boolean;
  /** 自建信令站点（自托管时覆盖默认 https://p2ps.1forgen.site；空 = 默认）。 */
  cloudUrl: string;
}

export interface HistoryEntry {
  workspaceId: string;
  conversation: Conversation;
}

const EMPTY_CONFIG: AppConfig = {
  theme: "cyber-teal",
  uiScale: 1,
  systemPrompt: "",
  richRender: true,
  defaultEngine: "builtin",
  engineModelConfigs: {},
  workspaces: [],
  activeWorkspaceId: null,
  knownReadyEngines: ["builtin"],
  engineProbeFailures: {},
  vaultPath: null,
  keyboardShortcuts: { ...DEFAULT_SHORTCUTS },
  remoteOffice: { cloudEnabled: true, cloudUrl: "" },
};

let config: AppConfig = EMPTY_CONFIG;
let history: HistoryEntry[] = [];
let bootstrapped = false;

const LEGACY_KEYS = [
  "pixie-data",
  "pixie-theme",
  "pixie-system-prompt",
  "pixie-engine-model-configs",
  "pixie-default-engine",
  "pixie-model-config",
] as const;

// ---------------------------------------------------------------------------
// Coalesced, serialized writer (one in flight; newest wins)
// ---------------------------------------------------------------------------

export function makeWriter(save: () => Promise<void>, delayMs: number): () => void {
  let dirty = false;
  let running = false;
  // Consecutive failed flushes; drives the retry backoff.
  let failures = 0;
  let timer: ReturnType<typeof setTimeout> | null = null;

  async function flush(): Promise<void> {
    running = true;
    try {
      // Re-reads live module state inside `save()`. Drains until no new writes
      // arrive during the await, so the last snapshot written is the latest.
      while (dirty) {
        dirty = false;
        await save();
        failures = 0;
      }
    } catch (e) {
      // The write failed. Put the change back (the save re-reads live state, so
      // the retry carries everything that is still unsaved) and retry with
      // backoff: one failed write must never be dropped silently.
      dirty = true;
      failures += 1;
      console.error("[storage] save failed; will retry", e);
    } finally {
      running = false;
      if (dirty) {
        // A write arrived during the final await (or the flush failed) —
        // re-arm instead of dropping it. A failing write backs off so a
        // persistent error is not hammered.
        const delay = failures > 0 ? Math.min(delayMs * 4 ** failures, 30_000) : delayMs;
        timer = setTimeout(() => {
          timer = null;
          void flush();
        }, delay);
      }
    }
  }

  return function markDirty(): void {
    dirty = true;
    if (running) return; // the drain loop will pick this up
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => {
      timer = null;
      void flush();
    }, delayMs);
  };
}

const markConfigDirty = makeWriter(
  () => invoke("save_app_config", { config: configToWire(config) }),
  300,
);

// ---------------------------------------------------------------------------
// Incremental history persistence
// ---------------------------------------------------------------------------
// `history.jsonl` is an append-only log (upserts + tombstones). Rewriting the
// whole file on every change is O(total history) and history grows without
// bound over time — once there are hundreds of multi-MB conversations, every
// turn becomes an 80MB+ JSON re-serialization + disk rewrite (main-thread UI
// stalls + high CPU). Instead we diff the live state against the last-saved
// snapshot and send only the conversations that CHANGED; the backend replays
// and compacts the log on load.
//
// Reference equality is the dirty check: `useChat` updates conversations
// immutably, so an unchanged conversation keeps its object identity across
// saves and is skipped without re-serializing it.
let lastSavedHistory: Map<string, { conversation: Conversation; workspaceId: string }> | null =
  null;

interface HistoryPatchDiff {
  upserts: HistoryWire[];
  removeIds: string[];
  nextBaseline: Map<string, { conversation: Conversation; workspaceId: string }>;
}

function computeHistoryPatch(entries: HistoryEntry[]): HistoryPatchDiff {
  const nextBaseline = new Map<
    string,
    { conversation: Conversation; workspaceId: string }
  >();
  const upserts: HistoryWire[] = [];
  for (const e of entries) {
    nextBaseline.set(e.conversation.id, {
      conversation: e.conversation,
      workspaceId: e.workspaceId,
    });
    if (!lastSavedHistory) continue; // first flush only establishes the baseline
    const prev = lastSavedHistory.get(e.conversation.id);
    if (
      !prev ||
      prev.conversation !== e.conversation ||
      prev.workspaceId !== e.workspaceId
    ) {
      upserts.push({ workspace_id: e.workspaceId, conversation: e.conversation });
    }
  }
  const removeIds: string[] = [];
  if (lastSavedHistory) {
    for (const id of lastSavedHistory.keys()) {
      if (!nextBaseline.has(id)) removeIds.push(id);
    }
  }
  return { upserts, removeIds, nextBaseline };
}

/**
 * Arguments for the `save_history_patch` Tauri command. Tauri keys command
 * arguments by the Rust parameter names, and the command takes ONE parameter
 * (`patch: HistoryPatch`) whose fields are plain serde (snake_case): so the
 * shape is `{ patch: { upserts, remove_ids } }`. Sending `upserts`/`removeIds`
 * at the top level is rejected ("missing required key `patch`") and nothing is
 * written.
 */
export function historyPatchArgs(upserts: HistoryWire[], removeIds: string[]): {
  patch: { upserts: HistoryWire[]; remove_ids: string[] };
} {
  return { patch: { upserts, remove_ids: removeIds } };
}

const markHistoryDirty = makeWriter(
  async () => {
    const { upserts, removeIds, nextBaseline } = computeHistoryPatch(history);
    if (upserts.length === 0 && removeIds.length === 0) {
      // Nothing changed (or this is the first flush, which only records the
      // baseline so later saves are truly incremental).
      lastSavedHistory = nextBaseline;
      return;
    }
    await invoke("save_history_patch", historyPatchArgs(upserts, removeIds));
    // Only a confirmed write advances the baseline: if the invoke rejects, the
    // next flush diffs against the old baseline and resends these entries.
    lastSavedHistory = nextBaseline;
  },
  50,
);

// ---------------------------------------------------------------------------
// Wire (Rust serde snake_case) <-> internal (camelCase)
// ---------------------------------------------------------------------------

interface ConfigWire {
  theme?: string | null;
  ui_scale?: number | null;
  system_prompt?: string | null;
  rich_render?: boolean | null;
  default_engine?: string | null;
  engine_model_configs?: unknown;
  workspaces?: unknown;
  active_workspace_id?: string | null;
  known_ready_engines?: unknown;
  engine_probe_failures?: unknown;
  vault_path?: string | null;
  keyboard_shortcuts?: unknown;
  remote_office?: unknown;
}

/** True for an engine id this build runs: `builtin` or an ACP agent. Removed
 *  native ids (claude/cursor/codebuddy/codex) are not valid — callers map them
 *  to their ACP agent first (`canonicalEngineId`). */
function isValidEngine(v: unknown): v is AgentEngineId {
  return v === "builtin" || (typeof v === "string" && isAcpEngineId(v));
}

/** Engine id from persisted data, mapped to what this build runs. A removed
 *  native id becomes its ACP agent id; unknown values fall back to `builtin`
 *  (a scalar choice such as `default_engine` must name SOME engine). */
function persistedEngineId(raw: unknown): AgentEngineId {
  if (typeof raw !== "string") return "builtin";
  const canonical = canonicalEngineId(raw);
  return isValidEngine(canonical) ? canonical : "builtin";
}

/** Coerce a persisted LIST of engine ids (`known_ready_engines`), mapping
 *  removed native ids onto their ACP agents. Unlike `persistedEngineId`, an
 *  unknown id is dropped, not coerced to `builtin` — a garbage id in a list
 *  of "previously ready" engines must not mark the builtin engine as ready. */
function coerceEngineIds(raw: unknown): AgentEngineId[] {
  if (!Array.isArray(raw)) return [];
  const out = new Set<AgentEngineId>();
  for (const v of raw) {
    const canonical = typeof v === "string" ? canonicalEngineId(v) : null;
    if (canonical !== null && isValidEngine(canonical)) out.add(canonical);
  }
  return [...out];
}

/** Map a conversation's engine off a removed native id (claude → acp/claude).
 *  Returns the same object when nothing changes — the incremental history
 *  writer uses reference equality to detect dirty conversations. A missing
 *  engine is left as-is: useChat normalises that to `builtin`. */
function withCanonicalConversationEngine(conv: Conversation): Conversation {
  if (typeof conv.engine !== "string" || !legacyNativeEngineAcpKey(conv.engine)) {
    return conv;
  }
  return { ...conv, engine: canonicalEngineId(conv.engine) as AgentEngineId };
}

function isValidTheme(v: unknown): v is AppTheme {
  return v === "dark" || v === "light" || v === "cyber-teal" || v === "paper-mint";
}

function isValidUiScale(v: unknown): v is UiScale {
  return typeof v === "number" && UI_SCALE_OPTIONS.some((option) => option === v);
}

const VALID_AUTH_STATES = new Set([
  "unknown",
  "ready",
  "not_authenticated",
  "region_blocked",
  "error",
  "no_response",
]);

/** Coerce a persisted `engine_probe_failures` blob into a valid record, dropping
 *  malformed entries (wrong shape, unknown engine id, unknown state) so a bad
 *  value can never wedge the auto-probe backoff. */
function coerceEngineProbeFailures(raw: unknown): EngineProbeFailures {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return {};
  const out: EngineProbeFailures = {};
  for (const [rawId, v] of Object.entries(raw as Record<string, unknown>)) {
    // Removed native ids map onto their ACP agent so the backoff survives.
    const id = canonicalEngineId(rawId);
    if (!isValidEngine(id)) continue;
    if (!v || typeof v !== "object" || Array.isArray(v)) continue;
    const rec = v as { at?: unknown; state?: unknown };
    if (typeof rec.at !== "number" || typeof rec.state !== "string") continue;
    if (!VALID_AUTH_STATES.has(rec.state)) continue;
    out[id] = { at: rec.at, state: rec.state as AuthState };
  }
  return out;
}

/** Persisted shape of `engine_model_configs`: `{ builtin: {…env}, <other engine>: {…} }`.
 *  Only the builtin entry is read by the frontend. Every other key is kept
 *  aside verbatim (`legacyEngineConfigs`) and written back: the backend's
 *  startup migration moves them onto the matching ACP registry entry, which
 *  may not have happened yet (a registry blob it could not read) or may run
 *  on the NEXT launch (first run after the localStorage era). Dropping them
 *  here would take an API key with them. */
let legacyEngineConfigs: Record<string, unknown> = {};

function splitEngineModelConfigs(raw: unknown): {
  builtin: EngineModelConfigs;
  legacy: Record<string, unknown>;
} {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return { builtin: {}, legacy: {} };
  }
  const { builtin, ...legacy } = raw as Record<string, unknown>;
  const own =
    builtin && typeof builtin === "object" && !Array.isArray(builtin)
      ? (builtin as EngineModelConfigs)
      : {};
  return { builtin: { ...own }, legacy };
}

/** Env overrides the frontend renders: the builtin engine's only. */
function coerceEngineModelConfigs(raw: unknown): EngineModelConfigs {
  return splitEngineModelConfigs(raw).builtin;
}

function coerceWorkspaces(raw: unknown): WorkspaceState[] {
  if (!Array.isArray(raw)) return [];
  const seen = new Set<string>();
  const out: WorkspaceState[] = [];
  for (const w of raw) {
    if (!w || typeof w !== "object") continue;
    const path = (w as { path?: unknown }).path;
    if (typeof path !== "string" || seen.has(path)) continue;
    seen.add(path);
    const nameRaw = (w as { name?: unknown }).name;
    const segment = path.split("/").pop();
    const name = typeof nameRaw === "string" && nameRaw ? nameRaw : segment || path;
    out.push({ id: path, path, name });
  }
  return out;
}

function wireToConfig(w: ConfigWire | null): AppConfig {
  if (!w) return { ...EMPTY_CONFIG, remoteOffice: { ...EMPTY_CONFIG.remoteOffice } };
  return {
    theme: isValidTheme(w.theme) ? w.theme : EMPTY_CONFIG.theme,
    uiScale: isValidUiScale(w.ui_scale) ? w.ui_scale : EMPTY_CONFIG.uiScale,
    systemPrompt: typeof w.system_prompt === "string" ? w.system_prompt : "",
    // Absent field (config.json from an older build) means the default: on.
    richRender: w.rich_render !== false,
    defaultEngine: persistedEngineId(w.default_engine),
    engineModelConfigs: coerceEngineModelConfigs(w.engine_model_configs),
    workspaces: coerceWorkspaces(w.workspaces),
    activeWorkspaceId:
      typeof w.active_workspace_id === "string" ? w.active_workspace_id : null,
    knownReadyEngines: coerceEngineIds(w.known_ready_engines),
    engineProbeFailures: coerceEngineProbeFailures(w.engine_probe_failures),
    vaultPath: typeof w.vault_path === "string" ? w.vault_path : null,
    keyboardShortcuts: normalizeShortcuts(w.keyboard_shortcuts),
    remoteOffice: remoteOfficeFromWire(w.remote_office),
  };
}

/** The `remote_office` blob is backend-owned (read opaquely by the Rust side:
 *  turn_url / signal_key …). The frontend only claims two keys — everything
 *  else must survive our wholesale rewrite of the blob, so unknown fields are
 *  captured here on load and merged back on save. */
let remoteOfficeExtra: Record<string, unknown> = {};

function remoteOfficeFromWire(raw: unknown): RemoteOfficePrefs {
  if (raw && typeof raw === "object" && !Array.isArray(raw)) {
    const o = raw as Record<string, unknown>;
    const extra: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(o)) {
      if (k !== "cloud_enabled" && k !== "cloud_url") extra[k] = v;
    }
    remoteOfficeExtra = extra;
    return {
      // Absent field (older build / hand-written config) means on.
      cloudEnabled: o.cloud_enabled !== false,
      cloudUrl: typeof o.cloud_url === "string" ? o.cloud_url : "",
    };
  }
  remoteOfficeExtra = {};
  return { ...EMPTY_CONFIG.remoteOffice };
}

function configToWire(c: AppConfig): ConfigWire {
  return {
    theme: c.theme,
    ui_scale: c.uiScale,
    system_prompt: c.systemPrompt,
    rich_render: c.richRender,
    default_engine: c.defaultEngine,
    // Nested by engine id — the shape both readers expect (`r.builtin` here,
    // `engine_model_configs.builtin` / `.<legacy id>` in the backend's
    // startup migration). Non-builtin keys are the preserved legacy entries.
    engine_model_configs: {
      ...legacyEngineConfigs,
      builtin: c.engineModelConfigs,
    },
    workspaces: c.workspaces,
    active_workspace_id: c.activeWorkspaceId,
    known_ready_engines: c.knownReadyEngines,
    engine_probe_failures: c.engineProbeFailures,
    vault_path: c.vaultPath,
    keyboard_shortcuts: c.keyboardShortcuts,
    remote_office: {
      ...remoteOfficeExtra,
      cloud_enabled: c.remoteOffice.cloudEnabled,
      cloud_url: c.remoteOffice.cloudUrl,
    },
  };
}

interface HistoryWire {
  workspace_id: string;
  conversation: Conversation;
}

function historyToWire(entries: HistoryEntry[]): HistoryWire[] {
  return entries.map((e) => ({ workspace_id: e.workspaceId, conversation: e.conversation }));
}

// ---------------------------------------------------------------------------
// One-shot migration from localStorage (this origin only)
// ---------------------------------------------------------------------------

interface LegacyAppData {
  workspaces?: { id?: string; path?: string; name?: string }[];
  activeWorkspaceId?: string | null;
  conversations?: Record<string, Conversation[]>;
}

function migrateFromLocalStorage(): { config: AppConfig; history: HistoryEntry[] } | null {
  const raw = localStorage.getItem("pixie-data");
  if (!raw) return null;
  let data: LegacyAppData;
  try {
    data = JSON.parse(raw) as LegacyAppData;
  } catch {
    return null;
  }

  const workspaces: WorkspaceState[] = [];
  const seen = new Set<string>();
  for (const w of data.workspaces ?? []) {
    const path = w.path ?? w.id;
    if (!path || seen.has(path)) continue;
    seen.add(path);
    workspaces.push({
      id: path,
      path,
      name: w.name ?? path.split("/").pop() ?? path,
    });
  }

  // Flatten conversations, keyed by workspace path (preferring path keys, then
  // falling back to legacy id keys whose workspace we map to its path).
  const history: HistoryEntry[] = [];
  const conversations = data.conversations ?? {};
  const keyToPath = new Map<string, string>();
  for (const w of workspaces) {
    keyToPath.set(w.id, w.path);
    keyToPath.set(w.path, w.path);
  }
  for (const [key, convs] of Object.entries(conversations)) {
    const wsPath = keyToPath.get(key) ?? key;
    if (!Array.isArray(convs)) continue;
    for (const conv of convs) {
      if (!conv || typeof conv !== "object" || !conv.id) continue;
      history.push({
        workspaceId: wsPath,
        conversation: { ...conv, engine: persistedEngineId(conv.engine) },
      });
    }
  }

  // Engine model configs: the builtin slice is rendered by Settings; every
  // other engine's values (per-engine localStorage blobs from before CLI
  // agents took env from their ACP registry entry) are preserved in
  // `legacyEngineConfigs` and written to config.json with the first save, so
  // the backend's startup migration can move them onto the registry on the
  // NEXT launch. Collapsing them here would drop their API keys.
  let engineModelConfigs = EMPTY_CONFIG.engineModelConfigs;
  try {
    const multi = localStorage.getItem("pixie-engine-model-configs");
    if (multi) {
      const split = splitEngineModelConfigs(JSON.parse(multi));
      engineModelConfigs = split.builtin;
      legacyEngineConfigs = split.legacy;
    } else {
      const legacy = localStorage.getItem("pixie-model-config");
      if (legacy) {
        const parsed = JSON.parse(legacy) as Record<string, unknown>;
        engineModelConfigs = {
          ANTHROPIC_API_KEY:
            typeof parsed.ANTHROPIC_API_KEY === "string" ? parsed.ANTHROPIC_API_KEY : undefined,
          ANTHROPIC_BASE_URL:
            typeof parsed.ANTHROPIC_BASE_URL === "string" ? parsed.ANTHROPIC_BASE_URL : undefined,
          ANTHROPIC_MODEL:
            typeof parsed.ANTHROPIC_MODEL === "string" ? parsed.ANTHROPIC_MODEL : undefined,
        };
      }
    }
  } catch {
    /* keep defaults */
  }

  const storedEngine = localStorage.getItem("pixie-default-engine");
  const config: AppConfig = {
    theme: isValidTheme(localStorage.getItem("pixie-theme")) ? localStorage.getItem("pixie-theme") as AppTheme : EMPTY_CONFIG.theme,
    uiScale: EMPTY_CONFIG.uiScale,
    systemPrompt: localStorage.getItem("pixie-system-prompt") ?? "",
    richRender: true,
    defaultEngine: persistedEngineId(storedEngine),
    engineModelConfigs,
    workspaces,
    activeWorkspaceId: typeof data.activeWorkspaceId === "string" ? data.activeWorkspaceId : null,
    knownReadyEngines: [],
    engineProbeFailures: {},
    vaultPath: null,
    keyboardShortcuts: { ...DEFAULT_SHORTCUTS },
    remoteOffice: { ...EMPTY_CONFIG.remoteOffice },
  };

  return { config, history };
}

function clearLegacyKeys(): void {
  for (const key of LEGACY_KEYS) localStorage.removeItem(key);
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/** Load config + history from disk, migrating from localStorage on first run.
 *  Must resolve before any React state is seeded from getConfig()/getHistory(). */
export async function bootstrap(): Promise<void> {
  if (bootstrapped) return;

  const [loadedConfig, loadedHistory] = await Promise.all([
    invoke<ConfigWire | null>("load_app_config"),
    invoke<HistoryWire[]>("load_history"),
  ]);

  const hasFiles = loadedConfig !== null || loadedHistory.length > 0;

  if (!hasFiles) {
    // No disk state yet — try a one-shot migration from this origin's localStorage.
    const migrated = migrateFromLocalStorage();
    if (migrated) {
      config = migrated.config;
      history = migrated.history;
      try {
        // Bypass the debounce: persist now and confirm before we trust the files.
        await invoke("save_app_config", { config: configToWire(config) });
        await invoke("save_history", { entries: historyToWire(history) });
        // Defer clearing the legacy keys one launch — only clear once the files
        // are confirmed loadable, so a failed write never leaves us with nothing.
        localStorage.setItem("pixie-migrated", "1");
      } catch (e) {
        console.error("[storage] migration write failed; keeping localStorage", e);
      }
    } else {
      config = { ...EMPTY_CONFIG };
      history = [];
    }
  } else {
    config = wireToConfig(loadedConfig);
    // Non-builtin entries the backend migration has not drained yet (it skips
    // a registry blob it cannot read) ride along untouched on every save.
    legacyEngineConfigs = splitEngineModelConfigs(loadedConfig?.engine_model_configs).legacy;
    // Removed native engine ids map onto their ACP agents (claude → acp/claude)
    // so old conversations keep opening; the rewrite is persisted on the next
    // history save. Nothing is dropped.
    history = loadedHistory.map((e) => ({
      workspaceId: e.workspace_id,
      conversation: withCanonicalConversationEngine(e.conversation),
    }));
    // Files loaded cleanly — if a prior launch migrated, it's now safe to drop localStorage.
    if (localStorage.getItem("pixie-migrated") === "1") {
      clearLegacyKeys();
      localStorage.removeItem("pixie-migrated");
    }
  }

  // Seed the incremental-history baseline from what's on disk so the first
  // save doesn't rewrite the whole file — and so changes made immediately
  // after launch are still detected as dirty.
  lastSavedHistory = new Map(
    history.map((e) => [
      e.conversation.id,
      { conversation: e.conversation, workspaceId: e.workspaceId },
    ]),
  );

  bootstrapped = true;
}

/** Synchronous read of the current config. Only valid after bootstrap(). */
export function getConfig(): AppConfig {
  return config;
}

/** Merge a partial config into the singleton and schedule a debounced save. */
export function updateConfig(patch: Partial<AppConfig>): void {
  config = { ...config, ...patch };
  markConfigDirty();
}

/** Synchronous read of the current history. Only valid after bootstrap(). */
export function getHistory(): HistoryEntry[] {
  return history;
}

/** Replace history wholesale and schedule a coalesced save. The caller (useChat)
 *  owns the streaming debounce; this only serializes/coalesces bursts. */
export function setHistory(entries: HistoryEntry[]): void {
  history = entries;
  markHistoryDirty();
}
