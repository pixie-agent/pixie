import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type Ref,
} from "react";
import type { TFunction } from "i18next";
import type { AgentEngineId, Bot, BotTone, EngineStatus, SelectableEngine, WorkspaceState } from "../types";
import { BOT_TONES, enginePickerOptions } from "../types";
import type { BotInput } from "../hooks/useBots";
import { useTranslation } from "../hooks/useTranslation";
import { useAcpAgents } from "../hooks/useAcpAgents";
import { useDragRegion } from "../hooks/useDragRegion";
import { engineLabel } from "../lib/i18nFormat";
import {
  BOT_AVATAR_PICKS,
  clampAvatar,
  BOT_NAME_MAX_LENGTH,
  HUMAN_TEMPLATES,
  NEW_BOT_WORKSPACE,
  botFromDraft,
  botGreeting,
  botStarters,
  botTagline,
  draftFromBot,
  draftFromTemplate,
  draftIsDirty,
  emptyDraft,
  humanTemplate,
  isDedicatedBotWorkspace,
  type HumanDraft,
  type HumanTemplate,
} from "../lib/humans";
import BotAvatar from "./BotAvatar";
import ConfirmDialog from "./ConfirmDialog";
import EngineInstallHint from "./EngineInstallHint";

export type StudioStep = "start" | "identity" | "persona" | "abilities";

/** An unfinished studio session, offered again the next time the studio opens
 *  on the same digital human (or on "create"). In memory only. */
export interface StudioResume {
  draft: HumanDraft;
  step: StudioStep;
  /** The digital human being edited; null while creating. */
  botId: string | null;
}

export type HumanStudioMode =
  | { kind: "create"; templateId?: string | null }
  /** `step`: open on what needs attention (an engine that is not ready). */
  | { kind: "edit"; bot: Bot; step?: "abilities" };

interface HumanStudioProps {
  mode: HumanStudioMode;
  /** What an earlier studio session left unfinished. */
  resume?: StudioResume | null;
  /** Every digital human — names should not collide. */
  bots: Bot[];
  workspaces: WorkspaceState[];
  /** Engine a new digital human starts on (what a new conversation would use). */
  defaultEngine: AgentEngineId;
  engineStatuses: EngineStatus[] | null;
  readyEngineIds: AgentEngineId[];
  onCreate: (input: BotInput) => Promise<Bot>;
  onUpdate: (bot: Bot) => Promise<void>;
  onInstallEngine: (engine: AgentEngineId) => Promise<{ success: boolean; output: string }>;
  onLoginEngine: (engine: AgentEngineId) => Promise<string | null>;
  onRedetectEngine: (engine: AgentEngineId) => Promise<void>;
  onOpenSettings: () => void;
  /** Settings with an engine's environment block expanded (Pixie's API key). */
  onConfigureEngine: (engine: AgentEngineId) => void;
  /** The digital human just created gets a conversation and the chat opens. */
  onStartChat: (bot: Bot) => void;
  onClose: () => void;
  /** Called whenever what there is to resume changes — last when the studio
   *  is left by any route, so nothing typed here is lost. */
  onResumeChange: (next: StudioResume | null) => void;
}

type FormStep = "identity" | "persona" | "abilities";
const STEP_ORDER: readonly StudioStep[] = ["start", "identity", "persona", "abilities"];
const AVATAR_GRID_COLUMNS = 8;
const TONE_CHOICES: readonly (BotTone | null)[] = [null, ...BOT_TONES];

type SetDraft = <K extends keyof HumanDraft>(key: K, value: HumanDraft[K]) => void;

const inputClass =
  "w-full rounded-lg border border-[var(--border-color)] bg-[var(--bg-primary)] px-3 py-2 text-sm text-[var(--text-primary)] placeholder-[var(--text-secondary)] transition-colors focus:border-[var(--accent)] focus:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]/40";
const labelClass = "mb-1.5 block text-xs font-medium text-[var(--text-secondary)]";
const hintClass = "mt-1.5 block text-[11px] leading-relaxed text-[var(--text-secondary)]";
const warnClass = "mt-1.5 text-[11px] leading-relaxed text-amber-400";
const errorTextClass = "mt-1.5 text-[11px] leading-relaxed text-red-400";
const primaryButtonClass =
  "inline-flex items-center justify-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-2 text-xs font-medium text-white transition-colors hover:bg-[var(--accent-hover)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)] focus-visible:ring-offset-2 focus-visible:ring-offset-[var(--bg-secondary)] disabled:cursor-not-allowed disabled:opacity-50";
const secondaryButtonClass =
  "inline-flex items-center justify-center gap-1.5 rounded-lg bg-[var(--bg-tertiary)] px-4 py-2 text-xs font-medium text-[var(--text-primary)] transition-colors hover:opacity-80 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)] disabled:cursor-not-allowed disabled:opacity-50";
const iconButtonClass =
  "rounded-lg p-1.5 text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)] disabled:cursor-not-allowed disabled:opacity-50";
const focusRingClass = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]";
const choiceClass = (active: boolean) =>
  `rounded-full border px-3 py-1 text-xs transition-colors ${focusRingClass} ${
    active
      ? "border-[var(--accent)] bg-[var(--accent)]/15 text-[var(--accent)]"
      : "border-[var(--border-color)] text-[var(--text-secondary)] hover:border-[var(--accent)]/60 hover:text-[var(--text-primary)]"
  }`;
const cardClass = (active: boolean) =>
  `rounded-xl border p-3 transition-colors has-[:focus-visible]:ring-2 has-[:focus-visible]:ring-[var(--accent)] ${
    active
      ? "border-[var(--accent)] bg-[var(--accent)]/10"
      : "border-[var(--border-color)] bg-[var(--bg-primary)] hover:border-[var(--accent)]/60"
  }`;

function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return String(e);
}

function basename(path: string): string {
  return path.replace(/\\/g, "/").split("/").filter(Boolean).pop() ?? path;
}

/** Arrow-key navigation for a row (or grid) of buttons acting as one radio
 *  group: the arrows move focus — and with it the choice — Home/End jump to
 *  the ends. Each item carries its `data-index`. */
function onChoiceKeyDown(
  e: ReactKeyboardEvent<HTMLElement>,
  count: number,
  columns: number,
  choose: (index: number) => void,
) {
  let index = Number((e.target as HTMLElement).dataset.index);
  if (!Number.isInteger(index) || index < 0 || index >= count) index = 0;
  const rows = Math.ceil(count / columns);
  const row = Math.floor(index / columns);
  const col = index % columns;
  let next: number;
  switch (e.key) {
    case "ArrowRight":
      next = col < columns - 1 && index < count - 1 ? index + 1 : index - col;
      break;
    case "ArrowLeft":
      next = col > 0 ? index - 1 : Math.min(row * columns + columns - 1, count - 1);
      break;
    case "ArrowDown":
      next = ((row + 1) % rows) * columns + col;
      break;
    case "ArrowUp":
      next = ((row - 1 + rows) % rows) * columns + col;
      break;
    case "Home":
      next = 0;
      break;
    case "End":
      next = count - 1;
      break;
    default:
      return;
  }
  // A short last row: past its end, back to the top of the column.
  if (next >= count) next = col;
  e.preventDefault();
  choose(next);
  e.currentTarget.querySelector<HTMLElement>(`[data-index="${next}"]`)?.focus();
}

function StepHeading({ ref, title, hint }: { ref: Ref<HTMLHeadingElement>; title: string; hint: string }) {
  return (
    <div className="mb-5">
      <h2 ref={ref} tabIndex={-1} className="text-lg font-semibold text-[var(--text-primary)] outline-none">
        {title}
      </h2>
      <p className="mt-1 text-sm leading-relaxed text-[var(--text-secondary)]">{hint}</p>
    </div>
  );
}

/** What the conversation with this digital human will look like. Marked
 *  decorative: it repeats the form, which assistive tech already reads. */
function HumanPreview({ draft, t }: { draft: HumanDraft; t: TFunction }) {
  const name = draft.name.trim() || t("humans.preview.unnamed");
  return (
    <div
      aria-hidden="true"
      className="overflow-hidden rounded-2xl border border-[var(--border-color)] bg-[var(--bg-primary)]"
    >
      <div className="flex items-center gap-2.5 border-b border-[var(--border-color)] px-3 py-2.5">
        <BotAvatar name={name} avatar={draft.avatar} className="shrink-0" />
        <div className="min-w-0 flex-1">
          <p className="flex items-center gap-1.5 text-sm font-semibold text-[var(--text-primary)]">
            <span className="truncate">{name}</span>
            {draft.tone && (
              <span className="shrink-0 rounded-full bg-[var(--accent)]/15 px-1.5 text-[10px] font-normal leading-4 text-[var(--accent)]">
                {t(`humans.tones.${draft.tone}.label`)}
              </span>
            )}
          </p>
          <p className="truncate text-[11px] text-[var(--text-secondary)]">
            {botTagline(draft, t("humans.taglineFallback"))}
          </p>
        </div>
      </div>
      <div className="space-y-2.5 p-3">
        <div className="flex items-start gap-2">
          <BotAvatar name={name} avatar={draft.avatar} size="xs" className="mt-1 shrink-0" />
          <div className="max-w-[85%] rounded-2xl rounded-bl-sm bg-[var(--bg-assistant-msg)] px-3 py-2 text-[13px] leading-relaxed text-[var(--text-primary)] [overflow-wrap:anywhere]">
            {botGreeting({ name, greeting: draft.greeting }, t)}
          </div>
        </div>
        <div className="flex flex-wrap gap-1.5 pl-7">
          {botStarters({ starters: draft.starters }, t).map((starter) => (
            <span
              key={starter}
              className="rounded-full border border-[var(--border-color)] px-2.5 py-1 text-[11px] text-[var(--text-secondary)]"
            >
              {starter}
            </span>
          ))}
        </div>
      </div>
      <div className="border-t border-[var(--border-color)] p-3">
        <div className="rounded-xl border border-[var(--border-color)] px-3 py-2 text-xs text-[var(--text-secondary)]">
          {t("humans.composerPlaceholder", { name })}
        </div>
      </div>
    </div>
  );
}

/** The starting points: one card per template, plus a blank one. */
function StartStep({
  draft,
  onPickTemplate,
  onStartBlank,
}: {
  draft: HumanDraft;
  onPickTemplate: (tpl: HumanTemplate) => void;
  onStartBlank: () => void;
}) {
  const { t } = useTranslation();
  return (
    <div className="grid grid-cols-[repeat(auto-fill,minmax(150px,1fr))] gap-3">
      {HUMAN_TEMPLATES.map((tpl) => {
        const active = draft.templateId === tpl.id;
        return (
          <button
            key={tpl.id}
            type="button"
            onClick={() => onPickTemplate(tpl)}
            aria-pressed={active}
            className={`flex h-full w-full flex-col items-start gap-2 rounded-xl border bg-[var(--bg-primary)] p-3.5 text-left transition-colors hover:bg-[var(--bg-tertiary)]/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)] ${
              active ? "border-[var(--accent)]" : "border-[var(--border-color)] hover:border-[var(--accent)]/60"
            }`}
          >
            <BotAvatar name={t(tpl.name)} avatar={tpl.avatar} size="md" />
            <span className="text-sm font-medium text-[var(--text-primary)]">{t(tpl.label)}</span>
            <span className="line-clamp-2 text-xs leading-relaxed text-[var(--text-secondary)]">
              {t(tpl.description)}
            </span>
          </button>
        );
      })}
      <button
        type="button"
        onClick={onStartBlank}
        className="flex h-full min-h-[132px] w-full flex-col items-center justify-center gap-1.5 rounded-xl border border-dashed border-[var(--border-color)] p-3.5 text-center transition-colors hover:border-[var(--accent)] hover:bg-[var(--bg-tertiary)]/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]"
      >
        <span
          aria-hidden="true"
          className="flex h-10 w-10 items-center justify-center rounded-full border border-[var(--border-color)] text-xl text-[var(--text-secondary)]"
        >
          +
        </span>
        <span className="text-sm font-medium text-[var(--text-primary)]">{t("humans.startBlank")}</span>
        <span className="text-xs leading-relaxed text-[var(--text-secondary)]">{t("humans.startBlankHint")}</span>
      </button>
    </div>
  );
}

function IdentityStep({
  draft,
  set,
  nameRef,
  error,
  nameTaken,
  onNext,
}: {
  draft: HumanDraft;
  set: SetDraft;
  nameRef: Ref<HTMLInputElement>;
  error: string | null;
  nameTaken: boolean;
  onNext: () => void;
}) {
  const { t } = useTranslation();
  const picked = BOT_AVATAR_PICKS.includes(draft.avatar);
  const pick = (index: number) => set("avatar", BOT_AVATAR_PICKS[index] ?? "");
  const nameHint = error ?? (nameTaken ? t("humans.nameTaken") : t("humans.nameHint"));
  return (
    <div className="space-y-6">
      <fieldset className="min-w-0">
        <legend className={labelClass}>{t("humans.avatar")}</legend>
        <div className="flex items-start gap-4">
          <BotAvatar
            name={draft.name || t("humans.preview.unnamed")}
            avatar={draft.avatar}
            size="xl"
            className="shrink-0"
          />
          <div className="min-w-0 flex-1">
            <div
              role="radiogroup"
              aria-label={t("humans.avatar")}
              className="grid grid-cols-8 gap-1"
              onKeyDown={(e) => onChoiceKeyDown(e, BOT_AVATAR_PICKS.length, AVATAR_GRID_COLUMNS, pick)}
            >
              {BOT_AVATAR_PICKS.map((emoji, i) => {
                const active = draft.avatar === emoji;
                return (
                  <button
                    key={emoji}
                    type="button"
                    role="radio"
                    data-index={i}
                    aria-checked={active}
                    aria-label={emoji}
                    tabIndex={active || (!picked && i === 0) ? 0 : -1}
                    onClick={() => pick(i)}
                    className={`flex h-8 w-8 items-center justify-center rounded-lg text-lg transition-colors hover:bg-[var(--bg-tertiary)] ${focusRingClass} ${
                      active ? "bg-[var(--accent)]/20 ring-1 ring-[var(--accent)]" : ""
                    }`}
                  >
                    {emoji}
                  </button>
                );
              })}
            </div>
            <div className="mt-2.5 flex flex-wrap items-center gap-1.5">
              <button
                type="button"
                onClick={() => pick(Math.floor(Math.random() * BOT_AVATAR_PICKS.length))}
                className={choiceClass(false)}
              >
                {t("humans.avatarShuffle")}
              </button>
              <button
                type="button"
                aria-pressed={draft.avatar === ""}
                onClick={() => set("avatar", "")}
                className={choiceClass(draft.avatar === "")}
              >
                {t("humans.avatarInitial")}
              </button>
              <input
                type="text"
                aria-label={t("humans.avatarCustom")}
                title={t("humans.avatarCustom")}
                value={picked ? "" : draft.avatar}
                onChange={(e) => set("avatar", clampAvatar(e.target.value))}
                placeholder={t("humans.avatarCustom")}
                autoComplete="off"
                className="w-28 rounded-lg border border-[var(--border-color)] bg-[var(--bg-primary)] px-2 py-1 text-center text-sm text-[var(--text-primary)] placeholder-[var(--text-secondary)] transition-colors focus:border-[var(--accent)] focus:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent)]/40"
              />
            </div>
          </div>
        </div>
      </fieldset>

      <div>
        <label htmlFor="human-name" className={labelClass}>
          {t("common.name")}
        </label>
        <input
          id="human-name"
          ref={nameRef}
          type="text"
          value={draft.name}
          onChange={(e) => set("name", e.target.value)}
          onKeyDown={(e) => {
            // Not while an IME is composing (Chinese / Japanese input).
            if (e.key === "Enter" && !e.nativeEvent.isComposing) {
              e.preventDefault();
              onNext();
            }
          }}
          placeholder={t("humans.namePlaceholder")}
          maxLength={BOT_NAME_MAX_LENGTH}
          autoComplete="off"
          spellCheck={false}
          aria-invalid={error !== null}
          aria-describedby="human-name-hint"
          className={inputClass}
        />
        <p
          id="human-name-hint"
          role={error !== null ? "alert" : undefined}
          className={error !== null ? errorTextClass : nameTaken ? warnClass : hintClass}
        >
          {nameHint}
        </p>
      </div>
    </div>
  );
}

function PersonaStep({
  draft,
  set,
  setStarter,
  editing,
}: {
  draft: HumanDraft;
  set: SetDraft;
  setStarter: (index: number, value: string) => void;
  editing: boolean;
}) {
  const { t } = useTranslation();
  return (
    <div className="space-y-6">
      <div>
        <label htmlFor="human-persona" className={labelClass}>
          {t("humans.persona")}
        </label>
        <textarea
          id="human-persona"
          rows={6}
          value={draft.persona}
          onChange={(e) => set("persona", e.target.value)}
          placeholder={t("humans.personaPlaceholder")}
          className={`${inputClass} resize-y leading-relaxed`}
        />
        <p className={hintClass}>{t("humans.personaHint")}</p>
      </div>

      <fieldset className="min-w-0">
        <legend className={labelClass}>{t("humans.tone")}</legend>
        <div
          role="radiogroup"
          className="flex flex-wrap gap-1.5"
          onKeyDown={(e) =>
            onChoiceKeyDown(e, TONE_CHOICES.length, TONE_CHOICES.length, (i) => set("tone", TONE_CHOICES[i] ?? null))
          }
        >
          {TONE_CHOICES.map((tone, i) => {
            const active = draft.tone === tone;
            return (
              <button
                key={tone ?? "default"}
                type="button"
                role="radio"
                data-index={i}
                aria-checked={active}
                tabIndex={active ? 0 : -1}
                onClick={() => set("tone", tone)}
                className={choiceClass(active)}
              >
                {tone ? t(`humans.tones.${tone}.label`) : t("humans.toneDefault")}
              </button>
            );
          })}
        </div>
        <p className={hintClass}>
          {draft.tone ? t(`humans.tones.${draft.tone}.rule`) : t("humans.toneDefaultHint")}
        </p>
      </fieldset>

      <div>
        <label htmlFor="human-greeting" className={labelClass}>
          {t("humans.greeting")}
          <span className="font-normal"> · {t("common.optional")}</span>
        </label>
        <input
          id="human-greeting"
          type="text"
          value={draft.greeting}
          onChange={(e) => set("greeting", e.target.value)}
          placeholder={t("humans.greetingPlaceholder")}
          maxLength={120}
          className={inputClass}
        />
        <p className={hintClass}>{t("humans.greetingHint")}</p>
      </div>

      <fieldset className="min-w-0">
        <legend className={labelClass}>
          {t("humans.starters")}
          <span className="font-normal"> · {t("common.optional")}</span>
        </legend>
        <div className="space-y-2">
          {draft.starters.map((starter, i) => (
            <div key={i} className="flex items-center gap-2">
              <span aria-hidden="true" className="w-4 shrink-0 text-center text-[11px] text-[var(--text-secondary)]">
                {i + 1}
              </span>
              <input
                type="text"
                aria-label={t("humans.starterPlaceholder", { index: i + 1 })}
                value={starter}
                onChange={(e) => setStarter(i, e.target.value)}
                placeholder={t("humans.starterPlaceholder", { index: i + 1 })}
                maxLength={120}
                className={inputClass}
              />
            </div>
          ))}
        </div>
        <p className={hintClass}>{t("humans.starterHint")}</p>
      </fieldset>

      {editing && (
        <p className="rounded-lg border border-[var(--border-color)] bg-[var(--bg-primary)] px-3 py-2 text-[11px] leading-relaxed text-[var(--text-secondary)]">
          {t("humans.studio.editPersonaNote")}
        </p>
      )}
    </div>
  );
}

function AbilitiesStep({
  draft,
  set,
  workspaces,
  engineOptions,
  statusById,
  readyEngineIds,
  own,
  onInstallEngine,
  onLoginEngine,
  onRedetectEngine,
  onOpenSettings,
  onConfigureEngine,
}: {
  draft: HumanDraft;
  set: SetDraft;
  workspaces: WorkspaceState[];
  engineOptions: SelectableEngine[];
  statusById: Map<string, EngineStatus>;
  readyEngineIds: AgentEngineId[];
  /** The digital human's own folder option: a fresh dedicated one while
   *  creating, its existing folder while editing. */
  own: { value: string; dedicated: boolean; label: string; hint: string; name: string };
  onInstallEngine: (engine: AgentEngineId) => Promise<{ success: boolean; output: string }>;
  onLoginEngine: (engine: AgentEngineId) => Promise<string | null>;
  onRedetectEngine: (engine: AgentEngineId) => Promise<void>;
  onOpenSettings: () => void;
  onConfigureEngine: (engine: AgentEngineId) => void;
}) {
  const { t } = useTranslation();
  const [hintDismissed, setHintDismissed] = useState(false);
  const ownChecked = draft.workspace === own.value;
  const hasWorkspaces = workspaces.length > 0;
  const engineValue = engineOptions.some((o) => o.id === draft.engine) ? draft.engine : engineOptions[0]?.id;
  const picked = engineOptions.find((o) => o.id === engineValue);
  // Install / log in / configure right here, so the wizard does not dead-end
  // on an engine that is not ready yet.
  const showHint = !hintDismissed && !!picked?.note && picked.note !== "disabled";
  const existing = workspaces.find((w) => w.path === draft.workspace);
  const who = draft.name.trim() || t("humans.preview.unnamed");
  const noteLabel: Record<string, string> = {
    "not-installed": t("engines.notInstalled"),
    "needs-config": t("engines.notConfigured"),
    "needs-login": t("engines.needsLogin"),
    disabled: t("settings.acpDisabled"),
  };
  return (
    <div className="space-y-6">
      <div>
        <label htmlFor="human-engine" className={labelClass}>
          {t("humans.engine")}
        </label>
        <select
          id="human-engine"
          value={engineValue}
          onChange={(e) => {
            setHintDismissed(false);
            set("engine", e.target.value as AgentEngineId);
          }}
          className={inputClass}
        >
          {engineOptions.map((o) => (
            <option key={o.id} value={o.id}>
              {engineLabel(o.id, t)}
              {o.note ? ` (${noteLabel[o.note]})` : ""}
            </option>
          ))}
        </select>
        <p className={hintClass}>{t("humans.engineHint")}</p>
        {showHint && (
          <div className="mt-2 rounded-lg border border-[var(--border-color)] bg-[var(--bg-secondary)] px-3 py-2">
            <EngineInstallHint
              engine={engineValue ?? "builtin"}
              status={statusById.get(engineValue ?? "")}
              readyEngineIds={readyEngineIds}
              isReminder={false}
              onInstall={onInstallEngine}
              onLogin={onLoginEngine}
              onRedetect={onRedetectEngine}
              onOpenSettings={onOpenSettings}
              onConfigure={() => onConfigureEngine(engineValue ?? "builtin")}
              onDismiss={() => setHintDismissed(true)}
            />
          </div>
        )}
      </div>

      <fieldset className="min-w-0">
        <legend className={labelClass}>{t("humans.workspace")}</legend>
        <div className="space-y-2">
          <div className={cardClass(ownChecked)}>
            <label className="flex cursor-pointer items-start gap-2.5">
              <input
                type="radio"
                name="human-workspace"
                checked={ownChecked}
                onChange={() => set("workspace", own.value)}
                className="sr-only"
              />
              <span className="min-w-0 flex-1">
                <span className="block text-sm font-medium text-[var(--text-primary)]">{own.label}</span>
                <span className={hintClass}>{own.hint}</span>
              </span>
            </label>
          </div>
          <div className={`${cardClass(!ownChecked)} ${hasWorkspaces ? "" : "opacity-60"}`}>
            <label className={`flex items-start gap-2.5 ${hasWorkspaces ? "cursor-pointer" : ""}`}>
              <input
                type="radio"
                name="human-workspace"
                disabled={!hasWorkspaces}
                checked={!ownChecked}
                onChange={() => {
                  const first = workspaces[0];
                  if (first) set("workspace", first.path);
                }}
                className="sr-only"
              />
              <span className="min-w-0 flex-1">
                <span className="block text-sm font-medium text-[var(--text-primary)]">
                  {t("humans.workspaceExisting")}
                </span>
                <span className={hintClass}>
                  {hasWorkspaces ? t("humans.workspaceExistingHint") : t("humans.workspaceNone")}
                </span>
              </span>
            </label>
            {!ownChecked && hasWorkspaces && (
              <div className="mt-2.5 pl-6">
                <select
                  aria-label={t("humans.workspaceExisting")}
                  value={draft.workspace}
                  onChange={(e) => set("workspace", e.target.value)}
                  className={inputClass}
                >
                  {workspaces.map((w) => (
                    <option key={w.path} value={w.path}>
                      {w.name}
                    </option>
                  ))}
                </select>
              </div>
            )}
          </div>
        </div>
      </fieldset>

      <p className="rounded-xl border border-[var(--border-color)] bg-[var(--bg-primary)] px-3 py-2.5 text-xs leading-relaxed text-[var(--text-secondary)]">
        {t("humans.studio.summary", { name: who, engine: engineLabel(engineValue ?? "builtin", t) })}{" "}
        {ownChecked
          ? own.dedicated
            ? t("humans.studio.summaryDedicated")
            : t("humans.studio.summaryCurrent", { workspace: own.name })
          : t("humans.studio.summaryExisting", { workspace: existing?.name ?? basename(draft.workspace) })}
      </p>
    </div>
  );
}

/**
 * The digital-human studio: a guided create wizard and, on an existing
 * digital human, its editor (same steps, pre-filled). Nothing here blocks on a
 * modal: the one dialog is the destructive "start over", and leaving the
 * studio by any route keeps what was typed for next time (see `resume`).
 */
export default function HumanStudio({
  mode,
  resume,
  bots,
  workspaces,
  defaultEngine,
  engineStatuses,
  readyEngineIds,
  onCreate,
  onUpdate,
  onInstallEngine,
  onLoginEngine,
  onRedetectEngine,
  onOpenSettings,
  onConfigureEngine,
  onStartChat,
  onClose,
  onResumeChange,
}: HumanStudioProps) {
  const { t } = useTranslation();
  const handleDragRegion = useDragRegion();
  const { engines: allEngines } = useAcpAgents();
  const editingBot = mode.kind === "edit" ? mode.bot : null;
  const editing = editingBot !== null;
  const botId = editingBot?.id ?? null;

  // What this session starts from, decided once at mount: the template picked
  // on the home gallery, else what an earlier session left unfinished, else
  // blank (create) / the saved digital human (edit).
  const [{ baseline, startStep, resumed }] = useState<{
    baseline: HumanDraft;
    startStep: StudioStep;
    resumed: boolean;
  }>(() => {
    const saved =
      resume && (mode.kind === "edit" ? resume.botId === mode.bot.id : !mode.templateId) ? resume : null;
    if (mode.kind === "edit") {
      return {
        baseline: saved ? saved.draft : draftFromBot(mode.bot),
        // The caller's step wins over where an earlier visit stopped; what it
        // typed is still there.
        startStep:
          mode.step ?? (saved && saved.step !== "start" ? saved.step : "identity"),
        resumed: saved !== null,
      };
    }
    const tpl = humanTemplate(mode.templateId);
    if (tpl) return { baseline: draftFromTemplate(tpl, defaultEngine, t), startStep: "identity", resumed: false };
    return {
      baseline: saved?.draft ?? emptyDraft(defaultEngine),
      startStep: saved ? saved.step : "start",
      resumed: saved != null,
    };
  });

  const [draft, setDraft] = useState<HumanDraft>(baseline);
  /** The "picked up where you left off" note stays only while what was left
   *  is still on screen: discarding it (start over, another template, a blank
   *  start) takes the note with it. */
  const [showResumed, setShowResumed] = useState(resumed);
  /** What "unchanged" means: the digital human as saved, or an empty form.
   *  Not the resumed baseline — edits undone back to the saved state are not
   *  edits. */
  const pristine = useMemo<HumanDraft>(
    () => (editingBot ? draftFromBot(editingBot) : emptyDraft(defaultEngine)),
    [editingBot, defaultEngine],
  );
  const [step, setStep] = useState<StudioStep>(startStep);
  /** A missing required field: shown next to it, on its own step. */
  const [fieldError, setFieldError] = useState<{ step: FormStep; message: string } | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [confirmRestart, setConfirmRestart] = useState(false);
  /** Bumped on every step change; the effect below moves focus accordingly. */
  const [focusNonce, setFocusNonce] = useState(0);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const nameRef = useRef<HTMLInputElement>(null);
  const focusRef = useRef<"heading" | "name">("heading");
  /** Set once the digital human is saved: there is nothing to resume then. */
  const finishedRef = useRef(false);
  /** The "start over" button; focus returns to it if the confirmation is dismissed. */
  const restartTriggerRef = useRef<HTMLButtonElement | null>(null);
  const getRestartTrigger = useCallback(() => restartTriggerRef.current, []);
  const latestRef = useRef({ draft, step });
  const onResumeChangeRef = useRef(onResumeChange);

  useEffect(() => {
    latestRef.current = { draft, step };
    onResumeChangeRef.current = onResumeChange;
  });

  // Focus follows the step: its heading (announced by assistive tech), or the
  // name field when that is what is missing. Without scrolling: the step is
  // at the top of the column, and on the first step a focus() scroll would
  // chase the panel's slide-in animation — the whole app would slide
  // sideways under it.
  useEffect(() => {
    if (focusRef.current === "name") nameRef.current?.focus({ preventScroll: true });
    else headingRef.current?.focus({ preventScroll: true });
    focusRef.current = "heading";
  }, [focusNonce]);

  // Leaving the studio by any route — a sidebar click, Settings for an
  // engine's API key, Escape — keeps an edited draft for next time.
  useEffect(
    () => () => {
      if (finishedRef.current) return;
      const last = latestRef.current;
      onResumeChangeRef.current(
        draftIsDirty(last.draft, pristine) ? { draft: last.draft, step: last.step, botId } : null,
      );
    },
    [pristine, botId],
  );

  const set = useCallback<SetDraft>((key, value) => {
    setDraft((prev) => ({ ...prev, [key]: value }));
    if (key === "name") setFieldError((prev) => (prev?.step === "identity" ? null : prev));
  }, []);
  const setStarter = useCallback((index: number, value: string) => {
    setDraft((prev) => {
      const starters = [...prev.starters];
      starters[index] = value;
      return { ...prev, starters };
    });
  }, []);

  const jumpTo = useCallback((target: StudioStep, focus: "heading" | "name" = "heading") => {
    focusRef.current = focus;
    setStep(target);
    setFocusNonce((n) => n + 1);
  }, []);

  /** The first step: a wizard that edits has no template step to go back to. */
  const floor: StudioStep = editing ? "identity" : "start";
  const stepIndex = STEP_ORDER.indexOf(step);
  const nextStep = STEP_ORDER[stepIndex + 1] ?? null;

  const nameTaken =
    draft.name.trim() !== "" &&
    bots.some((b) => b.id !== botId && b.name.trim().toLowerCase() === draft.name.trim().toLowerCase());

  const goNext = useCallback(() => {
    if (step === "identity" && !draft.name.trim()) {
      setFieldError({ step: "identity", message: t("humans.errors.nameRequired") });
      jumpTo("identity", "name");
      return;
    }
    if (nextStep) jumpTo(nextStep);
  }, [step, draft.name, nextStep, jumpTo, t]);

  const save = useCallback(async () => {
    if (saving) return;
    if (!draft.name.trim()) {
      setFieldError({ step: "identity", message: t("humans.errors.nameRequired") });
      jumpTo("identity", "name");
      return;
    }
    if (!draft.workspace.trim()) {
      setFieldError({ step: "abilities", message: t("humans.errors.workspaceRequired") });
      jumpTo("abilities");
      return;
    }
    setSaving(true);
    setSaveError(null);
    try {
      const payload = botFromDraft(draft, editingBot ?? undefined);
      if (editingBot) {
        await onUpdate(payload);
        finishedRef.current = true;
        onResumeChange(null);
        onClose();
      } else {
        const created = await onCreate(payload);
        finishedRef.current = true;
        onResumeChange(null);
        onStartChat(created);
      }
    } catch (e) {
      // Nothing was saved: the draft stays (and stays resumable).
      setSaveError(errorText(e));
    } finally {
      setSaving(false);
    }
  }, [saving, draft, editingBot, jumpTo, t, onUpdate, onCreate, onResumeChange, onClose, onStartChat]);

  const pickTemplate = useCallback(
    (tpl: HumanTemplate) => {
      // Swapping templates keeps the name and avatar the user chose themselves.
      const prevTpl = humanTemplate(draft.templateId);
      const ownName = !!prevTpl && draft.name.trim() !== "" && draft.name.trim() !== t(prevTpl.name).trim();
      const ownAvatar = !!prevTpl && draft.avatar !== prevTpl.avatar;
      const next = draftFromTemplate(tpl, draft.engine, t);
      setDraft({
        ...next,
        name: ownName ? draft.name : next.name,
        avatar: ownAvatar ? draft.avatar : next.avatar,
      });
      setFieldError(null);
      setShowResumed(false);
      jumpTo("identity");
    },
    [draft, t, jumpTo],
  );

  const startBlank = useCallback(() => {
    setDraft((prev) => emptyDraft(prev.engine));
    setFieldError(null);
    setShowResumed(false);
    jumpTo("identity");
  }, [jumpTo]);

  /** Throw away what was typed (or edited) and begin again — the one
   *  destructive action of the studio, so it is confirmed. */
  const restart = useCallback(() => {
    onResumeChange(null);
    setDraft(editingBot ? draftFromBot(editingBot) : emptyDraft(draft.engine));
    setFieldError(null);
    setSaveError(null);
    setConfirmRestart(false);
    setShowResumed(false);
    jumpTo(editing ? "identity" : "start");
  }, [draft.engine, editing, editingBot, jumpTo, onResumeChange]);

  const requestClose = useCallback(() => {
    if (!saving) onClose();
  }, [saving, onClose]);

  // Escape closes the studio (the draft is kept). A dialog's own Escape
  // handler stops the event before it gets here.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      e.preventDefault();
      requestClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [requestClose]);

  const statusById = new Map<string, EngineStatus>((engineStatuses ?? []).map((s) => [s.id, s]));
  const engineOptions = enginePickerOptions(allEngines, engineStatuses, readyEngineIds, draft.engine);

  // "Own folder": a fresh dedicated one while creating; while editing, the
  // folder it already has — never a second one. (One saved without a usable
  // folder is offered a fresh one, like a digital human being created.)
  const ownValue = editingBot?.workspace.trim() || NEW_BOT_WORKSPACE;
  const fresh = ownValue === NEW_BOT_WORKSPACE;
  const ownIsDedicated = isDedicatedBotWorkspace(ownValue);
  const ownName = basename(ownValue);
  const own = {
    value: ownValue,
    // A folder nothing else works in: the summary and the hint say so.
    dedicated: fresh || ownIsDedicated,
    name: ownName,
    label: fresh || ownIsDedicated ? t("humans.workspaceDedicated") : t("humans.workspaceCurrent"),
    hint: fresh
      ? t("humans.workspaceDedicatedHint")
      : ownIsDedicated
        ? t("humans.workspaceOwnHint", { name: ownName })
        : t("humans.workspaceCurrentHint", { name: ownName }),
  };

  const title = editing ? t("humans.studio.editTitle") : t("humans.studio.createTitle");
  const template = humanTemplate(draft.templateId);
  const heading =
    step === "start"
      ? [t("humans.studio.pickTitle"), t("humans.studio.pickHint")]
      : step === "identity"
        ? [t("humans.studio.identityTitle"), t("humans.studio.identityHint")]
        : step === "persona"
          ? [t("humans.studio.personaTitle"), t("humans.studio.personaHint")]
          : [t("humans.studio.abilitiesTitle"), t("humans.studio.abilitiesHint")];
  const primaryLabel =
    step !== "abilities"
      ? t("common.next")
      : saving
        ? editing
          ? t("humans.studio.savingEdit")
          : t("humans.studio.saving")
        : editing
          ? t("humans.studio.save")
          : t("humans.studio.createAndChat");
  /** On the template step: something is already filled in (a template was
   *  picked, or an earlier session is being resumed). */
  const hasContent = draftIsDirty(draft, emptyDraft(draft.engine));

  const steps: { id: StudioStep; label: string }[] = [
    ...(editing ? [] : [{ id: "start" as const, label: t("humans.studio.steps.start") }]),
    { id: "identity", label: t("humans.studio.steps.identity") },
    { id: "persona", label: t("humans.studio.steps.persona") },
    { id: "abilities", label: t("humans.studio.steps.abilities") },
  ];

  const nameError = fieldError?.step === "identity" ? fieldError.message : null;
  const workspaceError = fieldError?.step === "abilities" ? fieldError.message : null;

  return (
    <div className="settings-enter flex min-h-0 flex-1 flex-col bg-[var(--bg-secondary)]">
      {/* Header — drag empty areas to move the window */}
      <header
        onMouseDown={handleDragRegion}
        className="flex shrink-0 items-center gap-3 border-b border-[var(--border-color)] px-5 py-3"
      >
        <BotAvatar name={draft.name || title} avatar={draft.avatar} className="shrink-0" />
        <div className="min-w-0 flex-1">
          <h1 className="truncate text-base font-semibold text-[var(--text-primary)]">{title}</h1>
          {template && (
            <p className="truncate text-[11px] text-[var(--text-secondary)]">
              {t("humans.studio.fromTemplate", { name: t(template.label) })}
            </p>
          )}
        </div>
        <button
          type="button"
          onClick={requestClose}
          disabled={saving}
          className={iconButtonClass}
          title={t("common.close")}
          aria-label={t("common.close")}
        >
          <svg width="18" height="18" viewBox="0 0 18 18" fill="none">
            <path d="M4 4L14 14M14 4L4 14" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
          </svg>
        </button>
      </header>

      {/* Steps — every step is reachable from here */}
      <nav
        aria-label={t("humans.studio.stepsLabel")}
        className="shrink-0 border-b border-[var(--border-color)] px-5 py-2"
      >
        <ol className="mx-auto flex w-full max-w-5xl flex-wrap items-center">
          {steps.map((item, i) => {
            const current = item.id === step;
            const done = STEP_ORDER.indexOf(item.id) < stepIndex;
            return (
              <li key={item.id} className="flex items-center">
                {i > 0 && (
                  <span aria-hidden="true" className="px-1.5 text-[var(--text-secondary)] opacity-60">
                    ›
                  </span>
                )}
                <button
                  type="button"
                  onClick={() => jumpTo(item.id)}
                  aria-current={current ? "step" : undefined}
                  className={`flex items-center gap-1.5 rounded-full px-2.5 py-1 text-xs transition-colors hover:bg-[var(--bg-tertiary)] ${focusRingClass} ${
                    current
                      ? "bg-[var(--accent)]/15 font-medium text-[var(--accent)]"
                      : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                  }`}
                >
                  <span
                    className={`flex h-4 w-4 items-center justify-center rounded-full text-[10px] ${
                      current
                        ? "bg-[var(--accent)] text-white"
                        : done
                          ? "bg-[var(--accent)]/25 text-[var(--accent)]"
                          : "bg-[var(--bg-tertiary)]"
                    }`}
                  >
                    {done ? "✓" : i + 1}
                  </span>
                  {item.label}
                </button>
              </li>
            );
          })}
        </ol>
      </nav>

      <div className="flex-1 overflow-y-auto">
        <div className="@container mx-auto w-full max-w-5xl px-5 py-6">
          <div className={step === "start" ? "" : "grid gap-6 @4xl:grid-cols-[minmax(0,1fr)_300px]"}>
            <div className="min-w-0">
              {showResumed && (
                <div className="mb-5 flex items-center gap-3 rounded-xl border border-[var(--accent)]/30 bg-[var(--accent)]/10 px-3.5 py-2.5">
                  <p className="min-w-0 flex-1 text-xs leading-relaxed text-[var(--text-primary)]">
                    {t("humans.studio.resumed")}
                  </p>
                  <button
                    type="button"
                    onClick={(e) => {
                      restartTriggerRef.current = e.currentTarget;
                      setConfirmRestart(true);
                    }}
                    className={`shrink-0 rounded-md px-2 py-1 text-xs text-[var(--text-secondary)] hover:bg-[var(--bg-tertiary)] hover:text-[var(--text-primary)] ${focusRingClass}`}
                  >
                    {t("humans.studio.restart")}
                  </button>
                </div>
              )}

              {step !== "start" && (
                <div className="mb-5 @4xl:hidden">
                  <HumanPreview draft={draft} t={t} />
                </div>
              )}

              <StepHeading ref={headingRef} title={heading[0]} hint={heading[1]} />

              {step === "start" && (
                <StartStep draft={draft} onPickTemplate={pickTemplate} onStartBlank={startBlank} />
              )}
              {step === "identity" && (
                <IdentityStep
                  draft={draft}
                  set={set}
                  nameRef={nameRef}
                  error={nameError}
                  nameTaken={nameTaken}
                  onNext={goNext}
                />
              )}
              {step === "persona" && (
                <PersonaStep draft={draft} set={set} setStarter={setStarter} editing={editing} />
              )}
              {step === "abilities" && (
                <>
                  <AbilitiesStep
                    draft={draft}
                    set={set}
                    workspaces={workspaces}
                    engineOptions={engineOptions}
                    statusById={statusById}
                    readyEngineIds={readyEngineIds}
                    own={own}
                    onInstallEngine={onInstallEngine}
                    onLoginEngine={onLoginEngine}
                    onRedetectEngine={onRedetectEngine}
                    onOpenSettings={onOpenSettings}
                    onConfigureEngine={onConfigureEngine}
                  />
                  {workspaceError && (
                    <p role="alert" className="mt-3 text-[11px] leading-relaxed text-red-400">
                      {workspaceError}
                    </p>
                  )}
                </>
              )}
            </div>

            {step !== "start" && (
              <div className="hidden @4xl:block">
                <div className="sticky top-6">
                  <HumanPreview draft={draft} t={t} />
                </div>
              </div>
            )}
          </div>
        </div>
      </div>

      {saveError && (
        <div
          role="alert"
          className="shrink-0 border-t border-red-500/30 bg-red-500/10 px-5 py-2.5 text-xs text-red-300 [overflow-wrap:anywhere]"
        >
          {t("humans.studio.saveFailed", { error: saveError })}
        </div>
      )}

      <footer className="flex shrink-0 items-center justify-between gap-3 border-t border-[var(--border-color)] px-5 py-3">
        {step === floor ? (
          <button type="button" onClick={requestClose} disabled={saving} className={secondaryButtonClass}>
            {t("common.cancel")}
          </button>
        ) : (
          <button
            type="button"
            onClick={() => jumpTo(STEP_ORDER[stepIndex - 1] ?? floor)}
            disabled={saving}
            className={secondaryButtonClass}
          >
            {t("common.back")}
          </button>
        )}
        {step === "start" ? (
          hasContent ? (
            <button type="button" onClick={() => jumpTo("identity")} className={secondaryButtonClass}>
              {t("humans.studio.continueFilling")}
            </button>
          ) : (
            <p className="text-xs text-[var(--text-secondary)]">{t("humans.studio.pickHintShort")}</p>
          )
        ) : (
          <button
            type="button"
            onClick={step === "abilities" ? () => void save() : goNext}
            disabled={saving || (!!editingBot && step === "abilities" && !draftIsDirty(draft, pristine))}
            className={primaryButtonClass}
          >
            {primaryLabel}
          </button>
        )}
      </footer>

      <ConfirmDialog
        open={confirmRestart}
        title={t("humans.studio.restartTitle")}
        body={t("humans.studio.restartBody")}
        confirmLabel={t("humans.studio.restart")}
        cancelLabel={t("humans.studio.keepEditing")}
        danger
        onConfirm={restart}
        onCancel={() => setConfirmRestart(false)}
        returnFocusTo={getRestartTrigger}
      />
    </div>
  );
}
