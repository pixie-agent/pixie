//! H.264 编码与视频泵。
//!
//! 画面源二选一（`use_screen`）：
//! - **真实采集**（macOS）：[`super::capture`] 的 ScreenCaptureKit 截图轮询，
//!   生产默认走这条；无权限/老系统/超时自动退回图案。
//! - **测试图案**：直接在 YUV 里画渐变 + 移动的方块（不需要屏幕录制权限），
//!   DEV_SAFE=1 或采集不可用时用——方块每秒移动一格并带秒数条纹，
//!   查看端能看到方块在动就说明编码、RTP 打包和解码都通了。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod};
use openh264::formats::YUVSource;
use tokio::sync::mpsc;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

/// 一帧 YUV420（实现 openh264 的 YUVSource）。图案源与真实采集共用这个载体。
pub struct PatternFrame {
    width: usize,
    height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl PatternFrame {
    /// 真实采集（capture.rs）用：装进一份已经转换好的 I420 平面。
    pub(crate) fn from_yuv_planes(
        width: usize,
        height: usize,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    ) -> Self {
        Self {
            width,
            height,
            y,
            u,
            v,
        }
    }
}

impl YUVSource for PatternFrame {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }
    fn y(&self) -> &[u8] {
        &self.y
    }
    fn u(&self) -> &[u8] {
        &self.u
    }
    fn v(&self) -> &[u8] {
        &self.v
    }
}

/// 测试图案源：对角渐变背景 + 每秒走一格的白方块 + 黑色秒数条纹。
pub struct PatternSource {
    width: usize,
    height: usize,
}

impl PatternSource {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width: width as usize,
            height: height as usize,
        }
    }

    /// `ms` 是启动以来经过的毫秒数：方块按整秒跳格、秒内平滑滑动。
    pub fn frame_at_ms(&self, ms: u64) -> PatternFrame {
        let w = self.width;
        let h = self.height;
        let sec = (ms / 1000) as usize;
        let phase = (ms % 1000) as f64 / 1000.0;
        let box_w = (w / 6).max(16);
        let box_h = (h / 6).max(16);
        let step_x = (sec * 7) % (w.saturating_sub(box_w).max(1));
        let step_y = (sec * 5) % (h.saturating_sub(box_h).max(1));
        let bx = (step_x as f64 + phase * 7.0) as usize;
        let by = (step_y as f64 + phase * 5.0) as usize;
        let mut y = vec![0u8; w * h];
        for row in 0..h {
            let in_box_y = row >= by && row < by + box_h;
            for col in 0..w {
                let val = if in_box_y && col >= bx && col < bx + box_w {
                    // 白块 + 黑条纹（每 16 像素一道；数条纹 = 数秒数）
                    if ((col + row) / 16) % 2 == 0 {
                        235
                    } else {
                        60
                    }
                } else {
                    let base = (col * 255 / w.max(1)) as u32 + (row * 64 / h.max(1)) as u32;
                    let breath = ((sec % 4) * 20) as u32;
                    (base.saturating_sub(breath)).min(200) as u8
                };
                y[row * w + col] = val;
            }
        }
        // UV 平面：背景中性色（128,128），方块区域偏蓝（90,200）
        let cw = w / 2;
        let ch = h / 2;
        let mut u = vec![128u8; cw * ch];
        let mut v = vec![128u8; cw * ch];
        for r in 0..ch {
            for c in 0..cw {
                let col = c * 2;
                let row = r * 2;
                if col >= bx && col < bx + box_w && row >= by && row < by + box_h {
                    let idx = r * cw + c;
                    u[idx] = 90;
                    v[idx] = 200;
                }
            }
        }
        PatternFrame {
            width: w,
            height: h,
            y,
            u,
            v,
        }
    }
}

/// 在用的视频轨表：设备配对后加入，断开后移除。视频泵独立任务轮询这张表。
pub type TrackTable = Arc<Mutex<HashMap<String, Arc<TrackLocalStaticSample>>>>;

/// 起视频泵：按 fps 生成/编码一帧，写给表里的每条轨。
/// 生成+编码是阻塞活（openh264 同步压缩，一帧 720p 十几毫秒）：放专用
/// 阻塞线程，不占 tokio worker——这个 runtime 还跑着 agent IPC 和 WebRTC。
/// 编码帧经通道交给异步写轨任务；接收端消失（宿主停）时线程退出。
pub fn spawn_video_pump(
    tracks: TrackTable,
    width: u32,
    height: u32,
    fps: u32,
    use_screen: bool,
) -> tokio::task::JoinHandle<()> {
    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(4);
    let frame_ms = Duration::from_millis((1000 / fps.max(1) as u64).max(1));
    std::thread::spawn(move || {
        let mut encoder = match new_encoder() {
            Ok(e) => Some(e),
            Err(e) => {
                log::error!("[remote] H.264 编码器初始化失败，无视频：{e}");
                None
            }
        };
        // 真实采集只在 macOS 且 use_screen 时尝试；失败逐帧退回图案（见 capture.rs）。
        let screen = if use_screen {
            #[cfg(target_os = "macos")]
            {
                match crate::remote::capture::ScreenCapture::new(width, height) {
                    Ok(sc) => {
                        log::info!("[remote] ScreenCaptureKit 真采屏就绪（{width}x{height}）");
                        Some(sc)
                    }
                    Err(e) => {
                        log::warn!("[remote] 真采屏不可用，退回测试图案：{e}");
                        None
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = use_screen;
                None
            }
        } else {
            None
        };
        let pattern = PatternSource::new(width, height);
        let started = Instant::now();
        loop {
            std::thread::sleep(frame_ms);
            let Some(enc) = encoder.as_mut() else {
                continue;
            };
            let yuv = match screen {
                #[cfg(target_os = "macos")]
                Some(ref sc) => sc
                    .next_frame()
                    .unwrap_or_else(|| pattern.frame_at_ms(started.elapsed().as_millis() as u64)),
                #[cfg(not(target_os = "macos"))]
                Some(_) => unreachable!(),
                None => pattern.frame_at_ms(started.elapsed().as_millis() as u64),
            };
            let data = match enc.encode(&yuv) {
                Ok(stream) => stream.to_vec(),
                Err(_) => {
                    log::warn!("[remote] H.264 编码一帧失败");
                    continue;
                }
            };
            if data.is_empty() {
                continue;
            }
            if frame_tx.blocking_send(data).is_err() {
                return; // 写轨任务没了：宿主已停
            }
        }
    });
    tokio::spawn(async move {
        let duration = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        while let Some(data) = frame_rx.recv().await {
            let snapshot: Vec<Arc<TrackLocalStaticSample>> = tracks
                .lock()
                .map(|t| t.values().cloned().collect())
                .unwrap_or_default();
            for track in snapshot {
                let sample = webrtc::media::Sample {
                    data: data.clone().into(),
                    duration,
                    timestamp: std::time::UNIX_EPOCH,
                    packet_timestamp: 0,
                    prev_dropped_packets: 0,
                    prev_padding_packets: 0,
                };
                if let Err(e) = track.write_sample(&sample).await {
                    log::debug!("[remote] 写视频样本失败（设备可能刚断开）：{e}");
                }
            }
        }
    })
}

fn new_encoder() -> Result<Encoder, String> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(1_500_000))
        .max_frame_rate(FrameRate::from_hz(15.0))
        // 默认 0 = 只有第一帧是 IDR、之后全是 P 帧；观看端中途加入就永远解不出第一帧
        // （浏览器会发 PLI，但本宿主不响应）。2 秒一个 IDR，观看端最多 2 秒同步上画面。
        .intra_frame_period(IntraFramePeriod::from_num_frames(30));
    Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_frame_is_well_formed() {
        let src = PatternSource::new(320, 240);
        let f = src.frame_at_ms(0);
        assert_eq!(f.dimensions(), (320, 240));
        assert_eq!(f.y().len(), 320 * 240);
        assert_eq!(f.u().len(), 160 * 120);
        assert!(f.y().iter().any(|&b| b != 0));
        // 1.5 秒后的帧仍在合法范围
        let f2 = src.frame_at_ms(1500);
        assert_eq!(f2.dimensions(), (320, 240));
    }

    #[test]
    fn encoder_produces_annexb() {
        let mut enc = new_encoder().expect("encoder");
        let yuv = PatternSource::new(320, 240).frame_at_ms(0);
        let stream = enc.encode(&yuv).expect("encode");
        let data = stream.to_vec();
        assert!(data.len() > 8);
        assert!(
            data[0..4] == [0, 0, 0, 1] || data[0..3] == [0, 0, 1],
            "start code missing: {:x?}",
            &data[0..4]
        );
    }
}
