// macOS 被控端的画面采集：ScreenCaptureKit（SCStream/SCScreenshotManager）→ CVPixelBuffer。
// 帧以 BGRA/420f 像素缓冲的形式交给 `super::encoder` 做 H.264 编码。
//
// ⚠️ 验收期间的可用性说明（诚实声明）：
// SCK 首次使用会触发「屏幕录制」系统授权弹窗，而本次验收的红线是**不点系统弹窗**。
// 所以这个实现给出完整的接入点（`ScreenCapture`），但 `new()` 在本构建里直接返回
// Err —— 视频泵会退回测试图案（encoder.rs）。真实采集留作后续工作，详见
// docs/remote-desktop.md 与验收报告的「未验证项」。

/// 采集到的下一帧 YUV420；None 表示本帧不可用（视频泵退回图案）。
#[cfg(target_os = "macos")]
pub struct ScreenCapture {
    _priv: (),
}

#[cfg(target_os = "macos")]
impl ScreenCapture {
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        // 需要屏幕录制授权（系统弹窗）；本验收不触碰系统弹窗，直接退回测试图案。
        let _ = (width, height);
        Err("ScreenCaptureKit capture not enabled in this build: needs the screen-recording permission dialog, which the acceptance run must not trigger (falls back to the test pattern)".to_string())
    }

    pub fn next_frame(&self) -> Option<crate::remote::encoder::PatternFrame> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn screen_capture_is_honestly_disabled() {
        let r = super::ScreenCapture::new(640, 360);
        assert!(
            r.is_err(),
            "SCK must stay disabled until the permission dialog can be accepted"
        );
    }
}
