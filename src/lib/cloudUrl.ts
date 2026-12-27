// 云站点地址的前端校验：与后端 commands.rs `normalize_cloud_base` 同一套规则
// （rust 侧是权威，这里只是输入框的实时提示——后端拒绝的这里也要标红，避免
// 用户存了一个连不上的地址才发现）。
//
// 规则（docs §11.9）：
// - 空串 = 用默认站点，ok；
// - 无 scheme 的输入按 https:// 处理；
// - 回环地址（127.0.0.0/8、::1、localhost、*.localhost）允许 http/https/ws/wss；
// - 其余地址：https/wss ok；http/ws 可连但会**自动升级**成 https（upgrade，给黄条）；
//   其它 scheme（ftp: 等）或解析不出主机 → invalid。

export type CloudUrlVerdict = "ok" | "upgrade" | "invalid";

/** 回环主机判定（**按类型**，与后端 is_loopback_host 同一套规则）：先按 IP
 * 解析——IPv4 用 is_loopback（整段 127/8）；IPv6 仅 ::1，IPv4 映射写法
 * （::ffff:…）先还原成 IPv4 再判。解析不成 IP 的一律当域名，只认
 * `localhost` / `*.localhost`（不分大小写）。以前用 startsWith("127.") 会把
 * `127.0.0.1.evil.com` 这类公网域名误判成本机（独立复核实测的绕过）。
 * WHATWG URL 已把 IPv4 的各种写法（整数、十六进制、八进制）归一化成点分
 * 十进制，IPv6 归一化成小写压缩形（IPv4 映射保持 ::ffff:a.b.c.d 点分尾）。 */
function isLoopbackIpv4(host: string): boolean {
  const parts = host.split(".");
  return (
    parts.length === 4 &&
    parts.every((p) => /^\d{1,3}$/.test(p) && Number(p) <= 255) &&
    Number(parts[0]) === 127
  );
}

function isLoopbackHost(rawHost: string): boolean {
  const host = rawHost.toLowerCase();
  if (host.startsWith("[") && host.endsWith("]")) {
    // IPv6（WHATWG hostname 保留方括号）
    const inner = host.slice(1, -1);
    const mappedDotted = inner.match(/^::ffff:(\d{1,3}(?:\.\d{1,3}){3})$/);
    if (mappedDotted) return isLoopbackIpv4(mappedDotted[1]);
    // 兜底：未归一化的十六进制尾（如 ::ffff:7f00:1）
    const mappedHex = inner.match(/^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/);
    if (mappedHex) return (parseInt(mappedHex[1], 16) >> 8) === 127;
    return inner === "::1";
  }
  if (/^\d{1,3}(\.\d{1,3}){3}$/.test(host)) return isLoopbackIpv4(host);
  // 域名：只认 localhost / *.localhost（127. 开头的域名不是本机）
  return host === "localhost" || host.endsWith(".localhost");
}

export function validateCloudUrl(input: string): CloudUrlVerdict {
  const trimmed = input.trim();
  if (trimmed === "") return "ok"; // 空串 = 默认站点
  const candidate = trimmed.includes("://") ? trimmed : `https://${trimmed}`;
  let u: URL;
  try {
    u = new URL(candidate);
  } catch {
    return "invalid";
  }
  if (!(u.protocol === "http:" || u.protocol === "https:" || u.protocol === "ws:" || u.protocol === "wss:")) {
    return "invalid";
  }
  // WHATWG URL 对 IPv6 主机的 hostname 保留方括号（[::1]），isLoopbackHost 里剥
  const host = u.hostname;
  if (host === "") return "invalid";
  const loopback = isLoopbackHost(host);
  if (loopback) return "ok";
  return u.protocol === "https:" || u.protocol === "wss:" ? "ok" : "upgrade";
}
