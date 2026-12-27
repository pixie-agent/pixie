//! 信令 WebSocket 客户端（p2p-screen `src/main/signal-server.js` 客户端侧的 Rust 版）。
//!
//! 连 `ws(s)://…/signal?r=<房间>&role=host&h=<凭据>&v=2&name=<名称>`，断线自动重连；
//! 出站限速 100 条/秒；空闲时每 30 秒发一次 ping（服务端 120 秒没动静会踢人）。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::remote::signal_core::{handle_client_message, message_too_big, PeerSummary, RateState};

/// 信令 → 宿主会话的事件。src 标记来自哪条信令（"lan" / "cloud"）：同一房间可能
/// 同时挂在两条信令上，两边的 peer id 独立分配，事件到会话层后按 src 加前缀区分。
#[derive(Debug)]
pub enum SignalEvent {
    Welcome {
        src: &'static str,
        id: String,
        peers: Vec<PeerSummary>,
    },
    Joined {
        src: &'static str,
        peer: PeerSummary,
    },
    Left {
        src: &'static str,
        id: String,
    },
    /// 服务端转发来的带 from 的消息（answer / candidate / bye）。
    Message {
        src: &'static str,
        from: String,
        msg: Value,
    },
    /// 服务端的 error 消息。
    ServerError {
        src: &'static str,
        code: String,
        message: String,
    },
    /// 连接关闭（带服务端 close code；0 = 本地发起）。
    Closed {
        src: &'static str,
        code: u16,
    },
}

pub enum SignalCmd {
    Send(Value),
    /// 关闭并不再重连。
    Stop,
}

#[derive(Clone)]
pub struct SignalClient {
    tx: mpsc::Sender<SignalCmd>,
}

impl SignalClient {
    pub async fn send(&self, msg: Value) {
        let _ = self.tx.send(SignalCmd::Send(msg)).await;
    }

    /// 关闭连接且不再重连（宿主停止时用）。
    pub async fn stop(&self) {
        let _ = self.tx.send(SignalCmd::Stop).await;
    }
}

/// 起一个信令客户端任务。url 已带全部查询参数。src 是这条信令的标签（"lan"/"cloud"）。
pub fn spawn_signal_client(
    url: String,
    src: &'static str,
    events: mpsc::Sender<SignalEvent>,
) -> SignalClient {
    spawn_signal_client_with(Box::new(move || url.clone()), src, events)
}

/// 同上，但每次（重）连接时重新取地址：云端凭据按 30 天时间窗派生，跨窗
/// 重连必须换新 `h`（p2p-screen host.js refreshCredentials 的语义）。
pub fn spawn_signal_client_with(
    url_fn: Box<dyn Fn() -> String + Send>,
    src: &'static str,
    events: mpsc::Sender<SignalEvent>,
) -> SignalClient {
    let (tx, rx) = mpsc::channel::<SignalCmd>(256);
    tokio::spawn(signal_loop(url_fn, src, rx, events));
    SignalClient { tx }
}

async fn signal_loop(
    url_fn: Box<dyn Fn() -> String + Send>,
    src: &'static str,
    mut cmd_rx: mpsc::Receiver<SignalCmd>,
    events: mpsc::Sender<SignalEvent>,
) {
    // 上一次已记录的失败原因：重连循环每 2s 一轮，原因不变就不刷屏；
    // 连上后清空，之后同一个原因再失败还会再记一次。
    let mut last_err = String::new();
    loop {
        match run_connection(&url_fn(), src, &mut cmd_rx, &events, &mut last_err).await {
            Ok(()) => return, // Stop 命令
            Err(closed_code) => {
                // 服务端主动关闭：上报，然后重连（宿主位置被占时也重试）
                let _ = events
                    .send(SignalEvent::Closed {
                        src,
                        code: closed_code,
                    })
                    .await;
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// 把 tungstenite 连接失败压成一行短原因（HTTP 状态 / DNS / TLS / io 类）。
/// 只进日志：URL 由调用方过 sanitize_url，错误里也不会有凭据（凭据在查询串，
/// tungstenite 的错误只带响应头/状态码，不打查询串）。
fn describe_connect_error(e: &tokio_tungstenite::tungstenite::Error) -> String {
    use tokio_tungstenite::tungstenite::Error as E;
    let raw = match e {
        E::Http(resp) => format!("HTTP {}", resp.status()),
        E::Io(io) => {
            // 常见类：dns 相关错误消息里带「域名解析」字样，其余按 io 分类
            let s = io.to_string();
            if s.contains("nodename nor servname")
                || s.contains("Name or service not known")
                || s.contains("temporary failure in name resolution")
            {
                "dns 解析失败".to_string()
            } else if s.contains("refused") {
                "连接被拒绝（端口没开或防火墙）".to_string()
            } else {
                format!("io: {s}")
            }
        }
        E::Tls(tls) => format!("tls: {tls}"),
        other => format!("{other}"),
    };
    // 控制在 ~160 字符，够定位又不刷屏
    raw.chars().take(160).collect()
}

/// 一条连接的生命周期。返回 Ok 表示主动停止；返回 Err(code) 表示连接被关闭。
/// `last_err` 是跨重连轮次的去重记忆（signal_loop 持有）。
async fn run_connection(
    url: &str,
    src: &'static str,
    cmd_rx: &mut mpsc::Receiver<SignalCmd>,
    events: &mpsc::Sender<SignalEvent>,
    last_err: &mut String,
) -> Result<(), u16> {
    let (ws, _resp) = match connect_async(url).await {
        Ok(pair) => {
            // 连上了：清空失败记忆，之后同一原因再失败还会再记
            last_err.clear();
            pair
        }
        Err(e) => {
            let desc = describe_connect_error(&e);
            if *last_err != desc {
                log::warn!(
                    "[remote] 信令连接失败（{src}）：{desc} {}",
                    sanitize_url(url)
                );
                *last_err = desc;
            }
            return Err(0u16);
        }
    };
    log::info!("[remote] 信令已连接：{}", sanitize_url(url));
    let (mut sink, mut stream) = ws.split();
    let mut rate = RateState::default();
    let mut last_seen = std::time::Instant::now();
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // welcome 之前先等第一条服务端消息
    loop {
        tokio::select! {
            _ = ping.tick() => {
                // 空闲保活
                if last_seen.elapsed() > Duration::from_secs(25) {
                    let _ = sink.send(Message::Text(r#"{"type":"ping"}"#.into())).await;
                }
                if last_seen.elapsed() > Duration::from_secs(130) {
                    return Err(crate::remote::signal_core::CLOSE_IDLE);
                }
            }
            cmd = cmd_rx.recv() => match cmd {
                None | Some(SignalCmd::Stop) => {
                    let _ = sink.send(Message::Close(None)).await;
                    return Ok(());
                }
                Some(SignalCmd::Send(msg)) => {
                    let now = now_ms();
                    if !rate.allow(now, crate::remote::signal_core::RATE_MESSAGES_PER_SECOND, crate::remote::signal_core::RATE_WINDOW_MS) {
                        log::warn!("[remote] 信令出站限速触发，丢弃一条消息");
                        continue;
                    }
                    let text = msg.to_string();
                    if message_too_big(&text) {
                        log::warn!("[remote] 信令消息超过 64KiB，丢弃");
                        continue;
                    }
                    last_seen = std::time::Instant::now();
                    let _ = sink.send(Message::Text(text.into())).await;
                }
            },
            msg = stream.next() => match msg {
                None | Some(Err(_)) => return Err(0),
                Some(Ok(Message::Text(text))) => {
                    last_seen = std::time::Instant::now();
                    let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                    match v.get("type").and_then(Value::as_str) {
                        Some("welcome") => {
                            let peers = v.get("peers").and_then(Value::as_array).map(|a| {
                                a.iter().filter_map(peer_from_value).collect::<Vec<_>>()
                            }).unwrap_or_default();
                            let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let _ = events
                                .send(SignalEvent::Welcome { src, id, peers })
                                .await;
                        }
                        Some("joined") => {
                            if let Some(peer) = v.get("peer").and_then(peer_from_value) {
                                let _ = events.send(SignalEvent::Joined { src, peer }).await;
                            }
                        }
                        Some("left") => {
                            let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let _ = events.send(SignalEvent::Left { src, id }).await;
                        }
                        Some("error") => {
                            let code = v.get("code").and_then(Value::as_str).unwrap_or("").to_string();
                            let message = v.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                            let _ = events
                                .send(SignalEvent::ServerError { src, code, message })
                                .await;
                        }
                        Some("pong") => {}
                        _ => {
                            // 带 from 的转发消息交给 handle_client_message 校验过的路径之外：
                            // 服务端已保证 from 存在
                            if let Some(from) = v.get("from").and_then(Value::as_str) {
                                let _ = events
                                    .send(SignalEvent::Message {
                                        src,
                                        from: from.to_string(),
                                        msg: v,
                                    })
                                    .await;
                            }
                        }
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    return Err(frame.map(|f| u16::from(f.code)).unwrap_or(0));
                }
                Some(Ok(_)) => {}
            },
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn peer_from_value(v: &Value) -> Option<PeerSummary> {
    Some(PeerSummary {
        id: v.get("id").and_then(Value::as_str)?.to_string(),
        name: v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        ticket: v.get("ticket").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// 日志用：隐去凭据参数。
fn sanitize_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => {
            let mut u = u;
            u.set_query(None);
            let params: Vec<String> = url
                .split('?')
                .nth(1)
                .map(|q| {
                    q.split('&')
                        .filter_map(|kv| {
                            let (k, v) = kv.split_once('=')?;
                            let v = if k == "h" || k == "g" || k == "k" {
                                "<redacted>"
                            } else {
                                v
                            };
                            Some(format!("{k}={v}"))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if params.is_empty() {
                u.to_string()
            } else {
                format!("{}?{}", u, params.join("&"))
            }
        }
        Err(_) => "<url>".to_string(),
    }
}

/// 处理一条服务端转发的房间消息（宿主视角）：转发规则来自 signal_core。
/// 这个函数只给 lan.rs 的房间侧用（服务端动作）；客户端收到什么就发什么。
pub fn server_action_for(
    peers: &[PeerSummary],
    from: &str,
    msg: &Value,
) -> crate::remote::signal_core::ServerAction {
    handle_client_message(peers, from, msg)
}
