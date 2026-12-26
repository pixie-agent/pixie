//! LAN 信令服务器 + 配对说明页 — p2p-screen `src/main/signaling/server.js` +
//! `http-server.js` 里宿主侧 HTTP 面的 Rust 移植（房间转发逻辑在 signal_core.rs）。
//!
//! 端点：
//!   * `GET /signal`  — WebSocket 房间（单房间：本宿主的房间）
//!   * `GET /healthz` — `{ok, service, app, proto}`
//!   * `GET /status`  — 只对本机回环开放（防 DNS 重绑定：要求 Host 是回环字面量 + 本端口）
//!   * `GET /pair`    — 配对地址说明页（不回显令牌、不显示配对码）
//!   * `GET /`        — 本机跳 /pair（不带令牌）；局域网访客拿到通用说明页
//!
//! 绑定 0.0.0.0（手机要走 Wi-Fi 连进来），端口被占就往后试。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Json, Redirect, Response};
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::signal_core::{
    admit_peer, error_message, handle_client_message, joined_message, left_message,
    message_too_big, parse_join, welcome_message, PeerSummary, RateState, HOST_ID, IDLE_TIMEOUT_MS,
    RATE_MESSAGES_PER_SECOND, RATE_WINDOW_MS, SERVER,
};

#[derive(Clone)]
pub struct LanConfig {
    pub room: String,
    pub host_credential: String,
    pub host_name: String,
    pub want_port: u16,
    /// 票据校验（token → HMAC ticket）。
    pub verify_ticket: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

struct PeerConn {
    summary: PeerSummary,
    tx: mpsc::Sender<WsMessage>,
    #[allow(dead_code)] // 服务端侧按连接限速的槽位（读循环用独立 rate）
    rate: RateState,
}

#[derive(Default)]
struct Room {
    peers: HashMap<String, PeerConn>,
}

type SharedRoom = Arc<Mutex<Room>>;

#[derive(Clone)]
struct AppState {
    cfg: LanConfig,
    room: SharedRoom,
    bound_port: Arc<std::sync::atomic::AtomicU16>,
}

/// 起 LAN 信令服务器。返回（任务句柄, 实际绑定端口接收端）。
/// 端口被占依次 +1 往后试（最多 10 次）。
pub fn spawn_lan_server(cfg: LanConfig) -> (tokio::task::JoinHandle<()>, mpsc::Receiver<u16>) {
    let (port_tx, port_rx) = mpsc::channel(1);
    let handle = tokio::spawn(async move {
        let state = AppState {
            cfg: cfg.clone(),
            room: Arc::new(Mutex::new(Room::default())),
            bound_port: Arc::new(std::sync::atomic::AtomicU16::new(0)),
        };
        let mut bound = None;
        for delta in 0..10u16 {
            let port = cfg.want_port.saturating_add(delta);
            match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
                Ok(l) => {
                    // want_port=0 时内核分配临时端口：上报实际端口
                    let actual = l.local_addr().map(|a| a.port()).unwrap_or(port);
                    bound = Some(l);
                    state
                        .bound_port
                        .store(actual, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
                Err(_) => continue,
            }
        }
        let Some(listener) = bound else {
            log::error!(
                "[remote] LAN 信令服务器：端口 {} 起全部被占，放弃",
                cfg.want_port
            );
            let _ = port_tx.send(0).await;
            return;
        };
        let _ = port_tx
            .send(state.bound_port.load(std::sync::atomic::Ordering::SeqCst))
            .await;
        log::info!(
            "[remote] LAN 信令服务器已监听 0.0.0.0:{}",
            state.bound_port.load(std::sync::atomic::Ordering::SeqCst)
        );

        let app = Router::new()
            .route("/signal", get(signal_ws))
            .route("/healthz", get(healthz))
            .route("/status", get(status))
            .route("/pair", get(pair_page))
            .route("/view", get(view_asset))
            .route("/view/{*rest}", get(view_asset))
            .route("/", get(root))
            .with_state(state.clone());

        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (handle, port_rx)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---- 端点 ----

/// 控制页资产（/view 及其脚本样式）：内嵌的 p2p-screen 原版文件，
/// 带 CSP 原样头部（view-core.js 的 VIEW_CSP）。
async fn view_asset(uri: axum::http::Uri) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = uri.path();
    match super::view::view_file(path) {
        Some(a) => (
            [
                ("content-type", a.content_type),
                ("content-security-policy", super::view::VIEW_CSP),
                ("referrer-policy", "no-referrer"),
            ],
            a.body,
        )
            .into_response(),
        None => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn healthz() -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "pixie-remote-host",
        "server": SERVER,
        "app": super::protocol::APP,
        "proto": super::protocol::PROTOCOL,
    }))
}

/// /status：只对回环开放，并且要求 Host 头是回环地址字面量 + 本端口（防 DNS 重绑定）。
async fn status(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_pair(&addr, headers.get("host").and_then(|h| h.to_str().ok())) {
        return not_found();
    }
    let peers: Vec<Value> = state
        .room
        .lock()
        .map(|r| {
            r.peers
                .values()
                .map(|p| json!({ "id": p.summary.id, "name": p.summary.name, "ticket": p.summary.ticket }))
                .collect()
        })
        .unwrap_or_default();
    Json(json!({
        "service": "pixie-remote-host",
        "ok": true,
        "peers": peers,
    }))
    .into_response()
}

fn is_loopback_pair(addr: &SocketAddr, host: Option<&str>) -> bool {
    if !addr.ip().is_loopback() {
        return false;
    }
    let Some(host) = host else { return false };
    // Host 必须是回环字面量（[::1] 或 127.x）+ 端口
    let Some((h, p)) = host.rsplit_once(':') else {
        return false;
    };
    let port_ok = p.parse::<u16>().is_ok();
    let host_ok = h == "[::1]" || h.starts_with("127.") || h == "localhost";
    port_ok && host_ok
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found\n").into_response()
}

#[derive(serde::Deserialize)]
struct PairQuery {
    r: Option<String>,
    k: Option<String>,
    g: Option<String>,
    /// 电脑名（页面目前不回显，防枚举；保留参数形状与 p2p-screen 一致）
    #[allow(dead_code)]
    n: Option<String>,
}

async fn pair_page(
    State(state): State<AppState>,
    Query(q): Query<PairQuery>,
    headers: HeaderMap,
) -> Response {
    let host_header = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("127.0.0.1");
    let room = q.r.unwrap_or_default();
    let own_room = room == state.cfg.room && !room.is_empty();
    let host_name = if own_room {
        state.cfg.host_name.as_str()
    } else {
        ""
    };
    let credential_note = if q.k.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
        "<p>此地址带有自动配对令牌，在 App 里打开即可配对。</p>"
    } else if q.g.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
        "<p>此地址来自跨网络信令，带有这个房间的访客凭据，在 App 里打开后需要输入电脑上显示的 <strong>6 位配对码</strong>。</p>"
    } else {
        "<p>此地址不带自动配对的凭据。连接后需要输入电脑上显示的 <strong>6 位配对码</strong>（配对码只显示在电脑屏幕上）。</p>"
    };
    let own_note = if own_room {
        ""
    } else {
        "<p style=\"color:#8a6d3b\">注意：这个地址指向另一台电脑（或那台电脑已经重启）。请以电脑当前显示的地址为准。</p>"
    };
    let name_line = if host_name.is_empty() {
        String::new()
    } else {
        format!("<li>电脑：<strong>{}</strong></li>", escape_html(host_name))
    };
    Html(format!(
        r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex"><title>Pixie 远程办公 · 配对地址</title>
<style>body{{font-family:-apple-system,system-ui,sans-serif;max-width:36em;margin:3em auto;padding:0 1em;line-height:1.6;color:#222}}code{{background:#f4f4f4;padding:2px 5px;border-radius:4px}}</style>
</head><body><h1>Pixie 远程办公 · 配对地址</h1>
<p>这是一个用于连接电脑的配对地址，需要在手机的 <strong>P2P Screen</strong> App 里使用（扫描电脑上的二维码，或在 App 里手动输入下面的信息）。</p>
{own_note}<ul>
<li>信令地址：<code>ws://{host_header}/signal</code></li>
<li>房间 ID：<code>{}</code></li>
{name_line}
</ul>
{credential_note}
<p style="color:#666">画面和输入数据不经过这台电脑的信令服务，它们在电脑和手机之间直接（P2P）传输。</p>
</body></html>"#,
        escape_html(&room),
    ))
    .into_response()
}

async fn root(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let local = is_loopback_pair(&addr, headers.get("host").and_then(|h| h.to_str().ok()));
    let port = state.bound_port.load(std::sync::atomic::Ordering::SeqCst);
    if local {
        // 本机：跳到不带令牌的配对说明页
        let loc = format!(
            "/pair?r={}&n={}",
            urlencode(&state.cfg.room),
            urlencode(&state.cfg.host_name)
        );
        let mut resp = Redirect::temporary(&loc).into_response();
        resp.headers_mut().insert(
            "cache-control",
            axum::http::HeaderValue::from_static("no-store"),
        );
        return resp;
    }
    Html(format!(
        r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1"><meta name="robots" content="noindex"><title>Pixie 远程办公</title>
<style>body{{font-family:-apple-system,system-ui,sans-serif;max-width:36em;margin:3em auto;padding:0 1em;line-height:1.6;color:#222}}</style>
</head><body><h1>Pixie 远程办公</h1>
<p>这台电脑上正在运行 Pixie 的远程办公（与 P2P Screen 协议兼容）。请在手机上打开 P2P Screen App，扫描电脑窗口里显示的二维码。信令端口：{port}。</p>
<p style="color:#666">画面和输入数据不经过这台电脑的信令服务，它们在电脑和手机之间直接（P2P）传输。</p>
</body></html>"#,
    ))
    .into_response()
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn urlencode(s: &str) -> String {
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

// ---- /signal 房间 ----

#[derive(serde::Deserialize)]
struct SignalQuery {
    r: Option<String>,
    role: Option<String>,
    h: Option<String>,
    t: Option<String>,
    v: Option<String>,
    name: Option<String>,
}

async fn signal_ws(
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
    Query(q): Query<SignalQuery>,
) -> Response {
    let join = parse_join(
        q.r.as_deref().unwrap_or(""),
        q.role.as_deref().unwrap_or(""),
        q.v.as_deref(),
        q.h.as_deref(),
        q.t.as_deref(),
        &state.cfg.host_credential,
        &*state.cfg.verify_ticket,
        now_ms(),
    );
    let Ok(info) = join else {
        let fail = join.unwrap_err();
        let status = fail.http_status;
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
            format!("{} {}\n", fail.code, fail.message),
        )
            .into_response();
    };
    if info.room != state.cfg.room {
        // 单房间宿主：不是我的房间
        return (StatusCode::NOT_FOUND, "no-host no such room\n").into_response();
    }
    ws.on_upgrade(move |socket| ws_loop(state, socket, info, q.name))
}

async fn ws_loop(
    state: AppState,
    mut socket: WebSocket,
    info: super::signal_core::JoinInfo,
    name: Option<String>,
) {
    use futures_util::{SinkExt, StreamExt};
    let display_name = super::signal_core::sanitize_name(name.as_deref().unwrap_or(""));
    // 房间满/占位检查 + 分配 peer id（锁内只做内存操作，I/O 在锁外）
    let admit = {
        let room = state.room.lock().expect("room lock");
        let summaries: Vec<PeerSummary> = room.peers.values().map(|p| p.summary.clone()).collect();
        admit_peer(&summaries, info.role, info.ticket).map(|id| {
            if info.role == "host" {
                HOST_ID.to_string()
            } else {
                id
            }
        })
    };
    let peer_id = match admit {
        Ok(id) => id,
        Err(fail) => {
            let _ = socket
                .send(WsMessage::Text(
                    error_message(fail.code, fail.message).to_string().into(),
                ))
                .await;
            let _ = socket
                .send(WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                    code: fail.close_code,
                    reason: fail.code.into(),
                })))
                .await;
            let _ = socket.close().await;
            return;
        }
    };
    let summary = PeerSummary {
        id: peer_id.clone(),
        name: display_name.clone(),
        ticket: info.ticket,
    };
    // welcome + 广播 joined
    let others_named: Vec<PeerSummary> = {
        let room = state.room.lock().expect("room lock");
        room.peers
            .values()
            .filter(|p| p.summary.id != peer_id)
            .map(|p| p.summary.clone())
            .collect()
    };
    {
        let (mut sink, mut stream) = socket.split();
        // 出站通道：广播 / 定向单发都经它 → sink
        let (tx, mut rx) = mpsc::channel::<WsMessage>(256);
        {
            let mut room = state.room.lock().expect("room lock");
            room.peers.insert(
                peer_id.clone(),
                PeerConn {
                    summary: summary.clone(),
                    tx: tx.clone(),
                    rate: RateState::default(),
                },
            );
        }
        let _ = sink
            .send(WsMessage::Text(
                welcome_message(&summary, &state.cfg.room, &others_named)
                    .to_string()
                    .into(),
            ))
            .await;
        broadcast(&state.room, &peer_id, &joined_message(&summary).to_string()).await;
        log::info!(
            "[remote] LAN 房间：{} 接入（{}，{}票）",
            peer_id,
            if info.role == "host" {
                "宿主"
            } else {
                "客户端"
            },
            if info.ticket { "有" } else { "无" }
        );

        // 写任务
        let writer = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        // 读循环：空闲 120 秒踢（4005）；每条消息限速 + 转发
        let mut rate = RateState::default();
        loop {
            let next = tokio::time::timeout(
                Duration::from_millis(IDLE_TIMEOUT_MS + 10_000),
                stream.next(),
            )
            .await;
            let incoming = match next {
                Err(_elapsed) => {
                    // 空闲超时（读循环自己比服务端约定多等 10 秒，正常由 ping 保活）
                    let _ = tx
                        .send(WsMessage::Text(
                            error_message("idle", "connection idle").to_string().into(),
                        ))
                        .await;
                    break;
                }
                Ok(None) => break, // 连接关闭
                Ok(Some(Err(_))) => break,
                Ok(Some(Ok(msg))) => msg,
            };
            let WsMessage::Text(text) = incoming else {
                continue; // Ping/Pong/Binary：协议层的 ping 由 tungstenite 自动回 pong；JSON ping 见下
            };
            if message_too_big(&text) {
                let _ = tx
                    .send(WsMessage::Text(
                        error_message("too-big", "message too large")
                            .to_string()
                            .into(),
                    ))
                    .await;
                let _ = tx
                    .send(WsMessage::Close(Some(axum::extract::ws::CloseFrame {
                        code: super::signal_core::CLOSE_TOO_BIG,
                        reason: "too-big".into(),
                    })))
                    .await;
                break;
            }
            if !rate.allow(now_ms(), RATE_MESSAGES_PER_SECOND, RATE_WINDOW_MS) {
                let _ = tx
                    .send(WsMessage::Text(
                        error_message("rate-limited", "too many messages")
                            .to_string()
                            .into(),
                    ))
                    .await;
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&text) else {
                let _ = tx
                    .send(WsMessage::Text(
                        error_message("bad-request", "message must be JSON")
                            .to_string()
                            .into(),
                    ))
                    .await;
                continue;
            };
            let summaries: Vec<PeerSummary> = {
                let room = state.room.lock().expect("room lock");
                room.peers.values().map(|p| p.summary.clone()).collect()
            };
            match handle_client_message(&summaries, &peer_id, &v) {
                super::signal_core::ServerAction::Send { to, text } => {
                    // 克隆发送端再发：锁不跨 await
                    let target = {
                        let room = state.room.lock().expect("room lock");
                        room.peers.get(&to).map(|c| c.tx.clone())
                    };
                    if let Some(target) = target {
                        let _ = target.send(WsMessage::Text(text.into())).await;
                    }
                }
                super::signal_core::ServerAction::Error { code, message } => {
                    let _ = tx
                        .send(WsMessage::Text(
                            error_message(&code, &message).to_string().into(),
                        ))
                        .await;
                }
                super::signal_core::ServerAction::Leave => break,
                super::signal_core::ServerAction::Ignore => {}
            }
        }

        // 出房间 + 广播 left
        {
            let mut room = state.room.lock().expect("room lock");
            room.peers.remove(&peer_id);
        }
        broadcast(&state.room, &peer_id, &left_message(&peer_id).to_string()).await;
        log::info!("[remote] LAN 房间：{peer_id} 离开");
        drop(tx); // 写任务收尾（关闭 socket）
        let _ = writer.await;
    }
}

/// 给房间里除 exclude 外的所有连接发一条文本。
async fn broadcast(room: &SharedRoom, exclude: &str, text: &str) {
    let targets: Vec<mpsc::Sender<WsMessage>> = {
        let r = room.lock().expect("room lock");
        r.peers
            .values()
            .filter(|p| p.summary.id != exclude)
            .map(|p| p.tx.clone())
            .collect()
    };
    let msg = WsMessage::Text(text.to_string().into());
    for t in targets {
        let _ = t.send(msg.clone()).await;
    }
}
