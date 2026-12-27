// macOS 被控端的画面采集：ScreenCaptureKit（SCScreenshotManager）→ CGImage →
// BGRA 位图 → I420 平面，交给 `super::encoder` 的 openh264 视频泵编码。
//
// 实现方式：SCShareableContent 取主显示器 → SCContentFilter(整屏) →
// SCScreenshotManager::captureImageWithFilter:configuration:completionHandler:
// 轮询截图（每帧一次，config.width/height 就是输出尺寸，SCK 负责缩放）。
// 比 SCStream 回调协议简单得多，验收场景（1-2 观看端、十来帧/秒）够用。
//
// 权限与可用性（诚实声明）：
// - `new()` 先跑 `CGPreflightScreenCaptureAccess()`——只查不弹窗。未授权 →
//   Err → 视频泵退回测试图案（encoder.rs），绝不触发系统弹窗。
// - SCScreenshotManager 是 macOS 14+ 的 API；老系统上 build.rs 的
//   -weak_framework 使类引用为 NULL，这里再用 Darwin 版本守卫（Darwin 23 =
//   macOS 14）避免触碰空指针。
// - `PIXIE_REMOTE_USE_SCREEN=0/1` 可强制开关采集（默认生产开、DEV_SAFE 关）。

/// 采集到的下一帧 YUV420；None 表示本帧不可用（视频泵退回图案）。
#[cfg(target_os = "macos")]
pub struct ScreenCapture {
    width: usize,
    height: usize,
    // 只在视频泵线程创建和使用；objc2 的类不自动 Send，这里按线程收敛手写保证。
    filter: objc2::rc::Retained<objc2_screen_capture_kit::SCContentFilter>,
}

#[cfg(target_os = "macos")]
unsafe impl Send for ScreenCapture {}

#[cfg(target_os = "macos")]
mod imp {
    use super::ScreenCapture;
    use objc2::rc::Retained;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{
        CGBitmapContextCreateWithData, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
        CGImageByteOrderInfo, CGMainDisplayID, CGPreflightScreenCaptureAccess,
        CGRequestScreenCaptureAccess,
    };
    use objc2_foundation::{NSArray, NSError};
    use objc2_screen_capture_kit::{
        SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    };
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    /// Darwin 主版本 ≥ 23 = macOS 14+（ScreenCaptureKit 的最低要求）。
    fn darwin_major() -> u32 {
        let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::uname(&mut uts) };
        if rc != 0 {
            return 0;
        }
        let release: Vec<u8> = uts
            .release
            .iter()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        let release = String::from_utf8_lossy(&release);
        release
            .split('.')
            .next()
            .and_then(|m| m.parse::<u32>().ok())
            .unwrap_or(0)
    }

    /// 屏幕录制权限预检：只查询 TCC 状态，绝不弹窗。
    pub fn preflight_screen_capture() -> bool {
        CGPreflightScreenCaptureAccess()
    }

    /// 请求屏幕录制权限：会弹系统授权窗（首次）；已被明确拒绝过的 App 不会再
    /// 弹（推断自系统文档，本机没验过弹窗路径）——所以调用方在返回 false 时
    /// 直接打开系统设置的屏幕录制面板（commands.rs）。只在用户点「去授权」时
    /// 调用，宿主启动/泵路径绝不碰它；DEV_SAFE 下调用方必须短路、不进这里。
    pub fn request_screen_capture_access() -> bool {
        CGRequestScreenCaptureAccess()
    }

    /// CGImage（BGRA，SCK SDR 输出）→ 紧排 BGRA 字节。
    fn copy_bgra(img: &objc2_core_graphics::CGImage) -> Result<(usize, usize, Vec<u8>), String> {
        let w = CGImage::width(Some(img));
        let h = CGImage::height(Some(img));
        if w == 0 || h == 0 {
            return Err("capture: 空 CGImage 尺寸".into());
        }
        let bitmap_info =
            CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
        let space = CGColorSpace::new_device_rgb().ok_or("capture: colorspace 创建失败")?;
        let mut buf = vec![0u8; w * h * 4];
        let ctx = unsafe {
            CGBitmapContextCreateWithData(
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                w,
                h,
                8,
                w * 4,
                Some(&space),
                bitmap_info,
                None,
                std::ptr::null_mut(),
            )
        }
        .ok_or("capture: bitmap context 创建失败")?;
        CGContext::draw_image(
            Some(&ctx),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64)),
            Some(img),
        );
        Ok((w, h, buf))
    }

    /// 一次截图：completion handler 里把像素拷出来，condvar 同步回调用线程。
    /// 超时返回 Err（泵按暂时性丢帧处理，不挂死）。
    type Shot = (usize, usize, Vec<u8>);
    type ShotSlot = Arc<(Mutex<Option<Result<Shot, String>>>, Condvar)>;

    fn capture_once(
        filter: &SCContentFilter,
        config: &SCStreamConfiguration,
    ) -> Result<Shot, String> {
        let slot: ShotSlot = Arc::new((Mutex::new(None), Condvar::new()));
        let slot2 = slot.clone();
        let handler = block2::RcBlock::new(
            move |img: *mut objc2_core_graphics::CGImage, _err: *mut NSError| {
                let res = if img.is_null() {
                    Err("capture: 截图返回空".into())
                } else {
                    // 对象在回调期间有效；像素当场拷走，不持有 CGImage。
                    copy_bgra(unsafe { &*img })
                };
                let (lock, cvar) = &*slot2;
                *lock.lock().unwrap() = Some(res);
                cvar.notify_all();
            },
        );
        unsafe {
            SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                filter,
                config,
                Some(&handler),
            )
        };
        let (lock, cvar) = &*slot;
        let guard = lock.lock().unwrap();
        let (mut guard, _t) = cvar
            .wait_timeout_while(guard, Duration::from_millis(1000), |g| g.is_none())
            .unwrap();
        match guard.take() {
            Some(r) => r,
            None => Err("capture: 截图超时（1s）".into()),
        }
    }

    /// objc2 的 Retained 跨线程搬运包装：objc 引用计数是原子操作，对象只在
    /// completion 线程创建、经 Mutex 移交泵线程使用，ret/release 线程安全。
    struct SendPtr<T: objc2::Message>(Retained<T>);
    unsafe impl<T: objc2::Message> Send for SendPtr<T> {}
    unsafe impl<T: objc2::Message> Sync for SendPtr<T> {}

    impl ScreenCapture {
        pub fn new(width: u32, height: u32) -> Result<Self, String> {
            if darwin_major() < 23 {
                return Err("ScreenCaptureKit 需要 macOS 14+，本机系统更老".into());
            }
            if !preflight_screen_capture() {
                return Err("屏幕录制权限未授予（preflight=false，不弹窗）".into());
            }
            // 宽高取偶（I420 色度平面是 1/2 尺寸）。
            let width = (width as usize) & !1;
            let height = (height as usize) & !1;

            // SCShareableContent 只有 completion 回调；同步等首屏枚举（一次性，
            // 可能几百毫秒）。
            type ContentSlot = Arc<(
                Mutex<Option<Result<SendPtr<SCShareableContent>, String>>>,
                Condvar,
            )>;
            let slot: ContentSlot = Arc::new((Mutex::new(None), Condvar::new()));
            let slot2 = slot.clone();
            let handler = block2::RcBlock::new(
                move |content: *mut SCShareableContent, _err: *mut NSError| {
                    let res = if content.is_null() {
                        Err("capture: SCShareableContent 为空".into())
                    } else {
                        // SAFETY: content 非空且在回调期间有效。
                        match unsafe { Retained::retain(content) } {
                            Some(r) => Ok(SendPtr(r)),
                            None => Err("capture: retain 失败".into()),
                        }
                    };
                    let (lock, cvar) = &*slot2;
                    *lock.lock().unwrap() = Some(res);
                    cvar.notify_all();
                },
            );
            unsafe {
                SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                    true, true, &handler,
                )
            };
            let (lock, cvar) = &*slot;
            let guard = lock.lock().unwrap();
            let (mut guard, _t) = cvar
                .wait_timeout_while(guard, Duration::from_secs(3), |g| g.is_none())
                .unwrap();
            let content = match guard.take() {
                Some(Ok(c)) => c.0,
                Some(Err(e)) => return Err(e),
                None => return Err("capture: SCShareableContent 枚举超时（3s）".into()),
            };

            // 主显示器（displayID == CGMainDisplayID；兜底取第一个）。
            let displays = unsafe { content.displays() };
            let main_id = CGMainDisplayID();
            let mut chosen: Option<Retained<SCDisplay>> = None;
            for i in 0..displays.count() {
                let d = displays.objectAtIndex(i);
                if unsafe { d.displayID() } == main_id {
                    chosen = Some(d);
                    break;
                }
            }
            let display = match chosen {
                Some(d) => d,
                None if displays.count() > 0 => displays.objectAtIndex(0),
                None => return Err("capture: 没有可采集的显示器".into()),
            };
            let empty = NSArray::new();
            let filter = unsafe {
                use objc2::AnyThread;
                SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &empty,
                )
            };

            Ok(Self {
                width,
                height,
                filter,
            })
        }

        pub fn next_frame(&self) -> Option<crate::remote::encoder::PatternFrame> {
            let config = unsafe { SCStreamConfiguration::new() };
            unsafe {
                config.setWidth(self.width);
                config.setHeight(self.height);
                config.setShowsCursor(false);
                // queueDepth 只影响 SCStream；截图路径不用设。
            }
            let started = Instant::now();
            let res = capture_once(&self.filter, &config);
            let (w, h, bgra) = match res {
                Ok(v) => v,
                Err(e) => {
                    log::debug!("[remote] 采集一帧失败（{:.0?}）：{e}", started.elapsed());
                    return None;
                }
            };
            if w < 2 || h < 2 {
                return None;
            }
            Some(bgra_to_i420(&bgra, w, h))
        }
    }

    /// BGRA → I420（BT.601 全量程整数近似）。宽高取偶由调用方保证。
    pub fn bgra_to_i420(bgra: &[u8], w: usize, h: usize) -> crate::remote::encoder::PatternFrame {
        let (cw, ch) = (w / 2, h / 2);
        let mut y = vec![0u8; w * h];
        let mut u = vec![128u8; cw * ch];
        let mut v = vec![128u8; cw * ch];
        for row in 0..h {
            let row_off = row * w * 4;
            for col in 0..w {
                let i = row_off + col * 4;
                let (b, g, r) = (bgra[i] as u32, bgra[i + 1] as u32, bgra[i + 2] as u32);
                y[row * w + col] = ((r * 77 + g * 150 + b * 29 + 128) >> 8) as u8;
            }
        }
        for r in 0..ch {
            for c in 0..cw {
                let (x, yrow) = (c * 2, r * 2);
                let (mut rs, mut gs, mut bs) = (0u32, 0u32, 0u32);
                for dy in 0..2 {
                    let row_off = (yrow + dy) * w * 4 + x * 4;
                    for dx in 0..2 {
                        let i = row_off + dx * 4;
                        rs += bgra[i + 2] as u32;
                        gs += bgra[i + 1] as u32;
                        bs += bgra[i] as u32;
                    }
                }
                let (r4, g4, b4) = (rs / 4, gs / 4, bs / 4);
                let idx = r * cw + c;
                // BT.601 全量程整数近似：Cb/V 全部在 i32 里算（u32 会下溢）。
                let (ri, gi, bi) = (r4 as i32, g4 as i32, b4 as i32);
                let cb = 128 + (-43 * ri - 85 * gi + 128 * bi) / 256;
                let cr = 128 + (128 * ri - 107 * gi - 21 * bi) / 256;
                u[idx] = cb.clamp(0, 255) as u8;
                v[idx] = cr.clamp(0, 255) as u8;
            }
        }
        crate::remote::encoder::PatternFrame::from_yuv_planes(w, h, y, u, v)
    }
}

#[cfg(target_os = "macos")]
pub use imp::{bgra_to_i420, preflight_screen_capture, request_screen_capture_access};

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn screen_capture_gate_is_honest() {
        use openh264::formats::YUVSource;
        // 权限=有：new() 必须真的建起来并给出真实尺寸的帧；
        // 权限=无：必须 Err（泵按缺权限跳帧 + 5 秒重查），绝不挂起。
        if !super::preflight_screen_capture() {
            let r = super::ScreenCapture::new(640, 360);
            assert!(r.is_err(), "无权限时必须返回 Err（泵跳帧不发图案）");
            return;
        }
        let sc = super::ScreenCapture::new(320, 240).expect("有权限时应能建采集器");
        let f = sc.next_frame().expect("有权限时第一帧应可用");
        assert_eq!(f.dimensions(), (320, 240));
        assert_eq!(f.y().len(), 320 * 240);
        assert_eq!(f.u().len(), 160 * 120);
    }
}
