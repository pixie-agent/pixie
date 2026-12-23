import { useState, useMemo, useRef, useEffect, useCallback, memo, type ReactNode } from "react";
import { useTranslation } from "../hooks/useTranslation";
import { relativeTime as formatRelativeTime, engineLabel } from "../lib/i18nFormat";
import type { ConversationEntry } from "../hooks/useChat";
import type { Bot, Conversation, WorkspaceState, AgentEngineId, LoopTask } from "../types";
import { pickDefaultEngine } from "../types";
import { useDragRegion } from "../hooks/useDragRegion";
import EngineBadge from "./EngineBadge";
import WorkspaceFilterDropdown from "./WorkspaceFilterDropdown";
import BotAvatar from "./BotAvatar";
import { lastActiveAt, sortHumans } from "../lib/humans";

interface SidebarProps {
  entries: ConversationEntry[];
  workspaces: WorkspaceState[];
  activeId: string | null;
  generatingIds: Set<string>;
  onSelect: (id: string, workspaceId: string) => void;
  onNew: (opts?: { workspaceId?: string; engine?: AgentEngineId; model?: string }) => void;
  onDelete: (id: string, workspaceId: string) => void;
  onRename: (id: string, newTitle: string) => void;
  onOpenSettings: () => void;
  onOpenTasks: () => void;
  onOpenLoops: () => void;
  onOpenSkills: () => void;
  onOpenApplications: () => void;
  isOpen: boolean;
  onClose: () => void;
  defaultEngine: AgentEngineId;
  /** Engine ids selectable right now (installed + builtin); the New chat
   *  button falls back to these when the preferred engine is not installed. */
  installedEngineIds: AgentEngineId[];
  defaultWorkspacePath: string;
  /** Active loop tasks — used to group loop-iteration conversations in the sidebar. */
  loopTasks: LoopTask[];
  /** The digital humans: all of them, also the ones without a conversation yet. */
  bots: Bot[];
  /** False until the first read of the digital humans has settled. */
  botsLoaded: boolean;
  /** Why that read failed (the previous list is still shown). */
  botsError: string | null;
  /** The main column is showing the digital-human home. */
  humansOpen: boolean;
  onRetryHumans: () => void;
  /** Show the digital-human home in the main column. */
  onOpenHumans: () => void;
  onCreateHuman: () => void;
  /** Continue the latest conversation with this digital human, or open a new one. */
  onSelectHuman: (botId: string) => void;
  onNewHumanConversation: (botId: string) => void;
  onEditHuman: (botId: string) => void;
}

const FOCUS_RING = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]";
const ROW_ACTION =
  "rounded-md p-1 text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)]";

/** Shared empty list: a stable reference for rows without conversations, so
 *  their memo is not defeated by a fresh `[]` on every render. */
const EMPTY_LIST: ConversationEntry[] = [];

function workspaceName(workspaces: WorkspaceState[], id: string): string {
  return workspaces.find((w) => w.id === id)?.name ?? id.split("/").pop() ?? id;
}

/** Sessions updated within this window stay in the Active section. */
const ACTIVE_THRESHOLD_MS = 7 * 24 * 60 * 60 * 1000;

function isActiveEntry(entry: ConversationEntry, generatingIds: Set<string>): boolean {
  if (generatingIds.has(entry.conversation.id)) return true;
  return Date.now() - entry.conversation.updatedAt < ACTIVE_THRESHOLD_MS;
}

function sortEntries(entries: ConversationEntry[], generatingIds: Set<string>): ConversationEntry[] {
  return [...entries].sort((a, b) => {
    const aRun = generatingIds.has(a.conversation.id);
    const bRun = generatingIds.has(b.conversation.id);
    if (aRun !== bRun) return aRun ? -1 : 1;
    return b.conversation.updatedAt - a.conversation.updatedAt;
  });
}

const ConversationRow = memo(function ConversationRow({
  conv,
  workspaceId,
  workspaceLabel,
  withBot,
  isActive,
  isGenerating,
  onSelect,
  onDelete,
  onRename,
}: {
  /** Props are split (conv + workspaceId, not the entry wrapper) so that
   *  stream flushes — which rebuild entry objects but preserve conversation
   *  refs for non-streaming chats — don't invalidate this memo. */
  conv: Conversation;
  workspaceId: string;
  workspaceLabel?: string;
  /** Name the digital human this conversation belongs to (avatar + name).
   *  Off under its digital human's row, where the name is already known. */
  withBot?: boolean;
  isActive: boolean;
  isGenerating: boolean;
  onSelect: (id: string, workspaceId: string) => void;
  onDelete: (id: string, workspaceId: string) => void;
  onRename: (id: string, newTitle: string) => void;
}) {
  const { t, currentLanguage } = useTranslation();
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [editing, setEditing] = useState(false);
  const [editValue, setEditValue] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);
  const botChip = withBot && conv.botId ? { name: conv.botName ?? "", avatar: conv.botAvatar } : null;

  const startEditing = () => {
    setEditValue(conv.title);
    setEditing(true);
    setTimeout(() => inputRef.current?.select(), 0);
  };

  const commitEdit = () => {
    const trimmed = editValue.trim();
    if (trimmed && trimmed !== conv.title) {
      onRename(conv.id, trimmed);
    }
    setEditing(false);
  };

  return (
    <div
      onClick={() => { setConfirmDelete(false); if (!editing) onSelect(conv.id, workspaceId); }}
      className={`
        group flex items-center gap-2 px-3 py-2.5 rounded-lg cursor-pointer mb-0.5
        transition-colors
        ${
          isActive
            ? "bg-[var(--bg-tertiary)] text-[var(--text-primary)]"
            : "text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)]/40"
        }
      `}
    >
      <div className="flex-1 min-w-0">
        <div className="flex items-center gap-1.5">
          {isGenerating && (
            <span className="shrink-0 w-2 h-2 rounded-full bg-green-400 animate-pulse" title={t('sidebar.generating')} />
          )}
          {botChip && <BotAvatar name={botChip.name} avatar={botChip.avatar} size="xs" />}
          {editing ? (
            <input
              ref={inputRef}
              type="text"
              value={editValue}
              onChange={(e) => setEditValue(e.target.value)}
              onBlur={commitEdit}
              onKeyDown={(e) => {
                if (e.key === "Enter") commitEdit();
                if (e.key === "Escape") setEditing(false);
              }}
              onClick={(e) => e.stopPropagation()}
              className="flex-1 min-w-0 text-sm bg-[var(--bg-primary)] border border-[var(--accent)] rounded px-1 py-0 text-[var(--text-primary)] outline-none"
            />
          ) : (
            <p
              className="text-sm truncate leading-tight"
              onDoubleClick={(e) => { e.stopPropagation(); startEditing(); }}
            >
              {conv.title}
            </p>
          )}
          {conv.messages.length === 0 && (
            <span className="shrink-0 text-[9px] uppercase px-1 py-0.5 rounded bg-[var(--accent)]/15 text-[var(--accent)] border border-[var(--accent)]/30">
              {t('sidebar.draftBadge')}
            </span>
          )}
          {conv.origin === "companion" && (
            <span
              className="shrink-0 text-[10px] leading-none text-[var(--accent)]/80"
              title={t('sidebar.companionOrigin')}
            >
              🐾
            </span>
          )}
          {conv.interaction === "terminal" && (
            <span
              className="shrink-0 text-[9px] uppercase px-1 py-0.5 rounded bg-emerald-500/15 text-emerald-300 border border-emerald-500/30"
              title={t('sidebar.terminalSession')}
            >
              {t('sidebar.terminalBadge')}
            </span>
          )}
        </div>
        <p className="text-[10px] mt-0.5 opacity-60 truncate flex items-center gap-1.5">
          {botChip ? (
            <>
              <span className="text-[var(--accent)]/80 truncate">{botChip.name}</span>
              <span className="opacity-60">·</span>
            </>
          ) : workspaceLabel ? (
            <>
              <span className="text-[var(--accent)]/80 truncate">{workspaceLabel}</span>
              <span className="opacity-60">·</span>
            </>
          ) : null}
          <EngineBadge engine={conv.engine} />
          <span className="opacity-60">·</span>
          <span>{formatRelativeTime(conv.updatedAt, t, currentLanguage)}</span>
        </p>
      </div>
      <button
        onClick={(e) => {
          e.stopPropagation();
          if (confirmDelete) {
            onDelete(conv.id, workspaceId);
          } else {
            setConfirmDelete(true);
            setTimeout(() => setConfirmDelete(false), 3000);
          }
        }}
        className={`shrink-0 p-1 rounded transition-all ${
          confirmDelete
            ? "bg-red-500/30 text-red-400"
            : "opacity-0 group-hover:opacity-100 hover:bg-red-500/20 text-red-400"
        }`}
        title={confirmDelete ? t('common.confirmAgain') : t('sidebar.deleteConversation')}
        aria-label={confirmDelete ? t('common.confirmAgain') : t('sidebar.deleteConversation')}
      >
        <svg width="14" height="14" viewBox="0 0 14 14" fill="currentColor">
          <path d="M4.5 2h5a.5.5 0 010 1h-5a.5.5 0 010-1zM3 4h8l-.7 8.4a1 1 0 01-1 .9H4.7a1 1 0 01-1-.9L3 4zm2.5 2v5M7 6v5M8.5 6v5" stroke="currentColor" strokeWidth="1" fill="none" strokeLinecap="round" />
        </svg>
      </button>
    </div>
  );
});

function SectionHeader({
  label,
  count,
  expanded,
  onToggle,
  collapsible,
}: {
  label: string;
  count: number;
  expanded?: boolean;
  onToggle?: () => void;
  collapsible?: boolean;
}) {
  if (!collapsible) {
    return (
      <p className="px-2 py-1.5 text-[10px] uppercase tracking-wide text-[var(--text-secondary)] font-medium sticky top-0 bg-[var(--bg-secondary)] z-[1]">
        {label} · {count}
      </p>
    );
  }
  return (
    <button
      type="button"
      onClick={onToggle}
      className="w-full flex items-center gap-1.5 px-2 py-1.5 text-[10px] uppercase tracking-wide text-[var(--text-secondary)] font-medium sticky top-0 bg-[var(--bg-secondary)] z-[1] hover:text-[var(--text-primary)] transition-colors"
    >
      <svg
        width="10"
        height="10"
        viewBox="0 0 10 10"
        fill="none"
        className={`shrink-0 transition-transform ${expanded ? "rotate-90" : ""}`}
      >
        <path d="M3 2l4 3-4 3" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round" />
      </svg>
      {label} · {count}
    </button>
  );
}

/** One entry of the compact "project tools" row under the conversation list. */
function ToolButton({
  label,
  fullLabel,
  onClick,
  children,
}: {
  /** Short label that fits four buttons in a row. */
  label: string;
  /** The feature's full name (tooltip + accessible name). */
  fullLabel: string;
  onClick: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      title={fullLabel}
      aria-label={fullLabel}
      className={`flex items-center justify-center gap-1 rounded-lg px-1 py-2 text-[11px] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] ${FOCUS_RING}`}
    >
      {children}
      <span className="truncate">{label}</span>
    </button>
  );
}

/** A digital human in the sidebar: its row continues the chat; underneath,
 *  the conversations belonging to it (the open one's human unfolds). */
const HumanRow = memo(function HumanRow({
  bot,
  conversations,
  active,
  generating,
  expanded,
  activeId,
  generatingIds,
  onSelect,
  onToggle,
  onNewConversation,
  onEdit,
  onSelectConversation,
  onDeleteConversation,
  onRenameConversation,
}: {
  bot: Bot;
  /** Its conversations that pass the current search / filter. */
  conversations: ConversationEntry[];
  /** One of its conversations is the open one. */
  active: boolean;
  /** One of its conversations is generating (anywhere in the list). */
  generating: boolean;
  expanded: boolean;
  activeId: string | null;
  generatingIds: Set<string>;
  onSelect: (botId: string) => void;
  onToggle: (botId: string) => void;
  onNewConversation: (botId: string) => void;
  onEdit: (botId: string) => void;
  onSelectConversation: (id: string, workspaceId: string) => void;
  onDeleteConversation: (id: string, workspaceId: string) => void;
  onRenameConversation: (id: string, newTitle: string) => void;
}) {
  const { t } = useTranslation();
  const hasConversations = conversations.length > 0;
  // Reachable by keyboard as well as by pointer: the actions appear on hover,
  // and whenever the keyboard focus is inside the row.
  const actionClass = `${ROW_ACTION} opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 ${FOCUS_RING}`;
  return (
    <div
      className={`group mb-0.5 rounded-lg ${active ? "bg-[var(--accent)]/10" : "hover:bg-[var(--bg-tertiary)]/50"}`}
    >
      <div className="flex items-center gap-0.5 pr-1.5">
        {hasConversations ? (
          <button
            type="button"
            onClick={() => onToggle(bot.id)}
            aria-expanded={expanded}
            aria-label={t("humans.toggleConversations", { name: bot.name })}
            className={`flex h-6 w-5 shrink-0 items-center justify-center rounded-md text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] ${FOCUS_RING}`}
          >
            <svg
              width="10"
              height="10"
              viewBox="0 0 10 10"
              fill="none"
              className={`transition-transform ${expanded ? "rotate-90" : ""}`}
            >
              <path d="M3 2l4 3-4 3" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          </button>
        ) : (
          <span className="w-5 shrink-0" aria-hidden="true" />
        )}
        <button
          type="button"
          onClick={() => onSelect(bot.id)}
          title={t("humans.home.chatWith", { name: bot.name })}
          aria-label={t("humans.home.chatWith", { name: bot.name })}
          className={`flex min-w-0 flex-1 items-center gap-2 rounded-md py-1.5 pl-0.5 pr-1 text-left ${FOCUS_RING}`}
        >
          <BotAvatar name={bot.name} avatar={bot.avatar} />
          <span
            className={`min-w-0 flex-1 truncate text-[13px] font-medium ${
              active ? "text-[var(--accent)]" : "text-[var(--text-primary)]"
            }`}
          >
            {bot.name}
          </span>
          {generating && (
            <span
              className="h-2 w-2 shrink-0 animate-pulse rounded-full bg-green-400"
              title={t("sidebar.generating")}
            />
          )}
        </button>
        <span className="flex shrink-0 items-center">
          <button
            type="button"
            onClick={() => onNewConversation(bot.id)}
            className={actionClass}
            title={t("humans.newConversationWith", { name: bot.name })}
            aria-label={t("humans.newConversationWith", { name: bot.name })}
          >
            <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true">
              <path d="M2 3.5A1.5 1.5 0 013.5 2h9A1.5 1.5 0 0114 3.5v6a1.5 1.5 0 01-1.5 1.5H6.5L3 13.5V11h-.5A1.5 1.5 0 011 9.5v-6z" stroke="currentColor" strokeWidth="1.2" strokeLinejoin="round" />
              <path d="M8 4.5v4M6 6.5h4" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
            </svg>
          </button>
          <button
            type="button"
            onClick={() => onEdit(bot.id)}
            className={actionClass}
            title={t("humans.editName", { name: bot.name })}
            aria-label={t("humans.editName", { name: bot.name })}
          >
            <svg width="14" height="14" viewBox="0 0 14 14" fill="none" aria-hidden="true">
              <path d="M10.5 1.5l2 2-9 9H1.5v-2l9-9zM13.5 4.5l-2-2" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          </button>
        </span>
      </div>
      {expanded && hasConversations && (
        <div className="ml-[22px] border-l border-[var(--border-color)] pl-1.5 pr-0.5">
          {conversations.map((entry) => {
            const conv = entry.conversation;
            return (
              <ConversationRow
                key={conv.id}
                conv={conv}
                workspaceId={entry.workspaceId}
                isActive={conv.id === activeId}
                isGenerating={generatingIds.has(conv.id)}
                onSelect={onSelectConversation}
                onDelete={onDeleteConversation}
                onRename={onRenameConversation}
              />
            );
          })}
        </div>
      )}
    </div>
  );
});

/** A collapsible group of loop iteration conversations under a loop task name. */
function LoopGroup({
  group,
  activeId,
  generatingIds,
  onSelect,
  onDelete,
}: {
  group: { taskId: string; taskName: string; status: LoopTask["status"]; entries: ConversationEntry[] };
  activeId: string | null;
  generatingIds: Set<string>;
  onSelect: (id: string, workspaceId: string) => void;
  onDelete: (id: string, workspaceId: string) => void;
}) {
  const { t, currentLanguage } = useTranslation();
  const [expanded, setExpanded] = useState(true);
  const isRunning = group.status === "running";

  const statusIcon = isRunning ? (
    <div className="w-2.5 h-2.5 border-2 border-blue-400 border-t-transparent rounded-full animate-spin shrink-0" />
  ) : null;

  return (
    <div className="mb-1">
      <button
        onClick={() => setExpanded((v) => !v)}
        className="w-full flex items-center gap-1.5 px-2 py-1 text-xs text-[var(--text-secondary)] hover:text-[var(--text-primary)] transition-colors"
      >
        <svg
          width="10" height="10" viewBox="0 0 10 10" fill="none"
          className={`shrink-0 transition-transform ${expanded ? "rotate-90" : ""}`}
        >
          <path d="M3 2l4 3-4 3" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
        {statusIcon}
        <svg width="12" height="12" viewBox="0 0 14 14" fill="none" className="shrink-0 text-[var(--text-secondary)]">
          <path d="M2 7a5 5 0 119 0 5 5 0 01-9 0z" stroke="currentColor" strokeWidth="1.2" />
          <path d="M7 2v2M7 10v2M2 7h2M10 7h2" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
        </svg>
        <span className="font-medium truncate">{group.taskName}</span>
        <span className="opacity-60">· {group.entries.length}</span>
      </button>
      {expanded && (
        <div className="pl-3">
          {group.entries.map((entry) => {
            const conv = entry.conversation;
            const isActive = conv.id === activeId;
            const isGenerating = generatingIds.has(conv.id);
            return (
              <div
                key={conv.id}
                onClick={() => onSelect(conv.id, entry.workspaceId)}
                className={`
                  group flex items-center gap-2 px-3 py-2 rounded-lg cursor-pointer mb-0.5
                  transition-colors
                  ${isActive
                    ? "bg-[var(--bg-tertiary)] text-[var(--text-primary)]"
                    : "text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)]/40"
                  }
                `}
              >
                <div className="flex-1 min-w-0">
                  <div className="flex items-center gap-1.5">
                    {isGenerating && (
                      <span className="shrink-0 w-2 h-2 rounded-full bg-green-400 animate-pulse" title={t('sidebar.generating')} />
                    )}
                    <p className="text-sm truncate leading-tight">{conv.title}</p>
                  </div>
                  <p className="text-[10px] mt-0.5 opacity-60 truncate flex items-center gap-1.5">
                    <EngineBadge engine={conv.engine} />
                    <span className="opacity-60">·</span>
                    <span>{formatRelativeTime(conv.updatedAt, t, currentLanguage)}</span>
                  </p>
                </div>
                <button
                  onClick={(e) => { e.stopPropagation(); onDelete(conv.id, entry.workspaceId); }}
                  className="shrink-0 p-1 rounded opacity-0 group-hover:opacity-100 hover:bg-red-500/20 text-red-400 transition-all"
                  title={t('sidebar.deleteConversation')}
                  aria-label={t('sidebar.deleteConversation')}
                >
                  <svg width="14" height="14" viewBox="0 0 14 14" fill="currentColor">
                    <path d="M4.5 2h5a.5.5 0 010 1h-5a.5.5 0 010-1zM3 4h8l-.7 8.4a1 1 0 01-1 .9H4.7a1 1 0 01-1-.9L3 4zm2.5 2v5M7 6v5M8.5 6v5" stroke="currentColor" strokeWidth="1" fill="none" strokeLinecap="round" />
                  </svg>
                </button>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}

function EntryList({
  entries,
  workspaces,
  defaultWorkspacePath,
  activeId,
  generatingIds,
  onSelect,
  onDelete,
  onRename,
}: {
  entries: ConversationEntry[];
  workspaces: WorkspaceState[];
  defaultWorkspacePath: string;
  activeId: string | null;
  generatingIds: Set<string>;
  onSelect: (id: string, workspaceId: string) => void;
  onDelete: (id: string, workspaceId: string) => void;
  onRename: (id: string, newTitle: string) => void;
}) {
  return (
    <>
      {entries.map((entry) => (
        <ConversationRow
          key={entry.conversation.id}
          conv={entry.conversation}
          workspaceId={entry.workspaceId}
          workspaceLabel={
            defaultWorkspacePath && entry.workspaceId === defaultWorkspacePath
              ? undefined
              : workspaceName(workspaces, entry.workspaceId)
          }
          // A conversation whose digital human is gone (or a search result)
          // names it here: nowhere else in this list does.
          withBot
          isActive={entry.conversation.id === activeId}
          isGenerating={generatingIds.has(entry.conversation.id)}
          onSelect={onSelect}
          onDelete={onDelete}
          onRename={onRename}
        />
      ))}
    </>
  );
}

export default function Sidebar({
  entries,
  workspaces,
  activeId,
  generatingIds,
  onSelect,
  onNew,
  onDelete,
  onRename,
  onOpenSettings,
  onOpenTasks,
  onOpenLoops,
  onOpenSkills,
  onOpenApplications,
  isOpen,
  onClose,
  defaultEngine,
  installedEngineIds,
  defaultWorkspacePath,
  loopTasks,
  bots,
  botsLoaded,
  botsError,
  humansOpen,
  onRetryHumans,
  onOpenHumans,
  onCreateHuman,
  onSelectHuman,
  onNewHumanConversation,
  onEditHuman,
}: SidebarProps) {
  const { t } = useTranslation();
  const [search, setSearch] = useState("");
  const handleDragRegion = useDragRegion();

  const [historyExpanded, setHistoryExpanded] = useState(false);
  const [loopsExpanded, setLoopsExpanded] = useState(true);
  /** Per digital human, whether its conversations are unfolded. Unset = the
   *  default: unfolded only for the one whose conversation is open. */
  const [unfolded, setUnfolded] = useState<Record<string, boolean>>({});
  /** Manual workspace filter for the conversation list: null = all. */
  const [filterWorkspaceId, setFilterWorkspaceId] = useState<string | null>(null);
  const [wsFilterOpen, setWsFilterOpen] = useState(false);
  const wsFilterWrapperRef = useRef<HTMLDivElement>(null);

  // Close the workspace-filter dropdown when clicking outside of it.
  useEffect(() => {
    if (!wsFilterOpen) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node;
      if (wsFilterWrapperRef.current && !wsFilterWrapperRef.current.contains(target)) {
        setWsFilterOpen(false);
      }
    };
    const id = requestAnimationFrame(() => {
      document.addEventListener("pointerdown", onDown);
    });
    return () => {
      cancelAnimationFrame(id);
      document.removeEventListener("pointerdown", onDown);
    };
  }, [wsFilterOpen]);

  // The default engine may be gone (CLI removed, agent disabled). The quick
  // "New chat" button must use an installed engine — preferred, else the
  // first installed one — otherwise it would create an unusable session.
  const effectiveDefaultEngine: AgentEngineId = pickDefaultEngine(defaultEngine, installedEngineIds);

  // Workspaces offered in the filter dropdown: known workspaces plus any
  // workspace that still has conversations (e.g. evicted from the recent list).
  const filterableWorkspaces = useMemo(() => {
    const withConvs = new Set(entries.map((e) => e.workspaceId));
    const seen = new Set<string>();
    const out: WorkspaceState[] = [];
    for (const w of workspaces) {
      if (withConvs.has(w.id) && !seen.has(w.id)) {
        seen.add(w.id);
        out.push(w);
      }
    }
    for (const id of withConvs) {
      if (!seen.has(id)) {
        seen.add(id);
        out.push({ id, path: id, name: id.split("/").pop() ?? id });
      }
    }
    return out;
  }, [entries, workspaces]);

  const filtered = useMemo(() => {
    let list = entries;
    if (filterWorkspaceId) {
      list = list.filter((e) => e.workspaceId === filterWorkspaceId);
    }
    if (search.trim()) {
      const q = search.toLowerCase();
      list = list.filter(
        (e) =>
          e.conversation.title.toLowerCase().includes(q) ||
          workspaceName(workspaces, e.workspaceId).toLowerCase().includes(q) ||
          (e.conversation.botName ?? "").toLowerCase().includes(q),
      );
    }
    return list;
  }, [entries, search, workspaces, filterWorkspaceId]);

  const { activeEntries, historyEntries, loopGroups, conversationsByBot, generatingBots, activeBotId } = useMemo(() => {
    const knownBots = new Set(bots.map((b) => b.id));
    // The digital human whose conversation is open, and those generating —
    // read from the full list, so a row still shows that while a search or
    // workspace filter hides the conversation itself.
    const activeBotId = entries.find((e) => e.conversation.id === activeId)?.conversation.botId ?? null;
    const generatingBots = new Set<string>();
    for (const e of entries) {
      if (e.conversation.botId && generatingIds.has(e.conversation.id)) generatingBots.add(e.conversation.botId);
    }

    const active: ConversationEntry[] = [];
    const history: ConversationEntry[] = [];
    const loopIterMap = new Map<string, { taskName: string; taskId: string; entries: ConversationEntry[] }>();
    const byBot = new Map<string, ConversationEntry[]>();

    for (const entry of filtered) {
      const conv = entry.conversation;
      // Loop iteration conversations are grouped separately.
      if (conv.loopTaskId) {
        const key = conv.loopTaskId;
        const existing = loopIterMap.get(key);
        if (existing) {
          existing.entries.push(entry);
        } else {
          loopIterMap.set(key, {
            taskId: key,
            taskName: conv.loopTaskName ?? key,
            entries: [entry],
          });
        }
        continue;
      }
      // A digital human's conversations are listed under the digital human
      // (top of the sidebar). Once it is deleted they belong to no one and
      // stay reachable with the plain chats.
      if (conv.botId && knownBots.has(conv.botId)) {
        byBot.set(conv.botId, [...(byBot.get(conv.botId) ?? []), entry]);
        continue;
      }
      if (isActiveEntry(entry, generatingIds)) {
        active.push(entry);
      } else {
        history.push(entry);
      }
    }

    // Build loop groups: each group keyed by taskId, with status from the
    // matching LoopTask and sorted iteration entries.
    const groups: { taskId: string; taskName: string; status: LoopTask["status"]; entries: ConversationEntry[] }[] = [];
    for (const [taskId, data] of loopIterMap) {
      const matchingTask = loopTasks.find((t) => t.id === taskId);
      groups.push({
        taskId,
        taskName: data.taskName,
        status: matchingTask?.status ?? "idle",
        entries: sortEntries(data.entries, generatingIds),
      });
    }
    // Running loops first, then by recent activity.
    groups.sort((a, b) => {
      if (a.status === "running" && b.status !== "running") return -1;
      if (b.status === "running" && a.status !== "running") return 1;
      const aLatest = a.entries[0]?.conversation.updatedAt ?? 0;
      const bLatest = b.entries[0]?.conversation.updatedAt ?? 0;
      return bLatest - aLatest;
    });

    // Each digital human's conversations, most recent first.
    const conversationsByBot = new Map<string, ConversationEntry[]>();
    for (const [botId, list] of byBot) conversationsByBot.set(botId, sortEntries(list, generatingIds));

    return {
      activeEntries: sortEntries(active, generatingIds),
      historyEntries: sortEntries(history, generatingIds),
      loopGroups: groups,
      conversationsByBot,
      generatingBots,
      activeBotId,
    };
  }, [filtered, generatingIds, loopTasks, bots, entries, activeId]);

  // Most recently active digital human first; the rest as they were created.
  /** Whether the digital-human list is known: read at least once, and not a
   *  failed first read. Otherwise "0" or "create your first" would be a
   *  guess; the error line below says what is actually going on. */
  const humansKnown = botsLoaded && (bots.length > 0 || !botsError);
  // Most recent first, by the same rule as the home screen (see `sortHumans`).
  const sortedBots = useMemo(() => {
    const lastActive = new Map<string, number>();
    for (const [botId, entries] of conversationsByBot) {
      const at = lastActiveAt(entries.map((e) => e.conversation));
      if (at !== undefined) lastActive.set(botId, at);
    }
    return sortHumans(bots, lastActive);
  }, [bots, conversationsByBot]);

  const activeInHistory = useMemo(
    () => !!activeId && historyEntries.some((e) => e.conversation.id === activeId),
    [activeId, historyEntries],
  );
  const showHistoryExpanded = historyExpanded || activeInHistory;

  // Stable identity: it is a prop of the memoized rows.
  const toggleUnfolded = useCallback(
    (botId: string) =>
      setUnfolded((prev) => ({ ...prev, [botId]: !(prev[botId] ?? botId === activeBotId) })),
    [activeBotId],
  );

  const isSearching = search.trim().length > 0;
  const showHumans = !isSearching;
  return (
    <>
      {isOpen && (
        <div className="fixed inset-0 bg-black/50 z-30 lg:hidden" onClick={onClose} />
      )}

      <aside
        className={`
          fixed top-0 left-0 z-40 h-full w-[280px] bg-[var(--bg-secondary)] border-r border-[var(--border-color)]
          flex-col
          transition-transform duration-200 ease-out
          lg:relative
          ${isOpen ? "flex translate-x-0 sidebar-enter" : "hidden"}
        `}
      >
        {/* macOS traffic light drag region */}
        {navigator.platform?.includes("Mac") && (
          <div className="shrink-0 h-[38px]" onMouseDown={handleDragRegion} />
        )}
        {/* Search + workspace filter */}
        <div className="px-3 py-2 border-b border-[var(--border-color)]">
          <div className="flex items-stretch">
            <input
              type="text"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder={t('sidebar.searchAgents')}
              aria-label={t('sidebar.searchAgents')}
              className="flex-1 min-w-0 bg-[var(--bg-primary)] border border-[var(--border-color)] rounded-l-lg px-3 py-1.5 text-xs text-[var(--text-primary)] placeholder-[var(--text-secondary)] outline-none focus:border-[var(--accent)] transition-colors"
            />
            <div ref={wsFilterWrapperRef} className="relative">
              <button
                type="button"
                onClick={() => setWsFilterOpen((v) => !v)}
                title={
                  filterWorkspaceId
                    ? t('sidebar.filterSelected', { name: workspaceName(workspaces, filterWorkspaceId) })
                    : t('sidebar.filterAllHover')
                }
                aria-label={t('sidebar.filterAll')}
                aria-expanded={wsFilterOpen}
                className={`flex items-center justify-center gap-0.5 w-9 h-full rounded-r-lg border border-l-0 border-[var(--border-color)] transition-colors ${
                  filterWorkspaceId
                    ? "text-[var(--accent)] bg-[var(--accent)]/10"
                    : "text-[var(--text-secondary)] bg-[var(--bg-primary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)]"
                }`}
              >
                <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                  <path d="M3 6.5A2.5 2.5 0 0 1 5.5 4H9l2 2h7.5A2.5 2.5 0 0 1 21 8.5v8A2.5 2.5 0 0 1 18.5 19h-13A2.5 2.5 0 0 1 3 16.5z" />
                </svg>
                {filterWorkspaceId && (
                  <svg width="8" height="8" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" className="shrink-0">
                    <path d="M18 6L6 18M6 6l12 12" />
                  </svg>
                )}
              </button>
              {wsFilterOpen && (
                <WorkspaceFilterDropdown
                  workspaces={filterableWorkspaces}
                  selectedId={filterWorkspaceId}
                  onSelect={(id) => {
                    setFilterWorkspaceId(id);
                    setWsFilterOpen(false);
                  }}
                  onClose={() => setWsFilterOpen(false)}
                />
              )}
            </div>
          </div>
        </div>

        {/* Digital humans on top; the plain conversation list (Active + Loops
            groups + collapsible History) underneath */}
        <div className="flex-1 overflow-y-auto px-2 py-1">
          {showHumans && (
            <section aria-label={t('sidebar.humans')} className="mb-2">
              {/* Section header: click = the digital-human home; "+" = create */}
              <div className="sticky top-0 z-[1] -mx-2 flex items-center gap-1 bg-[var(--bg-secondary)] px-2 pb-1 pt-1.5">
                <button
                  type="button"
                  onClick={onOpenHumans}
                  aria-current={humansOpen ? "page" : undefined}
                  title={t('sidebar.humansHome')}
                  className={`flex min-w-0 flex-1 items-center gap-2 rounded-md px-1.5 py-1 text-left transition-colors ${FOCUS_RING} ${
                    humansOpen
                      ? "text-[var(--accent)]"
                      : "text-[var(--text-primary)] hover:bg-[var(--bg-tertiary)]/60"
                  }`}
                >
                  <span className="text-[11px] font-semibold uppercase tracking-wide">{t('sidebar.humans')}</span>
                  {humansKnown && (
                    <span className="rounded-full bg-[var(--accent)]/15 px-1.5 text-[10px] font-medium leading-4 text-[var(--accent)]">
                      {bots.length}
                    </span>
                  )}
                </button>
                <button
                  type="button"
                  onClick={onCreateHuman}
                  title={t('sidebar.createHuman')}
                  aria-label={t('sidebar.createHuman')}
                  className={`flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-[var(--accent)] text-white transition-colors hover:bg-[var(--accent-hover)] ${FOCUS_RING}`}
                >
                  <svg width="12" height="12" viewBox="0 0 12 12" fill="none" aria-hidden="true">
                    <path d="M6 1.5v9M1.5 6h9" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
                  </svg>
                </button>
              </div>

              {!botsLoaded && bots.length === 0 && (
                <div className="space-y-2 px-1.5 py-2">
                  <p className="sr-only" role="status">
                    {t('humans.loading')}
                  </p>
                  <div aria-hidden="true" className="space-y-2">
                    {[0, 1, 2].map((i) => (
                      <div key={i} className="flex items-center gap-2">
                        <div className="skeleton skeleton-circle h-7 w-7" />
                        <div className="skeleton h-3.5 flex-1" />
                      </div>
                    ))}
                  </div>
                </div>
              )}

              {humansKnown && bots.length === 0 && (
                <button
                  type="button"
                  onClick={onCreateHuman}
                  className={`mx-0.5 mb-1 flex w-[calc(100%-4px)] items-center justify-center gap-1.5 rounded-lg border border-dashed border-[var(--accent)]/50 px-2 py-2 text-xs text-[var(--accent)] transition-colors hover:bg-[var(--accent)]/10 ${FOCUS_RING}`}
                >
                  {t('sidebar.createFirstHuman')}
                </button>
              )}

              {sortedBots.map((bot) => (
                <HumanRow
                  key={bot.id}
                  bot={bot}
                  conversations={conversationsByBot.get(bot.id) ?? EMPTY_LIST}
                  active={bot.id === activeBotId}
                  generating={generatingBots.has(bot.id)}
                  expanded={unfolded[bot.id] ?? bot.id === activeBotId}
                  activeId={activeId}
                  generatingIds={generatingIds}
                  onSelect={onSelectHuman}
                  onToggle={toggleUnfolded}
                  onNewConversation={onNewHumanConversation}
                  onEdit={onEditHuman}
                  onSelectConversation={onSelect}
                  onDeleteConversation={onDelete}
                  onRenameConversation={onRename}
                />
              ))}

              {botsError && (
                <p role="alert" className="px-1.5 py-1 text-[11px] leading-relaxed text-red-300 [overflow-wrap:anywhere]">
                  {t('humans.loadFailed')}{" "}
                  <button type="button" onClick={onRetryHumans} className={`underline ${FOCUS_RING}`}>
                    {t('humans.retry')}
                  </button>
                </p>
              )}
            </section>
          )}

          {filtered.length === 0 && (
            <p className="text-xs text-[var(--text-secondary)] text-center mt-8 px-2">
              {search
                ? t('sidebar.noMatchingAgents')
                : filterWorkspaceId
                  ? t('sidebar.noAgentsInWorkspace')
                  : bots.length > 0
                    ? t('sidebar.noPlainChats')
                    : t('sidebar.noAgentsYet')}
            </p>
          )}

          {isSearching ? (
            <EntryList
              entries={sortEntries(filtered, generatingIds)}
              workspaces={workspaces}
              defaultWorkspacePath={defaultWorkspacePath}
              activeId={activeId}
              generatingIds={generatingIds}
              onSelect={onSelect}
              onDelete={onDelete}
              onRename={onRename}
            />
          ) : (
            <>
              {activeEntries.length > 0 && (
                <div className="mb-2">
                  <SectionHeader label={t('sidebar.active')} count={activeEntries.length} />
                  <EntryList
                    entries={activeEntries}
                    workspaces={workspaces}
                    defaultWorkspacePath={defaultWorkspacePath}
                    activeId={activeId}
                    generatingIds={generatingIds}
                    onSelect={onSelect}
                    onDelete={onDelete}
                    onRename={onRename}
                  />
                </div>
              )}

              {/* Loop iteration groups */}
              {loopGroups.length > 0 && (
                <div className="mb-2">
                  <SectionHeader
                    label={t('sidebar.loopsSection')}
                    count={loopGroups.reduce((s, g) => s + g.entries.length, 0)}
                    collapsible
                    expanded={loopsExpanded}
                    onToggle={() => setLoopsExpanded((v) => !v)}
                  />
                  {loopsExpanded && loopGroups.map((group) => (
                    <LoopGroup key={group.taskId} group={group} activeId={activeId} generatingIds={generatingIds} onSelect={onSelect} onDelete={onDelete} />
                  ))}
                </div>
              )}

              {historyEntries.length > 0 && (
                <div>
                  <SectionHeader
                    label={t('sidebar.history')}
                    count={historyEntries.length}
                    collapsible
                    expanded={showHistoryExpanded}
                    onToggle={() => {
                      if (activeInHistory) {
                        setHistoryExpanded(true);
                        return;
                      }
                      setHistoryExpanded((v) => !v);
                    }}
                  />
                  {showHistoryExpanded && (
                    <EntryList
                      entries={historyEntries}
                      workspaces={workspaces}
                      defaultWorkspacePath={defaultWorkspacePath}
                      activeId={activeId}
                      generatingIds={generatingIds}
                      onSelect={onSelect}
                      onDelete={onDelete}
                      onRename={onRename}
                    />
                  )}
                </div>
              )}
            </>
          )}
        </div>

        {/* Bottom bar: create a digital human first; a plain chat and the
            project tools (loops, tasks, applications, skills) stay one click
            away in a compact row */}
        <div className="px-3 py-2 border-t border-[var(--border-color)] space-y-1.5">
          <div className="flex gap-1.5">
            <button
              type="button"
              onClick={onCreateHuman}
              title={t('sidebar.createHuman')}
              className={`flex-1 flex h-10 items-center justify-center gap-1.5 px-2 rounded-lg bg-[var(--accent)] hover:bg-[var(--accent-hover)] text-white text-xs font-medium transition-colors ${FOCUS_RING}`}
            >
              <svg width="12" height="12" viewBox="0 0 12 12" fill="none" aria-hidden="true">
                <path d="M6 1.5v9M1.5 6h9" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
              </svg>
              {t('sidebar.createHuman')}
            </button>
            <button
              type="button"
              onClick={() => onNew({ engine: effectiveDefaultEngine })}
              title={t('sidebar.newAgentDefaults', { engine: engineLabel(effectiveDefaultEngine, t) })}
              className={`flex-1 flex h-10 items-center justify-center gap-1.5 px-2 rounded-lg bg-[var(--bg-tertiary)] hover:opacity-80 text-[var(--text-primary)] text-xs font-medium transition-colors ${FOCUS_RING}`}
            >
              <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                <path d="M2 3.5A1.5 1.5 0 013.5 2h9A1.5 1.5 0 0114 3.5v6a1.5 1.5 0 01-1.5 1.5H6.5L3 13.5V11h-.5A1.5 1.5 0 011 9.5v-6z" stroke="currentColor" strokeWidth="1.2" strokeLinejoin="round" />
              </svg>
              {t('sidebar.newChat')}
            </button>
          </div>
          <div role="group" aria-label={t('sidebar.tools')} className="grid grid-cols-4 gap-1">
            <ToolButton label={t('sidebar.toolsShort.loops')} fullLabel={t('sidebar.loops')} onClick={onOpenLoops}>
              <svg width="13" height="13" viewBox="0 0 14 14" fill="none" aria-hidden="true">
                <path d="M2 7a5 5 0 119 0 5 5 0 01-9 0z" stroke="currentColor" strokeWidth="1.2" />
                <path d="M7 2v2M7 10v2M2 7h2M10 7h2" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
                <path d="M4.5 4.5l1 1M8.5 8.5l1 1M4.5 9.5l1-1M8.5 5.5l1-1" stroke="currentColor" strokeWidth="0.8" strokeLinecap="round" />
              </svg>
            </ToolButton>
            <ToolButton label={t('sidebar.toolsShort.tasks')} fullLabel={t('sidebar.tasks')} onClick={onOpenTasks}>
              <svg width="13" height="13" viewBox="0 0 14 14" fill="none" aria-hidden="true">
                <circle cx="7" cy="7" r="5.5" stroke="currentColor" strokeWidth="1.2" />
                <path d="M7 4v3l2 1.5" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round" />
              </svg>
            </ToolButton>
            <ToolButton label={t('sidebar.toolsShort.applications')} fullLabel={t('sidebar.applications')} onClick={onOpenApplications}>
              <svg width="13" height="13" viewBox="0 0 14 14" fill="none" aria-hidden="true">
                <rect x="2" y="2" width="4" height="4" rx="1" stroke="currentColor" strokeWidth="1.2" />
                <rect x="8" y="2" width="4" height="4" rx="1" stroke="currentColor" strokeWidth="1.2" />
                <rect x="2" y="8" width="4" height="4" rx="1" stroke="currentColor" strokeWidth="1.2" />
                <path d="M9 10h3M10.5 8.5v3" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
              </svg>
            </ToolButton>
            <ToolButton label={t('sidebar.toolsShort.skills')} fullLabel={t('sidebar.skills')} onClick={onOpenSkills}>
              <svg
                width="13"
                height="13"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                strokeLinejoin="round"
                aria-hidden="true"
              >
                <path d="M12 3l1.9 4.8L18.7 9.7l-4.8 1.9L12 16.4l-1.9-4.8L5.3 9.7l4.8-1.9L12 3z" />
              </svg>
            </ToolButton>
          </div>
          <button
            type="button"
            onClick={onOpenSettings}
            className={`w-full flex items-center gap-2 px-3 py-2 rounded-lg hover:bg-[var(--bg-tertiary)] text-[var(--text-secondary)] hover:text-[var(--text-primary)] text-xs transition-colors ${FOCUS_RING}`}
          >
            <svg width="14" height="14" viewBox="0 0 14 14" fill="none" aria-hidden="true">
              <path d="M7 9a2 2 0 100-4 2 2 0 000 4z" stroke="currentColor" strokeWidth="1.2" fill="none" />
              <path d="M12.2 7c0-.3 0-.6-.1-.8l1.4-1.1-1.3-2.4-1.7.5c-.4-.3-.9-.6-1.4-.8L8.6.6h-2.8l-.4 1.8c-.5.2-1 .4-1.4.8l-1.7-.5-1.3 2.4 1.4 1.1c-.1.3-.1.6-.1.8s0 .6.1.8l-1.4 1.1 1.3 2.4 1.7-.5c.4.3.9.6 1.4.8l.4 1.8h2.8l.4-1.8c.5-.2 1-.4 1.4-.8l1.7.5 1.3-2.4-1.4-1.1c.1-.3.1-.6.1-.8z" stroke="currentColor" strokeWidth="1" fill="none" />
            </svg>
            {t('sidebar.settings')}
          </button>
        </div>
      </aside>
    </>
  );
}
