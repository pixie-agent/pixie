import { memo, useMemo } from "react";
import type { AgentEngineId, Bot, EngineStatus } from "../types";
import { canonicalEngineId, enginePickNote } from "../types";
import type { ConversationEntry } from "../hooks/useChat";
import { useTranslation } from "../hooks/useTranslation";
import { engineLabel, engineNoteLabel, relativeTime } from "../lib/i18nFormat";
import { HUMAN_TEMPLATES, botTagline, botTone, sortHumans } from "../lib/humans";
import BotAvatar from "./BotAvatar";

interface HumanHomeProps {
  bots: Bot[];
  /** False until the first read of the digital humans has settled. */
  loaded: boolean;
  /** Why the last read failed (the list shown is then the previous one). */
  error: string | null;
  conversations: ConversationEntry[];
  generatingIds: Set<string>;
  engineStatuses: EngineStatus[] | null;
  readyEngineIds: AgentEngineId[];
  onRetry: () => void;
  /** Open the studio — on a template when one is given. */
  onCreate: (templateId?: string) => void;
  /** Continue the latest conversation with this digital human, or open a new one. */
  onChat: (botId: string) => void;
  onNewConversation: (botId: string) => void;
  /** Open the studio on this digital human — on the "abilities" step, where
   *  an engine that is not ready yet can be fixed. */
  onEdit: (botId: string, step?: "abilities") => void;
  onDelete: (bot: Bot, trigger: HTMLButtonElement) => void;
  /** A plain conversation with an installed agent — no digital human. */
  onNewPlainChat: () => void;
}

const focusRingClass = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]";
const primaryButtonClass = `inline-flex items-center justify-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-2 text-xs font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-50 ${focusRingClass}`;
const secondaryButtonClass = `inline-flex items-center justify-center gap-1.5 rounded-lg bg-[var(--bg-tertiary)] px-3.5 py-2 text-xs font-medium text-[var(--text-primary)] transition-colors hover:opacity-80 disabled:cursor-not-allowed disabled:opacity-50 ${focusRingClass}`;
const linkButtonClass = `rounded text-[var(--accent)] hover:underline ${focusRingClass}`;

const HumanCard = memo(function HumanCard({
  bot,
  lastActive,
  generating,
  engineNote,
  onChat,
  onNewConversation,
  onEdit,
  onDelete,
}: {
  bot: Bot;
  /** Timestamp of the latest conversation, 0 when it has never chatted. */
  lastActive: number;
  generating: boolean;
  /** Why its engine is not ready yet, null when it is. */
  engineNote: string | null;
  onChat: (botId: string) => void;
  onNewConversation: (botId: string) => void;
  onEdit: (botId: string, step?: "abilities") => void;
  onDelete: (bot: Bot, trigger: HTMLButtonElement) => void;
}) {
  const { t, currentLanguage } = useTranslation();
  const tone = botTone(bot);
  const actionLabel = lastActive > 0 ? t("humans.home.continueChat") : t("humans.home.startChat");
  return (
    <article className="flex flex-col rounded-2xl border border-[var(--border-color)] bg-[var(--bg-secondary)] p-4 transition-colors hover:border-[var(--accent)]/60">
      <button
        type="button"
        onClick={() => onChat(bot.id)}
        aria-label={t("humans.home.chatWith", { name: bot.name })}
        className={`-m-1 flex flex-1 flex-col items-start rounded-xl p-1 text-left ${focusRingClass}`}
      >
        <span className="flex w-full items-center gap-3">
          <BotAvatar name={bot.name} avatar={bot.avatar} size="lg" />
          <span className="min-w-0 flex-1">
            <span className="block truncate text-base font-semibold text-[var(--text-primary)]">
              {bot.name}
            </span>
            <span className="mt-0.5 flex items-center gap-1.5 text-[11px] text-[var(--text-secondary)]">
              {generating && (
                <span
                  className="h-2 w-2 shrink-0 animate-pulse rounded-full bg-green-400"
                  title={t("sidebar.generating")}
                />
              )}
              <span className="truncate">
                {tone ? `${t(`humans.tones.${tone}.label`)} · ` : ""}
                {engineLabel(bot.engine, t)}
              </span>
            </span>
          </span>
        </span>
        <span className="mt-3 line-clamp-2 min-h-10 text-xs leading-relaxed text-[var(--text-secondary)]">
          {botTagline(bot, t("humans.taglineFallback"))}
        </span>
        <span className="mt-auto pt-3 text-[11px] text-[var(--text-secondary)]">
          {lastActive > 0
            ? t("humans.home.lastActive", { time: relativeTime(lastActive, t, currentLanguage) })
            : t("humans.home.noConversations")}
        </span>
      </button>

      {engineNote && (
        <p className="mt-3 rounded-lg bg-amber-500/10 px-2.5 py-1.5 text-[11px] leading-relaxed text-amber-300">
          {t("humans.home.engineWarning", { engine: engineLabel(bot.engine, t), reason: engineNote })}{" "}
          <button type="button" onClick={() => onEdit(bot.id, "abilities")} className={linkButtonClass}>
            {t("humans.home.fixEngine")}
          </button>
        </p>
      )}

      <div className="mt-3 flex items-center gap-1">
        <button type="button" onClick={() => onChat(bot.id)} className={primaryButtonClass}>
          {actionLabel}
        </button>
        <span className="flex-1" />
        <button
          type="button"
          onClick={() => onNewConversation(bot.id)}
          className={`rounded-lg p-1.5 text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] ${focusRingClass}`}
          title={t("humans.newConversation")}
          aria-label={t("humans.newConversationWith", { name: bot.name })}
        >
          <svg width="15" height="15" viewBox="0 0 16 16" fill="none" aria-hidden="true">
            <path d="M2 3.5A1.5 1.5 0 013.5 2h9A1.5 1.5 0 0114 3.5v6a1.5 1.5 0 01-1.5 1.5H6.5L3 13.5V11h-.5A1.5 1.5 0 011 9.5v-6z" stroke="currentColor" strokeWidth="1.2" strokeLinejoin="round" />
            <path d="M8 4.5v4M6 6.5h4" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
          </svg>
        </button>
        <button
          type="button"
          onClick={() => onEdit(bot.id)}
          className={`rounded-lg p-1.5 text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] ${focusRingClass}`}
          title={t("common.edit")}
          aria-label={t("humans.editName", { name: bot.name })}
        >
          <svg width="15" height="15" viewBox="0 0 14 14" fill="none" aria-hidden="true">
            <path d="M10.5 1.5l2 2-9 9H1.5v-2l9-9zM13.5 4.5l-2-2" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" />
          </svg>
        </button>
        <button
          type="button"
          onClick={(e) => onDelete(bot, e.currentTarget)}
          className={`rounded-lg p-1.5 text-[var(--text-secondary)] transition-colors hover:bg-red-500/20 hover:text-red-400 ${focusRingClass}`}
          title={t("common.delete")}
          aria-label={t("humans.deleteName", { name: bot.name })}
        >
          <svg width="15" height="15" viewBox="0 0 14 14" fill="none" aria-hidden="true">
            <path d="M4.5 2h5a.5.5 0 010 1h-5a.5.5 0 010-1zM3 4h8l-.7 8.4a1 1 0 01-1 .9H4.7a1 1 0 01-1-.9L3 4zm2.5 2v5M7 6v5M8.5 6v5" stroke="currentColor" strokeWidth="1.1" strokeLinecap="round" strokeLinejoin="round" />
          </svg>
        </button>
      </div>
    </article>
  );
});

function HomeSkeleton() {
  const { t } = useTranslation();
  return (
    <div className="mx-auto w-full max-w-4xl px-8 py-8">
      <p role="status" className="sr-only">
        {t("humans.loading")}
      </p>
      <div aria-hidden="true">
        <div className="skeleton mb-6 h-7 w-40" />
        <div className="grid grid-cols-[repeat(auto-fill,minmax(230px,1fr))] gap-4">
          {[0, 1, 2].map((i) => (
            <div key={i} className="rounded-2xl border border-[var(--border-color)] bg-[var(--bg-secondary)] p-4">
              <div className="flex items-center gap-3">
                <div className="skeleton skeleton-circle h-16 w-16" />
                <div className="flex-1 space-y-2">
                  <div className="skeleton h-4 w-24" />
                  <div className="skeleton h-3 w-32" />
                </div>
              </div>
              <div className="skeleton mt-4 h-9 w-full" />
              <div className="skeleton mt-3 h-8 w-24" />
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}

/**
 * The digital-human home: what the main column shows when no conversation is
 * open. With no digital human yet it is the first-run guide (pick a template
 * and chat within a minute); afterwards it is the gallery to continue, edit or
 * remove any of them. A plain agent chat stays one click away, below.
 */
export default function HumanHome({
  bots,
  loaded,
  error,
  conversations,
  generatingIds,
  engineStatuses,
  readyEngineIds,
  onRetry,
  onCreate,
  onChat,
  onNewConversation,
  onEdit,
  onDelete,
  onNewPlainChat,
}: HumanHomeProps) {
  const { t } = useTranslation();

  // Latest activity and running turns per digital human, from its
  // conversations. An untouched draft is not activity.
  const { lastActive, generatingBots } = useMemo(() => {
    const latest = new Map<string, number>();
    const running = new Set<string>();
    for (const { conversation } of conversations) {
      const botId = conversation.botId;
      if (!botId) continue;
      if (generatingIds.has(conversation.id)) running.add(botId);
      if (conversation.messages.length > 0) {
        latest.set(botId, Math.max(latest.get(botId) ?? 0, conversation.updatedAt));
      }
    }
    return { lastActive: latest, generatingBots: running };
  }, [conversations, generatingIds]);

  // Most recent first: by latest conversation, else by creation time — the
  // same order as the sidebar.
  const sorted = useMemo(() => sortHumans(bots, lastActive), [bots, lastActive]);

  const statusById = new Map<string, EngineStatus>((engineStatuses ?? []).map((s) => [s.id, s]));

  if (!loaded && bots.length === 0) {
    return (
      <div className="h-full overflow-y-auto">
        <HomeSkeleton />
      </div>
    );
  }

  if (bots.length === 0) {
    // First run — or the list could not be read.
    return (
      <div className="h-full overflow-y-auto">
        {error ? (
          <div role="alert" className="mx-auto flex w-full max-w-md flex-col items-center px-6 pt-20 text-center">
            <h1 className="text-base font-semibold text-[var(--text-primary)]">{t("humans.home.loadFailed")}</h1>
            <p className="mt-2 text-xs leading-relaxed text-red-300 [overflow-wrap:anywhere]">
              {t("humans.home.loadError", { error })}
            </p>
            <button type="button" onClick={onRetry} className={`${secondaryButtonClass} mt-4`}>
              {t("humans.home.retry")}
            </button>
          </div>
        ) : (
          <section className="@container mx-auto w-full max-w-3xl px-8 pb-10">
            <div className="pb-7 pt-10 text-center">
              <div className="mb-6 flex justify-center">
                <BotAvatar name="" avatar="🦊" size="lg" className="-rotate-6" />
                <BotAvatar name="" avatar="🦉" size="lg" className="-ml-4 rotate-3" />
                <BotAvatar name="" avatar="🐼" size="lg" className="-ml-4 rotate-12" />
              </div>
              <h1 className="text-2xl font-semibold text-[var(--text-primary)]">{t("humans.home.onboarding.headline")}</h1>
              <p className="mt-2 text-sm leading-relaxed text-[var(--text-secondary)]">{t("humans.home.onboarding.sub")}</p>
            </div>
            <h2 className="sr-only">{t("humans.home.onboarding.templates")}</h2>
            <div className="grid grid-cols-2 gap-3 @lg:grid-cols-4">
              {HUMAN_TEMPLATES.map((tpl) => (
                <button
                  key={tpl.id}
                  type="button"
                  onClick={() => onCreate(tpl.id)}
                  className={`flex flex-col items-start gap-2.5 rounded-2xl border border-[var(--border-color)] bg-[var(--bg-secondary)] p-4 text-left transition-colors hover:border-[var(--accent)] hover:bg-[var(--bg-tertiary)]/30 ${focusRingClass}`}
                >
                  <BotAvatar name={t(tpl.name)} avatar={tpl.avatar} size="md" />
                  <span className="text-sm font-medium text-[var(--text-primary)]">{t(tpl.label)}</span>
                  <span className="text-xs leading-relaxed text-[var(--text-secondary)]">{t(tpl.description)}</span>
                  <span className="pt-1 text-[11px] text-[var(--accent)]">{t("humans.home.onboarding.useTemplate")} →</span>
                </button>
              ))}
            </div>
            <div className="mt-7 flex flex-wrap items-center justify-center gap-x-2 gap-y-1 text-xs text-[var(--text-secondary)]">
              <button type="button" onClick={() => onCreate()} className={linkButtonClass}>
                {t("humans.startBlank")}
              </button>
              <span aria-hidden="true">·</span>
              <button type="button" onClick={onNewPlainChat} className={linkButtonClass}>
                {t("humans.plainChat")}
              </button>
            </div>
          </section>
        )}
      </div>
    );
  }

  return (
    <div className="h-full overflow-y-auto">
      <section className="mx-auto w-full max-w-4xl px-8 py-8" aria-labelledby="humans-home-title">
        <div className="mb-5 flex items-center justify-between gap-3">
          <div className="min-w-0">
            <h1 id="humans-home-title" className="text-xl font-semibold text-[var(--text-primary)]">
              {t("humans.home.title")}
            </h1>
            <p className="mt-0.5 text-xs text-[var(--text-secondary)]">{t("humans.home.hint")}</p>
          </div>
          <button type="button" onClick={() => onCreate()} className={primaryButtonClass}>
            {t("humans.create")}
          </button>
        </div>

        {error && (
          <p role="alert" className="mb-4 rounded-lg bg-red-500/10 px-3 py-2 text-[11px] text-red-300 [overflow-wrap:anywhere]">
            {t("humans.home.loadError", { error })}{" "}
            <button type="button" onClick={onRetry} className="underline">
              {t("humans.home.retry")}
            </button>
          </p>
        )}

        <div className="grid grid-cols-[repeat(auto-fill,minmax(230px,1fr))] gap-4">
          {sorted.map((bot) => {
            const engine = canonicalEngineId(bot.engine) as AgentEngineId;
            const note = enginePickNote(statusById.get(engine), readyEngineIds.includes(engine));
            return (
              <HumanCard
                key={bot.id}
                bot={bot}
                lastActive={lastActive.get(bot.id) ?? 0}
                generating={generatingBots.has(bot.id)}
                engineNote={engineNoteLabel(note, t)}
                onChat={onChat}
                onNewConversation={onNewConversation}
                onEdit={onEdit}
                onDelete={onDelete}
              />
            );
          })}
        </div>

        <div className="mt-8 flex flex-wrap items-center justify-center gap-x-2 gap-y-1 border-t border-[var(--border-color)] pt-5 text-xs text-[var(--text-secondary)]">
          <span>{t("humans.plainChatHint")}</span>
          <button type="button" onClick={onNewPlainChat} className={linkButtonClass}>
            {t("humans.plainChat")}
          </button>
        </div>
      </section>
    </div>
  );
}
