// Pure-frontend checks with no test runner in the project: run with
//   node --test scripts/tests/cloudUrl.test.ts
// (Node 22 strips the type annotations itself; nothing is bundled from here.)
import assert from "node:assert/strict";
import { test } from "node:test";
import { validateCloudUrl } from "../../src/lib/cloudUrl.ts";

test("empty input = default site, ok", () => {
  assert.equal(validateCloudUrl(""), "ok");
  assert.equal(validateCloudUrl("   "), "ok");
});

test("https sites are ok, with or without scheme", () => {
  assert.equal(validateCloudUrl("https://p2ps.example.com"), "ok");
  assert.equal(validateCloudUrl("https://p2ps.example.com/"), "ok");
  assert.equal(validateCloudUrl("p2ps.example.com"), "ok"); // 无 scheme 按 https
  assert.equal(validateCloudUrl("example.com/path"), "ok");
});

test("plain http/ws off loopback = upgrade (auto https)", () => {
  assert.equal(validateCloudUrl("http://p2ps.example.com"), "upgrade");
  assert.equal(validateCloudUrl("ws://p2ps.example.com:8787"), "upgrade");
  assert.equal(validateCloudUrl("http://example.com"), "upgrade");
});

test("loopback allows plain http/ws", () => {
  assert.equal(validateCloudUrl("http://127.0.0.1:8787"), "ok"); // wrangler dev
  assert.equal(validateCloudUrl("http://localhost:8787"), "ok");
  assert.equal(validateCloudUrl("ws://localhost:8787"), "ok");
  assert.equal(validateCloudUrl("http://box.localhost:8787"), "ok");
  assert.equal(validateCloudUrl("http://[::1]:8787"), "ok");
  assert.equal(validateCloudUrl("http://127.4.2.1:8787"), "ok"); // 127/8 整段
});

test("loopback lookalike domains are NOT loopback (review bypass regression)", () => {
  // 独立复核实测：旧实现 startsWith("127.") 把下面这些公网域名全判成回环
  assert.equal(validateCloudUrl("http://127.0.0.1.evil.com:8787"), "upgrade");
  assert.equal(validateCloudUrl("http://127.evil.com"), "upgrade");
  // 百分号编码的点号：WHATWG 主机解析先 percent-decode，等价 evil.com 域名
  assert.equal(validateCloudUrl("http://127.0.0.1%2Eevil.com"), "upgrade");
  assert.equal(validateCloudUrl("HTTP://127.0.0.1.EVIL.COM:8787"), "upgrade");
  assert.equal(validateCloudUrl("http://localhost.evil.com"), "upgrade");
  assert.equal(validateCloudUrl("http://evillocalhost"), "upgrade");
});

test("real loopback in various notations stays loopback", () => {
  assert.equal(validateCloudUrl("http://127.0.0.1"), "ok");
  assert.equal(validateCloudUrl("http://127.4.2.1:8787"), "ok");
  assert.equal(validateCloudUrl("http://[::1]:8787"), "ok");
  // IPv4 映射写法：还原成 IPv4 后是 127/8 → 回环
  assert.equal(validateCloudUrl("http://[::ffff:127.0.0.1]:8787"), "ok");
  assert.equal(validateCloudUrl("http://LOCALHOST:8787"), "ok");
  assert.equal(validateCloudUrl("http://a.localhost:8787"), "ok");
});

test("unparseable or wrong scheme = invalid", () => {
  assert.equal(validateCloudUrl("not a url"), "invalid");
  assert.equal(validateCloudUrl("ftp://example.com"), "invalid");
  assert.equal(validateCloudUrl("http://"), "invalid"); // 没有主机
  assert.equal(validateCloudUrl("://"), "invalid");
});
