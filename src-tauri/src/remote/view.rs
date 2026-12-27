// 内嵌的 p2p-screen 控制页（/view）：与 `~/projects/p2p-screen` 的
// `public/view.*`、`src/shared/*`、`signaling/core.js` **逐字节相同**的拷贝
// （view_assets/ 目录，PROTOCOL.md 兼容性的客户端基线）。宿主侧不改动页面：
// 它连自己所在 origin 的 /signal，配对与安全检查与手机 App 相同。
// 注意：这个「逐字节相同」指与 p2p-screen **仓库**的基线；p2ps.1forgen.site
// 线上部署的是旧版 view.js（悬停移动不上报），差异见 docs/remote-desktop.md §11。
//
// **本地补丁（2026-12-28 权限明确化，同步时必须保留/重新套用）**：
// view-session.js 的 `case 'error'` 对权限类 code（no-screen-permission /
// screen-unavailable / screen-restored / no-accessibility / accessibility-restored）
// 走**非致命**分支——挂进 snapshot.hostAlerts、会话继续不断开（原有行为只是
// 记日志，同样不断开；这里补的是「显示成常驻状态」）；view.js 的 banner 把
// hostAlerts 拼进常驻状态条。宿主侧发这些 code 的地方：host.rs
// on_screen_state_changed / 配对完成的一次性同步 / accessibility_tick。
//
// 资产表与 p2p-screen `src/shared/view-core.js` 的 VIEW_FILES 一张表对齐：
// 同样的对外路径、同样的 Content-Type、同样的 CSP（VIEW_CSP）。
// 同步方法：重新拷贝那 12 个文件进 view_assets/ 即可（无构建步骤）。

/// 一张对外资产：`path` 是对外路径（逐字匹配，不做规范化）。
pub struct ViewAsset {
    pub path: &'static str,
    pub body: &'static str,
    pub content_type: &'static str,
}

macro_rules! view_assets {
    ($($path:literal => ($file:literal, $type:literal)),* $(,)?) => {
        pub const VIEW_ASSETS: &[ViewAsset] = &[
            $(ViewAsset { path: $path, body: include_str!($file), content_type: $type }),*
        ];
    };
}

view_assets! {
    "/view" => ("view_assets/view.html", "text/html; charset=utf-8"),
    "/view/view.css" => ("view_assets/view.css", "text/css; charset=utf-8"),
    "/view/view.js" => ("view_assets/view.js", "text/javascript; charset=utf-8"),
    "/view/view-core.js" => ("view_assets/view-core.js", "text/javascript; charset=utf-8"),
    "/view/view-session.js" => ("view_assets/view-session.js", "text/javascript; charset=utf-8"),
    "/view/shared/keys.js" => ("view_assets/keys.js", "text/javascript; charset=utf-8"),
    "/view/shared/protocol.js" => ("view_assets/protocol.js", "text/javascript; charset=utf-8"),
    "/view/shared/filex.js" => ("view_assets/filex.js", "text/javascript; charset=utf-8"),
    "/view/shared/crypto.js" => ("view_assets/crypto.js", "text/javascript; charset=utf-8"),
    "/view/shared/srp.js" => ("view_assets/srp.js", "text/javascript; charset=utf-8"),
    "/view/shared/signal-client.js" => ("view_assets/signal-client.js", "text/javascript; charset=utf-8"),
    "/view/shared/core.js" => ("view_assets/shared-core.js", "text/javascript; charset=utf-8"),
}

/// 与 p2p-screen `view-core.js` 的 VIEW_CSP 逐字一致：连内联样式都不放行，
/// 脚本只许自身；WS 允许任意主机（信令可能在本机，也可能在云端）。
pub const VIEW_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self' ws: wss:; img-src 'self' data:; media-src 'self' blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// 按对外路径取资产（逐字匹配，与 `view-core.js` 的 `viewFile` 相同规则）。
pub fn view_file(path: &str) -> Option<&'static ViewAsset> {
    VIEW_ASSETS.iter().find(|a| a.path == path)
}

/// 配对地址 → 查看页地址：`/pair?r=…&k=…[&g=…]` → 同 origin 的
/// `/view?r=…&k=…[&g=…]`。参数语义与 p2p-screen `view-core.js` 的
/// `viewLink` 一致：只保留 r/k/g（电脑浏览器在配对页看到的「在浏览器里
/// 打开」按钮就是这条转换）。非 /pair 页面原样返回。
pub fn pair_to_view_url(raw: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(raw.trim()) else {
        return raw.to_string();
    };
    if !parsed.path().ends_with("/pair") {
        return raw.to_string();
    }
    let mut keep: Vec<(String, String)> = Vec::new();
    for (k, v) in parsed.query_pairs() {
        if k == "r" || k == "k" || k == "g" {
            keep.push((k.into_owned(), v.into_owned()));
        }
    }
    parsed.set_path("/view");
    parsed.set_query(None);
    if !keep.is_empty() {
        let q = keep
            .iter()
            .map(|(k, v)| format!("{k}={}", urlenc(v)))
            .collect::<Vec<_>>()
            .join("&");
        parsed.set_query(Some(&q));
    }
    parsed.to_string()
}

/// 同机控制端用的查看页地址：配对地址的 host 换成 127.0.0.1（回环一定通，
/// 且 capability 只放行回环 + 明确的网段地址），再走 /pair → /view 转换。
pub fn self_hosted_view_url(raw: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(raw.trim()) else {
        return pair_to_view_url(raw);
    };
    let _ = parsed.set_host(Some("127.0.0.1"));
    pair_to_view_url(parsed.as_str())
}

/// percent-encode（viewLink 的 URLSearchParams 语义：非保留字符按 UTF-8 编码）。
fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 资产表必须与 p2p-screen view-core.js 的 VIEW_PATHS 完全一致（同一路径集合）。
    #[test]
    fn view_paths_match_p2p_screen_table() {
        let mut paths: Vec<&str> = VIEW_ASSETS.iter().map(|a| a.path).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            vec![
                "/view",
                "/view/shared/core.js",
                "/view/shared/crypto.js",
                "/view/shared/filex.js",
                "/view/shared/keys.js",
                "/view/shared/protocol.js",
                "/view/shared/signal-client.js",
                "/view/shared/srp.js",
                "/view/view-core.js",
                "/view/view-session.js",
                "/view/view.css",
                "/view/view.js",
            ]
        );
        // 页面引用的脚本都能按页面对应路径取到
        for a in VIEW_ASSETS {
            assert!(!a.body.is_empty(), "{} is empty", a.path);
            assert!(view_file(a.path).is_some());
        }
        assert!(view_file("/view/nope.js").is_none());
    }

    #[test]
    fn csp_matches_p2p_screen() {
        assert_eq!(
            VIEW_CSP,
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self' ws: wss:; img-src 'self' data:; media-src 'self' blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
        );
    }

    #[test]
    fn self_hosted_link_uses_loopback() {
        assert_eq!(
            self_hosted_view_url(
                "http://192.168.1.7:18990/pair?r=apsyusct5qfaxmnd&k=AbCdEfGhIjKlMnOpQrStUv"
            ),
            "http://127.0.0.1:18990/view?r=apsyusct5qfaxmnd&k=AbCdEfGhIjKlMnOpQrStUv"
        );
    }

    #[test]
    fn pair_link_becomes_view_link() {
        // k= 令牌自动配对
        assert_eq!(
            pair_to_view_url("http://192.168.1.3:18990/pair?r=apsyusct5qfaxmnd&k=AbCdEfGhIjKlMnOpQrStUv&w=MacBook"),
            "http://192.168.1.3:18990/view?r=apsyusct5qfaxmnd&k=AbCdEfGhIjKlMnOpQrStUv"
        );
        // g= 访客凭据
        assert_eq!(
            pair_to_view_url("https://p2ps.example.com/pair?r=apsyusct5qfaxmnd&g=guestcred"),
            "https://p2ps.example.com/view?r=apsyusct5qfaxmnd&g=guestcred"
        );
        // 带多余参数的丢掉；非 /pair 原样返回
        assert_eq!(
            pair_to_view_url("http://127.0.0.1:18990/view?r=x&k=y"),
            "http://127.0.0.1:18990/view?r=x&k=y"
        );
        assert_eq!(
            pair_to_view_url("http://127.0.0.1:18990/"),
            "http://127.0.0.1:18990/"
        );
    }
}
