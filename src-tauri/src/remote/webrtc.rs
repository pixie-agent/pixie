//! 每台设备一条 PeerConnection（p2p-screen 渲染进程那一角的 Rust 版）。
//!
//! 宿主角色：建 DataChannel "input"（有序可靠）+ H264 视频轨，发 offer，收 answer，
//! 双向 trickle ICE。命令/事件经 mpsc 与宿主会话层交接。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_VP8};
use webrtc::api::{APIBuilder, API};
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::ice_transport::ice_gathering_state::RTCIceGatheringState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::sdp_type::RTCSdpType;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

pub const INPUT_CHANNEL: &str = "input";

/// 发给设备的 WebRTC 命令。
pub enum PeerCmd {
    Answer {
        sdp: String,
    },
    Candidate {
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    },
    Send {
        text: String,
    },
    Close,
}

/// PeerConnection 回给宿主的事件。
#[derive(Debug)]
pub enum PeerEvent {
    Offer {
        sdp: String,
    },
    Candidate {
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    },
    DcOpen,
    DcMessage {
        text: String,
    },
    ConnectionState {
        state: String,
    },
    Closed,
}

#[derive(Clone)]
pub struct PeerWorker {
    pc: Arc<RTCPeerConnection>,
    video: Arc<TrackLocalStaticSample>,
    input: Option<Arc<RTCDataChannel>>,
    /// gather 期间见到 relay 候选置位（TURN 分配成功的唯一证据）。
    relay_seen: Arc<std::sync::atomic::AtomicBool>,
}

impl PeerWorker {
    /// 视频轨句柄：视频泵任务用它写帧。
    pub fn video(&self) -> Arc<TrackLocalStaticSample> {
        self.video.clone()
    }

    /// 等 ICE 收集完成（最多 `ms` 毫秒），返回期间是否见到 relay 候选。
    /// 免费公共 TURN 偶发分配失败：收集完成却没有 relay 候选 = 分配失败。
    pub async fn has_relay_after_gather(&self, ms: u64) -> bool {
        use std::sync::atomic::Ordering;
        let started = std::time::Instant::now();
        loop {
            if self.relay_seen.load(Ordering::Relaxed) {
                return true;
            }
            if self.pc.ice_gathering_state() == RTCIceGatheringState::Complete {
                return self.relay_seen.load(Ordering::Relaxed);
            }
            if started.elapsed() >= Duration::from_millis(ms) {
                return self.relay_seen.load(Ordering::Relaxed);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// mDNS 候选（`….local`）用系统解析器换成真实 IP；解析失败原样返回
/// （让 webrtc-rs 自己的组播解析兜底）。
async fn resolve_mdns_candidate(candidate: &str) -> String {
    if !candidate.contains(".local") {
        return candidate.to_string();
    }
    let body = candidate.strip_prefix("candidate:").unwrap_or(candidate);
    let parts: Vec<&str> = body.split_whitespace().collect();
    if parts.len() < 6 {
        return candidate.to_string();
    }
    let (addr, port) = (parts[4], parts[5]);
    if !addr.ends_with(".local") {
        return candidate.to_string();
    }
    let Ok(port) = port.parse::<u16>() else {
        return candidate.to_string();
    };
    match tokio::net::lookup_host((addr, port)).await {
        Ok(mut addrs) => {
            if let Some(sa) = addrs.next() {
                log::info!("[remote] mDNS {} -> {}", addr, sa.ip());
                return candidate.replace(addr, &sa.ip().to_string());
            }
        }
        Err(e) => log::warn!("[remote] mDNS resolve {addr} failed: {e}"),
    }
    candidate.to_string()
}

/// 宿主发送轨道用的编码 capability：macOS 上发 VP8（Android WebView 没有
/// 可靠的 WebRTC H.264 软解，VP8 是它唯一稳定基线；桌面浏览器也全支持），
/// 其他平台保持 H.264（openh264 路径不变）。
#[cfg(target_os = "macos")]
pub const HOST_VIDEO_MIME: &str = MIME_TYPE_VP8;
#[cfg(not(target_os = "macos"))]
pub const HOST_VIDEO_MIME: &str = MIME_TYPE_H264;

/// 全局 API（共享 MediaEngine + 默认拦截器）。
pub fn global_api() -> Result<API, String> {
    let mut m = MediaEngine::default();
    // 只注册一种视频编码：H264 constrained-baseline、packetization-mode=1。
    // 不要 register_default_codecs()：它把 4 种 H264 参数组合都放进 offer，
    // 而轨道的 capability 不带 fmtp，codec_parameters_fuzzy_search 会按 offer
    // 清单顺序绑到第一个 H264（42001f）上；Safari/WKWebView 的 answer 会把
    // 42001f 全部裁掉（只留 42e01f），宿主就一直在用一个浏览器没有解码器的
    // payload type 发包——字节在涨、帧永远是 0（2026-12-27 同机冒烟实测）。
    // openh264 输出就是 constrained baseline，42e01f 是双方都能接受的最大交集。
    m.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                        .to_owned(),
                rtcp_feedback: vec![
                    RTCPFeedback {
                        typ: "goog-remb".to_owned(),
                        parameter: "".to_owned(),
                    },
                    RTCPFeedback {
                        typ: "ccm".to_owned(),
                        parameter: "fir".to_owned(),
                    },
                    RTCPFeedback {
                        typ: "nack".to_owned(),
                        parameter: "".to_owned(),
                    },
                    RTCPFeedback {
                        typ: "nack".to_owned(),
                        parameter: "pli".to_owned(),
                    },
                ],
            },
            payload_type: 102,
            ..Default::default()
        },
        RTPCodecType::Video,
    )
    .map_err(|e| e.to_string())?;
    // macOS 额外注册 VP8：offer 的同一条 video m-line 里同时列出 H264 和 VP8，
    // 浏览器的 answer 只保留双方都支持的子集。宿主实际发送的编码由轨道
    // capability（VP8）在 bind 时定死——answer 里一定带着 VP8（WebView/
    // Chrome/Firefox/Safari 全支持），payload type 96。
    #[cfg(target_os = "macos")]
    m.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_VP8.to_owned(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line: "".to_owned(),
                rtcp_feedback: vec![
                    RTCPFeedback {
                        typ: "goog-remb".to_owned(),
                        parameter: "".to_owned(),
                    },
                    RTCPFeedback {
                        typ: "nack".to_owned(),
                        parameter: "".to_owned(),
                    },
                    RTCPFeedback {
                        typ: "nack".to_owned(),
                        parameter: "pli".to_owned(),
                    },
                ],
            },
            payload_type: 96,
            ..Default::default()
        },
        RTPCodecType::Video,
    )
    .map_err(|e| e.to_string())?;
    let registry = Registry::new();
    // 宿主候选一律真实 IP（QueryOnly：本地候选用 IP、接受对端 mDNS 名）。
    // WKWebView 的 mDNS 解析路径在本机不可靠，mDNS 候选会让对端连不上。
    let mut se = webrtc::api::setting_engine::SettingEngine::default();
    se.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::QueryOnly);
    // 只收 IPv4：本机有 Cloudflare WARP 隧道，IPv6 路径会经隧道 NAT，
    // ICE 校验的源地址对不上；局域网/同机直连都走 IPv4（libdatachannel
    // 宿主与 WKWebView 互通已验证的路径）。Tcp4 只是「接受对端 TCP 候选」
    // （WKWebView 会发）；本 crate 的 TCP 候选收集没实现（webrtc-ice 0.13
    // ice_gatherer.rs 里是 TODO 桩），宿主不会产出 TCP 候选。
    se.set_network_types(vec![
        webrtc::ice::network_type::NetworkType::Udp4,
        webrtc::ice::network_type::NetworkType::Tcp4,
    ]);
    // 带上 127.0.0.1 候选：同机查看（控制端与宿主在同一台机器）时，它是
    // 对端唯一能稳定发到我们 socket 的地址——WARP+mDNS 环境下 LAN/WARP
    // 候选的绑定包到不了（排障记录见 docs/remote-desktop.md）。注意 Safari
    // 按 WebRTC 规范忽略 loopback 对，这条候选实际由 TURN 中继兜底；
    // 远端设备会自然忽略这条不可达候选。
    se.set_include_loopback_candidate(true);
    Ok(APIBuilder::new()
        .with_setting_engine(se)
        .with_media_engine(m)
        .with_interceptor_registry(registry)
        .build())
}

/// 默认关闭的测试开关：`PIXIE_REMOTE_ICE_RELAY_ONLY=1` 时 ICE 只收集中继候选
/// （等价于浏览器侧 `iceTransportPolicy: "relay"`），用于只走 TURN 的连通性验证。
/// 注意：只对 UDP TURN 生效——webrtc-rs 0.13 的 gather_candidates_relay 只实现
/// 了 UDP（TCP 分支在 webrtc-ice 的 TODO 里），TCP/443/5349 无候选。
fn ice_transport_policy() -> RTCIceTransportPolicy {
    if std::env::var("PIXIE_REMOTE_ICE_RELAY_ONLY").as_deref() == Ok("1") {
        RTCIceTransportPolicy::Relay
    } else {
        RTCIceTransportPolicy::All
    }
}

/// 建一条 PeerConnection：DataChannel "input" + H264 视频轨；事件经 events 发出。
pub async fn create_peer(
    api: &API,
    ice_servers: Vec<RTCIceServer>,
    events: mpsc::Sender<PeerEvent>,
) -> Result<PeerWorker, String> {
    let config = RTCConfiguration {
        ice_servers,
        ice_transport_policy: ice_transport_policy(),
        ..Default::default()
    };
    let pc = Arc::new(
        api.new_peer_connection(config)
            .await
            .map_err(|e| e.to_string())?,
    );

    // trickle ICE：候选逐条转发给手机（协议 3.2）。webrtc-rs 的回调是同步闭包：try_send，通道满就丢。
    let relay_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ev = events.clone();
    let relay_flag = relay_seen.clone();
    pc.on_ice_candidate(Box::new(
        move |c: Option<webrtc::ice_transport::ice_candidate::RTCIceCandidate>| {
            let ev = ev.clone();
            let relay_flag = relay_flag.clone();
            Box::pin(async move {
                if let Some(c) = c {
                    if c.typ == RTCIceCandidateType::Relay {
                        // TURN 分配成功的证据（has_relay_after_gather 读它）
                        relay_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    log::info!(
                        "[remote] local candidate: {} {} {}:{} ({} ...)",
                        c.typ,
                        c.protocol,
                        c.address,
                        c.port,
                        &c.to_json().map(|i| i.candidate).unwrap_or_default()
                            [..40.min(c.to_json().map(|i| i.candidate).unwrap_or_default().len())]
                    );
                    if let Ok(init) = c.to_json() {
                        let _ = ev.try_send(PeerEvent::Candidate {
                            candidate: init.candidate,
                            sdp_mid: init.sdp_mid,
                            sdp_mline_index: init.sdp_mline_index,
                        });
                    }
                }
            })
        },
    ));

    let ev2 = events.clone();
    pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
        let ev = ev2.clone();
        Box::pin(async move {
            let _ = ev.try_send(PeerEvent::ConnectionState {
                state: s.to_string(),
            });
        })
    }));

    // 宿主建 DataChannel（协议 5.1：label "input"，有序可靠）
    let dc_init = webrtc::data_channel::data_channel_init::RTCDataChannelInit {
        ordered: Some(true),
        ..Default::default()
    };
    let input = pc
        .create_data_channel(INPUT_CHANNEL, Some(dc_init))
        .await
        .map_err(|e| e.to_string())?;

    let ev3 = events.clone();
    input.on_open(Box::new(move || {
        let ev = ev3.clone();
        Box::pin(async move {
            let _ = ev.try_send(PeerEvent::DcOpen);
        })
    }));
    let ev4 = events.clone();
    input.on_message(Box::new(move |msg: DataChannelMessage| {
        let ev = ev4.clone();
        Box::pin(async move {
            if msg.is_string {
                if let Ok(text) = String::from_utf8(msg.data.to_vec()) {
                    let _ = ev.try_send(PeerEvent::DcMessage { text });
                }
            }
        })
    }));
    let ev5 = events.clone();
    input.on_close(Box::new(move || {
        let ev = ev5.clone();
        Box::pin(async move {
            let _ = ev.try_send(PeerEvent::ConnectionState {
                state: "dc-closed".to_string(),
            });
        })
    }));

    // 视频轨。capability 决定 bind 时选的打包器和 payload type（见 HOST_VIDEO_MIME）。
    let video = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: HOST_VIDEO_MIME.to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "pixie".to_owned(),
    ));
    pc.add_track(Arc::clone(&video) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .map_err(|e| e.to_string())?;

    Ok(PeerWorker {
        pc,
        video,
        input: Some(input),
        relay_seen,
    })
}

/// 控制端（answerer）侧的 PeerConnection：不建 DataChannel（由对端的 offer
/// 带过来，on_data_channel 回调接管），不外发视频轨（收流）。其余与宿主一致。
pub async fn create_peer_answerer(
    api: &API,
    ice_servers: Vec<RTCIceServer>,
    events: mpsc::Sender<PeerEvent>,
) -> Result<(PeerWorker, AnswererDc), String> {
    let config = RTCConfiguration {
        ice_servers,
        ice_transport_policy: ice_transport_policy(),
        ..Default::default()
    };
    let pc = Arc::new(
        api.new_peer_connection(config)
            .await
            .map_err(|e| e.to_string())?,
    );

    let ev = events.clone();
    pc.on_ice_candidate(Box::new(
        move |c: Option<webrtc::ice_transport::ice_candidate::RTCIceCandidate>| {
            let ev = ev.clone();
            Box::pin(async move {
                if let Some(c) = c {
                    if let Ok(init) = c.to_json() {
                        let _ = ev.try_send(PeerEvent::Candidate {
                            candidate: init.candidate,
                            sdp_mid: init.sdp_mid,
                            sdp_mline_index: init.sdp_mline_index,
                        });
                    }
                }
            })
        },
    ));

    let ev2 = events.clone();
    pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
        let ev = ev2.clone();
        Box::pin(async move {
            let _ = ev.try_send(PeerEvent::ConnectionState {
                state: s.to_string(),
            });
        })
    }));

    // 对端（宿主）建的 DataChannel 在这里出现
    let dc_slot: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let ev3 = events.clone();
    let slot_for_cb = dc_slot.clone();
    pc.on_data_channel(Box::new(
        move |dc: Arc<webrtc::data_channel::RTCDataChannel>| {
            let ev = ev3.clone();
            let slot = slot_for_cb.clone();
            Box::pin(async move {
                if dc.label() == INPUT_CHANNEL {
                    let ev_open = ev.clone();
                    let ev_msg = ev.clone();
                    let ev_sig = ev.clone();
                    dc.on_open(Box::new(move || {
                        let ev = ev_open.clone();
                        Box::pin(async move {
                            let _ = ev.try_send(PeerEvent::DcOpen);
                        })
                    }));
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        let ev = ev_msg.clone();
                        Box::pin(async move {
                            if msg.is_string {
                                if let Ok(text) = String::from_utf8(msg.data.to_vec()) {
                                    let _ = ev.try_send(PeerEvent::DcMessage { text });
                                }
                            }
                        })
                    }));
                    *slot.lock().await = Some(dc);
                    let _ = ev_sig.try_send(PeerEvent::DcOpen); // on_open 有时不触发，双保险
                }
            })
        },
    ));

    // 收流轨占位（不 add_track：answer 的方向由远端 offer 决定）
    let video = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: HOST_VIDEO_MIME.to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "pixie-viewer".to_owned(),
    ));

    Ok((
        PeerWorker {
            pc,
            video,
            input: None,
            relay_seen: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
        AnswererDc { inner: dc_slot },
    ))
}

/// 控制端侧的 DataChannel 发送句柄：宿主建的 "input" 通道在 on_data_channel
/// 里出现并打开后才能发（PeerWorker 自身的 input 在 answerer 侧始终是 None）。
#[derive(Clone)]
pub struct AnswererDc {
    inner: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
}

impl AnswererDc {
    /// 等通道出现并打开（最多 timeout），然后发一条文本帧。
    pub async fn send_text(&self, text: &str, timeout: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let guard = self.inner.lock().await;
            if let Some(dc) = guard.as_ref() {
                if dc.ready_state() == RTCDataChannelState::Open {
                    return dc
                        .send_text(text.to_string())
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string());
                }
            }
            drop(guard);
            if tokio::time::Instant::now() >= deadline {
                return Err("input channel not open".to_string());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl PeerWorker {
    /// 控制端：set 远端 offer、建并 set 本地 answer，返回 answer SDP（含指纹）。
    pub async fn answer_offer(&mut self, offer_sdp: String) -> Result<String, String> {
        let mut offer = RTCSessionDescription::default();
        offer.sdp_type = RTCSdpType::Offer;
        offer.sdp = offer_sdp;
        self.pc
            .set_remote_description(offer)
            .await
            .map_err(|e| e.to_string())?;
        let answer = self
            .pc
            .create_answer(None)
            .await
            .map_err(|e| e.to_string())?;
        let mut local = RTCSessionDescription::default();
        local.sdp_type = RTCSdpType::Answer;
        local.sdp = answer.sdp.clone();
        self.pc
            .set_local_description(local)
            .await
            .map_err(|e| e.to_string())?;
        Ok(answer.sdp)
    }

    /// 生成 offer 并开始收集候选（trickle）。
    pub async fn make_offer(&mut self) -> Result<String, String> {
        let offer = self
            .pc
            .create_offer(None)
            .await
            .map_err(|e| e.to_string())?;
        self.pc
            .set_local_description(offer)
            .await
            .map_err(|e| e.to_string())?;
        let desc = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| "no local description".to_string())?;
        Ok(desc.sdp.to_string())
    }

    pub async fn set_answer(&mut self, sdp: String) -> Result<(), String> {
        let mut desc = RTCSessionDescription::default();
        desc.sdp_type = RTCSdpType::Answer;
        desc.sdp = sdp;
        self.pc
            .set_remote_description(desc)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn add_remote_candidate(
        &mut self,
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    ) -> Result<(), String> {
        log::info!(
            "[remote] remote candidate: {}",
            &candidate[..candidate.len().min(80)]
        );
        // Safari/WKWebView 的 host 候选一律是 mDNS 名。webrtc-rs 自己的原始
        // 组播解析在本机不等 mDNSResponder 的应答；系统解析器（getaddrinfo）
        // 是可靠路径 —— libdatachannel（p2p-screen 宿主）就是这样解析成功的。
        let candidate = resolve_mdns_candidate(&candidate).await;
        let cand = webrtc::ice_transport::ice_candidate::RTCIceCandidateInit {
            candidate,
            sdp_mid,
            sdp_mline_index,
            ..Default::default()
        };
        self.pc
            .add_ice_candidate(cand)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn send_text(&self, text: &str) -> Result<(), String> {
        let dc = self
            .input
            .as_ref()
            .ok_or_else(|| "input channel gone".to_string())?;
        if dc.ready_state() != RTCDataChannelState::Open {
            return Err("input channel not open".to_string());
        }
        dc.send_text(text.to_string())
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// 写一帧视频样本（H264 Annex-B 或 VP8 帧字节，与 HOST_VIDEO_MIME 对应）。
    pub async fn write_video(&self, data: Vec<u8>, duration: Duration) -> Result<(), String> {
        let sample = webrtc::media::Sample {
            data: data.into(),
            duration,
            timestamp: std::time::UNIX_EPOCH,
            packet_timestamp: 0,
            prev_dropped_packets: 0,
            prev_padding_packets: 0,
        };
        self.video
            .write_sample(&sample)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn close(&self) {
        let _ = self.pc.close().await;
    }
}

/// SDP 里的 DTLS 指纹（协议第 4 节：所有行必须一致）。
pub fn dtls_fingerprint_of(sdp: &str) -> Option<String> {
    crate::remote::protocol::dtls_fingerprint(sdp)
}
