//! 宿主会话状态机 — p2p-screen `src/main/host.js` 的 Rust 移植。
//!
//! 一条信令连接（LAN 或云端）+ 房间里每台手机一个 WebRTC PeerWorker + 一台
//! 输入路由 + 一个辅助进程（注入器）。设备状态机：joining → signaling →
//! connected → paired；容量规则、配对（SRP + DTLS 指纹绑定）、扩展
//! （剪贴板 / 画质 / 切换显示器）与 bye/超时清理都在这里。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use super::input::{spawn_router, Op, RouterEvent, RouterHandle};
use super::pairing::{ConfirmResult, ConnPairing, Pairing, StartResult};
use super::protocol::{
    self, utf8_length, DcMessage, DisplayGeom, HostMessage, ValidateOutcome, CONNECT_TIMEOUT_MS,
    MAX_CANDIDATES, MAX_DEVICES, MAX_UNPAIRED, MAX_UNPAIRED_UNTICKETED, REPLACE_PROTECT_MS,
    UNPAIRED_TIMEOUT_MS,
};
use super::signal::{SignalClient, SignalEvent};
use super::signal_core::PeerSummary;
use super::srp;
use super::webrtc as rt;
use super::webrtc::{PeerEvent, PeerWorker};
use webrtc::api::API;
use webrtc::ice_transport::ice_server::RTCIceServer;

/// 信令连接上看到的设备状态（HostStatus 里报给 UI）。
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct PeerStatus {
    pub id: String,
    pub name: String,
    pub state: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct HostStatus {
    pub running: bool,
    pub room: String,
    /// 配对码展示形式（如 `099 659`）。
    pub code_label: String,
    /// 配对令牌（二维码内容的一部分；只经 IPC 给本地 UI，不进日志）。
    pub token: String,
    /// connecting / online / conflict / stopped（LAN 信令）
    pub signal: String,
    /// 云端信令状态（"" = 未启用云端；connecting/online/conflict/failed/stopped）。
    /// failed = 连不上（从未 Welcome）或凭据被拒——UI 据此提示「只有局域网可连」。
    pub cloud: String,
    /// 云端配置无效的原因键（invalid-url / short-key，见 commands.rs
    /// CloudDecision）。Some = 云端**没有启动**（不是网络连不上），UI 按键出
    /// 三语文案告诉用户怎么改配置。
    pub cloud_reason: Option<String>,
    /// 是否允许对方控制（鼠标/键盘）。供设置页状态显示与开关用；
    /// 之前没报给 UI，pair_info 写死 true，导致「关掉后回不来」。
    pub control: bool,
    /// 画面状态（encoder 的 watch 通道）："real"（真采屏）/"pattern"（测试
    /// 图案，只可能出现在 DEV_SAFE 或非 macOS）/"no-permission"（生产缺屏幕
    /// 录制权限，跳帧 + 重查）/"unavailable"/"off"。UI 据此显示醒目的
    /// 「缺权限，去授权」状态并触发授权入口。
    pub screen: String,
    /// 可操作状态："ok" / "missing"（有辅助进程但缺「辅助功能」授权——只看
    /// 可以，操作不行，UI 给「去授权」入口）/ "not-installed"（辅助进程没找到
    /// = 安装不完整，UI 给重装提示，没有「去授权」按钮）。
    pub accessibility: String,
    pub peers: Vec<PeerStatus>,
}

/// 给 UI 的事件（mpsc）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind")]
pub enum HostEvent {
    Log { level: String, text: String },
    Paired { id: String, name: String },
    Left { id: String },
    CodeChanged { label: String },
}

#[derive(Debug, Clone)]
pub struct TurnConfig {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

/// 云端信令（与 LAN 信令并行；不互斥）。凭据都不出现在任何 URL、日志或
/// 配对链接里——派生方向是单向的（signal_core，附录 B 的语义）。
///
/// 两种模式（CloudAuth）：
/// - **Keyed**：部署了服务密钥 SIGNAL_KEY 的站点。h/g 按「密钥 + 房间 + 30 天窗」派生，
///   跨窗重连换新凭据，服务端无需保存任何东西。
/// - **Open**（默认，生产构建无密钥时的形态）：宿主每次启动随机生成 32 字节 h
///   （base64url，43 字符，格式与 LAN h 相同），本次会话内固定；g 从 h 派生
///   （`p2ps-guest-open-v1:` + 房间 id）。服务端规则：空房间第一个格式合法的
///   h 成为宿主，重连必须出示同一个 h——所以每次启动必须换新房间 id + 新 h。
#[derive(Debug, Clone)]
pub enum CloudAuth {
    Keyed { service_key: String },
    Open { host_credential: String },
}

#[derive(Debug, Clone)]
pub struct CloudSignalConfig {
    /// 站点 https 基址（如 https://p2ps.1forgen.site；配对/控制页也在这上面）。
    pub base: String,
    pub room: String,
    pub name: String,
    pub auth: CloudAuth,
}

impl CloudSignalConfig {
    /// 信令 wss 地址。Keyed：每次调用用当前时间窗重新派生 `h`（跨窗重连换新凭据）；
    /// Open：返回会话内固定的随机 h（重连必须同一个，见 CloudAuth 注释）。
    fn signal_url(&self) -> String {
        let h = match &self.auth {
            CloudAuth::Keyed { service_key } => {
                let window = super::signal_core::time_window(unix_ms());
                super::signal_core::derive_host_credential(service_key, &self.room, window)
            }
            CloudAuth::Open { host_credential } => host_credential.clone(),
        };
        format!(
            "{}/signal?r={}&role=host&h={}&v=2&name={}",
            ws_base(&self.base),
            self.room,
            h,
            urlencode_cfg(&self.name),
        )
    }

    /// 访客凭据（配对链接的 `g`；链接可公开分发）。
    pub fn guest_credential(&self) -> String {
        match &self.auth {
            CloudAuth::Keyed { service_key } => {
                let window = super::signal_core::time_window(unix_ms());
                super::signal_core::derive_guest_credential(service_key, &self.room, window)
            }
            CloudAuth::Open { host_credential } => {
                super::signal_core::derive_guest_credential_open(host_credential, &self.room)
            }
        }
    }

    /// 公网配对链接：`g` 管信令准入（持票），`k` 管 DC 配对（SRP 密码）。
    /// 查看页两种凭据都在时的行为：用 g 连信令、用 k 配对（p2p-screen 同语义）。
    pub fn pair_url(&self, token: &str) -> String {
        format!(
            "{}/pair?r={}&g={}&k={}&n={}",
            self.base.trim_end_matches('/'),
            self.room,
            self.guest_credential(),
            token,
            urlencode_cfg(&self.name),
        )
    }
}

/// https 基址 → ws 基址（p2p-screen signalUrlOf：http→ws、https→wss；路径由调用方拼）。
fn ws_base(base: &str) -> String {
    base.trim_end_matches('/').replacen("http", "ws", 1)
}

fn urlencode_cfg(s: &str) -> String {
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

#[derive(Clone)]
pub struct HostConfig {
    pub room: String,
    /// 房间凭据（LAN = 二维码里的 `h`；云端 = service key 派生，见 URL 组装方）。
    pub credential: String,
    pub name: String,
    pub control: bool,
    pub turn: Option<TurnConfig>,
    /// 已带全部查询参数的信令 URL（LAN）。
    pub signal_url: String,
    /// 云端信令（Some = 同时挂云端，公网配对链接可用）。
    pub cloud_signal: Option<CloudSignalConfig>,
    /// 云端配置无效的原因键（commands.rs CloudDecision）。Some = 云端不启动，
    /// 状态直接 failed + 原因，给 UI 展示；不进连接循环。
    pub cloud_invalid: Option<&'static str>,
    pub display: DisplayGeom,
    /// 配对码/令牌（调用方持有同一份，令 QR 链接与 SRP 密码一致——否则
    /// 信令层过的票据和 DC 层配对的密码来自两次随机，永远对不上）。
    pub pairing: Pairing,
    /// LAN 票据的共享槽位：rotate 时会话侧更新它，LAN 网关的校验闭包读它，
    /// 这样换码后旧票据失效、新票据可用。
    pub ticket_slot: Option<Arc<std::sync::RwLock<String>>>,
    /// 剪贴板扩展是否可用（验收测试要关：红线是不动系统剪贴板）。
    pub clipboard: bool,
    /// 是否接受 hello 里的 clipboardPush 请求（9.5）。
    pub clipboard_push: bool,
    /// 文件传输（9.4）是否声明可用。
    pub files: bool,
    /// 视频源用真实屏幕（SCK，本构建不可用）还是测试图案。
    pub use_screen: bool,
    /// 辅助进程（p2ps-injector）的可执行文件路径；None = 输入注入不可用（协议里回 no-accessibility）。
    pub injector_path: Option<std::path::PathBuf>,
    /// 辅助进程 --dry-run（事件构造但不投递；测试/验收用）。
    pub injector_dry_run: bool,
}

pub enum HostCmd {
    Stop,
    /// 更换配对码 / 令牌（旧的立即失效）。
    RotateSecret,
    SetControl(bool),
}

pub struct HostHandle {
    pub tx: mpsc::Sender<HostCmd>,
    pub status: watch::Receiver<HostStatus>,
    pub events: mpsc::Receiver<HostEvent>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum DeviceState {
    Joining,
    Signaling,
    Connected,
    Paired,
}

impl DeviceState {
    fn as_str(self) -> &'static str {
        match self {
            DeviceState::Joining => "joining",
            DeviceState::Signaling => "signaling",
            DeviceState::Connected => "connected",
            DeviceState::Paired => "paired",
        }
    }
}

#[derive(Clone, Debug)]
// client/proto/features 是协议形状的一部分（日志与 files 扩展门要用），先记着
#[allow(dead_code)]
struct HelloInfo {
    name: String,
    client: String,
    proto: u32,
    features: Vec<String>,
    /// hello 里的请求 + 宿主开关的交集。
    clipboard_push: bool,
    key: String,
}

struct Device {
    id: String,
    name: String,
    ticketed: bool,
    state: DeviceState,
    /// 加入房间的毫秒时刻（无票顶替的兜底顺序）。
    since_ms: u64,
    dc_open: bool,
    offered: bool,
    remote_set: bool,
    hello: Option<HelloInfo>,
    pair_conn: ConnPairing,
    /// 这条连接发过 pair-start 吗（无票顶替的 30 秒保护期判断用）。
    pair_started_at_ms: Option<u64>,
    session: String,
    attempts: u32,
    fp_host: Option<String>,
    fp_phone: Option<String>,
    sent_candidates: usize,
    recv_candidates: usize,
    peer: Option<PeerWorker>,
    connect_deadline: Option<Instant>,
    unpaired_deadline: Option<Instant>,
    clipboard_push: bool,
    clipboard_baseline: Option<String>,
}

impl Device {
    fn new(id: String, name: String, ticketed: bool, pair_conn: ConnPairing) -> Self {
        Self {
            id,
            name,
            ticketed,
            state: DeviceState::Joining,
            since_ms: unix_ms(),
            dc_open: false,
            offered: false,
            remote_set: false,
            hello: None,
            pair_conn,
            pair_started_at_ms: None,
            session: String::new(),
            attempts: 0,
            fp_host: None,
            fp_phone: None,
            sent_candidates: 0,
            recv_candidates: 0,
            peer: None,
            connect_deadline: None,
            unpaired_deadline: None,
            clipboard_push: false,
            clipboard_baseline: None,
        }
    }

    fn display_name(&self) -> String {
        let hello_name = self
            .hello
            .as_ref()
            .map(|h| h.name.clone())
            .unwrap_or_default();
        let name = if hello_name.is_empty() {
            self.name.clone()
        } else {
            hello_name
        };
        if name.is_empty() {
            format!("手机 {}", self.id.strip_prefix('p').unwrap_or(&self.id))
        } else {
            name
        }
    }

    /// hello 里声明过某个扩展吗。
    #[allow(dead_code)] // files（9.4）方向的闸门后续版本接上
    fn has_feature(&self, f: &str) -> bool {
        self.hello
            .as_ref()
            .map(|h| h.features.iter().any(|x| x == f))
            .unwrap_or(false)
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 容量裁决（协议 6 节）：返回拒绝原因；空串 = 放行。
/// E2E 证据锚点：本进程内首个到达宿主的输入事件记一条 INFO（mousemove 每秒
/// 上百条，逐条打日志会淹掉 pixie.log；只记首条）。
static FIRST_INPUT_ARRIVED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn admit_refusal(devices: &HashMap<String, Device>, ticketed: bool) -> &'static str {
    let paired = devices
        .values()
        .filter(|d| d.state == DeviceState::Paired)
        .count();
    if paired >= MAX_DEVICES {
        return "too-many-devices";
    }
    let unpaired: Vec<&Device> = devices
        .values()
        .filter(|d| d.state != DeviceState::Paired)
        .collect();
    if unpaired.len() >= MAX_UNPAIRED {
        return "too-many-devices";
    }
    if ticketed {
        return "";
    }
    let unticketed = unpaired.iter().filter(|d| !d.ticketed).count();
    if unticketed < MAX_UNPAIRED_UNTICKETED {
        return "";
    }
    "too-many-devices"
}

/// 无票的未配对连接已满时：挑一个可以被顶掉的（保护期外的最早者）。
/// 还没发过 pair-start 的用加入时刻兜底。
fn evict_unticketed_candidate(devices: &HashMap<String, Device>) -> Option<String> {
    let now_ms = unix_ms();
    let mut best: Option<(&String, u64)> = None;
    for (key, d) in devices {
        if d.ticketed || d.state == DeviceState::Paired {
            continue;
        }
        let effective = match d.pair_started_at_ms {
            Some(t) if now_ms.saturating_sub(t) < REPLACE_PROTECT_MS as u64 => continue, // 保护期内
            Some(t) => t,
            None => d.since_ms,
        };
        if best.map(|(_, t)| effective < t).unwrap_or(true) {
            best = Some((key, effective));
        }
    }
    best.map(|(k, _)| k.clone())
}

fn video_hint() -> Value {
    json!({ "maxWidth": 1920, "maxHeight": 1080, "maxFps": 30, "codec": "h264" })
}

// ---- 剪贴板代理：arboard 实例被一个独立任务独占 ----

enum ClipReq {
    Read(tokio::sync::oneshot::Sender<Option<String>>),
    Write(String, tokio::sync::oneshot::Sender<bool>),
}

fn spawn_clipboard_agent() -> mpsc::Sender<ClipReq> {
    let (tx, mut rx) = mpsc::channel::<ClipReq>(16);
    tokio::spawn(async move {
        let mut clip: Option<arboard::Clipboard> = None;
        while let Some(req) = rx.recv().await {
            match req {
                ClipReq::Read(reply) => {
                    if clip.is_none() {
                        clip = arboard::Clipboard::new().ok();
                    }
                    let text = clip.as_mut().and_then(|c| c.get_text().ok());
                    let _ = reply.send(text);
                }
                ClipReq::Write(text, reply) => {
                    if clip.is_none() {
                        clip = arboard::Clipboard::new().ok();
                    }
                    let ok = clip
                        .as_mut()
                        .map(|c| c.set_text(text.clone()).is_ok())
                        .unwrap_or(false);
                    let _ = reply.send(ok);
                }
            }
        }
    });
    tx
}

/// 每台设备的 PeerEvent 通道 → 汇入带 peer id 标签的总通道。
fn spawn_peer_forwarder(
    id: String,
    shared: mpsc::Sender<(String, PeerEvent)>,
) -> mpsc::Sender<PeerEvent> {
    let (tx, mut rx) = mpsc::channel::<PeerEvent>(256);
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if shared.send((id.clone(), ev)).await.is_err() {
                break;
            }
        }
    });
    tx
}

fn ice_servers_value(servers: &[RTCIceServer]) -> Vec<Value> {
    servers
        .iter()
        .map(|s| {
            let mut v = serde_json::json!({ "urls": s.urls });
            if !s.username.is_empty() {
                v["username"] = json!(s.username);
                v["credential"] = json!(s.credential);
            }
            v
        })
        .collect()
}

/// 设备内部 id 的来源前缀：同一房间同时挂在 LAN 与云端两条信令上，两边的
/// peer id 独立分配，会话层用 `{src}:{peer_id}` 区分（发往信令前拆掉前缀）。
pub const SRC_LAN: &str = "lan";
pub const SRC_CLOUD: &str = "cloud";

/// `lan:p_xx` → (LAN, `p_xx`)；无前缀的历史 id 视为 LAN。
fn split_device_id(id: &str) -> (&'static str, &str) {
    if let Some(rest) = id.strip_prefix(SRC_CLOUD).and_then(|r| r.strip_prefix(':')) {
        (SRC_CLOUD, rest)
    } else if let Some(rest) = id.strip_prefix(SRC_LAN).and_then(|r| r.strip_prefix(':')) {
        (SRC_LAN, rest)
    } else {
        (SRC_LAN, id)
    }
}

/// 信令断开后这条信令的新状态（纯函数，便于单测）。
/// - 4001 = 房间被占 → conflict（文案「或稍等自动恢复」）；
/// - 4004 = 被限流（服务端明确要求放慢，LAN/云端都可能）→ failed（立刻重试
///   只会更糟；文案「连接太频繁，稍后再试」；signal_loop 仍按 2s 重试，
///   Welcome 一到就回 online）；
/// - 云端 4003 = 凭据被拒（开放模式 h 会话内固定，重试不会变好）→ failed；
/// - code 0（signal.rs：本地发起/网络错误，及 connect 失败共用）只能靠先前
///   状态区分：云端在线时掉线 → connecting（用同一个 h 自动重连）；从没
///   Welcome 过又断 → failed（「连不上」，不再假装在连）；conflict/failed 保持；
/// - 其余 → connecting（自动重连）。
fn closed_state(src: &'static str, code: u16, prior_cloud: &str) -> String {
    if code == 4001 {
        "conflict".into()
    } else if code == 4004 || (src == SRC_CLOUD && code == 4003) {
        "failed".into()
    } else if src == SRC_CLOUD && code == 0 {
        match prior_cloud {
            "online" => "connecting".into(),
            "connecting" => "failed".into(),
            other => other.into(), // conflict / failed 保持不变
        }
    } else {
        "connecting".into()
    }
}

/// 控制端通知文案（协议 error 消息的 message；控制端**按 code 识别**，message
/// 只是给人看的文本）。与手机端的约定（2026-12-28 权限明确化）：下列 code 是
/// **非致命**状态提示——显示成常驻状态行、绝不断开会话、不触发重连；老对端
/// 不认识这些 code 时只会打一条日志（网页端 view-session.js 的既有行为），
/// 也不会断开。
const NOTICE_NO_SCREEN: &str =
    "电脑端缺少「屏幕录制」权限，暂时看不到屏幕画面。请在电脑端的远程办公页面点「去授权」";
/// macOS 的 unavailable 是采集问题（系统过旧 / 显示器瞬断，后者会自动重试
/// 恢复）；非 macOS 没有采集实现，是永久性的系统不支持——文案分开说清楚
/// （复核第 5 组）。
#[cfg(target_os = "macos")]
const NOTICE_SCREEN_UNAVAILABLE: &str =
    "电脑端屏幕采集不可用（系统过旧或采集失败），暂时看不到屏幕画面";
#[cfg(not(target_os = "macos"))]
const NOTICE_SCREEN_UNAVAILABLE: &str = "这台电脑的系统暂不支持共享画面";
const NOTICE_SCREEN_RESTORED: &str = "电脑端屏幕画面已恢复";
const NOTICE_NO_AX: &str = "电脑端缺少「辅助功能」权限：能看到画面，但鼠标键盘不会生效。请在电脑端的远程办公页面点「去授权」";
const NOTICE_AX_NOT_INSTALLED: &str =
    "电脑端的远程操作辅助进程缺失（程序安装不完整）：能看到画面，但鼠标键盘不会生效。请重新安装 Pixie";
const NOTICE_AX_RESTORED: &str = "电脑端已获得「辅助功能」权限，现在可以远程操作了";

/// 通知 code → 文案（纯函数，单测锁定）。
fn screen_notice_message(code: &str) -> &'static str {
    match code {
        "no-screen-permission" => NOTICE_NO_SCREEN,
        "screen-unavailable" => NOTICE_SCREEN_UNAVAILABLE,
        _ => NOTICE_SCREEN_RESTORED,
    }
}

/// 起一个宿主会话。
pub fn spawn_host(cfg: HostConfig) -> Result<HostHandle, String> {
    let api = rt::global_api()?;
    let (status_tx, status_rx) = watch::channel(HostStatus {
        running: true,
        room: cfg.room.clone(),
        signal: "connecting".into(),
        cloud: if cfg.cloud_invalid.is_some() {
            "failed".into()
        } else {
            String::new()
        },
        cloud_reason: cfg.cloud_invalid.map(String::from),
        control: cfg.control,
        ..Default::default()
    });
    let (event_tx, event_rx) = mpsc::channel(256);
    let (cmd_tx, cmd_rx) = mpsc::channel::<HostCmd>(16);

    let pairing = cfg.pairing.clone();
    let (sig_ev_tx, sig_ev_rx) = mpsc::channel(256);
    let signal =
        super::signal::spawn_signal_client(cfg.signal_url.clone(), SRC_LAN, sig_ev_tx.clone());
    let cloud = cfg.cloud_signal.as_ref().map(|c| {
        let c = c.clone();
        super::signal::spawn_signal_client_with(
            Box::new(move || c.signal_url()),
            SRC_CLOUD,
            sig_ev_tx.clone(),
        )
    });

    let (router, inject_rx, ack_tx, router_ev_rx) = spawn_router(Arc::new(unix_ms));
    let (injector, injector_ev_rx) =
        super::injector::InjectorHandle::spawn(cfg.injector_path.clone(), cfg.injector_dry_run);

    let tracks: super::encoder::TrackTable = Arc::new(Mutex::new(HashMap::new()));
    // 画面状态在泵里决策（纯函数 + 预检）：生产缺权限不再静默退图案，泵跳帧
    // 并把状态经 watch 报上来；DEV_SAFE 行为不变（测试图案）。
    // 观看端数由 sync_viewer_count 随设备状态报给泵：没人看时不截图不编码
    // （复核 P6），宿主停止时 stop + join 收净（见 shutdown）。
    let dev_safe = crate::remote::commands::dev_safe();
    let pump = super::encoder::spawn_video_pump(
        tracks.clone(),
        cfg.display.width.clamp(320, 1920),
        cfg.display.height.clamp(240, 1080),
        15,
        cfg.use_screen,
        dev_safe,
        super::encoder::PumpControl::new(),
        super::encoder::PumpHooks::default(),
    );
    let screen_rx = pump.screen;
    let pump_control = pump.control;
    let pump_thread = pump.thread;
    // 可操作状态：DEV_SAFE 的 dry-run 视为可用；生产要有辅助进程且宿主被信任。
    let accessibility = super::injector::accessibility_state(
        cfg.injector_dry_run,
        cfg.injector_path.is_some(),
        super::injector::accessibility_trusted(),
    );

    let clip_tx = if cfg.clipboard {
        Some(spawn_clipboard_agent())
    } else {
        None
    };

    let (shared_peer_tx, shared_peer_rx) = mpsc::channel::<(String, PeerEvent)>(512);

    let cloud_state = if cfg.cloud_signal.is_some() {
        "connecting".into()
    } else if cfg.cloud_invalid.is_some() {
        // 配置无效（invalid-url / short-key）：云端不进连接循环，直接 failed
        // + 原因键；LAN 照常可用。
        log::warn!(
            "[remote] 云端信令配置无效（{}），公网信令不开，只有局域网可连",
            cfg.cloud_invalid.unwrap()
        );
        "failed".into()
    } else {
        String::new()
    };
    let session = HostSession {
        cfg,
        api,
        pairing,
        signal,
        cloud,
        devices: HashMap::new(),
        router,
        inject_rx,
        ack_tx,
        router_ev_rx,
        injector,
        injector_ev_rx,
        tracks,
        status_tx,
        event_tx,
        cmd_rx,
        sig_ev_rx,
        shared_peer_tx,
        shared_peer_rx,
        clip_tx,
        clip_tick: tokio::time::interval(Duration::from_secs(1)),
        signal_state: "connecting".into(),
        cloud_state,
        screen_rx,
        screen_watch_alive: true,
        pump_control,
        pump_thread: Some(pump_thread),
        accessibility,
    };
    session.publish_status();
    tokio::spawn(session.run());
    Ok(HostHandle {
        tx: cmd_tx,
        status: status_rx,
        events: event_rx,
    })
}

struct HostSession {
    cfg: HostConfig,
    api: API,
    pairing: Pairing,
    /// LAN 信令客户端。
    signal: SignalClient,
    /// 云端信令客户端（None = 未启用云端）。
    cloud: Option<SignalClient>,
    devices: HashMap<String, Device>,
    router: RouterHandle,
    inject_rx: mpsc::Receiver<(u64, Op)>,
    ack_tx: mpsc::Sender<(u64, Result<(), String>)>,
    router_ev_rx: mpsc::Receiver<RouterEvent>,
    injector: super::injector::InjectorHandle,
    injector_ev_rx: mpsc::Receiver<super::injector::InjectorEvent>,
    tracks: super::encoder::TrackTable,
    status_tx: watch::Sender<HostStatus>,
    event_tx: mpsc::Sender<HostEvent>,
    cmd_rx: mpsc::Receiver<HostCmd>,
    sig_ev_rx: mpsc::Receiver<SignalEvent>,
    shared_peer_tx: mpsc::Sender<(String, PeerEvent)>,
    shared_peer_rx: mpsc::Receiver<(String, PeerEvent)>,
    clip_tx: Option<mpsc::Sender<ClipReq>>,
    clip_tick: tokio::time::Interval,
    /// LAN 信令状态。
    signal_state: String,
    /// 云端信令状态（"" = 未启用）。
    cloud_state: String,
    /// 画面状态（视频泵的 watch；publish_status 读、变化时广播给控制端）。
    screen_rx: tokio::sync::watch::Receiver<&'static str>,
    /// 泵退出（发送端 drop）后置 false，select 臂不再轮询（防忙转）。
    screen_watch_alive: bool,
    /// 视频泵控制面：观看端数（sync_viewer_count）与停止开关（shutdown）。
    pump_control: super::encoder::PumpControl,
    /// 泵线程句柄：shutdown 时 join，保证停了再启不会叠两条泵。
    pump_thread: Option<std::thread::JoinHandle<()>>,
    /// 可操作状态（"ok" / "missing" / "not-installed"）；辅助功能授权后由
    /// accessibility_tick 翻转（只对 "missing" 生效）。
    accessibility: &'static str,
}

impl HostSession {
    fn event(&self, ev: HostEvent) {
        let _ = self.event_tx.try_send(ev);
    }

    fn note(&self, level: &str, text: &str) {
        log::info!("[remote] {text}");
        self.event(HostEvent::Log {
            level: level.into(),
            text: text.into(),
        });
    }

    /// 观看端 = 已配对设备数，报给视频泵：0 时不截图不编码（复核 P6），
    /// 0 → 正的跳变让泵发关键帧。设备状态每处转移后都要调一次，漏了就
    /// 会出现「没人看还在截图」或「有人看没画面」。
    fn sync_viewer_count(&self) {
        let n = self
            .devices
            .values()
            .filter(|d| d.state == DeviceState::Paired)
            .count();
        self.pump_control.set_viewers(n);
    }

    fn publish_status(&self) {
        let peers = self
            .devices
            .values()
            .map(|d| PeerStatus {
                id: d.id.clone(),
                name: d.display_name(),
                state: d.state.as_str().into(),
            })
            .collect();
        let _ = self.status_tx.send(HostStatus {
            running: true,
            room: self.cfg.room.clone(),
            code_label: self.pairing.code_label(),
            token: self.pairing.token().to_string(),
            signal: self.signal_state.clone(),
            cloud: self.cloud_state.clone(),
            cloud_reason: self.cfg.cloud_invalid.map(String::from),
            control: self.cfg.control,
            screen: (*self.screen_rx.borrow()).to_string(),
            accessibility: self.accessibility.to_string(),
            peers,
        });
    }

    fn features(&self) -> Vec<String> {
        let mut out: Vec<&str> = Vec::new();
        if self.cfg.clipboard {
            out.push("clipboard");
        }
        out.push("quality");
        out.push("display");
        if self.cfg.files {
            out.push("files");
        }
        out.into_iter().map(String::from).collect()
    }

    fn video_size(&self) -> (u32, u32) {
        (
            self.cfg.display.width.clamp(320, 1920),
            self.cfg.display.height.clamp(240, 1080),
        )
    }

    fn host_description(&self) -> Value {
        let (w, h) = self.video_size();
        json!({
            "name": self.cfg.name,
            "os": std::env::consts::OS,
            "osVersion": "",
            "app": protocol::APP,
            "display": { "x": self.cfg.display.x, "y": self.cfg.display.y, "width": w, "height": h },
            "displays": [{ "x": self.cfg.display.x, "y": self.cfg.display.y, "width": w, "height": h }],
        })
    }

    fn ice_servers(&self, ticketed: bool) -> Vec<RTCIceServer> {
        // 两条 STUN 都实测可回 Binding（2026-12-27，本机走 WARP）：cloudflare 与
        // google。cloudflare 放前面——国内无 VPN 时 google 不可达，cloudflare
        // anycast 一般可达；多 STUN 只是多几条候选路径，不影响同一局域网直连。
        let mut out = vec![RTCIceServer {
            urls: vec![
                "stun:stun.cloudflare.com:3478".into(),
                "stun:stun.l.google.com:19302".into(),
            ],
            ..Default::default()
        }];
        if ticketed {
            if let Some(turn) = &self.cfg.turn {
                for url in &turn.urls {
                    out.push(RTCIceServer {
                        urls: vec![url.clone()],
                        username: turn.username.clone(),
                        credential: turn.credential.clone(),
                    });
                }
            }
        }
        out
    }

    async fn dc_send(&self, dev: &Device, msg: &HostMessage) {
        let text = match msg.encode() {
            Ok(t) => t,
            Err(e) => {
                log::warn!("[remote] 消息超长没有发送：{e}");
                return;
            }
        };
        if let Some(peer) = &dev.peer {
            if let Err(e) = peer.send_text(&text).await {
                log::debug!("[remote] 发消息到 {} 失败（通道可能未开）：{e}", dev.id);
            }
        }
    }

    async fn send_to(&self, id: &str, msg: HostMessage) {
        if let Some(dev) = self.devices.get(id) {
            self.dc_send(dev, &msg).await;
        }
    }

    /// 向一台设备发信令消息。`to` 是带来源前缀的内部设备 id；拆掉前缀后
    /// 路由到对应的信令客户端（云端设备走云端信令，其余走 LAN）。
    fn signal_send(&self, to: &str, mut msg: Value) {
        let (src, peer) = split_device_id(to);
        msg["to"] = json!(peer);
        match src {
            SRC_CLOUD => {
                if let Some(cloud) = self.cloud.clone() {
                    tokio::spawn(async move { cloud.send(msg).await });
                } else {
                    log::warn!("[remote] 云端信令未启用，丢弃一条发往 {to} 的消息");
                }
            }
            _ => {
                let signal = self.signal.clone();
                tokio::spawn(async move { signal.send(msg).await });
            }
        }
    }

    /// 画面状态变化（授权授予/收回、采集失败/恢复）：刷 UI 状态行 + 给全部
    /// 已配对设备广播一条非致命 error 通知（`screen_notice_code` 的映射）。
    async fn on_screen_state_changed(&self) {
        // select 臂里的 changed() 已更新 seen：borrow() 拿到的就是新值。
        let state = *self.screen_rx.borrow();
        self.publish_status();
        let Some(code) = super::encoder::screen_notice_code(state) else {
            return; // pattern / off：没有值得告诉控制端的变化
        };
        let message = screen_notice_message(code);
        self.note(
            "info",
            &format!("画面状态：{state}（已通知控制端：{code}）"),
        );
        for dev in self
            .devices
            .values()
            .filter(|d| d.state == DeviceState::Paired)
        {
            self.dc_send(dev, &HostMessage::error(code, message)).await;
        }
    }

    /// 辅助功能授权的恢复检查：随 clip_tick 每秒跑，只在 missing 且「有辅助
    /// 进程 + 非 dry-run」时查一次 FFI（用户在系统设置里授权后自动翻转并
    /// 广播恢复通知；缺辅助进程是配置问题，查了也不会变好，不查）。
    async fn accessibility_tick(&mut self) {
        if self.accessibility != "missing"
            || self.cfg.injector_dry_run
            || self.cfg.injector_path.is_none()
        {
            return;
        }
        if super::injector::accessibility_trusted() {
            self.accessibility = "ok";
            self.note("info", "辅助功能权限已授予：远程操作可用");
            self.publish_status();
            for dev in self
                .devices
                .values()
                .filter(|d| d.state == DeviceState::Paired)
            {
                self.dc_send(
                    dev,
                    &HostMessage::error("accessibility-restored", NOTICE_AX_RESTORED),
                )
                .await;
            }
        }
    }

    async fn run(mut self) {
        self.note(
            "info",
            &format!("远程办公宿主已启动（房间 {}，等待连接）", self.cfg.room),
        );

        loop {
            let next_deadline = self.next_deadline();
            let timer = async {
                match next_deadline {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = timer => self.check_deadlines().await,
                cmd = self.cmd_rx.recv() => match cmd {
                    None | Some(HostCmd::Stop) => break,
                    Some(HostCmd::RotateSecret) => {
                        self.pairing.reset();
                        if let Some(slot) = &self.cfg.ticket_slot {
                            let t = super::signal_core::ticket_for(self.pairing.token());
                            if let Ok(mut w) = slot.write() {
                                *w = t;
                            }
                        }
                        self.note("info", "配对码与令牌已更换，旧的立即失效");
                        self.event(HostEvent::CodeChanged { label: self.pairing.code_label() });
                        self.publish_status();
                    }
                    Some(HostCmd::SetControl(on)) => {
                        self.cfg.control = on;
                        self.router.set_control(on).await;
                        self.note("info", &format!("远程控制已{}", if on { "开启" } else { "暂停" }));
                        self.publish_status();
                        self.broadcast_host_state().await;
                    }
                },
                ev = self.sig_ev_rx.recv() => {
                    let Some(ev) = ev else { break };
                    self.on_signal_event(ev).await;
                }
                pev = self.shared_peer_rx.recv() => {
                    let Some((id, pev)) = pev else { break };
                    self.on_peer_event(&id, pev).await;
                }
                iop = self.inject_rx.recv() => {
                    let Some((task_id, op)) = iop else { break };
                    self.injector.execute(task_id, op).await;
                }
                iev = self.injector_ev_rx.recv() => {
                    let Some(iev) = iev else { break };
                    self.on_injector_event(iev).await;
                }
                rev = self.router_ev_rx.recv() => {
                    let Some(rev) = rev else { break };
                    if let RouterEvent::InjectError { error, .. } = &rev {
                        log::warn!("[remote] 注入出错：{error}");
                    }
                }
                _ = self.clip_tick.tick() => {
                    self.clipboard_tick().await;
                    self.accessibility_tick().await;
                }
                // 画面状态变化（权限授予/收回、采集失败/恢复）：UI 状态行 +
                // 已配对设备的常驻提示跟着变，绝不只是画面冻住。
                scr = async {
                    if self.screen_watch_alive {
                        self.screen_rx.changed().await.is_ok()
                    } else {
                        std::future::pending::<bool>().await
                    }
                } => {
                    if scr {
                        self.on_screen_state_changed().await;
                    } else {
                        self.screen_watch_alive = false; // 泵已退出，不再轮询
                    }
                }
            }
        }
        self.shutdown().await;
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.devices
            .values()
            .filter_map(|d| d.connect_deadline.or(d.unpaired_deadline))
            .min()
    }

    async fn check_deadlines(&mut self) {
        let now = Instant::now();
        let expired: Vec<(String, &'static str)> = self
            .devices
            .iter()
            .filter_map(|(id, d)| {
                if d.connect_deadline.map(|t| t <= now).unwrap_or(false) {
                    Some((id.clone(), "ice-failed"))
                } else if d.unpaired_deadline.map(|t| t <= now).unwrap_or(false) {
                    Some((id.clone(), "unpaired-timeout"))
                } else {
                    None
                }
            })
            .collect();
        for (id, reason) in expired {
            let name = self
                .devices
                .get(&id)
                .map(|d| d.display_name())
                .unwrap_or_default();
            let what = if reason == "ice-failed" {
                "建连超时"
            } else {
                "配对超时"
            };
            self.note("device", &format!("{name} {what}（{reason}）"));
            self.end_device(&id, reason).await;
        }
    }

    async fn on_signal_event(&mut self, ev: SignalEvent) {
        match ev {
            SignalEvent::Welcome { src, peers, .. } => {
                let label = if src == SRC_CLOUD {
                    self.cloud_state = "online".into();
                    "云端信令已连接"
                } else {
                    self.signal_state = "online".into();
                    "局域网信令已连接"
                };
                self.note("signal", label);
                for peer in peers {
                    if peer.id != super::signal_core::HOST_ID {
                        let mut p = peer;
                        p.id = format!("{src}:{}", p.id);
                        self.add_device(p).await;
                    }
                }
                self.publish_status();
            }
            SignalEvent::Joined { src, mut peer } => {
                peer.id = format!("{src}:{}", peer.id);
                self.add_device(peer).await;
            }
            SignalEvent::Left { src, id } => {
                let id = format!("{src}:{id}");
                if self.devices.contains_key(&id) {
                    self.end_device(&id, "").await;
                }
            }
            SignalEvent::Message { src, from, msg } => {
                let from = format!("{src}:{from}");
                self.on_signal_message(&from, msg).await;
            }
            SignalEvent::ServerError { src, code, message } => {
                let where_ = if src == SRC_CLOUD {
                    "云端信令"
                } else {
                    "信令"
                };
                self.note("signal", &format!("{where_}错误：{code} {message}"));
            }
            SignalEvent::Closed { src, code } => {
                // 只断这条信令上的设备：另一条（LAN 或云端）不受影响。
                // 状态映射在 closed_state（纯函数，有单测）。
                let prior_cloud = self.cloud_state.clone();
                let state = closed_state(src, code, &prior_cloud);
                let (where_, is_cloud) = if src == SRC_CLOUD {
                    ("云端信令", true)
                } else {
                    ("信令", false)
                };
                if is_cloud {
                    self.cloud_state = state;
                } else {
                    self.signal_state = state;
                }
                if code == 4001 {
                    self.note(
                        "signal",
                        &format!(
                            "{where_}：宿主位置被占用（另一个宿主在同一个房间），或稍等自动恢复"
                        ),
                    );
                } else if code == 4003 {
                    self.note(
                        "signal",
                        &format!("{where_}：凭据被拒（code 4003），两秒后重试"),
                    );
                } else if code == 4004 {
                    self.note(
                        "signal",
                        &format!("{where_}：连接太频繁（code 4004），稍后再试"),
                    );
                } else if code != 0 {
                    self.note(
                        "signal",
                        &format!("{where_}断开（code {code}），两秒后重连"),
                    );
                }
                let prefix = format!("{src}:");
                let ids: Vec<String> = self
                    .devices
                    .keys()
                    .filter(|k| k.starts_with(&prefix))
                    .cloned()
                    .collect();
                for id in ids {
                    self.end_device(&id, "").await;
                }
                self.publish_status();
            }
        }
    }

    async fn on_signal_message(&mut self, from: &str, msg: Value) {
        let id = from.to_string();
        match msg.get("type").and_then(Value::as_str) {
            Some("answer") => {
                let Some(dev) = self.devices.get_mut(&id) else {
                    return;
                };
                let sdp = msg.get("sdp").and_then(Value::as_str).map(String::from);
                if dev.remote_set || !dev.offered || sdp.is_none() {
                    return; // v2 每个会话只有一次 answer
                }
                let sdp = sdp.unwrap_or_default();
                dev.remote_set = true;
                dev.fp_phone = protocol::dtls_fingerprint(&sdp);
                if std::env::var("PIXIE_REMOTE_SDP_DUMP").is_ok() {
                    // 排障钩子：把双方 SDP 落盘，便于对照协商参数（不进日志，避免超长）。
                    let _ =
                        std::fs::write(std::env::temp_dir().join("pixie-remote-answer.sdp"), &sdp);
                }
                let peer = dev.peer.clone();
                if let Some(mut peer) = peer {
                    if let Err(e) = peer.set_answer(sdp).await {
                        log::warn!("[remote] 应用 answer 失败：{e}");
                    }
                }
            }
            Some("candidate") => {
                let Some(dev) = self.devices.get_mut(&id) else {
                    return;
                };
                if dev.recv_candidates >= MAX_CANDIDATES || !protocol::valid_candidate(&msg) {
                    return;
                }
                dev.recv_candidates += 1;
                let cand = msg
                    .get("candidate")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mid = msg.get("sdpMid").and_then(Value::as_str).map(String::from);
                let mline = msg
                    .get("sdpMLineIndex")
                    .and_then(Value::as_u64)
                    .map(|v| v as u16);
                let peer = dev.peer.clone();
                if let Some(mut peer) = peer {
                    if let Err(e) = peer.add_remote_candidate(cand, mid, mline).await {
                        log::debug!("[remote] 添加候选失败：{e}");
                    }
                }
            }
            Some("bye") => {
                let reason = msg.get("reason").and_then(Value::as_str).unwrap_or("bye");
                let dev = self.devices.get(&id);
                let trusted = dev
                    .map(|d| {
                        d.state == DeviceState::Paired
                            || reason == "user-disconnect"
                            || reason == "auth-failed"
                    })
                    .unwrap_or(false);
                let shown = if trusted {
                    let clean = protocol::clean_label(reason, 64);
                    if clean.is_empty() {
                        "bye".to_string()
                    } else {
                        clean
                    }
                } else {
                    String::new()
                };
                let cause = if shown.is_empty() {
                    "手机断开".to_string()
                } else {
                    format!("手机断开（{shown}）")
                };
                self.note("device", &cause);
                self.end_device(&id, "").await;
            }
            _ => {}
        }
    }

    async fn add_device(&mut self, peer: PeerSummary) {
        let id = peer.id.clone();
        if self.devices.contains_key(&id) {
            return;
        }
        let ticketed = peer.ticket;
        // 容量规则（协议 6 节）：新设备此时不在列表里，先裁决，必要时顶掉一个旧的
        let mut refusal = admit_refusal(&self.devices, ticketed);
        if !refusal.is_empty() && !ticketed {
            if let Some(victim) = evict_unticketed_candidate(&self.devices) {
                let name = self
                    .devices
                    .get(&victim)
                    .map(|d| d.display_name())
                    .unwrap_or_default();
                self.note("device", &format!("{name} 被后来的连接取代（无票的未配对连接最多 {MAX_UNPAIRED_UNTICKETED} 个）"));
                self.end_device(&victim, "replaced").await;
                refusal = admit_refusal(&self.devices, ticketed);
            }
        }
        if !refusal.is_empty() {
            let name = if peer.name.is_empty() {
                id.clone()
            } else {
                peer.name.clone()
            };
            self.note(
                "pair",
                &format!("已接入的设备已满，拒绝 {name}（{refusal}）"),
            );
            self.signal_send(&id, json!({ "type": "bye", "reason": refusal }));
            return;
        }

        let pair_conn = self.pairing.new_connection();
        // 每台设备一个 PeerEvent 通道，由转发任务打上 id 标签汇入共享通道
        let evs = spawn_peer_forwarder(id.clone(), self.shared_peer_tx.clone());
        // 建 PeerConnection（STUN 恒给；TURN 只给持票连接）
        let ice = self.ice_servers(ticketed);
        match rt::create_peer(&self.api, ice.clone(), evs).await {
            Ok(mut worker) => {
                let mut track = worker.video();
                let mut dev = Device::new(id.clone(), peer.name.clone(), ticketed, pair_conn);
                // 先建 offer（拿到指纹后再登记连接超时）
                let mut offer_result = worker.make_offer().await;
                // 免费公共 TURN 偶发分配失败：收集完成却没有 relay 候选。此时
                // offer 还没发出去，重建一次 PeerConnection（= 重开一次分配）
                // 不违反协议 v2 的一次 offer 约束。只重试一次；仍失败就继续
                //（srflx/host 直连路径仍在，有票连接只是少了 relay 兜底）。
                if offer_result.is_ok()
                    && ice
                        .iter()
                        .any(|s| s.urls.iter().any(|u| u.starts_with("turn")))
                    && !worker.has_relay_after_gather(3000).await
                {
                    self.note(
                        "device",
                        "TURN 中继候选缺席（分配可能失败），重建连接重试一次",
                    );
                    worker.close().await;
                    let evs = spawn_peer_forwarder(id.clone(), self.shared_peer_tx.clone());
                    match rt::create_peer(&self.api, ice.clone(), evs).await {
                        Ok(mut w2) => {
                            offer_result = w2.make_offer().await;
                            track = w2.video();
                            worker = w2;
                        }
                        Err(e) => {
                            log::warn!("[remote] TURN 重试重建失败：{e}");
                        }
                    }
                }
                match offer_result {
                    Ok(sdp) => {
                        if std::env::var("PIXIE_REMOTE_SDP_DUMP").is_ok() {
                            // 排障钩子：宿主 offer 落盘，便于对照协商参数。
                            let _ = std::fs::write(
                                std::env::temp_dir().join("pixie-remote-offer.sdp"),
                                &sdp,
                            );
                        }
                        dev.offered = true;
                        dev.state = DeviceState::Signaling;
                        dev.fp_host = protocol::dtls_fingerprint(&sdp);
                        dev.peer = Some(worker);
                        dev.connect_deadline =
                            Some(Instant::now() + Duration::from_millis(CONNECT_TIMEOUT_MS));
                        dev.since_ms = unix_ms();
                        self.devices.insert(id.clone(), dev);
                        self.sync_viewer_count(); // 若此前已配对，重连即退出观看
                        if let Ok(mut t) = self.tracks.lock() {
                            t.insert(id.clone(), track); // 配对前也给占位画面
                        }
                        // config 一定在 offer 之前（同一个 WebSocket，顺序有保证）
                        self.signal_send(
                            &id,
                            json!({
                                "type": "config",
                                "iceServers": ice_servers_value(&ice),
                                "video": video_hint(),
                            }),
                        );
                        self.signal_send(&id, json!({ "type": "offer", "sdp": sdp }));
                        self.note(
                            "device",
                            &format!(
                                "{} 通过信令接入{}",
                                self.devices
                                    .get(&id)
                                    .map(|d| d.display_name())
                                    .unwrap_or_else(|| id.clone()),
                                if ticketed {
                                    ""
                                } else {
                                    "（没有带票据）"
                                },
                            ),
                        );
                        self.publish_status();
                    }
                    Err(e) => {
                        log::warn!("[remote] 创建 offer 失败：{e}");
                        self.signal_send(&id, json!({ "type": "bye", "reason": "ice-failed" }));
                    }
                }
            }
            Err(e) => {
                log::warn!("[remote] 创建 PeerConnection 失败：{e}");
                self.signal_send(&id, json!({ "type": "bye", "reason": "ice-failed" }));
            }
        }
    }

    async fn on_peer_event(&mut self, id: &str, ev: PeerEvent) {
        match ev {
            PeerEvent::Candidate {
                candidate,
                sdp_mid,
                sdp_mline_index,
            } => {
                let Some(dev) = self.devices.get_mut(id) else {
                    return;
                };
                if dev.sent_candidates >= MAX_CANDIDATES {
                    return;
                }
                let cand = json!({ "candidate": candidate, "sdpMid": sdp_mid, "sdpMLineIndex": sdp_mline_index });
                if !protocol::valid_candidate(&cand) {
                    return;
                }
                dev.sent_candidates += 1;
                self.signal_send(
                    id,
                    json!({
                        "type": "candidate", "candidate": candidate,
                        "sdpMid": sdp_mid, "sdpMLineIndex": sdp_mline_index,
                    }),
                );
            }
            PeerEvent::DcOpen => {
                let name = {
                    let Some(dev) = self.devices.get_mut(id) else {
                        return;
                    };
                    dev.dc_open = true;
                    dev.state = DeviceState::Connected;
                    dev.connect_deadline = None;
                    dev.unpaired_deadline =
                        Some(Instant::now() + Duration::from_millis(UNPAIRED_TIMEOUT_MS));
                    dev.display_name()
                };
                self.sync_viewer_count(); // 防御：状态变了就报，避免漏计
                self.note("device", &format!("{name} 的数据通道已打开，等待配对"));
                self.publish_status();
            }
            PeerEvent::DcMessage { text } => self.on_dc_message(id, text).await,
            PeerEvent::ConnectionState { state } => {
                if state == "failed" {
                    let name = self
                        .devices
                        .get(id)
                        .map(|d| d.display_name())
                        .unwrap_or_default();
                    self.note(
                        "device",
                        &format!("{name} 连接失败：NAT 穿透没有成功（ICE failed）"),
                    );
                    self.end_device(id, "ice-failed").await;
                }
            }
            PeerEvent::Closed => {
                if self.devices.contains_key(id) {
                    self.end_device(id, "").await;
                }
            }
            PeerEvent::Offer { .. } => {} // 宿主是 offer 方
        }
    }

    async fn on_dc_message(&mut self, id: &str, text: String) {
        if utf8_length(&text) > protocol::MAX_DC_BYTES {
            return; // 超长整条忽略（协议 5 节）
        }
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        if !v.is_object() {
            return;
        }
        let msg = match protocol::validate(&v) {
            ValidateOutcome::Known(m) => m,
            ValidateOutcome::Unknown => {
                if self
                    .devices
                    .get(id)
                    .map(|d| d.state == DeviceState::Paired)
                    .unwrap_or(false)
                {
                    self.send_to(
                        id,
                        HostMessage::error("unsupported", "unknown message type"),
                    )
                    .await;
                }
                return;
            }
            ValidateOutcome::Err { code, message } => {
                self.send_to(id, HostMessage::error(code, &message)).await;
                return;
            }
            ValidateOutcome::UnsupportedVersion => {
                self.send_to(
                    id,
                    HostMessage::error("unsupported-version", "please upgrade the client"),
                )
                .await;
                self.note("device", "对方的协议版本过低（proto < 2），请升级客户端");
                self.end_device(id, "unsupported-version").await;
                return;
            }
        };

        let paired = self
            .devices
            .get(id)
            .map(|d| d.state == DeviceState::Paired)
            .unwrap_or(false);
        if !paired {
            // 配对完成之前只处理 hello / pair-start / pair-confirm / bye（不回 ping）
            match &msg {
                DcMessage::Hello { .. } => self.handle_hello(id, &msg).await,
                DcMessage::PairStart { .. } => self.handle_pair_start(id, &msg).await,
                DcMessage::PairConfirm { .. } => self.handle_pair_confirm(id, &msg).await,
                DcMessage::Bye { .. } => self.end_device(id, "").await,
                _ => {}
            }
            return;
        }

        match msg {
            DcMessage::Ping { ts } => {
                self.router.touch(id).await;
                self.send_to(id, HostMessage::Pong { ts }).await;
            }
            DcMessage::Hello { .. } => self.handle_hello(id, &msg).await,
            DcMessage::PairStart { .. } | DcMessage::PairConfirm { .. } => {
                // 已经配对的连接上又发配对消息：忽略
            }
            DcMessage::Bye { reason } => {
                let clean = protocol::clean_label(&reason, 64);
                self.note(
                    "device",
                    &format!(
                        "手机断开（{}）",
                        if clean.is_empty() { "bye" } else { &clean }
                    ),
                );
                self.end_device(id, "").await;
            }
            DcMessage::Clipboard { text } => self.handle_clipboard(id, text).await,
            DcMessage::ClipboardSync { on } => self.handle_clipboard_sync(id, on).await,
            DcMessage::Quality { level } => self.handle_quality(id, level).await,
            DcMessage::SetDisplay { index } => self.handle_set_display(id, index).await,
            DcMessage::Release => {} // 协议里 Release 是输入消息的一种形状；路由只认上面那些
            DcMessage::Move { .. }
            | DcMessage::MoveRel { .. }
            | DcMessage::Button { .. }
            | DcMessage::Wheel { .. }
            | DcMessage::Key { .. }
            | DcMessage::Text { .. }
            | DcMessage::Modifier { .. } => {
                if !FIRST_INPUT_ARRIVED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // 误导日志修正（2026-12-28）：只有 DEV_SAFE（注入真的走
                    // dry-run）才带那句说明；生产是真实投递，之前无论什么模式
                    // 都写「DEV_SAFE 下注入为 dry-run」，排障时误导。
                    let mode = if self.cfg.injector_dry_run {
                        "；DEV_SAFE 下注入为 dry-run"
                    } else {
                        ""
                    };
                    log::info!(
                        "[remote] 首个输入事件已到达宿主（{}{}）",
                        match &msg {
                            DcMessage::Button { .. } => "button",
                            DcMessage::Key { .. } => "key",
                            DcMessage::Wheel { .. } => "wheel",
                            _ => "move",
                        },
                        mode
                    );
                }
                for reply in self.router.handle(id, msg).await {
                    self.send_to(id, reply).await;
                }
            }
        }
    }

    async fn handle_hello(&mut self, id: &str, msg: &DcMessage) {
        let DcMessage::Hello {
            name,
            client,
            proto,
            features,
            clipboard_push,
        } = msg
        else {
            return;
        };
        let key = format!("{name}|{client}|{proto}|{features:?}");
        let wants_push = *clipboard_push && self.cfg.clipboard_push && self.cfg.clipboard;
        let (_changed, first, shown) = {
            let Some(dev) = self.devices.get_mut(id) else {
                return;
            };
            if dev.hello.as_ref().map(|h| h.key == key).unwrap_or(false) {
                return; // 内容没有变
            }
            let first = dev.hello.is_none();
            dev.hello = Some(HelloInfo {
                name: name.clone(),
                client: client.clone(),
                proto: *proto,
                features: features.clone(),
                clipboard_push: wants_push,
                key,
            });
            if wants_push {
                dev.clipboard_push = true;
            }
            (true, first, dev.display_name())
        };
        if first {
            self.note(
                "device",
                &format!("{shown} 上线（{client}，proto {proto}）"),
            );
        }
        if *proto > protocol::PROTOCOL {
            self.note(
                "device",
                &format!("{shown} 的协议版本（proto {proto}）比电脑端新，请升级电脑上的 Pixie"),
            );
        }
        if wants_push {
            let baseline = self.clipboard_read().await;
            if let Some(dev) = self.devices.get_mut(id) {
                dev.clipboard_baseline = baseline;
            }
            if first {
                self.note("clipboard", &format!("{shown} 请求同步电脑剪贴板：这条会话期间的变化会推给它（会话前已有的内容不推）"));
            }
        }
        self.publish_status();
    }

    async fn handle_pair_start(&mut self, id: &str, msg: &DcMessage) {
        let DcMessage::PairStart { method, a } = msg else {
            return;
        };
        let paired_count = self
            .devices
            .values()
            .filter(|d| d.state == DeviceState::Paired)
            .count();
        if paired_count >= MAX_DEVICES {
            self.note("pair", "配对被拒绝：设备数已达上限");
            self.end_device(id, "too-many-devices").await;
            return;
        }
        let result = {
            let Some(dev) = self.devices.get_mut(id) else {
                return;
            };
            dev.pair_started_at_ms = Some(unix_ms());
            self.pairing.start(&mut dev.pair_conn, method, a)
        };
        match result {
            StartResult::Srp { method, salt, b } => {
                let has_fp = self
                    .devices
                    .get(id)
                    .and_then(|d| d.fp_host.clone())
                    .is_some();
                if !has_fp {
                    self.send_to(
                        id,
                        HostMessage::error(
                            "bad-request",
                            "cannot pair: no single consistent DTLS fingerprint in the offer",
                        ),
                    )
                    .await;
                    return;
                }
                self.send_to(
                    id,
                    HostMessage::PairSrp {
                        method: method.to_string(),
                        salt,
                        b,
                    },
                )
                .await;
            }
            StartResult::Failed {
                reason,
                attempts_left,
                bye,
            } => {
                self.pair_failed(id, reason, attempts_left, bye).await;
            }
            StartResult::BadRequest { message } => {
                self.send_to(id, HostMessage::error("bad-request", &message))
                    .await;
            }
        }
    }

    async fn handle_pair_confirm(&mut self, id: &str, msg: &DcMessage) {
        let DcMessage::PairConfirm { m1 } = msg else {
            return;
        };
        let binding = {
            let Some(dev) = self.devices.get_mut(id) else {
                return;
            };
            if dev.fp_host.is_none() || dev.fp_phone.is_none() {
                let whose = if dev.fp_host.is_some() {
                    "手机的 answer 里"
                } else {
                    "自己的 offer 里"
                };
                let err_text = if dev.fp_host.is_some() {
                    "cannot pair: the answer has no single consistent DTLS fingerprint"
                } else {
                    "cannot pair: no single consistent DTLS fingerprint in the offer"
                };
                self.note(
                    "pair",
                    &format!("配对被拒绝：{whose}没有一致的 DTLS 指纹，这条连接不能用来配对"),
                );
                // note 里没有 send —— 在这个块里先发错误消息
                self.send_to(id, HostMessage::error("bad-request", err_text))
                    .await;
                return;
            }
            srp::channel_binding(
                dev.fp_host.as_deref().unwrap_or(""),
                dev.fp_phone.as_deref().unwrap_or(""),
            )
        };
        let result = {
            let Some(dev) = self.devices.get_mut(id) else {
                return;
            };
            self.pairing.confirm(&mut dev.pair_conn, m1, &binding)
        };
        match result {
            ConfirmResult::Ignored => {}
            ConfirmResult::BadRequest { message } => {
                self.send_to(id, HostMessage::error("bad-request", &message))
                    .await;
            }
            ConfirmResult::Failed {
                reason,
                attempts_left,
                bye,
            } => {
                self.pair_failed(id, reason, attempts_left, bye).await;
            }
            ConfirmResult::Paired {
                method,
                m2,
                session,
            } => {
                let (name, peer, attempts) = {
                    let Some(dev) = self.devices.get_mut(id) else {
                        return;
                    };
                    dev.state = DeviceState::Paired;
                    dev.session = session.clone();
                    dev.unpaired_deadline = None;
                    let wants_push = dev
                        .hello
                        .as_ref()
                        .map(|h| h.clipboard_push)
                        .unwrap_or(false);
                    if wants_push && !dev.clipboard_push {
                        dev.clipboard_push = true;
                        dev.clipboard_baseline = None; // 配对成功那一刻重取基线
                    }
                    (dev.display_name(), dev.peer.clone(), dev.attempts)
                };
                self.sync_viewer_count(); // 新观看端接入（0 → 正的那拍泵发关键帧）
                let features = self.features();
                let control = self.cfg.control;
                let host = self.host_description();
                self.router.attach(id).await;
                if let Some(peer) = &peer {
                    if let Ok(mut t) = self.tracks.lock() {
                        t.insert(id.to_string(), peer.video());
                    }
                }
                let refresh_baseline = self
                    .devices
                    .get(id)
                    .map(|d| d.clipboard_push)
                    .unwrap_or(false);
                if refresh_baseline {
                    let baseline = self.clipboard_read().await;
                    if let Some(dev) = self.devices.get_mut(id) {
                        dev.clipboard_baseline = baseline;
                    }
                }
                self.send_to(
                    id,
                    HostMessage::Paired {
                        proto: protocol::PROTOCOL,
                        m2,
                        session,
                        control,
                        features,
                        host,
                    },
                )
                .await;
                if !control {
                    self.send_to(id, HostMessage::HostState {
                        state: json!({ "control": false, "reason": "用户在电脑上暂停了远程控制", "quality": "auto" }),
                    }).await;
                }
                // 权限状态一次性同步给新设备（error 消息、非致命 code；老对端
                // 按未知 code 打日志忽略，不会断开）。后续画面状态变化由
                // on_screen_state_changed 广播，辅助功能授权由 accessibility_tick
                // 广播恢复。
                let screen_now = *self.screen_rx.borrow();
                if let Some(code) = super::encoder::screen_notice_code(screen_now) {
                    if code != "screen-restored" {
                        self.send_to(id, HostMessage::error(code, screen_notice_message(code)))
                            .await;
                    }
                }
                if self.accessibility != "ok" {
                    // 授权问题（可引导去授权）和安装问题（去授权没有意义）
                    // 文案分开（复核第 5 组）；wire code 相同，手机端按
                    // message 展示。
                    let msg = if self.accessibility == "not-installed" {
                        NOTICE_AX_NOT_INSTALLED
                    } else {
                        NOTICE_NO_AX
                    };
                    self.send_to(id, HostMessage::error("no-accessibility", msg))
                        .await;
                }
                let tail = if attempts > 0 {
                    format!("（之前失败 {attempts} 次）")
                } else {
                    String::new()
                };
                self.note(
                    "pair",
                    &format!(
                        "{name} 用{}配对成功{tail}",
                        if method == "code" {
                            "配对码"
                        } else {
                            "配对令牌"
                        },
                    ),
                );
                self.event(HostEvent::Paired {
                    id: id.to_string(),
                    name,
                });
                self.publish_status();
            }
        }
    }

    async fn pair_failed(
        &mut self,
        id: &str,
        reason: &'static str,
        attempts_left: u32,
        bye: Option<&'static str>,
    ) {
        if reason == "bad-code" || reason == "bad-token" {
            if let Some(dev) = self.devices.get_mut(id) {
                dev.attempts += 1;
            }
        }
        self.send_to(
            id,
            HostMessage::PairFailed {
                reason: reason.to_string(),
                attempts_left: Some(attempts_left),
            },
        )
        .await;
        self.note(
            "pair",
            &format!("配对失败：{reason}（这条连接还剩 {attempts_left} 次）"),
        );
        if let Some(bye) = bye {
            self.end_device(id, bye).await;
        }
    }

    async fn handle_clipboard(&mut self, id: &str, text: String) {
        if !self.cfg.clipboard {
            return;
        }
        // 防回环：这段文字正是正在推送的内容（还没被新变化取代）→ 不写本机
        let echo = self
            .devices
            .get(id)
            .map(|d| d.clipboard_push && d.clipboard_baseline.as_deref() == Some(text.as_str()))
            .unwrap_or(false);
        if echo {
            return;
        }
        let chars = text.chars().count();
        let name = self
            .devices
            .get(id)
            .map(|d| d.display_name())
            .unwrap_or_default();
        self.clipboard_write(text).await;
        self.note(
            "clipboard",
            &format!("{name} 同步了一段剪贴板文字（{chars} 个字符）"),
        );
    }

    async fn handle_clipboard_sync(&mut self, id: &str, on: bool) {
        // 只有 hello 里请求过的客户端可以开关（9.5）
        let allowed = self
            .devices
            .get(id)
            .map(|d| d.hello.as_ref().map(|h| h.clipboard_push).unwrap_or(false))
            .unwrap_or(false);
        if !allowed {
            return;
        }
        let name = self
            .devices
            .get(id)
            .map(|d| d.display_name())
            .unwrap_or_default();
        if on {
            let already = self
                .devices
                .get(id)
                .map(|d| d.clipboard_push)
                .unwrap_or(false);
            if !already {
                if let Some(dev) = self.devices.get_mut(id) {
                    dev.clipboard_push = true;
                }
                self.note(
                    "clipboard",
                    &format!("{name} 打开了电脑剪贴板同步：这条会话期间电脑剪贴板的变化会推给它"),
                );
            }
        } else {
            let was = self
                .devices
                .get(id)
                .map(|d| d.clipboard_push)
                .unwrap_or(false);
            if was {
                if let Some(dev) = self.devices.get_mut(id) {
                    dev.clipboard_push = false;
                }
                self.note("clipboard", &format!("{name} 关闭了电脑剪贴板同步"));
            }
        }
    }

    async fn handle_quality(&mut self, id: &str, level: String) {
        if !protocol::QUALITY_LEVELS.contains(&level.as_str()) {
            self.send_to(
                id,
                HostMessage::error("bad-request", "unknown quality level"),
            )
            .await;
            return;
        }
        let name = self
            .devices
            .get(id)
            .map(|d| d.display_name())
            .unwrap_or_default();
        let (w, h) = self.video_size();
        self.note(
            "quality",
            &format!("{name}：画质切换到 {level}（本构建用固定编码参数，自动降档见后续版本）"),
        );
        self.send_to(
            id,
            HostMessage::HostState {
                state: json!({ "quality": level, "video": { "width": w, "height": h, "fps": 15 } }),
            },
        )
        .await;
    }

    async fn handle_set_display(&mut self, id: &str, index: u32) {
        // v1 只有一个主显示器
        if index != 0 {
            self.send_to(id, HostMessage::error("bad-request", "no such display"))
                .await;
            return;
        }
        let (w, h) = self.video_size();
        let geom =
            json!({ "x": self.cfg.display.x, "y": self.cfg.display.y, "width": w, "height": h });
        self.send_to(
            id,
            HostMessage::HostState {
                state: json!({ "display": geom, "displays": [geom] }),
            },
        )
        .await;
    }

    async fn broadcast_host_state(&self) {
        let control = self.cfg.control;
        let msg = HostMessage::HostState {
            state: json!({
                "control": control,
                "reason": if control { Value::Null } else { json!("用户在电脑上暂停了远程控制") },
                "quality": "auto",
            }),
        };
        let ids: Vec<String> = self
            .devices
            .iter()
            .filter(|(_, d)| d.state == DeviceState::Paired)
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            self.send_to(&id, msg.clone()).await;
        }
    }

    async fn clipboard_tick(&mut self) {
        if !self.cfg.clipboard || self.clip_tx.is_none() {
            return;
        }
        let pushing: Vec<String> = self
            .devices
            .iter()
            .filter(|(_, d)| d.clipboard_push && d.state == DeviceState::Paired)
            .map(|(k, _)| k.clone())
            .collect();
        if pushing.is_empty() {
            return;
        }
        let Some(text) = self.clipboard_read().await else {
            return;
        };
        for id in pushing {
            let changed = self
                .devices
                .get(&id)
                .map(|d| d.clipboard_baseline.as_deref() != Some(text.as_str()))
                .unwrap_or(false);
            if changed {
                if let Some(dev) = self.devices.get_mut(&id) {
                    dev.clipboard_baseline = Some(text.clone());
                }
                self.send_to(&id, HostMessage::ClipboardPush { text: text.clone() })
                    .await;
            }
        }
    }

    async fn clipboard_read(&self) -> Option<String> {
        let tx = self.clip_tx.as_ref()?;
        let (tx1, rx1) = tokio::sync::oneshot::channel();
        tx.send(ClipReq::Read(tx1)).await.ok()?;
        rx1.await.ok().flatten()
    }

    async fn clipboard_write(&self, text: String) -> bool {
        let Some(tx) = self.clip_tx.as_ref() else {
            return false;
        };
        let (tx1, rx1) = tokio::sync::oneshot::channel();
        if tx.send(ClipReq::Write(text, tx1)).await.is_err() {
            return false;
        }
        rx1.await.unwrap_or(false)
    }

    async fn on_injector_event(&mut self, ev: super::injector::InjectorEvent) {
        use super::injector::InjectorEvent as IE;
        match ev {
            IE::Reply { id, ok, error } => {
                let result = if ok {
                    Ok(())
                } else {
                    Err(error.unwrap_or_else(|| "inject failed".into()))
                };
                let _ = self.ack_tx.send((id, result)).await;
            }
            IE::Released => {
                self.router.forget().await;
            }
            IE::Permissions { ok } => {
                if !ok {
                    self.note("device", "辅助进程报告缺少辅助功能权限，远程控制不可用");
                }
            }
            IE::Exited => {
                // 辅助进程退出：重启，然后按账本补发 release-held
                self.injector.ensure_alive().await;
                self.router.resync().await;
            }
        }
    }

    async fn end_device(&mut self, id: &str, bye_reason: &str) {
        let Some(dev) = self.devices.remove(id) else {
            return;
        };
        let was_paired = dev.state == DeviceState::Paired;
        if !bye_reason.is_empty() {
            // 先走 DataChannel（可能还没打开），再走信令；两边只有一边能到手机
            self.dc_send(
                &dev,
                &HostMessage::Bye {
                    reason: bye_reason.to_string(),
                },
            )
            .await;
            self.signal_send(id, json!({ "type": "bye", "reason": bye_reason }));
        }
        if was_paired {
            self.router.detach(id, bye_reason).await;
        }
        if let Ok(mut t) = self.tracks.lock() {
            t.remove(id);
        }
        self.sync_viewer_count(); // 观看端离开，人数减一（到 0 泵就停截图）
        if let Some(peer) = &dev.peer {
            peer.close().await;
        }
        let name = dev.display_name();
        let tail = if bye_reason.is_empty() {
            String::new()
        } else {
            format!("（bye: {bye_reason}）")
        };
        self.note("device", &format!("{name} 的会话结束{tail}"));
        self.event(HostEvent::Left { id: id.to_string() });
        self.publish_status();
    }

    async fn shutdown(&mut self) {
        // 先停泵：置位后泵线程在下一拍（≤ 一帧周期）退出——采集句柄随线程
        // 结束释放、帧通道关闭、写轨任务收到 None 收尾；join 保证「停了再启」
        // 不会叠两条常驻截屏线程（复核 P6 的互等泄漏）。
        self.pump_control.stop();
        if let Some(thread) = self.pump_thread.take() {
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
        let ids: Vec<String> = self.devices.keys().cloned().collect();
        for id in ids {
            self.end_device(&id, "host-shutdown").await;
        }
        self.router.release_all().await;
        self.injector.shutdown().await;
        self.signal.stop().await;
        if let Some(cloud) = &self.cloud {
            cloud.stop().await;
        }
        self.signal_state = "stopped".into();
        self.cloud_state = "stopped".into();
        let _ = self.status_tx.send(HostStatus {
            running: false,
            ..self.status_tx.borrow().clone()
        });
        self.note("info", "远程办公宿主已停止");
    }
}

// ---- 测试：纯逻辑部分 ----

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::signal_core;

    #[test]
    fn closed_state_mapping() {
        // 4004 被限流 → failed（LAN/云端都算，不管先前状态）
        assert_eq!(closed_state(SRC_CLOUD, 4004, "online"), "failed");
        assert_eq!(closed_state(SRC_LAN, 4004, "connecting"), "failed");
        assert_eq!(closed_state(SRC_CLOUD, 4004, ""), "failed");
        // 4001 房间被占 → conflict
        assert_eq!(closed_state(SRC_CLOUD, 4001, ""), "conflict");
        assert_eq!(closed_state(SRC_LAN, 4001, "online"), "conflict");
        // 4003 凭据被拒 → failed（只在云端；LAN 4003 不存在，走 connecting）
        assert_eq!(closed_state(SRC_CLOUD, 4003, "connecting"), "failed");
        assert_eq!(closed_state(SRC_LAN, 4003, "connecting"), "connecting");
        // code 0 靠先前状态区分
        assert_eq!(closed_state(SRC_CLOUD, 0, "online"), "connecting");
        assert_eq!(closed_state(SRC_CLOUD, 0, "connecting"), "failed");
        assert_eq!(closed_state(SRC_CLOUD, 0, "conflict"), "conflict");
        assert_eq!(closed_state(SRC_CLOUD, 0, "failed"), "failed");
        // 其它断开码 → connecting（自动重连）
        assert_eq!(closed_state(SRC_LAN, 1006, "connecting"), "connecting");
        assert_eq!(closed_state(SRC_CLOUD, 1006, "online"), "connecting");
    }

    /// 通知 code → 文案：每个发给控制端的 code 都必须有一句给人看的话
    /// （控制端按 code 识别，message 只是展示文本；手机端拿到的格式见
    /// on_screen_state_changed / 配对完成的一次性同步）。
    #[test]
    fn screen_notice_message_mapping() {
        for code in ["no-screen-permission", "screen-unavailable"] {
            let m = screen_notice_message(code);
            assert!(!m.is_empty(), "{code} 必须有文案");
            assert!(m.contains('电'), "{code} 的文案应是面向用户的中文句子：{m}");
        }
        // 恢复/兜底路径
        assert_eq!(
            screen_notice_message("screen-restored"),
            NOTICE_SCREEN_RESTORED
        );
        assert_eq!(screen_notice_message("whatever"), NOTICE_SCREEN_RESTORED);
    }

    fn make_device(
        id: &str,
        ticketed: bool,
        paired: bool,
        pair_started_at_ms: Option<u64>,
    ) -> Device {
        let mut d = Device::new(
            id.to_string(),
            String::new(),
            ticketed,
            Pairing::new().new_connection(),
        );
        if paired {
            d.state = DeviceState::Paired;
        }
        d.pair_started_at_ms = pair_started_at_ms;
        d.since_ms = unix_ms().saturating_sub(60_000); // 一分钟前加入
        d
    }

    #[test]
    fn admit_allows_first_devices() {
        let mut devices = HashMap::new();
        assert_eq!(admit_refusal(&devices, false), "");
        devices.insert("pabc1".into(), make_device("pabc1", false, false, None));
        assert_eq!(admit_refusal(&devices, false), "");
        assert_eq!(admit_refusal(&devices, true), "");
    }

    #[test]
    fn admit_rejects_when_unpaired_full() {
        let mut devices = HashMap::new();
        for i in 0..MAX_UNPAIRED {
            devices.insert(
                format!("pabc{i}"),
                make_device(&format!("pabc{i}"), true, false, None),
            );
        }
        assert_eq!(admit_refusal(&devices, true), "too-many-devices");
    }

    #[test]
    fn admit_rejects_extra_unticketed_but_allows_ticketed() {
        let mut devices = HashMap::new();
        for i in 0..MAX_UNPAIRED_UNTICKETED {
            devices.insert(
                format!("pabc{i}"),
                make_device(&format!("pabc{i}"), false, false, None),
            );
        }
        // 无票已满（2 个），有票的还能进
        assert_eq!(admit_refusal(&devices, true), "");
        assert_eq!(admit_refusal(&devices, false), "too-many-devices");
    }

    #[test]
    fn evict_skips_protected_and_picks_oldest() {
        let mut devices = HashMap::new();
        // 保护期内（刚发过 pair-start）
        let mut a = make_device("paaaa1", false, false, Some(unix_ms()));
        a.pair_started_at_ms = Some(unix_ms());
        devices.insert("paaaa1".into(), a);
        // 保护期外、更早
        let b = make_device(
            "pbbbb2",
            false,
            false,
            Some(unix_ms() - REPLACE_PROTECT_MS as u64 - 1000),
        );
        devices.insert("pbbbb2".into(), b);
        assert_eq!(
            evict_unticketed_candidate(&devices),
            Some("pbbbb2".to_string())
        );
    }

    #[test]
    fn evict_ignores_ticketed_and_paired() {
        let mut devices = HashMap::new();
        devices.insert("phost0".into(), make_device("phost0", true, false, None));
        devices.insert("ppair1".into(), make_device("ppair1", false, true, None));
        assert_eq!(evict_unticketed_candidate(&devices), None);
    }

    #[test]
    fn display_name_falls_back_to_id() {
        let d = make_device("pxyz99", false, false, None);
        assert_eq!(d.display_name(), "手机 xyz99");
    }

    #[test]
    fn ws_base_scheme_conversion() {
        assert_eq!(
            ws_base("https://p2ps.1forgen.site"),
            "wss://p2ps.1forgen.site"
        );
        assert_eq!(
            ws_base("http://192.168.1.3:18990"),
            "ws://192.168.1.3:18990"
        );
        assert_eq!(
            ws_base("https://p2ps.1forgen.site/"),
            "wss://p2ps.1forgen.site"
        );
    }

    #[test]
    fn cloud_signal_url_shape_and_fresh_credentials() {
        let cfg = CloudSignalConfig {
            base: "https://p2ps.1forgen.site".into(),
            room: "apsyusct5qfaxmnd".into(),
            name: "MacBook Pro".into(),
            auth: CloudAuth::Keyed {
                service_key: "test-service-key-0123456789".into(),
            },
        };
        let url = cfg.signal_url();
        let u = url::Url::parse(&url).expect("parse");
        assert_eq!(u.scheme(), "wss");
        assert_eq!(u.host_str(), Some("p2ps.1forgen.site"));
        assert_eq!(u.path(), "/signal");
        let q: std::collections::HashMap<String, String> = u
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(q.get("r").map(String::as_str), Some("apsyusct5qfaxmnd"));
        assert_eq!(q.get("role").map(String::as_str), Some("host"));
        assert_eq!(q.get("v").map(String::as_str), Some("2"));
        assert_eq!(q.get("name").map(String::as_str), Some("MacBook Pro")); // query_pairs 已解码
                                                                            // h 与「当前时间窗 + 同一密钥」独立派生的值一致
        let window = signal_core::time_window(unix_ms());
        let expected_h = signal_core::derive_host_credential(
            "test-service-key-0123456789",
            "apsyusct5qfaxmnd",
            window,
        );
        assert_eq!(q.get("h").map(String::as_str), Some(expected_h.as_str()));
        assert_eq!(q.get("h").map(|s| s.len()), Some(43));
        assert!(
            !url.contains("test-service-key"),
            "service key 决不能出现在 URL 里"
        );
    }

    #[test]
    fn cloud_pair_url_has_guest_and_token() {
        let cfg = CloudSignalConfig {
            base: "https://p2ps.1forgen.site".into(),
            room: "apsyusct5qfaxmnd".into(),
            name: "MacBook Pro".into(),
            auth: CloudAuth::Keyed {
                service_key: "test-service-key-0123456789".into(),
            },
        };
        let url = cfg.pair_url("AbCdEfGhIjKlMnOpQrStUv");
        let u = url::Url::parse(&url).expect("parse");
        assert_eq!(u.scheme(), "https");
        assert_eq!(u.path(), "/pair");
        let q: std::collections::HashMap<String, String> = u
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(q.get("r").map(String::as_str), Some("apsyusct5qfaxmnd"));
        assert_eq!(
            q.get("k").map(String::as_str),
            Some("AbCdEfGhIjKlMnOpQrStUv")
        );
        let window = signal_core::time_window(unix_ms());
        let expected_g = signal_core::derive_guest_credential(
            "test-service-key-0123456789",
            "apsyusct5qfaxmnd",
            window,
        );
        assert_eq!(q.get("g").map(String::as_str), Some(expected_g.as_str()));
        assert_eq!(q.get("g").map(|s| s.len()), Some(16));
        assert!(
            !url.contains("test-service-key"),
            "service key 决不能出现在配对链接里"
        );
    }

    #[test]
    fn cloud_open_mode_fixed_h_and_g_from_h() {
        // 开放模式：signal_url 里的 h 是会话固定值（原样出现），g 从 h 派生
        // （无时间窗），两次调用稳定一致——重连必须出示同一个 h。
        let h = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
        let cfg = CloudSignalConfig {
            base: "https://p2ps.1forgen.site".into(),
            room: "abcdefghijklmnop".into(),
            name: "MacBook Pro".into(),
            auth: CloudAuth::Open {
                host_credential: h.into(),
            },
        };
        let q = |u: String| -> std::collections::HashMap<String, String> {
            url::Url::parse(&u)
                .expect("parse")
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        };
        let q1 = q(cfg.signal_url());
        let q2 = q(cfg.signal_url());
        assert_eq!(
            q1.get("h").map(String::as_str),
            Some(h),
            "开放模式 h 原样出现"
        );
        assert_eq!(q1.get("h"), q2.get("h"), "h 必须会话内固定");
        let g_expected = signal_core::derive_guest_credential_open(h, "abcdefghijklmnop");
        assert_eq!(g_expected, "622bagmfy5ohhmfp");
        assert_eq!(
            q1.get("role").map(String::as_str),
            Some("host"),
            "signal_url 只带 r/role/h/v/name；g 只在配对链接里"
        );
        // 配对链接带从 h 派生的 g
        let qp = q(cfg.pair_url("tok"));
        assert_eq!(qp.get("g").map(String::as_str), Some(g_expected.as_str()));
    }

    #[test]
    fn split_device_id_routes_by_prefix() {
        assert_eq!(split_device_id("cloud:pab12"), ("cloud", "pab12"));
        assert_eq!(split_device_id("lan:pab12"), ("lan", "pab12"));
        assert_eq!(split_device_id("pab12"), ("lan", "pab12"));
        // 前缀恰好是普通 peer id 的一部分时不能误切
        assert_eq!(split_device_id("cloudy"), ("lan", "cloudy"));
    }
}
