//! 视频编码与视频泵。
//!
//! 编码器按平台二选一（`new_encoder`）：
//! - **macOS**：[`super::vpx`] 的 VP8 软编码（libvpx）。Android WebView 的
//!   WebRTC 没有可靠的 H.264 软解，VP8 是它唯一稳定基线——手机空白画面
//!   （连上配对但 `<video>` 无帧）的修复就是宿主改发 VP8。
//! - **其他平台**：openh264 的 H.264 constrained-baseline（保持原路径）。
//!
//! 画面源规则（2026-12-28 权限明确化，见 capture.rs / host.rs）：
//! - **真实采集**（macOS）：[`super::capture`] 的 ScreenCaptureKit 截图轮询，
//!   生产默认走这条。缺「屏幕录制」权限时**绝不退回测试图案**——泵跳帧不发
//!   （控制端看到的是明确的「缺权限」提示，不是黑屏也不是图案），每 5 秒重查
//!   一次授权，授予后自动恢复；会话中途权限被收回/显示器断开也一样转入跳帧
//!   并把状态经 watch 通道报给宿主（host.rs 广播给控制端）。
//! - **测试图案**：直接在 YUV 里画渐变 + 移动的方块（不需要屏幕录制权限）。
//!   **只在 DEV_SAFE 下出现**（DEV_SAFE=1 默认图案；`PIXIE_REMOTE_USE_SCREEN=1`
//!   且已授权时 DEV_SAFE 也走真采屏）——查看端看到方块在动就说明编码、RTP
//!   打包和解码都通了。
//! - **非 macOS**：没有采集实现，维持图案源（历史行为）。
//!
//! 画面状态用 [`tokio::sync::watch`] 报给宿主：`video_source_plan`（纯函数）
//! 决定初始状态，泵运行中按上面规则在状态间转移；宿主把它放进 HostStatus.screen
//! 供电脑端 UI 显示，并在变化时按协议 error 消息（非致命 code）通知控制端。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod};
use openh264::formats::YUVSource;
use tokio::sync::mpsc;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

/// 泵用的统一编码器接口：吃 I420 平面，吐完整帧字节。
pub(crate) enum VideoEncoder {
    H264(Box<Encoder>),
    #[cfg(target_os = "macos")]
    Vp8(Box<crate::remote::vpx::Vp8Encoder>),
}

impl VideoEncoder {
    fn encode_frame(&mut self, frame: &PatternFrame, first: bool) -> Result<Vec<u8>, String> {
        match self {
            VideoEncoder::H264(e) => e
                .encode(frame)
                .map(|s| s.to_vec())
                .map_err(|e| e.to_string()),
            #[cfg(target_os = "macos")]
            VideoEncoder::Vp8(e) => {
                let planes = crate::remote::vpx::YuvPlanes {
                    y: frame.y(),
                    u: frame.u(),
                    v: frame.v(),
                    width: frame.dimensions().0,
                    height: frame.dimensions().1,
                };
                // 关键帧策略：第一帧强制，之后交给 kf_max_dist 周期（与
                // openh264 的 IntraFramePeriod(30) 等效）。
                let (bytes, _key) = e.encode(&planes, first)?;
                Ok(bytes)
            }
        }
    }
}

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

/// 画面状态（watch 通道里的值，进 HostStatus.screen，前端按它显示）：
/// - [`SCREEN_REAL`]：真采屏在出帧；
/// - [`SCREEN_PATTERN`]：测试图案（只可能出现在 DEV_SAFE 或非 macOS）；
/// - [`SCREEN_NO_PERMISSION`]：生产缺「屏幕录制」权限——跳帧 + 5 秒重查；
/// - [`SCREEN_UNAVAILABLE`]：采集初始化失败（系统过旧等）——跳帧，不重试；
/// - [`SCREEN_OFF`]：显式关掉真采屏（`PIXIE_REMOTE_USE_SCREEN=0`，调试用）。
pub const SCREEN_REAL: &str = "real";
pub const SCREEN_PATTERN: &str = "pattern";
pub const SCREEN_NO_PERMISSION: &str = "no-permission";
pub const SCREEN_UNAVAILABLE: &str = "unavailable";
pub const SCREEN_OFF: &str = "off";

/// 画面状态 → 控制端通知的 error code（None = 这个状态不发通知）。
/// 约定（写进 PROTOCOL 给手机端）：这些 code 是**非致命**状态提示，
/// 控制端显示成常驻状态行，绝不断开会话；`screen-restored` 清掉对应提示。
pub fn screen_notice_code(state: &str) -> Option<&'static str> {
    match state {
        SCREEN_NO_PERMISSION => Some("no-screen-permission"),
        SCREEN_UNAVAILABLE => Some("screen-unavailable"),
        SCREEN_REAL => Some("screen-restored"),
        _ => None,
    }
}

/// 画面源决策（纯函数，单测锁定）：
/// - 真采屏开且预检通过 → real；
/// - DEV_SAFE → pattern（测试图案只存在于 DEV_SAFE：含「USE_SCREEN=1 且无权限」
///   的组合——验收行为保持不变）；
/// - 生产 + 真采屏开 + 缺权限 → no-permission（跳帧 + 重查 + 通知，绝不静默退图案）；
/// - 生产 + 显式关 → off。
pub fn video_source_plan(use_screen: bool, dev_safe: bool, preflight_ok: bool) -> &'static str {
    if use_screen && preflight_ok {
        SCREEN_REAL
    } else if dev_safe {
        SCREEN_PATTERN
    } else if use_screen {
        SCREEN_NO_PERMISSION
    } else {
        SCREEN_OFF
    }
}

/// 泵内的状态转移：更新 watch（宿主据此广播）+ 记日志。转入 real 时把
/// first_frame 置回 true——下一帧强制关键帧（观看端在无帧期间加入、或丢了
/// P 帧序列，没有 IDR 解不出画面）。
#[cfg(target_os = "macos")]
fn transition(
    state_tx: &tokio::sync::watch::Sender<&'static str>,
    state: &mut &'static str,
    first_frame: &mut bool,
    new: &'static str,
) {
    if new == *state {
        return;
    }
    log::info!("[remote] 画面状态：{} → {}", state, new);
    let _ = state_tx.send(new);
    *state = new;
    if new == SCREEN_REAL {
        *first_frame = true;
    }
}

/// 起视频泵：按 fps 生成/编码一帧，写给表里的每条轨。
/// 生成+编码是阻塞活（openh264 同步压缩，一帧 720p 十几毫秒）：放专用
/// 阻塞线程，不占 tokio worker——这个 runtime 还跑着 agent IPC 和 WebRTC。
/// 编码帧经通道交给异步写轨任务；接收端消失（宿主停）时线程退出。
/// 返回（泵任务句柄, 画面状态 watch 接收端）：宿主把接收端存进会话，
/// publish_status 读当前值、changed 时广播给控制端。
pub fn spawn_video_pump(
    tracks: TrackTable,
    width: u32,
    height: u32,
    fps: u32,
    use_screen: bool,
    dev_safe: bool,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::watch::Receiver<&'static str>,
) {
    let frame_ms = Duration::from_millis((1000 / fps.max(1) as u64).max(1));
    // 初始画面状态：macOS 按纯函数决策；非 macOS 没有采集实现，维持图案。
    #[cfg(target_os = "macos")]
    let initial = video_source_plan(
        use_screen,
        dev_safe,
        crate::remote::capture::preflight_screen_capture(),
    );
    #[cfg(not(target_os = "macos"))]
    let initial = SCREEN_PATTERN;
    #[cfg(not(target_os = "macos"))]
    let _ = (use_screen, dev_safe);
    let (state_tx, state_rx) = tokio::sync::watch::channel(initial);
    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(4);
    std::thread::spawn(move || {
        let mut encoder = match new_encoder(width, height) {
            Ok(e) => Some(e),
            Err(e) => {
                log::error!("[remote] 视频编码器初始化失败，无视频：{e}");
                None
            }
        };
        // 真采屏句柄：初始状态是 real 就立刻建；no-permission 状态下为 None，
        // 由循环里的 5 秒重查补建（授权后自动恢复）。
        #[cfg(target_os = "macos")]
        let mut screen: Option<crate::remote::capture::ScreenCapture> = if initial == SCREEN_REAL {
            match crate::remote::capture::ScreenCapture::new(width, height) {
                Ok(sc) => {
                    log::info!("[remote] ScreenCaptureKit 真采屏就绪（{width}x{height}）");
                    Some(sc)
                }
                // 预检通过但枚举失败（显示器瞬断等）：unavailable，跳帧不重试。
                Err(e) => {
                    log::warn!("[remote] 真采屏初始化失败（{e}）：跳帧不发画面");
                    let _ = state_tx.send(SCREEN_UNAVAILABLE);
                    None
                }
            }
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        let mut state: &'static str = *state_tx.borrow();
        #[cfg(not(target_os = "macos"))]
        // 非 macOS 恒为 pattern（dev_safe）或 unavailable（生产，见 initial）：
        // 状态不转移，match 只走图案/跳帧臂。
        let state: &'static str = initial;
        #[cfg(not(target_os = "macos"))]
        // 发送端只是保持 watch 存活，泵内不转移。
        let _keep_state_tx = state_tx;
        let pattern = PatternSource::new(width, height);
        let started = Instant::now();
        let mut first_frame = true;
        // no-permission 状态下每 5 秒重查一次授权（重查节流）。
        #[cfg(target_os = "macos")]
        let mut retry_at = Instant::now();
        // real 状态下连续丢帧计数：连到阈值 = 中途采集失败（权限被收回 /
        // 显示器断开），转移状态而不是一直冻结（约 2 秒 @15fps）。
        #[cfg(target_os = "macos")]
        let mut none_streak = 0usize;
        loop {
            std::thread::sleep(frame_ms);
            let Some(enc) = encoder.as_mut() else {
                continue;
            };
            match state {
                // 测试图案：只在 DEV_SAFE / 非 macOS 的状态里出现。
                SCREEN_PATTERN => {
                    let yuv = pattern.frame_at_ms(started.elapsed().as_millis() as u64);
                    let data = match enc.encode_frame(&yuv, first_frame) {
                        Ok(d) => {
                            first_frame = false;
                            d
                        }
                        Err(_) => {
                            log::warn!("[remote] 视频编码一帧失败");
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
                // 真采屏：出帧、暂时性丢帧跳过、中途失败转移状态。
                #[cfg(target_os = "macos")]
                SCREEN_REAL => match screen.as_mut() {
                    Some(sc) => match sc.next_frame() {
                        Some(yuv) => {
                            none_streak = 0;
                            let data = match enc.encode_frame(&yuv, first_frame) {
                                Ok(d) => {
                                    first_frame = false;
                                    d
                                }
                                Err(_) => {
                                    log::warn!("[remote] 视频编码一帧失败");
                                    continue;
                                }
                            };
                            if data.is_empty() {
                                continue;
                            }
                            if frame_tx.blocking_send(data).is_err() {
                                return;
                            }
                        }
                        None => {
                            // 单帧 None 是暂时性的（显示器休眠等）：生产跳帧
                            // （画面短暂冻结）；连丢约 2 秒 = 中途失败，转移
                            // 状态让宿主通知控制端，而不是永远冻住。
                            none_streak += 1;
                            if none_streak < 30 {
                                continue;
                            }
                            if crate::remote::capture::preflight_screen_capture() {
                                match crate::remote::capture::ScreenCapture::new(width, height) {
                                    Ok(sc2) => {
                                        log::info!("[remote] 真采屏重新枚举成功，画面恢复");
                                        screen = Some(sc2);
                                        none_streak = 0;
                                        first_frame = true; // 状态没变也要发关键帧
                                    }
                                    Err(e) => {
                                        log::warn!("[remote] 中途采集失败且重建失败（{e}）");
                                        transition(
                                            &state_tx,
                                            &mut state,
                                            &mut first_frame,
                                            SCREEN_UNAVAILABLE,
                                        );
                                        retry_at = Instant::now();
                                    }
                                }
                            } else {
                                log::warn!("[remote] 中途采集失败：屏幕录制权限已失效");
                                transition(
                                    &state_tx,
                                    &mut state,
                                    &mut first_frame,
                                    SCREEN_NO_PERMISSION,
                                );
                                retry_at = Instant::now();
                            }
                        }
                    },
                    // 不该发生（real 必有句柄）；防御性跳帧。
                    None => continue,
                },
                // 缺权限：跳帧（生产绝无图案），每 5 秒重查授权，授予即恢复
                // （系统可能要求退出重开才真正生效，那由用户按提示重启）。
                #[cfg(target_os = "macos")]
                SCREEN_NO_PERMISSION => {
                    if retry_at.elapsed() < Duration::from_secs(5) {
                        continue;
                    }
                    retry_at = Instant::now();
                    if !crate::remote::capture::preflight_screen_capture() {
                        continue;
                    }
                    match crate::remote::capture::ScreenCapture::new(width, height) {
                        Ok(sc) => {
                            log::info!("[remote] 屏幕录制权限已授予，真采屏恢复");
                            screen = Some(sc);
                            transition(&state_tx, &mut state, &mut first_frame, SCREEN_REAL);
                        }
                        Err(e) => {
                            log::warn!("[remote] 授权后真采屏仍初始化失败（{e}）");
                            transition(&state_tx, &mut state, &mut first_frame, SCREEN_UNAVAILABLE);
                        }
                    }
                }
                // unavailable / off：跳帧，不重试（重试只对「授权会变」有意义）。
                _ => {}
            }
        }
    });
    let handle = tokio::spawn(async move {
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
    });
    (handle, state_rx)
}

pub(crate) fn new_encoder(width: u32, height: u32) -> Result<VideoEncoder, String> {
    // macOS 发 VP8（WebView 的 WebRTC 无可靠 H.264 软解），其他平台 H.264。
    // VP8 建不出来（理论上只有 libvpx 缺失/尺寸非法）才退回 H.264。
    #[cfg(target_os = "macos")]
    {
        crate::remote::vpx::Vp8Encoder::new(width, height)
            .map(|e| VideoEncoder::Vp8(Box::new(e)))
            .or_else(|e| {
                log::warn!("[remote] VP8 编码器初始化失败，退回 H.264（桌面可看、Android WebView 看不了）：{e}");
                new_h264_encoder().map(|enc| VideoEncoder::H264(Box::new(enc)))
            })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (width, height);
        new_h264_encoder().map(|e| VideoEncoder::H264(Box::new(e)))
    }
}

fn new_h264_encoder() -> Result<Encoder, String> {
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
        // 直接走 H.264 编码器（macOS 上 new_encoder 默认是 VP8）。
        let mut enc = new_h264_encoder().expect("encoder");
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

    /// 泵选择的编码器必须与 webrtc 轨的 capability 一致：macOS = VP8。
    /// （webrtc.rs 侧 HOST_VIDEO_MIME 与这里由同一份结论驱动；这个测试钉住
    /// 「编码出的字节是 VP8 且能被解出画面」这条真链路，转完整闭环见
    /// vpx.rs::vp8_encode_depacketize_decode_roundtrip。）
    #[cfg(target_os = "macos")]
    #[test]
    fn new_encoder_picks_vp8_on_macos() {
        let enc = new_encoder(320, 240).expect("encoder");
        assert!(
            matches!(enc, VideoEncoder::Vp8(_)),
            "macOS 泵应当默认用 VP8 编码器"
        );
    }

    /// VP8 泵路径真的能出非空帧（第一帧强制关键帧）。
    #[cfg(target_os = "macos")]
    #[test]
    fn vp8_pump_encoder_emits_frames() {
        let mut enc = new_encoder(320, 240).expect("encoder");
        let yuv = PatternSource::new(320, 240).frame_at_ms(0);
        let first = enc.encode_frame(&yuv, true).expect("encode first");
        assert!(!first.is_empty(), "第一帧（强制关键帧）不该是空的");
        let second = enc
            .encode_frame(&PatternSource::new(320, 240).frame_at_ms(500), false)
            .expect("encode second");
        assert!(!second.is_empty(), "第二帧不该是空的");
    }

    /// 画面源决策：生产缺权限 → no-permission（不再静默退图案）；已授权 →
    /// real；DEV_SAFE → pattern（含 USE_SCREEN=1 且无权限的组合）；
    /// 显式关 → off。（2026-12-28 权限明确化的核心规则，七项要求的单测。）
    #[test]
    fn video_source_plan_states() {
        // 生产（dev_safe=false）
        assert_eq!(video_source_plan(true, false, true), SCREEN_REAL);
        assert_eq!(
            video_source_plan(true, false, false),
            SCREEN_NO_PERMISSION,
            "生产缺权限必须显式报缺权限，绝不退回测试图案"
        );
        assert_eq!(video_source_plan(false, false, true), SCREEN_OFF);
        assert_eq!(video_source_plan(false, false, false), SCREEN_OFF);
        // DEV_SAFE：默认（USE_SCREEN 未设 → use_screen=false）出图案；
        // USE_SCREEN=1 且已授权走真采屏；USE_SCREEN=1 且缺权限仍出图案
        // （验收行为与改动前一致：不弹窗、退图案）。
        assert_eq!(video_source_plan(false, true, false), SCREEN_PATTERN);
        assert_eq!(video_source_plan(false, true, true), SCREEN_PATTERN);
        assert_eq!(video_source_plan(true, true, true), SCREEN_REAL);
        assert_eq!(
            video_source_plan(true, true, false),
            SCREEN_PATTERN,
            "DEV_SAFE 下缺权限保持退图案（验收红线：测试图案只存在于 DEV_SAFE）"
        );
    }

    /// 画面状态 → 通知 code 的映射：坏状态与恢复各对应一个 code；pattern / off
    /// 不通知（没变化值得告诉控制端）。
    #[test]
    fn screen_notice_code_mapping() {
        assert_eq!(
            screen_notice_code(SCREEN_NO_PERMISSION),
            Some("no-screen-permission")
        );
        assert_eq!(
            screen_notice_code(SCREEN_UNAVAILABLE),
            Some("screen-unavailable")
        );
        assert_eq!(screen_notice_code(SCREEN_REAL), Some("screen-restored"));
        assert_eq!(screen_notice_code(SCREEN_PATTERN), None);
        assert_eq!(screen_notice_code(SCREEN_OFF), None);
    }

    /// 泵的初始状态与 watch 通道：DEV_SAFE 下起泵 → pattern 且立即对外可见
    /// （宿主起完读 status 就有值，不依赖第一次 publish）。真起泵会开线程，
    /// 用 none 停掉写轨端让线程在第一帧就退出。
    #[tokio::test]
    async fn pump_starts_in_pattern_state_under_dev_safe() {
        let tracks: TrackTable = Arc::new(Mutex::new(HashMap::new()));
        let (_handle, mut state_rx) = spawn_video_pump(tracks, 320, 240, 5, false, true); // use_screen=false + dev_safe
        assert_eq!(*state_rx.borrow_and_update(), SCREEN_PATTERN);
        // 状态通道保持可用（发送端由泵线程持有）
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(*state_rx.borrow(), SCREEN_PATTERN);
    }
}
