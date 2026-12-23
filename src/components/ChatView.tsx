import { useEffect, useLayoutEffect, useMemo, useRef, useState, useCallback } from "react";
import { useTranslation } from "../hooks/useTranslation";
import MessageBubble, { type ChatSpeaker } from "./MessageBubble";
import BotAvatar from "./BotAvatar";
import type { Conversation, PreviewRequest } from "../types";

// Brand mark — same art as the app/README icon.
const iconUrl = new URL("../assets/icon.svg", import.meta.url).href;

interface ChatViewProps {
  conversation: Conversation | null;
  isGenerating: boolean;
  onOpenPreview: (t: PreviewRequest) => void;
  onRespondPermission?: (convId: string, requestId: string, allow: boolean) => void;
  /** Retry the failed turn that ends the given conversation. */
  onRetry?: (convId: string) => void;
  /** The digital human the open conversation is with; null for a plain agent
   *  chat. One stable object per (digital human + conversation) pair. */
  human?: ChatHuman | null;
  /** Send a message in the open conversation — used by the start screen's
   *  opening questions. */
  onSend?: (text: string) => void;
  /** Change who the digital human is — offered on an empty conversation, where
   *  the greeting and opening questions are what it says about itself. Absent
   *  once the digital human was deleted (the chat keeps its snapshot). */
  onEditHuman?: () => void;
  /** Why the digital human's engine cannot run yet (null when it can): said
   *  on its start screen, before a message is typed and lost to an error. */
  engineNote?: string | null;
  /** Open the studio where that is fixed. */
  onFixEngine?: () => void;
}

/** How long a switched-to conversation shows its loading state. */
const SWITCH_LOADING_MS = 45;
const INITIAL_MESSAGE_RENDER_COUNT = 48;
const MESSAGE_RENDER_CHUNK = 80;
const MESSAGE_RENDER_CHUNK_DELAY_MS = 16;

/** The compact-boundary divider: "compacting…" while an ACP compaction is
 * in progress; once compacted, expandable to show what the model retained. */
function CompactDivider({ conversation }: { conversation: Conversation }) {
  const { t } = useTranslation();
  const [showSummary, setShowSummary] = useState(false);
  if (conversation.compacting) {
    return (
      <div className="flex items-center gap-2 my-3 text-[10px] text-[var(--accent)]">
        <div className="h-px flex-1 bg-[var(--border-color)]" />
        <span className="tool-spinner" />
        <span>{t("chat.compacting")}</span>
        <div className="h-px flex-1 bg-[var(--border-color)]" />
      </div>
    );
  }
  return (
    <div className="my-3">
      <div className="flex items-center gap-2 text-[10px] text-[var(--text-secondary)] opacity-70">
        <div className="h-px flex-1 bg-[var(--border-color)]" />
        <span>{t("chat.compacted")}</span>
        {conversation.compactSummary && (
          <button
            type="button"
            onClick={() => setShowSummary((v) => !v)}
            className="text-[var(--accent)] hover:underline"
          >
            {t("chat.compactionSummary")} {showSummary ? "▾" : "▸"}
          </button>
        )}
        <div className="h-px flex-1 bg-[var(--border-color)]" />
      </div>
      {showSummary && conversation.compactSummary && (
        <div className="mx-1 mt-2 rounded-lg border border-[var(--border-color)] bg-[var(--bg-tertiary)] px-3 py-2 text-xs text-[var(--text-primary)] whitespace-pre-wrap [overflow-wrap:anywhere]">
          {conversation.compactSummary}
        </div>
      )}
    </div>
  );
}

function ComponentLoading({ onCancel }: { onCancel?: () => void }) {
  const { t } = useTranslation();
  return (
    <div className="flex-1 flex flex-col items-center justify-center gap-3">
      <div className="w-5 h-5 border-2 border-[var(--accent)] border-t-transparent rounded-full animate-spin" />
      <span className="text-xs text-[var(--text-secondary)]">{t("common.loading")}</span>
      {onCancel && (
        <button
          type="button"
          onClick={onCancel}
          className="px-2 py-1 rounded text-xs text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-tertiary)] transition-colors"
        >
          {t("common.cancel")}
        </button>
      )}
    </div>
  );
}

function TypingIndicator({ speaker }: { speaker?: ChatSpeaker }) {
  return (
    <div className="flex justify-start mb-4 message-enter">
      <div>
        {speaker && (
          <div className="mb-1.5 flex items-center gap-1.5">
            <BotAvatar name={speaker.name} avatar={speaker.avatar} size="xs" />
            <span className="text-[11px] font-medium text-[var(--text-primary)]">{speaker.name}</span>
          </div>
        )}
        <div className="bg-[var(--bg-assistant-msg)] rounded-2xl rounded-bl-sm px-5 py-3">
          <div className="flex items-center gap-1.5">
            <span className="typing-dot" />
            <span className="typing-dot" />
            <span className="typing-dot" />
          </div>
        </div>
      </div>
    </div>
  );
}

/** The digital human a conversation is with, as the chat shows it: its name
 *  and avatar on every reply, and what fills the screen before the first
 *  message. Built once per conversation by the caller. */
export interface ChatHuman {
  name: string;
  avatar?: string | null;
  tagline: string;
  greeting: string;
  starters: string[];
  /** What it runs on, as the engine picker names it. */
  engineLabel?: string;
}

/** An empty conversation with a digital human: who is on the other side, how
 *  it opens, and questions that start the chat with one click. */
function BotStartScreen({
  human,
  onSend,
  onEditHuman,
  engineNote,
  onFixEngine,
}: {
  human: ChatHuman;
  onSend?: (text: string) => void;
  onEditHuman?: () => void;
  /** Why its engine cannot run yet, null when it can. */
  engineNote?: string | null;
  /** Open the studio on the step where that is fixed. */
  onFixEngine?: () => void;
}) {
  const { t } = useTranslation();
  return (
    <div className="flex h-full flex-col items-center justify-center overflow-y-auto px-6 py-8 text-center">
      <div className="flex w-full max-w-md flex-col items-center">
        <BotAvatar name={human.name} avatar={human.avatar} size="xl" className="mb-4" />
        <h2 className="text-lg font-semibold text-[var(--text-primary)]">{human.name}</h2>
        <p className="mt-1 line-clamp-2 text-xs leading-relaxed text-[var(--text-secondary)]">{human.tagline}</p>
        {onEditHuman && (
          <button
            type="button"
            onClick={onEditHuman}
            className="mt-2 rounded-md px-2 py-1 text-[11px] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]"
          >
            {t("common.edit")}
          </button>
        )}

        <div className="mt-7 flex w-full items-start gap-2 text-left">
          <BotAvatar name={human.name} avatar={human.avatar} size="xs" className="mt-1.5" />
          <div className="max-w-[85%] rounded-2xl rounded-bl-sm bg-[var(--bg-assistant-msg)] px-4 py-2.5 text-sm leading-relaxed text-[var(--text-primary)] [overflow-wrap:anywhere]">
            {human.greeting}
          </div>
        </div>

        <div
          role={onSend ? "group" : undefined}
          aria-label={onSend ? t("humans.starters") : undefined}
          className="mt-5 flex flex-wrap justify-center gap-2"
        >
          {human.starters.map((starter) => (
            <button
              key={starter}
              type="button"
              disabled={!onSend}
              onClick={() => onSend?.(starter)}
              className="rounded-full border border-[var(--border-color)] px-3.5 py-1.5 text-xs text-[var(--text-secondary)] transition-colors hover:border-[var(--accent)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)] disabled:cursor-default"
            >
              {starter}
            </button>
          ))}
        </div>

        {engineNote && (
          <p
            role="status"
            className="mt-5 flex max-w-md flex-wrap items-center justify-center gap-x-1 rounded-lg bg-amber-500/10 px-3 py-1.5 text-[11px] leading-relaxed text-amber-300"
          >
            <span>{t("humans.home.engineWarning", { engine: human.engineLabel ?? "", reason: engineNote })}</span>
            {onFixEngine && (
              <button
                type="button"
                onClick={onFixEngine}
                className="rounded underline hover:text-amber-200 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]"
              >
                {t("humans.home.fixEngine")}
              </button>
            )}
          </p>
        )}
      </div>
    </div>
  );
}

function WelcomeScreen() {
  const { t } = useTranslation();
  const suggestions = [
    t('chat.suggestions.excel'),
    t('chat.suggestions.report'),
    t('chat.suggestions.login'),
    t('chat.suggestions.news'),
    t('chat.suggestions.translate'),
    t('chat.suggestions.scrape'),
    t('chat.suggestions.polish'),
    t('chat.suggestions.schema'),
  ];
  return (
    <div className="flex flex-col items-center justify-center h-full text-center px-6">
      <img
        src={iconUrl}
        alt={t('app.name')}
        className="w-16 h-16 rounded-2xl mb-6"
      />
      <h2 className="text-xl font-semibold text-[var(--text-primary)] mb-2">
        {t('app.name')}
      </h2>
      <p className="text-sm text-[var(--text-secondary)] max-w-sm leading-relaxed">
        {t('chat.welcomeDescription')}
      </p>
      <div className="flex flex-wrap justify-center gap-2 mt-8 max-w-md">
        {suggestions.map((suggestion) => (
          <button
            key={suggestion}
            className="px-3 py-1.5 rounded-full text-xs border border-[var(--border-color)] text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] transition-colors"
            disabled
          >
            {suggestion}
          </button>
        ))}
      </div>
    </div>
  );
}

export default function ChatView({
  conversation,
  isGenerating,
  onOpenPreview,
  onRespondPermission,
  onRetry,
  human,
  onSend,
  onEditHuman,
  engineNote,
  onFixEngine,
}: ChatViewProps) {
  const { t } = useTranslation();
  const containerRef = useRef<HTMLDivElement>(null);
  const loadTokenRef = useRef(0);
  // Previous message count — used to detect when the user sends a new turn.
  const prevCountRef = useRef(0);
  const [showJump, setShowJump] = useState(false);
  const [renderLimit, setRenderLimit] = useState(INITIAL_MESSAGE_RENDER_COUNT);
  const conversationId = conversation?.id ?? null;
  /** The conversation this view has settled on. `switching` is derived from it
   *  during render, so a switch shows the loading state from its very first
   *  frame — not one frame of the new conversation, then the spinner, then
   *  the conversation again (which is what setting a flag from an effect
   *  did). */
  const [settledId, setSettledId] = useState<string | null>(conversationId);
  const switching = settledId !== conversationId;
  // Who answers, for the identity row on each reply. Derived here (not passed
  // in ready-made) so that a stream flush — which hands this component a new
  // `human`-less render, but the same `human` object — never changes it.
  const speaker = useMemo<ChatSpeaker | undefined>(
    () => (human ? { name: human.name, avatar: human.avatar } : undefined),
    [human],
  );
  // The live `conversation` prop is rendered directly. (An earlier version
  // mirrored it into state and synced after a timer: that painted a stale
  // frame on every stream flush — a visible flicker — and doubled renders.)
  const effectiveConversation = switching ? null : conversation;

  // A switch shows a brief loading state first: mounting a long conversation
  // is itself work, and without it the click looks ignored.
  useEffect(() => {
    if (!switching) return;
    loadTokenRef.current += 1;
    const token = loadTokenRef.current;
    const timer = window.setTimeout(() => {
      if (loadTokenRef.current !== token) return;
      // A conversation arriving on screen starts at its end, in one chunk.
      setShowJump(false);
      setRenderLimit(INITIAL_MESSAGE_RENDER_COUNT);
      setSettledId(conversationId);
    }, SWITCH_LOADING_MS);
    return () => window.clearTimeout(timer);
  }, [conversationId, switching]);

  useEffect(() => {
    if (!effectiveConversation) return;
    const total = effectiveConversation.messages.length;
    if (renderLimit >= total) return;
    const token = loadTokenRef.current;
    const timer = window.setTimeout(() => {
      if (loadTokenRef.current !== token) return;
      setRenderLimit((n) => Math.min(total, n + MESSAGE_RENDER_CHUNK));
    }, MESSAGE_RENDER_CHUNK_DELAY_MS);
    return () => window.clearTimeout(timer);
  }, [effectiveConversation, renderLimit]);

  /** The loading state has a way out: show the conversation as it is. */
  const cancelConversationLoad = useCallback(() => {
    loadTokenRef.current += 1;
    setShowJump(false);
    setRenderLimit(INITIAL_MESSAGE_RENDER_COUNT);
    setSettledId(conversationId);
  }, [conversationId]);

  // Show a "jump to latest" button only when the user has manually scrolled up.
  const handleScroll = useCallback(() => {
    const el = containerRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    setShowJump(distanceFromBottom >= 100);
  }, []);

  // Scroll to the bottom ONLY when a new message is added (i.e. the user just sent
  // a new turn). The assistant's streaming reply NEVER auto-scrolls, so you can
  // scroll freely and read at your own pace while it generates.
  const messageCount = effectiveConversation?.messages.length ?? 0;
  useLayoutEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    if (messageCount > prevCountRef.current) {
      el.scrollTop = el.scrollHeight;
      setShowJump(false);
    }
    prevCountRef.current = messageCount;
  }, [messageCount]);

  const jumpToBottom = useCallback(() => {
    const el = containerRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
    setShowJump(false);
  }, []);

  const hiddenCount = Math.max(0, (effectiveConversation?.messages.length ?? 0) - renderLimit);
  const visibleMessages = useMemo(
    () => (effectiveConversation ? effectiveConversation.messages.slice(hiddenCount) : []),
    [effectiveConversation, hiddenCount],
  );

  // No conversation selected
  if (switching) {
    return (
      <div className="flex-1 overflow-hidden">
        <ComponentLoading onCancel={cancelConversationLoad} />
      </div>
    );
  }

  if (!effectiveConversation) {
    return (
      <div className="flex-1 overflow-hidden">
        <WelcomeScreen />
      </div>
    );
  }

  // Empty conversation: with a digital human, its own start screen — who is
  // answering, how it opens, and where to begin.
  if (effectiveConversation.messages.length === 0) {
    return (
      <div className="flex-1 overflow-hidden">
        {human ? (
          <BotStartScreen
            human={human}
            onSend={onSend}
            onEditHuman={onEditHuman}
            engineNote={engineNote}
            onFixEngine={onFixEngine}
          />
        ) : (
          <WelcomeScreen />
        )}
      </div>
    );
  }

  const lastMessage = effectiveConversation.messages[effectiveConversation.messages.length - 1];

  return (
    <div className="flex-1 overflow-hidden relative">
      <div
        ref={containerRef}
        onScroll={handleScroll}
        className="h-full overflow-y-auto px-4 py-6"
      >
        <div className="max-w-4xl mx-auto w-full">
          {hiddenCount > 0 && (
            <div className="flex items-center justify-center gap-2 py-3 text-xs text-[var(--text-secondary)]">
              <div className="w-4 h-4 border-2 border-[var(--accent)] border-t-transparent rounded-full animate-spin" />
              {t("common.loading")}
            </div>
          )}

          {visibleMessages.map((msg, i) => {
            // One-line divider where the CLI compacted the conversation.
            const compactedAt = effectiveConversation.compactedAt ?? 0;
            const showCompactDivider =
              compactedAt > 0 &&
              msg.timestamp >= compactedAt &&
              (i === 0 || visibleMessages[i - 1].timestamp < compactedAt);
            return (
              <div key={msg.id}>
                {showCompactDivider && (
                  <CompactDivider conversation={effectiveConversation} />
                )}
                <MessageBubble message={msg} onOpenPreview={onOpenPreview} onRespondPermission={onRespondPermission} onRetry={onRetry} conversationId={effectiveConversation.id} speaker={speaker} />
              </div>
            );
          })}

          {/* Show typing indicator when the last message is a user message and we're generating */}
          {isGenerating &&
            lastMessage.role === "user" && (
              <TypingIndicator speaker={speaker} />
            )}
        </div>
      </div>

      {showJump && (
        <button
          className="jump-to-bottom"
          onClick={jumpToBottom}
          title={t('chat.scrollToLatest')}
          aria-label={t('chat.scrollToLatest')}
          type="button"
        >
          {t('keys.arrowDown')} {t('chat.latest')}
        </button>
      )}
    </div>
  );
}
