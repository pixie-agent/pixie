//! sck_verify：capture.rs 真采屏的像素统计验证脚本（验收工具，不进产品路径）。
//!
//! 流程：起一个纯红色无边框 NSWindow → ScreenCapture 连续截三帧（开窗前 /
//! 窗在 A 位 / 窗移到 B 位）→ 对窗口矩形的 Y/U/V 均值与帧间差分做统计断言。
//! 窗口出现、移动都会直接改变截到的像素，即证明：采集是真实屏幕内容、
//! 尺寸正确、内容随窗口运动而变化——不是测试图案。
//!
//! I420 下纯红（sRGB 255,0,0）的指纹：Y≈76（0.299×255）、V≈254（远高于中性
//! 128）、U≈85（低于 128）。据此断言「红色窗口出现了、又移动了」。
//!
//! 运行：`cargo run --example sck_verify`（需要屏幕录制权限；只查 preflight，
//! 绝不触发授权弹窗——无权限时直接退出并如实报告）。

#[cfg(target_os = "macos")]
use openh264::formats::YUVSource;
#[cfg(target_os = "macos")]
use pixie_lib::remote::capture::ScreenCapture;
#[cfg(target_os = "macos")]
use pixie_lib::remote::encoder::PatternFrame;

#[cfg(target_os = "macos")]
fn main() {
    use objc2::MainThreadMarker;
    use objc2::MainThreadOnly;
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSWindow,
        NSWindowStyleMask,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};
    use std::time::Instant;

    let t0 = Instant::now();
    if !pixie_lib::remote::capture::preflight_screen_capture() {
        println!(
            "{}",
            serde_json::json!({
                "event": "preflight",
                "screen": false,
                "note": "屏幕录制权限未授予：不触发弹窗，验证跳过（产品路径退回测试图案）"
            })
        );
        std::process::exit(2);
    }
    println!(
        "{}",
        serde_json::json!({"event": "preflight", "screen": true})
    );

    // 主显示器（点坐标）；截屏尺寸取一半、取偶，矩形映射就是精确的 1/2。
    let bounds = CGDisplayBounds(CGMainDisplayID());
    let bw = bounds.size.width as usize;
    let bh = bounds.size.height as usize;
    let cap_w = ((bw / 2) / 2) * 2;
    let cap_h = ((bh / 2) / 2) * 2;
    let sx = cap_w as f64 / bounds.size.width;
    let sy = cap_h as f64 / bounds.size.height;
    println!(
        "{}",
        serde_json::json!({"event": "display", "points": [bw, bh], "capture": [cap_w, cap_h]})
    );

    let sc = ScreenCapture::new(cap_w as u32, cap_h as u32)
        .expect("ScreenCapture::new 失败（有权限也应能建采集器）");
    let frame1 = sc.next_frame().expect("第一帧（开窗前）");
    let (w, h) = frame1.dimensions();
    println!(
        "{}",
        serde_json::json!({
            "event": "frame1", "t_ms": t0.elapsed().as_millis() as u64,
            "dims": [w, h], "whole": yuv_stats(&frame1, 0, 0, w, h),
        })
    );

    // 主线程上建红色窗口（Accessory 策略：不抢焦点、不进 Dock）。
    let mtm = MainThreadMarker::new().expect("必须在主线程");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let (win_w, win_h) = (400.0_f64, 300.0_f64);
    let pos_a = CGPoint::new(100.0, 100.0); // CG 全局坐标（左上原点）
    let pos_b = CGPoint::new(700.0, 400.0);
    // Cocoa 窗口坐标是左下原点，翻转 Y。
    let cocoa_y = |p: CGPoint| bounds.size.height - p.y - win_h;

    let window = {
        let rect = CGRect::new(
            CGPoint::new(pos_a.x, cocoa_y(pos_a)),
            CGSize::new(win_w, win_h),
        );
        let win = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        win.setBackgroundColor(Some(&NSColor::redColor()));
        win.setOpaque(true);
        win.orderFrontRegardless();
        win
    };
    // 让主 runloop 转一下：窗口服务器要靠它提交合成；只 sleep 是不渲染的。
    spin_runloop(0.8);

    let frame2 = sc.next_frame().expect("第二帧（窗在 A 位）");
    let ra = px_rect(pos_a.x, pos_a.y, win_w, win_h, sx, sy, w, h);
    let stats2 = yuv_stats(&frame2, ra.0, ra.1, ra.2, ra.3);
    let diff12 = mean_abs_luma_diff(&frame1, &frame2);
    println!(
        "{}",
        serde_json::json!({
            "event": "frame2", "t_ms": t0.elapsed().as_millis() as u64,
            "rectA_px": [ra.0, ra.1, ra.2, ra.3],
            "rectA": stats2, "diff_f1_f2": diff12,
        })
    );

    // 移动窗口 A → B。
    window.setFrameOrigin(CGPoint::new(pos_b.x, cocoa_y(pos_b)));
    spin_runloop(0.8);

    let frame3 = sc.next_frame().expect("第三帧（窗在 B 位）");
    let rb = px_rect(pos_b.x, pos_b.y, win_w, win_h, sx, sy, w, h);
    let stats3b = yuv_stats(&frame3, rb.0, rb.1, rb.2, rb.3);
    let stats3a = yuv_stats(&frame3, ra.0, ra.1, ra.2, ra.3);
    let diff23 = mean_abs_luma_diff(&frame2, &frame3);
    println!(
        "{}",
        serde_json::json!({
            "event": "frame3", "t_ms": t0.elapsed().as_millis() as u64,
            "rectB_px": [rb.0, rb.1, rb.2, rb.3],
            "rectB": stats3b, "rectA_after_move": stats3a, "diff_f2_f3": diff23,
        })
    );

    window.close();

    // 断言：窗口矩形呈现纯红指纹（Y 低 + V 高 + U 偏低）；移动后旧位置不再是红。
    let is_red = |s: &Stats| s.mean_y < 120.0 && s.mean_v > 200.0 && s.mean_u < 110.0;
    let not_red = |s: &Stats| s.mean_v < 160.0 || s.mean_y > 150.0;
    let ok_red_a = is_red(&stats2);
    let ok_red_b = is_red(&stats3b);
    let ok_moved = not_red(&stats3a);
    let ok_diff = diff12 > 0.5 && diff23 > 0.5;
    let pass = ok_red_a && ok_red_b && ok_moved && ok_diff;
    println!(
        "{}",
        serde_json::json!({
            "event": "verdict", "pass": pass,
            "red_at_A": ok_red_a, "red_at_B": ok_red_b,
            "old_pos_cleared": ok_moved, "frames_changed": ok_diff,
        })
    );
    std::process::exit(if pass { 0 } else { 1 });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("sck_verify 仅支持 macOS");
    std::process::exit(3);
}

/// 主 runloop 转指定秒数（默认模式），让窗口服务器完成合成。
#[cfg(target_os = "macos")]
fn spin_runloop(seconds: f64) {
    use objc2_core_foundation::{kCFRunLoopDefaultMode, CFRunLoop};
    CFRunLoop::main().expect("主 runloop");
    CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, seconds, false);
}

/// 截屏像素里的窗口矩形（偶对齐），返回 (x, y, w, h)。
#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn px_rect(
    cg_x: f64,
    cg_y: f64,
    cg_w: f64,
    cg_h: f64,
    sx: f64,
    sy: f64,
    cap_w: usize,
    cap_h: usize,
) -> (usize, usize, usize, usize) {
    let x = ((cg_x * sx) as usize).min(cap_w.saturating_sub(2)) & !1;
    let y = ((cg_y * sy) as usize).min(cap_h.saturating_sub(2)) & !1;
    let w = (((cg_w * sx) as usize) & !1).max(2).min(cap_w - x);
    let h = (((cg_h * sy) as usize) & !1).max(2).min(cap_h - y);
    (x, y, w, h)
}

#[cfg(target_os = "macos")]
#[derive(serde::Serialize)]
struct Stats {
    mean_y: f64,
    mean_u: f64,
    mean_v: f64,
}

/// 矩形区域的 Y/U/V 均值。
#[cfg(target_os = "macos")]
fn yuv_stats(frame: &PatternFrame, rx: usize, ry: usize, rw: usize, rh: usize) -> Stats {
    let (w, _h) = frame.dimensions();
    let (y, u, v) = (frame.y(), frame.u(), frame.v());
    let cw = w / 2;
    let (mut sy_, mut su, mut sv, mut n, mut cn) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for row in ry..(ry + rh) {
        for col in rx..(rx + rw) {
            sy_ += y[row * w + col] as f64;
            n += 1.0;
            if row % 2 == 0 && col % 2 == 0 {
                let ci = (row / 2) * cw + col / 2;
                su += u[ci] as f64;
                sv += v[ci] as f64;
                cn += 1.0;
            }
        }
    }
    Stats {
        mean_y: if n > 0.0 { sy_ / n } else { 0.0 },
        mean_u: if cn > 0.0 { su / cn } else { 0.0 },
        mean_v: if cn > 0.0 { sv / cn } else { 0.0 },
    }
}

/// 全帧 Y 的平均绝对差。
#[cfg(target_os = "macos")]
fn mean_abs_luma_diff(a: &PatternFrame, b: &PatternFrame) -> f64 {
    let (w, h) = a.dimensions();
    let (ya, yb) = (a.y(), b.y());
    let mut sum = 0.0_f64;
    for row in 0..h {
        for col in 0..w {
            let i = row * w + col;
            sum += (ya[i] as i32 - yb[i] as i32).abs() as f64;
        }
    }
    sum / ((w * h) as f64).max(1.0)
}

/// 非 macOS 没有真采屏可验：占位 main（没有它，example target 在没有 main
/// 的情况下编不过——Windows CI 的 exit 1 就是它）。
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("sck_verify is macOS-only in this tree");
    std::process::exit(2);
}
