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
  // WHATWG URL 对 IPv6 主机的 hostname 保留方括号（[::1]），剥掉再比
  const host = u.hostname.replace(/^\[/, "").replace(/\]$/, "").toLowerCase();
  if (host === "") return "invalid";
  const loopback =
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "::1" ||
    host.startsWith("127.");
  if (loopback) return "ok";
  return u.protocol === "https:" || u.protocol === "wss:" ? "ok" : "upgrade";
}
