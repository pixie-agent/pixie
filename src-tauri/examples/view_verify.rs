//! view_verify：Rust 宿主 WebRTC 视频链路的独立验证器（验收工具，不进产品路径）。
//!
//! 起一个纯 LAN 信令的宿主（use_screen=false 测试图案、injector dry-run、
//! 剪贴板关），打印 /view 入口地址：用真正的网页客户端（headless Chrome +
//! view.html/view-session.js）打开它，即可实测「宿主 → RTP → 浏览器解码」
//! 的视频链路是否真的出画面。
//!
//! 运行：`cargo run --example view_verify -- [秒数]`（默认 300 秒后自动退出；
//! Ctrl-C 或 stdin 收到一行也退出）。全程不采真实屏幕、不注入真实输入、
//! 不写系统剪贴板。

#[cfg(target_os = "macos")]
fn main() {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run(secs));
    rt.shutdown_timeout(std::time::Duration::from_secs(10));
}

#[cfg(target_os = "macos")]
async fn run(secs: u64) {
    use pixie_lib::remote::host::{spawn_host, HostConfig};
    use pixie_lib::remote::lan::{spawn_lan_server, LanConfig};
    use pixie_lib::remote::pairing::Pairing;
    use pixie_lib::remote::protocol::DisplayGeom;
    use pixie_lib::remote::signal_core::{
        constant_time_equal, new_host_credential, new_room_id, ticket_for,
    };
    use std::sync::Arc;

    let pairing = Pairing::new();
    let token = pairing.token().to_string();
    let ticket = ticket_for(&token);
    let room = new_room_id();
    let credential = new_host_credential();

    let (lan_handle, mut port_rx) = spawn_lan_server(LanConfig {
        room: room.clone(),
        host_credential: credential.clone(),
        host_name: "view-verify".into(),
        want_port: 0,
        verify_ticket: {
            let t = ticket.clone();
            Arc::new(move |p: &str| constant_time_equal(p, &t))
        },
    });
    let port = tokio::time::timeout(std::time::Duration::from_secs(10), port_rx.recv())
        .await
        .expect("lan port timeout")
        .expect("port channel closed");
    if port == 0 {
        eprintln!("[view_verify] LAN server failed to bind");
        return;
    }

    let host_url = format!(
        "ws://127.0.0.1:{port}/signal?r={room}&role=host&h={credential}&v=2&name=view-verify"
    );
    // 云端信令（可选）：PIXIE_REMOTE_SIGNAL_KEY 存在时同时挂公网，密钥只走 env，
    // 不进任何日志/文档。用于「线上 /view 页（live 站点 JS）」的 A/B 验证。
    let cloud = match std::env::var("PIXIE_REMOTE_SIGNAL_KEY") {
        Ok(k) if !k.trim().is_empty() => {
            let base = std::env::var("PIXIE_REMOTE_CLOUD_BASE")
                .unwrap_or_else(|_| "https://p2ps.1forgen.site".into())
                .trim_end_matches('/')
                .to_string();
            eprintln!("[view_verify] cloud signaling enabled (key via env, base {base})");
            let cfg = pixie_lib::remote::host::CloudSignalConfig {
                base: base.clone(),
                room: room.clone(),
                name: "view-verify".into(),
                auth: pixie_lib::remote::host::CloudAuth::Keyed { service_key: k },
            };
            Some(cfg)
        }
        _ => None,
    };
    let cloud_cfg = cloud.clone();
    let host = spawn_host(HostConfig {
        room: room.clone(),
        credential,
        name: "ViewVerify Host".into(),
        control: true,
        turn: None,
        signal_url: host_url,
        display: DisplayGeom {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        },
        pairing,
        ticket_slot: None,
        cloud_signal: cloud,
        cloud_invalid: None,
        clipboard: false, // 红线：测试不碰系统剪贴板
        clipboard_push: false,
        files: false,
        use_screen: false, // 红线：不采真实屏幕，测试图案
        injector_path: None,
        injector_dry_run: true, // 红线：不注入真实输入
    })
    .expect("spawn host");

    println!("[view_verify] LAN port {port}");
    println!("[view_verify] room  {room}");
    println!("[view_verify] token {token}");
    println!("[view_verify] VIEW  http://127.0.0.1:{port}/view?r={room}&k={token}");
    if let Some(cloud) = cloud_cfg {
        println!("[view_verify] CLOUD {}", cloud.pair_url(&token));
    }

    let mut events = host.events;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Some(ev)) => {
                eprintln!("[view_verify] host event: {ev:?}");
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }

    let _ = host.tx.send(pixie_lib::remote::host::HostCmd::Stop).await;
    lan_handle.abort();
    println!("[view_verify] done");
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("view_verify is macOS-only in this tree");
    std::process::exit(2);
}
