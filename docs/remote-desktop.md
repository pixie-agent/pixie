# Pixie / Pixie APP 屏幕共享与远程控制（远程办公）— 调研与方案

日期：2026-12-26。状态：**调研与方案，不含产品代码**。作者：pixie-remote worker。
上游资产：`~/projects/p2p-screen`（只读参考）。目标仓库：`pixie`（桌面，macOS/Windows/Linux）与 `pixie-app`（Android）。

主人原话（2026-12-26）：「把这两个功能放到我们的 Pixie 和 Pixie APP 上面。屏幕共享这些功能要迁过去，主要是用来处理我们远程办公的能力。」

「这两个功能」= p2p-screen 已交付的两条链路：

1. **手机 → 电脑**：手机（Pixie APP）看 / 操作一台电脑（Pixie 桌面）。
2. **电脑 → 电脑**：一台电脑（Pixie 桌面）看 / 操作另一台电脑。

目标场景：办公室 Mac 上开着 Pixie，人在外面用手机 Pixie APP 或另一台电脑的 Pixie 连上来，画面、鼠标键盘、剪贴板、文件都能用；局域网与跨网络都通。

---

## 0. 结论速览

| 问题 | 结论 |
|---|---|
| 信令服务 | **原样复用** Cloudflare Worker `p2ps.1forgen.site`（proto 2，room + pair code，Durable Object）。两个产品共用，不用改一行 |
| 协议 / /view 页面 JS / 文件协议 | **原样复用**。/view 是无构建纯 JS，控制端在 Tauri WebView 里跑的就是这份代码 |
| 控制端（Pixie 桌面 + Pixie APP） | **工作量小、风险低**：一个专用 WebviewWindow 加载 /view 页面（先加载线上 URL 打通，再改内嵌资产）+ 注入剪贴板/取文件两个小桥 + 权限/全屏处理。约每端 3–5 人日 |
| 被控端（Pixie 桌面） | **是整个迁移的主要工作**。Electron 依赖 Chromium 做 WebRTC + 采集，Tauri/WKWebView 没有这条路（无 `getDisplayMedia`），必须原生采集 + 原生 WebRTC 栈 + 原生输入注入（注入可先复用 Swift 辅助进程 sidecar） |
| 推荐路线 | **C 混合**：M0 用一天验证两端 WebView 能收流收输入 → M1 先交付两个控制端（被控端暂用已装好的 p2p-screen 宿主）→ M2 把宿主 Rust 化进 Pixie（libdatachannel + ScreenCaptureKit + VideoToolbox/openh264 + Swift 注入器 sidecar）→ M3 补局域网信令服务与 Windows |
| 安装包体积 | Rust 化方案每平台约 **+8–12 MB**；sidecar 整个 Electron 宿主方案 **+约 250 MB**（不可接受）；「用户另装 p2p-screen、Pixie 只编排」为 0 MB 的过渡态 |
| 关键风险 | WKWebView WebRTC 的 macOS 版本下限（Pixie 目前 `minimumSystemVersion 10.15`，需要实测）；Android WebView 硬解 H.264 因机型而异（协议已有 VP8 兜底）；跨网络无默认 TURN 时打洞失败率（p2p-screen 现状如此，需要主人决定是否自建 coturn）；内嵌 /view 资产与信令地址同源耦合（需一个小补丁，见 §4.1） |

---

## 1. 范围与角色假设

- **Pixie 桌面**：既是**被控端**（共享办公室 Mac 的屏幕、接收输入、文件、剪贴板），也是**控制端**（看/操作另一台电脑）。
- **Pixie APP（Android）**：只做**控制端**。不做「手机屏幕被电脑看」的反向链路（现 p2p-screen 也没有）。
- 被控端首批只做 **macOS**（办公室机器是 Mac）；Windows/Linux 排进 M3，方案里留好接口位。
- 首批不做的：多对多、会话录制、音频转发（p2p-screen 协议 v2 本来也没有音频）。

---

## 2. p2p-screen 资产盘点与可复用性

p2p-screen 实际代码分布（与最初转述略有出入）：共享页面 JS 在 `src/shared/`，`public/` 下只有 `view.html / view.js / view.css` 与手机调试页；部署副本由 `scripts/view-assets.js` 同步到 `cloudflare/dl/view/`。

| 部件 | 位置（p2p-screen） | 现状 | 可复用性 | 迁移动作 |
|---|---|---|---|---|
| 信令 Worker（云端） | `cloudflare/worker.js` + `signaling/core.js`，部署于 `https://p2ps.1forgen.site` | 已上线，proto 2，Durable Object，房间 + 配对码 + 宿主/访客凭据 | **原样复用，不改** | 无。Pixie 两端直接当客户端 |
| 协议文档 | `PROTOCOL.md`（v2，1127 行） | 稳定契约：信令、配对（SRP-6a）、输入、状态、9.1 剪贴板、9.2 画质、9.3 切显示器、9.4 文件、9.5 剪贴板推送 | **原样复用** | Pixie 侧实现以它为唯一契约；附录 A/B 有 SRP 测试向量与凭据推导，直接用于 Rust 实现验收 |
| /view 控制页 | `public/view.html/view.js/view.css` + `src/shared/view-core.js / view-session.js / protocol.js / keys.js / filex.js / srp.js / crypto.js / signal-client.js / pattern-clock.js` | 无构建、无第三方依赖；桌面 Electron 端与网页版同构；`VIEW_FILES` 一张表定义文件清单 | **原样复用**（可能带一个极小的补丁，见 §4.1） | 打包进两端 app；Electron 桌面端证明这条路成立 |
| 宿主策略状态机 | `src/main/host.js`（1496 行）+ `pairing.js` + `input-router.js` + `focus-tracker.js` + `filex-host.js` | **不依赖 Electron**（采集与 WebRTC 在渲染进程、注入在辅助进程），有单元测试 | **逻辑可照抄，代码要移植**（Rust 化或临时继续跑 Node） | Rust 移植时逐条对照原测试 |
| 采集管理纯逻辑 | `src/renderer/capture.js`（串行 + 最新优先的换显示器状态机） | 纯逻辑，可单测 | **移植** | 简单，Rust 里 ~100 行 |
| WebRTC 管道 | `src/main/rtc-pipe.js`（命令/事件总线）+ `src/renderer/host.js`（Chromium PC、H.264 优先、`contentHint: detail`、`maintain-resolution`、码率上限 8 Mbps、占位画面、`replaceTrack` 换屏） | 绑死 Chromium 渲染进程 | **参数与约定照抄，实现重写** | Rust 侧用 libdatachannel 重建，视频参数逐项对齐 |
| 输入注入辅助进程 | `native/injector/`（Swift，编译产物 `p2ps-injector`，stdin/stdout 一行一个 JSON） | macOS CGEvent 注入 + 权限检测 + 显示器枚举 + 三层防卡键 + 自动重复 + 修饰键引用计数 | **二进制可原样作 Tauri sidecar**；Swift 源码随 Pixie 带 | Tauri `externalBin` sidecar 即可，协议就是行式 JSON |
| 局域网信令服务 | `src/main/signal-server.js`（复用 `signaling/core.js`，306 行纯逻辑） | 宿主内置，`ws://<ip>:8899/signal` | **逻辑复用，Rust 重写**（约 400–600 行） | 放 M3；跨网络先通，局域网信令随后 |
| 宿主 HTTP 静态服务 | `src/main/http-server.js`（`/pair`、`/view`、`/status`） | 局域网配对入口 | **Rust 重写**（简单，静态表 + 一对页面） | 随 M3 |
| 文件协议逻辑 | `src/shared/filex.js`（chunk/ack/temp 文件/看门狗）+ `src/main/filex-host.js` | 协议 9.4 | **逻辑复用，两端各自移植** | 控制端不改（页面自带）；宿主 Rust 重写（直白） |
| 剪贴板 | `host.js` 内（读剪贴板→截 8192 字符→`clipboard` 消息；`clipboard-sync` 推送开关） | 协议 9.1/9.5 | **逻辑复用** | Rust 用 `arboard` |
| Electron 控制端 | `src/desktop/`（control.js、viewer-preload.js、viewer-security.js、pair-link.js、mode.js） | 证明「控制端=一个加载 /view 的加固窗口」；预置了两个桥：`__p2psDesktopClipboard`（剪贴板读/写）与 `window.p2psd`（取文件落盘、全屏）；打包内嵌页面、权限白名单、快捷键只留全屏 | **架构照搬** | Tauri 里同样四个东西：专用窗口、两个桥、资产来源策略、按键策略 |

**两个从 p2p-screen 带过来的关键经验**（写进方案，别丢）：

1. **mDNS/ICE 候选**：Chromium 在页面没有 media 权限「检查」时把主机候选换成 mDNS 名字，原生端解析不了 → 局域网连不上。p2p-screen 的解法是宿主/控制端都放行「检查」。WKWebView/WebKit **不做** mDNS 混淆，Tauri 两端天然没这个问题；但若被控端 Rust 化后用 libdatachannel，也要确认它枚举网卡、发明文地址（libjuice 默认如此，需实测）。
2. **配对前不采集**：视频轨先传画布占位画面，配对成功才 `replaceTrack` 真实屏幕；没人看 1.5 秒后停止采集。这是安全设计也是省电设计，Rust 宿主要原样保留。

---

## 3. 两仓现状调研

### 3.1 Pixie 桌面（`~/projects/pixie-agent/pixie`，v1.1.15）

- **技术栈**：Tauri v2.11.2（features：`protocol-asset`、`tray-icon`、`macos-private-api`）+ React 19 + TS + Tailwind v4 + Vite 8；i18next 三语（`src/i18n/locales/` zh/en/ja）；无路由库，`src/App.tsx` 单页 + 状态切换面板（HumanHome/ChatView/RightPanel/Settings 等均为懒加载组件）。
- **多窗口先例**：`src-tauri/src/companion.rs:1014-1026` 用 `WebviewWindowBuilder::new(app, "companion", WebviewUrl::App("companion.html".into()))` 从 Rust 创建第二个窗口、独立 capability 文件（`capabilities/companion.json` 按 `windows: ["companion"]` 授权）。**远程桌面窗口照这个模式即可**。
- **权限模型**：`capabilities/default.json` 现有 `core:default / dialog / notification / updater / process`。Tauri v2 的 capability 可以按窗口标签授权，也支持给 `remote: { urls: [...] }` 的远端页面授**有限**权限——这是控制端桥接的通道（§4.3）。
- **CSP**：`tauri.conf.json` 里 `csp: null`，assetProtocol 全开。对内嵌 /view 无阻碍；但产品化时建议给远程窗口单独收紧。
- **Rust 后端**：`lib.rs` 13.5k 行（send_message、调度、托盘、PTY…），`engine/`、`pty.rs`、`companion.rs`、`search/`、`summarizer.rs`。**已有**：tokio（full）、reqwest（native-tls）、futures-util、tokio-util。**没有**：任何 HTTP/WS 服务端、WebRTC、屏幕采集、剪贴板 crate。`arboard`、`tokio-tungstenite`、`datachannel` 等都是新增依赖。
- **对远程办公有利的既有事实**：关窗=隐藏到托盘（`on_window_event`），应用常驻、调度任务继续跑——被控端需要的「机器上常驻一个守着的东西」Pixie 已经具备。
- **构建**：`pnpm tauri dev` / `pnpm tauri build`；Rust 侧 `cargo check/fmt/clippy -D warnings/test`，测试只有 Rust 单测。

### 3.2 Pixie APP（`~/projects/pixie-agent/pixie-app`，v0.1.0）

- **技术栈**：与桌面同构的 React 19 前端（组件更少：ChatView/RightPanel/Settings 等 12 个组件，i18n 同三语）；Rust 后端只有 engine + search + summarizer（无 PTY、无 companion），`lib.rs` 1.8k 行、34 个命令。
- **Android 工程**：`src-tauri/gen/android/`，`minSdk 24 / targetSdk 36`，**AndroidManifest 只有 `INTERNET` 权限**；`MainActivity.kt` 已在自定义 WebView（键盘高度注入 padding），说明改 WebView 行为有现成落点。
- **WebView**：Tauri Android 用系统 WebView（Chromium 内核）。WebRTC（RTCPeerConnection / DataChannel / 收流播放）在 WebView 里可用；**收流方向不需要任何系统权限**，也不触发权限弹窗。注意点见 §3.4。
- **构建链（今日实测可用）**：
  - cargo 不在系统 PATH，但 `RUSTUP_HOME=/private/tmp/pixie-model-gateway/rustup PATH+=/private/tmp/pixie-model-gateway/cargo/bin` 可用；工具链 `stable-aarch64-apple-darwin`，**已装 target `aarch64-linux-android`**（另需 host 编译时补 `aarch64-apple-darwin` 已在）。
  - Android SDK 在 `~/Library/Android/sdk`（ndk 27.1.12297006、platforms、build-tools 齐），Java 17（Azul Zulu）。
  - pnpm 用 `/Users/siwen/.nvm/versions/node/v22.21.1/bin` + `corepack pnpm@11.5.2`。
  - 结论：**两仓今天都能在本机完成 dev/build**（Android 出 APK 走 `pnpm tauri android build`，首次需确认 gradle 走 NDK 的环境变量齐）。

### 3.3 WebView 能力结论（控制端可行性）

| 能力 | macOS WKWebView（Pixie 桌面） | Android WebView（Pixie APP） |
|---|---|---|
| WebRTC 收流 + `<video>` 播放 | 支持（Safari/WebKit 同源实现）；**版本下限待实测**（Pixie 声明 min 10.15，保守预期需要 12+，M0 实测定门槛） | 支持（Chromium 内核，minSdk 24 无碍） |
| `RTCPeerConnection` / DataChannel | 支持；普通 http 来源也能建（getUserMedia 才强制安全上下文） | 同左；`tauri.localhost` 的 http scheme 是否算安全上下文需实测（见 §4.1） |
| `getDisplayMedia`（采集屏幕） | **不支持** — 控制端不需要，被控端因此不能走 WebView 这条路 | 同左 |
| H.264 硬解 | 好 | **因机型而异**；协议已有 VP8 兜底，软解 720p30 可接受 |
| 触摸/键盘事件 → 协议消息 | 页面自带（view-core 的键盘映射） | 页面自带；IME 上屏文字已有处理 |
| `navigator.clipboard` | https 来源 + 用户手势可用；**局域网 http 来源不可用** → 必须注入桥（§4.3） | 同左（WebView 对 async clipboard 较严） |
| `<a download>` 保存文件 | **不可用** → 必须走桥（§4.3，Electron 桌面端同样是桥） | 不可用 → 同左 |
| 全屏 `requestFullscreen` | 页面已用，WKWebView 需要容器允许（Tauri 窗口可代劳，见 §4.3） | 需 Activity 层配合 |
| `<video>` 自动播放 | 需要手势或容器放行（页面在用户点连接后 `video.play()`，通常够；不行就容器层放行 muted/autoplay） | WebView 默认 `setMediaPlaybackRequiresUserGesture(true)`，需在 MainActivity/wry 设置层确认或放行 |

**被控端为什么必须原生**：p2p-screen 宿主的采集靠 Electron `desktopCapturer`/`getDisplayMedia`、WebRTC 靠 Chromium 渲染进程——Tauri 的 WKWebView 两者都没有（无 `getDisplayMedia`）。考虑过「宿主也用一个隐藏 WebView」的偷懒路线，直接排除：WebKit 没有 getDisplayMedia，Rust 侧拿不到屏幕流。所以被控端的三件套（采集、WebRTC、注入）都必须原生，只剩「注入」可以原样复用 Swift 辅助进程。

### 3.4 与本任务红线相关的核实

未运行任何产品、未读写系统剪贴板、未开模拟器、未触碰 `8899` 试用宿主 / `/tmp/p2ps-trial` / `/tmp/p2ps-owner-trial4.log`；三个仓库均只读（本 worktree 除外）。

---

## 4. 控制端方案（两个 Pixie 都怎么嵌 /view）

### 4.1 资产来源：两条路

/view 页面把**信令 WebSocket 地址绑定在页面自己的 origin 上**（`view-core.parseViewSearch(search, location.origin)` → `wsOrigin(origin)`；粘贴地址那条路也要求「必须就是本页面所在站点」）。这决定了两条路：

| 路 | 做法 | 优点 | 缺点 |
|---|---|---|---|
| **1a. 加载线上页面**（推荐 M0 与跨网络首选） | 专用 WebviewWindow 直接 `WebviewUrl::External("https://p2ps.1forgen.site/view?r=…&g=…")`；局域网则 `http://<ip>:8899/view?r=…&k=…` | **零改动**、零维护；安全上下文天然正确（https / localhost 语义）；和 Electron 网页版行为完全一致 | 依赖站点可访问；产品迭代要重部署 Worker；远端 origin 拿 Tauri 桥需要 capability 放行（§4.3） |
| **1b. 内嵌资产**（推荐 M1 起采用） | `public/remote-view/` 打包进两端 app（Vite 会拷贝 `public/` 到 dist），Rust 注册一个 uri-scheme/本地静态路由提供这组文件；给 `view-core.js` 打一个**极小补丁**：页面 URL 多认一个 `s=<信令地址>` 参数（或由注入脚本提供 `signalUrl` 覆盖），没有时行为不变 | 离线可用；控制端 UI 迭代不用动 Worker；桥在同 origin 更干净 | **维护一个 vendored 副本 + 小补丁**（要建同步脚本：每次从 p2p-screen 拉 `VIEW_FILES` 清单后应用补丁并跑差异检查，类似他们的 `view:sync --check`）；自定义 scheme 的安全上下文问题要处理（Android 用 `useHttpsScheme` 或本地 `127.0.0.1` 静态服务——127.0.0.1 按规范是安全上下文） |

Electron 桌面端的做法是第三种（拦截对已批准站点的请求、用包内文件应答，origin 保持站点不变）——Tauri 没有 webRequest 拦截 API，做不到原样照搬，所以才有 1a/1b 之分。**推荐：M0 用 1a 验证，M1 切 1b 并保留 1a 作为兜底开关**（内嵌页面起不来时直接开线上 URL，一个 if 的事）。

### 4.2 窗口与权限（Pixie 桌面）

- 新窗口标签 `remote-view`，从 Rust 创建（照 `companion.rs` 的模式），`WebviewUrl::External` 或 `App("remote-view/view.html")`。
- 新 capability 文件 `capabilities/remote-view.json`：`windows: ["remote-view"]`，只授最小集合——我们自己的 4–5 个桥命令（§4.3）+ `core:window` 里全屏/关闭所需的最小项。**不给** dialog/notification/updater 等任何东西。
- 若走 1a（线上页面）：capability 用 `remote: { urls: ["https://p2ps.1forgen.site/*"] }` 授权同一批命令；局域网地址是动态的，退路是把 1a 只用于跨网络、局域网一律走 1b（或运行期生成 capability——Tauri v2 有 runtime capability API 但不稳定，不建议首批依赖）。
- **按键策略**照搬 viewer-security.js：除全屏键（F11、⌃⌘F）外所有键都透传给页面发往对端；Pixie 的全局快捷键（若有）在 `remote-view` 窗口聚焦时让路。
- 窗口关闭即断开（页面有 `bye` 处理），不留后台连接。

### 4.3 桥接（两个平台的共用设计）

Electron 桌面端只暴露两个桥，Tauri 照抄接口形状（页面代码零改动）：

| 桥 | Electron 接口 | Tauri 实现 |
|---|---|---|
| 剪贴板 | `window.__p2psDesktopClipboard = { readText, writeText }` | 用 Tauri `initialization_script`（对该窗口每次页面加载注入，origin 无关）定义同名对象，内部 `invoke("p2ps_clip_read") / invoke("p2ps_clip_write")`；Rust 侧用 `arboard`。取文件的落盘路径必须显式调用——**不读写系统剪贴板除用户手势触发的这两个命令** |
| 取文件落盘 | `window.p2psd = { desktop: true, downloadsPath, saveBegin(id,name,size), saveData(id,bytes), saveEnd(id), saveFail(id,reason) }` | 同样 initialization_script + 5 个 Tauri 命令：Rust 侧复刻 `filex-host` 的落盘规则（`.p2ps-<id>.part` 临时文件、完成改名、不覆盖重名、失败清理）写到「下载/Pixie」目录；`desktop: true` 的存在本身就是页面声明 `files` 扩展的开关 |
| 全屏 | `p2psd:fullscreen` IPC | 窗口 `set_fullscreen`；页面自己的 `requestFullscreen` 在 WKWebView 可能被容器拦，桥里兜底 |
| 选地址/启动 | `p2psd:pick` | Pixie 自己的 UI（§4.4），不需要照搬 |

安全注意：这几个命令只挂在 `remote-view` 窗口的 capability 上；主窗口永远拿不到，远端页面也只拿得到这几个。

### 4.4 Pixie 桌面的产品入口

- 设置页新增「远程办公」区块 + 托盘菜单项：**「允许远程连接」（被控端，M2 前是跳转/启动外部 p2p-screen）**、**「连接到电脑」（控制端）**。
- 控制端连接 UX 直接复刻 p2p-screen desktop shell：粘贴配对地址（`pair-link.js` 的解析规则可原样移植成 TS/或直接让 /view 页面自己解析——页面本来就会）。
- 配对地址的生成与二维码属于**被控端**（M2）。

### 4.5 Pixie APP（Android）要加的东西

- **权限**： Manifest 已有 `INTERNET`，收流+DataChannel 不需要任何新系统权限。若日后 APP 也做被控端才要 `FOREGROUND_SERVICE` + 投屏 MediaProjection——不在本期。
- **WebView 行为**（`MainActivity.kt` 有现成落点）：
  - `setMediaPlaybackRequiresUserGesture(false)`（或验证现有手势链已够）——远端画面在连接建立后自动播放；
  - 键盘：页面自带 IME 处理，现有 `adjustResize`/padding 逻辑不冲突，需实测横屏全屏时的 IME；
  - 返回键：全屏时先退全屏，再关窗口（wry 的 back 处理在 Tauri Android 默认是退页面历史，需要拦一下）。
- **全屏/横屏**：远程画面时锁横屏可选；窗口用 Tauri 的独立 label，Android 上对应新 Activity（wry 自动生成），验证 `android:configChanges` 已覆盖（现有 manifest 已配 orientation 等）。
- **取文件落盘**：桥命令在 Rust 写到 app 外部存储 `Downloads/`（MediaStore 插入），或先写到 app 内目录 + 通知栏「已保存」（简单、无权限）。首批建议后者。
- **指纹/安全上下文**：若走 1b 且 Android 侧自定义 scheme 不算安全上下文导致 `RTCPeerConnection` 被禁，退路是 Android 也走 1a（线上 https 页面）或本地 `127.0.0.1` 服务。M0 里一并测。

### 4.6 控制端工作量与验证

- Pixie 桌面控制端：3–5 人日（窗口+capability+桥+入口+i18n）。
- Pixie APP 控制端：3–5 人日（同上 + WebView/Activity 适配）。
- 验证：M0/M1 的验收都在「对端是 p2p-screen 宿主」下进行——局域网（同 Wi-Fi 扫码/粘贴地址）与跨网络（访客凭据链接）各一轮；检查画面可看、点按/拖动/滚轮/键盘/IME 生效、剪贴板双向、取文件落盘、断开/暂停的 UX。

---

## 5. 被控端方案对比（Pixie 桌面做宿主）

### 5.1 宿主要做的事（按 p2p-screen 宿主职责分解）

1. 信令客户端（连云端 Worker，proto 2 宿主侧：宿主凭据、房间创建、config/offer/candidate 转发）
2. 配对（SRP-6a，DTLS 指纹绑定，配对码/令牌、限流与锁定）
3. WebRTC：PeerConnection、H.264 优先编码、占位画面→真实屏幕 `replaceTrack`、DataChannel、ICE 失败判定（15 秒）
4. 屏幕采集（ScreenCaptureKit；串行+最新优先换显示器；无人看 1.5 秒停采）
5. 输入路由（校验→顺序合并→限流 500/s→安全释放→辅助进程桥）
6. 文件网关（协议 9.4 宿主侧）
7. 剪贴板（9.1/9.5，含推送开关）
8. （M3）局域网信令服务 + HTTP 配对页
9. 权限引导（屏幕录制、辅助功能）与 UI（配对码、二维码、设备列表、暂停开关）

### 5.2 选项 A：sidecar

**A1 — 把 p2p-screen 整个 Electron 宿主打包成 Pixie 的 sidecar**

- 做法：Tauri `externalBin` 带上打包后的 p2p-screen app，Pixie 负责启停、展示配对码（从它的 `--status-file` 读）。
- 工作量：中（3–5 人日启动/监管/UX 接线，加上打包流水线）。
- 风险：低（宿主是已验证过的成品）。
- 维护成本：高——两套运行时（Electron + Tauri）、两份 mac 权限授予（两个 bundle id 都要屏幕录制+辅助功能）、升级两条线；macOS 公证/签名要对内嵌 app 处理。
- 体积：**+约 250 MB**。对 Pixie 这种分发形态不可接受。
- 结论：**否**。除非作为内部尝鲜通道，不进产品。

**A2 — 不打包：要求用户另装 p2p-screen，Pixie 只编排**

- 做法：Pixie 检测本机是否装了 p2p-screen；有则提供「启动共享/停止」按钮并读取状态；无则引导安装。控制端照 §4 正常做（控制端本来就是连信令，与被控端是谁无关）。
- 工作量：**小（1–2 人日）**；体积 0。
- 风险：低。维护成本：低（只是进程编排 + 状态文件读取）。
- 缺点：用户装两个 app；办公 Mac 上「开着 Pixie」的愿景要等 M2 才闭环。
- 结论：**作为 C 路线的第一阶段形态**（见 §6 M1）。

### 5.3 选项 B：Pixie Rust 后端原生重写宿主

逐件选型（macOS 首批）：

| 件 | 选型 | 备注 |
|---|---|---|
| WebRTC 传输 | **`datachannel` crate（libdatachannel）**：DataChannel + 媒体轨（H.264 RTP 打包）+ ICE/STUN/TURN 一体，C 库静态链接，成熟度远高于 webrtc-rs 的媒体路径 | 备选 webrtc-rs（纯 Rust）：DataChannel 可用、媒体要自己拼 RTP/编码管线，不建议首批。**需验证**：libjuice 的 TURN 客户端覆盖（不行就编 libnice 后端） |
| 屏幕采集 | **ScreenCaptureKit**（`screencapturekit` crate 或薄 FFI）；Windows 后续用 Windows.Graphics.Capture | SC 要求 macOS 12.3+；老系统退 CGDisplayStream。串行/最新优先照抄 capture.js |
| 编码 | 首选 **VideoToolbox 硬编**（objc2-video-toolbox 薄封装，H.264 Constrained Baseline 对齐现参数）；兜底 **openh264 软编**（`openh264` crate；注意 Cisco 二进制分发条款——从源码编即可） | 码率上限 8 Mbps、`contentHint: detail`、maintain-resolution 的语义在编码器配置层对齐 |
| 输入注入 | **复用 Swift 辅助进程作 Tauri sidecar**（`p2ps-injector`，行式 JSON 协议不变）；它自带三层防卡键/自动重复/修饰键计数 | 后续可评估 Rust 直写 CGEvent（`core-graphics` crate），但「独立进程崩溃隔离 + stdin 关闭即松键」的设计值得保留 |
| 配对 SRP | `srp` crate（RustCrypto）或按附录 A 自写（num-bigint，~200 行）；**测试向量现成** | DTLS 指纹从 libdatachannel 的 SDP 取 |
| 信令客户端 | `tokio-tungstenite`（rustls） | proto 2 宿主侧语义照 host.js |
| 文件 | Rust 移植 filex-host 逻辑 | 直白 |
| 剪贴板 | `arboard` | 8192 截断、推送开关照协议 |
| 局域网信令+HTTP | M3：axum/tokio-tungstenite 移植 `signaling/core.js`（306 行→约 400–600 行）+ 静态配对页 | 两端共用一份 Rust 实现后，pixie-app 将来想反向共享手机屏也有地基 |
| 宿主 UI | Pixie 设置页 + 托盘：开关、配对码/二维码、设备列表、暂停、权限引导 | 二维码用 `qrcode` Rust crate 或前端生成 |

- 工作量：**约 15–25 人日**（含单测移植；最大的单块是宿主策略状态机 host.js 的 Rust 移植，约 1/3 工作量）。
- 风险：中高——编码/传输是新接的原生栈；策略移植的回归靠 p2p-screen 现成的协议测试对照；TURN 打洞成功率取决于主人是否自建 coturn。
- 维护成本：**最低**（单仓库、单语言、单权限流）。
- 体积：+8–12 MB/平台。
- 结论：**终点形态**，走 C 的第二阶段到达。

### 5.4 选项 C：混合（先 sidecar/编排打通，再逐步 Rust 化）

即：控制端照 §4 先行（对任何符合 proto 2 的宿主可用）→ 被控端先 A2（编排已装 p2p-screen）→ M2 起 Rust 宿主按模块落地（顺序：信令+配对+DataChannel 输入回环（无视频）→ 采集+编码（视频通）→ 文件+剪贴板 → 权限 UX 打磨 → M3 局域网）。

### 5.5 对比总表

| 维度 | A1 整包 sidecar | A2 编排外部 p2p-screen | B Rust 原生 | C 混合分阶段 |
|---|---|---|---|---|
| 首个可用里程碑 | 3–5 人日 | 1–2 人日（控制端另计） | 15–25 人日 | 控制端 1–1.5 周即有完整可用链路 |
| 安装包增量 | +约 250 MB | 0 | +8–12 MB | 同 A2 → 同 B |
| 跨团队/双 app 维护 | 高（Electron 常驻） | 中（依赖 p2p-screen 独立发版） | 低 | A2 阶段同左，落地后变低 |
| macOS 权限授予 | 两个 app 各授一遍 | 两个 app 各授一遍 | **一个 app 一遍** | A2 阶段同左 |
| 与「办公室 Mac 开着 Pixie」的愿景 | 名义上满足 | 不满足（要另开一个 app） | **满足** | 终点满足 |
| 主要风险 | 体积/签名/公证 | 用户少装一步就失败 | 原生栈调试成本 | 每步都小、可回退 |

---

## 6. 推荐方案与分阶段计划

**推荐 C 混合路线**，理由：控制端价值独立成立（迁移后手机/另一台电脑立刻能操作办公室 Mac——只要那台 Mac 跑着已装好的 p2p-screen 宿主），风险前置在一天就能做完的 WebView 验证上；Rust 宿主是终点但不必阻塞交付。

### M0 — WebView 控制端可行性 spike（0.5–1 人日，本周内可做）

- Pixie 桌面与 Pixie APP 各加一个临时入口：开 `remote-view` 窗口加载 `https://p2ps.1forgen.site/view?…`（手工拿一个试用宿主的房间）。
- 验证点（每条都是 Go/No-Go）：
  1. WKWebView 能建 PC、收到 H.264/VP8 流并播放（记录 macOS 版本下限，Pixie 的 `minimumSystemVersion` 可能要改）；
  2. Android WebView 同上 + 触摸/IME 消息到达宿主（自动播放是否被手势策略拦住）；
  3. DataChannel 输入端到端生效；
  4. initialization_script 注入的两个桥在远端 https origin 上可用（配合 runtime/remote capability）。
- **通过标准**：局域网与跨网络各完成一次「看 + 操作」。

### M1 — 控制端产品化（桌面 + APP，各 3–5 人日；被控端为 A2 编排或手工启动 p2p-screen）

- §4 全部落地：内嵌资产（1b）+ `s` 参数补丁与同步脚本、`remote-view` capability、剪贴板/文件桥、全屏、入口 UI、i18n 三语。
- Pixie 桌面加「连接到电脑」入口；Pixie APP 同。
- 若装了 p2p-screen：Pixie 提供「在这台电脑上共享屏幕」一键启动/停止（A2）。
- 验证：与 M0 相同的两轮 + 文件双向 + 剪贴板双向 + 断开重连；对 p2p-screen 宿主新版协议（proto 2）全兼容。

### M2 — Pixie Rust 宿主（macOS，15–25 人日，可拆 4 个可验证子步）

1. 信令 + SRP 配对 + DataChannel 输入链路（**无视频**）：控制端已配对、输入生效、画面还是占位图。验证：M1 控制端 + 网页版一起连。
2. 采集 + VideoToolbox/openh264 编码 + libdatachannel 媒体轨：真实画面出现，切换显示器、画质档位。验证：三档画质切换、双显示器、Retina 非 1x 缩放、无人看 1.5 秒停采。
3. 文件 + 剪贴板扩展。验证：协议 9.4/9.1/9.5 各用例（大文件分块、取消、半截文件清理、8192 截断）。
4. 权限引导与宿主 UI（配对码/二维码/设备列表/暂停）、屏幕录制与辅助功能授权流。验证：全新 Mac 装一次走通。
- 回归手段：把 p2p-screen 的宿主侧单测清单（输入路由顺序/限流/安全释放、配对限流锁定、协议校验）作为 Rust 移植的验收表；SRP 用附录 A 向量。

### M3 — 局域网信令服务 + HTTP 配对页 + Windows 宿主 + TURN 配置

- Rust 移植 `signaling/core.js`（与云端共享语义、共享测试）、`http-server.js`（/pair + /view + /status）。
- Windows：WGC 采集 + SendInput（Rust 直写，不再需要 Swift 辅助进程）。
- TURN：设置页允许配置自建 coturn（static-auth-secret 短期凭据照现实现）；`--force-relay` 等价开关。
- 验证：断网云端只跑局域网全链路；跨网强制中继模式全链路。

### M4（可选）

- 输入注入 Rust 化（去 Swift sidecar）——仅当 sidecar 的签名/公证成为负担时做。
- Pixie APP 反向（手机屏幕被电脑看）——需要新协议扩展与 MediaProjection，另立任务书。

---

## 7. 安全与权限

p2p-screen v2 经独立安全审查后的设计（宿主凭据、SRP 配对、DTLS 指纹绑定、票据/访客凭据、限流、安全释放、占位画面）**全部继承**，Rust 移植以 PROTOCOL.md 为唯一契约。Pixie 侧新增的安全面：

- `remote-view` capability 最小化：远端页面（尤其局域网 http origin）只拿得到剪贴板读/写、文件落盘、全屏这 4–5 个命令；主窗口与其它窗口拿不到。剪贴板读仅在用户点「粘贴到电脑」的手势里发生。
- 内嵌 /view 的 vendored 副本走「同步脚本 + 差异检查」进 CI，防止有人手工改了包内页面无人知晓（对齐 p2p-screen 自己 `view:sync --check` 的纪律）。
- 被控端默认**关闭**，托盘/设置显式开启；开启时才申请屏幕录制与辅助功能权限；「暂停远程控制」一键松键断流（继承宿主既有行为）。
- 凡涉及权限批准方式的改动都按 CLAUDE.md 的安全红线对待：改前单独评审。

## 8. 风险清单

| # | 风险 | 影响 | 缓解 |
|---|---|---|---|
| 1 | WKWebView WebRTC 的 macOS 版本下限高于 Pixie 声明的 10.15 | 控制端在老 Mac 不可用 | M0 实测定线；`minimumSystemVersion` 调整或在老系统禁用入口 |
| 2 | Android WebView 硬解 H.264 机型差异 | 部分手机画质/帧率差 | 协议已有 VP8 兜底；控制端默认画质 `medium` |
| 3 | 跨网络打洞失败率（无默认 TURN） | 外网直连成功率不可控 | 问主人是否自建 coturn（§9-4）；UI 上把「需要中继」的原因讲清（宿主已有文案） |
| 4 | libdatachannel 的 TURN 支持/行为 | 中继回退失效 | M2 第 1 步先做 relay 强制模式验证；不行换 libnice 后端 |
| 5 | 内嵌 /view 的 vendored 补丁漂移 | 页面与协议悄然不一致 | 同步脚本 + CI 差异检查；补丁控制在一个参数注入点 |
| 6 | Rust 策略移植引入回归（卡键类事故代价高） | 远程操作期间办公机失控感 | 三层防卡键原样保留（sidecar 首批自带）；单测对照表逐条过 |
| 7 | openh264 许可（若用软编兜底） | 分发合规 | 源码编译随 app 分发（Cisco 条款允许的场景需法务确认）或仅保留硬编 |
| 8 | 两个产品共用一个信令站点 | 站点故障同时影响 p2p-screen 与 Pixie | Worker 本身无状态化部署容易（DO 休眠设计已很省）；可后续独立域名部署一份给 Pixie（问主人） |
| 9 | pixie-app 发布链（APK 签名/分发）尚未验证过 WebRTC 路径 | APP 里程碑延期 | M0 就在真机/APK 上验（不开模拟器，遵守红线——用已装好的测试 APK 走真机） |

## 9. 待主人拍板的问题

1. **跨网络中继**：要不要自建一台 coturn（建议澳洲外/国内可达的位置，`static-auth-secret`）？不自建的话跨网成功率接受现状（STUN 打洞）。
2. **信令站点归属**：Pixie 与 p2p-screen 共用 `p2ps.1forgen.site`，还是给 Pixie 单独部署一份（同代码、独立子域）？
3. **M1 的过渡形态**：接受「M1 阶段办公室 Mac 需要另装 p2p-screen 宿主（Pixie 里一键启动），M2 才收敛成只装 Pixie」吗？还是 M1 直接跳 A1 整包 sidecar（+250 MB，不建议）？
4. **平台范围**：宿主首批只 macOS，Windows 排 M3，Linux 暂不做——确认？Pixie APP 首批只做控制端，确认？
5. **入口与命名**：Pixie 里的功能名叫什么（「远程办公」「远程桌面」？）、入口放在设置页+托盘还是侧栏工具行？数字人首页要不要露出？
6. **采集范围**：只共享指定显示器（沿用现协议 9.3 的切换），还是需要「整块虚拟桌面/单窗口」？后者协议要扩展。
7. **画质默认档**：桌面控制端默认 `high` 还是 `medium`（手机端建议 `medium`）？
8. **i18n**：zh/en/ja 三语同步交付，还是 zh 先行？

## 10. 附录：关键文件索引

**p2p-screen（只读参考）**
- 协议：`PROTOCOL.md`（9.1 剪贴板 / 9.2 画质 / 9.3 显示器 / 9.4 文件 / 9.5 剪贴板推送 / 附录 A SRP 向量 / 附录 B 凭据推导）
- 设计与结论：`DESIGN.md`（§3 架构与选型、§3.6 输入路径与防卡键、§3.7 安全表）、`REPORT.md`、`REVIEW-FIX.md`
- 页面文件表与安全策略：`src/shared/view-core.js`（`VIEW_FILES`、`VIEW_CSP`、`parseViewSearch`、`parsePastedTarget`）
- 控制端样板：`src/desktop/control.js`、`viewer-preload.js`（两个桥）、`viewer-security.js`（权限白名单与按键策略）、`pair-link.js`（地址解析）
- 宿主：`src/main/host.js`（状态机）、`input-router.js`、`filex-host.js`、`signal-server.js`、`native/injector/`（Swift）
- 云端：`cloudflare/worker.js` + `signaling/core.js` + `scripts/view-assets.js`（资产同步纪律的样板）

**Pixie 桌面**
- 第二窗口先例：`src-tauri/src/companion.rs:1014`（`WebviewWindowBuilder` + `companion.html` + `capabilities/companion.json`）
- 权限：`src-tauri/capabilities/*.json`；配置：`src-tauri/tauri.conf.json`（`csp: null`、`macOSPrivateApi`、`minimumSystemVersion 10.15`）
- 托盘：`src-tauri/src/lib.rs`（关窗隐藏到托盘）；i18n：`src/i18n/locales/{zh,en,ja}.json`

**Pixie APP**
- WebView 定制点：`src-tauri/gen/android/app/src/main/java/com/pixie/app/MainActivity.kt`
- Android 配置：`src-tauri/gen/android/app/build.gradle.kts`（minSdk 24）、`AndroidManifest.xml`（仅 INTERNET）
- 后端：`src-tauri/src/lib.rs`（34 命令；Android 用 rustls 依赖先例在 reqwest 配置里）

---

## 11. 实现状态与验证记录（2026-12-27，M2 第二轮交付）

### 11.1 已落地（ Pixie 桌面，分支 `white1or1black/pixie-remote`）

- **宿主栈（Rust 原生，`src-tauri/src/remote/`）**：LAN 信令服务器（axum，`/signal` 房间 + `/pair` 说明页 + 内嵌 `/view` 资产服务）、信令客户端、宿主会话状态机（设备接纳/顶替/保护期、配对、设备表）、SRP-6a（与 p2p-screen JS 实现逐字节互通向量）、协议校验（DcMessage/HostMessage 全集）、输入路由（顺序/合并/限流/安全释放/重试）、Swift 注入器 sidecar 桥（`--dry-run` 可测）、H.264 编码泵（openh264 软编图案 + SCK 采集位，编码放专用阻塞线程）、文件网关、剪贴板（DEV_SAFE 下禁用）、Webrtc：每设备一条 PeerConnection（H264 轨 + "input" DataChannel，QueryOnly mDNS、仅 IPv4、含 127.0.0.1 候选）。
- **控制端**：设置页「远程办公」区块（zh/en/ja）+ 托盘入口；被控端开关/配对码/二维码/设备列表/换码/暂停控制；控制端输入框粘贴 `/pair` 链接一键打开内嵌 `/view` 窗口（`remote-view` capability 白名单只给桥命令）。
- **Tauri 命令**：remote_host_start/stop/status/rotate_code/set_control/pair_info + remote_view_open。
- **e2e（Rust↔Rust，`remote/e2e.rs`）**：LAN 房间 + 宿主栈 对 自家 answerer + 手机侧 SRP，走完整协议 2 —— 票据接入 → config/offer → 真实 DTLS answer（指纹进通道绑定）→ ICE 连通 → DataChannel → hello → SRP token 配对（m2 校验）→ ping/pong → 输入路由（速率桶打爆收 rate-limited 回执）→ bye 清理。约 2.6s，280 条 lib 测试全绿，`clippy --all-targets -D warnings` 干净。

### 11.2 e2e 抓出来修掉的真 bug（协议栈，真机同样会踩）

1. `validate()` 没有 `"bye"` 分支：客户端 bye 一律被当 unknown 丢弃，宿主侧 bye 处理是死代码 → 干净断开永远不生效。
2. `srp_proof_valid` 复用写死 342 长度的 `srp_public_valid`：43 字符 m1 永远过不了 → token/code 配对必败。
3. `remote_host_start` 与 `spawn_host` 各自生成 Pairing：QR 里的令牌过得了信令票据层，但对不上 DC 层 SRP 密码。现在一份 Pairing 三处共用（`HostConfig.pairing` + `ticket_slot` 共享槽，换码后 LAN 票据同步失效）。

### 11.3 WKWebView↔webrtc-rs 同机互通：已打通（TURN 中继 + 5 个真修复）

**结论：控制端（WKWebView）↔ 宿主（webrtc-rs）全链路已验证**——票据入房 → config/offer → ICE 经免费 Jami TURN 中继连通 → DTLS → DataChannel → SRP 令牌配对 → **1920×1080 实时视频解码播放** → 合成鼠标输入走出 DataChannel（`moves:2, blocked:0`）。证据：2026-12-27 04:41 冒烟（`已配对` + video `w:1920 h:1080 ready:4, time +3.0s/3s, paused:false`，M0 上报文件逐条可查），280 条测试 + e2e 全绿，clippy `-D warnings` 干净。

排障历程（保留证据链，供后人）：
- 前期绑定包不到达是 WARP 环境所致：`.local`（WKWebView 强制 mDNS）经系统解析得 172.16.0.2（WARP 隧道口，错）；WKWebView 的 UDP 对本机 socket 单向不通，但其对公网 UDP 正常（srflx 104.28… 可得）。
- **破局：TURN 中继**（owner 已批的免费 `turn:turn.jami.net:3478`）。中继候选是公网地址，两侧到 Jami 服务器的路径都通，ICE 在 relay↔relay 上校验成功，完全绕开 WARP 的本地拦截。LAN 直连路径在关 WARP 后应同样可用（未验，见 11.4）。
- 注意：免费公共 TURN 的单次分配不保证成功（一次冒烟 webview 未产出 relay 候选、重开即好）。LAN 直连可用后此问题自然消失。
- ICE-TCP 兜底不可用是库限制：webrtc-ice 0.13 的 gatherer 里 TCP 收集是 TODO 桩（`ice_gatherer.rs:135`），`NetworkType::Tcp4` 只影响接受、不产出候选。

ICE 能连之后，同机冒烟连环抓出 **5 个真问题**（每一个都会在真实跨机场景踩到）：
1. **宿主建连超时 15s 太短**（`CONNECT_TIMEOUT_MS`）：走中继时 ICE 校验就要 12~25s，实测宿主 ICE 在 20:11:07 连上、超时在 20:11:08 触发——差 1 秒把快成功的会话掐死。放宽到 60s。
2. **页面「20 秒 DC 没开就放弃」太短**（`view_assets/view-session.js` DEFAULT_TIMEOUTS.channel）：DC 恰好在 answer 后 20.0s 打开，定时器先赢，`fail()` 会连信令一起关；宿主按协议（信令断开=会话结束）跟着收尾。放宽到 45s。
3. **payload type 绑错（最隐蔽）**：`register_default_codecs()` 在 offer 里放 4 种 H264 组合；轨道 capability 不带 fmtp，webrtc-rs 的 `codec_parameters_fuzzy_search` 按 offer 清单顺序绑到第一个（102 = 42001f）；Safari 的 answer 把 42001f 全裁掉只留 42e01f——宿主从此一直用浏览器没有解码器的 PT 发包：字节涨、帧为 0。修复：只注册一种 H264（`42e01f, packetization-mode=1`），offer/answer 两边都只剩 PT 102。SDP 对照见 `PIXIE_REMOTE_SDP_DUMP=1` 钩子落盘的双向 SDP。
4. **openh264 默认无周期 IDR**：`intra_frame_period` 默认 0 = 只有第一帧是关键帧，观看端中途加入永远等不到可解码帧（浏览器发 PLI 也没人应答）。修复：2 秒一个 IDR（`from_num_frames(30)` @15fps）。
5. （此前已记）ICE-TCP 在 webrtc-ice 0.13 未实现，见上。

配套排障工具（保留，全部 dev-only）：M0 注入脚本里加了 `local-cands`/`ice-state`/`gather-done`/`vstat`(getStats bytesReceived/framesDecoded)/`input`(页面发送计数) 上报与 RTCPeerConnection 包装；宿主侧 `PIXIE_REMOTE_SDP_DUMP=1` 把双向 SDP 落盘。区分「包没到」与「包不可解码」靠的就是 vstat 的 bytes 与 frames 两个数。

### 11.4 第二轮补齐的四块硬缺口（2026-12-27 上午，commit 3fbce28 / ae65166 / 注入器一轮）

1. **云端信令（宿主默认挂公网）**：`HostConfig.cloud_signal` 存在时宿主同时开 LAN + 云端两条信令（同一房间/凭据体系），设备 id 用 `lan:` / `cloud:` 前缀路由回各自的信令通道；30 天窗口轮换时 URL 工厂重算 host 凭据（对齐 p2p-screen `refreshCredentials` 语义）。默认云基址 `https://p2ps.1forgen.site`，serviceKey 从 `PIXIE_REMOTE_SIGNAL_KEY` 或设置页（`config.json` 的 `remote_office` blob）读；配对页/二维码默认给**公网码**（`/pair?r=&g=&k=&n=`，`g` 进信令票据、`k` 走 DC 层 SRP），LAN 码并列展示。日志一律脱敏（h/g/k → `<redacted>`），serviceKey 不进 git/docs/日志。
2. **免费 TURN 默认 + 设置可见**：`turn:turn.jami.net:3478`（公开凭据）作为代码级默认——环境变量 > 设置 > 默认的三级解析（`resolve_turn`），设置页可改可清空；中继候选缺席（免费公共 TURN 分配偶发失败）时自动重建 PeerConnection 重试一次（offer 未发，协议干净）。凭据不进日志。
3. **真采屏（capture.rs 从 40 行 Err 桩换成真 ScreenCaptureKit）**：SCShareableContent 主显 → SCContentFilter(整屏) → SCScreenshotManager 截图轮询（config 宽高即输出尺寸，SCK 负责缩放）→ BGRA 位图 → I420 → 既有 openh264 泵。权限闸 `CGPreflightScreenCaptureAccess()` 只查不弹窗：未授权 / Darwin<23 / 截图超时逐帧退回测试图案；macOS<14 由 build.rs `-weak_framework ScreenCaptureKit` 保证启动不崩。`PIXIE_REMOTE_USE_SCREEN=1/0` 强制开关（默认生产开、`DEV_SAFE=1` 关走图案）。
4. **注入器进包**：p2ps-injector Swift 源 vendor 进 `src-tauri/native/injector/`（fecfcddb，未改），`scripts/build-injector.sh`（swiftc -O）挂进 beforeDev/beforeBuildCommand，`bundle.externalBin` 落到 .app/Contents/MacOS；运行时路径解析 `PIXIE_REMOTE_INJECTOR` > 主程序同目录 sidecar > 无。生产默认真注入，`DEV_SAFE=1` 时 `--dry-run`。

### 11.5 诚实清单：已验 / 未验

已验证：
- 协议与配对全链路（Rust↔Rust e2e，含通道绑定 m2 校验）；输入路由与限流回执；LAN 信令房间/票据/候选转发；内嵌 /view 资产与 CSP 与 p2p-screen 仓库副本逐字节一致；pair→view 链接转换；
- **WKWebView 控制端 ↔ 本机 Rust 宿主全链路（经 Jami TURN 中继，LAN 与云端两种信令都真跑过）**：公开配对链接入房、SRP 令牌配对、实时 1080p 视频解码、输入出站（11.3 + 云端冒烟证据，M0 上报逐条可查）；
- **真采屏像素级验证**（`examples/sck_verify.rs`，非截图目测）：红色无边框窗开窗/移动 → 三帧像素统计，红指纹 I420 Y≈76.8/U≈86.2/V≈254.5 与理论值(76/85/255)吻合，窗口移动后旧位置还原为桌面像素、新位置出现红指纹，尺寸精确（1920×1080 点 → 960×540）；单元测试在有权限机器上跑真采集；
- **真采屏完整链路复跑**（`PIXIE_REMOTE_USE_SCREEN=1` + 云端信令冒烟，2026-12-27 06:11）：宿主日志「ScreenCaptureKit 真采屏就绪（1920x1080）」→ 公开配对页配对（已配对徽标）→ 观看端解码 vstat `in≈5.2MB pk≈4.7k fr≈294` → 截屏里观看窗口呈现桌面**无限镜像**（真实屏幕内容，测试图案不可能出现该画面），证据 `$TMPDIR/pixie-fullchain-real-capture.png`；
- **真注入最小验证**（仅鼠标位移，不点击不按键）：真 p2ps-injector（非 dry-run）moveRel +3px → 独立进程（CGEventGetLocation）读光标 1100,765→1103,765 精确 +3；回移 -3px 精确还原；进程干净退出。

未验证（环境或红线限制，逐条如实）：
- WKWebView 与宿主的**直连**（不经 TURN）路径：WARP 在跑，对 webview 的本地 UDP 是单向的（11.3 证据链）。关 WARP/加白名单后 LAN 直连应当可用——环境属共享机器，本次不动 WARP；
- 注入器对**点击/键盘/文本**的真实投递、看门狗强制释放、焦点跟踪（红线：不点辅助功能弹窗、不打字；`--dry-run` 协议桥与真 moveRel 已验）；
- 剪贴板 9.1/9.5 真实读写（系统剪贴板红线，DEV_SAFE 禁用）；
- 文件 9.4 发送方向的选择文件对话框路径（落盘/拉取的协议层已验）；
- Windows 宿主、Pixie APP（Android）端；
- 画质自动阶梯（quality 扩展只验了协议往返）；PLI/FIR 应答（现靠周期 IDR 兜底，没做按需关键帧）。

**线上页面版本偏移（注意）**：`p2ps.1forgen.site` 当前部署的 `view/view.js` 是**旧版**——其 mousemove 处理开头 `if (!pressed.size) return;`（悬停移动不发送），与本仓库 `src-tauri/view_assets/` 的新版副本（2026-12-26，悬停也发）有 ~416 行差异；`viewer.rs` 头部「与线上逐字节相同」的说法指**本仓库副本 vs p2p-screen 仓库**，对线上站点已不成立。控制端验收里鼠标移动是用合成按下（mousedown+mouseup）过的，两种页面版本都兼容；真实手机端不受影响（APP 端自己实现输入）。

### 11.6 手机 APP 画面空白：根因与修复（2026-12-27 上午第二轮，VP8 化）

**现象（主人真机，实测）**：Pixie APP v0.1.1（Android WebView 渲染 `<video>`）连 Pixie 桌面 1.1.18 宿主：连接/配对/输入/DataChannel 全部正常，**画面全空**（无帧）。同一手机连 p2p-screen（Electron/Chromium 宿主）的 dry-run Node 宿主画面正常——问题出在 Pixie Rust 宿主这一侧的媒体链路。

**排查（本机实测，headless Chrome + CDP 探针 `probe-vp8.json` 系列）**：用真实 `/view` 网页客户端（`<video>` + RTCPeerConnection）连图案模式 Rust 宿主逐项测：`video.videoWidth>0`、`readyState`、`getStats()` 的 `framesDecoded/bytesReceived/framesPerSecond`、canvas 8×8 亮度网格两帧对比。结果：

- 桌面 Chrome 连 Rust 宿主（修复前，H264-only offer）：**完全正常**（1280×720、407 帧解码、关键帧 15、~10.5fps、字节 1.2MB、网格在动）——宿主的 H.264 链路本身是通的，SDP/PT/RTP/SPS-PPS/关键帧/分片全部正确；
- 桌面 Chrome 连 Node 宿主（A/B 对照）：正常，offer 是全编解码清单（含 VP8）；
- 云端信令 + 线上 `/view` 页面连 Rust 宿主：正常（368 帧）——排除信令/页面版本因素。

**根因（从上述实测 + 源码/公开资料推断，无法在本机装 Android 实测）**：桌面 Chrome 支持 WebRTC H.264，所以 Rust 宿主 H264-only offer 一直「看起来没问题」；Android System WebView 的 WebRTC **没有可靠的 H.264 软解**（Chromium 不给 WebView 打包软解工厂，硬解工厂按设备而定、经常缺席），VP8 是它唯一稳定的基线。p2p-screen 的 Chromium 宿主 offer 里带 VP8，WebView answer 选 VP8 → 能解；Pixie 宿主 offer 只有 H264 → WebView 拿不出能匹配的编解码 → video m-line 实际失效 → 配对/输入全通但画面空。这解释了「同一部手机连 Node 宿主能看、连 Pixie 宿主全黑」。

**修复（本提交）**：宿主改发 VP8（macOS）——
- `webrtc.rs`：MediaEngine 在 H264（PT 102）之外注册 VP8（PT 96，90kHz，同 RTCP 反馈集）；宿主发送轨 capability 定为 `video/VP8`（`HOST_VIDEO_MIME`，按平台 cfg 切换，非 macOS 保持 H264）。offer 的同一条 video m-line 同时列出 H264+VP8，answer 只保留交集；实际发包编码在 bind 时按 capability 定死为 VP8，不依赖 per-peer SDP 解析。
- `vpx.rs`（新增，macOS 独占）：libvpx FFI 的 VP8 软编码器（CBR 1.5Mbps、零 lag、每 30 帧一个关键帧、realtime 档、关 alt-ref/降噪）+ 测试用软解码器；ABI 版本号逐候选探测（绑定常量随 libvpx 小版本漂移，1.15.0=36 / 1.15.2=37，不匹配会干净报错再试下一个）。
- `encoder.rs`：泵的编码器统一为 `VideoEncoder::{H264, Vp8}`——macOS 默认 VP8（建不出来才退回 H264 并告警），其他平台保持 openh264 H.264。
- `Cargo.toml`：`libvpx-native-sys = "5"`（macOS target 独占，Linux/Windows 不受影响）+ `rtp = "0.13"`（测试解包用）；release CI 的 macOS 任务加 `brew install libvpx`（链接系统库——本做法后因打包签名问题被 §11.7 的静态链接取代）。
- **回归测试（「视频帧真的从宿主发出并被客户端解码」）**：`e2e.rs::video_frames_flow_to_view_client`——宿主走生产 `create_peer`，视图端建 recvonly 收流轨，127.0.0.1 真实 ICE/DTLS 直连，泵编 60 帧写轨：断言 offer 带 VP8、收到 ≥20 个 RTP 包/字节量达标/PT=96、SSRC 在位；macOS 上再逐包解包（rtp Vp8Packet）重组 VP8 帧并用 libvpx 解码，断言 320×240、画面非空白、首末两帧不同（方块在动）。另有 `vpx.rs::vp8_encode_depacketize_decode_roundtrip`（编码→打包→解包→解码最小闭环）、`new_encoder_picks_vp8_on_macos`、`vp8_pump_encoder_emits_frames`。**288 条 lib 测试全绿（原 284 + 新 4），clippy `--tests --example view_verify -D warnings` 干净。**
- **浏览器实测复验（修复后）**：headless Chrome 连修改后宿主（图案模式）`probe-vp8.json`：`codecs: [{mime:"video/VP8", payloadType:96}]`，`framesDecoded 470 / keyFrames 16 / packetsLost 0 / 1280×720 / ~11fps`，网格两帧不同，verdict PASS——桌面端在 VP8 下同样正常。

**诚实清单（本轮）**：
- 已实测：桌面 Chrome↔修改后 Rust 宿主的 VP8 全链路（SDP 选择 PT 96 → RTP 到达 → 解码出画面且在动）；Rust↔Rust 的 RTP 流动+解包+解码（回归测试）；修复前桌面 Chrome 对 H264-only 宿主的正常解码（证明原链路无误、问题在接收端能力集）。
- 推断（未实测，Android 环境红线+时间盒限制）：「手机 WebView 无 WebRTC H.264 软解、VP8 可解」来自 Chromium 公开资料 + p2p-screen 宿主侧的行为证据（同一手机连 VP8-capable 宿主有画面）。手机侧最终确认要主人升级 APP 后实测：配对后画面应出现移动方块（图案模式）或桌面内容（真采屏）。
- 未做：per-peer 编码选择（桌面给 H264、手机给 VP8 的双 m-line 方案——需要页面 ontrack 改动，桌面现状已验证不动它更稳）；VP9/AV1；PLI/FIR 按需关键帧（维持周期 IDR 兜底）。

### 11.7 libvpx 静态链接进主程序（2026-12-27 第三轮）

**为什么改**：11.6 那轮走的是 Homebrew 动态链接。实测打包后的 Pixie.app（`otool -L`）带着 `/opt/homebrew/opt/libvpx/lib/libvpx.11.dylib`，在装了 Homebrew libvpx 的机器上 dyld 直接拒载——hardened runtime 的库校验要求同 TeamID：`code signature in '/opt/homebrew/Cellar/libvpx/1.15.2/lib/libvpx.11.dylib' not valid for use in process: ... different TeamIDs`。也就是说带 libvpx 的包发给任何用户都会启动失败；x86_64 交叉编译也链不上（brew 只给 arm64 的 .a）。结论：**libvpx 必须自带**。

**做法**（与 `build-injector.sh` 同一套路：固定版本、源码构建、产物进 gitignore 缓存目录、已有合格产物就跳过）：
- `src-tauri/scripts/build-libvpx.sh`：固定 libvpx **1.15.0**（sha256 `74360e13…365f46` 校验，官方发布桶下载，`LIBVPX_DOWNLOAD_URL` 可指镜像）；arm64 + x86_64 各自 configure/make（`--disable-vp9 --disable-examples --disable-tools --disable-docs --disable-unit-tests --enable-static --disable-shared`），`lipo` 合并 universal `libvpx.a` 放 `third_party/libvpx/lib/`（头文件在 `third_party/libvpx/include/`，均不入库）。x86_64 汇编需要 nasm（yasm 也行）——本机没有就 `brew install nasm`，脚本缺它时明确报错，不静默降级。
- 接线两处：`tauri.conf.json` 的 beforeDevCommand/beforeBuildCommand（与注入器并列）+ `src-tauri/build.rs` 兜底（绕过 tauri 直接 cargo build/test 时产物缺失自动补建；链接发生在最终 bin 链接阶段，届时产物必然已就绪——libvpx-native-sys 的 build.rs 只发链接参数、不检查文件存在，顺序安全）。
- 链接参数在仓库根 `.cargo/config.toml`（`[env]` + `relative = true`）：`VPX_LIB_DIR`/`VPX_INCLUDE_DIR`/`VPX_VERSION=1.15.0`/`VPX_STATIC=1`——有这些变量时 libvpx-native-sys 的 build.rs **完全绕开 pkg-config**，绝不碰 Homebrew；`VPX_VERSION=1.15.0` 命中 crate 预生成绑定 `vpx-ffi-1.15.0.rs`（vpx.rs 的 ABI 候选探测保留作兜底）。
- CI（release.yml macOS 任务）：`brew install libvpx` → `brew install nasm`（构建脚本要的只是汇编器）。
- 顺带修 `commands.rs::lan_ip()`：全局 VPN（WARP utun）抢默认路由时，UDP connect 源地址变成 172.16.x.x、配对二维码手机打不开。macOS 改为 getifaddrs 枚举 + 纯函数选择器 `pick_lan_ip`（虚拟口 utun/ppp/awdl/llw/bridge/lo 一律不采用；优先默认路由源地址所属物理网卡，退回第一个 UP 物理口 IPv4）；非 macOS 保持原实现。单测覆盖「默认路由在 utun、en 口有私网地址」场景。

**验证**：arm64 与 x86_64 两个 target 的二进制 `otool -L` 均无 libvpx/Homebrew 动态条目、`nm` 可见静态符号（`_vpx_codec_vp8_cx` 等 243 个 `_vpx_*`）；Homebrew 不在 PATH 时构建照常成功（pkg-config 路径已死）；`cargo test --lib` 全绿、clippy `-D warnings` 干净。系统 Homebrew 文件未动（不用改名隐藏——`.cargo/config.toml` 已让构建完全不查询 pkg-config）。

### 11.8 build-libvpx.sh 在 CI 全挂的根因：locale + trap 两个 bash 陷阱（2026-12-27 第四轮）

11.7 的方案随 1.1.19 上 CI 后，release.yml 两个 macOS target（aarch64/x86_64）全在 tauri-action 一步失败，报 `error: could not find native static library 'vpx', perhaps an -L flag is missing?`——本机怎么跑都好，CI 怎么跑都挂。用一次性诊断 workflow（匿名可读 annotations）拿到真实日志才定位，两个叠加 bug：

1. **UTF-8 locale 下 Apple bash 3.2 变量名吞全角括号**：`echo "构建 $arch（--target=…）"` 里 `$arch` 与全角「（」零字节相隔，bash 3.2 在 UTF-8 locale（GitHub runner 默认 `en_US.UTF-8`）的多字节解析会把「（」的字节并进变量名，`set -u` 直接 `line 88: arch（: unbound variable` 杀死脚本——**libvpx.a 从未产出**。本机 shell 恰好无 locale（`LC_*=C`）按字节解析，所以本地验证全是"假绿"；这验证了「干净环境复现」必须连 locale 一起对齐，只清产物目录不够。
2. **EXIT trap 覆盖失败退出码**：`trap 'rm -rf "$WORK"; rmdir "$LOCK" 2>/dev/null' EXIT` 里 rmdir 成功 → trap 的退出状态把脚本本该有的非零退出码**覆盖成 0** → tauri beforeBuildCommand 误判成功继续跑 cargo，错误被推迟到链接期，报出一个误导性的 `-L flag` 错误（真实死因在脚本内部）。

修复（`build-libvpx.sh`）：脚本头部 `export LC_ALL=C`（根除整类解析问题；configure/make/clang 只受日志语言影响）；trap 改 `rc=$?; …清理…; exit $rc`；三处 `$var` 与全角字符邻接改 ASCII 分隔（防御性，若有人日后删掉 LC_ALL=C 也不再咬）。本机以 CI 同款条件（`LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8` + 干净产物目录）实测：改前必现 line 88 报错，改后构建成功、退出码 0。

**经验**：bash 脚本里，多字节字符永远不要与 `$var` 紧邻（写在变量前、或隔空格/ASCII 标点）；EXIT trap 首行先 `rc=$?`；CI 与本机的 locale 差异属于「干净环境」的一部分。诊断手段：匿名 `::error::` annotations 承载日志片段（multiline 用 `%0A`、分块绕过每步注解上限）。


### 11.9 通用连接：公网信令默认开启（开放模式）（2026-12-27 第五轮）

此前云端信令只在配置了服务密钥（keyed 模式）时启用，生产构建没有密钥——实际上只挂 LAN。本轮改为：**无密钥也默认开云端信令（开放模式）**，配对链接在任意网络可用；同一局域网的两端仍由 ICE 自动直连（信令只交换连接信息，媒体/输入/文件点对点直传，不过信令服务器）。

**两种云端模式**（`CloudAuth`，host.rs）：

| | keyed（有服务密钥） | open（默认，无密钥） |
|---|---|---|
| 宿主凭据 h | `base64url(HMAC(key, "p2ps-host-v1:{room}:{window}"))`，按 30 天窗轮换 | **每次开被控随机生成 32 字节**（base64url 43 字符，与 LAN h 同格式），会话内固定 |
| 访客凭据 g | `base32(HMAC(key, "p2ps-guest-v1:{room}:{window}")[..10])` | `base32(HMAC(key=h字符串, "p2ps-guest-open-v1:{room}")[..10])`，无时间窗 |
| 服务端状态 | 零（凭据可离线验证） | 房间内存连接表：空房间第一个格式合法的 h 成为宿主；**宿主重连必须出示同一个 h**，换 h 视为新宿主（旧 g 随之作废） |

因为服务端规则要求 h 会话内固定，**每次开被控必须换新房间 ID + 新 h**（`remote_host_start` 一直如此，commands.rs）；`CloudSignalConfig.signal_url()` 在 open 模式下原样返回固定的 h，SignalClient 的 2 秒自动重连（signal.rs `url_fn`）天然满足「重连同 h」。

参考值（两端实现必须逐字节一致，已有单测锁定）：`h = AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8` 时，房间 `abcdefghijklmnop` → `g = 622bagmfy5ohhmfp`；房间 `zzzzzzzzzzzzzzzz` → `g = uuwuknaqlyfhwxzs`。

**生效规则**（`resolve_cloud`，commands.rs）：站点 = `PIXIE_REMOTE_CLOUD_URL` env > 设置 `cloud_url` > 默认 `https://p2ps.1forgen.site`；密钥 = `PIXIE_REMOTE_SIGNAL_KEY` env > 设置 `signal_key`，有密钥走 keyed（老行为不变）、无密钥走 open；显式关 = 设置 `cloud_enabled: false` 或 `PIXIE_REMOTE_CLOUD_URL` 显式空串（只挂 LAN）。**密钥不足 16 字符 = 配置错误：公网信令直接不开**（不再降级成 open——对设过短密钥的用户，静默降级等于把「云端从不开」变成「对站点开放」），状态栏给出原因（`short-key`，三语文案），想用开放模式就不填密钥。

**站点地址校验**（`normalize_cloud_base`，commands.rs）：解析不出合法主机的输入（`not a url`、`ftp://…`、空主机）**不进连接循环**——云端直接 `failed` + 原因键 `invalid-url`，设置输入框同步标红（前端镜像校验 `src/lib/cloudUrl.ts`，规则与 Rust 侧一致）。回环地址（`127.0.0.0/8`、`::1`、`localhost`、`*.localhost`）允许 http/ws（本地 wrangler dev 联调需要）；**回环之外一律 https**：`http://`/`ws://` 自动升级并写 warn 日志，明文凭据从此不跨公网。

**诚实状态**：云端信令状态机补了 `failed`——`code 0` 同时表示「连接失败」与「已建立后网络断开」（signal.rs 两种都返回 `Err(0)`），靠先前状态区分：从未 Welcome 过 → `failed`；在线后掉线 → `connecting`（自动重连，UI 文案如实区分）。`4003`（凭据被拒，open 模式 h 固定、重试不会变好）也归为 `failed`；`4004`（被限流，服务端明确要求放慢）同样 `failed`，文案是「连接太频繁，稍后再试」而不是「两秒后重连」；`4001`（房间被占）保持 `conflict`，文案补上「或稍等自动恢复」。UI（远程办公面板）有独立一行的「公网信令：已连接/正在连接/连不上」，连不上时提示「现在只有同一个局域网内的设备能连接」，配置类失败（`invalid-url` / `short-key`）给出专门的原因文案；LAN 链接降级为第二项并标注「仅限同一局域网」。设置里有公网连接开关（信令经过站点、媒体不过的说明 + 自建站点输入），改动下次「允许连接」生效。

**STUN/TURN 实测**（2026-12-27，本机走 WARP，RFC 5389/5766 裸包脚本 `src-tauri/scripts/turn-probe.py`）：`stun.cloudflare.com:3478` 与 `stun.l.google.com:19302` 均正常回 Binding；ICE 列表加了 cloudflare（放首位，无 VPN 时 Google 不可达）+ Google 兜底。**更正（同日晚些时候的复测）**：`turn.jami.net:3478` 的 TURN 中继**是可用的**——`ring/ring` 公开凭据下 Allocate 成功并返回中继地址（UDP：401 挑战 5.9s 内 → 成功 ~580ms，relayed 192.99.0.8:*；TCP 同端口同样成功 ~590ms；匿名请求按预期回 401）。早前「jami Allocate 静默丢弃」的结论是**探针自身的 bug**（消息头没拼上属性 body 导致服务端静默丢弃截断包；另有两处属性编码笔误），修正版脚本已进仓，用它可以复现上述数字。`openrelay.metered.ca` 复测仍然不可达（UDP/TCP 均超时）。**`?transport=tcp` 仍然不加**，但原因更正：不是服务端不支持（jami 的 TCP TURN 已实测可用），而是 webrtc-rs 0.13 的 `gather_candidates_relay`（webrtc-ice）只实现了 UDP TURN，TCP 分支在 TODO 里，配了也收不到 TCP 中继候选（源码级确认）——**中继只有 UDP，完全挡 UDP 的网络里没有中继可走**。测试开关 `PIXIE_REMOTE_ICE_RELAY_ONLY=1`（默认关）强制 ICE 只收集中继候选（等价 `iceTransportPolicy:"relay"`），用于验证中继通路；自托管者可在设置里配自己的 TURN/站点。

**信任模型（如实版）**：开放模式下 **h 本身就在信令 URL 的查询串里**，所以「信令服务器拿到 g 也不能反推 h」对站点没有意义——站点直接看得到 h，也就能自己算出 g。它因此可以：以持票访客身份进房间、**看到画面**（视频轨在 offer 里就已插入，站点打开查看页且本机给了采屏权限时，占位帧就是真实帧）。它**看不到/做不到**的：媒体与文件（点对点直传，不过信令）、**控制输入**——控制需要 SRP 配对，配对令牌 k 从不经过信令，且配对带 DTLS 通道绑定（SDP 指纹对不上则配对在 DC 层失败），6 位配对码有锁定与指数退避。站点被动可见的清单：房间号、h、电脑名、成员进出、全部 SDP（candidate 里含局域网/公网地址——这是任何 WebRTC 信令的共性）。与 keyed 模式对比：持有 `SIGNAL_KEY` 的站点同样能派生 h 与 g、同样能进房间看画面——**开放模式没有让站点变得更能干**；真正的变化是**默认把第三方站点放进了环路**（此前 LAN-only，零第三方）。缓解不变且必须继续强调：**链接只发给要连接的设备**；需要更强准入（限成员、审计）就自建 keyed 站点。`SignalClient` 的连接失败原因（HTTP 状态/DNS/TLS 类）会进日志（URL 过 sanitize，凭据在查询串里从不打印），重连循环里同一原因不重复刷屏。

**验收钩子（默认关，仅开发/验收机用）**：`PIXIE_REMOTE_PAIR_DUMP=1` 时 `remote_host_start` 把本会话配对信息（房间号 + LAN/云端链接，含 g/k）写进数据目录的 `pair-dump.json`——**权限压到 0600**，且下次启动没带这个开关时自动删除旧文件（不常驻磁盘，凭据不进日志）。配套的 Tauri capability（`src-tauri/capabilities/remote-view.json`）允许查看页加载 `http://127.0.0.1:8797/*` 与 `http://localhost:8797/*`（LAN 网关的回环地址，E2E 取证用）；该 capability 是构建期静态 ACL，查看窗口加载列表外的地址（如粘贴的 LAN IP 链接）时页面功能降级但观看/配对不受影响。
