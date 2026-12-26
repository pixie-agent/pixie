fn main() {
    // remote 桥命令以 inlined plugin 形式暴露 ACL（remote-view 窗口加载的是外部
    // /view 页面；tauri 对 remote origin 的 invoke 一律要过 ACL，应用自有命令
    // 只在 local origin 免检，因此这组命令必须挂插件命名空间并授权给 remote 能力）。
    tauri_build::try_build(
        tauri_build::Attributes::new().plugin(
            "remote-bridge",
            tauri_build::InlinedPlugin::new()
                .commands(&[
                    "remote_clipboard_read",
                    "remote_clipboard_write",
                    "remote_downloads_path",
                    "remote_file_begin",
                    "remote_file_data",
                    "remote_file_end",
                    "remote_file_fail",
                    "remote_m0_report",
                ])
                .default_permission(tauri_build::DefaultPermissionRule::AllowAllCommands),
        ),
    )
    .expect("failed to run tauri-build");

    // ScreenCaptureKit 需要 macOS 14+。ObjC 类引用在 dyld 是启动期急绑定，
    // 弱化整个 framework 后老系统上引用为 NULL、不会启动即崩；capture.rs 里
    // 再用 Darwin 版本守卫保证永不解引用 NULL（无权限/老系统 → 测试图案）。
    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-arg-bins=-Wl,-weak_framework,ScreenCaptureKit");
}
