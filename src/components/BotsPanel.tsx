import { useState } from "react";
import type { Bot, WorkspaceState, AgentEngineId } from "../types";
import { canonicalEngineId } from "../types";
import { useAcpAgents } from "../hooks/useAcpAgents";
import { useDragRegion } from "../hooks/useDragRegion";
import { useTranslation } from "../hooks/useTranslation";
import { engineLabel } from "../lib/i18nFormat";

interface BotsPanelProps {
  workspaces: WorkspaceState[];
  bots: Bot[];
  onCreate: (input: {
    name: string;
    avatar?: string | null;
    persona: string;
    workspace: string;
    engine: Bot["engine"];
  }) => Promise<Bot | void>;
  onUpdate: (bot: Bot) => Promise<void>;
  onDelete: (id: string) => Promise<void>;
  /** Open (or create) the chat conversation for this bot. */
  onChat: (bot: Bot) => void;
  /** Create a fresh dedicated workspace directory for a bot and return its
   *  path (registers it as a workspace). Used when the draft picks "__new__". */
  onCreateWorkspace: (name: string) => Promise<string>;
  onClose: () => void;
}

/** Sentinel workspace value meaning "create a fresh dedicated directory for
 *  this bot" — resolved through `onCreateWorkspace` on save. */
const NEW_WORKSPACE = "__new__";

interface Draft {
  id: string | null; // null => creating a new bot
  name: string;
  avatar: string;
  persona: string;
  workspace: string;
  engine: AgentEngineId;
}

function emptyDraft(): Draft {
  return {
    id: null,
    name: "",
    avatar: "",
    persona: "",
    workspace: NEW_WORKSPACE,
    engine: "builtin",
  };
}

function botToDraft(b: Bot): Draft {
  return {
    id: b.id,
    name: b.name,
    avatar: b.avatar ?? "",
    persona: b.persona,
    workspace: b.workspace,
    engine: canonicalEngineId(b.engine) as AgentEngineId,
  };
}

const inputClass =
  "w-full bg-[var(--bg-primary)] border border-[var(--border-color)] rounded-lg px-3 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:border-[var(--accent)]";

export default function BotsPanel({
  workspaces,
  bots,
  onCreate,
  onUpdate,
  onDelete,
  onChat,
  onCreateWorkspace,
  onClose,
}: BotsPanelProps) {
  const { t } = useTranslation();
  const handleDragRegion = useDragRegion();
  const { engines: allEngines } = useAcpAgents();
  const [draft, setDraft] = useState<Draft | null>(null);
  const [error, setError] = useState<string | null>(null);

  const workspaceName = (path: string) =>
    workspaces.find((w) => w.path === path)?.name ??
    path.split("/").filter(Boolean).pop() ??
    path;

  const startNew = () => {
    setError(null);
    setDraft(emptyDraft());
  };

  const saveDraft = async () => {
    if (!draft) return;
    if (!draft.name.trim()) return setError(t("bots.errors.nameRequired"));
    // "__new__": create a fresh dedicated directory named after the bot.
    let workspace = draft.workspace;
    try {
      if (workspace === NEW_WORKSPACE) {
        workspace = await onCreateWorkspace(draft.name.trim());
      }
      if (!workspace) return setError(t("bots.errors.workspaceRequired"));
      if (draft.id) {
        await onUpdate({
          id: draft.id,
          name: draft.name.trim(),
          avatar: draft.avatar.trim() || null,
          persona: draft.persona,
          workspace,
          engine: draft.engine,
          created_at: bots.find((b) => b.id === draft.id)?.created_at ?? "",
        });
      } else {
        await onCreate({
          name: draft.name.trim(),
          avatar: draft.avatar.trim() || null,
          persona: draft.persona,
          workspace,
          engine: draft.engine,
        });
      }
      setDraft(null);
      setError(null);
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <div className="settings-enter flex flex-col flex-1 min-h-0 bg-[var(--bg-secondary)]">
        {/* Header — drag empty areas to move window */}
        <div
          onMouseDown={handleDragRegion}
          className="shrink-0 flex items-center justify-between px-5 py-4 border-b border-[var(--border-color)]"
        >
          <h2 className="text-base font-semibold text-[var(--text-primary)]">
            {t("bots.title")}
          </h2>
          <button
            onClick={onClose}
            className="p-1.5 rounded-lg hover:bg-[var(--bg-tertiary)] text-[var(--text-secondary)] transition-colors"
            aria-label={t("common.close")}
          >
            <svg width="18" height="18" viewBox="0 0 18 18" fill="currentColor">
              <path
                d="M4 4L14 14M14 4L4 14"
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                fill="none"
              />
            </svg>
          </button>
        </div>

        <div className="flex-1 overflow-y-auto p-5 space-y-6">
          {/* New-bot button */}
          {!draft && (
            <button
              onClick={startNew}
              className="w-full flex items-center justify-center gap-2 px-3 py-2 rounded-lg bg-[var(--accent)] hover:bg-[var(--accent-hover)] text-white text-xs font-medium transition-colors"
            >
              <svg width="14" height="14" viewBox="0 0 14 14" fill="currentColor">
                <path
                  d="M7 1v12M1 7h12"
                  stroke="currentColor"
                  strokeWidth="2"
                  strokeLinecap="round"
                  fill="none"
                />
              </svg>
              {t("bots.newBot")}
            </button>
          )}

          {/* Create / edit form */}
          {draft && (
            <section className="bg-[var(--bg-primary)] rounded-xl p-4 border border-[var(--border-color)] space-y-3">
              <h3 className="text-sm font-semibold text-[var(--text-primary)]">
                {draft.id ? t("bots.edit") : t("bots.newBot")}
              </h3>

              <div className="flex gap-2">
                <div className="w-20 shrink-0">
                  <label className="block text-xs text-[var(--text-secondary)] mb-1">
                    {t("bots.avatar")}
                  </label>
                  <input
                    className={`${inputClass} text-center text-lg`}
                    value={draft.avatar}
                    onChange={(e) => setDraft({ ...draft, avatar: e.target.value })}
                    placeholder="🤖"
                    maxLength={4}
                  />
                </div>
                <div className="flex-1">
                  <label className="block text-xs text-[var(--text-secondary)] mb-1">
                    {t("common.name")}
                  </label>
                  <input
                    className={inputClass}
                    value={draft.name}
                    onChange={(e) => setDraft({ ...draft, name: e.target.value })}
                    placeholder={t("bots.namePlaceholder")}
                  />
                </div>
              </div>

              <div>
                <label className="block text-xs text-[var(--text-secondary)] mb-1">
                  {t("bots.persona")}
                </label>
                <textarea
                  className={`${inputClass} resize-y min-h-[80px]`}
                  value={draft.persona}
                  onChange={(e) => setDraft({ ...draft, persona: e.target.value })}
                  placeholder={t("bots.personaPlaceholder")}
                />
              </div>

              <div>
                <label className="block text-xs text-[var(--text-secondary)] mb-1">
                  {t("bots.workspace")}
                </label>
                <select
                  className={inputClass}
                  value={draft.workspace}
                  onChange={(e) => setDraft({ ...draft, workspace: e.target.value })}
                >
                  <option value={NEW_WORKSPACE}>{t("bots.newWorkspace")}</option>
                  {workspaces.map((w) => (
                    <option key={w.path} value={w.path}>
                      {w.name}
                    </option>
                  ))}
                </select>
                {draft.workspace === NEW_WORKSPACE && (
                  <p className="mt-1 text-[11px] text-[var(--text-secondary)]">
                    {t("bots.newWorkspaceHint")}
                  </p>
                )}
              </div>

              <div>
                <label className="block text-xs text-[var(--text-secondary)] mb-1">
                  {t("common.engine")}
                </label>
                <select
                  className={inputClass}
                  value={draft.engine}
                  onChange={(e) => setDraft({ ...draft, engine: e.target.value as AgentEngineId })}
                >
                  {allEngines.map((e) => (
                    <option key={e.id} value={e.id}>{engineLabel(e.id, t)}</option>
                  ))}
                </select>
              </div>

              {error && <p className="text-xs text-red-400">{error}</p>}

              <div className="flex gap-2 pt-1">
                <button
                  onClick={saveDraft}
                  className="flex-1 px-3 py-2 rounded-lg bg-[var(--accent)] hover:bg-[var(--accent-hover)] text-white text-xs font-medium transition-colors"
                >
                  {draft.id ? t("common.save") : t("common.create")}
                </button>
                <button
                  onClick={() => {
                    setDraft(null);
                    setError(null);
                  }}
                  className="px-3 py-2 rounded-lg bg-[var(--bg-tertiary)] hover:opacity-80 text-[var(--text-primary)] text-xs font-medium transition-colors"
                >
                  {t("common.cancel")}
                </button>
              </div>
            </section>
          )}

          {/* Bot list */}
          <section className="space-y-2">
            {bots.length === 0 && !draft && (
              <p className="text-xs text-[var(--text-secondary)] text-center py-4">
                {t("bots.noBots")}
              </p>
            )}
            {bots.map((bot) => {
              const wsMissing = !workspaces.some((w) => w.path === bot.workspace);
              return (
                <div
                  key={bot.id}
                  className="bg-[var(--bg-primary)] rounded-xl p-3 border border-[var(--border-color)]"
                >
                  <div className="flex items-start justify-between gap-2">
                    <div className="min-w-0">
                      <div className="flex items-center gap-2">
                        <span className="text-base leading-none">{bot.avatar || "🤖"}</span>
                        <span className="text-sm font-medium text-[var(--text-primary)] truncate">
                          {bot.name}
                        </span>
                      </div>
                      <p
                        className={`text-xs truncate mt-0.5 ${
                          wsMissing ? "text-red-400" : "text-[var(--text-secondary)]"
                        }`}
                        title={bot.workspace}
                      >
                        {wsMissing ? t("bots.missingWorkspace") : ""}
                        {workspaceName(bot.workspace)} · {engineLabel(bot.engine, t)}
                      </p>
                    </div>
                  </div>

                  {bot.persona.trim() && (
                    <p className="mt-1.5 text-[11px] text-[var(--text-secondary)] line-clamp-2" title={bot.persona}>
                      {bot.persona}
                    </p>
                  )}

                  <div className="mt-2 flex items-center gap-2">
                    <button
                      onClick={() => onChat(bot)}
                      className="px-2.5 py-1 rounded-lg bg-[var(--accent)]/20 hover:bg-[var(--accent)]/30 text-[11px] text-[var(--text-primary)] transition-colors"
                    >
                      💬 {t("bots.chat")}
                    </button>
                    <button
                      onClick={() => {
                        setError(null);
                        setDraft(botToDraft(bot));
                      }}
                      className="px-2.5 py-1 rounded-lg bg-[var(--bg-tertiary)] hover:opacity-80 text-[11px] text-[var(--text-primary)] transition-colors"
                    >
                      {t("common.edit")}
                    </button>
                    <button
                      onClick={() => {
                        if (confirm(t("bots.deleteConfirm", { name: bot.name }))) onDelete(bot.id);
                      }}
                      className="px-2.5 py-1 rounded-lg bg-[var(--bg-tertiary)] hover:bg-red-500/20 hover:text-red-300 text-[11px] text-[var(--text-secondary)] transition-colors"
                    >
                      {t("common.delete")}
                    </button>
                  </div>
                </div>
              );
            })}
          </section>
        </div>
    </div>
  );
}
