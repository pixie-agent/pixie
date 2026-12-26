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

fn dev_safe() -> bool {
    std::env::var("PIXIE_REMOTE_DEV_SAFE").is_ok()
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

    #[test]
    fn sanitize() {
        assert_eq!(sanitize_file_name("报告.pdf"), "报告.pdf");
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("a\u{0}b.txt"), "ab.txt");
        assert_eq!(sanitize_file_name(""), "file");
        assert_eq!(sanitize_file_name("..."), "file");
        assert_eq!(sanitize_file_name(&"x".repeat(300)).len(), 180);
    }
}

// ── 宿主会话（远程办公）──────────────────────────────────────────────────
//
// LAN 形态：本机起 LAN 信令服务器 + 以宿主身份连上去。房间号 / 凭据 / 配对
// 码 / 令牌每次启动重新生成（重启即失效）。云端形态（试用站点）的 service key
// 存在设置里，不进 git / 日志；这里给配置入口。

use super::host::{spawn_host, HostConfig, HostHandle, HostStatus, TurnConfig};
use super::signal_core::{constant_time_equal, new_host_credential, new_room_id, ticket_for};
use std::sync::atomic::{AtomicU16, Ordering as AtomicOrdering};
use tokio::sync::Mutex as AsyncMutex;

struct HostRuntime {
    handle: HostHandle,
    lan_handle: tokio::task::JoinHandle<()>,
    lan_port: u16,
    room: String,
    token: String,
    name: String,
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

/// 本机的局域网 IP（不发包：UDP connect 只选路由）。
fn lan_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("223.5.5.5:80").ok()?; // 阿里 DNS：国内路由普遍可达；仅用于选源地址
    Some(sock.local_addr().ok()?.ip().to_string())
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
    let token = pairing.token().to_string();
    let ticket = ticket_for(&token);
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
    let injector_path = std::env::var("PIXIE_REMOTE_INJECTOR")
        .ok()
        .map(PathBuf::from);
    let turn = std::env::var("PIXIE_REMOTE_TURN_URL")
        .ok()
        .map(|url| TurnConfig {
            urls: vec![url],
            username: std::env::var("PIXIE_REMOTE_TURN_USER").unwrap_or_default(),
            credential: std::env::var("PIXIE_REMOTE_TURN_PASSWORD").unwrap_or_default(),
        });

    let cfg = HostConfig {
        room: room.clone(),
        credential,
        name: name.clone(),
        control: true,
        turn,
        signal_url,
        display: display_geom(&app),
        pairing,
        ticket_slot: Some(ticket_slot),
        clipboard: !safe,
        clipboard_push: !safe,
        files: true,
        use_screen: false, // SCK 需要屏幕录制授权弹窗：本验收不点弹窗，用测试图案
        injector_path,
        injector_dry_run: safe,
    };
    let handle = spawn_host(cfg)?;
    let runtime = HostRuntime {
        handle,
        lan_handle,
        lan_port,
        room,
        token,
        name,
    };
    let status = runtime.handle.status.borrow().clone();
    *guard = Some(runtime);
    Ok(status)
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

/// 配对信息：UI 面板展示 + 二维码 SVG。URL 形态与 p2p-screen 一致：
/// http://<LAN-IP>:<port>/pair?r=<room>&k=<token>&n=<name>
#[tauri::command]
pub async fn remote_host_pair_info() -> Result<serde_json::Value, String> {
    let guard = host_runtime().lock().await;
    let Some(rt) = guard.as_ref() else {
        return Err("宿主未启动".into());
    };
    let status = rt.handle.status.borrow().clone();
    let ip = lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    let url = format!(
        "http://{}:{}/pair?r={}&k={}&n={}",
        ip,
        rt.lan_port,
        rt.room,
        rt.token,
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
    Ok(serde_json::json!({
        "running": status.running,
        "room": status.room,
        "codeLabel": status.code_label,
        "signal": status.signal,
        "control": true,
        "peers": status.peers,
        "pairUrl": url,
        "qrSvg": qr_svg,
        "lanPort": rt.lan_port,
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
