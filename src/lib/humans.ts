// Digital humans (persisted as `Bot` in `bots.json`): the pure logic shared by
// the studio (create / edit wizard), the home gallery, the sidebar and the
// chat. No React and no i18n instance here — every piece of user-readable text
// arrives through the `t` function — so all of it runs under
// `node --test scripts/tests/humans.test.ts`.

import type { TFunction } from "i18next";
import type { AgentEngineId, Bot, BotTone } from "../types";
import { canonicalEngineId, isBotTone } from "../types";

/** Workspace value meaning "give this digital human a fresh dedicated
 *  folder". `create_bot` resolves it on the backend, so no folder is left
 *  behind when the digital human itself is not created. Never persisted. */
export const NEW_BOT_WORKSPACE = "__new__";

export const BOT_NAME_MAX_LENGTH = 24;
/** The most an avatar may hold, in UTF-16 units: a joined emoji such as
 *  🧑‍💻 or a family, or a couple of initials — never a sentence. */
export const BOT_AVATAR_MAX_LENGTH = 16;
/** Opening questions offered in an empty conversation. */
export const BOT_STARTER_COUNT = 3;

/** A digital human's tone preset, or undefined when it has none (including a
 *  value this build does not know). */
export function botTone(bot: Pick<Bot, "tone"> | undefined): BotTone | undefined {
  return bot && isBotTone(bot.tone) ? bot.tone : undefined;
}

/** The text sent to the model as a digital human's prompt: its persona, the
 *  rule describing its tone (when one is set) and a note naming it, so it can
 *  answer to its own name even when the persona never mentions it. */
export function botPrompt(bot: Pick<Bot, "name" | "persona" | "tone">, t: TFunction): string {
  const tone = botTone(bot);
  return [
    bot.persona.trim(),
    tone ? t(`humans.tones.${tone}.rule`).trim() : "",
    t("humans.promptNameNote", { name: bot.name.trim() }),
  ]
    .filter(Boolean)
    .join("\n\n");
}

/** One line introducing a digital human on a card: the first line of its
 *  persona without list or heading markers, clamped; `fallback` when it has
 *  no persona at all. */
export function botTagline(
  bot: Pick<Bot, "persona">,
  fallback: string,
): string {
  const line = bot.persona
    .split(/\r?\n/)
    .map((raw) => raw.replace(/^\s*(?:#{1,6}\s|>\s*|[-*+•]\s+|\d+[.)]\s+)/, "").trim())
    .find((raw) => raw.length > 0);
  if (!line) return fallback;
  return line.length > 60 ? `${line.slice(0, 60)}…` : line;
}

/** The opening line of an empty conversation: the digital human's own, else
 *  a generic one that names it. */
export function botGreeting(bot: Pick<Bot, "name" | "greeting">, t: TFunction): string {
  const own = (bot.greeting ?? "").trim();
  return own || t("humans.defaultGreeting", { name: bot.name });
}

/** Opening questions offered in an empty conversation: the digital human's
 *  own (trimmed, non-empty, at most three), else three generic ones. */
export function botStarters(
  bot: Pick<Bot, "starters"> | undefined,
  t: TFunction,
): string[] {
  const own = normalizeStarters(bot?.starters ?? []);
  if (own.length > 0) return own;
  return ["intro", "help", "today"].map((key) => t(`humans.defaultStarters.${key}`));
}

/** Clean up the starter inputs: trimmed, non-empty, de-duplicated, at most
 *  `BOT_STARTER_COUNT`. */
export function normalizeStarters(values: readonly (string | null | undefined)[]): string[] {
  const out: string[] = [];
  for (const value of values) {
    const text = (value ?? "").trim();
    if (text && !out.includes(text)) out.push(text);
    if (out.length === BOT_STARTER_COUNT) break;
  }
  return out;
}

/** The character shown when a digital human has no avatar: the first
 *  character of its name (the first letter of a Latin word). */
export function botInitial(name: string): string {
  return (Array.from(name.trim())[0] ?? "?").toUpperCase();
}

/** A stable hue (0–359) for a name, so an avatar-less digital human keeps
 *  the same color everywhere and across restarts. */
export function nameHue(name: string): number {
  let hash = 0;
  for (const ch of name) hash = (hash * 31 + (ch.codePointAt(0) ?? 0)) % 100000;
  return (hash * 359) / 99999;
}

/** True for a folder of the shape `create_bot` makes for a digital human:
 *  `<data dir>/bot_workspaces/<name>-<id>`. Known by its shape alone (the
 *  frontend does not know the data directory), so it is only ever used for
 *  wording. */
export function isDedicatedBotWorkspace(path: string): boolean {
  return /(?:^|[\\/])bot_workspaces[\\/][^\\/]+$/.test(path);
}

// ---------------------------------------------------------------------------
// Templates — the low-barrier starting points of the create wizard
// ---------------------------------------------------------------------------

export interface HumanTemplate {
  id: string;
  avatar: string;
  tone: BotTone;
  /** i18n keys for everything the user reads (and later edits). `label` and
   *  `description` present the template on a card; the rest pre-fill the
   *  draft — `name` is the digital human's suggested name. */
  label: string;
  description: string;
  name: string;
  persona: string;
  greeting: string;
  starters: readonly [string, string, string];
}

function template(id: string, avatar: string, tone: BotTone): HumanTemplate {
  const base = `humans.templates.${id}`;
  return {
    id,
    avatar,
    tone,
    label: `${base}.label`,
    description: `${base}.description`,
    name: `${base}.name`,
    persona: `${base}.persona`,
    greeting: `${base}.greeting`,
    starters: [`${base}.starter1`, `${base}.starter2`, `${base}.starter3`],
  };
}

/** The starting points of the create wizard, in display order. Every text
 *  lives in the locale files under `humans.templates.<id>`. */
export const HUMAN_TEMPLATES: readonly HumanTemplate[] = [
  template("coder", "🧑‍💻", "concise"),
  template("writer", "✍️", "professional"),
  template("product", "🧭", "professional"),
  template("analyst", "📊", "professional"),
  template("english-coach", "🌍", "warm"),
  template("reader", "📚", "patient"),
  template("friend", "🌤️", "warm"),
  template("planner", "⚡", "concise"),
];

export function humanTemplate(id: string | null | undefined): HumanTemplate | undefined {
  return HUMAN_TEMPLATES.find((tpl) => tpl.id === id);
}

/** What the create wizard edits. `starters` always has three slots; an empty
 *  slot is one the user did not fill. */
export interface HumanDraft {
  /** null while creating; the digital human's id while editing. */
  id: string | null;
  /** Template the draft was started from, for display only. */
  templateId: string | null;
  name: string;
  /** Avatar glyph; "" shows (and stores) the initial-letter avatar. */
  avatar: string;
  persona: string;
  tone: BotTone | null;
  greeting: string;
  starters: string[];
  /** A workspace path, or `NEW_BOT_WORKSPACE` for a fresh dedicated folder. */
  workspace: string;
  engine: AgentEngineId;
}

/** A blank draft: nothing pre-filled, an initial-letter avatar, and the
 *  engine a new conversation would start on. */
export function emptyDraft(engine: AgentEngineId): HumanDraft {
  return {
    id: null,
    templateId: null,
    name: "",
    avatar: "",
    persona: "",
    tone: null,
    greeting: "",
    starters: ["", "", ""],
    workspace: NEW_BOT_WORKSPACE,
    engine,
  };
}

/** The newest message across some conversations, or undefined when there is
 *  none: an empty conversation is not activity. */
export function lastActiveAt(
  conversations: readonly { messages: readonly unknown[]; updatedAt: number }[],
): number | undefined {
  let latest: number | undefined;
  for (const conversation of conversations) {
    if (conversation.messages.length === 0) continue;
    latest = Math.max(latest ?? 0, conversation.updatedAt);
  }
  return latest;
}

/** The order of the digital-human lists (sidebar, home): by when they were
 *  last really chatted with, else by when they were created — most recent
 *  first, ties keeping their order. Opening and closing an empty conversation
 *  must not reshuffle either list, so it does not count. */
export function sortHumans<T extends Pick<Bot, "id" | "created_at">>(
  bots: readonly T[],
  lastActive: ReadonlyMap<string, number>,
): T[] {
  const key = (bot: T) => lastActive.get(bot.id) ?? (Date.parse(bot.created_at) || 0);
  return [...bots].sort((a, b) => key(b) - key(a));
}

/** What is kept of a typed, pasted or stored avatar: cut at whole characters
 *  (never in the middle of an emoji), and never left ending in an emoji
 *  joiner. An empty result means "use the first character of the name". */
export function clampAvatar(raw: string): string {
  const chars = Array.from(raw);
  let used = 0;
  let end = 0;
  while (end < chars.length && used + chars[end].length <= BOT_AVATAR_MAX_LENGTH) {
    used += chars[end].length;
    end += 1;
  }
  return chars.slice(0, end).join("").replace(/\u200d+$/, "").trim();
}

/** A draft pre-filled from a template. */
export function draftFromTemplate(tpl: HumanTemplate, engine: AgentEngineId, t: TFunction): HumanDraft {
  const text = (key: string): string => t(key);
  return {
    ...emptyDraft(engine),
    templateId: tpl.id,
    name: text(tpl.name).trim(),
    avatar: tpl.avatar,
    persona: text(tpl.persona).trim(),
    tone: tpl.tone,
    greeting: text(tpl.greeting).trim(),
    starters: [0, 1, 2].map((i) => text(tpl.starters[i] ?? "").trim()),
  };
}

/** An existing digital human as the edit wizard's draft. Its folder is kept
 *  as-is; one saved without a usable folder asks for a dedicated one on its
 *  next save, like a digital human being created. */
export function draftFromBot(bot: Bot): HumanDraft {
  return {
    id: bot.id,
    templateId: null,
    name: bot.name,
    avatar: clampAvatar(bot.avatar ?? ""),
    persona: bot.persona,
    tone: botTone(bot) ?? null,
    greeting: (bot.greeting ?? "").trim(),
    starters: [...normalizeStarters(bot.starters ?? []), "", "", ""].slice(0, BOT_STARTER_COUNT),
    workspace: bot.workspace.trim() || NEW_BOT_WORKSPACE,
    // A legacy engine id (a native `claude` / `codex` written by an older
    // build) is saved back as the ACP agent it maps onto.
    engine: canonicalEngineId(bot.engine) as AgentEngineId,
  };
}

/** The digital human a draft saves as. `existing` (the digital human being
 *  edited) supplies the fields the wizard does not touch: id and creation
 *  time. The new optional fields are `null` when unset, so a file written
 *  before they existed stays byte-identical after a round trip. */
export function botFromDraft(draft: HumanDraft, existing?: Bot): Bot {
  return {
    id: existing?.id ?? "",
    name: draft.name.trim(),
    avatar: clampAvatar(draft.avatar) || null,
    persona: draft.persona.trim(),
    workspace: draft.workspace,
    engine: draft.engine,
    created_at: existing?.created_at ?? "",
    greeting: draft.greeting.trim() || null,
    starters: normalizeStarters(draft.starters),
    tone: draft.tone,
  };
}

/** Whether a draft differs from the digital human it edits (the "discard
 *  changes?" guard). Blank-only differences do not count. */
export function draftIsDirty(draft: HumanDraft, initial: HumanDraft): boolean {
  const shape = (d: HumanDraft) =>
    JSON.stringify([
      d.id,
      d.name.trim(),
      clampAvatar(d.avatar),
      d.persona.trim(),
      d.tone,
      d.greeting.trim(),
      normalizeStarters(d.starters),
      d.workspace,
      d.engine,
    ]);
  return shape(draft) !== shape(initial);
}

/**
 * Avatars offered by the picker, in display order: the templates' own looks
 * come first, so that a digital human started from a template shows its avatar
 * as picked rather than as something the grid does not know. Emoji only, each
 * rendered natively on macOS, Windows and Linux. The first row is exactly the
 * eight templates (see `AVATAR_GRID_COLUMNS` in the studio).
 */
export const BOT_AVATAR_PICKS: readonly string[] = [
  ...new Set([
    ...HUMAN_TEMPLATES.map((tpl) => tpl.avatar),
    "🦊", "🐼", "🐱", "🐶", "🐸", "🐰", "🦁", "🐯",
    "🐨", "🐵", "🦉", "🐺", "🐳", "🦄", "🐲", "🦋",
    "🐝", "🐢", "🐙", "🦀", "🌵", "🌸", "🍄", "🌈",
    "🌙", "☀️", "⭐", "🔥", "💎", "🎧", "🎨", "🧩",
    "🚀", "🧠", "💡", "🤖", "🧙", "🦸", "👩‍💻", "🧑‍🚀",
  ]),
];
