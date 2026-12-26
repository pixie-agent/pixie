// 端到端集成测试（Rust↔Rust）：LAN 信令 + 宿主会话状态机 + 真实 WebRTC
// （DTLS/SRTP/DataChannel）+ 协议 2 的配对/输入全链路。控制端角色用本仓库
// 自己的 webrtc.rs（answerer）+ srp.rs（手机侧 SRP）拼出来，消息形状与
// p2p-screen 的 view-session.js 一致。
//
// 覆盖：房间接入（票据）→ config/offer → answer/候选双向交换 → ICE+DTLS
// 连通 → DataChannel 开 → hello → pair-start(token) → pair-srp →
// pair-confirm → paired（m2 校验，含通道绑定）→ ping/pong → 输入路由
// （速率限制的 error 回执）→ bye 清理。
//
// 之所以用 Rust 控制端而不是 WKWebView：本机 WARP 隧道 + mDNS 环境下
// WKWebView↔webrtc-rs 的 ICE 互通被阻断（见 docs/remote-desktop.md 排障记录）；
// Rust↔Rust 双端都走真实 IP 候选，验证的是协议、配对、输入、状态机本身。

#![cfg(test)]

use super::host::{spawn_host, HostConfig};
use super::lan::{spawn_lan_server, LanConfig};
use super::pairing::Pairing;
use super::protocol::{self, DcMessage};
use super::signal::{spawn_signal_client, SignalEvent};
use super::signal_core::{constant_time_equal, new_host_credential, new_room_id, ticket_for};
use super::srp;
use super::webrtc::{self, PeerEvent};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};

const TIMEOUT: Duration = Duration::from_secs(60);

/// 在事件流里等一个符合条件的 PeerEvent。
async fn wait_peer_event<T>(
    rx: &mut mpsc::Receiver<PeerEvent>,
    what: &str,
    f: impl Fn(&PeerEvent) -> Option<T>,
) -> T {
    loop {
        let ev = tokio::time::timeout(TIMEOUT, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timeout waiting {what}"));
        let Some(ev) = ev else {
            panic!("peer event channel closed while waiting {what}");
        };
        if let Some(v) = f(&ev) {
            return v;
        }
    }
}

/// 在 DataChannel 上等一条 JSON 消息。
async fn wait_dc_json(rx: &mut mpsc::Receiver<PeerEvent>, what: &str) -> Value {
    wait_peer_event(rx, what, |e| match e {
        PeerEvent::DcMessage { text } => serde_json::from_str(text).ok(),
        _ => None,
    })
    .await
}

/// Rust↔Rust 全链路：LAN 房间 + 宿主会话 + 协议 2 控制端流程。
///
/// 手动起 runtime 而不是 #[tokio::test]：测试会拉起信令/宿主/注入器等一串
/// 长生命周期任务，默认的 runtime drop 在有任务没退干净时会卡死测试进程；
/// shutdown_timeout 保证测试一定出结果（泄漏任务留到超时强杀）。
#[test]
fn host_e2e_pair_and_route_input() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(host_e2e_body());
    rt.shutdown_timeout(Duration::from_secs(15));
}

async fn host_e2e_body() {
    // ---- 房间与宿主（调用方持一份 Pairing：QR 令牌 = SRP 密码 = 票据来源）----
    let pairing = Pairing::new();
    let token = pairing.token().to_string();
    let ticket = ticket_for(&token);
    let room = new_room_id();
    let credential = new_host_credential();

    let (lan_handle, mut port_rx) = spawn_lan_server(LanConfig {
        room: room.clone(),
        host_credential: credential.clone(),
        host_name: "e2e-lan".into(),
        want_port: 0, // 内核分配
        verify_ticket: {
            let t = ticket.clone();
            Arc::new(move |p: &str| constant_time_equal(p, &t))
        },
    });
    let port = tokio::time::timeout(Duration::from_secs(10), port_rx.recv())
        .await
        .expect("lan port timeout")
        .expect("port channel closed");
    assert!(port > 0, "LAN server failed to bind");

    let host_url =
        format!("ws://127.0.0.1:{port}/signal?r={room}&role=host&h={credential}&v=2&name=e2e");
    let host = spawn_host(HostConfig {
        room: room.clone(),
        credential: credential.clone(),
        name: "E2E Host".into(),
        control: true,
        turn: None,
        signal_url: host_url,
        display: protocol::DisplayGeom {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        },
        pairing,
        ticket_slot: None,
        cloud_signal: None,
        clipboard: false, // 红线：测试不碰系统剪贴板
        clipboard_push: false,
        files: true,
        use_screen: false,
        injector_path: None,
        injector_dry_run: true,
    })
    .expect("spawn host");

    // ---- 控制端：信令客户端（phone 角色 + 票据）----
    let (cli_ev_tx, mut cli_ev_rx) = mpsc::channel(128);
    let phone_url =
        format!("ws://127.0.0.1:{port}/signal?r={room}&role=phone&t={ticket}&v=2&name=e2e-cli");
    let client = spawn_signal_client(phone_url, "lan", cli_ev_tx);

    // welcome 里必须有宿主 "h"
    let mut saw_host = false;
    for _ in 0..3 {
        let ev = tokio::time::timeout(TIMEOUT, cli_ev_rx.recv())
            .await
            .expect("welcome timeout");
        if let Some(SignalEvent::Welcome { peers, .. }) = ev {
            saw_host = peers.iter().any(|p| p.id == "h");
            break;
        }
    }
    assert!(saw_host, "welcome did not include host peer");

    // ---- config + offer（宿主先发 config 再发 offer）----
    let mut config = None;
    let mut offer = None;
    for _ in 0..4 {
        let ev = tokio::time::timeout(TIMEOUT, cli_ev_rx.recv())
            .await
            .expect("offer timeout");
        let Some(SignalEvent::Message { msg, .. }) = ev else {
            continue;
        };
        match msg["type"].as_str() {
            Some("config") => config = Some(msg),
            Some("offer") => offer = Some(msg),
            _ => {}
        }
        if config.is_some() && offer.is_some() {
            break;
        }
    }
    let config = config.expect("host never sent config");
    let offer = offer.expect("host never sent offer");
    assert!(config["iceServers"].is_array(), "config missing iceServers");
    let offer_sdp = offer["sdp"].as_str().expect("offer sdp").to_string();

    // ---- answer（真实 DTLS 指纹进通道绑定）----
    let (ev_tx, ev_rx) = mpsc::channel(512);
    let api = webrtc::global_api().expect("global api");
    let (peer_worker, dc) = webrtc::create_peer_answerer(&api, Vec::new(), ev_tx)
        .await
        .expect("answerer peer");
    eprintln!("[e2e] stage: answerer created");
    let peer = Arc::new(Mutex::new(peer_worker));
    let answer_sdp = peer
        .lock()
        .await
        .answer_offer(offer_sdp.clone())
        .await
        .expect("create answer");
    eprintln!("[e2e] stage: answer ready");
    let fp_host = protocol::dtls_fingerprint(&offer_sdp).expect("host fingerprint");
    let fp_phone = protocol::dtls_fingerprint(&answer_sdp).expect("phone fingerprint");
    client
        .send(json!({ "type": "answer", "to": "h", "sdp": answer_sdp }))
        .await;

    // ---- 双向泵：信令候选 → 本端 PeerConnection；本端候选 → 信令 ----
    // 宿主 → 控制端的候选（宿主 QueryOnly，全是真实 IP，不需要 mDNS 解析）
    let cand_in = {
        let peer = peer.clone();
        let mut cli_ev_rx = cli_ev_rx;
        tokio::spawn(async move {
            while let Some(ev) = cli_ev_rx.recv().await {
                if let SignalEvent::Message { msg, .. } = ev {
                    if msg["type"].as_str() == Some("candidate") {
                        let mut p = peer.lock().await;
                        if let Err(e) = p
                            .add_remote_candidate(
                                msg["candidate"].as_str().unwrap_or("").to_string(),
                                msg["sdpMid"].as_str().map(String::from),
                                msg["sdpMLineIndex"].as_u64().map(|v| v as u16),
                            )
                            .await
                        {
                            panic!("add_remote_candidate: {e}");
                        }
                    }
                }
            }
        })
    };

    // 控制端 → 宿主的候选；其余事件转发给测试主体
    let (interesting_tx, mut interesting_rx) = mpsc::channel(256);
    let cand_out = {
        let client = client.clone();
        let mut ev_rx = ev_rx;
        let interesting_tx = interesting_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    PeerEvent::Candidate {
                        candidate,
                        sdp_mid,
                        sdp_mline_index,
                    } => {
                        client
                            .send(json!({
                                "type": "candidate", "to": "h",
                                "candidate": candidate,
                                "sdpMid": sdp_mid,
                                "sdpMLineIndex": sdp_mline_index,
                            }))
                            .await;
                    }
                    other => {
                        if interesting_tx.send(other).await.is_err() {
                            break;
                        }
                    }
                }
            }
        })
    };

    // ---- 等连通 + DataChannel 开（顺序不定，都等齐）----
    let mut connected = false;
    let mut dc_open = false;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while !(connected && dc_open) {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let ev = tokio::time::timeout(left, interesting_rx.recv())
            .await
            .expect("timeout waiting for connect + dc open")
            .expect("event channel closed");
        match ev {
            PeerEvent::ConnectionState { state } if state == "connected" => {
                connected = true;
                eprintln!("[e2e] stage: ice connected");
            }
            PeerEvent::DcOpen => {
                dc_open = true;
                eprintln!("[e2e] stage: dc open");
            }
            _ => {}
        }
    }

    // ---- hello → pair-start(token) → pair-srp → pair-confirm → paired ----
    let hello = DcMessage::Hello {
        name: "e2e-cli".into(),
        client: "pixie-e2e".into(),
        proto: 2,
        features: vec![],
        clipboard_push: false,
    };
    dc.send_text(&serde_json::to_string(&hello).unwrap(), TIMEOUT)
        .await
        .expect("send hello");

    let (a, a_pub) = srp::phone_start(None);
    let a_b64 = srp::base64url_encode(&srp::to_bytes(&a_pub, 256).expect("a bytes"));
    let ps = DcMessage::PairStart {
        method: "token".into(),
        a: a_b64,
    };
    dc.send_text(&serde_json::to_string(&ps).unwrap(), TIMEOUT)
        .await
        .expect("send pair-start");

    let srp_msg = wait_dc_json(&mut interesting_rx, "pair-srp").await;
    assert_eq!(
        srp_msg["type"], "pair-srp",
        "expected pair-srp, got {srp_msg}"
    );
    let salt = srp_msg["salt"].as_str().expect("salt").to_string();
    let b = srp_msg["b"].as_str().expect("b").to_string();
    let binding = srp::channel_binding(&fp_host, &fp_phone);
    let proofs = srp::phone_finish(&a, &a_pub, &b, &salt, &token, &binding).expect("phone_finish");

    let pc_msg = DcMessage::PairConfirm {
        m1: srp::base64url_encode(&proofs.m1),
    };
    dc.send_text(&serde_json::to_string(&pc_msg).unwrap(), TIMEOUT)
        .await
        .expect("send pair-confirm");

    let paired = wait_dc_json(&mut interesting_rx, "paired").await;
    eprintln!("[e2e] stage: paired message received");
    assert_eq!(paired["type"], "paired", "expected paired, got {paired}");
    assert_eq!(paired["proto"], 2);
    assert_eq!(paired["control"], true);
    assert_eq!(
        paired["m2"].as_str(),
        Some(srp::base64url_encode(&proofs.m2).as_str()),
        "host m2 mismatch: SRP/通道绑定失效"
    );
    assert!(
        paired["session"].as_str().is_some(),
        "paired missing session"
    );
    assert!(paired["host"].is_object(), "paired missing host info");

    // 宿主状态里这台设备应为 paired
    let mut paired_in_status = false;
    for _ in 0..40 {
        let st = host.status.borrow().clone();
        if st.peers.iter().any(|p| p.state == "paired") {
            paired_in_status = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        paired_in_status,
        "device never reached paired in host status"
    );

    // ---- ping/pong（会话层心跳）----
    let ping = DcMessage::Ping { ts: Some(12345.0) };
    dc.send_text(&serde_json::to_string(&ping).unwrap(), TIMEOUT)
        .await
        .expect("send ping");
    let pong = wait_dc_json(&mut interesting_rx, "pong").await;
    eprintln!("[e2e] stage: pong received");
    assert_eq!(pong["type"], "pong", "expected pong, got {pong}");
    assert_eq!(pong["ts"], 12345.0);

    // ---- 输入路由：move 正常进路由器（无 error 回执），打爆速率桶后
    // 必须收到一条 rate-limited（路由器 → DC 的错误回执路径是活的）----
    for i in 0..(protocol::RATE_BURST as i32 + 40) {
        let mv = DcMessage::Move {
            x: (i % 100) as f64 / 100.0,
            y: 0.5,
        };
        dc.send_text(&serde_json::to_string(&mv).unwrap(), TIMEOUT)
            .await
            .expect("send move");
    }
    let limited = wait_dc_json(&mut interesting_rx, "rate-limited").await;
    eprintln!("[e2e] stage: rate-limited received");
    assert_eq!(
        limited["type"], "error",
        "expected error reply, got {limited}"
    );
    assert_eq!(limited["code"], "rate-limited");

    // ---- bye：干净断开，宿主清掉设备 ----
    let bye = DcMessage::Bye {
        reason: "e2e-done".into(),
    };
    dc.send_text(&serde_json::to_string(&bye).unwrap(), TIMEOUT)
        .await
        .expect("send bye");
    let mut cleaned = false;
    let mut events = host.events;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        // 排干宿主事件流（没人读时 note() 会不会堵住会话循环？）
        while let Ok(ev) = events.try_recv() {
            eprintln!("[e2e] host event: {ev:?}");
        }
        let st = host.status.borrow().clone();
        if st.peers.is_empty() {
            cleaned = true;
            break;
        }
        while let Ok(ev) = interesting_rx.try_recv() {
            eprintln!("[e2e] dc event after bye: {ev:?}");
        }
        eprintln!("[e2e] after bye, peers: {:?}", st.peers);
    }
    assert!(cleaned, "host still holds the device after bye");

    // ---- 收尾 ----
    cand_in.abort();
    cand_out.abort();
    client.stop().await;
    let _ = host.tx.send(super::host::HostCmd::Stop).await;
    lan_handle.abort();
}
