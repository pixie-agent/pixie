// 控制端（控制别人的电脑）的查看窗口：用 WebviewWindow 加载 /view 页面
// （试运行宿主的局域网地址，或内嵌资源经 127.0.0.1 回环服务器提供的地址——
// 二者对窗口来说都是「外部 http 页面」），并注入 p2p-screen 桌面控制端
// （src/desktop/viewer-preload.js）同形的桥：
//
//   window.__p2psDesktopClipboard —— readText / writeText（第 9.1/9.5 节）
//   window.p2psd                  —— desktop:true、downloadsPath、saveBegin/saveData/saveEnd/saveFail（第 9.4 节）
//
// 页面对桥的存在性决定 hello 里申报的 features（view.js 第 43–57 行），桥必须在
// 页面脚本运行前就位 —— initialization_script 满足这一点。页面本身零改动。
//
// 开发/验收钩子：设 PIXIE_REMOTE_VIEW_URL=<view 地址> 启动时自动开这个窗口
// （M0 验证与自动化冒烟用；release 构建里同时还会带 M0 上报，见 init_script）。

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

pub const WINDOW_LABEL: &str = "remote-view";

/// 打开（或聚焦已存在的）远程查看窗口。url 是 /view 页面的完整地址
/// （含 r=<房间>、k=<配对令牌> 等 query）。
pub fn open_remote_view(app: &AppHandle, url: &str) -> Result<(), String> {
    let parsed: tauri::Url = url
        .parse()
        .map_err(|e| format!("invalid remote view url: {e}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("remote view url must be http(s)".into());
    }
    if let Some(existing) = app.get_webview_window(WINDOW_LABEL) {
        // 已开着：换地址并置前（换个会话 = 换个房间）
        let _ = existing.eval(&format!("location.replace({})", serde_json::to_string(url).unwrap_or_else(|_| "\"about:blank\"".into())));
        let _ = existing.set_focus();
        return Ok(());
    }
    let m0 = m0_enabled();
    let builder = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(parsed))
        .title("Pixie Remote")
        .inner_size(1280.0, 800.0)
        .min_inner_size(960.0, 600.0)
        .resizable(true)
        // 查看页要能进全屏（viewer-security.js 只保留 F11 / ⌃⌘F 给自己用）
        .fullscreen(false)
        .initialization_script(&init_script(m0));
    builder
        .build()
        .map_err(|e| format!("failed to open remote view window: {e}"))?;
    Ok(())
}

/// 开发/验收模式：调试构建 + 明确设置了 PIXIE_REMOTE_VIEW_URL 才注入 M0 上报。
/// release 构建永远为 false，页面上不会有任何上报行为。
fn m0_enabled() -> bool {
    cfg!(debug_assertions) && std::env::var("PIXIE_REMOTE_VIEW_URL").is_ok()
}

/// 注入页面的桥与（可选的）M0 证据上报。桥的形状与 p2p-screen
/// `src/desktop/viewer-preload.js` 一致，页面零改动。
fn init_script(m0: bool) -> String {
    let mut js = String::from(r#"
(() => {
  const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args);
  // 剪贴板桥（9.1/9.5）：view.js 每 1s 轮询 readText，写走 writeText。
  window.__p2psDesktopClipboard = {
    readText: () => invoke('remote_clipboard_read'),
    writeText: (text) => invoke('remote_clipboard_write', { text: String(text) }),
  };
  // 文件桥（9.4）：desktop === true 让页面在 hello 里申报 files feature。
  const b64 = (bytes) => {
    const u = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
    let s = '';
    for (let i = 0; i < u.length; i += 0x8000) {
      s += String.fromCharCode.apply(null, u.subarray(i, i + 0x8000));
    }
    return btoa(s);
  };
  window.p2psd = {
    desktop: true,
    downloadsPath: () => invoke('remote_downloads_path'),
    saveBegin: (id, name, size) => invoke('remote_file_begin', { id: String(id), name: String(name), size: Number(size) || 0 }),
    saveData: (id, bytes) => invoke('remote_file_data', { id: String(id), dataB64: b64(bytes) }),
    saveEnd: (id) => invoke('remote_file_end', { id: String(id) }),
    saveFail: (id, reason) => invoke('remote_file_fail', { id: String(id), reason: String(reason || '').slice(0, 64) }),
  };
})();
"#);
    if m0 {
        js += r#"
(() => {
  // M0 验证上报（只在调试构建 + PIXIE_REMOTE_VIEW_URL 下注入）：
  // 周期性报告 <video> 解码状态，并在画面出现后派发合成指针事件
  // （view.js 不过滤 isTrusted，合成事件会真的走输入通道）。
  const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args);
  const report = (o) => { try { invoke('remote_m0_report', { line: JSON.stringify(Object.assign({ t: Date.now(), url: location.href }, o)) }); } catch (_) {} };
  report({ kind: 'page-load' });
  window.addEventListener('error', (e) => report({ kind: 'page-error', message: String(e.message || '').slice(0, 200) }));
  let moves = 0;
  const timer = setInterval(() => {
    const v = document.querySelector('video');
    report({ kind: 'video', has: !!v, w: v ? v.videoWidth : 0, h: v ? v.videoHeight : 0, ready: v ? v.readyState : -1, time: v ? v.currentTime : -1, paused: v ? v.paused : null });
    if (v && v.videoWidth > 0 && moves < 3) {
      moves += 1;
      const r = v.getBoundingClientRect();
      const x = r.left + r.width * (0.4 + 0.1 * moves);
      const y = r.top + r.height / 2;
      for (const target of [v, document]) {
        target.dispatchEvent(new MouseEvent('mousemove', { bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, movementX: 4, buttons: 0 }));
        target.dispatchEvent(new PointerEvent('pointermove', { bubbles: true, cancelable: true, view: window, pointerType: 'mouse', clientX: x, clientY: y, movementX: 4, buttons: 0, isPrimary: true }));
      }
    }
  }, 3000);
})();
"#;
    }
    js
}

/// M0 上报是否允许落盘：与 m0_enabled 同一开关（调试构建 + 开发钩子）。
pub fn m0_report_allowed() -> bool {
    m0_enabled()
}

/// 启动时的开发钩子：设了 PIXIE_REMOTE_VIEW_URL 就自动开查看窗口
///（M0 验证与冒烟自动化用；不影响正常启动路径）。
pub fn auto_open_from_env(app: &AppHandle) {
    if let Ok(url) = std::env::var("PIXIE_REMOTE_VIEW_URL") {
        if !url.trim().is_empty() {
            log::info!("[remote] dev auto-open remote view: {}", url);
            if let Err(e) = open_remote_view(app, url.trim()) {
                log::error!("[remote] dev auto-open failed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 注入的初始化脚本必须定义页面探测的两个桥，且形状与 viewer-preload.js 一致。
    #[test]
    fn init_script_defines_bridges() {
        let js = init_script(false);
        assert!(js.contains("__p2psDesktopClipboard"));
        assert!(js.contains("readText"));
        assert!(js.contains("writeText"));
        assert!(js.contains("desktop: true"));
        assert!(js.contains("downloadsPath"));
        assert!(js.contains("saveBegin"));
        assert!(js.contains("saveData"));
        assert!(js.contains("saveEnd"));
        assert!(js.contains("saveFail"));
        // 非验收模式不能带上报逻辑
        assert!(!js.contains("remote_m0_report"));
        // 验收模式带上报
        let js_m0 = init_script(true);
        assert!(js_m0.contains("remote_m0_report"));
        assert!(js_m0.contains("mousemove"));
    }
}
