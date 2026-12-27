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
        let _ = existing.eval(format!(
            "location.replace({})",
            serde_json::to_string(url).unwrap_or_else(|_| "\"about:blank\"".into())
        ));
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
        .initialization_script(init_script(m0));
    // 测试开关（默认关）：PIXIE_REMOTE_ICE_RELAY_ONLY=1 时强制查看端 ICE 只走
    // 中继候选（等价 iceTransportPolicy:"relay"）。放在 init_script 之后注入 =
    // 包装在最外层，任何构造路径的配置都会被改写。
    let builder = if relay_only_enabled() {
        builder.initialization_script(relay_only_script())
    } else {
        builder
    };
    builder
        .build()
        .map_err(|e| format!("failed to open remote view window: {e}"))?;
    // 新窗口置前：查看页的输入排空走 requestAnimationFrame，被遮挡的窗口里
    // rAF 暂停，排队的输入永远发不出去（冒烟时 moves 一直 0 的原因）。
    if let Some(win) = app.get_webview_window(WINDOW_LABEL) {
        let _ = win.set_focus();
    }
    Ok(())
}

/// 开发/验收模式：调试构建 + 明确设置了 PIXIE_REMOTE_VIEW_URL 或
/// PIXIE_REMOTE_HOST_AUTOSTART 才注入 M0 上报。release 构建永远为 false，
/// 页面上不会有任何上报行为。
fn m0_enabled() -> bool {
    cfg!(debug_assertions)
        && (std::env::var("PIXIE_REMOTE_VIEW_URL").is_ok()
            || std::env::var("PIXIE_REMOTE_HOST_AUTOSTART").is_ok())
}

/// 测试开关（默认关）：`PIXIE_REMOTE_ICE_RELAY_ONLY=1`。宿主侧见 webrtc.rs
/// 的 ice_transport_policy()；这里负责查看窗口（页面里的 WebRTC 在 JS 侧）。
pub fn relay_only_enabled() -> bool {
    std::env::var("PIXIE_REMOTE_ICE_RELAY_ONLY").as_deref() == Ok("1")
}

/// 强制查看端 ICE 只收集中继候选的注入脚本：包一层 RTCPeerConnection，
/// 构造时改写 iceTransportPolicy。页面零改动。
fn relay_only_script() -> String {
    r#"
(() => {
  if (window.__p2psRelayOnly) return;
  window.__p2psRelayOnly = true;
  const Native = window.RTCPeerConnection;
  if (!Native) return;
  const Forced = function(config, ...rest) {
    const c = Object.assign({}, config || {}, { iceTransportPolicy: 'relay' });
    return new Native(c, ...rest);
  };
  Forced.prototype = Native.prototype;
  window.RTCPeerConnection = Forced;
})();
"#
    .to_string()
}

/// 注入页面的桥与（可选的）M0 证据上报。桥的形状与 p2p-screen
/// `src/desktop/viewer-preload.js` 一致，页面零改动。
fn init_script(m0: bool) -> String {
    let mut js = String::from(
        r#"
(() => {
  const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args);
  // 剪贴板桥（9.1/9.5）：view.js 每 1s 轮询 readText，写走 writeText。
  window.__p2psDesktopClipboard = {
    readText: () => invoke('plugin:remote-bridge|remote_clipboard_read'),
    writeText: (text) => invoke('plugin:remote-bridge|remote_clipboard_write', { text: String(text) }),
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
    downloadsPath: () => invoke('plugin:remote-bridge|remote_downloads_path'),
    saveBegin: (id, name, size) => invoke('plugin:remote-bridge|remote_file_begin', { id: String(id), name: String(name), size: Number(size) || 0 }),
    saveData: (id, bytes) => invoke('plugin:remote-bridge|remote_file_data', { id: String(id), dataB64: b64(bytes) }),
    saveEnd: (id) => invoke('plugin:remote-bridge|remote_file_end', { id: String(id) }),
    saveFail: (id, reason) => invoke('plugin:remote-bridge|remote_file_fail', { id: String(id), reason: String(reason || '').slice(0, 64) }),
  };
})();
"#,
    );
    if m0 {
        js += r#"
(() => {
  // M0 验证上报（只在调试构建 + PIXIE_REMOTE_VIEW_URL 下注入）：
  // 周期性报告 <video> 解码状态，并在画面出现后派发合成指针事件
  // （view.js 不过滤 isTrusted，合成事件会真的走输入通道）。
  const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args);
  let ipcDead = false;
  const report = (o) => {
    try {
      const line = Object.assign({ t: Date.now(), url: location.href }, o);
      if (['ice', 'local-cands', 'video', 'page-status', 'vstat', 'input', 'm0-move'].includes(o.kind)) delete line.url; // 日志插件截断：短报告不带 url
      invoke('plugin:remote-bridge|remote_m0_report', { line: JSON.stringify(line) });
    } catch (e) { ipcDead = true; document.title = 'M0-IPC-ERR ' + String(e && e.message || e).slice(0, 160); }
  };
  invoke('plugin:remote-bridge|remote_m0_report', { line: JSON.stringify({ t: Date.now(), kind: 'ipc-probe', hasInternals: typeof window.__TAURI_INTERNALS__, hasTauriGlobal: typeof window.__TAURI__ }) })
    .catch((e) => { ipcDead = true; document.title = 'M0-IPC-REJ ' + String(e && e.message || e).slice(0, 160); });
  if (ipcDead) return;
  report({ kind: 'page-load' });
  // rAF 回退：被遮挡/不可见的窗口里 WKWebView 暂停 requestAnimationFrame，
  // view.js 的输入排空（schedule→rAF→flush）会永远挂着——合成事件被页面收下了
  //（window 监听器确认触发）却永远发不出去。包一层：原生 rAF 250ms 没跑就用
  // setTimeout 兜底（只在 M0 调试脚本里有；release 构建不注入这段）。
  try {
    const nativeRAF = window.requestAnimationFrame.bind(window);
    window.requestAnimationFrame = (cb) => {
      let ran = false;
      const wrapped = (t) => { ran = true; cb(t); };
      const id = nativeRAF(wrapped);
      setTimeout(() => { if (!ran) { ran = true; try { cb(performance.now()); } catch (e) {} } }, 250);
      return id;
    };
  } catch (e) { report({ kind: 'raf-wrap-error', message: String(e && e.message).slice(0, 100) }); }
  // ICE 诊断（排障用）：包一层 RTCPeerConnection，setLocalDescription 后统计本地 SDP 里的候选类型，
  // 周期上报里带 iceConnectionState / connectionState / 候选计数。
  try {
    const NativePC = window.RTCPeerConnection;
    window.__pcs = [];
    if (NativePC) {
      const Wrapped = function(...args) {
        const pc = new NativePC(...args);
        window.__pcs.push(pc);
        const c = { host: 0, srflx: 0, relay: 0, prflx: 0, tcp: 0 };
        pc.__cand = c;
        pc.__lastIce = 'new';
        pc.addEventListener('icecandidate', (e) => {
          try {
            const s = (e.candidate && e.candidate.candidate) || '';
            const typ = (s.match(/typ (host|srflx|relay|prflx)/) || [])[1];
            if (typ && c[typ] != null) c[typ]++;
            if (/ tcp /.test(s)) c.tcp++;
            if (!e.candidate) report({ kind: 'gather-done', a: [c.host, c.srflx, c.relay, c.prflx, c.tcp] });
          } catch (err) {}
        });
        pc.addEventListener('iceconnectionstatechange', () => {
          try { pc.__lastIce = pc.iceConnectionState; report({ kind: 'ice-state', s: pc.__lastIce }); } catch (err) {}
        });
        return pc;
      };
      Wrapped.prototype = NativePC.prototype;
      window.RTCPeerConnection = Wrapped;
    }
  } catch (e) { report({ kind: 'pc-wrap-error', message: String(e) }); }
  window.addEventListener('error', (e) => report({ kind: 'page-error', message: String(e.message || '').slice(0, 200) }));
  // 合成事件探针：window 上能收到 mousemove 吗（与页面自己的监听互不干扰）
  window.__m0probe = 0;
  window.addEventListener('mousemove', () => { window.__m0probe += 1; });
  let moves = 0;
  const timer = setInterval(() => {
    const v = document.querySelector('video');
    report({ kind: 'video', has: !!v, w: v ? v.videoWidth : 0, h: v ? v.videoHeight : 0, ready: v ? v.readyState : -1, time: v ? v.currentTime : -1, paused: v ? v.paused : null });
    // 页面自己的状态行（view-session 的 changed/fail 文案）—— 冒烟排障的关键观测
    const statusEl = document.querySelector('.status, [class*="status"], #status');
    const txt = (statusEl ? statusEl.textContent : document.body.innerText).replace(/\s+/g, ' ').trim().slice(0, 160);
    report({ kind: 'page-status', status: txt });
    const pcs = window.__pcs || [];
    const pc = pcs[pcs.length - 1];
    const c = pc && pc.__cand ? pc.__cand : { host: 0, srflx: 0, relay: 0, prflx: 0, tcp: 0 };
    report({ kind: 'ice', s: pc ? pc.__lastIce : null, a: [c.host, c.srflx, c.relay, c.prflx, c.tcp] });
    if (pc && pc.getStats) {
      pc.getStats().then((rs) => {
        const o = {};
        rs.forEach((r) => {
          if (r.type === 'inbound-rtp' && (r.kind === 'video' || r.mediaType === 'video')) {
            o.in = r.bytesReceived; o.pk = r.packetsReceived; o.fr = r.framesDecoded; o.lost = r.packetsLost;
          }
          if (r.type === 'outbound-rtp' && (r.kind === 'video' || r.mediaType === 'video')) o.out = r.bytesSent;
        });
        if (o.in !== undefined) report({ kind: 'vstat', in: o.in, pk: o.pk, fr: o.fr, lost: o.lost, out: o.out });
      }).catch(() => {});
    }
    try {
      const st = window.__view && window.__view.state();
      if (st && st.counters) report({ kind: 'input', c: JSON.stringify(st.counters),
        gate: { paired: st.paired, inputOpen: st.inputOpen, viewOnly: st.viewOnly, control: st.control, dropped: st.droppedInputs, raf: (typeof requestAnimationFrame === 'function') ? 1 : 0 } });
    } catch (e) {}
    try {
      const st = window.__view && window.__view.state();
      const cnt = st && st.counters;
      const ok = cnt && (cnt.moves > 0 || cnt.buttons > 0);
      if (v && v.videoWidth > 0 && moves < 8 && !ok) {
        moves += 1;
        const r = v.getBoundingClientRect();
        const x = r.left + r.width * 0.5;
        const y = r.top + r.height / 2;
        const opts = { bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, movementX: 4, buttons: 0 };
        let err = '';
        for (const target of [v, document, window]) {
          try { target.dispatchEvent(new MouseEvent('mousemove', opts)); } catch (e2) { err += 'M:' + String(e2 && e2.message).slice(0, 60); }
          try { target.dispatchEvent(new PointerEvent('pointermove', Object.assign({ pointerType: 'mouse', isPrimary: true }, opts))); } catch (e2) { err += 'P:' + String(e2 && e2.message).slice(0, 60); }
        }
        // 公网站点上的 view.js 是旧版：悬停（没按键）不发移动。从第 2 次尝试起
        // 追加一次合成按下+抬起（DEV_SAFE 下注入器是 dry-run，事件构造但不投递，
        // 对系统无任何真实点击），让 DC 输入出口在两种页面版本上都得到验证。
        let clicked = false;
        if (moves >= 2) {
          try {
            v.dispatchEvent(new MouseEvent('mousedown', Object.assign({}, opts, { button: 0, buttons: 1, detail: 1 })));
            clicked = true;
            setTimeout(() => {
              try {
                v.dispatchEvent(new MouseEvent('mouseup', Object.assign({}, opts, { button: 0, buttons: 0 })));
              } catch (e3) {}
            }, 120);
          } catch (e2) { err += 'D:' + String(e2 && e2.message).slice(0, 60); }
        }
        report({ kind: 'm0-move', x: Math.round(x), y: Math.round(y), n: moves, probe: window.__m0probe, rw: Math.round(r.width), inside: (x >= r.left && x <= r.right), err, clicked: clicked,
          vis: document.visibilityState, focus: document.hasFocus() });
      }
    } catch (e) {}
  }, 3000);
})();
"#;
    }
    js
}

/// 启动时的开发钩子（Pixie↔Pixie 冒烟）：设 PIXIE_REMOTE_HOST_AUTOSTART=1，
/// 调试构建里自动做三件事——起宿主（LAN 信令 + 配对 + 图案视频）、拿配对地址、
/// 用控制端查看窗口打开同源 /view。一条命令完成「自己连自己」的端到端回路。
/// 静态入口 auto_open_from_env 只认 PIXIE_REMOTE_VIEW_URL，二者互不干扰。
pub fn host_autostart_from_env(app: &AppHandle) {
    let Ok(v) = std::env::var("PIXIE_REMOTE_HOST_AUTOSTART") else {
        return;
    };
    if v.trim().is_empty() || !cfg!(debug_assertions) {
        return;
    }
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        // 等窗口/monitor 初始化（display_geom 要 primary_monitor）
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Err(e) = super::commands::remote_host_start(handle.clone()).await {
            log::error!("[remote] autostart: host failed: {e}");
            return;
        }
        let info = match super::commands::remote_host_pair_info().await {
            Ok(v) => v,
            Err(e) => {
                log::error!("[remote] autostart: pair info failed: {e}");
                return;
            }
        };
        // 云端信令启用时直接开公网控制页（页面连自己 origin 的 wss 信令，g 准入
        // + k 配对）；没启用才走同机 LAN 回路（127.0.0.1 一定通，capability 放行）。
        let cloud = info
            .get("cloudPairUrl")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let view = match cloud {
            Some(u) => super::view::pair_to_view_url(&u),
            None => {
                let pair = info
                    .get("pairUrl")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if pair.is_empty() {
                    log::error!("[remote] autostart: empty pair url");
                    return;
                }
                super::view::self_hosted_view_url(&pair)
            }
        };
        // 配对地址含令牌，日志里只说开了窗口、不打印地址
        log::info!("[remote] autostart: opening own controller window");
        if let Err(e) = open_remote_view(&handle, &view) {
            log::error!("[remote] autostart: open failed: {e}");
        }
    });
}

/// M0 上报是否允许落盘：与 m0_enabled 同一开关（调试构建 + 开发钩子）。
pub fn m0_report_allowed() -> bool {
    m0_enabled()
}

/// 启动时的开发钩子：设了 PIXIE_REMOTE_VIEW_URL 就自动开查看窗口
///（M0 验证与冒烟自动化用；不影响正常启动路径）。
pub fn auto_open_from_env(app: &AppHandle) {
    let Ok(url) = std::env::var("PIXIE_REMOTE_VIEW_URL") else {
        return;
    };
    if url.trim().is_empty() {
        return;
    }
    log::info!("[remote] dev auto-open remote view: {}", url);
    if let Err(e) = open_remote_view(app, url.trim()) {
        log::error!("[remote] dev auto-open failed: {e}");
        return;
    }
    // 验收模式：盯住窗口标题，把页面上报的 IPC 错误捞出来（invoke 失败时页面
    // 只能改标题——这正是我们要验证的通道）。
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut last = String::new();
        for _ in 0..120 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let Some(win) = handle.get_webview_window(WINDOW_LABEL) else {
                continue;
            };
            let Ok(title) = win.title() else { continue };
            if title != last {
                last = title.clone();
                if title.starts_with("M0-IPC-") || !title.contains("Pixie") {
                    log::warn!("[remote] m0 title probe: {title}");
                    m0_write_report(format!(
                        "{{\"kind\":\"title-probe\",\"title\":\"{}\"}}",
                        title.replace('\"', "'")
                    ));
                }
            }
        }
    });
}

/// 验收模式下的旁路落盘（不经 IPC）：Rust 侧直接写。
fn m0_write_report(line: String) {
    if !m0_report_allowed() {
        return;
    }
    let mut path = std::env::temp_dir();
    path.push("pixie-m0-report.jsonl");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write as _;
        let _ = writeln!(f, "{line}");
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

#[cfg(test)]
mod capability_tests {
    /// tauri 的 remote capability 匹配：pattern 必须真的能匹配 /view 页面的完整地址。
    /// 注意空路径/“/”默认按“*”处理，所以“无路径”的 pattern 也能命中带路径的页面。
    #[test]
    fn remote_url_patterns_match() {
        use tauri_utils::acl::RemoteUrlPattern;
        let page: url::Url = "http://192.168.1.3:18990/view?r=apsyusct5qfaxmnd&k=x"
            .parse()
            .unwrap();
        let page_loop: url::Url = "http://127.0.0.1:8790/view".parse().unwrap();
        let cases = [
            ("http://192.168.1.3:*", true, "通配端口，路径缺省按 * 处理"),
            ("http://192.168.1.3:*/*", true, "通配端口 + 通配路径"),
            ("http://192.168.1.3:18990/*", true, "显式端口"),
            ("http://127.0.0.1:8790/*", true, "回环内嵌服务器端口"),
            ("http://10.0.0.9:18990/*", false, "别的地址不应命中"),
        ];
        for (pattern, should, why) in cases {
            let parsed = pattern
                .parse::<RemoteUrlPattern>()
                .unwrap_or_else(|e| panic!("{pattern}: {e}"));
            let hit_lan = parsed.test(&page);
            let hit_loop = parsed.test(&page_loop);
            let hit = hit_lan || hit_loop;
            assert_eq!(
                hit, should,
                "pattern {pattern} ({why}): lan={hit_lan} loopback={hit_loop}"
            );
        }
    }
}
