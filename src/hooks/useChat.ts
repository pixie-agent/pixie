import { useState, useEffect, useCallback, useRef, useMemo, startTransition } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import i18n from "../i18n";
import type {
  AuthState,
  Conversation,
  Message,
  EngineStatus,
  EnginesStatus,
  AgentEngineId,
  ResponseChunk,
  ResponseDone,
  ResponseSession,
  ResponseSessionTitle,
  ResponseHistoryReplay,
  ReplayedTurn,
  ResponseError,
  ResponseTool,
  ResponseUsage,
  ResponseCompactStatus,
  ResponsePlan,
  ResponseNotice,
  ResponseSubagent,
  ResponseSubagentActivity,
  ResponseThinkingText,
  ResponsePermissionRequest,
  MessageUsage,
  MessageNotice,
  PlanEntry,
  SubagentState,
  ToolStep,
  WorkspaceState,
  EngineModelConfigs,
  EngineProbeFailures,
  TaskRunRecord,
  LoopTask,
  LoopIterationRecord,
  Bot,
} from "../types";
import {
  AGENT_ENGINES,
  canonicalEngineId,
  isAcpEngineId,
  installedEngineIds as installedIdsOf,
  pickDefaultEngine,
} from "../types";
import { ACP_AGENTS_CHANGED_EVENT } from "./useAcpAgents";
import { getConfig, getHistory, setHistory, updateConfig } from "../lib/storage";
import { botPrompt } from "../lib/humans";

function basename(p: string): string {
  const norm = p.replace(/\\/g, "/");
  const parts = norm.split("/").filter(Boolean);
  return parts[parts.length - 1] ?? p;
}

/** How long a non-auth probe failure is remembered before the auto-probe effect
 *  retries that engine. Auth failures (`not_authenticated`) are excluded from
 *  backoff entirely — they're cheap (~1.5s, no ping) and self-heal after login. */
const PROBE_FAILURE_BACKOFF_MS = 60 * 60 * 1000;

/** Engine id for a loop task / iteration: a removed native id maps onto its
 *  ACP agent, anything unknown falls back to builtin. */
function normalizeLoopEngine(raw: string): AgentEngineId {
  const canonical = canonicalEngineId(raw);
  return canonical === "builtin" || isAcpEngineId(canonical) ? canonical : "builtin";
}

function normalizeConversation(conv: Conversation): Conversation {
  // Preserve object identity when nothing changes — the incremental history
  // writer uses reference equality to detect dirty conversations, so a no-op
  // normalize must not allocate a new object. Removed native engine ids
  // (claude/cursor/codebuddy/codex) map onto their ACP agents; a missing or
  // unknown engine falls back to builtin.
  if (!conv.engine) return { ...conv, engine: "builtin" };
  const canonical = canonicalEngineId(conv.engine);
  if (canonical === conv.engine && (canonical === "builtin" || isAcpEngineId(canonical))) {
    return conv;
  }
  return {
    ...conv,
    engine: canonical === "builtin" || isAcpEngineId(canonical) ? canonical : "builtin",
  };
}

export interface ConversationEntry {
  conversation: Conversation;
  workspaceId: string;
}

/** A message submitted while its conversation was already generating. It
 *  waits in the queue and is sent (as its own turn) when the current turn
 *  finishes. Kept OUT of Conversation.messages — unsent is not history. */
export interface QueuedMessage {
  id: string;
  content: string;
  images?: string[];
}

const UNBOUND_WORKSPACE_ID = "__pixie_unbound__";

/** How many recent workspaces the picker dropdown shows. */
const MAX_RECENT_WORKSPACES = 8;
/** Hard cap on the persisted workspace list. Adding one more evicts the
 *  least-recently-used entry (protected entries excepted) so config.json
 *  doesn't grow without bound. Eviction never touches conversations. */
const MAX_STORED_WORKSPACES = 20;

function generateId(): string {
  return crypto.randomUUID();
}

function generateTitle(content: string): string {
  // Strip KB context block if present (injected by KB toggle in InputBar).
  // The context is wrapped in <details>...</details> tags.
  const stripped = content.replace(/^<details\b[\s\S]*?<\/details>\n*/, "").trim();
  const cleaned = stripped.replace(/\n/g, " ");
  if (cleaned.length <= 30) return cleaned;
  return cleaned.slice(0, 27) + "...";
}

function findWorkspaceForConversation(
  _all: Record<string, Conversation[]>,
  convId: string,
  indexRef: React.RefObject<Map<string, string>>,
): string | null {
  return indexRef.current?.get(convId) ?? null;
}

/** Build a full markdown transcript from conversation messages.
 *  Includes text, images (as Obsidian ![[embeds]]), tool calls, and thinking.
 *  Skips system/empty messages. Optionally appends the final assistant text
 *  (from agent-done) with dedup. */
function buildTranscript(messages: Message[], finalAssistantText?: string): string {
  const parts: string[] = [];
  for (const msg of messages) {
    if (msg.role === "system") continue;

    const heading = msg.role === "user" ? `## ${i18n.t("chat.user")}` : `## ${i18n.t("chat.assistant")}`;
    const subParts: string[] = [];

    // Text content.
    const text = msg.content.trim();
    if (text) subParts.push(text);

    // Images — embed as Obsidian wiki-link images.
    if (msg.images?.length) {
      const imageLines = msg.images.map((img) => {
        const filename = img.split("/").pop() ?? img;
        return `![[${filename}]]`;
      });
      subParts.push(imageLines.join("\n"));
    }

    // Tool calls.
    if (msg.tools?.length) {
      const toolLines = msg.tools.map((t) => {
        let line = `> **🔧 ${t.name}**`;
        if (t.rawInput) line += `\n> ${i18n.t("chat.kbToolInput")}: \`${truncateStr(t.rawInput, 200)}\``;
        else if (t.input) line += `\n> ${i18n.t("chat.kbToolInput")}: \`${truncateStr(JSON.stringify(t.input), 200)}\``;
        if (t.result) line += `\n> ${i18n.t("chat.kbToolResult")}: ${truncateStr(t.result, 300)}`;
        return line;
      });
      subParts.push(toolLines.join("\n\n"));
    }

    // Thinking content.
    if (msg.thinking?.trim()) {
      subParts.push(`<details>\n<summary>${i18n.t("chat.thinking")}</summary>\n\n${msg.thinking.trim()}\n\n</details>`);
    }

    if (subParts.length === 0) continue;
    parts.push(`${heading}\n\n${subParts.join("\n\n")}`);
  }

  // Append the final assistant text if it's not already the last message.
  if (finalAssistantText?.trim()) {
    const lastPart = parts[parts.length - 1];
    const trimmed = finalAssistantText.trim();
    if (!lastPart || !lastPart.endsWith(trimmed)) {
      parts.push(`## ${i18n.t("chat.assistant")}\n\n${trimmed}`);
    }
  }

  return parts.join("\n\n");
}

function truncateStr(s: string, max: number): string {
  if (s.length <= max) return s;
  return s.slice(0, max) + "…";
}

function patchConversation(
  prev: Record<string, Conversation[]>,
  convId: string,
  updater: (conv: Conversation) => Conversation,
  indexRef: React.RefObject<Map<string, string>>,
): Record<string, Conversation[]> {
  const wsId = findWorkspaceForConversation(prev, convId, indexRef);
  if (!wsId) return prev;
  return {
    ...prev,
    [wsId]: (prev[wsId] ?? []).map((c) => (c.id === convId ? updater(c) : c)),
  };
}

/**
 * The replayed turns the page does not show yet.
 *
 * The agent replays the session's WHOLE history, including the turns the page
 * sent itself, so the replay is aligned against the page's own history: the
 * last finished user message on the page (skipping the turn in flight at the
 * tail, if any) is the high-water mark, and everything the agent has after
 * the matching replayed turn is new. Matching is by exact user text — a
 * replayed user message and the page's copy of it are the same string.
 *
 * Nothing matches (a page whose history was trimmed, or a conversation whose
 * first turn is the one in flight): every replayed turn that is not already
 * on the page by text is kept, so a terminal-only session still shows up.
 */
function missingReplayedTurns(messages: Message[], turns: ReplayedTurn[]): ReplayedTurn[] {
  // The turn in flight leaves a trailing user message and a streaming
  // placeholder; neither is history.
  let end = messages.length;
  if (end >= 2) {
    const last = messages[end - 1];
    const before = messages[end - 2];
    if (last.role === "assistant" && last.status === "streaming" && before.role === "user") {
      end -= 2;
    }
  }
  const shown = messages.slice(0, end);
  for (let i = shown.length - 1; i >= 0; i--) {
    const m = shown[i];
    if (m.role !== "user") continue;
    let at = -1;
    for (let j = turns.length - 1; j >= 0; j--) {
      if (turns[j].user === m.content) {
        at = j;
        break;
      }
    }
    if (at >= 0) return turns.slice(at + 1);
  }
  // No anchor: keep what the page does not have by text — counting the turn
  // in flight too, so a prompt that happens to repeat an earlier one is not
  // added a second time.
  const shownText = new Set(
    messages.filter((m) => m.role === "user").map((m) => m.content),
  );
  return turns.filter((turn) => !shownText.has(turn.user));
}

function rebuildConversationIndex(
  all: Record<string, Conversation[]>,
  index: Map<string, string>,
): void {
  index.clear();
  for (const [wsId, convs] of Object.entries(all)) {
    for (const c of convs) {
      index.set(c.id, wsId);
    }
  }
}

/** Coalesce high-frequency stream events before touching React state. */
interface StreamBatch {
  textParts: { content: string; eventType: string }[];
  tools: ResponseTool[];
  thinkingText?: string;
  usage?: ResponseUsage;
  plan?: PlanEntry[];
  subagentPatches: ResponseSubagent[];
  notices: MessageNotice[];
  /** Child-session events keyed by child session id, in arrival order. */
  subagentEvents: Map<string, ResponseSubagentActivity[]>;
}

function appendStreamingText(current: string, content: string, eventType: string): string {
  if (!content) return current;
  if (eventType === "delta" || eventType === "block_start") {
    return current + content;
  }
  if (eventType === "assistant") {
    if (!current) return content;
    if (content.startsWith(current) || content === current) return content;
    if (current.endsWith(content)) return current;
    return `${current}\n\n${content}`;
  }
  return current + content;
}

function applyToolEvent(tools: ToolStep[], tool: ResponseTool): ToolStep[] {
  const next = [...tools];
  if (tool.kind === "start") {
    if (next.some((t) => t.id === tool.tool_use_id)) return next;
    let parsedInput: unknown;
    try {
      parsedInput = tool.input ? JSON.parse(tool.input) : undefined;
    } catch {
      parsedInput = undefined;
    }
    next.push({
      id: tool.tool_use_id,
      name: tool.name ?? "tool",
      status: "running",
      input: parsedInput,
      rawInput: tool.input,
    });
    return next;
  }

  const idx = next.findIndex((t) => t.id === tool.tool_use_id);
  if (tool.kind === "update") {
    // Mid-execution partial output — REPLACEMENT snapshot on the running step.
    if (idx >= 0) {
      next[idx] = { ...next[idx], liveOutput: tool.content };
    }
    return next;
  }

  const status = tool.is_error ? "error" : "done";
  if (idx >= 0) {
    next[idx] = { ...next[idx], status, result: tool.content, liveOutput: undefined };
  } else {
    next.push({
      id: tool.tool_use_id,
      name: tool.name ?? "tool",
      status,
      result: tool.content,
    });
  }
  return next;
}

function applyUsage(last: Message, usageEvent: ResponseUsage): MessageUsage {
  // ACP `usage_update` reports the real context window through the model slot
  // as `__ctx__{used}/{size}` (acp.rs) — parse it out so the occupancy
  // indicator uses the agent's own window instead of a static table.
  const ctxHint =
    usageEvent.model && usageEvent.model.startsWith("__ctx__")
      ? usageEvent.model
      : undefined;
  const ctxWindow = ctxHint ? Number(ctxHint.slice(7).split("/")[1]) : undefined;
  const model = ctxHint ? undefined : usageEvent.model;
  if (usageEvent.kind === "final") {
    return {
      inputTokens: usageEvent.input_tokens,
      outputTokens: usageEvent.output_tokens,
      cacheReadTokens: usageEvent.cache_read_tokens,
      cacheCreationTokens: usageEvent.cache_creation_tokens,
      // "final" is a run total, not occupancy — carry the last turn snapshot.
      contextTokens: usageEvent.context_tokens ?? last.usage?.contextTokens,
      contextWindow: ctxWindow ?? last.usage?.contextWindow,
      costUsd: usageEvent.cost_usd,
      durationMs: usageEvent.duration_ms,
      numTurns: usageEvent.num_turns,
      model,
      stopReason: usageEvent.stop_reason,
      live: false,
    };
  }
  const prevUsage = last.usage ?? {
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    cacheCreationTokens: 0,
  };
  return {
    inputTokens: prevUsage.inputTokens + usageEvent.input_tokens,
    outputTokens: prevUsage.outputTokens + usageEvent.output_tokens,
    cacheReadTokens: prevUsage.cacheReadTokens + usageEvent.cache_read_tokens,
    cacheCreationTokens: prevUsage.cacheCreationTokens + usageEvent.cache_creation_tokens,
    // Occupancy snapshot: latest call's input+cache, NEVER accumulated.
    contextTokens: usageEvent.context_tokens ?? prevUsage.contextTokens,
    contextWindow: ctxWindow ?? prevUsage.contextWindow,
    live: true,
  };
}

function applyStreamBatch(
  prev: Record<string, Conversation[]>,
  convId: string,
  batch: StreamBatch,
  indexRef: React.RefObject<Map<string, string>>,
): Record<string, Conversation[]> {
  return patchConversation(prev, convId, (conv) => {
    const msgs = [...conv.messages];
    const last = msgs[msgs.length - 1];
    if (!last || last.role !== "assistant") return conv;

    let updated: Message = { ...last };

    for (const { content, eventType } of batch.textParts) {
      if (updated.status === "streaming") {
        updated = {
          ...updated,
          content: appendStreamingText(updated.content, content, eventType),
        };
      }
    }

    if (batch.tools.length > 0) {
      let tools = [...(updated.tools ?? [])];
      for (const tool of batch.tools) {
        tools = applyToolEvent(tools, tool);
      }
      updated = { ...updated, tools };
    }


    if (batch.thinkingText) {
      const prevText = updated.thinking ?? "";
      updated = {
        ...updated,
        thinking: prevText ? `${prevText}\n\n${batch.thinkingText}` : batch.thinkingText,
      };
    }

    if (batch.usage) {
      updated = { ...updated, usage: applyUsage(updated, batch.usage) };
    }

    if (batch.plan) {
      updated = { ...updated, plan: batch.plan };
    }

    if (batch.notices.length > 0) {
      updated = { ...updated, notices: [...(updated.notices ?? []), ...batch.notices] };
    }

    if (batch.subagentPatches.length > 0 || batch.subagentEvents.size > 0) {
      const subagents: Record<string, SubagentState> = { ...(updated.subagents ?? {}) };
      for (const patch of batch.subagentPatches) {
        const existing = subagents[patch.session_id];
        subagents[patch.session_id] = {
          id: patch.session_id,
          title: patch.title ?? existing?.title,
          description: patch.description ?? existing?.description,
          state: patch.state ?? existing?.state,
          stateDetail: patch.state_detail ?? existing?.stateDetail,
          text: existing?.text ?? "",
          thinking: existing?.thinking,
          tools: existing?.tools ?? [],
        };
      }
      for (const [childId, events] of batch.subagentEvents) {
        const existing = subagents[childId];
        const child: SubagentState = existing ?? {
          id: childId,
          text: "",
          tools: [],
        };
        for (const ev of events) {
          if (ev.kind === "text" && ev.content) {
            child.text = (child.text ?? "") + ev.content;
          } else if (ev.kind === "thinking" && ev.content) {
            child.thinking = child.thinking
              ? `${child.thinking}\n\n${ev.content}`
              : ev.content;
          } else if (ev.kind === "tool" && ev.tool) {
            child.tools = applyToolEvent(child.tools, ev.tool);
          }
        }
        subagents[childId] = child;
      }
      updated = { ...updated, subagents };
    }

    msgs[msgs.length - 1] = updated;
    // Do NOT re-stamp updatedAt here. The sidebar orders by it, so stamping on
    // every ~50ms flush reshuffles rows while the agent streams. The
    // conversation already moved to the front when the user sent the message
    // (sendMessage); streaming must never reorder the list.
    return { ...conv, messages: msgs };
  }, indexRef);
}

function emptyStreamBatch(): StreamBatch {
  return {
    textParts: [],
    tools: [],
    subagentPatches: [],
    notices: [],
    subagentEvents: new Map(),
  };
}

/** Flatten all conversations for UI listing. Unbound (draft) conversations
 *  are included so a freshly created — not yet messaged — session stays
 *  reachable in the sidebar; their workspaceId resolves from the staged
 *  pendingWorkspaceId so the row shows the right label. */
function flattenConversations(
  all: Record<string, Conversation[]>,
  fallbackWorkspaceId?: string | null,
): ConversationEntry[] {
  const entries: ConversationEntry[] = [];
  for (const [workspaceId, convs] of Object.entries(all)) {
    for (const conversation of convs) {
      if (workspaceId === UNBOUND_WORKSPACE_ID) {
        const resolved = conversation.pendingWorkspaceId ?? fallbackWorkspaceId;
        if (!resolved) continue;
        entries.push({ conversation, workspaceId: resolved });
      } else {
        entries.push({ conversation, workspaceId });
      }
    }
  }
  entries.sort((a, b) => b.conversation.updatedAt - a.conversation.updatedAt);
  return entries;
}

function workspaceActivity(
  wsId: string,
  allConversations: Record<string, Conversation[]>,
  generatingIds: Set<string>,
): { latest: number; running: boolean } {
  const convs = allConversations[wsId] ?? [];
  let latest = 0;
  let running = false;
  for (const c of convs) {
    if (c.updatedAt > latest) latest = c.updatedAt;
    if (generatingIds.has(c.id)) running = true;
  }
  return { latest, running };
}

/** Most recently active first; workspaces with running agents pinned to the top. */
function sortWorkspacesByActivity(
  workspaces: WorkspaceState[],
  allConversations: Record<string, Conversation[]>,
  generatingIds: Set<string>,
): WorkspaceState[] {
  return [...workspaces].sort((a, b) => {
    const aa = workspaceActivity(a.id, allConversations, generatingIds);
    const bb = workspaceActivity(b.id, allConversations, generatingIds);
    if (aa.running !== bb.running) return aa.running ? -1 : 1;
    if (aa.latest !== bb.latest) return bb.latest - aa.latest;
    return a.name.localeCompare(b.name);
  });
}

/** Drop the least-active workspaces beyond MAX_STORED_WORKSPACES. Protected
 *  entries (the just-chosen path, active/default workspace, anything with a
 *  running agent) are never evicted; entries are dropped from the tail of the
 *  activity sort, i.e. oldest-first. */
function capWorkspaces(
  workspaces: WorkspaceState[],
  allConversations: Record<string, Conversation[]>,
  generatingIds: Set<string>,
  protectedIds: ReadonlySet<string>,
): WorkspaceState[] {
  if (workspaces.length <= MAX_STORED_WORKSPACES) return workspaces;
  const sorted = sortWorkspacesByActivity(workspaces, allConversations, generatingIds);
  const kept: WorkspaceState[] = [];
  let budget = MAX_STORED_WORKSPACES;
  for (const ws of sorted) {
    const isProtected = protectedIds.has(ws.id) || workspaceActivity(ws.id, allConversations, generatingIds).running;
    if (isProtected) {
      kept.push(ws);
      continue;
    }
    if (budget > 0) {
      kept.push(ws);
      budget -= 1;
    }
  }
  // Preserve the caller's ordering rather than the activity sort.
  const keptIds = new Set(kept.map((w) => w.id));
  return workspaces.filter((w) => keptIds.has(w.id));
}

/** History entries for PERSISTENCE: bound workspaces only, and only
 *  conversations with real content. Draft (unbound, empty) sessions are
 *  deliberately never written to disk — they vanish on restart. */
function historyEntriesFromConversations(all: Record<string, Conversation[]>): ConversationEntry[] {
  const entries: ConversationEntry[] = [];
  for (const [workspaceId, convs] of Object.entries(all)) {
    if (workspaceId === UNBOUND_WORKSPACE_ID) continue;
    for (const conversation of convs) {
      if (conversation.messages.length === 0) continue;
      entries.push({ conversation, workspaceId });
    }
  }
  return entries;
}

export function useChat(engineModelConfigs: EngineModelConfigs, bots: Bot[]) {
  const [workspaces, setWorkspaces] = useState<WorkspaceState[]>([]);
  const [activeWorkspaceId, setActiveWorkspaceId] = useState<string | null>(null);
  const [allConversations, setAllConversations] = useState<Record<string, Conversation[]>>({});
  const [activeId, setActiveId] = useState<string | null>(null);
  const [newConversationWorkspaceId, setNewConversationWorkspaceId] = useState<string | null>(null);
  const [generatingIds, setGeneratingIds] = useState<Set<string>>(new Set());
  const [engineStatuses, setEngineStatuses] = useState<EngineStatus[] | null>(null);
  /** Engine id the "no agent CLI installed yet" reminder points at (decided
   *  by the backend from the same grid; null once any agent CLI is installed). */
  const [installReminder, setInstallReminder] = useState<string | null>(null);
  /** Engine ids that have passed a readiness probe before (persisted). Lets a
   *  returning user enter the app without re-running a billable ping on launch. */
  const [knownReadyEngines, setKnownReadyEngines] = useState<AgentEngineId[]>(() =>
    getConfig().knownReadyEngines,
  );
  /** engine id → last probe failure (persisted). Lets the auto-probe effect back
   *  off instead of re-running an expensive probe every launch for an engine
   *  that keeps failing. */
  const [engineProbeFailures, setEngineProbeFailures] = useState<EngineProbeFailures>(
    () => getConfig().engineProbeFailures,
  );

  /** Engine ids selectable right now: installed (CLI found, not switched
   *  off), plus the in-process builtin. This — not readiness — is what the
   *  pickers list; readiness is shown as a note. */
  const installedEngineIds = useMemo(() => installedIdsOf(engineStatuses), [engineStatuses]);
  /** Agents with a readiness ping in flight (or queued behind one). State,
   *  not a status field, so a dropped probe (dev HMR remount) cannot leave a
   *  row on "checking" forever: the status falls back to "not checked". */
  const [probingEngineIds, setProbingEngineIds] = useState<Set<string>>(new Set());

  /** Engine ids that passed a readiness probe (now or in an earlier session:
   *  `knownReadyEngines`). Hints use this so a cached-ready agent is not asked
   *  to log in again; it is no longer a filter for the pickers. */
  const readyEngineIds = useMemo(
    () =>
      (engineStatuses ?? [])
        .filter((s) => s.available && (s.auth_state === "ready" || knownReadyEngines.includes(s.id)))
        .map((s) => s.id as AgentEngineId),
    [engineStatuses, knownReadyEngines],
  );

  const [defaultEngine, setDefaultEngine] = useState<AgentEngineId>(
    () => getConfig().defaultEngine,
  );
  const [error, setError] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [defaultWorkspacePath, setDefaultWorkspacePath] = useState<string>("");

  const unlistenRefs = useRef<Array<() => void>>([]);
  const activeIdRef = useRef<string | null>(activeId);
  const allConversationsRef = useRef(allConversations);
  /** Latest digital-human list, read by `sendMessage` (never during render):
   *  the first turn of a fresh session takes the digital human's CURRENT
   *  prompt, not the snapshot stamped when the conversation was created. */
  const botsRef = useRef(bots);
  /** Latest activity-sorted workspace list, for callbacks that must stay
   *  referentially stable while streaming (see resolveTargetWorkspace). */
  const sortedWorkspacesRef = useRef<WorkspaceState[]>([]);
  /** Latest generating set for callbacks that must not close over stale state. */
  const generatingIdsRef = useRef<Set<string>>(generatingIds);
  /** One-shot fresh-session sends: resetSession records the conv here so the
   *  very next sendMessage forces a fresh spawn even if it reads stale state
   *  (the drain path calls sendMessage synchronously before refs re-sync). */
  const freshSessionSendsRef = useRef<Set<string>>(new Set());
  /**
   * Per-conversation message queue: while a turn is streaming, submitted
   * messages wait here instead of being dropped. When the turn finishes
   * (agent-done), the queue head is sent through the regular sendMessage
   * path — one at a time, so the backend session's stdin never sees
   * overlapping turns. Not persisted: an unsent message is not history.
   */
  const [messageQueues, setMessageQueues] = useState<Record<string, QueuedMessage[]>>({});
  const messageQueuesRef = useRef<Record<string, QueuedMessage[]>>({});
  /** Conversations whose queue is mid-drain this tick — guards against
   *  double-sends from StrictMode re-invocation or duplicate done events. */
  const drainingRef = useRef<Set<string>>(new Set());
  /** Engine/model changes made while a turn was streaming, keyed by
   *  conversationId. Applied (backend sync) when the turn completes so the
   *  live session is never killed mid-reply. */
  const pendingOverridesRef = useRef<Map<string, { engine?: AgentEngineId; model?: string }>>(new Map());
  /** Reverse index: conversationId → workspaceId for O(1) lookups. */
  const convIndexRef = useRef<Map<string, string>>(new Map());
  const streamBatchesRef = useRef(new Map<string, StreamBatch>());
  const streamFlushScheduledRef = useRef(false);
  // Timestamp of the last streamed UI flush, for rate-limiting (see below).
  const lastStreamFlushAtRef = useRef(0);
  // Cap streamed UI updates to ~20fps. Each flush rebuilds the conversation
  // tree and re-renders the sidebar/memos + reflows the growing reply; running
  // that on every animation frame (60fps) saturates the main thread once a
  // session has history, freezing the UI. Text is perfectly readable at 20fps.
  // The terminal agent-done/agent-error flush bypasses this (immediate).
  const STREAM_FLUSH_MIN_MS = 50;
  const saveDebounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const flushStreamBatches = useCallback((onlyConvId?: string) => {
    const pending = streamBatchesRef.current;
    if (pending.size === 0) return;

    const toFlush = onlyConvId
      ? (() => {
          const batch = pending.get(onlyConvId);
          if (!batch) return null;
          pending.delete(onlyConvId);
          return new Map([[onlyConvId, batch] as const]);
        })()
      : (() => {
          const all = new Map(pending);
          pending.clear();
          return all;
        })();

    if (!toFlush || toFlush.size === 0) return;

    startTransition(() => {
      setAllConversations((prev) => {
        let next = prev;
        for (const [convId, batch] of toFlush) {
          next = applyStreamBatch(next, convId, batch, convIndexRef);
        }
        return next;
      });
    });
  }, []);

  const scheduleStreamFlush = useCallback(() => {
    if (streamFlushScheduledRef.current) return;
    streamFlushScheduledRef.current = true;
    const tick = () => {
      if (performance.now() - lastStreamFlushAtRef.current < STREAM_FLUSH_MIN_MS) {
        // Too soon since the last flush — wait one more frame to keep the
        // update rate capped, giving the main thread room to stay responsive.
        requestAnimationFrame(tick);
        return;
      }
      streamFlushScheduledRef.current = false;
      lastStreamFlushAtRef.current = performance.now();
      flushStreamBatches();
    };
    requestAnimationFrame(tick);
  }, [flushStreamBatches]);

  const queueStreamUpdate = useCallback(
    (convId: string, mutate: (batch: StreamBatch) => void) => {
      let batch = streamBatchesRef.current.get(convId);
      if (!batch) {
        batch = emptyStreamBatch();
        streamBatchesRef.current.set(convId, batch);
      }
      mutate(batch);
      scheduleStreamFlush();
    },
    [scheduleStreamFlush],
  );

  useEffect(() => {
    activeIdRef.current = activeId;
  }, [activeId]);

  useEffect(() => {
    generatingIdsRef.current = generatingIds;
  }, [generatingIds]);

  useEffect(() => {
    messageQueuesRef.current = messageQueues;
  }, [messageQueues]);

  useEffect(() => {
    botsRef.current = bots;
  }, [bots]);

  useEffect(() => {
    allConversationsRef.current = allConversations;
    // Rebuild the convId → wsId index whenever conversations change.
    rebuildConversationIndex(allConversations, convIndexRef.current);
  }, [allConversations]);

  const activeWorkspace = useMemo(() => {
    const fromList = workspaces.find((w) => w.id === activeWorkspaceId);
    if (fromList) return fromList;
    // Workspace was removed from list but conversations may still reference it;
    // allow continued chatting as long as the path is still valid.
    if (activeWorkspaceId) {
      const path = activeWorkspaceId;
      return { id: path, path, name: path.split("/").pop() ?? path };
    }
    return null;
  }, [workspaces, activeWorkspaceId]);

  const sortedWorkspaces = useMemo(
    () => sortWorkspacesByActivity(workspaces, allConversations, generatingIds),
    [workspaces, allConversations, generatingIds],
  );

  useEffect(() => {
    sortedWorkspacesRef.current = sortedWorkspaces;
  }, [sortedWorkspaces]);

  /** Capped view for the workspace picker dropdown — most recent first. */
  const recentWorkspaces = useMemo(
    () => sortedWorkspaces.slice(0, MAX_RECENT_WORKSPACES),
    [sortedWorkspaces],
  );

  const unifiedConversations = useMemo(
    () => flattenConversations(allConversations, activeWorkspaceId),
    [allConversations, activeWorkspaceId],
  );

  const activeConversation = useMemo(() => {
    if (!activeId) return null;
    // Avoid reading refs during render (eslint react-hooks/refs). Scan the
    // conversations map to resolve the active conversation.
    for (const convs of Object.values(allConversations)) {
      const found = convs.find((c) => c.id === activeId);
      if (found) return found;
    }
    return null;
  }, [activeId, allConversations]);

  const activeConversationWorkspaceId = useMemo(() => {
    if (!activeId) return null;
    for (const [workspaceId, convs] of Object.entries(allConversations)) {
      if (convs.some((c) => c.id === activeId)) return workspaceId;
    }
    return null;
  }, [activeId, allConversations]);

  const isGenerating = activeId ? generatingIds.has(activeId) : false;

  // Sync the builtin engine's env overrides to the Rust backend. It is the
  // only non-ACP engine left: every CLI engine's launch env is managed by the
  // ACP registry (save_acp_agents).
  useEffect(() => {
    const config: Record<string, string> = {};
    for (const [k, v] of Object.entries(engineModelConfigs)) {
      if (v) config[k] = v;
    }
    invoke("set_engine_model_config", { engine: "builtin", config }).catch(() => {});
  }, [engineModelConfigs]);

  // Load data
  useEffect(() => {
    // Seeded from disk via the storage module (bootstrap() already resolved
    // before this hook mounted). Group history entries back into the
    // workspaceId → Conversation[] shape the rest of this effect expects.
    const cfg = getConfig();
    const conversationsFromHistory: Record<string, Conversation[]> = {};
    for (const { workspaceId, conversation } of getHistory()) {
      (conversationsFromHistory[workspaceId] ??= []).push(conversation);
    }
    const raw = {
      workspaces: cfg.workspaces,
      activeWorkspaceId: cfg.activeWorkspaceId,
      conversations: conversationsFromHistory,
    };

    const conversations: Record<string, Conversation[]> = {};
    const seen = new Set<string>();
    const workspaces: WorkspaceState[] = [];
    for (const w of raw.workspaces) {
      if (seen.has(w.path)) continue;
      seen.add(w.path);
      workspaces.push({ ...w, id: w.path });
      const byOld = raw.conversations[w.id] ?? [];
      const byPath = raw.conversations[w.path] ?? [];
      conversations[w.path] = (byPath.length >= byOld.length ? byPath : byOld).map(normalizeConversation);
    }
    // Restore orphaned conversations whose workspace was removed from the list
    // but whose data still exists in storage.
    for (const [key, convs] of Object.entries(raw.conversations)) {
      if (seen.has(key)) continue;
      const normalized = convs.map(normalizeConversation);
      if (normalized.length > 0) {
        conversations[key] = normalized;
        seen.add(key);
      }
    }

    // Ensure a default workspace exists so the user can always start a conversation.
    const ensureDefault = async () => {
      let configuredDefault = "";
      try {
        configuredDefault = await invoke<string>("get_default_workspace_path");
      } catch { /* ignore */ }
      setDefaultWorkspacePath(configuredDefault);

      let wsList = workspaces;
      if (wsList.length === 0 && configuredDefault) {
        wsList = [{ id: configuredDefault, path: configuredDefault, name: basename(configuredDefault) }];
        conversations[configuredDefault] = conversations[configuredDefault] ?? [];
      }
      const legacyActivePath = raw.workspaces.find((w) => w.id === raw.activeWorkspaceId)?.path;
      const activeWorkspaceId =
        legacyActivePath ??
        (raw.activeWorkspaceId && seen.has(raw.activeWorkspaceId) ? raw.activeWorkspaceId : null) ??
        wsList[0]?.id ??
        null;

      setWorkspaces(wsList);
      setActiveWorkspaceId(activeWorkspaceId);
      // Keep the convId → wsId index in sync immediately so UI elements that
      // depend on `activeConversation` (engine/model pickers) render right away.
      rebuildConversationIndex(conversations, convIndexRef.current);
      setAllConversations(conversations);

      // Startup opens no conversation, whatever the history: the main column
      // is the digital-human home (the gallery, or the first-run guide), and
      // the sidebar and its cards open a conversation on request. This used
      // to open the active workspace's first conversation — putting a
      // returning user straight back into an old chat, below the digital
      // humans — and, failing that, the first conversation found anywhere,
      // switching the active workspace to it. The active workspace is now
      // left as configured.
      setLoaded(true);
    };
    ensureDefault();
  }, []);

  // Reconstruct loop-iteration conversations from durable backend data
  // (loop_iterations.json). Loop iterations are backend-owned; the chat-history
  // debounce/quit path is unreliable for them, so we rebuild any iteration not
  // already present in memory (e.g. a live-streamed transcript that DID persist
  // takes precedence). Live streaming during a run is unaffected — this only
  // guarantees iterations survive restart.
  useEffect(() => {
    if (!loaded) return;
    let cancelled = false;
    (async () => {
      try {
        const [tasks, iterations] = await Promise.all([
          invoke<LoopTask[]>("list_loop_tasks"),
          invoke<LoopIterationRecord[]>("list_all_loop_iterations"),
        ]);
        if (cancelled || iterations.length === 0) return;
        const taskById = new Map(tasks.map((t) => [t.id, t]));
        // Build candidate conversations from a snapshot (ids are stable; we
        // re-check against the latest state inside the updater to avoid races).
        const snapshot = allConversationsRef.current;
        const seen = new Set<string>();
        for (const convs of Object.values(snapshot))
          for (const c of convs) seen.add(c.id);
        const candidates: { conv: Conversation; wsId: string }[] = [];
        for (const it of iterations) {
          if (seen.has(it.id)) continue; // full transcript from history wins
          const task = taskById.get(it.loop_task_id);
          if (!task) continue;
          const created = Date.parse(it.started_at) || Date.now();
          const updated = Date.parse(it.finished_at) || created;
          candidates.push({
            wsId: task.workspace,
            conv: {
              id: it.id,
              title: i18n.t("loops.conversationTitle", { name: task.name, iteration: it.iteration }),
              createdAt: created,
              updatedAt: updated,
              engine: normalizeLoopEngine(String(task.engine)),
              loopTaskId: task.id,
              loopTaskName: task.name,
              messages: [
                {
                  id: generateId(),
                  role: "user",
                  content: it.prompt,
                  timestamp: created,
                  status: "done",
                },
                {
                  id: generateId(),
                  role: "assistant",
                  content:
                    it.result ||
                    (it.exit_met ? "(exit condition met, no output)" : "(no output)"),
                  timestamp: updated,
                  status: it.status === "error" ? "error" : "done",
                },
              ],
            },
          });
        }
        if (cancelled || candidates.length === 0) return;
        setAllConversations((curr) => {
          const have = new Set<string>();
          for (const convs of Object.values(curr))
            for (const c of convs) have.add(c.id);
          let changed = false;
          const next = { ...curr };
          for (const { conv, wsId } of candidates) {
            if (have.has(conv.id)) continue;
            next[wsId] = [...(next[wsId] ?? []), conv];
            have.add(conv.id);
            changed = true;
          }
          return changed ? next : curr;
        });
        // Sync the conv→workspace index for the reconstructed iterations.
        for (const { conv, wsId } of candidates) convIndexRef.current.set(conv.id, wsId);
      } catch (e) {
        console.error("[loop] reconstruct iterations on load failed", e);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [loaded]);

  // Persist history to disk. Reacts only to conversation changes (not workspace
  // selection) so switching the active session never rewrites the whole file.
  // Debounced while an agent is streaming; immediate when idle. The storage
  // module then coalesces and serializes the actual invoke.
  useEffect(() => {
    if (!loaded) return;

    if (saveDebounceRef.current) {
      clearTimeout(saveDebounceRef.current);
      saveDebounceRef.current = null;
    }

    const persist = () => {
      setHistory(
        historyEntriesFromConversations(allConversations).map(
          ({ workspaceId, conversation }) => ({ workspaceId, conversation }),
        ),
      );
    };

    if (generatingIds.size > 0) {
      saveDebounceRef.current = setTimeout(persist, 2000);
    } else {
      persist();
    }

    return () => {
      if (saveDebounceRef.current) {
        clearTimeout(saveDebounceRef.current);
        saveDebounceRef.current = null;
      }
    };
  }, [loaded, allConversations, generatingIds]);

  useEffect(() => {
    if (activeWorkspace?.path) {
      invoke("set_active_workspace", { path: activeWorkspace.path }).catch(() => {});
    }
  }, [activeWorkspace?.path]);

  useEffect(() => {
    const load = () =>
      invoke<EnginesStatus>("check_engines_available")
        .then(({ engines: statuses, installReminder: reminder }) => {
          setInstallReminder(reminder);
          return setEngineStatuses((prev) => {
            if (!prev) return statuses;
            // On registry-change reloads, keep already-resolved auth_state so
            // adding an agent doesn't re-probe (billable ping) every engine.
            return statuses.map((s) => {
              const old = prev.find((p) => p.id === s.id);
              if (old && old.available === s.available) {
                return { ...s, auth_state: old.auth_state, probe_error: old.probe_error };
              }
              return s;
            });
          });
        })
        .catch(() =>
          setEngineStatuses(
            AGENT_ENGINES.map((e) => ({
              id: e.id,
              display_name: i18n.t(`engines.${e.id}`, { defaultValue: e.label }),
              available: false,
              error: i18n.t("engineSetup.messages.failedCheckEngines"),
            })),
          )
        );
    load();
    // The ACP registry is editable in Settings; when it changes, re-check so
    // newly enabled agents flow into statuses → installedEngineIds.
    window.addEventListener(ACP_AGENTS_CHANGED_EVENT, load);
    return () => window.removeEventListener(ACP_AGENTS_CHANGED_EVENT, load);
  }, []);

  // Mirror session/settings state owned by this hook into config.json (merged
  // into the module singleton alongside App-owned fields, then coalesced).
  useEffect(() => {
    if (loaded) updateConfig({ workspaces });
  }, [loaded, workspaces]);

  useEffect(() => {
    if (loaded) updateConfig({ activeWorkspaceId });
  }, [loaded, activeWorkspaceId]);

  useEffect(() => {
    if (loaded) updateConfig({ defaultEngine });
  }, [loaded, defaultEngine]);

  /** Apply engine/model overrides staged while a turn was streaming, now that
   *  the turn has finished and killing the persistent session is safe. */
  const applyPendingOverrides = useCallback((conversationId: string) => {
    const pending = pendingOverridesRef.current.get(conversationId);
    if (!pending) return;
    pendingOverridesRef.current.delete(conversationId);
    const wsId = findWorkspaceForConversation(allConversationsRef.current, conversationId, convIndexRef);
    const conv = wsId ? allConversationsRef.current[wsId]?.find((c) => c.id === conversationId) : undefined;
    const engine = pending.engine ?? conv?.engine;
    invoke("update_conversation_model", {
      conversationId,
      model: pending.model ?? null,
      engine: engine ?? null,
    }).catch((e) => console.error("[applyPendingOverrides] backend call failed:", e));
  }, []);

  // ---- Message queue helpers (hoisted above the event-listener effect
  // below — its agent-error callback references clearQueue) -------------------

  const clearQueue = useCallback((convId: string) => {
    setMessageQueues((prev) => {
      if (!(convId in prev)) return prev;
      const next = { ...prev };
      delete next[convId];
      messageQueuesRef.current = next;
      return next;
    });
  }, []);

  /** Loop-driven conversations fire agent-done per iteration; draining a
   *  queue there would inject user messages into an autonomous loop. */
  const isLoopConversation = useCallback((convId: string): boolean => {
    const wsId = findWorkspaceForConversation(allConversationsRef.current, convId, convIndexRef);
    const conv = wsId ? allConversationsRef.current[wsId]?.find((c) => c.id === convId) : undefined;
    return Boolean(conv?.loopTaskId);
  }, []);

  /** Ref indirection so the agent-done listener (subscribed once, above in
   *  source order relative to sendMessage) can call the queue drain without
   *  re-subscribing or closing over stale state. Assigned after sendMessage. */
  const drainNextQueuedRef = useRef<(convId: string) => void>(() => {});

  /** Adopt a title the AGENT generated for its session (ACP
   *  `session_info_update`, or the native CLI's own ai-title read back from
   *  its transcript). The agent knows what the conversation is about better
   *  than the first-words heuristic — but a user rename always wins, and
   *  loop iterations keep their product-formatted titles. Hoisted above the
   *  event-listener effect: the `agent-session-title` listener calls it. */
  const adoptAgentTitle = useCallback((convId: string, title: string) => {
    const trimmed = title.trim();
    if (!trimmed) return;
    setAllConversations((prev) =>
      patchConversation(prev, convId, (conv) => {
        if (conv.titleSource === "user" || conv.title === trimmed || conv.loopTaskId) return conv;
        return { ...conv, title: trimmed };
      }, convIndexRef),
    );
  }, []);

  // Listen to Tauri events — route updates by conversation_id, not active workspace.
  useEffect(() => {
    let mounted = true;
    const batches = streamBatchesRef.current;

    async function setup() {
      const u1 = await listen<ResponseChunk>("agent-response", (event) => {
        const { conversation_id, content, event_type } = event.payload;
        queueStreamUpdate(conversation_id, (batch) => {
          batch.textParts.push({ content, eventType: event_type });
        });
      });

      const u2 = await listen<ResponseDone>("agent-done", (event) => {
        const done = event.payload;
        flushStreamBatches(done.conversation_id);
        setAllConversations((prev) =>
          patchConversation(prev, done.conversation_id, (conv) => {
            const msgs = [...conv.messages];
            const last = msgs[msgs.length - 1];
            if (last && last.role === "assistant") {
              msgs[msgs.length - 1] = { ...last, content: done.full_text, status: "done", timestamp: Date.now() };
            }
            // First post-reset turn completed — later sends may --resume again.
            // updatedAt is intentionally NOT re-stamped: a background turn
            // finishing late must not jump over the conversation the user is
            // currently reading. The row's time shows when the user last sent.
            return { ...conv, messages: msgs, freshSession: undefined };
          }, convIndexRef),
        );
        setGeneratingIds((prev) => {
          const next = new Set(prev);
          next.delete(done.conversation_id);
          return next;
        });
        // Only clear the banner when the turn actually succeeded.
        setError(null);
        // A completed turn is proof the agent is installed and logged in —
        // remember it so no probe ever pings it again (until a turn fails).
        {
          const convId = done.conversation_id;
          const wsId = findWorkspaceForConversation(allConversationsRef.current, convId, convIndexRef);
          const conv = wsId ? allConversationsRef.current[wsId]?.find((c) => c.id === convId) : undefined;
          const engine = conv ? canonicalEngineId(conv.engine) : "builtin";
          if (isAcpEngineId(engine)) {
            setKnownReadyEngines((prev) => {
              if (prev.includes(engine)) return prev;
              const next = [...prev, engine];
              updateConfig({ knownReadyEngines: next });
              return next;
            });
            setEngineProbeFailures((prev) => {
              if (!(engine in prev)) return prev;
              const next = { ...prev };
              delete next[engine];
              updateConfig({ engineProbeFailures: next });
              return next;
            });
          }
        }
        // Sync any engine/model change the user staged mid-turn.
        applyPendingOverrides(done.conversation_id);
        // Send the next queued message (if any) as its own turn. Via ref: the
        // listener subscribes once, but the drain implementation lives with
        // sendMessage further down and must never close over stale state.
        drainNextQueuedRef.current(done.conversation_id);

        // Fire-and-forget: write conversation to Obsidian vault.
        {
          const convId = done.conversation_id;
          const wsId = findWorkspaceForConversation(allConversationsRef.current, convId, convIndexRef);
          const conv = wsId ? allConversationsRef.current[wsId]?.find((c) => c.id === convId) : undefined;
          // Skip per-turn KB summarization for loop iterations — a loop can run
          // many turns and we don't want to spam the vault / burn tokens per iter.
          if (conv && !conv.loopTaskId) {
            const vault = getConfig().vaultPath ?? null;
            // Always invoke — backend falls back to <data_dir>/kb/ if vaultPath is null.
            const transcript = buildTranscript(conv.messages, done.full_text);
            invoke("summarize_conversation", {
              conversationId: convId,
              workspacePath: wsId ?? null,
              title: conv.title ?? null,
              vaultPath: vault,
              engine: conv.engine ?? null,
              transcript,
            }).catch((e) => console.error("[kb] invoke failed:", e));
          }
        }
      });

      const u3 = await listen<ResponseError>("agent-error", (event) => {
        const err = event.payload;
        flushStreamBatches(err.conversation_id);
        // Translate low-level backend diagnostics into actionable user-facing
        // messages. By the time we reach this handler, the backend's automatic
        // --resume retry has already been exhausted (MAX_TURN_RETRIES), so we
        // KNOW this is a real terminal failure — we never want to leak the raw
        // technical diagnostic string to the user. The branches below pick the
        // most helpful localized message; the final branch is an unconditional
        // catch-all (it never returns `raw`) so we are guaranteed to show a
        // friendly message regardless of how the backend phrases the failure.
        const friendly = (raw: string): string => {
          const s = raw.toLowerCase();
          // The backend's detection says the agent's CLI is missing: say so,
          // in the UI language, instead of a generic crash message (the
          // composer shows its install hint for this conversation).
          if (err.reason === "not_installed" && err.agent) {
            return i18n.t("chat.errors.agentNotInstalled", { name: err.agent }) || raw;
          }
          // The turn failed with a login-shaped error: say so and offer the
          // login action. The grid is updated below so the picker note and the
          // composer's hint row follow.
          if (err.reason === "not_authenticated" && err.agent) {
            return i18n.t("chat.errors.agentNeedsLogin", { name: err.agent }) || raw;
          }
          // Startup failure: the CLI process exited before producing any
          // output (bad flags, session-id collision, version mismatch...).
          if (s.includes("failed to start") || s.includes("agent failed to start"))
            return i18n.t('chat.errors.agentStartup') || raw;
          // OOM / forced kill (signal 9 is the classic OOM-killer signature).
          if (s.includes("oom") || s.includes("signal 9") || s.includes("killed by signal"))
            return i18n.t('chat.errors.agentOOM') || raw;
          // Network drop / hang: the process stayed alive but stopped producing
          // output (network partition to the model API, OS suspend/resume, or
          // an internal deadlock that surfaced as a stall).
          if (s.includes("network") || s.includes("timeout") || s.includes("stalled") || s.includes("hung"))
            return i18n.t('chat.errors.agentNetwork') || raw;
          // Unconditional catch-all — no condition. By the time we reach this
          // point the specific OOM/network/stall cases above have already been
          // handled, so ANY remaining backend failure is a generic crash. This
          // is defensive: it guarantees we NEVER surface the raw technical
          // diagnostic string to the user, even if the backend wording changes.
          return i18n.t('chat.errors.agentCrashed') || raw;
        };
        const message = friendly(err.error);
        setError(message);
        if (err.reason === "not_authenticated") {
          // Mark the agent "needs login" in the grid (picker note + hint row
          // with the Log in action) and forget an earlier "ready" memory.
          const wsId = findWorkspaceForConversation(allConversationsRef.current, err.conversation_id, convIndexRef);
          const conv = wsId ? allConversationsRef.current[wsId]?.find((c) => c.id === err.conversation_id) : undefined;
          const engine = conv ? canonicalEngineId(conv.engine) : null;
          if (engine && isAcpEngineId(engine)) {
            setEngineStatuses((prev) =>
              (prev ?? []).map((s) =>
                s.id === engine
                  ? { ...s, auth_state: "not_authenticated", probe_error: err.error }
                  : s,
              ),
            );
            setKnownReadyEngines((prev) => {
              if (!prev.includes(engine)) return prev;
              const next = prev.filter((e) => e !== engine);
              updateConfig({ knownReadyEngines: next });
              return next;
            });
            setEngineProbeFailures((prev) => {
              const next = {
                ...prev,
                [engine]: { at: Date.now(), state: "not_authenticated" as AuthState },
              };
              updateConfig({ engineProbeFailures: next });
              return next;
            });
          }
        }
        setAllConversations((prev) =>
          patchConversation(prev, err.conversation_id, (conv) => {
            const msgs = [...conv.messages];
            const last = msgs[msgs.length - 1];
            if (last && last.role === "assistant") {
              // Attach the explanation to the message itself so the failure is
              // visible inline in the conversation (with a retry button), not
              // only in the transient global banner.
              msgs[msgs.length - 1] = { ...last, status: "error", errorText: message };
            }
            return { ...conv, messages: msgs };
          }, convIndexRef),
        );
        setGeneratingIds((prev) => {
          const next = new Set(prev);
          next.delete(err.conversation_id);
          return next;
        });
        // The turn is over (failed) — staged engine/model changes can sync now.
        applyPendingOverrides(err.conversation_id);
        // A failed turn discards the queue: the user just saw an error and
        // should re-decide what (if anything) to send next.
        clearQueue(err.conversation_id);
      });

      const u4 = await listen<ResponseTool>("agent-tool", (event) => {
        const tool = event.payload;
        queueStreamUpdate(tool.conversation_id, (batch) => {
          batch.tools.push(tool);
        });
      });

      const u6 = await listen<ResponseUsage>("agent-usage", (event) => {
        const u = event.payload;
        queueStreamUpdate(u.conversation_id, (batch) => {
          batch.usage = u;
        });
      });

      const u7 = await listen<ResponseThinkingText>("agent-thinking-text", (event) => {
        const { conversation_id, content } = event.payload;
        queueStreamUpdate(conversation_id, (batch) => {
          batch.thinkingText = batch.thinkingText
            ? `${batch.thinkingText}\n\n${content}`
            : content;
        });
      });

      // Permission request: the agent wants to run a tool and needs user approval.
      const u8 = await listen<ResponsePermissionRequest>("agent-permission-request", (event) => {
        const req = event.payload;
        flushStreamBatches(req.conversation_id);
        setAllConversations((prev) =>
          patchConversation(prev, req.conversation_id, (conv) => {
            const msgs = [...conv.messages];
            const last = msgs[msgs.length - 1];
            if (last && last.role === "assistant") {
              const existing = last.pendingPermissions ?? [];
              // Avoid duplicates (same requestId)
              if (!existing.some((p) => p.requestId === req.request_id)) {
                msgs[msgs.length - 1] = {
                  ...last,
                  pendingPermissions: [
                    ...existing,
                    { requestId: req.request_id, toolName: req.tool_name, input: req.input },
                  ],
                };
              }
            }
            return { ...conv, messages: msgs };
          }, convIndexRef),
        );
      });

      // A loop iteration is starting: open a real (streaming) conversation for
      // it so the existing agent-* listeners populate it live and it renders in
      // the sidebar, folded under its loop via the loopTaskId marker.
      const u9 = await listen<{
        task_id: string;
        task_name: string;
        iteration: number;
        conversation_id: string;
        workspace: string;
        engine: string;
        prompt: string;
      }>("loop-iteration-started", (event) => {
        const p = event.payload;
        const now = Date.now();
        const conv: Conversation = {
          id: p.conversation_id,
          title: i18n.t("loops.conversationTitle", { name: p.task_name, iteration: p.iteration }),
          createdAt: now,
          updatedAt: now,
          engine: normalizeLoopEngine(p.engine),
          loopTaskId: p.task_id,
          loopTaskName: p.task_name,
          messages: [
            { id: generateId(), role: "user", content: p.prompt, timestamp: now, status: "done" },
            { id: generateId(), role: "assistant", content: "", timestamp: now, status: "streaming" },
          ],
        };
        const wsId = p.workspace;
        convIndexRef.current.set(p.conversation_id, wsId);
        setAllConversations((prev) => {
          const list = prev[wsId] ?? [];
          const without = list.filter((c) => c.id !== conv.id);
          return { ...prev, [wsId]: [conv, ...without] };
        });
        setGeneratingIds((prev) => new Set(prev).add(p.conversation_id));
      });

      const u10 = await listen<ResponseSession>("agent-session", (event) => {
        const { conversation_id, session_id } = event.payload;
        setAllConversations((prev) =>
          patchConversation(prev, conversation_id, (conv) => {
            if (conv.externalSessionId === session_id) return conv;
            return { ...conv, externalSessionId: session_id };
          }, convIndexRef),
        );
      });

      // The agent replayed the loaded session's history before the turn began
      // (see `ReplayedTurn`). The page already shows the turns it sent; the
      // ones it is missing were typed into the session's native CLI terminal.
      // They are spliced in above the turn now in flight — that turn's user
      // message and streaming placeholder are the last two messages, and the
      // replay's own turns all predate them.
      const u11 = await listen<ResponseHistoryReplay>("agent-history-replay", (event) => {
        const { conversation_id, turns } = event.payload;
        if (turns.length === 0) return;
        setAllConversations((prev) =>
          patchConversation(prev, conversation_id, (conv) => {
            const missing = missingReplayedTurns(conv.messages, turns);
            if (missing.length === 0) return conv;
            const now = Date.now();
            const spliced: Message[] = missing.flatMap((turn, i) => {
              const at = now - (missing.length - i) * 1000;
              return [
                {
                  id: generateId(),
                  role: "user",
                  content: turn.user,
                  timestamp: at,
                  status: "done",
                },
                {
                  id: generateId(),
                  role: "assistant",
                  content: turn.assistant,
                  timestamp: at + 500,
                  status: "done",
                  ...(turn.thinking ? { thinking: turn.thinking } : {}),
                  ...(turn.tools.length > 0
                    ? {
                        tools: turn.tools.map((tool) => ({
                          id: tool.id,
                          name: tool.name ?? "tool",
                          status: tool.is_error ? "error" : "done",
                          ...(tool.input !== undefined && tool.input !== null
                            ? { rawInput: tool.input }
                            : {}),
                          ...(tool.result !== undefined && tool.result !== null
                            ? { result: tool.result }
                            : {}),
                        })),
                      }
                    : {}),
                },
              ];
            });
            // The in-flight turn (user message + streaming placeholder) is the
            // tail; everything before it is settled history.
            const tail = conv.messages.slice(-2);
            const settled = conv.messages.slice(0, -2);
            return { ...conv, messages: [...settled, ...spliced, ...tail] };
          }, convIndexRef),
        );
      });

      // ACP compaction lifecycle (`compaction_update`): in_progress shows a
      // "compacting…" state; completion marks the boundary for the chat
      // divider (so it renders before the first message at/after it), stores
      // the retained summary, and drops the stale occupancy snapshot — it
      // stays unknown until the next turn's usage arrives.
      const u12 = await listen<ResponseCompactStatus>("agent-compact-status", (event) => {
        const { conversation_id, status, summary } = event.payload;
        setAllConversations((prev) =>
          patchConversation(prev, conversation_id, (conv) => {
            if (status === "in_progress") {
              return { ...conv, compacting: true };
            }
            if (status !== "completed") {
              const failed: Conversation = { ...conv, compacting: false };
              if (status === "failed") failed.compactSummary = undefined;
              return failed;
            }
            return {
              ...conv,
              compacting: false,
              compactedAt: Date.now(),
              ...(summary ? { compactSummary: summary } : {}),
              messages: conv.messages.map((m, idx) =>
                idx === conv.messages.length - 1 && m.usage
                  ? { ...m, usage: { ...m.usage, contextTokens: undefined } }
                  : m,
              ),
            };
          }, convIndexRef),
        );
      });

      // ACP plan: the agent's execution plan, replaced wholesale each update.
      const u13 = await listen<ResponsePlan>("agent-plan", (event) => {
        const { conversation_id, entries } = event.payload;
        if (entries.length === 0) return;
        queueStreamUpdate(conversation_id, (batch) => {
          batch.plan = entries;
        });
      });

      // ACP notice: live fire-and-forget agent message.
      const u14 = await listen<ResponseNotice>("agent-notice", (event) => {
        const p = event.payload;
        queueStreamUpdate(p.conversation_id, (batch) => {
          batch.notices.push({
            severity: p.severity,
            title: p.title,
            description: p.description,
          });
        });
      });

      // ACP subagent association patch (title/description/state per child).
      const u15 = await listen<ResponseSubagent>("agent-subagent", (event) => {
        const p = event.payload;
        queueStreamUpdate(p.conversation_id, (batch) => {
          batch.subagentPatches.push(p);
        });
      });

      // ACP child-session event: streamed text/thinking/tool of a subagent.
      const u16 = await listen<ResponseSubagentActivity>("agent-subagent-activity", (event) => {
        const p = event.payload;
        queueStreamUpdate(p.conversation_id, (batch) => {
          const list = batch.subagentEvents.get(p.session_id) ?? [];
          list.push(p);
          batch.subagentEvents.set(p.session_id, list);
        });
      });

      // The agent titled its own session (Claude Code's AI summary, pushed a
      // few seconds into a session). Better than the first-words heuristic —
      // adopt it unless the user renamed the conversation.
      const u17 = await listen<ResponseSessionTitle>("agent-session-title", (event) => {
        const { conversation_id, title } = event.payload;
        adoptAgentTitle(conversation_id, title);
      });

      if (!mounted) { u1(); u2(); u3(); u4(); u6(); u7(); u8(); u9(); u10(); u11(); u12(); u13(); u14(); u15(); u16(); u17(); return; }
      unlistenRefs.current = [u1, u2, u3, u4, u6, u7, u8, u9, u10, u11, u12, u13, u14, u15, u16, u17];
    }

    setup();
    return () => {
      mounted = false;
      for (const fn of unlistenRefs.current) fn();
      unlistenRefs.current = [];
      batches.clear();
      streamFlushScheduledRef.current = false;
    };
  }, [queueStreamUpdate, flushStreamBatches, applyPendingOverrides, clearQueue, adoptAgentTitle]);

  const resolveTargetWorkspace = useCallback((preferredWorkspaceId?: string | null): string | null => {
    return preferredWorkspaceId ?? newConversationWorkspaceId ?? defaultWorkspacePath ?? activeWorkspaceId ?? sortedWorkspacesRef.current[0]?.id ?? null;
  }, [newConversationWorkspaceId, defaultWorkspacePath, activeWorkspaceId]);

  /** Ensure the workspace exists in the list (appending if new) and evict the
   *  least-active entries beyond MAX_STORED_WORKSPACES. `chosenPath` and the
   *  active/default workspaces are protected from eviction. Returns nothing —
   *  callers set active/conversation state around it. */
  const appendWorkspaceCapped = useCallback((chosenPath: string) => {
    const name = basename(chosenPath);
    const snapshot = allConversationsRef.current;
    const generating = generatingIdsRef.current;
    const protectedIds = new Set<string>([
      chosenPath,
      activeWorkspaceId ?? "",
      defaultWorkspacePath || "",
    ].filter(Boolean));
    setWorkspaces((prev) => {
      const next = prev.some((w) => w.path === chosenPath)
        ? prev
        : [...prev, { id: chosenPath, path: chosenPath, name }];
      return capWorkspaces(next, snapshot, generating, protectedIds);
    });
    // Evicted workspaces keep their conversation buckets — history is never lost.
    setAllConversations((prev) => ({ ...prev, [chosenPath]: prev[chosenPath] ?? [] }));
  }, [activeWorkspaceId, defaultWorkspacePath]);

  const addWorkspacePath = useCallback((path: string) => {
    const trimmed = path.trim();
    if (!trimmed) return "";
    appendWorkspaceCapped(trimmed);
    setActiveWorkspaceId(trimmed);
    setError(null);
    return trimmed;
  }, [appendWorkspaceCapped]);

  // Change the configured default working directory. Config-only: it persists
  // the choice and updates what `get_default_workspace_path` returns, but does
  // NOT move existing workspaces or conversations — the new default takes
  // effect when Pixie starts fresh with no workspaces added.
  const changeDefaultWorkspace = useCallback(async (newPath: string | null) => {
    try {
      await invoke("set_default_workspace_path", { path: newPath });
    } catch (e) {
      setError(typeof e === "string" ? e : String(e));
      return;
    }
    try {
      const resolved = await invoke<string>("get_default_workspace_path");
      setDefaultWorkspacePath(resolved);
    } catch { /* ignore */ }
  }, []);

  const createConversation = useCallback((
    workspaceId?: string,
    engine?: AgentEngineId,
    model?: string,
    metadata?: Partial<
      Pick<
        Conversation,
        | "mode"
        | "applicationPath"
        | "templateId"
        | "origin"
        | "interaction"
        | "botId"
        | "botName"
        | "botPersona"
        | "botAvatar"
        | "title"
      >
    >,
  ) => {
    // Reuse an existing draft (unbound, no messages) instead of stacking a
    // new one every click — the user's staged engine/model/workspace choices
    // in that draft are preserved. Metadata means the conversation is
    // purpose-built (e.g. a companion dispatch, a terminal session) — never
    // reuse for those, and never reuse a draft that already carries metadata.
    const drafts = allConversationsRef.current[UNBOUND_WORKSPACE_ID] ?? [];
    const reusable = metadata
      ? undefined
      : drafts.find(
          (c) =>
            c.messages.length === 0 &&
            !c.mode &&
            !c.applicationPath &&
            !c.templateId &&
            !c.origin &&
            !c.botId &&
            c.interaction !== "terminal" &&
            !generatingIdsRef.current.has(c.id),
        );
    if (reusable) {
      setActiveId(reusable.id);
      setError(null);
      return reusable.id;
    }

    const id = generateId();
    const conv: Conversation = {
      id,
      title: i18n.t("sidebar.newAgent"),
      messages: [],
      createdAt: Date.now(), updatedAt: Date.now(),
      engine: engine ?? defaultEngine,
      model,
      pendingWorkspaceId: workspaceId ?? newConversationWorkspaceId ?? undefined,
      ...metadata,
    };
    // Sync index immediately so `activeConversation` resolves on the next render.
    convIndexRef.current.set(id, UNBOUND_WORKSPACE_ID);
    setAllConversations((prev) => ({
      ...prev,
      [UNBOUND_WORKSPACE_ID]: [conv, ...(prev[UNBOUND_WORKSPACE_ID] ?? [])],
    }));
    setActiveId(id);
    setError(null);
    return id;
  }, [defaultEngine, newConversationWorkspaceId]);

  /** Bind a chosen workspace folder to the current context: register it in the
   *  list (capped), make it active, and — when the active conversation is still
   *  unbound — stage it as that conversation's workspace. Shared by the native
   *  folder picker and the recent-workspaces dropdown. */
  const applyWorkspaceChoice = useCallback((path: string) => {
    appendWorkspaceCapped(path);
    setActiveWorkspaceId(path);
    if (!activeId) {
      setNewConversationWorkspaceId(path);
      return;
    }
    const currentWsId = findWorkspaceForConversation(allConversationsRef.current, activeId, convIndexRef);
    if (currentWsId !== UNBOUND_WORKSPACE_ID) return;
    setAllConversations((prev) => ({
      ...prev,
      [UNBOUND_WORKSPACE_ID]: (prev[UNBOUND_WORKSPACE_ID] ?? []).map((conv) =>
        conv.id === activeId ? { ...conv, pendingWorkspaceId: path } : conv,
      ),
    }));
  }, [activeId, appendWorkspaceCapped]);

  const chooseActiveConversationWorkspace = useCallback(async () => {
    try {
      const path = await invoke<string | null>("select_workspace");
      if (!path) return;
      applyWorkspaceChoice(path);
    } catch {
      /* ignore cancelled picker */
    }
  }, [applyWorkspaceChoice]);

  /** Pick a workspace from the recent list (by its id = path). */
  const selectExistingWorkspace = useCallback((workspaceId: string) => {
    const ws = workspaces.find((w) => w.id === workspaceId);
    if (!ws) return;
    applyWorkspaceChoice(ws.path);
  }, [workspaces, applyWorkspaceChoice]);

  const switchConversation = useCallback((id: string, workspaceId?: string) => {
    const wsId =
      workspaceId ?? findWorkspaceForConversation(allConversationsRef.current, id, convIndexRef);
    if (wsId) setActiveWorkspaceId(wsId);
    setActiveId(id);
    setError(null);
  }, []);

  /** Show no conversation: the main column becomes the digital-human home.
   *  Whatever is generating keeps running in the background. */
  const clearActiveConversation = useCallback(() => {
    setActiveId(null);
  }, []);

  const renameConversation = useCallback((id: string, newTitle: string) => {
    const wsId = findWorkspaceForConversation(allConversationsRef.current, id, convIndexRef);
    if (!wsId) return;
    setAllConversations((prev) => ({
      ...prev,
      [wsId]: (prev[wsId] ?? []).map((c) =>
        c.id === id ? { ...c, title: newTitle, titleSource: "user" } : c
      ),
    }));
    // Title is persisted via the debounced history save (setHistory in the persist effect).
  }, []);

  /** A digital human was renamed or given a new avatar. Conversations carry
   *  its name and avatar as a snapshot (they outlive it), so every one of them
   *  is re-stamped and stays in step with the sidebar and the home cards. */
  const restampBot = useCallback((bot: Pick<Bot, "id" | "name" | "avatar">) => {
    setAllConversations((prev) => {
      let changed = false;
      const next: Record<string, Conversation[]> = {};
      for (const [wsId, convs] of Object.entries(prev)) {
        const stamped = convs.map((conv) => {
          const avatar = bot.avatar ?? undefined;
          if (conv.botId !== bot.id || (conv.botName === bot.name && conv.botAvatar === avatar)) {
            return conv;
          }
          return { ...conv, botName: bot.name, botAvatar: avatar };
        });
        changed ||= stamped.some((conv, i) => conv !== convs[i]);
        next[wsId] = stamped;
      }
      return changed ? next : prev;
    });
  }, []);

  const setConversationModel = useCallback((id: string, model: string | undefined) => {
    const wsId = findWorkspaceForConversation(allConversationsRef.current, id, convIndexRef);
    if (!wsId) return;

    // Update frontend state.
    setAllConversations((prev) => ({
      ...prev,
      [wsId]: (prev[wsId] ?? []).map((c) =>
        c.id === id ? { ...c, model } : c
      ),
    }));

    // While a turn is streaming, the backend call would kill the live
    // persistent session (update_conversation_model respawns it), truncating
    // the in-flight reply. Defer the backend sync to turn completion instead —
    // the UI already shows the new choice, and it takes effect next turn.
    if (generatingIdsRef.current.has(id)) {
      const pending = pendingOverridesRef.current.get(id) ?? {};
      pendingOverridesRef.current.set(id, { ...pending, model });
      return;
    }

    // Notify the backend so it can update the model override and kill any
    // existing persistent session (the next send_message will respawn with
    // the new model). Roll back the optimistic state if the backend rejects.
    const conv = allConversationsRef.current[wsId]?.find((c) => c.id === id);
    const engine = conv?.engine;
    const prevModel = conv?.model;
    invoke("update_conversation_model", {
      conversationId: id,
      model: model ?? null,
      engine: engine ?? null,
    }).catch((e) => {
      console.error("[setConversationModel] backend call failed:", e);
      setAllConversations((prev) => ({
        ...prev,
        [wsId]: (prev[wsId] ?? []).map((c) =>
          c.id === id ? { ...c, model: prevModel } : c
        ),
      }));
    });
  }, []);

  /** Switch a conversation to a different engine. The per-conversation model
   *  override is cleared (it belongs to the old engine's model space). The
   *  backend call rebinds the engine and kills any persistent session so the
   *  next send_message respawns under the new engine. */
  const setConversationEngine = useCallback((id: string, engine: AgentEngineId) => {
    const wsId = findWorkspaceForConversation(allConversationsRef.current, id, convIndexRef);
    if (!wsId) return;

    // Same deferral as setConversationModel: don't kill the live session
    // mid-turn; apply the switch when the turn finishes.
    if (generatingIdsRef.current.has(id)) {
      setAllConversations((prev) => ({
        ...prev,
        [wsId]: (prev[wsId] ?? []).map((c) =>
          c.id === id ? { ...c, engine, model: undefined } : c
        ),
      }));
      pendingOverridesRef.current.set(id, { engine, model: undefined });
      return;
    }

    const prevConv = allConversationsRef.current[wsId]?.find((c) => c.id === id);
    const prevEngine = prevConv?.engine;
    const prevModel = prevConv?.model;
    setAllConversations((prev) => ({
      ...prev,
      [wsId]: (prev[wsId] ?? []).map((c) =>
        c.id === id ? { ...c, engine, model: undefined } : c
      ),
    }));

    // Roll back the optimistic switch if the backend rejects, otherwise the
    // UI would show the new engine while send_message still uses the old one.
    invoke("update_conversation_model", {
      conversationId: id,
      model: null,
      engine,
    }).catch((e) => {
      console.error("[setConversationEngine] backend call failed:", e);
      if (!prevConv || !prevEngine) return;
      setAllConversations((prev) => ({
        ...prev,
        [wsId]: (prev[wsId] ?? []).map((c) =>
          c.id === id ? { ...c, engine: prevEngine, model: prevModel } : c
        ),
      }));
    });
  }, []);

  /** Show or hide the native-CLI pane on this conversation. The page keeps
   *  working either way; the flag is only which pane is open. */
  const setConversationInteraction = useCallback((id: string, interaction: "acp" | "terminal") => {
    const wsId = findWorkspaceForConversation(allConversationsRef.current, id, convIndexRef);
    if (!wsId) return;
    setAllConversations((prev) => ({
      ...prev,
      [wsId]: (prev[wsId] ?? []).map((c) =>
        c.id === id
          ? { ...c, interaction: interaction === "terminal" ? "terminal" : undefined }
          : c
      ),
    }));
  }, []);

  const deleteConversation = useCallback((id: string, workspaceId?: string) => {
    let wsId =
      workspaceId ?? findWorkspaceForConversation(allConversationsRef.current, id, convIndexRef);
    // Sidebar rows for draft sessions carry the RESOLVED workspace id, but the
    // draft itself lives in the unbound bucket — fall back to it.
    if (!wsId || !(allConversationsRef.current[wsId] ?? []).some((c) => c.id === id)) {
      if ((allConversationsRef.current[UNBOUND_WORKSPACE_ID] ?? []).some((c) => c.id === id)) {
        wsId = UNBOUND_WORKSPACE_ID;
      }
    }
    if (!wsId) return;
    convIndexRef.current.delete(id);
    setAllConversations((prev) => ({
      ...prev,
      [wsId]: (prev[wsId] ?? []).filter((c) => c.id !== id),
    }));
    // A deleted conversation's queue goes with it.
    setMessageQueues((prev) => {
      if (!(id in prev)) return prev;
      const next = { ...prev };
      delete next[id];
      messageQueuesRef.current = next;
      return next;
    });
    // Removal is persisted via the debounced history save (setHistory in the persist effect).
    if (activeId === id) {
      setActiveId(null);
      setError(null);
    }
  }, [activeId]);

  const sendMessage = useCallback(
    async (content: string, convIdOverride?: string, images?: string[]) => {
      if (!content.trim() && !(images && images.length > 0)) return;

      let convId = convIdOverride ?? activeId;
      let wsId = convId
        ? findWorkspaceForConversation(allConversationsRef.current, convId, convIndexRef)
        : null;

      if (!convId) {
        wsId = resolveTargetWorkspace();
        if (!wsId) return;
        convId = generateId();
        // Same rule as the sidebar's "new" button: the preferred engine when it
        // is installed, else the first installed agent — so a first message
        // never opens on an agent whose CLI is gone.
        const conv: Conversation = {
          id: convId, title: generateTitle(content), messages: [],
          createdAt: Date.now(), updatedAt: Date.now(),
          engine: pickDefaultEngine(defaultEngine, installedEngineIds),
        };
        // Sync index immediately so `activeConversation` resolves on the next render.
        convIndexRef.current.set(convId, wsId);
        setAllConversations((prev) => ({
          ...prev,
          [wsId!]: [conv, ...(prev[wsId!] ?? [])],
        }));
        setActiveWorkspaceId(wsId);
        setActiveId(convId);
        activeIdRef.current = convId;
      }

      if (!wsId) {
        wsId = findWorkspaceForConversation(allConversationsRef.current, convId, convIndexRef);
      }
      if (!wsId) return;

      const existingConv = allConversationsRef.current[wsId]?.find((c) => c.id === convId);
      if (wsId === UNBOUND_WORKSPACE_ID) {
        const boundWsId = resolveTargetWorkspace(existingConv?.pendingWorkspaceId);
        if (!boundWsId) return;
        wsId = boundWsId;
        convIndexRef.current.set(convId, boundWsId);
        setAllConversations((prev) => {
          const unbound = prev[UNBOUND_WORKSPACE_ID] ?? [];
          const pending = unbound.find((c) => c.id === convId);
          if (!pending) return prev;
          return {
            ...prev,
            [UNBOUND_WORKSPACE_ID]: unbound.filter((c) => c.id !== convId),
            [boundWsId]: [
              { ...pending, pendingWorkspaceId: undefined },
              ...(prev[boundWsId] ?? []),
            ],
          };
        });
        setActiveWorkspaceId(boundWsId);
        setNewConversationWorkspaceId(null);
      }

      const userMsg: Message = {
        id: generateId(), role: "user", content,
        timestamp: Date.now(), status: "done",
        images: images && images.length > 0 ? images : undefined,
      };
      const assistantMsg: Message = {
        id: generateId(), role: "assistant", content: "",
        timestamp: Date.now(), status: "streaming",
      };

      setAllConversations((prev) => ({
        ...prev,
        [wsId!]: (prev[wsId!] ?? []).map((conv) => {
          if (conv.id !== convId) return conv;
          const isFirst = conv.messages.length === 0;
          return {
            ...conv,
            title: isFirst ? generateTitle(content) : conv.title,
            messages: [...conv.messages, userMsg, assistantMsg],
            updatedAt: Date.now(),
            freshSession: undefined,
          };
        }),
      }));

      setGeneratingIds((prev) => new Set(prev).add(convId!));
      setError(null);

      const currentConv =
        (wsId ? allConversationsRef.current[wsId]?.find((c) => c.id === convId) : undefined) ??
        existingConv;
      const engine = currentConv?.engine ?? defaultEngine;
      const convModel = currentConv?.model || undefined;
      const externalSessionId = currentConv?.externalSessionId || undefined;
      // Only --resume when a prior turn completed successfully on the backend.
      // Using user-message count alone breaks retries: after a failed first
      // attempt (spawn error / no CodeBuddy session) we'd pass --resume and get
      // "No conversation found with session ID".
      // "New session" forces the first post-reset send to spawn fresh
      // (--session-id), not --resume into an empty/nonexistent transcript.
      const forceFresh = freshSessionSendsRef.current.delete(convId!);
      const isContinue =
        !forceFresh &&
        (currentConv
          ? currentConv.messages.some((m) => m.role === "assistant" && m.status === "done") &&
            !currentConv.freshSession
          : false);
      // Synchronously clear the marker on the (possibly stale) ref object too:
      // a queued follow-up send reads this object before the agent-done patch
      // commits, and must resume rather than re-spawn fresh over the same id.
      if (currentConv?.freshSession) currentConv.freshSession = undefined;

      // Persona for engines that take one: a digital human's conversation
      // gets that digital human's prompt, other conversations the global
      // system prompt. Only sent on a FRESH session's first turn — builtin
      // consumes it at session creation, ACP prefixes it onto the prompt, and
      // both would re-apply it mid-conversation otherwise.
      const wantsPersona = forceFresh || !isContinue;
      // The prompt is read from the digital human as it is NOW, so an edit
      // made before the first turn — or before an explicit session reset —
      // applies to this conversation. The snapshot stamped at creation is
      // the fallback for a digital human that has since been deleted.
      const liveBot = currentConv?.botId
        ? botsRef.current.find((b) => b.id === currentConv.botId)
        : undefined;
      const personaText = wantsPersona
        ? liveBot
          ? botPrompt(liveBot, i18n.t.bind(i18n))
          : currentConv?.botPersona !== undefined
            ? currentConv.botPersona.trim() || undefined
            : getConfig().systemPrompt?.trim() || undefined
        : undefined;

      // Ensure backend cwd matches the conversation's workspace before spawning.
      await invoke("set_active_workspace", { path: wsId }).catch(() => {});

      try {
        await invoke("send_message", {
          message: content,
          conversationId: convId,
          engine,
          isContinue,
          model: convModel,
          sessionId: externalSessionId,
          ...(personaText ? { persona: personaText } : {}),
          // Omit when empty so the backend's Option<Vec> deserializes to None.
          ...(images && images.length > 0 ? { images } : {}),
        });
      } catch (e) {
        const failMsg = typeof e === "string" ? e : String(e);
        setError(failMsg);
        setGeneratingIds((prev) => {
          const next = new Set(prev);
          next.delete(convId!);
          return next;
        });
        setAllConversations((prev) =>
          patchConversation(prev, convId!, (conv) => {
            const msgs = [...conv.messages];
            const last = msgs[msgs.length - 1];
            if (last && last.role === "assistant") {
              msgs[msgs.length - 1] = { ...last, status: "error", errorText: failMsg };
            }
            return { ...conv, messages: msgs };
          }, convIndexRef),
        );
        // The invoke itself failed (e.g. command error): nothing will stream,
        // so the queue must not sit waiting for an agent-done that never comes.
        clearQueue(convId!);
      }
    },
    [activeId, resolveTargetWorkspace, clearQueue, defaultEngine, installedEngineIds],
  );

  /** Retry after a failed turn: drops the failed assistant reply and the user
 *  message that triggered it, then resends the same content + images through
 *  sendMessage (which appends fresh messages and clears the error banner).
 *  No-op unless the conversation actually ends in a failed assistant turn. */
  const retryFailedMessage = useCallback(
    async (convId: string) => {
      const wsId = findWorkspaceForConversation(allConversationsRef.current, convId, convIndexRef);
      if (!wsId) return;
      const conv = allConversationsRef.current[wsId]?.find((c) => c.id === convId);
      if (!conv) return;
      const msgs = conv.messages;
      const last = msgs[msgs.length - 1];
      if (!last || last.role !== "assistant" || last.status !== "error") return;

      // Find the user message that triggered the failed reply.
      let userIdx = -1;
      for (let i = msgs.length - 2; i >= 0; i--) {
        if (msgs[i].role === "user") {
          userIdx = i;
          break;
        }
      }
      if (userIdx < 0) return;
      const userMsg = msgs[userIdx];

      // Trim the failed turn; sendMessage re-appends a fresh user + assistant
      // pair. Functional updaters queue in order, so the append lands on the
      // trimmed state even though allConversationsRef is still stale here.
      setAllConversations((prev) => ({
        ...prev,
        [wsId]: (prev[wsId] ?? []).map((c) =>
          c.id === convId ? { ...c, messages: msgs.slice(0, userIdx) } : c,
        ),
      }));
      setGeneratingIds((prev) => {
        const next = new Set(prev);
        next.delete(convId);
        return next;
      });
      // Retrying is an explicit restart — staged messages don't carry over.
      clearQueue(convId);

      await sendMessage(userMsg.content, convId, userMsg.images);
    },
    [sendMessage, clearQueue],
  );

  const stopGeneration = useCallback(async (convId?: string) => {
    const targetId = convId ?? activeId;
    if (!targetId) return;
    // Interrupting discards the queue: the user chose to re-take control, so
    // anything staged for auto-send should not fire afterwards.
    clearQueue(targetId);
    try {
      await invoke("stop_generation", { conversationId: targetId });
    } catch { /* ignore */ }
    setGeneratingIds((prev) => {
      const next = new Set(prev);
      next.delete(targetId);
      return next;
    });
    setAllConversations((prev) =>
      patchConversation(prev, targetId, (conv) => {
        const msgs = [...conv.messages];
        const last = msgs[msgs.length - 1];
        if (last && last.role === "assistant" && last.status === "streaming") {
          msgs[msgs.length - 1] = { ...last, status: "done", timestamp: Date.now() };
        }
        return { ...conv, messages: msgs };
      }, convIndexRef),
    );
  }, [activeId, clearQueue]);

  /** Kill the live session and rebind to a fresh CLI session: the next message
   *  starts with empty context while the chat display/history stays intact.
   *  Works for every ACP agent and the builtin engine. */
  const resetSession = useCallback(async (convId?: string) => {
    const targetId = convId ?? activeId;
    if (!targetId) return;
    if (generatingIdsRef.current.has(targetId)) return;
    try {
      const newId = await invoke<string | null>("reset_session", { conversationId: targetId });
      freshSessionSendsRef.current.add(targetId);
      setAllConversations((prev) =>
        patchConversation(prev, targetId, (conv) => ({
          ...conv,
          externalSessionId: newId ?? undefined,
          freshSession: true,
        }), convIndexRef),
      );
    } catch (e) {
      setError(typeof e === "string" ? e : String(e));
    }
  }, [activeId]);

  // ---- Message queue (per conversation) ------------------------------------
  // See the state block near the top for the model. enqueueMessage and the
  // drain ref live here (they depend on sendMessage, defined above);
  // clearQueue/isLoopConversation are hoisted ABOVE the event-listener effect
  // (they are referenced from its callbacks).

  const removeQueuedMessage = useCallback((convId: string, msgId: string) => {
    setMessageQueues((prev) => {
      const queue = prev[convId];
      if (!queue) return prev;
      const next = { ...prev, [convId]: queue.filter((m) => m.id !== msgId) };
      messageQueuesRef.current = next;
      return next;
    });
  }, []);

  /** Submit a message: if the conversation is streaming, it queues; otherwise
   *  it sends immediately (fast path — identical to plain sendMessage). */
  const enqueueMessage = useCallback(
    (content: string, images?: string[], convIdOverride?: string) => {
      const convId = convIdOverride ?? activeIdRef.current;
      if (!convId) return;
      if (isLoopConversation(convId)) return; // loops: keep the old hard block
      if (!generatingIdsRef.current.has(convId)) {
        void sendMessage(content, convIdOverride ? convId : undefined, images);
        return;
      }
      setMessageQueues((prev) => {
        const next = {
          ...prev,
          [convId]: [...(prev[convId] ?? []), { id: generateId(), content, images }],
        };
        messageQueuesRef.current = next;
        return next;
      });
    },
    [sendMessage, isLoopConversation],
  );

  /** Sent from the agent-done listener (via ref, so the listener never needs
   *  to re-subscribe): shifts the queue head and sends it as the next turn.
   *  Assigned in an effect (never during render) and kept fresh whenever its
   *  dependencies change. */
  useEffect(() => {
    drainNextQueuedRef.current = (convId: string) => {
      if (drainingRef.current.has(convId)) return; // double-fire guard
      const queue = messageQueuesRef.current[convId];
      if (!queue || queue.length === 0) return;
      // Loop conversations never drain (belt & suspenders — enqueue blocks too).
      if (isLoopConversation(convId)) {
        clearQueue(convId);
        return;
      }
      const [next, ...rest] = queue;
      drainingRef.current.add(convId);
      const updated = { ...messageQueuesRef.current };
      if (rest.length > 0) updated[convId] = rest;
      else delete updated[convId];
      messageQueuesRef.current = updated;
      setMessageQueues(updated);
      // The next turn re-adds the conv to generatingIds inside sendMessage; the
      // marker is only for THIS drain tick, so a duplicate agent-done arriving
      // before the new turn starts cannot double-send.
      requestAnimationFrame(() => drainingRef.current.delete(convId));
      void sendMessage(next.content, convId, next.images);
    };
  }, [sendMessage, isLoopConversation, clearQueue]);

  const respondPermission = useCallback(
    async (convId: string, requestId: string, allow: boolean) => {
      try {
        await invoke("respond_permission", {
          conversationId: convId,
          allow,
        });
      } catch (e) {
        console.error("[respondPermission] failed:", e);
      }
      // Remove the pending permission from the message
      setAllConversations((prev) =>
        patchConversation(prev, convId, (conv) => {
          const msgs = [...conv.messages];
          const last = msgs[msgs.length - 1];
          if (last && last.role === "assistant" && last.pendingPermissions) {
            msgs[msgs.length - 1] = {
              ...last,
              pendingPermissions: last.pendingPermissions.filter(
                (p) => p.requestId !== requestId,
              ),
            };
          }
          return { ...conv, messages: msgs };
        }, convIndexRef),
    );
  },
  [],
);

  const clearError = useCallback(() => { setError(null); }, []);

  const addScheduledRun = useCallback((run: TaskRunRecord) => {
    const startedMs = Date.parse(run.started_at) || Date.now();
    const finishedMs = Date.parse(run.finished_at) || startedMs;
    const conv: Conversation = {
      id: run.id,
      title: run.task_name || generateTitle(run.prompt),
      createdAt: startedMs,
      updatedAt: finishedMs,
      engine: "builtin",
      messages: [
        { id: generateId(), role: "user", content: run.prompt, timestamp: startedMs },
        {
          id: generateId(),
          role: "assistant",
          // A failed run shows the reason the backend recorded, when it has one.
          content:
            run.result ||
            run.error ||
            (run.status === "error" ? i18n.t("common.failed") : i18n.t("common.noOutput")),
          timestamp: finishedMs,
          status: run.status === "error" ? "error" : "done",
        },
      ],
    };
    const wsId = run.workspace;
    setAllConversations((prev) => {
      const list = prev[wsId] ?? [];
      const without = list.filter((c) => c.id !== conv.id);
      return { ...prev, [wsId]: [conv, ...without] };
    });
    setGeneratingIds((prev) => {
      const next = new Set(prev);
      next.delete(conv.id);
      return next;
    });
  }, []);

  const addRunningTask = useCallback(
    (opts: { id: string; taskName: string; prompt: string; workspace: string }) => {
      const now = Date.now();
      const conv: Conversation = {
        id: opts.id,
        title: opts.taskName || generateTitle(opts.prompt),
        createdAt: now,
        updatedAt: now,
        engine: "builtin",
        messages: [
          { id: generateId(), role: "user", content: opts.prompt, timestamp: now, status: "done" },
          { id: generateId(), role: "assistant", content: i18n.t("chat.taskRunning"), timestamp: now, status: "streaming" },
        ],
      };
      setAllConversations((prev) => {
        const list = prev[opts.workspace] ?? [];
        const without = list.filter((c) => c.id !== conv.id);
        return { ...prev, [opts.workspace]: [conv, ...without] };
      });
      setGeneratingIds((prev) => new Set(prev).add(conv.id));
      setActiveWorkspaceId(opts.workspace);
      setActiveId(conv.id);
      setError(null);
    },
    [],
  );

  const refreshEngineStatuses = useCallback(async () => {
    try {
      const { engines: fresh, installReminder: reminder } =
        await invoke<EnginesStatus>("check_engines_available");
      // A just-finished install changes the grid; the reminder follows it.
      setInstallReminder(reminder);
      setEngineStatuses((prev) => {
        if (!prev) return fresh;
        // Preserve the probed auth_state across a cheap binary re-check, so
        // clicking "Refresh" doesn't wipe the login status back to "unknown".
        // Only reset to unknown when availability actually changed.
        return fresh.map((s) => {
          const old = prev.find((p) => p.id === s.id);
          if (old && old.available === s.available) {
            return { ...s, auth_state: old.auth_state, probe_error: old.probe_error };
          }
          return s;
        });
      });
    } catch {
      setEngineStatuses(null);
    }
  }, []);

  /** Run a readiness ping probe for one engine and merge the result into the
   *  statuses. A `ready` outcome is persisted into `knownReadyEngines` (and any
   *  prior failure record cleared) so the user skips the probe next launch; a
   *  non-ready outcome clears `knownReadyEngines` and records a failure
   *  timestamp so the auto-probe effect backs off instead of re-probing every
   *  launch.
   *
   *  Probes are serialized: each one spawns the agent's CLI and sends a real
   *  prompt, so only one runs at a time and the rest wait their turn. */
  const probeQueueRef = useRef<Promise<unknown>>(Promise.resolve());

  const probeEngineStatus = useCallback((engineId: AgentEngineId) => {
    setProbingEngineIds((prev) => new Set(prev).add(engineId));
    const run = probeQueueRef.current.then(async () => {
      try {
        // Race the backend probe against a frontend deadline. The backend has its
        // own 50s timeout, but if the invoke is dropped (e.g. dev HMR remount)
        // the await would never resolve and the spinner would spin forever.
        const status = await Promise.race([
          invoke<EngineStatus>("probe_engine", { engine: engineId }),
          new Promise<EngineStatus>((_, reject) =>
            setTimeout(() => reject(new Error("probe deadline")), 60_000),
          ),
        ]);
        setEngineStatuses((prev) =>
          (prev ?? []).map((s) => (s.id === engineId ? status : s)),
        );
        setKnownReadyEngines((prev) => {
          const has = prev.includes(engineId);
          if (status.auth_state === "ready") {
            if (has) return prev;
            const next = [...prev, engineId];
            updateConfig({ knownReadyEngines: next });
            return next;
          }
          if (has) {
            const next = prev.filter((e) => e !== engineId);
            updateConfig({ knownReadyEngines: next });
            return next;
          }
          return prev;
        });
        setEngineProbeFailures((prev) => {
          if (status.auth_state === "ready") {
            if (!(engineId in prev)) return prev;
            const next = { ...prev };
            delete next[engineId];
            updateConfig({ engineProbeFailures: next });
            return next;
          }
          const next = {
            ...prev,
            [engineId]: { at: Date.now(), state: status.auth_state ?? "error" },
          };
          updateConfig({ engineProbeFailures: next });
          return next;
        });
      } catch (e) {
        console.error("[probe_engine] failed", engineId, e);
        // Probe didn't resolve (dropped / deadline) — settle the row so the
        // user can retry, instead of spinning forever.
        setEngineStatuses((prev) =>
          (prev ?? []).map((s) =>
            s.id === engineId
              ? { ...s, auth_state: "no_response", probe_error: i18n.t("engineSetup.messages.probeNoResponse") }
              : s,
          ),
        );
        setEngineProbeFailures((prev) => {
          const next = { ...prev, [engineId]: { at: Date.now(), state: "no_response" as AuthState } };
          updateConfig({ engineProbeFailures: next });
          return next;
        });
      }
    }).finally(() => {
      setProbingEngineIds((prev) => {
        if (!prev.has(engineId)) return prev;
        const next = new Set(prev);
        next.delete(engineId);
        return next;
      });
    });
    // Keep the queue alive regardless of how this probe ended.
    probeQueueRef.current = run.catch(() => undefined);
    return run.then(() => undefined);
  }, []);

  /** True when an engine recently failed a non-auth probe and the auto-probe
   *  effect should leave it alone this launch (rather than re-run an expensive
   *  probe). Auth failures are excluded: they're cheap and self-heal on login. */
  const isProbeBackedOff = useCallback(
    (engineId: AgentEngineId) => {
      const fail = engineProbeFailures[engineId];
      if (!fail) return false;
      if (fail.state === "not_authenticated") return false;
      return Date.now() - fail.at < PROBE_FAILURE_BACKOFF_MS;
    },
    [engineProbeFailures],
  );

  /** One-click login: spawn the engine's login command (opens a browser).
   *  Resolves null when the flow started, else the backend's message — e.g.
   *  an agent that only signs in interactively gets an instruction to show
   *  rather than a silently swallowed error. */
  const engineLogin = useCallback(async (engineId: AgentEngineId): Promise<string | null> => {
    try {
      await invoke("engine_login", { engine: engineId });
      return null;
    } catch (e) {
      console.error("[engine_login] failed", engineId, e);
      return String(e);
    }
  }, []);

  /** One-click install: run the engine's install command, then (on success)
   *  re-check the binary so the card flips to 已安装 and the probe effect picks
   *  it up. Returns { success, output } so the caller can show errors. */
  const installEngine = useCallback(
    async (engineId: AgentEngineId): Promise<{ success: boolean; output: string }> => {
      const res = await invoke<{ success: boolean; output: string }>("install_engine", {
        engine: engineId,
      });
      if (res.success) {
        await refreshEngineStatuses();
      }
      return res;
    },
    [refreshEngineStatuses],
  );

  const anyEngineAvailable = (engineStatuses ?? []).some((s) => s.available);

  /** At least one engine is logged in and working (or was last session — see
   *  knownReadyEngines). Informational: nothing is gated on it. The splash
   *  waits only for the cheap binary check (`engineStatuses !== null`) — the
   *  question "can I start?" is answered by "installed", and readiness shows
   *  up as a note while probes settle. */
  const anyEngineReady = (engineStatuses ?? []).some(
    (s) => s.available && (s.auth_state === "ready" || knownReadyEngines.includes(s.id)),
  );

  return {
    unifiedConversations,
    activeConversation,
    activeConversationWorkspaceId,
    activeId,
    isGenerating,
    generatingIds,
    engineStatuses,
    installReminder,
    anyEngineAvailable,
    defaultEngine,
    setDefaultEngine,
    defaultWorkspacePath,
    changeDefaultWorkspace,
    workspaces: sortedWorkspaces,
    recentWorkspaces,
    activeWorkspace,
    activeWorkspaceId,
    newConversationWorkspaceId,
    chooseActiveConversationWorkspace,
    selectExistingWorkspace,
    error,
    addWorkspacePath,
    createConversation,
    switchConversation,
    clearActiveConversation,
    renameConversation,
    restampBot,
    setConversationModel,
    setConversationEngine,
    setConversationInteraction,
    deleteConversation,
    sendMessage,
    retryFailedMessage,
    stopGeneration,
    respondPermission,
    resetSession,
    adoptAgentTitle,
    refreshEngineStatuses,
    probeEngineStatus,
    engineLogin,
    installEngine,
    anyEngineReady,
    /** Selectable now (installed): what the pickers list. */
    installedEngineIds,
    /** Probed ready now or in an earlier session: what the hints trust. */
    readyEngineIds,
    knownReadyEngines,
    probingEngineIds,
    isProbeBackedOff,
    clearError,
    addScheduledRun,
    addRunningTask,
    // Message queue (per conversation)
    messageQueues,
    enqueueMessage,
    clearQueue,
    removeQueuedMessage,
  };
}
