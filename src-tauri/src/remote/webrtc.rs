//! 每台设备一条 PeerConnection（p2p-screen 渲染进程那一角的 Rust 版）。
//!
//! 宿主角色：建 DataChannel "input"（有序可靠）+ H264 视频轨，发 offer，收 answer，
//! 双向 trickle ICE。命令/事件经 mpsc 与宿主会话层交接。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264};
use webrtc::api::{APIBuilder, API};
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::sdp_type::RTCSdpType;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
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
}

impl PeerWorker {
    /// 视频轨句柄：视频泵任务用它写帧。
    pub fn video(&self) -> Arc<TrackLocalStaticSample> {
        self.video.clone()
    }
}

/// 全局 API（共享 MediaEngine + 默认拦截器）。
pub fn global_api() -> Result<API, String> {
    let mut m = MediaEngine::default();
    m.register_default_codecs().map_err(|e| e.to_string())?;
    let registry = Registry::new();
    Ok(APIBuilder::new()
        .with_media_engine(m)
        .with_interceptor_registry(registry)
        .build())
}

/// 建一条 PeerConnection：DataChannel "input" + H264 视频轨；事件经 events 发出。
pub async fn create_peer(
    api: &API,
    ice_servers: Vec<RTCIceServer>,
    events: mpsc::Sender<PeerEvent>,
) -> Result<PeerWorker, String> {
    let config = RTCConfiguration {
        ice_servers,
        ..Default::default()
    };
    let pc = Arc::new(
        api.new_peer_connection(config)
            .await
            .map_err(|e| e.to_string())?,
    );

    // trickle ICE：候选逐条转发给手机（协议 3.2）。webrtc-rs 的回调是同步闭包：try_send，通道满就丢。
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

    // 视频轨（H264）
    let video = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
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
    })
}

impl PeerWorker {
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

    /// 写一帧 H264（Annex-B）样本。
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
