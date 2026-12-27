//! VP8 编解码（macOS 独占，libvpx FFI）。
//!
//! 为什么是 VP8：Android System WebView 的 WebRTC 没有可靠的 H.264 软解
//! （无内置软解工厂、硬解工厂按设备而定），VP8 是它唯一稳定的基线编解码；
//! 桌面 Chrome / Firefox / Safari 的 WebRTC 也一律支持 VP8。宿主把发送编解码
//! 从 H.264 换成 VP8 后，手机和桌面都能解（手机空白画面的修复，实测证据见
//! docs/remote-desktop.md §11 与 probe 记录）。
//!
//! 为什么不用 H.264：webrtc-rs 的轨道 capability 在建轨时固定，answer 后不能
//! 按对端切换；单一 VP8 轨让所有客户端拿到同一种包，不需要 per-peer 路由。
//!
//! FFI 直接走 `libvpx-native-sys`（系统 libvpx）。编码参数对齐原 H.264 路径：
//! 1.5 Mbps CBR、无 lag、每 30 帧一个关键帧（~2s@15fps，观看端 2 秒内同步）。

#![cfg(target_os = "macos")]

use std::ffi::c_int;
use std::os::raw::c_uint;

use vpx_sys::{
    vp8e_enc_control_id::{
        VP8E_SET_CPUUSED, VP8E_SET_ENABLEAUTOALTREF, VP8E_SET_NOISE_SENSITIVITY,
    },
    vpx_codec_control_, vpx_codec_ctx_t,
    vpx_codec_cx_pkt_kind::VPX_CODEC_CX_FRAME_PKT,
    vpx_codec_dec_cfg_t, vpx_codec_dec_init_ver, vpx_codec_decode, vpx_codec_enc_cfg_t,
    vpx_codec_enc_config_default, vpx_codec_enc_init_ver, vpx_codec_encode, vpx_codec_err_t,
    vpx_codec_get_cx_data, vpx_codec_get_frame, vpx_codec_iter_t, vpx_codec_vp8_cx,
    vpx_codec_vp8_dx, vpx_image_t,
    vpx_img_fmt::VPX_IMG_FMT_I420,
    vpx_img_wrap,
    vpx_rc_mode::VPX_CBR,
    VPX_DL_REALTIME, VPX_EFLAG_FORCE_KF, VPX_FRAME_IS_KEY, VPX_PLANE_Y,
};

const ERR_OK: c_int = vpx_sys::VPX_CODEC_OK as c_int;

fn err_to_string(err: vpx_codec_err_t) -> String {
    unsafe {
        let p = vpx_sys::vpx_codec_err_to_string(err);
        if p.is_null() {
            format!("vpx error {err:?}")
        } else {
            format!(
                "vpx error: {}",
                std::ffi::CStr::from_ptr(p).to_string_lossy()
            )
        }
    }
}

/// 一帧 I420 的平面引用（编码器每次一帧的输入）。
pub struct YuvPlanes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub width: usize,
    pub height: usize,
}

/// VP8 软编码器：`encode` 每次吃一帧 I420，吐一个 VP8 帧字节串（单帧完整数据，
/// webrtc-rs 的 Vp8Payloader 负责分片打包）。
pub struct Vp8Encoder {
    ctx: vpx_codec_ctx_t,
    img: vpx_image_t,
    /// vpx_img_wrap 的底层连续缓冲（y | u | v 平面依次排列）。
    buf: Vec<u8>,
    width: u32,
    height: u32,
    /// 起帧时间基（毫秒）；编码 pts 用帧序号×帧间隔即可，无需真实时钟。
    frame_index: u64,
}

// vpx_image_t / vpx_codec_ctx_t 都是纯数据结构，指针由 libvpx 管理；
// 编码器固定在视频泵线程上用，不跨线程移动，Send 只是给线程封装用。
unsafe impl Send for Vp8Encoder {}

impl Vp8Encoder {
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        unsafe {
            // vpx_codec_enc_cfg 里的枚举（如 vpx_bit_depth_t）没有 0 值变体，
            // 不能 std::mem::zeroed()：用 MaybeUninit 绕过零值有效性检查，
            // enc_config_default 会把整个结构体填满。
            let mut cfg: std::mem::MaybeUninit<vpx_codec_enc_cfg_t> =
                std::mem::MaybeUninit::zeroed();
            check(vpx_codec_enc_config_default(
                vpx_codec_vp8_cx(),
                cfg.assume_init_mut(),
                0,
            ))?;
            let cfg: &mut vpx_codec_enc_cfg_t = cfg.assume_init_mut();
            cfg.g_w = width;
            cfg.g_h = height;
            cfg.g_timebase.num = 1;
            cfg.g_timebase.den = 1000; // pts 单位 = 毫秒
            cfg.g_threads = 1;
            cfg.g_error_resilient = 0;
            cfg.g_lag_in_frames = 0; // 零延迟：编码即出帧
            cfg.rc_end_usage = VPX_CBR;
            cfg.rc_target_bitrate = 1500; // kbps，对齐原 openh264 路径
            cfg.kf_min_dist = 0;
            cfg.kf_max_dist = 30; // ~2s @ 15fps：观看端最多 2 秒同步上画面
            cfg.g_profile = 0;

            let mut ctx: vpx_codec_ctx_t = std::mem::zeroed();
            // 绑定里的 VPX_ENCODER_ABI_VERSION 是按某个 libvpx 头文件硬编码的，
            // 而本机链接的系统 libvpx 版本可能不同（ABI 号随小版本递增，如
            // 1.15.0=36、1.15.2=37）。ABI 不匹配时 init 会干净地返回
            // VPX_CODEC_ABI_MISMATCH，逐个候选试到成功为止。
            let mut init_err: Option<vpx_codec_err_t> = None;
            let mut inited = false;
            for &abi in &[38, 37, 36, 35, 34, 33, 32, 31, 30] {
                ctx = std::mem::zeroed();
                match vpx_codec_enc_init_ver(&mut ctx, vpx_codec_vp8_cx(), &*cfg, 0, abi as c_int) {
                    vpx_sys::VPX_CODEC_OK => {
                        inited = true;
                        break;
                    }
                    vpx_sys::VPX_CODEC_ABI_MISMATCH => {
                        init_err = Some(vpx_sys::VPX_CODEC_ABI_MISMATCH);
                        continue;
                    }
                    e => return Err(err_to_string(e)),
                }
            }
            if !inited {
                return Err(format!(
                    "vpx enc init: {:?}（编码器 ABI 30–38 都不匹配，libvpx 版本可能过新/过旧）",
                    init_err
                ));
            }
            // 实时档：最快档位、关 alt-ref（会引入秒级延迟）、关降噪。
            let _ = vpx_codec_control_(&mut ctx, VP8E_SET_CPUUSED as c_int, -8 as c_int);
            let _ = vpx_codec_control_(&mut ctx, VP8E_SET_ENABLEAUTOALTREF as c_int, 0 as c_int);
            let _ = vpx_codec_control_(&mut ctx, VP8E_SET_NOISE_SENSITIVITY as c_int, 0 as c_int);

            // I420 连续缓冲：y 平面 stride=w，uv 平面 stride=w/2（vpx_img_wrap 的约定）。
            let mut buf = vec![0u8; plane_bytes(width, height) + 2 * chroma_bytes(width, height)];
            let mut img: vpx_image_t = std::mem::zeroed();
            if vpx_img_wrap(
                &mut img,
                VPX_IMG_FMT_I420,
                width,
                height,
                1,
                buf.as_mut_ptr(),
            )
            .is_null()
            {
                return Err("vpx_img_wrap failed".to_string());
            }

            Ok(Self {
                ctx,
                img,
                buf,
                width,
                height,
                frame_index: 0,
            })
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 编一帧。`keyframe` 只对第一帧强制（之后交给 kf_max_dist 周期）。
    /// 返回 (帧字节, 是否关键帧)。空帧（未变化）返回空串。
    pub fn encode(
        &mut self,
        yuv: &YuvPlanes<'_>,
        keyframe: bool,
    ) -> Result<(Vec<u8>, bool), String> {
        if yuv.width != self.width as usize || yuv.height != self.height as usize {
            return Err(format!(
                "yuv 尺寸不匹配: {}x{} vs 编码器 {}x{}",
                yuv.width, yuv.height, self.width, self.height
            ));
        }
        let (cw, ch) = (self.width / 2, self.height / 2);
        let y_len = plane_bytes(self.width, self.height);
        let c_len = chroma_bytes(self.width, self.height);
        if yuv.y.len() != y_len || yuv.u.len() != c_len || yuv.v.len() != c_len {
            return Err(format!(
                "yuv 平面大小不匹配: {}/{}/{} vs {}/{}",
                yuv.y.len(),
                yuv.u.len(),
                yuv.v.len(),
                y_len,
                c_len
            ));
        }
        let cw_usize = cw as usize;
        let ch_usize = ch as usize;
        for r in 0..ch_usize {
            let src = r * cw_usize..r * cw_usize + cw_usize;
            let dst_u = y_len + r * cw_usize;
            let dst_v = y_len + c_len + r * cw_usize;
            self.buf[dst_u..dst_u + cw_usize].copy_from_slice(&yuv.u[src.clone()]);
            self.buf[dst_v..dst_v + cw_usize].copy_from_slice(&yuv.v[src]);
        }
        for r in 0..self.height as usize {
            let src = r * self.width as usize..r * self.width as usize + self.width as usize;
            self.buf[r * self.width as usize..src.end].copy_from_slice(&yuv.y[src.clone()]);
        }

        unsafe {
            let pts = self.frame_index as i64; // timebase 1/1000：帧序号即毫秒
            let flags = if keyframe { VPX_EFLAG_FORCE_KF } else { 0 };
            check(vpx_codec_encode(
                &mut self.ctx,
                &self.img,
                pts,
                1, // duration = 1 个 timebase 单位
                flags as std::os::raw::c_long,
                VPX_DL_REALTIME as std::os::raw::c_ulong,
            ))?;
            self.frame_index += 1;

            let mut out: Vec<u8> = Vec::new();
            let mut is_key = false;
            let mut iter: vpx_codec_iter_t = std::ptr::null();
            loop {
                let pkt = vpx_codec_get_cx_data(&mut self.ctx, &mut iter);
                if pkt.is_null() {
                    break;
                }
                let pkt = &*pkt;
                if pkt.kind != VPX_CODEC_CX_FRAME_PKT {
                    continue;
                }
                let sz = pkt.data.frame.sz;
                let buf = pkt.data.frame.buf as *const u8;
                if !buf.is_null() && sz > 0 {
                    out.extend_from_slice(std::slice::from_raw_parts(buf, sz));
                }
                if pkt.data.frame.flags & VPX_FRAME_IS_KEY != 0 {
                    is_key = true;
                }
            }
            Ok((out, is_key))
        }
    }
}

impl Drop for Vp8Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = vpx_sys::vpx_codec_destroy(&mut self.ctx);
        }
    }
}

fn plane_bytes(w: u32, h: u32) -> usize {
    w as usize * h as usize
}

fn chroma_bytes(w: u32, h: u32) -> usize {
    (w / 2) as usize * (h / 2) as usize
}

fn check(res: vpx_codec_err_t) -> Result<(), String> {
    if res as c_int == ERR_OK {
        Ok(())
    } else {
        Err(err_to_string(res))
    }
}

/// VP8 软解码器：回归测试用（把「宿主发出的帧真的能被解出画面」钉在单元测试里）。
pub struct Vp8Decoder {
    ctx: vpx_codec_ctx_t,
}

unsafe impl Send for Vp8Decoder {}

/// 解出的一帧（Y 平面拷贝 + 尺寸）。
#[derive(Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
}

impl Vp8Decoder {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let mut ctx: vpx_codec_ctx_t = std::mem::zeroed();
            // 解码 ABI 与编码同理：逐个候选试到匹配（12 覆盖当前 libvpx）。
            let mut inited = false;
            for &abi in &[13, 12, 11, 10] {
                ctx = std::mem::zeroed();
                match vpx_codec_dec_init_ver(
                    &mut ctx,
                    vpx_codec_vp8_dx(),
                    std::ptr::null::<vpx_codec_dec_cfg_t>(),
                    0,
                    abi as c_int,
                ) {
                    vpx_sys::VPX_CODEC_OK => {
                        inited = true;
                        break;
                    }
                    vpx_sys::VPX_CODEC_ABI_MISMATCH => continue,
                    e => return Err(err_to_string(e)),
                }
            }
            if !inited {
                return Err("vpx dec init: 编码器 ABI 10–13 都不匹配".to_string());
            }
            Ok(Self { ctx })
        }
    }

    /// 喂一个完整 VP8 帧（可空 = 不输出新帧），取所有已就绪帧的最后一帧。
    pub fn decode(&mut self, frame: &[u8]) -> Result<Option<DecodedFrame>, String> {
        unsafe {
            if !frame.is_empty() {
                check(vpx_codec_decode(
                    &mut self.ctx,
                    frame.as_ptr(),
                    frame.len() as c_uint,
                    std::ptr::null_mut(),
                    0, // 尽快出帧
                ))?;
            }
            let mut iter: vpx_codec_iter_t = std::ptr::null();
            let mut last: *mut vpx_image_t = std::ptr::null_mut();
            loop {
                let img = vpx_codec_get_frame(&mut self.ctx, &mut iter);
                if img.is_null() {
                    break;
                }
                last = img;
            }
            if last.is_null() {
                return Ok(None);
            }
            let img = &*last;
            let w = img.d_w;
            let h = img.d_h;
            let stride = img.stride[VPX_PLANE_Y as usize] as usize;
            let y_plane = img.planes[VPX_PLANE_Y as usize];
            let mut y = Vec::with_capacity(h as usize * w as usize);
            for r in 0..h as usize {
                let row = std::slice::from_raw_parts(y_plane.add(r * stride), w as usize);
                y.extend_from_slice(row);
            }
            Ok(Some(DecodedFrame {
                width: w,
                height: h,
                y,
            }))
        }
    }
}

impl Drop for Vp8Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = vpx_sys::vpx_codec_destroy(&mut self.ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::encoder::PatternSource;
    use openh264::formats::YUVSource as _;

    /// 编码→RTP 打包→解包→解码 全链路：图案非纯色、尺寸正确、两帧不同
    /// （方块在动）。这是「宿主发的帧真的被解出画面」的最小闭环。
    #[test]
    fn vp8_encode_depacketize_decode_roundtrip() {
        use rtp::codecs::vp8::Vp8Packet;
        use rtp::packetizer::{Depacketizer, Payloader};

        let (w, h) = (320, 240);
        let mut enc = Vp8Encoder::new(w, h).expect("vpx encoder");
        let mut dec = Vp8Decoder::new().expect("vpx decoder");
        let mut payloader = rtp::codecs::vp8::Vp8Payloader::default();
        let src = PatternSource::new(w, h);

        let mut decoded_a: Option<DecodedFrame> = None;
        let mut decoded_b: Option<DecodedFrame> = None;
        // 60 帧 = 4 秒图案：中途方块必然移动过、且第 30 帧附近有关键帧。
        for i in 0..60u64 {
            let frame = src.frame_at_ms(i * 66);
            let (bytes, _key) = enc
                .encode(
                    &YuvPlanes {
                        y: frame.y(),
                        u: frame.u(),
                        v: frame.v(),
                        width: w as usize,
                        height: h as usize,
                    },
                    i == 0,
                )
                .expect("encode");
            if bytes.is_empty() {
                continue;
            }
            // 走一遍 RTP 打包/解包（模拟浏览器收到的 payload 序列）
            let payloads = payloader
                .payload(1200, &bytes::Bytes::from(bytes))
                .expect("packetize");
            let mut assembled: Vec<u8> = Vec::new();
            let mut dep = Vp8Packet::default();
            for p in payloads {
                let body = dep.depacketize(&p).expect("depacketize");
                // S=1 是新分片起点；单帧只有一个 partition，直接拼接
                assembled.extend_from_slice(&body);
            }
            if let Some(img) = dec.decode(&assembled).expect("decode") {
                // 记住最新的一帧：相邻两帧图案可能一模一样（方块 1 秒才动一格），
                // 与首帧比要跨至少一秒。
                if decoded_a.is_none() {
                    decoded_a = Some(img.clone());
                }
                decoded_b = Some(img);
            }
        }

        let a = decoded_a.expect("first decoded frame");
        assert_eq!(a.width, w);
        assert_eq!(a.height, h);
        let mean = a.y.iter().map(|&b| b as u64).sum::<u64>() as f64 / a.y.len() as f64;
        assert!(
            mean > 10.0 && mean < 245.0,
            "first frame looks blank: mean={mean}"
        );
        let b = decoded_b.expect("second decoded frame");
        let diff =
            a.y.iter()
                .zip(b.y.iter())
                .filter(|(x, y)| x.abs_diff(**y) > 8)
                .count();
        assert!(
            diff > a.y.len() / 100,
            "two decoded frames look identical (diff={diff}): 方块没有在动"
        );
    }
}
