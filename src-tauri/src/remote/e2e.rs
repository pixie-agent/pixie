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

use super::host::{spawn_host, HostCmd, HostConfig};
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
        cloud_invalid: None,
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

/// 视频回归（「视频帧真的从宿主发出、真的被客户端收到/解出」）：
/// 宿主走生产 create_peer（VP8/H264 轨 + input DC），视图端建 recvonly 视频收流轨，
/// 两端同 global_api 引擎、127.0.0.1 ICE 直连。泵编码 60 帧图案写进轨道，收流端
/// 收 RTP：断言包数/字节/payload type；macOS 上再把 VP8 payload 解包解码，
/// 断言尺寸正确、画面非空白、两帧不同（方块在动）。跨平台部分（RTP 到达）
/// 不依赖 libvpx；解码断言只在 macOS 跑（其他平台发的是 H.264，交给桌面浏览器实测）。
#[test]
fn video_frames_flow_to_view_client() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(video_frames_flow_body());
    rt.shutdown_timeout(Duration::from_secs(15));
}

async fn video_frames_flow_body() {
    // 注意 ::webrtc（前置双冒号）指向外部 crate；不带双冒号的 webrtc 是本仓库
    // 的 remote::webrtc 模块（global_api/create_peer 都来自它）。
    use ::webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
    use ::webrtc::peer_connection::configuration::RTCConfiguration;
    use ::webrtc::peer_connection::sdp::sdp_type::RTCSdpType;
    use ::webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
    use ::webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
    use ::webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
    use ::webrtc::rtp_transceiver::RTCRtpTransceiverInit;
    use ::webrtc::track::track_remote::TrackRemote;
    use openh264::formats::YUVSource as _;

    let api = webrtc::global_api().expect("global api");

    // ---- 宿主端：生产 create_peer（真实轨道 + DataChannel）----
    let (ev_tx, mut ev_rx) = mpsc::channel(512);
    let mut host = webrtc::create_peer(&api, Vec::new(), ev_tx)
        .await
        .expect("host peer");
    let offer = host.make_offer().await.expect("make offer");
    // offer 里必须有视频 m-line 且列出平台编码（macOS: H264+VP8，其他: H264）
    assert!(offer.contains("m=video"), "offer missing video m-line");
    #[cfg(target_os = "macos")]
    assert!(
        offer.contains("VP8/90000"),
        "macOS offer should advertise VP8"
    );

    // ---- 视图端：recvonly 视频收流轨 + on_track 捕获 TrackRemote ----
    let viewer = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers: Vec::new(),
            ..Default::default()
        })
        .await
        .expect("viewer pc"),
    );
    viewer
        .add_transceiver_from_kind(
            RTPCodecType::Video,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                send_encodings: Vec::new(),
            }),
        )
        .await
        .expect("viewer transceiver");

    let (track_tx, mut track_rx) = mpsc::channel::<Arc<TrackRemote>>(1);
    viewer.on_track(Box::new(move |track: Arc<TrackRemote>, _r, _t| {
        let tx = track_tx.clone();
        Box::pin(async move {
            let _ = tx.send(track).await;
        })
    }));

    // ---- offer/answer 交换（在把 host 装进互斥锁之前做完 &mut 的事）----
    let mut offer_desc = RTCSessionDescription::default();
    offer_desc.sdp_type = RTCSdpType::Offer;
    offer_desc.sdp = offer.clone();
    viewer
        .set_remote_description(offer_desc)
        .await
        .expect("viewer set offer");
    let answer = viewer.create_answer(None).await.expect("viewer answer");
    let mut local = RTCSessionDescription::default();
    local.sdp_type = RTCSdpType::Answer;
    local.sdp = answer.sdp.clone();
    viewer
        .set_local_description(local)
        .await
        .expect("viewer set answer");
    host.set_answer(answer.sdp).await.expect("host set answer");

    let host = Arc::new(tokio::sync::Mutex::new(host));

    // 视图端候选 → 宿主
    {
        let host = host.clone();
        viewer.on_ice_candidate(Box::new(move |c| {
            let host = host.clone();
            Box::pin(async move {
                if let Some(c) = c {
                    if let Ok(init) = c.to_json() {
                        if let Ok(mut host) = host.try_lock() {
                            let _ = host
                                .add_remote_candidate(
                                    init.candidate,
                                    init.sdp_mid,
                                    init.sdp_mline_index,
                                )
                                .await;
                        }
                    }
                }
            })
        }));
    }

    // 宿主候选 → 视图端；connected 置位
    let (connected_tx, mut connected_rx) = mpsc::channel::<()>(1);
    {
        let viewer = viewer.clone();
        tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    PeerEvent::Candidate {
                        candidate,
                        sdp_mid,
                        sdp_mline_index,
                    } => {
                        let _ = viewer
                            .add_ice_candidate(RTCIceCandidateInit {
                                candidate,
                                sdp_mid,
                                sdp_mline_index,
                                ..Default::default()
                            })
                            .await;
                    }
                    PeerEvent::ConnectionState { state } if state == "connected" => {
                        let _ = connected_tx.send(()).await;
                    }
                    _ => {}
                }
            }
        });
    }

    // ---- 等 ICE/DTLS 连通 ----
    tokio::time::timeout(Duration::from_secs(30), connected_rx.recv())
        .await
        .expect("timeout waiting ice connected")
        .expect("connected channel closed");
    eprintln!("[video-e2e] stage: ice connected");

    // ---- 泵：编码 60 帧图案写进轨道（与 spawn_video_pump 同一条编码路径）----
    const W: u32 = 320;
    const H: u32 = 240;
    let mut encoder = super::encoder::new_encoder(W, H).expect("video encoder");
    let pattern = super::encoder::PatternSource::new(W, H);
    let pump_host = host.clone();
    let pump = tokio::spawn(async move {
        for i in 0..60u64 {
            let frame = pattern.frame_at_ms(i * 33);
            let first = i == 0;
            let data = match &mut encoder {
                super::encoder::VideoEncoder::H264(e) => e
                    .encode(&frame)
                    .map(|s| s.to_vec())
                    .map_err(|e| e.to_string()),
                #[cfg(target_os = "macos")]
                super::encoder::VideoEncoder::Vp8(e) => {
                    let planes = super::vpx::YuvPlanes {
                        y: frame.y(),
                        u: frame.u(),
                        v: frame.v(),
                        width: W as usize,
                        height: H as usize,
                    };
                    e.encode(&planes, first).map(|(b, _)| b)
                }
            };
            if let Ok(data) = data {
                if !data.is_empty() {
                    if let Ok(host) = pump_host.try_lock() {
                        let _ = host.write_video(data, Duration::from_millis(33)).await;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
    });

    // ---- 收流：读 RTP 包，聚合 payload ----
    let track = tokio::time::timeout(Duration::from_secs(10), track_rx.recv())
        .await
        .expect("timeout waiting on_track")
        .expect("track channel closed");
    eprintln!(
        "[video-e2e] stage: on_track pt={} ssrc={}",
        track.payload_type(),
        track.ssrc()
    );

    let reader = tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        let mut packets = 0usize;
        let mut total = 0usize;
        let mut first_pt = track.payload_type();
        let end = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < end && packets < 200 {
            let read = tokio::time::timeout(Duration::from_secs(2), track.read(&mut buf)).await;
            let Ok(Ok((pkt, _attrs))) = read else {
                break;
            };
            first_pt = pkt.header.payload_type;
            total += pkt.payload.len();
            payloads.push(pkt.payload.to_vec());
            packets += 1;
        }
        (payloads, packets, total, first_pt)
    });
    let _ = pump.await;
    let (payloads, packets, total, pt) = tokio::time::timeout(Duration::from_secs(10), reader)
        .await
        .expect("reader timeout")
        .expect("reader task panicked");
    eprintln!("[video-e2e] result: packets={packets} bytes={total} pt={pt}");
    assert!(
        packets >= 20,
        "宿主只发出了 {packets} 个 RTP 包：视频帧没有真正发出去"
    );
    // 320x240 的图案大部分是平滑渐变，VP8 delta 帧很小（~150B/帧）；
    // 阈值只用来排除「连接活着但根本没有媒体流」的空转场景。
    assert!(total > 5_000, "RTP 字节量过小（{total}）：画面可能是空的");
    let expected_pt = if cfg!(target_os = "macos") { 96 } else { 102 };
    assert_eq!(
        pt, expected_pt,
        "payload type 不是本平台编码（macos=VP8/96, 其他=H264/102）"
    );

    // ---- macOS：解包 + 解码，画面必须非空白且在动 ----
    #[cfg(target_os = "macos")]
    {
        use rtp::codecs::vp8::Vp8Packet;
        use rtp::packetizer::Depacketizer;

        let mut dec = super::vpx::Vp8Decoder::new().expect("vpx decoder");
        let mut frames: Vec<Vec<u8>> = Vec::new();
        let mut cur: Vec<u8> = Vec::new();
        let mut dep = Vp8Packet::default();
        for payload in &payloads {
            let p = bytes::Bytes::from(payload.clone());
            let body = match dep.depacketize(&p) {
                Ok(b) => b,
                Err(_) => continue,
            };
            if (p[0] & 0x10) != 0 && !cur.is_empty() {
                frames.push(std::mem::take(&mut cur)); // S=1：上一帧结束
            }
            cur.extend_from_slice(&body);
        }
        if !cur.is_empty() {
            frames.push(cur);
        }
        eprintln!("[video-e2e] vp8 frames reassembled: {}", frames.len());
        assert!(
            frames.len() >= 10,
            "VP8 帧重组只有 {} 帧：分片/关键帧链路可能有问题",
            frames.len()
        );

        // a = 首帧，b = 最新帧：相邻两帧图案可能一模一样（方块 1 秒动一格），
        // 与首帧比要跨至少一秒。
        let mut a: Option<super::vpx::DecodedFrame> = None;
        let mut b: Option<super::vpx::DecodedFrame> = None;
        for f in &frames {
            if let Some(img) = dec.decode(f).expect("vp8 decode") {
                if a.is_none() {
                    a = Some(img.clone());
                }
                b = Some(img);
            }
        }
        let decoded = [a, b];
        let Some(a) = decoded[0].as_ref() else {
            panic!("VP8 解码器一帧都没解出来：宿主发的帧解不出画面");
        };
        assert_eq!(a.width, W, "解码宽度和编码不一致");
        assert_eq!(a.height, H, "解码高度和编码不一致");
        let mean = a.y.iter().map(|&b| b as u64).sum::<u64>() as f64 / a.y.len() as f64;
        assert!(
            mean > 10.0 && mean < 245.0,
            "解出的画面像空白（纯黑/纯白）：mean={mean}"
        );
        if let Some(b) = decoded[1].as_ref() {
            let diff =
                a.y.iter()
                    .zip(b.y.iter())
                    .filter(|(x, y)| x.abs_diff(**y) > 8)
                    .count();
            assert!(
                diff > a.y.len() / 100,
                "解出的两帧一样（diff={diff}）：画面没有动"
            );
        }
        eprintln!("[video-e2e] vp8 decode ok: 画面非空白且在动");
    }
}

/// 云端配置无效（复核补充项）：真实 spawn_host 走一遍 Invalid 路径——云端
/// 状态必须是 failed + 原因键（状态栏「连不上 + 原因」的数据来源），不进
/// 连接循环，LAN 信令照常起（此处指向未监听端口，保持 connecting）。
#[test]
fn host_cloud_invalid_shows_failed_with_reason() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let handle = spawn_host(HostConfig {
            room: new_room_id(),
            credential: new_host_credential(),
            name: "e2e-invalid".into(),
            control: true,
            turn: None,
            signal_url: "ws://127.0.0.1:1/signal?r=x&role=host&h=x&v=2&name=e2e-invalid".into(),
            display: protocol::DisplayGeom {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
            },
            pairing: Pairing::new(),
            ticket_slot: None,
            cloud_signal: None,
            cloud_invalid: Some("short-key"),
            clipboard: false, // 红线：测试不碰系统剪贴板
            clipboard_push: false,
            files: true,
            use_screen: false,
            injector_path: None,
            injector_dry_run: true,
        })
        .expect("spawn host");
        let st = handle.status.borrow().clone();
        assert!(st.running);
        assert_eq!(st.cloud, "failed", "配置无效的云端必须直接 failed");
        assert_eq!(
            st.cloud_reason.as_deref(),
            Some("short-key"),
            "原因键必须透传给 UI"
        );
        assert_eq!(st.signal, "connecting", "LAN 信令不受云端配置影响");
        let _ = handle.tx.send(HostCmd::Stop).await;
    });
    rt.shutdown_timeout(Duration::from_secs(15));
}

/// 起宿主（生产模式：DEV_SAFE 未设）后 HostStatus 必须带上权限状态：
/// - screen：use_screen=false → 画面源 "off"（macOS 按纯函数决策）。复核改
///   法：不再按本机预检分支（已授权机器会真采屏，测试机上跑了真截图），
///   也绝不触发采集——字段仍然必须从泵的 watch 如实上报，不许可造什么
///   「看起来正常」的值（缺权限 ≠ 图案的语义由 video_source_plan 与
///   capture.rs 的诚实预检测试覆盖）。
/// - accessibility：没配辅助进程 → "not-installed"（安装不完整，不是授权
///   问题——不能显示成「还没授权」误导用户去点「去授权」，复核第 5 组）。
///
/// 红线：cargo test 路径只做预检（查询），绝不触发系统授权弹窗；宿主指向
/// 未监听端口，不碰 18990、不写真实数据目录。
#[test]
fn host_status_carries_permission_states() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let handle = spawn_host(HostConfig {
            room: new_room_id(),
            credential: new_host_credential(),
            name: "e2e-perm".into(),
            control: true,
            turn: None,
            signal_url: "ws://127.0.0.1:1/signal?r=x&role=host&h=x&v=2&name=e2e-perm".into(),
            display: protocol::DisplayGeom {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
            },
            pairing: Pairing::new(),
            ticket_slot: None,
            cloud_signal: None,
            cloud_invalid: None,
            clipboard: false, // 红线：测试不碰系统剪贴板
            clipboard_push: false,
            files: true,
            use_screen: false, // 不采屏：任何机器上都不碰权限、不截图（红线）
            injector_path: None,
            injector_dry_run: false,
        })
        .expect("spawn host");
        let st = handle.status.borrow().clone();
        // use_screen=false → off（不依赖本机权限，全平台都成立）；非 macOS
        // 没有采集实现且非 DEV_SAFE → unavailable（不再谎报图案，复核第 5 组）。
        #[cfg(target_os = "macos")]
        let expected_screen = "off";
        #[cfg(not(target_os = "macos"))]
        let expected_screen = "unavailable";
        assert_eq!(
            st.screen, expected_screen,
            "宿主状态必须如实反映画面源（不许伪造一个「看起来正常」的值）"
        );
        assert_eq!(
            st.accessibility, "not-installed",
            "没配辅助进程是安装问题，必须是 not-installed（不能误导去授权，复核第 5 组）"
        );
        let _ = handle.tx.send(HostCmd::Stop).await;
    });
    rt.shutdown_timeout(Duration::from_secs(15));
}
