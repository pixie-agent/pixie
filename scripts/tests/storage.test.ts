// Persistence wire-format checks with no test runner in the project: run with
//   node --test scripts/tests/storage.test.ts
// (Node 22 strips the type annotations itself; nothing is bundled from here.)
// `invoke` is never called here: the writer is driven with a fake save.
import assert from "node:assert/strict";
import { test } from "node:test";
import { historyPatchArgs, makeWriter } from "../../src/lib/storage.ts";

const conversation = { id: "c1", title: "hi" };

test("historyPatchArgs nests the patch under `patch` with snake_case keys", () => {
  // Tauri keys arguments by the Rust parameter name (`patch`); the struct's own
  // serde fields stay snake_case. The entry shape is the one `save_history`
  // already sends: `{ workspace_id, conversation }`.
  const upserts = [{ workspace_id: "/tmp/ws", conversation }];
  assert.deepEqual(historyPatchArgs(upserts, ["c0"]), {
    patch: { upserts, remove_ids: ["c0"] },
  });
  // Wire spelling is exactly what serde reads (not camelCase).
  assert.equal(
    JSON.stringify(historyPatchArgs(upserts, ["c0"])),
    '{"patch":{"upserts":[{"workspace_id":"/tmp/ws","conversation":{"id":"c1","title":"hi"}}],"remove_ids":["c0"]}}',
  );
});

test("historyPatchArgs empty cases are still the nested shape", () => {
  assert.deepEqual(historyPatchArgs([], []), { patch: { upserts: [], remove_ids: [] } });
  // A fresh object every call: callers may mutate their arrays afterwards.
  const a = historyPatchArgs([], []);
  const b = historyPatchArgs([], []);
  assert.notEqual(a, b);
  assert.notEqual(a.patch, b.patch);
});

test("makeWriter coalesces a burst into one save", async () => {
  let calls = 0;
  const markDirty = makeWriter(async () => {
    calls += 1;
  }, 1);
  markDirty();
  markDirty();
  markDirty();
  assert.equal(calls, 0);
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(calls, 1);
});

test("makeWriter resends after a failed save and keeps a write that landed meanwhile", async () => {
  const seen: number[][] = [];
  let live = [1];
  let failNext = true;
  const markDirty = makeWriter(async () => {
    seen.push([...live]);
    if (failNext) {
      failNext = false;
      live = [1, 2]; // a change arriving while the failed write is in flight
      throw new Error("missing required key patch");
    }
  }, 1);

  markDirty();
  await new Promise((r) => setTimeout(r, 20));
  // First flush failed; the retry (backoff is 4ms) resent the LIVE state, which
  // now also carries the entry added during the failure.
  assert.deepEqual(seen, [[1], [1, 2]]);
});

test("makeWriter retries a failing save with backoff, then completes on recovery", async () => {
  let calls = 0;
  let failing = true;
  const markDirty = makeWriter(async () => {
    calls += 1;
    if (failing) throw new Error("disk full");
  }, 1);
  markDirty();
  // The writer's own error log is expected here; keep the test output clean.
  const origError = console.error;
  console.error = () => {};
  // Without backoff a 1ms writer would have fired ~50 times in 50ms; with it
  // (4ms, then 16ms, then 64ms) only the first two retries fit.
  await new Promise((r) => setTimeout(r, 50));
  console.error = origError;
  assert.ok(calls >= 2 && calls <= 3, `calls=${calls}`);
  // The backend recovers: the pending change is written once more and the
  // retry chain ends (nothing left dirty, no timer left pending).
  failing = false;
  await new Promise((r) => setTimeout(r, 100));
  const settled = calls;
  assert.equal(settled, 4); // 1 failed + 2 backoff retries + 1 success
  await new Promise((r) => setTimeout(r, 50));
  assert.equal(calls, settled);
});

test("makeWriter backs off only after a failure: the normal delay is unchanged", async () => {
  const times: number[] = [];
  let t0 = 0;
  const markDirty = makeWriter(async () => {
    times.push(Date.now() - t0);
  }, 5);
  t0 = Date.now();
  markDirty();
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(times.length, 1);
  assert.ok(times[0] >= 4, `first flush after ${times[0]}ms`);
});
