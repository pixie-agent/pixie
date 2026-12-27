// 控制端查看窗口背后的一组 Tauri 命令：剪贴板桥（9.1/9.5）、文件落盘桥（9.4）、
// M0 验收上报。窗口侧的注入脚本见 `viewer.rs`。
//
// 剪贴板红线：开发/验收模式（PIXIE_REMOTE_DEV_SAFE=1）绝不碰系统剪贴板——
// readText 返回固定哨兵值（每秒一次的轮询也不会读到真实剪贴板），
// writeText 写进临时文件。生产路径走 arboard。

use base64::Engine as _;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{AppHandle, Manager};

/// 开发/验收模式（PIXIE_REMOTE_DEV_SAFE 设了就算，值不限）：剪贴板一律关、
/// 注入一律 dry-run、测试图案可出现、权限命令绝不弹窗。host.rs 起宿主时
/// 也读它（画面源决策）。
pub fn dev_safe() -> bool {
    std::env::var("PIXIE_REMOTE_DEV_SAFE").is_ok()
}

/// 注入器 sidecar 的默认路径：`PIXIE_REMOTE_INJECTOR` 显式指定优先；否则取
/// 主程序同目录下的 `p2ps-injector`（tauri externalBin 的落盘位置——开发时在
/// target/debug/，打包后在 .app/Contents/MacOS/）。找不到返回 None。
fn default_injector_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("PIXIE_REMOTE_INJECTOR") {
        if !p.trim().is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    let exe = std::env::current_exe().ok()?;
    let sidecar = exe.parent()?.join(if cfg!(windows) {
        "p2ps-injector.exe"
    } else {
        "p2ps-injector"
    });
    sidecar.is_file().then_some(sidecar)
}

// ── 剪贴板 ────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn remote_clipboard_read() -> Result<String, String> {
    if dev_safe() {
        // 固定哨兵：轮询拿到的一直是它，等于「剪贴板没变」，不会触发回写
        return Ok("\u{0}pixie-dev-safe\u{0}".into());
    }
    tauri::async_runtime::spawn_blocking(|| {
        arboard::Clipboard::new()
            .and_then(|mut c| c.get_text())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn remote_clipboard_write(text: String) -> Result<(), String> {
    // 9.1：上限 8192 个码点
    if text.chars().count() > super::protocol::MAX_CLIPBOARD_CODEPOINTS {
        return Err("clipboard text too long".into());
    }
    if dev_safe() {
        let mut path = std::env::temp_dir();
        path.push("pixie-m0-clip.txt");
        let _ = std::fs::write(path, text.as_bytes());
        return Ok(());
    }
    tauri::async_runtime::spawn_blocking(move || {
        arboard::Clipboard::new()
            .and_then(|mut c| c.set_text(text))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── 文件落盘（9.4）───────────────────────────────────────────────────────

struct FileSave {
    path: PathBuf,
    file: std::fs::File,
    written: u64,
    /// 手机申报的总字节数（9.4）。目前只用于记录；真正的上限按已写字节算。
    #[allow(dead_code)]
    declared_size: f64,
}

fn file_saves() -> &'static Mutex<HashMap<String, FileSave>> {
    static MAP: OnceLock<Mutex<HashMap<String, FileSave>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 9.4 的文件名消毒：去掉路径成分与控制字符，最多 180 字节。
fn sanitize_file_name(raw: &str) -> String {
    let name = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .collect::<String>();
    let name = name.trim().trim_start_matches('.').to_string();
    if name.is_empty() {
        return "file".into();
    }
    let mut out = name;
    while out.len() > 180 {
        out.pop();
    }
    out
}

fn downloads_dir(app: &AppHandle) -> Result<PathBuf, String> {
    if let Ok(dir) = std::env::var("PIXIE_REMOTE_DOWNLOADS_DIR") {
        if !dir.trim().is_empty() {
            let p = PathBuf::from(dir);
            std::fs::create_dir_all(&p).map_err(|e| e.to_string())?;
            return Ok(p);
        }
    }
    app.path().download_dir().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn remote_downloads_path(app: AppHandle) -> Result<String, String> {
    downloads_dir(&app).map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn remote_file_begin(
    app: AppHandle,
    id: String,
    name: String,
    size: f64,
) -> Result<(), String> {
    if id.chars().count() > 128 {
        return Err("bad file id".into());
    }
    let dir = downloads_dir(&app)?;
    // 9.4：传输中的临时文件带 .p2ps-<id>.part 后缀，完成时才改名
    let safe = sanitize_file_name(&name);
    let mut path = dir.join(format!(".p2ps-{id}-{safe}.part"));
    if path.as_os_str().len() > 1024 {
        path = dir.join(format!(".p2ps-{id}.part"));
    }
    let file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
    file_saves()
        .lock()
        .map_err(|_| "file map poisoned")?
        .insert(
            id,
            FileSave {
                path,
                file,
                written: 0,
                declared_size: size,
            },
        );
    Ok(())
}

#[tauri::command]
pub async fn remote_file_data(id: String, data_b64: String) -> Result<(), String> {
    let data = base64::engine::general_purpose::STANDARD
        .decode(data_b64.as_bytes())
        .map_err(|e| format!("bad base64: {e}"))?;
    let mut map = file_saves().lock().map_err(|_| "file map poisoned")?;
    let save = map
        .get_mut(&id)
        .ok_or_else(|| "unknown file id".to_string())?;
    // 9.4：单文件 2 GiB 上限
    if save.written + data.len() as u64 > 2 * 1024 * 1024 * 1024 {
        return Err("file too large".into());
    }
    save.file.write_all(&data).map_err(|e| e.to_string())?;
    save.written += data.len() as u64;
    Ok(())
}

#[tauri::command]
pub async fn remote_file_end(app: AppHandle, id: String) -> Result<String, String> {
    let mut map = file_saves().lock().map_err(|_| "file map poisoned")?;
    let save = map
        .remove(&id)
        .ok_or_else(|| "unknown file id".to_string())?;
    drop(map);
    let mut file = save.file;
    file.flush().map_err(|e| e.to_string())?;
    file.sync_all().ok();
    drop(file);
    // 完成时才落到真实文件名（.p2ps-<id>-… .part → 名字本身）
    let final_name = save
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.split_once('-').map(|(_, rest)| rest))
        .and_then(|rest| rest.strip_suffix(".part"))
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("p2ps-file-{id}"));
    let final_path = save.path.with_file_name(&final_name);
    // 不覆盖已存在的文件：加序号
    let mut final_path = final_path;
    let mut n = 1;
    while final_path.exists() {
        let stem = std::path::Path::new(&final_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let ext = std::path::Path::new(&final_name)
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{s}"))
            .unwrap_or_default();
        n += 1;
        final_path = save.path.with_file_name(format!("{stem} ({n}){ext}"));
    }
    std::fs::rename(&save.path, &final_path).map_err(|e| e.to_string())?;
    let _ = app;
    Ok(final_path.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn remote_file_fail(id: String, reason: String) -> Result<(), String> {
    let mut map = file_saves().lock().map_err(|_| "file map poisoned")?;
    if let Some(save) = map.remove(&id) {
        drop(map);
        let _ = std::fs::remove_file(&save.path);
        log::info!("[remote] file transfer {} failed: {reason}", id);
    }
    Ok(())
}

// ── M0 验收上报（调试构建 + 开发钩子才会被页面调用）─────────────────────

#[tauri::command]
pub async fn remote_m0_report(line: String) -> Result<(), String> {
    log::warn!(
        "[remote] m0 report reached rust: {}",
        &line[..line.len().min(80)]
    );
    if !super::viewer::m0_report_allowed() {
        return Ok(()); // 生产：静默忽略
    }
    let mut path = std::env::temp_dir();
    path.push("pixie-m0-report.jsonl");
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    writeln!(f, "{line}").map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::signal_core;

    #[test]
    fn sanitize() {
        assert_eq!(sanitize_file_name("报告.pdf"), "报告.pdf");
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("a\u{0}b.txt"), "ab.txt");
        assert_eq!(sanitize_file_name(""), "file");
        assert_eq!(sanitize_file_name("..."), "file");
        assert_eq!(sanitize_file_name(&"x".repeat(300)).len(), 180);
    }

    fn settings(cloud_url: &str, signal_key: &str) -> RemoteOfficeSettings {
        RemoteOfficeSettings {
            cloud_url: cloud_url.into(),
            signal_key: signal_key.into(),
            ..Default::default()
        }
    }

    #[test]
    fn cloud_defaults_to_open_mode() {
        // 无 env、无设置：默认站点 + 开放模式（新 h），这是「通用连接」的默认形态
        let CloudDecision::Run(cfg) = resolve_cloud_parts(
            &settings("", ""),
            None,
            None,
            "h0".into(),
            "abcdefghijklmnop".into(),
            "本机".into(),
        ) else {
            panic!("默认应开启云端信令");
        };
        assert_eq!(cfg.base, DEFAULT_CLOUD_BASE);
        assert_eq!(cfg.room, "abcdefghijklmnop");
        match cfg.auth {
            CloudAuth::Open { host_credential } => assert_eq!(host_credential, "h0"),
            CloudAuth::Keyed { .. } => panic!("无密钥必须是开放模式"),
        }
    }

    #[test]
    fn cloud_explicit_off_switches() {
        // 设置开关关 → Off
        let mut s = settings("", "");
        s.cloud_enabled = Some(false);
        assert!(matches!(
            resolve_cloud_parts(&s, None, None, "h".into(), "r".into(), "n".into()),
            CloudDecision::Off
        ));
        // env 站点显式空串 → Off（冒烟/测试约定）
        assert!(matches!(
            resolve_cloud_parts(
                &settings("", ""),
                Some("  ".into()),
                None,
                "h".into(),
                "r".into(),
                "n".into()
            ),
            CloudDecision::Off
        ));
    }

    #[test]
    fn cloud_env_beats_settings() {
        // 站点：env > 设置 > 默认
        let CloudDecision::Run(cfg) = resolve_cloud_parts(
            &settings("https://self.example.com", ""),
            Some(" https://env.example.com/ ".into()),
            None,
            "h".into(),
            "r".into(),
            "n".into(),
        ) else {
            panic!("应正常开启");
        };
        assert_eq!(cfg.base, "https://env.example.com");
        let CloudDecision::Run(cfg) = resolve_cloud_parts(
            &settings("https://self.example.com", ""),
            None,
            None,
            "h".into(),
            "r".into(),
            "n".into(),
        ) else {
            panic!("应正常开启");
        };
        assert_eq!(cfg.base, "https://self.example.com");
        // 密钥：env > 设置；密钥够长 → keyed 模式
        let CloudDecision::Run(cfg) = resolve_cloud_parts(
            &settings("", "settings-key-at-least-16ch"),
            None,
            Some("env-key-at-least-16ch!".into()),
            "h".into(),
            "r".into(),
            "n".into(),
        ) else {
            panic!("应正常开启");
        };
        match cfg.auth {
            CloudAuth::Keyed { service_key } => assert_eq!(service_key, "env-key-at-least-16ch!"),
            CloudAuth::Open { .. } => panic!("有密钥必须是 keyed 模式"),
        }
    }

    #[test]
    fn cloud_short_key_is_invalid_not_fallback() {
        // 太短的密钥：公网信令直接不开（不再静默降级成开放模式），给原因键
        match resolve_cloud_parts(
            &settings("", "short"),
            None,
            None,
            "h".into(),
            "r".into(),
            "n".into(),
        ) {
            CloudDecision::Invalid("short-key") => {}
            other => panic!("短密钥必须 Invalid(\"short-key\")，得到 {other:?}"),
        }
        // 15 字符（边界-1）同样拒绝，16 字符放行
        match resolve_cloud_parts(
            &settings("", "123456789012345"),
            None,
            None,
            "h".into(),
            "r".into(),
            "n".into(),
        ) {
            CloudDecision::Invalid("short-key") => {}
            other => panic!("15 字符必须 Invalid(\"short-key\")，得到 {other:?}"),
        }
        let CloudDecision::Run(cfg) = resolve_cloud_parts(
            &settings("", "1234567890123456"),
            None,
            None,
            "h".into(),
            "r".into(),
            "n".into(),
        ) else {
            panic!("16 字符应放行");
        };
        assert!(matches!(cfg.auth, CloudAuth::Keyed { .. }));
    }

    #[test]
    fn cloud_bad_url_is_invalid_not_loop() {
        // 解析不出主机的输入绝不进连接循环，给原因键 invalid-url
        for bad in ["not a url", "ftp://x.example.com", "http://", "://"] {
            match resolve_cloud_parts(
                &settings(bad, ""),
                None,
                None,
                "h".into(),
                "r".into(),
                "n".into(),
            ) {
                CloudDecision::Invalid("invalid-url") => {}
                other => panic!("{bad:?} 必须 Invalid(\"invalid-url\")，得到 {other:?}"),
            }
        }
    }

    #[test]
    fn cloud_http_upgrades_to_https_off_loopback() {
        // 非回环：http/ws 一律自动升级 https
        for (raw, want) in [
            ("http://p2ps.example.com", "https://p2ps.example.com"),
            ("ws://p2ps.example.com", "https://p2ps.example.com"),
            ("p2ps.example.com", "https://p2ps.example.com"),
        ] {
            let CloudDecision::Run(cfg) = resolve_cloud_parts(
                &settings(raw, ""),
                None,
                None,
                "h".into(),
                "r".into(),
                "n".into(),
            ) else {
                panic!("{raw:?} 应正常开启");
            };
            assert_eq!(cfg.base, want, "{raw:?} 必须升级成 https");
        }
        // 非回环 https 原样（去掉末尾斜杠）
        let CloudDecision::Run(cfg) = resolve_cloud_parts(
            &settings("https://p2ps.example.com/x", ""),
            None,
            None,
            "h".into(),
            "r".into(),
            "n".into(),
        ) else {
            panic!("应正常开启");
        };
        assert_eq!(cfg.base, "https://p2ps.example.com/x");
    }

    #[test]
    fn cloud_loopback_allows_http() {
        // 回环（wrangler dev 联调）：http/ws 保持明文，不被升级
        for (raw, want) in [
            ("http://127.0.0.1:8787", "http://127.0.0.1:8787"),
            ("http://localhost:8787/", "http://localhost:8787"),
            ("ws://localhost:8787", "http://localhost:8787"),
            ("wss://[::1]:8787", "https://[::1]:8787"),
            ("127.0.0.1:8787", "https://127.0.0.1:8787"),
        ] {
            let CloudDecision::Run(cfg) = resolve_cloud_parts(
                &settings(raw, ""),
                None,
                None,
                "h".into(),
                "r".into(),
                "n".into(),
            ) else {
                panic!("{raw:?} 应正常开启");
            };
            assert_eq!(cfg.base, want, "{raw:?} 的归一化结果不对");
        }
    }

    #[test]
    fn cloud_loopback_lookalikes_are_not_loopback() {
        // 复核抓到的绕过回归测试：`127.` 开头的**域名**不是本机（独立复核实测
        // 旧实现 starts_with("127.") 全部误判成回环）。这些输入必须升级成 https
        for (raw, want) in [
            (
                "http://127.0.0.1.evil.com:8787",
                "https://127.0.0.1.evil.com:8787",
            ),
            ("http://127.evil.com", "https://127.evil.com"),
            // 百分号编码的点号：url crate 对特殊 scheme 的主机先做 percent-decode
            // + 域名处理，等价于 127.0.0.1.evil.com
            ("http://127.0.0.1%2Eevil.com", "https://127.0.0.1.evil.com"),
            (
                "HTTP://127.0.0.1.EVIL.COM:8787",
                "https://127.0.0.1.evil.com:8787",
            ),
            ("http://localhost.evil.com", "https://localhost.evil.com"),
            ("http://evillocalhost", "https://evillocalhost"),
        ] {
            match resolve_cloud_parts(
                &settings(raw, ""),
                None,
                None,
                "h".into(),
                "r".into(),
                "n".into(),
            ) {
                CloudDecision::Run(cfg) => {
                    assert_eq!(cfg.base, want, "{raw:?} 必须升级成 https（域名不是本机）");
                }
                other => panic!("{raw:?} 应正常开启（非回环升级），得到 {other:?}"),
            }
        }
    }

    #[test]
    fn cloud_loopback_ip_forms_still_allowed() {
        // 真回环的各类写法仍然允许明文 http
        for (raw, want) in [
            ("http://127.0.0.1", "http://127.0.0.1"),
            ("http://127.4.2.1:8787", "http://127.4.2.1:8787"),
            ("http://[::1]:8787", "http://[::1]:8787"),
            // IPv4 映射写法：还原成 IPv4 后是 127/8 → 回环。（url crate 的序列化
            // 是十六进制尾 ::ffff:7f00:1，浏览器 WHATWG 是点分 ::ffff:127.0.0.1——
            // 只是显示差异，判定一致：都还原成 127.0.0.1。）
            (
                "http://[::ffff:127.0.0.1]:8787",
                "http://[::ffff:7f00:1]:8787",
            ),
            ("http://LOCALHOST:8787", "http://localhost:8787"),
            ("http://a.localhost:8787", "http://a.localhost:8787"),
        ] {
            let CloudDecision::Run(cfg) = resolve_cloud_parts(
                &settings(raw, ""),
                None,
                None,
                "h".into(),
                "r".into(),
                "n".into(),
            ) else {
                panic!("{raw:?} 应正常开启");
            };
            assert_eq!(cfg.base, want, "{raw:?} 的回环判定结果不对");
            assert!(cfg.base.starts_with("http://"), "{raw:?} 必须保持明文 http");
        }
    }

    #[test]
    fn pair_dump_written_0600_and_removed_when_disabled() {
        // 用独立临时目录，不碰全局 env：直接调两个落盘助手
        let dir = std::env::temp_dir().join(format!(
            "pixie-pair-dump-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = pair_dump_path(&dir);
        // 写入 + 权限必须压到 0600
        write_pair_dump_file(&path, &serde_json::json!({"room": "abcdefghijklmnop"})).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "pair-dump 权限必须是 0600，实际 {mode:o}"
            );
        }
        assert!(path.exists());
        // 开关没带时下次启动要删旧文件
        remove_pair_dump_file_ok(&dir);
        assert!(!path.exists());
        // 幂等：再删一次也不报错
        remove_pair_dump_file_ok(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn room_and_host_credential_fresh_per_start() {
        // 每次开被控必须换新房间 id + 新宿主凭据（服务端规则：空房间第一个 h
        // 成为宿主、重连必须同一个 h——不复用才能避免旧房间残留）。
        let r1 = new_room_id();
        let r2 = new_room_id();
        let h1 = new_host_credential();
        let h2 = new_host_credential();
        assert_ne!(r1, r2);
        assert_ne!(h1, h2);
        assert!(signal_core::is_room_id(&r1));
        assert_eq!(h1.len(), signal_core::CREDENTIAL_CHARS);
    }
}

// ── 宿主会话（远程办公）──────────────────────────────────────────────────
//
// LAN 形态：本机起 LAN 信令服务器 + 以宿主身份连上去。房间号 / 凭据 / 配对
// 码 / 令牌每次启动重新生成（重启即失效）。云端形态（试用站点）的 service key
// 存在设置里，不进 git / 日志；这里给配置入口。

use super::host::{
    spawn_host, CloudAuth, CloudSignalConfig, HostConfig, HostHandle, HostStatus, TurnConfig,
};
use super::signal_core::{constant_time_equal, new_host_credential, new_room_id, ticket_for};
use std::sync::atomic::{AtomicU16, Ordering as AtomicOrdering};
use tokio::sync::Mutex as AsyncMutex;

struct HostRuntime {
    handle: HostHandle,
    lan_handle: tokio::task::JoinHandle<()>,
    lan_port: u16,
    room: String,
    name: String,
    /// 云端信令（Some = 同时挂云端信令，公网配对链接可用；None = 只挂 LAN）。
    /// 开放模式下任何构建都默认 Some（见 resolve_cloud）。
    cloud: Option<CloudSignalConfig>,
    /// 当前生效的 TURN 中继（UI 只回显 URL；凭据不进 IPC/日志）。
    turn_url: String,
    turn_active: bool,
}

static HOST_RUNTIME: OnceLock<AsyncMutex<Option<HostRuntime>>> = OnceLock::new();

fn host_runtime() -> &'static AsyncMutex<Option<HostRuntime>> {
    HOST_RUNTIME.get_or_init(|| AsyncMutex::new(None))
}

static LAST_LAN_PORT: AtomicU16 = AtomicU16::new(0);

fn host_status_snapshot(rt: &Option<HostRuntime>) -> HostStatus {
    match rt {
        Some(r) => r.handle.status.borrow().clone(),
        None => HostStatus::default(),
    }
}

/// 主显示器的几何（物理像素），拿不到就退回 1920×1080。
fn display_geom(app: &AppHandle) -> crate::remote::protocol::DisplayGeom {
    let monitor = app.primary_monitor().ok().flatten();
    match monitor {
        Some(m) => {
            let s = m.size();
            let pos = m.position();
            crate::remote::protocol::DisplayGeom {
                x: pos.x as i64,
                y: pos.y as i64,
                width: s.width.clamp(320, 1920),
                height: s.height.clamp(240, 1080),
            }
        }
        None => crate::remote::protocol::DisplayGeom {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
    }
}

/// 虚拟接口前缀：VPN/隧道/无线辅助口。手机扫码访问的是局域网物理网卡，
/// 这些口的地址（如 WARP 全局模式的 utun4 → 172.16.x.x）对端不可达。
fn is_virtual_iface(name: &str) -> bool {
    const VIRTUAL_PREFIXES: [&str; 6] = ["utun", "ppp", "awdl", "llw", "bridge", "lo"];
    VIRTUAL_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// 纯逻辑（不碰系统，便于单测）：从接口地址表里挑局域网 IPv4。
/// 先看默认路由的源地址是否落在物理网卡上（最符合「对端可达」的那张），
/// 否则退回第一个 UP 状态物理网卡的 IPv4。
fn pick_lan_ip(
    ifaces: &[(String, Vec<std::net::IpAddr>)],
    default_ip: Option<std::net::IpAddr>,
) -> Option<std::net::IpAddr> {
    if let Some(ip) = default_ip {
        if ip.is_ipv4()
            && ifaces
                .iter()
                .any(|(name, ips)| !is_virtual_iface(name) && ips.contains(&ip))
        {
            return Some(ip);
        }
    }
    ifaces
        .iter()
        .filter(|(name, _)| !is_virtual_iface(name))
        .flat_map(|(_, ips)| ips.iter())
        .find(|ip| ip.is_ipv4() && !ip.is_loopback())
        .copied()
}

/// 本机的局域网 IP。UDP connect 只选路由不发包；但全局 VPN（如 WARP 的
/// utun）会抢走默认路由、源地址变成隧道地址，所以 macOS 上改从接口表里
/// 挑物理网卡的地址（见 pick_lan_ip 的优先级）。
#[cfg(target_os = "macos")]
fn lan_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("223.5.5.5:80").ok()?; // 阿里 DNS：国内路由普遍可达；仅用于选源地址
    let default_ip = sock.local_addr().ok()?.ip();
    pick_lan_ip(&local_ifaces(), Some(default_ip)).map(|ip| ip.to_string())
}

/// 非 macOS 保持原实现：UDP connect 的源地址即默认路由地址。
#[cfg(not(target_os = "macos"))]
fn lan_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("223.5.5.5:80").ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

/// 枚举本机 UP 状态接口的 IPv4 地址（getifaddrs；只读，不改网络配置）。
#[cfg(target_os = "macos")]
fn local_ifaces() -> Vec<(String, Vec<std::net::IpAddr>)> {
    let mut out: Vec<(String, Vec<std::net::IpAddr>)> = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                .to_string_lossy()
                .into_owned();
            let addr = ifa.ifa_addr;
            let up = (ifa.ifa_flags & libc::IFF_UP as libc::c_uint) != 0;
            if up && !addr.is_null() && (*addr).sa_family as i32 == libc::AF_INET {
                let sa = addr as *const libc::sockaddr_in;
                let ip = std::net::Ipv4Addr::from(u32::from_be((*sa).sin_addr.s_addr));
                match out.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, ips)) => ips.push(std::net::IpAddr::V4(ip)),
                    None => out.push((name, vec![std::net::IpAddr::V4(ip)])),
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

#[tauri::command]
pub async fn remote_host_start(app: AppHandle) -> Result<HostStatus, String> {
    let mut guard = host_runtime().lock().await;
    if let Some(rt) = guard.as_ref() {
        return Ok(rt.handle.status.borrow().clone());
    }
    let room = new_room_id();
    let credential = new_host_credential();
    // 一份 Pairing 三处共用：宿主 SRP 密码、QR 链接令牌、LAN 票据。
    let pairing = super::pairing::Pairing::new();
    let ticket = ticket_for(pairing.token());
    let ticket_slot = Arc::new(std::sync::RwLock::new(ticket.clone()));
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Pixie Host".to_string());

    let want_port: u16 = std::env::var("PIXIE_REMOTE_LAN_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(18990);
    let (lan_handle, mut port_rx) = super::lan::spawn_lan_server(super::lan::LanConfig {
        room: room.clone(),
        host_credential: credential.clone(),
        host_name: name.clone(),
        want_port,
        verify_ticket: {
            let slot = ticket_slot.clone();
            Arc::new(move |presented: &str| {
                let current = slot.read().map(|w| w.clone()).unwrap_or_default();
                constant_time_equal(presented, &current)
            })
        },
    });
    let lan_port = port_rx.recv().await.unwrap_or(0);
    if lan_port == 0 {
        return Err("LAN 信令端口绑定失败（18990 起都被占）".into());
    }
    LAST_LAN_PORT.store(lan_port, AtomicOrdering::SeqCst);

    // 信令 URL：连本机的 LAN 房间（宿主角色）。日志里绝不打印带凭据的完整 URL。
    let signal_url = format!(
        "ws://127.0.0.1:{}/signal?r={}&role=host&h={}&v=2&name={}",
        lan_port,
        room,
        credential,
        urlencode(&name),
    );

    // 验收红线：PIXIE_REMOTE_DEV_SAFE=1 时剪贴板一律关闭、注入一律 dry-run。
    let safe = dev_safe();
    // 注入器路径：环境变量优先，否则用打进包里的 sidecar（tauri externalBin 把
    // binaries/p2ps-injector-<triple> 放到主程序同目录，见 scripts/build-injector.sh）。
    // 都没有 = 输入注入不可用（协议里回 no injector）。生产默认真注入，
    // DEV_SAFE=1 时 injector_dry_run 只构造事件不投递。
    let injector_path = default_injector_path();
    let turn = resolve_turn(&app);
    if let Some(t) = &turn {
        // 中继 URL 可以进日志（无凭据）；用户名/密码绝不打印
        log::info!("[remote] TURN 中继：{}", t.urls.join(","));
    }
    let turn_url = turn
        .as_ref()
        .and_then(|t| t.urls.first().cloned())
        .unwrap_or_default();
    let turn_active = turn.is_some();
    let (cloud, cloud_invalid) = match resolve_cloud(&app, &room, &name) {
        CloudDecision::Off => (None, None),
        CloudDecision::Invalid(reason) => (None, Some(reason)),
        CloudDecision::Run(cfg) => (Some(cfg), None),
    };
    if let Some(c) = &cloud {
        // 不打印密钥/凭据/完整地址：只说挂了云端与模式
        let mode = match c.auth {
            CloudAuth::Keyed { .. } => "keyed",
            CloudAuth::Open { .. } => "open",
        };
        log::info!("[remote] 云端信令已启用（{mode} 模式）");
    }

    let cfg = HostConfig {
        room: room.clone(),
        credential,
        name: name.clone(),
        control: true,
        turn,
        signal_url,
        cloud_signal: cloud.clone(),
        cloud_invalid,
        display: display_geom(&app),
        pairing,
        ticket_slot: Some(ticket_slot),
        clipboard: !safe,
        clipboard_push: !safe,
        files: true,
        // 真采屏：生产默认开；DEV_SAFE=1 默认关（图案可预期，验收不碰权限弹窗）。
        // PIXIE_REMOTE_USE_SCREEN=1/0 可强制覆盖，便于在 DEV_SAFE 下验证真采屏。
        use_screen: match std::env::var("PIXIE_REMOTE_USE_SCREEN").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => !safe,
        },
        injector_path,
        injector_dry_run: safe,
    };
    let handle = spawn_host(cfg)?;
    let runtime = HostRuntime {
        handle,
        lan_handle,
        lan_port,
        room,
        name,
        cloud,
        turn_url,
        turn_active,
    };
    let status = runtime.handle.status.borrow().clone();
    // 测试钩子（默认关）：PIXIE_REMOTE_PAIR_DUMP=1 时把本会话的配对链接写入
    // 数据目录的 pair-dump.json，供 E2E 观看端取用（先例：host.rs 的
    // PIXIE_REMOTE_SDP_DUMP）。文件里有 k/g/房间号：权限压到 0600（属主可
    // 读写）；下次启动没带这个开关时把旧文件删掉，不常驻磁盘。凭据不进日志。
    if std::env::var("PIXIE_REMOTE_PAIR_DUMP").as_deref() == Ok("1") {
        let token = status.token.clone();
        let ip = lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
        let lan_pair_url = format!(
            "http://{}:{}/pair?r={}&k={}&n={}",
            ip,
            runtime.lan_port,
            runtime.room,
            token,
            urlencode(&runtime.name),
        );
        let cloud_pair_url = runtime.cloud.as_ref().map(|c| c.pair_url(&token));
        let dump = serde_json::json!({
            "room": runtime.room,
            "lanPort": runtime.lan_port,
            "lanPairUrl": lan_pair_url,
            "cloudPairUrl": cloud_pair_url,
        });
        match crate::data_dir() {
            Ok(dir) => match write_pair_dump_file(&pair_dump_path(&dir), &dump) {
                Ok(()) => {
                    log::info!("[remote] pair-dump 已写入（0600，路径见数据目录，内容不进日志）")
                }
                Err(e) => log::warn!("[remote] pair-dump 写入失败：{e}"),
            },
            Err(e) => log::warn!("[remote] pair-dump 数据目录解析失败：{e}"),
        }
    } else {
        remove_pair_dump_file_ok(&crate::data_dir().unwrap_or_default());
    }
    *guard = Some(runtime);
    Ok(status)
}

/// pair-dump.json 的落盘路径（数据目录下固定文件名）。
fn pair_dump_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("pair-dump.json")
}

/// 写 pair-dump 文件并把权限压到 0600（非 unix 平台没有 POSIX 权限位，
/// 保持默认——该钩子只在开发/验收机上用）。
fn write_pair_dump_file(path: &std::path::Path, dump: &serde_json::Value) -> Result<(), String> {
    std::fs::write(path, dump.to_string()).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 删除 pair-dump 文件（不存在 = 幂等成功；dir 无效时最坏删不掉，无害）。
fn remove_pair_dump_file_ok(dir: &std::path::Path) {
    let _ = std::fs::remove_file(pair_dump_path(dir));
}

#[tauri::command]
pub async fn remote_host_stop() -> Result<(), String> {
    let mut guard = host_runtime().lock().await;
    if let Some(rt) = guard.take() {
        let _ = rt.handle.tx.send(super::host::HostCmd::Stop).await;
        rt.lan_handle.abort();
    }
    Ok(())
}

#[tauri::command]
pub async fn remote_host_status() -> Result<HostStatus, String> {
    let guard = host_runtime().lock().await;
    Ok(host_status_snapshot(&guard))
}

#[tauri::command]
pub async fn remote_host_rotate_code() -> Result<HostStatus, String> {
    let guard = host_runtime().lock().await;
    if let Some(rt) = guard.as_ref() {
        let _ = rt.handle.tx.send(super::host::HostCmd::RotateSecret).await;
    }
    Ok(host_status_snapshot(&guard))
}

#[tauri::command]
pub async fn remote_host_set_control(on: bool) -> Result<HostStatus, String> {
    let guard = host_runtime().lock().await;
    if let Some(rt) = guard.as_ref() {
        let _ = rt
            .handle
            .tx
            .send(super::host::HostCmd::SetControl(on))
            .await;
    }
    Ok(host_status_snapshot(&guard))
}

/// 打开系统设置里「隐私与安全性 › …」某个面板（pane 如 Privacy_ScreenCapture）。
#[cfg(target_os = "macos")]
fn open_system_privacy_pane(pane: &str) {
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
    if let Err(e) = std::process::Command::new("open").arg(&url).spawn() {
        log::warn!("[remote] 打开系统设置失败（{url}）：{e}");
    }
}

/// 「去授权」（屏幕录制）：请求系统授权——首次会弹系统授权窗；被明确拒绝过
/// 的 App 系统不再弹（推断自系统文档，弹窗/授权后恢复这两段本机没验过），
/// 没拿到就打开系统设置的面板让用户手动加。返回当前授权状态。
/// 红线：DEV_SAFE 下绝不触发授权弹窗（宿主启动与验收路径不碰权限），就算
/// UI 因故显示了按钮、后端也直接拒绝。
#[tauri::command]
pub async fn remote_host_request_screen_permission() -> Result<bool, String> {
    if dev_safe() {
        return Err(
            "DEV_SAFE 下不触发授权弹窗（验收红线）：去掉 PIXIE_REMOTE_DEV_SAFE 再试".into(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        let granted = super::capture::request_screen_capture_access();
        if granted || super::capture::preflight_screen_capture() {
            return Ok(true);
        }
        open_system_privacy_pane("Privacy_ScreenCapture");
        // 用户可能当场勾上（设置面板改完立即生效与否系统定，宿主泵 5 秒重查
        // 会自动接上）；这里只回报查询时点的状态。
        Ok(super::capture::preflight_screen_capture())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(true)
    }
}

/// 「去授权」（辅助功能）：这个权限没有编程请求接口，直接打开系统设置面板。
#[tauri::command]
pub async fn remote_host_request_accessibility_permission() -> Result<(), String> {
    if dev_safe() {
        return Err(
            "DEV_SAFE 下不打开系统设置（验收红线）：去掉 PIXIE_REMOTE_DEV_SAFE 再试".into(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        open_system_privacy_pane("Privacy_Accessibility");
    }
    Ok(())
}

/// 公网信令站点基址（可用设置/PIXIE_REMOTE_CLOUD_URL 覆盖）。
const DEFAULT_CLOUD_BASE: &str = "https://p2ps.1forgen.site";

/// 免费公共 TURN（Jami 社区中继，公开凭据 ring/ring）：默认给宿主配上，
/// 受限网络（本机 WKWebView 出站单向 UDP 这类）也能 relay 建连。这是公共
/// 服务凭据，不是本地秘密，允许进代码/文档。可被设置或环境变量覆盖。
const DEFAULT_TURN: (&str, &str, &str) = ("turn:turn.jami.net:3478", "ring", "ring");

/// 设置里的远程办公覆盖（config.json 的 `remote_office` blob，前端拥有 schema）。
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct RemoteOfficeSettings {
    turn_url: String,
    turn_user: String,
    turn_password: String,
    cloud_url: String,
    signal_key: String,
    /// 公网信令开关。缺字段 = 开（老配置默认行为不变）；显式 false = 关（只挂 LAN）。
    cloud_enabled: Option<bool>,
}

/// 从 app 数据目录的 config.json 读远程办公设置；缺失/损坏按未设置处理。
fn remote_office_settings(app: &AppHandle) -> RemoteOfficeSettings {
    let content = match crate::read_local_data_file_if_exists(app, crate::APP_CONFIG_FILE, "config")
    {
        Ok(Some(c)) => c,
        _ => return RemoteOfficeSettings::default(),
    };
    serde_json::from_str::<serde_json::Value>(&content)
        .ok()
        .and_then(|v| v.get("remote_office").cloned())
        .and_then(|blob| serde_json::from_value(blob).ok())
        .unwrap_or_default()
}

/// TURN 生效值：环境变量（非空）> 设置 > 内置默认公共中继；环境变量显式
/// 空串 = 关闭（冒烟/测试用）。设置里的空串 = 显式关（UI 可清空）。
/// 注意设置里 turn_url 为空但其余字段有意义是不可能出现的状态——UI 保存时
/// URL 与凭据一起写。
fn resolve_turn(app: &AppHandle) -> Option<TurnConfig> {
    if let Ok(u) = std::env::var("PIXIE_REMOTE_TURN_URL") {
        if u.trim().is_empty() {
            return None;
        }
        return Some(TurnConfig {
            urls: vec![u],
            username: std::env::var("PIXIE_REMOTE_TURN_USER").unwrap_or_default(),
            credential: std::env::var("PIXIE_REMOTE_TURN_PASSWORD").unwrap_or_default(),
        });
    }
    let s = remote_office_settings(app);
    let url = s.turn_url.trim().to_string();
    if url.is_empty() {
        return Some(TurnConfig {
            urls: vec![DEFAULT_TURN.0.to_string()],
            username: DEFAULT_TURN.1.to_string(),
            credential: DEFAULT_TURN.2.to_string(),
        });
    }
    Some(TurnConfig {
        urls: vec![url],
        username: s.turn_user,
        credential: s.turn_password,
    })
}

/// 云端信令决策。Off = 显式关（只挂局域网）；Invalid = 配置无效，**不进连接
/// 循环**，宿主状态栏直接给「连不上」+ 原因键（UI 按键出三语文案）；Run =
/// 正常起云信令（完整配置）。
#[derive(Debug, Clone)]
enum CloudDecision {
    Off,
    /// 原因键：`invalid-url`（站点地址解析不出主机）/ `short-key`（服务密钥
    /// 配了但不足 16 字符——想用开放模式就不配密钥）。
    Invalid(&'static str),
    Run(CloudSignalConfig),
}

/// 回环主机：127.0.0.0/8、::1、localhost（含 *.localhost）。url crate 对
/// IPv6 主机的序列化带方括号（`[::1]`），这里剥掉再比。
/// 回环主机判定（**按类型**，防域名伪装）：主机先按 IP 解析——IPv4 用
/// `is_loopback()`（整段 127/8）；IPv6 用 `is_loopback()`（仅 ::1），IPv4
/// 映射写法（`::ffff:a.b.c.d`）先还原成 IPv4 再判。解析不成 IP 的一律当
/// 域名，只认 `localhost` / `*.localhost`（不分大小写）。url crate 对 IPv6
/// 主机的序列化带方括号（`[::1]`），这里剥掉再比。以前用 `starts_with("127.")`
/// 会把 `127.0.0.1.evil.com` 这类公网域名误判成本机（独立复核实测的绕过），
/// 已废弃。
fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if h.contains(':') {
        // IPv6（url crate 只在 IPv6 主机里保留冒号）
        if let Ok(v6) = h.parse::<std::net::Ipv6Addr>() {
            let s = v6.segments();
            if s[0..6] == [0, 0, 0, 0, 0, 0xffff] {
                // IPv4 映射 ::ffff:a.b.c.d → 还原成 IPv4 再判
                return std::net::Ipv4Addr::new(
                    (s[6] >> 8) as u8,
                    s[6] as u8,
                    (s[7] >> 8) as u8,
                    s[7] as u8,
                )
                .is_loopback();
            }
            return v6.is_loopback(); // 仅 ::1
        }
        return false;
    }
    if let Ok(v4) = h.parse::<std::net::Ipv4Addr>() {
        return v4.is_loopback();
    }
    // 域名：只认 localhost / *.localhost（127. 开头的域名不是本机）
    h == "localhost" || h.ends_with(".localhost")
}

/// 云站点地址归一化。约定（docs §11.9）：**回环之外一律 https**——回环地址
/// 允许 http/ws（本地 wrangler dev 联调需要），其余自动把 http/ws 升级成
/// https/wss（写入 warn 日志）；解析不出合法主机的、或 scheme 不在
/// http/https/ws/wss 里的，拒绝使用（调用方按 Invalid 处理，不进重连循环）。
/// 无 scheme 的输入（如 `p2ps.example.com`）按 https:// 处理。
fn normalize_cloud_base(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid-url");
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let mut u = url::Url::parse(&candidate).map_err(|_| "invalid-url")?;
    let scheme = u.scheme().to_string();
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return Err("invalid-url");
    }
    let host = u.host_str().unwrap_or_default().to_string();
    if host.is_empty() {
        return Err("invalid-url");
    }
    let target = if is_loopback_host(&host) {
        match scheme.as_str() {
            "ws" => "http",
            "wss" => "https",
            other => other,
        }
    } else {
        if scheme == "http" || scheme == "ws" {
            log::warn!("[remote] 云站点非回环但配了 {scheme}://，自动按 https 连接");
        }
        "https"
    };
    if u.scheme() != target {
        // http/https/ws/wss 都是 url crate 的 special scheme，互转合法
        u.set_scheme(target).map_err(|_| "invalid-url")?;
    }
    Ok(u.to_string().trim_end_matches('/').to_string())
}

/// 云端信令生效值。默认**开**（开放模式）：站点缺省公网站点、无服务密钥——
/// 宿主每次启动随机生成会话内固定的 `h`，配对链接带从 `h` 派生的 `g`
/// （约定见 host.rs CloudAuth 注释）。同一局域网的两端仍由 ICE 自动直连，
/// 公网信令只是交换连接信息，画面/输入/文件不过它。
///
/// 优先级：站点 = PIXIE_REMOTE_CLOUD_URL env > 设置 cloud_url > 内置默认；
/// 服务密钥 = PIXIE_REMOTE_SIGNAL_KEY env > 设置 signal_key。**有密钥 = keyed
/// 模式**（按时间窗派生，行为与老版本一致）；无密钥 = 开放模式。密钥配了但
/// 不足 16 字符 → Invalid("short-key")：公网信令不开（不再静默降级），状态栏
/// 给出原因。显式关：设置 `cloud_enabled: false`，或 PIXIE_REMOTE_CLOUD_URL
/// 显式空串（与 resolve_turn 的 env 约定一致，冒烟/测试用）。
fn resolve_cloud(app: &AppHandle, room: &str, name: &str) -> CloudDecision {
    let s = remote_office_settings(app);
    let env_url = std::env::var("PIXIE_REMOTE_CLOUD_URL").ok();
    let env_key = std::env::var("PIXIE_REMOTE_SIGNAL_KEY").ok();
    resolve_cloud_parts(
        &s,
        env_url,
        env_key,
        new_host_credential(),
        room.to_string(),
        name.to_string(),
    )
}

/// 纯函数核：设置与环境变量都作为参数传入（环境变量进程级全局，单测直接喂值），
/// `host_credential` 由调用方现场生成（每次开被控必须新鲜）。
/// Off = 显式关（只挂局域网）；Invalid = 配置无效（不连接，UI 给原因）；
/// Run(完整配置) = 正常开。
fn resolve_cloud_parts(
    settings: &RemoteOfficeSettings,
    env_url: Option<String>,
    env_key: Option<String>,
    host_credential: String,
    room: String,
    name: String,
) -> CloudDecision {
    if settings.cloud_enabled == Some(false) {
        log::info!("[remote] 云端信令已在设置里关闭，只挂局域网");
        return CloudDecision::Off;
    }
    if let Some(u) = &env_url {
        if u.trim().is_empty() {
            log::info!("[remote] PIXIE_REMOTE_CLOUD_URL 为空 = 显式关闭云端信令，只挂局域网");
            return CloudDecision::Off;
        }
    }
    let raw_base = env_url
        .map(|s| s.trim().to_string())
        .or_else(|| {
            let b = settings.cloud_url.trim().to_string();
            (!b.is_empty()).then_some(b)
        })
        .unwrap_or_else(|| DEFAULT_CLOUD_BASE.to_string());
    let base = match normalize_cloud_base(&raw_base) {
        Ok(b) => b,
        Err(reason) => {
            log::warn!("[remote] 云站点地址无效（{raw_base:?} 形如站点名的才可用），公网信令不开");
            return CloudDecision::Invalid(reason);
        }
    };
    let key = env_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let k = settings.signal_key.trim().to_string();
            (!k.is_empty()).then_some(k)
        });
    let auth = match key {
        Some(key) => {
            if key.len() < 16 {
                // 不再静默降级成开放模式：对设过短密钥的老用户那等于「云端从
                // 不开变成开」。公网信令直接不开，状态栏给出原因。
                log::warn!("[remote] 云端信令服务密钥太短（至少 16 字符），公网信令不开");
                return CloudDecision::Invalid("short-key");
            }
            CloudAuth::Keyed { service_key: key }
        }
        None => CloudAuth::Open { host_credential },
    };
    CloudDecision::Run(CloudSignalConfig {
        base,
        room,
        name,
        auth,
    })
}

/// 配对信息：UI 面板展示 + 二维码 SVG。URL 形态与 p2p-screen 一致：
/// LAN  http://<LAN-IP>:<port>/pair?r=<room>&k=<token>&n=<name>
/// 云端 https://<base>/pair?r=<room>&g=<guest>&k=<token>&n=<name>（g 管信令准入、k 管配对）
#[tauri::command]
pub async fn remote_host_pair_info() -> Result<serde_json::Value, String> {
    let guard = host_runtime().lock().await;
    let Some(rt) = guard.as_ref() else {
        return Err("宿主未启动".into());
    };
    let status = rt.handle.status.borrow().clone();
    // 令牌取会话内的现值（rotate 后旧令牌立即失效，URL 必须跟着变）
    let token = status.token.clone();
    let ip = lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    let url = format!(
        "http://{}:{}/pair?r={}&k={}&n={}",
        ip,
        rt.lan_port,
        rt.room,
        token,
        urlencode(&rt.name),
    );
    let qr_svg = qrcode::QrCode::new(url.as_bytes())
        .map(|code| {
            code.render::<qrcode::render::svg::Color>()
                .dark_color(qrcode::render::svg::Color("#000000"))
                .light_color(qrcode::render::svg::Color("#ffffff"))
                .quiet_zone(true)
                .build()
        })
        .map_err(|e: qrcode::types::QrError| e.to_string())?;
    // 公网配对链接 + 二维码（站点固定的话链接可以直接发给别人）
    let mut cloud_qr_svg = None;
    let cloud_pair_url = rt.cloud.as_ref().map(|c| {
        let u = c.pair_url(&token);
        if let Ok(code) = qrcode::QrCode::new(u.as_bytes()) {
            cloud_qr_svg = Some(
                code.render::<qrcode::render::svg::Color>()
                    .dark_color(qrcode::render::svg::Color("#000000"))
                    .light_color(qrcode::render::svg::Color("#ffffff"))
                    .quiet_zone(true)
                    .build(),
            );
        }
        u
    });
    Ok(serde_json::json!({
        "running": status.running,
        "room": status.room,
        "codeLabel": status.code_label,
        "signal": status.signal,
        "cloud": status.cloud,
        // 云端配置无效的原因键（invalid-url / short-key）；None = 无
        "cloudReason": status.cloud_reason,
        "control": status.control,
        // 权限状态（2026-12-28 权限明确化）：画面状态 real / pattern（DEV_SAFE
        // 或非 macOS）/ no-permission（缺屏幕录制权限）/ unavailable / off；
        // 可操作状态 ok / missing（缺辅助功能权限或辅助进程）。UI 据此显示
        // 「去授权」入口。
        "screen": status.screen,
        "accessibility": status.accessibility,
        "peers": status.peers,
        "pairUrl": url,
        "qrSvg": qr_svg,
        "cloudPairUrl": cloud_pair_url,
        "cloudQrSvg": cloud_qr_svg,
        "lanPort": rt.lan_port,
        // 当前生效的 TURN 中继（仅 URL，凭据绝不出现在这里）
        "turnUrl": rt.turn_url,
        "turnActive": rt.turn_active,
    }))
}

/// 控制端入口「连接到电脑」：粘贴 p2p-screen 的配对地址（/pair?r=… 或 /view?…）
/// 开独立的查看窗口。地址解析/重定向由查看页自己完成（pair-link.js 同规则）。
#[tauri::command]
pub async fn remote_view_open(app: AppHandle, url: String) -> Result<(), String> {
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err("empty pair url".into());
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!(
            "unsupported url scheme: {}",
            &url[..url.len().min(12)]
        ));
    }
    // /pair 配对地址 → /view 查看页（与 p2p-screen viewLink 同规则）
    let url = super::view::pair_to_view_url(&url);
    super::viewer::open_remote_view(&app, &url)
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod lan_ip_tests {
    use super::{is_virtual_iface, pick_lan_ip};
    use std::net::{IpAddr, Ipv4Addr};

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse::<Ipv4Addr>().expect("valid ipv4"))
    }

    fn ips(list: &[(&str, &str)]) -> Vec<(String, Vec<IpAddr>)> {
        list.iter()
            .map(|(name, ip)| (name.to_string(), vec![v4(ip)]))
            .collect()
    }

    #[test]
    fn warp_default_route_on_utun_falls_back_to_physical_iface() {
        // WARP 全局模式：默认路由源地址是 utun4 的 172.16.0.2，
        // 手机要访问的是 en1 的 192.168.1.3。
        let ifaces = ips(&[
            ("lo0", "127.0.0.1"),
            ("utun4", "172.16.0.2"),
            ("en1", "192.168.1.3"),
        ]);
        let picked = pick_lan_ip(&ifaces, Some(v4("172.16.0.2")));
        assert_eq!(picked, Some(v4("192.168.1.3")));
    }

    #[test]
    fn default_route_on_physical_iface_wins() {
        // 多网卡：默认路由在 en1，就用 en1 的地址，不退到别的口。
        let ifaces = ips(&[("en0", "10.0.0.5"), ("en1", "192.168.1.3")]);
        assert_eq!(
            pick_lan_ip(&ifaces, Some(v4("192.168.1.3"))),
            Some(v4("192.168.1.3"))
        );
    }

    #[test]
    fn no_default_ip_picks_first_physical_ipv4() {
        let ifaces = ips(&[
            ("utun4", "172.16.0.2"),
            ("en0", "192.168.1.3"),
            ("en1", "10.0.0.5"),
        ]);
        assert_eq!(pick_lan_ip(&ifaces, None), Some(v4("192.168.1.3")));
    }

    #[test]
    fn only_virtual_ifaces_yields_none() {
        let ifaces = ips(&[
            ("lo0", "127.0.0.1"),
            ("utun4", "172.16.0.2"),
            ("awdl0", "169.254.7.7"),
        ]);
        assert_eq!(pick_lan_ip(&ifaces, Some(v4("172.16.0.2"))), None);
    }

    #[test]
    fn virtual_names_are_classified() {
        for name in ["utun4", "ppp0", "awdl0", "llw0", "bridge100", "lo0"] {
            assert!(is_virtual_iface(name), "{name} 应判为虚拟接口");
        }
        for name in ["en0", "en1", "eth3"] {
            assert!(!is_virtual_iface(name), "{name} 应判为物理接口");
        }
    }

    #[test]
    fn ipv6_default_route_does_not_shadow_physical() {
        // 默认路由源是 IPv6（比如隧道给了 v6 地址）→ 仍退回物理网卡 IPv4。
        let ifaces = ips(&[("en0", "192.168.1.3")]);
        let v6 = "fd00::1".parse::<IpAddr>().expect("valid ipv6");
        assert_eq!(pick_lan_ip(&ifaces, Some(v6)), Some(v4("192.168.1.3")));
    }
}
