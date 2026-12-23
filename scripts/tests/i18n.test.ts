// Locale checks with no test runner in the project: run with
//   node --test scripts/tests/i18n.test.ts
// (Node 22 strips the type annotations itself; nothing is bundled from here.)
// The digital-human screens reach for many strings by id — a tone, a template,
// a plural — where a missing one would reach the user as a raw key. So the
// strings are resolved through i18next itself, in every language.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import i18next, { type TFunction } from "i18next";
import { BOT_TONES } from "../../src/types.ts";
import { HUMAN_TEMPLATES } from "../../src/lib/humans.ts";
import { SHORTCUT_ACTIONS } from "../../src/lib/shortcuts.ts";

const LANGS = ["zh", "en", "ja"] as const;
type Lang = (typeof LANGS)[number];

function locale(lang: Lang): Record<string, unknown> {
  return JSON.parse(
    readFileSync(new URL(`../../src/i18n/locales/${lang}.json`, import.meta.url), "utf8"),
  );
}

/** `{ a: { b: "x" } }` → `{ "a.b": "x" }`. */
function flatten(value: unknown, prefix = ""): Record<string, string> {
  const out: Record<string, string> = {};
  if (typeof value !== "object" || value === null) return out;
  for (const [key, child] of Object.entries(value)) {
    const path = prefix ? `${prefix}.${key}` : key;
    if (typeof child === "string") out[path] = child;
    else Object.assign(out, flatten(child, path));
  }
  return out;
}

/** i18next as the app configures it, on one language with no fallback: a
 *  missing string then comes back as the key itself. */
async function translator(lang: Lang): Promise<TFunction> {
  const instance = i18next.createInstance();
  await instance.init({
    lng: lang,
    fallbackLng: false,
    resources: { [lang]: { translation: locale(lang) } },
    interpolation: { escapeValue: false },
  });
  return instance.t.bind(instance);
}

/** A value for every placeholder the app's strings use. */
const SAMPLE: Record<string, string | number> = {
  name: "小狐",
  count: 2,
  index: 1,
  time: "3m ago",
  engine: "Claude Code",
  reason: "not logged in",
  error: "disk full",
  workspace: "demo",
  shortcut: "⌘D",
  hours: 3,
  streak: 2,
  value: 1,
  unit: "m",
  minutes: 1,
  seconds: 1,
  variable: "x",
  tool: "bash",
  file: "a.ts",
  taskName: "demo",
  status: "running",
  key: "name",
  tabKey: "skills",
  engineLabel: "Claude Code",
  label: "label",
};

function placeholders(text: string): string[] {
  return [...text.matchAll(/{{\s*(\w+)\s*}}/g)].map((match) => match[1]);
}

/** `key` resolved with a value for each placeholder its string asks for.
 *  `stored` is where that string lives when it differs from `key` (a plural). */
function resolved(t: TFunction, lang: Lang, key: string, stored = key): string {
  const text = flatten(locale(lang))[stored];
  assert.equal(typeof text, "string", `${lang}: "${key}" is not a leaf string`);
  const options: Record<string, string | number> = {};
  for (const name of placeholders(text)) {
    assert.ok(name in SAMPLE, `${lang}: "${key}" uses a placeholder the test has no value for: ${name}`);
    options[name] = SAMPLE[name];
  }
  return t(key, options);
}

test("zh, en and ja offer exactly the same strings", () => {
  const zh = Object.keys(flatten(locale("zh"))).sort();
  for (const lang of ["en", "ja"] as const) {
    assert.deepEqual(Object.keys(flatten(locale(lang))).sort(), zh, `${lang} differs from zh`);
  }
});

test("no string is blank", () => {
  for (const lang of LANGS) {
    for (const [key, value] of Object.entries(flatten(locale(lang)))) {
      assert.ok(value.trim().length > 0, `${lang}: "${key}" is blank`);
    }
  }
});

test("every digital-human string resolves, placeholders filled, in every language", async () => {
  for (const lang of LANGS) {
    const t = await translator(lang);
    const keys = Object.keys(flatten(locale(lang))).filter((key) => key.startsWith("humans."));
    // A plural is stored as `<key>_one` / `<key>_other` and asked for as `<key>`.
    for (const stored of keys) {
      const key = stored.replace(/_(one|other)$/, "");
      const text = resolved(t, lang, key, stored);
      // With no fallback language, a missing string comes back as its own key.
      assert.notEqual(text, key, `${lang}: "${key}" is missing`);
      assert.ok(!text.includes("{{"), `${lang}: "${key}" left a placeholder: ${text}`);
      assert.equal(text.trim(), text, `${lang}: "${key}" has outer whitespace`);
    }
  }
});

test("the removal note pluralizes in every language", async () => {
  for (const lang of LANGS) {
    const t = await translator(lang);
    for (const count of [1, 2, 5]) {
      const text = t("humans.deleteKeepsChats", { count });
      assert.ok(text.includes(String(count)), `${lang}, count ${count}: "${text}" does not state the count`);
    }
  }
});

test("every tone and every template has its strings in every language", async () => {
  assert.ok(BOT_TONES.length >= 5);
  for (const lang of LANGS) {
    const t = await translator(lang);
    for (const tone of BOT_TONES) {
      for (const part of ["label", "rule"]) {
        const text = resolved(t, lang, `humans.tones.${tone}.${part}`);
        assert.ok(text.trim(), `${lang}: tone ${tone} has no ${part}`);
      }
    }
    const names = new Set<string>();
    for (const tpl of HUMAN_TEMPLATES) {
      const name = resolved(t, lang, tpl.name);
      // Two templates must not suggest the same name, or the second digital
      // human made from them would start out with a "name taken" warning.
      assert.ok(!names.has(name), `${lang}: templates suggest the same name "${name}"`);
      names.add(name);
      for (const key of [tpl.label, tpl.name, tpl.description, tpl.persona, tpl.greeting, ...tpl.starters]) {
        const text = resolved(t, lang, key);
        assert.ok(text.trim().length > 0, `${lang}: "${key}" is blank`);
        // The name can change while the persona stays as written, so a persona
        // that named the digital human would contradict it after a rename.
        if (key === tpl.persona) {
          assert.ok(!text.includes(name), `${lang}: ${tpl.id}'s persona hardcodes its name "${name}"`);
        }
      }
    }
    assert.equal(names.size, HUMAN_TEMPLATES.length);
  }
});

test("every keyboard shortcut has a label in every language", async () => {
  for (const lang of LANGS) {
    const t = await translator(lang);
    for (const action of SHORTCUT_ACTIONS) {
      const text = resolved(t, lang, `settings.shortcuts.${action}`);
      assert.ok(text.trim(), `${lang}: shortcut ${action} has no label`);
    }
  }
});

test("the sidebar names the digital humans and the project tools in every language, and no longer says 'bots'", async () => {
  for (const lang of LANGS) {
    const t = await translator(lang);
    for (const key of [
      "sidebar.humans",
      "sidebar.humansHome",
      "sidebar.createHuman",
      "sidebar.createFirstHuman",
      "sidebar.noPlainChats",
      "sidebar.tools",
      "sidebar.toolsShort.loops",
      "sidebar.toolsShort.tasks",
      "sidebar.toolsShort.applications",
      "sidebar.toolsShort.skills",
    ]) {
      assert.ok(resolved(t, lang, key).trim(), `${lang}: "${key}" is blank`);
    }
    const data = locale(lang);
    assert.ok(!("bots" in data), `${lang}: still has a "bots" namespace`);
    const sidebar = data.sidebar as Record<string, unknown>;
    for (const stale of ["bots", "botConversation", "botsSection"]) {
      assert.ok(!(stale in sidebar), `${lang}: still has "sidebar.${stale}"`);
    }
  }
});
