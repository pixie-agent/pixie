// Pure-frontend checks with no test runner in the project: run with
//   node --test scripts/tests/agentName.test.ts
// (Node 22 strips the type annotations itself; nothing is bundled from here.)
import assert from "node:assert/strict";
import { test } from "node:test";
import { tidyAgentName } from "../../src/lib/agentName.ts";
import {
  acpEngineId,
  engineInstallState,
  enginePickerOptions,
  pickDefaultEngine,
  type EngineStatus,
} from "../../src/types.ts";

/** The in-process engine: id `builtin`, shown to the user as "Pixie". */
const BUILTIN = { id: "builtin" as const, label: "Pixie" };

function status(
  key: string,
  available: boolean,
  extra: Partial<EngineStatus> = {},
): EngineStatus {
  return { id: acpEngineId(key), display_name: key, available, ...extra };
}

/** The status row the backend sends for Pixie (`EngineStatus::basic`). */
function pixie(available: boolean): EngineStatus {
  return { id: "builtin", display_name: "Pixie", available, version: "builtin" };
}

test("Pixie without an API key is 'not configured', never 'not installed'", () => {
  assert.equal(engineInstallState(pixie(false), false), "unconfigured");
  assert.equal(engineInstallState(pixie(false), true), "unconfigured");
  // With a key it is a plain engine: no install state at all.
  assert.notEqual(engineInstallState(pixie(true), true), "not-installed");
  assert.equal(engineInstallState(pixie(true), true), "ready");
  // An agent whose CLI is missing keeps the installed/not-installed wording.
  assert.equal(engineInstallState(status("codex", false), false), "not-installed");
  assert.equal(engineInstallState(status("codex", false), true), "not-installed");
});

test("the picker offers Pixie with a 'not configured' note and no install wording", () => {
  const engines = [BUILTIN, { id: acpEngineId("claude"), label: "Claude Code" }];
  const noKey = enginePickerOptions(engines, [pixie(false), status("claude", false)], [], undefined);
  assert.deepEqual(noKey.map((o) => [o.id, o.note]), [["builtin", "needs-config"]]);
  assert.ok(!("not-installed" === noKey[0].note));
  // With a key: plain Pixie.
  const withKey = enginePickerOptions(engines, [pixie(true), status("claude", false)], [], undefined);
  assert.deepEqual(withKey.map((o) => [o.id, o.note]), [["builtin", null]]);
  // An ACP agent with available=false is still "not installed" — the one
  // listed as the conversation's own agent.
  const own = enginePickerOptions(
    engines,
    [pixie(false), status("claude", false)],
    [],
    acpEngineId("claude"),
  );
  assert.deepEqual(own.map((o) => [o.id, o.note]), [
    ["builtin", "needs-config"],
    ["acp/claude", "not-installed"],
  ]);
});

test("tidyAgentName strips transport suffixes", () => {
  assert.equal(tidyAgentName("pi ACP"), "pi");
  assert.equal(tidyAgentName("Kiro CLI"), "Kiro");
  assert.equal(tidyAgentName("Gemini CLI"), "Gemini");
  assert.equal(tidyAgentName("crow-cli"), "crow");
  assert.equal(tidyAgentName("Crow (CLI)"), "Crow");
  assert.equal(tidyAgentName("Foo (ACP)"), "Foo");
  assert.equal(tidyAgentName("Foo CLI ACP"), "Foo");
  assert.equal(tidyAgentName("  Kiro CLI  "), "Kiro");
});

test("tidyAgentName leaves plain product names alone", () => {
  assert.equal(tidyAgentName("Claude Code"), "Claude Code");
  assert.equal(tidyAgentName("OpenAI Codex"), "OpenAI Codex");
  assert.equal(tidyAgentName("Codex CLI Extra"), "Codex CLI Extra");
  // A name that is nothing but a suffix is kept whole, never emptied.
  assert.equal(tidyAgentName("CLI"), "CLI");
  assert.equal(tidyAgentName(" ACP "), "ACP");
  assert.equal(tidyAgentName(""), "");
});

test("the picker lists Pixie and the installed agents only", () => {
  const engines = [
    BUILTIN,
    { id: acpEngineId("kiro"), label: "Kiro CLI" },
    { id: acpEngineId("pi-acp"), label: "pi ACP" },
    { id: acpEngineId("claude"), label: "Claude Code" },
    { id: acpEngineId("codex"), label: "Codex" },
    { id: acpEngineId("cursor"), label: "Cursor" },
    { id: acpEngineId("gemini"), label: "Gemini" },
  ];
  const statuses = [
    status("kiro", false),
    status("pi-acp", true),
    status("claude", true, { auth_state: "not_authenticated" }),
    status("codex", false),
    status("cursor", true),
    status("gemini", false),
  ];
  const options = enginePickerOptions(engines, statuses, [], undefined);
  assert.deepEqual(
    options.map((o) => o.id),
    ["builtin", "acp/pi-acp", "acp/claude", "acp/cursor"],
  );
  // An installed agent that the probe found signed out stays selectable,
  // with the note the composer renders.
  assert.deepEqual(
    options.map((o) => o.note),
    [null, null, "needs-login", null],
  );
  // Remembered as ready earlier: no login note.
  assert.deepEqual(
    enginePickerOptions(engines, statuses, [acpEngineId("claude")], undefined).map((o) => o.note),
    [null, null, null, null],
  );
});

test("the conversation's own missing agent stays listed as the current option", () => {
  const engines = [BUILTIN, { id: acpEngineId("codex"), label: "Codex" }];
  const statuses = [status("codex", false)];
  const options = enginePickerOptions(engines, statuses, [], acpEngineId("codex"));
  assert.deepEqual(
    options.map((o) => [o.id, o.note]),
    [
      ["builtin", null],
      ["acp/codex", "not-installed"],
    ],
  );
  // Another conversation: the missing agent is simply not offered.
  assert.deepEqual(enginePickerOptions(engines, statuses, [], undefined).map((o) => o.id), [
    "builtin",
  ]);
});

test("with nothing installed the picker is Pixie alone", () => {
  const engines = [BUILTIN, { id: acpEngineId("claude"), label: "Claude Code" }];
  const options = enginePickerOptions(engines, [status("claude", false)], [], undefined);
  assert.deepEqual(options.map((o) => o.id), ["builtin"]);
});

test("pickDefaultEngine: stored default, else first installed agent, else Pixie", () => {
  const selectable = ["builtin", acpEngineId("claude"), acpEngineId("kiro")] as const;
  assert.equal(pickDefaultEngine(acpEngineId("kiro"), selectable), "acp/kiro");
  // Stored default not installed right now → the first installed agent.
  assert.equal(pickDefaultEngine(acpEngineId("codex"), selectable), "acp/claude");
  // Nothing installed → Pixie, whatever was stored.
  assert.equal(pickDefaultEngine(acpEngineId("claude"), ["builtin"]), "builtin");
  // Picking Pixie in the composer is remembered like any other choice.
  assert.equal(pickDefaultEngine("builtin", selectable), "builtin");
});
