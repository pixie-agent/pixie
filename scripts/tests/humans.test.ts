// Digital-human pure logic with no test runner in the project: run with
//   node --test scripts/tests/humans.test.ts
// (Node 22 strips the type annotations itself; nothing is bundled from here.)
// These are the pieces behind the studio, the home gallery, the sidebar rows
// and the prompt a digital human's conversation starts with.
import assert from "node:assert/strict";
import { test } from "node:test";
import type { TFunction } from "i18next";
import { BOT_TONES, type Bot } from "../../src/types.ts";
import {
  BOT_AVATAR_PICKS,
  BOT_AVATAR_MAX_LENGTH,
  BOT_STARTER_COUNT,
  HUMAN_TEMPLATES,
  NEW_BOT_WORKSPACE,
  botFromDraft,
  botGreeting,
  botInitial,
  botPrompt,
  botStarters,
  botTagline,
  botTone,
  clampAvatar,
  draftFromBot,
  draftFromTemplate,
  draftIsDirty,
  emptyDraft,
  humanTemplate,
  isDedicatedBotWorkspace,
  lastActiveAt,
  nameHue,
  normalizeStarters,
  sortHumans,
} from "../../src/lib/humans.ts";

/** Stands in for i18next: answers with the key, plus the name it was given. */
function fakeT(): TFunction {
  return ((key: string, options?: { name?: string }) =>
    options?.name ? `${key}|${options.name}` : key) as unknown as TFunction;
}

const t = fakeT();

function digitalHuman(overrides: Partial<Bot> = {}): Bot {
  return {
    id: "b1",
    name: "小狐",
    avatar: "🦊",
    persona: "你是一只机灵的狐狸。",
    workspace: "/data/bot_workspaces/小狐-1a2b3c4d",
    engine: "builtin",
    created_at: "2026-12-21T08:00:00+00:00",
    ...overrides,
  };
}

test("the prompt is the persona, then the tone rule, then the name note", () => {
  const prompt = botPrompt(digitalHuman({ tone: "warm" }), t);
  assert.equal(
    prompt,
    [
      "你是一只机灵的狐狸。",
      "humans.tones.warm.rule",
      "humans.promptNameNote|小狐",
    ].join("\n\n"),
  );
  // The name note is what lets a digital human answer to a name its persona
  // never mentions (every template persona is written without one).
  assert.match(prompt, /小狐/);
});

test("an unknown tone reads as no tone, everywhere", () => {
  // A tone id written by a newer build must not break this one's prompt.
  const newer = { ...digitalHuman(), tone: "sarcastic" as never };
  assert.equal(botTone(newer), undefined);
  assert.equal(botPrompt(newer, t), "你是一只机灵的狐狸。\n\nhumans.promptNameNote|小狐");
  // Unset, in the shapes older data and the wizard use.
  assert.equal(botTone(digitalHuman()), undefined);
  assert.equal(botTone(digitalHuman({ tone: null })), undefined);
  assert.equal(botTone(undefined), undefined);
  // The empty parts never leave a blank paragraph behind.
  assert.equal(botPrompt({ name: "  ", persona: "  ", tone: null }, t), "humans.promptNameNote");
});

test("the tagline is the first line of the persona, cleaned and clamped", () => {
  // List and heading markers go; blank lines are skipped.
  assert.equal(
    botTagline({ persona: "\n\n## 一位耐心的英语外教\n- 陪你练口语" }, "fallback"),
    "一位耐心的英语外教",
  );
  assert.equal(botTagline({ persona: "- 帮你写代码\n- 查 Bug" }, "fallback"), "帮你写代码");
  assert.equal(botTagline({ persona: "1. 梳理需求\n2. 排优先级" }, "fallback"), "梳理需求");
  // The first line is not shortened to a lie: it is cut with an ellipsis.
  const long = "很".repeat(80);
  assert.equal(botTagline({ persona: long }, "fallback"), `${"很".repeat(60)}…`);
  assert.equal(botTagline({ persona: "刚好六十个字".repeat(10) }, "fallback").length, 60);
  // No persona at all: the caller's line.
  assert.equal(botTagline({ persona: "   \n " }, "还没有写人设"), "还没有写人设");
});

test("the opening line and opening questions fall back to defaults that name the digital human", () => {
  // Its own.
  assert.equal(botGreeting({ name: "小狐", greeting: " 来啦。 " }, t), "来啦。");
  assert.deepEqual(botStarters({ starters: [" 你是谁 ", "", "会什么"] }, t), ["你是谁", "会什么"]);
  // None written: generic ones — the greeting names the digital human.
  assert.equal(botGreeting({ name: "小狐", greeting: null }, t), "humans.defaultGreeting|小狐");
  assert.deepEqual(botStarters({ starters: null }, t), [
    "humans.defaultStarters.intro",
    "humans.defaultStarters.help",
    "humans.defaultStarters.today",
  ]);
  // Never sent to a digital human that is gone, either.
  assert.deepEqual(botStarters(undefined, t), botStarters({ starters: [] }, t));
});

test("opening questions are trimmed, de-duplicated and capped at three", () => {
  assert.equal(BOT_STARTER_COUNT, 3);
  assert.deepEqual(
    normalizeStarters(["  帮我看看报错 ", "", null, "帮我看看报错", "写个脚本", undefined, "多出来的"]),
    ["帮我看看报错", "写个脚本", "多出来的"],
  );
  assert.deepEqual(normalizeStarters([]), []);
});

test("without an avatar a digital human shows the first character of its name, in a colour that stays put", () => {
  assert.equal(botInitial(" 小狐 "), "小");
  assert.equal(botInitial("emma"), "E");
  // Outside the Basic Multilingual Plane is still ONE character.
  assert.equal(botInitial("🦊阿 fox"), "🦊");
  assert.equal(botInitial("   "), "?");
  // The colour is a pure function of the name (the same everywhere, after a
  // restart) and two names hardly ever share one.
  assert.equal(nameHue("小狐"), nameHue("小狐"));
  assert.ok(nameHue("小狐") >= 0 && nameHue("小狐") < 360);
  const hues = new Set(["小狐", "阿笔", "Emma", "书虫", "Dev", "Page", "ハル", "しおり", " Tempo"].map(nameHue));
  assert.ok(hues.size >= 8);
});

test("a dedicated folder is recognised by its shape, whatever it is called", () => {
  // What `create_bot` makes: `<data dir>/bot_workspaces/<name>-<id>`, on
  // either kind of separator.
  assert.ok(isDedicatedBotWorkspace("/Users/me/Library/Application Support/com.pixie.Pixie/bot_workspaces/小狐-1a2b3c4d"));
  assert.ok(isDedicatedBotWorkspace("C:\\Users\\me\\AppData\\com.pixie.Pixie\\bot_workspaces\\Dev-9f8e7d6c"));
  // A project of the user's, something deeper inside the folder, and the
  // parent itself are not one. (The check cannot tell the data directory
  // apart from a folder of the user's that is laid out the same way; only
  // wording depends on it, and only ever in the safe direction.)
  assert.ok(!isDedicatedBotWorkspace("/Users/me/project"));
  assert.ok(!isDedicatedBotWorkspace("/data/bot_workspaces/小狐-1a2b3c4d/src"));
  assert.ok(!isDedicatedBotWorkspace("/data/bot_workspaces"));
  assert.ok(!isDedicatedBotWorkspace("/data/bot_workspaces/"));
  assert.ok(!isDedicatedBotWorkspace(""));
});

test("a digital human and its draft are the same thing in both directions", () => {
  const bot = digitalHuman({
    greeting: "来啦。",
    starters: ["你是谁", "会什么", "陪你聊天"],
    tone: "patient",
    avatar: null,
  });
  const draft = draftFromBot(bot);
  assert.equal(draft.id, bot.id);
  assert.equal(draft.avatar, "");
  assert.equal(draft.starters.length, BOT_STARTER_COUNT);
  assert.deepEqual(draft.starters, ["你是谁", "会什么", "陪你聊天"]);
  assert.equal(draft.tone, "patient");
  assert.equal(draft.workspace, bot.workspace);

  const back = botFromDraft(draft, bot);
  assert.deepEqual(back, bot);
  assert.ok(!draftIsDirty(draft, draftFromBot(bot)), "an untouched draft is not a change");
});

test("a digital human as older data wrote it loads, and is saved back in today's shape", () => {
  // Before greeting / starters / tone existed; a native engine id; no avatar.
  const legacy = {
    id: "b0",
    name: "阿码",
    avatar: null,
    persona: "你是代码搭档",
    workspace: "/data/bot_workspaces/bot-0f1e2d3c",
    engine: "claude",
    created_at: "2026-11-01T00:00:00+00:00",
  } as Bot;
  const draft = draftFromBot(legacy);
  assert.equal(draft.engine, "acp/claude");
  assert.equal(draft.tone, null);
  assert.equal(draft.greeting, "");
  assert.deepEqual(draft.starters, ["", "", ""]);
  const back = botFromDraft(draft, legacy);
  assert.equal(back.engine, "acp/claude");
  // Unset stays unset: nothing is written into bots.json for it.
  assert.equal(back.avatar, null);
  assert.equal(back.greeting, null);
  assert.deepEqual(back.starters, []);
  assert.equal(back.tone, null);
});

test("a draft saved without a usable folder asks for a dedicated one", () => {
  const blank = draftFromBot(digitalHuman({ workspace: "   " }));
  assert.equal(blank.workspace, NEW_BOT_WORKSPACE);
  // Opening the studio on it is not, by itself, a change.
  assert.ok(!draftIsDirty(blank, blank));
  // A digital human that already has its folder keeps it: editing never
  // makes a second one.
  assert.equal(
    draftFromBot(digitalHuman({ workspace: "/Users/me/project" })).workspace,
    "/Users/me/project",
  );
});

test("a draft only counts as a change when something was really edited", () => {
  const bot = digitalHuman({ starters: ["你是谁"] });
  const untouched = draftFromBot(bot);
  // Trimming, and the empty starter slots, are the same digital human.
  assert.ok(!draftIsDirty({ ...untouched, name: ` ${bot.name} `, starters: ["你是谁", "  ", ""] }, untouched));
  const changes: Partial<typeof untouched>[] = [
    { name: "小狸" },
    { avatar: "" },
    { persona: `${bot.persona}也爱聊天。` },
    { tone: "warm" },
    { greeting: "来啦。" },
    { starters: ["你是谁", "会什么"] },
    { workspace: "/Users/me/project" },
    { engine: "acp/claude" },
  ];
  for (const change of changes) {
    assert.ok(draftIsDirty({ ...untouched, ...change }, untouched), JSON.stringify(change));
  }
});

test("a new digital human leaves id and creation time to the backend", () => {
  const draft = { ...emptyDraft("builtin"), name: " 小狐 ", avatar: "  ", persona: " 你是狐狸 " };
  assert.equal(draft.workspace, NEW_BOT_WORKSPACE);
  assert.equal(draft.tone, null);
  assert.deepEqual(draft.starters, ["", "", ""]);
  const bot = botFromDraft(draft);
  assert.deepEqual(bot, {
    id: "",
    name: "小狐",
    avatar: null,
    persona: "你是狐狸",
    workspace: NEW_BOT_WORKSPACE,
    engine: "builtin",
    created_at: "",
    greeting: null,
    starters: [],
    tone: null,
  });
});

test("every template fills in a whole digital human", () => {
  assert.ok(HUMAN_TEMPLATES.length >= 6);
  const ids = new Set<string>();
  const avatars = new Set<string>();
  for (const tpl of HUMAN_TEMPLATES) {
    assert.ok(!ids.has(tpl.id), `template id used twice: ${tpl.id}`);
    ids.add(tpl.id);
    assert.ok(!avatars.has(tpl.avatar), `avatar used twice: ${tpl.avatar}`);
    avatars.add(tpl.avatar);
    // The tone a template sets must be one the picker offers.
    assert.ok((BOT_TONES as readonly string[]).includes(tpl.tone), `${tpl.id}: unknown tone ${String(tpl.tone)}`);
    // Its look must be one the avatar grid offers, or the wizard would open on
    // a template with nothing selected.
    assert.ok(BOT_AVATAR_PICKS.includes(tpl.avatar), `${tpl.id}: avatar not in the picker`);
    // Every text is addressed by a key under the template's own id.
    for (const key of [tpl.label, tpl.description, tpl.name, tpl.persona, tpl.greeting, ...tpl.starters]) {
      assert.ok(key.startsWith(`humans.templates.${tpl.id}.`), key);
    }
    assert.equal(tpl.starters.length, BOT_STARTER_COUNT);
    const draft = draftFromTemplate(tpl, "builtin", t);
    assert.equal(draft.templateId, tpl.id);
    assert.equal(draft.name, tpl.name);
    assert.equal(draft.avatar, tpl.avatar);
    assert.equal(draft.persona, tpl.persona);
    assert.equal(draft.tone, tpl.tone);
    assert.equal(draft.workspace, NEW_BOT_WORKSPACE);
    assert.deepEqual(draft.starters, [...tpl.starters]);
    assert.equal(humanTemplate(tpl.id), tpl);
  }
  assert.equal(humanTemplate("no-such-template"), undefined);
  assert.equal(humanTemplate(null), undefined);
  // The first row of the picker is the templates, so that row is full.
  assert.equal(HUMAN_TEMPLATES.length, 8);
  assert.deepEqual([...BOT_AVATAR_PICKS.slice(0, 8)], HUMAN_TEMPLATES.map((tpl) => tpl.avatar));
  assert.equal(new Set(BOT_AVATAR_PICKS).size, BOT_AVATAR_PICKS.length);
  for (const emoji of BOT_AVATAR_PICKS) {
    assert.equal(emoji.trim(), emoji);
    // Whatever the picker offers must survive being typed into the custom field.
    assert.equal(clampAvatar(emoji), emoji);
  }
});

test("a custom avatar is kept whole and short", () => {
  // A joined emoji is 5 UTF-16 units: a naive length cap cuts it in half.
  assert.equal(clampAvatar("🧑‍💻"), "🧑‍💻");
  assert.equal(clampAvatar("  👩‍💻 "), "👩‍💻");
  assert.equal(clampAvatar(""), "");
  assert.equal(clampAvatar("   "), "");
  const long = clampAvatar("字".repeat(40));
  assert.equal(long.length, BOT_AVATAR_MAX_LENGTH);
  // No lone high surrogate and no dangling joiner at the cut.
  const cut = clampAvatar("🧑‍💻".repeat(10));
  assert.ok(cut.length <= BOT_AVATAR_MAX_LENGTH);
  assert.ok(!/[\ud800-\udbff](?![\udc00-\udfff])/.test(cut));
  assert.ok(!cut.endsWith("\u200d"));
  // The save path applies it too.
  const bot = botFromDraft({ ...emptyDraft("builtin"), name: "阿码", avatar: "ab".repeat(30) });
  assert.equal(bot.avatar?.length, BOT_AVATAR_MAX_LENGTH);
  assert.equal(botFromDraft({ ...emptyDraft("builtin"), name: "阿码", avatar: "  " }).avatar, null);
});

test("digital humans are listed by real activity, else by creation", () => {
  const at = (iso: string) => Date.parse(iso);
  const quill = { id: "quill", created_at: "2025-02-01T00:00:00Z" };
  const kai = { id: "kai", created_at: "2025-04-01T00:00:00Z" };
  const nova = { id: "nova", created_at: "2025-03-01T00:00:00Z" };
  const rusty = { id: "rusty", created_at: "2025-01-01T00:00:00Z" };
  const bots = [rusty, nova, kai, quill];
  // Nothing ever chatted: newest first.
  assert.deepEqual(sortHumans(bots, new Map()).map((b) => b.id), ["kai", "nova", "quill", "rusty"]);
  // Chatted-with ones come first, by their last message; the rest stay by age.
  const lastActive = new Map([
    ["quill", at("2025-06-01T00:00:00Z")],
    ["kai", at("2025-05-01T00:00:00Z")],
  ]);
  assert.deepEqual(sortHumans(bots, lastActive).map((b) => b.id), ["quill", "kai", "nova", "rusty"]);
  // The input is not touched.
  assert.deepEqual(bots.map((b) => b.id), ["rusty", "nova", "kai", "quill"]);
  // An empty conversation is not activity; a broken date is not either.
  assert.equal(lastActiveAt([]), undefined);
  assert.equal(lastActiveAt([{ messages: [], updatedAt: 500 }]), undefined);
  assert.equal(lastActiveAt([{ messages: [{}], updatedAt: 500 }, { messages: [{}], updatedAt: 900 }, { messages: [], updatedAt: 9999 }]), 900);
  assert.equal(sortHumans([{ id: "x", created_at: "garbage" }], new Map()).length, 1);
});
