// 控制页（/view）会话逻辑对电脑发来的权限提示 error 消息的处理：
// 权限类 code 必须是「非致命」——显示成常驻状态（snapshot.hostAlerts）、
// 会话继续、绝不断开；恢复类 code 清掉对应提示；名单外的 code 保持既有行为
// （只记日志）。宿主侧发这些 code 的名单在 src-tauri/src/remote/host.rs。
//   node scripts/tests/run.mjs
// 加载方式：本仓库 package.json 是 "type": "module"，直接 require 这些 UMD
// 资产会掉进浏览器分支（没有 root.P2PSProtocol）。这里按 CommonJS 语义手工
// 包一层（提供 module/exports/require）跑在 vm 里；`../../signaling/core.js`
// 在 p2p-screen 仓库、本仓库没有，给一个最小替身。
import assert from "node:assert/strict";
import { test } from "node:test";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import { fileURLToPath } from "node:url";

const assetsDir = fileURLToPath(
  new URL("../../src-tauri/src/remote/view_assets/", import.meta.url),
);

const cache = new Map<string, unknown>();

function loadAsset(file: string): unknown {
  if (cache.has(file)) return cache.get(file)!;
  const source = readFileSync(`${assetsDir}${file}`, "utf8");
  const module_ = { exports: {} as Record<string, unknown> };
  const req = (request: string): unknown => {
    if (request.includes("signaling/core.js")) {
      return { ticketFor: (t: string) => t };
    }
    return loadAsset(request.replace(/^\.\//, ""));
  };
  const context = vm.createContext({
    module: module_,
    exports: module_.exports,
    require: req,
    console,
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    TextDecoder,
    TextEncoder,
  });
  new vm.Script(source, { filename: file }).runInContext(context);
  cache.set(file, module_.exports);
  return module_.exports;
}

/** 测试只用到这一小片形状（真实的 ViewSession 大得多）。 */
interface DcLike {
  readyState: string;
  send(text: string): void;
}
interface ViewSessionLike {
  phase: string;
  dc: DcLike | null;
  pc: unknown;
  hostAlerts: Record<string, string | undefined>;
  snapshot(): { phase: string; hostAlerts: Record<string, string | undefined> };
  onMessage(msg: { type: string; code?: string; message?: string }): void;
}

const { ViewSession } = loadAsset("view-session.js") as {
  ViewSession: new (options?: object) => ViewSessionLike;
};

/** 造一个已配对（phase=paired）的会话，dc/pc 用哨兵对象检验 teardown 没发生。 */
function pairedSession(): ViewSessionLike {
  const s = new ViewSession({});
  s.phase = "paired";
  s.dc = { readyState: "open", sent: [], send(text: string) { this.sent.push(text); } };
  s.pc = { sentinel: true };
  return s;
}

test("no-screen-permission：非致命——显示成常驻状态，不断开", () => {
  const s = pairedSession();
  s.onMessage({ type: "error", code: "no-screen-permission", message: "缺权限的说明" });
  const snap = s.snapshot();
  assert.equal(snap.phase, "paired", "会话必须继续（不断开）");
  assert.equal(snap.hostAlerts["no-screen-permission"], "缺权限的说明");
  assert.ok(s.dc, "数据通道不能被收掉");
  assert.ok(s.pc, "对等连接不能被收掉");
});

test("no-accessibility：只提示、不断开，看画面的会话继续", () => {
  const s = pairedSession();
  s.onMessage({ type: "error", code: "no-accessibility", message: "缺辅助功能" });
  const snap = s.snapshot();
  assert.equal(snap.phase, "paired");
  assert.equal(snap.hostAlerts["no-accessibility"], "缺辅助功能");
  assert.ok(s.dc && s.pc);
});

test("screen-unavailable：同样非致命", () => {
  const s = pairedSession();
  s.onMessage({ type: "error", code: "screen-unavailable", message: "" });
  assert.equal(s.snapshot().hostAlerts["screen-unavailable"], "电脑端屏幕采集不可用，暂时看不到屏幕画面");
});

test("message 缺失时用兜底文案；message 截到 200 字符", () => {
  const s = pairedSession();
  s.onMessage({ type: "error", code: "no-screen-permission" });
  assert.equal(s.snapshot().hostAlerts["no-screen-permission"], "电脑端缺少「屏幕录制」权限，暂时看不到屏幕画面");
  const s2 = pairedSession();
  s2.onMessage({ type: "error", code: "no-accessibility", message: "长".repeat(300) });
  assert.equal((s2.snapshot().hostAlerts["no-accessibility"] as string).length, 200);
});

test("screen-restored 清掉画面类提示，辅助功能提示保留", () => {
  const s = pairedSession();
  s.onMessage({ type: "error", code: "no-screen-permission", message: "缺" });
  s.onMessage({ type: "error", code: "no-accessibility", message: "缺" });
  s.onMessage({ type: "error", code: "screen-restored", message: "恢复了" });
  const snap = s.snapshot();
  assert.equal(snap.hostAlerts["no-screen-permission"], undefined);
  assert.equal(snap.hostAlerts["screen-unavailable"], undefined);
  assert.equal(snap.hostAlerts["no-accessibility"], "缺");
  assert.equal(snap.phase, "paired");
});

test("accessibility-restored 清掉辅助功能提示", () => {
  const s = pairedSession();
  s.onMessage({ type: "error", code: "no-accessibility", message: "缺" });
  s.onMessage({ type: "error", code: "accessibility-restored", message: "好了" });
  assert.equal(s.snapshot().hostAlerts["no-accessibility"], undefined);
});

test("名单外的 error code 保持既有行为：只记日志、无状态项、不断开", () => {
  const s = pairedSession();
  s.onMessage({ type: "error", code: "boom", message: "别的错误" });
  const snap = s.snapshot();
  assert.equal(snap.phase, "paired");
  assert.equal(Object.keys(snap.hostAlerts).length, 0, "名单外的 code 不该挂进 hostAlerts");
  assert.ok(s.dc && s.pc);
});
