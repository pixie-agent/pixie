// macOS 被控端的画面采集：ScreenCaptureKit（SCStream/SCScreenshotManager）→ CVPixelBuffer。
// 帧以 BGRA/420f 像素缓冲的形式交给 `super::encoder` 做 H.264 编码。
