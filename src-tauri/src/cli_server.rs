//! 命令行控制通道：`pixie remote …`（以及后续批次的其它窗口功能命令）与
//! **运行中的** Pixie 进程之间的本地 IPC。CLI 进程绝不拉起 GUI——通道不通
//! 就是「Pixie 没有在运行」。
//!
//! 信任模型与 `pixie task` 一致：只信任同账号的本地进程。unix 上是硬校验
//! （对端 uid 必须等于自身，否则直接断开）；Windows 命名管道靠默认 DACL
//! （创建者之外的账户不可写），没有 uid 复核——这是如实取舍。
//!
//! 协议：一连接一请求一回复，行分隔 JSON：
//!   请求 `{"id":1,"cmd":"remote_host_status","args":{}}`
//!   回复 `{"id":1,"ok":true,"data":…}` 或
//!        `{"id":1,"ok":false,"error":{"code":"…","message":"…"}}`
//!
//! 日志红线：这里只记命令名与结果真假，绝不记 args 与回复内容——args 里
//! 会有带配对令牌的链接、剪贴板文本；配对凭据只允许出现在发起命令的那个
//! CLI 进程的 stdout 上。
//!
//! 通道本身通用（cmd → 白名单分发表）。白名单现在只有命令行用得到、且不
//! 搬数据的 7 个远程办公命令（协调者定的：剪贴板/文件传输这类要搬数据的
//! 这次不放行，要接再单独评审）；「去授权」的两个权限命令**永不入表**——
//! agent 跑 CLI 绝不能触发系统授权弹窗。后续批次加命令只改 [`dispatch`]。

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::AppHandle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 请求单行上限（64 KiB：白名单里的命令都不搬数据，这个余量足够）。
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// 回复单行上限（pair_info 带两张二维码 SVG，1 MiB 余量足够）。
pub const MAX_REPLY_BYTES: usize = 1024 * 1024;
/// 等请求的时限：CLI 连上就该立刻发请求。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(unix)]
const SOCKET_FILE: &str = "cli.sock";
#[cfg(windows)]
pub const PIPE_NAME: &str = r"\\.\pipe\pixie-cli";

// ── 错误类型（客户端与协议解析共用）────────────────────────────────────────

/// CLI 侧的错误分类。`NotRunning` / `AccessDenied` 映射固定退出码 3。
#[derive(Debug)]
pub enum IpcError {
    /// 通道连不上：Pixie 没在运行（或上次没退干净留下的死文件）。
    NotRunning,
    /// 通道在但连不上它：0600 socket——多半不是同一个账号起的 Pixie。
    AccessDenied,
    /// Pixie 收了请求但命令执行失败。
    Command { code: String, message: String },
    /// 其它本地 I/O / 协议错误。
    Broken(String),
}

/// 解析服务端回包。`Ok(data)` = ok:true 的 data；`Err(Command)` = ok:false。
pub fn parse_reply(line: &str) -> Result<Value, IpcError> {
    let v: Value = serde_json::from_str(line)
        .map_err(|e| IpcError::Broken(format!("回复不是合法 JSON：{e}")))?;
    let ok = v
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| IpcError::Broken("回复缺 ok 字段".into()))?;
    if ok {
        Ok(v.get("data").cloned().unwrap_or(Value::Null))
    } else {
        let err = v.get("error").cloned().unwrap_or(Value::Null);
        Err(IpcError::Command {
            code: err
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            message: err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("（无错误信息）")
                .to_string(),
        })
    }
}

/// CLI 请求行（一连接一请求，id 固定 1）。
pub fn encode_request(cmd: &str, args: Value) -> String {
    json!({ "id": 1, "cmd": cmd, "args": args }).to_string()
}

// ── socket 路径与 stale 清理 ───────────────────────────────────────────────

/// unix：socket 文件路径（数据目录下固定名，跟随 PIXIE_DATA_DIR）。
#[cfg(unix)]
pub fn socket_path() -> Result<PathBuf, String> {
    crate::data_dir().map(|d| d.join(SOCKET_FILE))
}

/// 绑定前的 stale 探测：socket 文件还在但没人接（上次进程没退干净）→
/// 死的，可以删；有人接（另一份 Pixie 正在跑）→ 活的，本进程让路。
/// 只认三种「死」信号：连接被拒（ECONNREFUSED——文件在、没人 listen）、
/// 文件不存在（ENOENT）、路径不是 socket（ENOTSOCK——实测 macOS connect
/// 到普通文件给 38 而非 refused；这不是任何活进程的 socket，是垃圾文件，
/// 不清就永远占着路）。其它错误（句柄耗尽、权限等临时故障）当成活的让路
/// 不删——宁可自己不接管，绝不误删一份正在运行的 Pixie 的 socket（协调者
/// 复核）。（单测直接喂路径：真 listener = 活，普通文件/不存在 = 死。）
#[cfg(unix)]
fn stale_socket(path: &std::path::Path) -> bool {
    match std::os::unix::net::UnixStream::connect(path) {
        // 有人接：活的
        Ok(_) => false,
        // 没人 listen：死的
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => true,
        // 文件没了：死的
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        // 不是 socket（普通文件/损坏残留）：死文件
        Err(e) if e.raw_os_error() == Some(libc::ENOTSOCK) => true,
        // 其它（EMFILE、EACCES 等临时/环境故障）：当活的，让路不删
        Err(_) => false,
    }
}

// ── 对端账号校验 ──────────────────────────────────────────────────────────

/// 同一账号才受理：对端 uid 取得到且等于自身。取不到（内核没给凭据）一律拒。
/// uid 作参数传入便于单测（不真起 socket）。
fn uid_allowed(peer_uid: Option<u32>, own_uid: u32) -> bool {
    peer_uid == Some(own_uid)
}

/// 自身 uid（libc 已是直接依赖：commands.rs 的 getifaddrs 同源）。
#[cfg(unix)]
fn own_uid() -> u32 {
    // SAFETY: getuid 是无参数、无失败路径的系统调用封装。
    unsafe { libc::getuid() }
}

/// 对端 uid 的内核查询：**不能用 std 的 `peer_cred()`**（rustc 1.87 上仍是
/// nightly 功能，E0658——协调者实测），直接用依赖树里的 libc 做 getsockopt。
/// 取不到一律拒绝（宁可错杀）。
#[cfg(target_os = "macos")]
mod peer {
    use std::os::fd::RawFd;

    // xnu sys/un.h：SOL_LOCAL=0、LOCAL_PEERCRED=0x001。xucred 的布局与
    // cr_version 校验照头文件自己写，不依赖 libc crate 的结构定义。
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERCRED: libc::c_int = 0x001;
    const XUCRED_VERSION: u32 = 0;
    const XU_NGROUPS: usize = 16;

    #[repr(C)]
    struct Xucred {
        cr_version: u32,
        cr_uid: u32,
        cr_ngroups: i16,
        cr_groups: [u32; XU_NGROUPS],
    }

    pub fn peer_uid(fd: RawFd) -> Option<u32> {
        let mut cred = Xucred {
            cr_version: 0,
            cr_uid: 0,
            cr_ngroups: 0,
            cr_groups: [0; XU_NGROUPS],
        };
        let mut len = std::mem::size_of::<Xucred>() as libc::socklen_t;
        // SAFETY: fd 是已连接 socket；缓冲区与长度按 xucred 布局分配。
        let rc = unsafe {
            libc::getsockopt(
                fd,
                SOL_LOCAL,
                LOCAL_PEERCRED,
                &mut cred as *mut Xucred as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 || cred.cr_version != XUCRED_VERSION {
            return None;
        }
        Some(cred.cr_uid)
    }
}

#[cfg(target_os = "linux")]
mod peer {
    use std::os::fd::RawFd;

    pub fn peer_uid(fd: RawFd) -> Option<u32> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: fd 是已连接 socket；缓冲区与长度按 ucred 布局分配。
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut libc::ucred as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        Some(cred.uid)
    }
}

/// 其它 unix（Linux/macOS 之外，如 Android）：没有实现 = 一律拒。必须再
/// 限定 unix——Windows 满足 not(any(macos, linux))，而 std::os::fd 在
/// Windows 上不存在（协调者诊断：Windows CI 的 "could not find `fd` in
/// `os`" 就是它）；其唯一调用方 handle_unix_connection 本身就是 cfg(unix)。
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
mod peer {
    use std::os::fd::RawFd;

    pub fn peer_uid(_fd: RawFd) -> Option<u32> {
        None
    }
}

/// unix 连接的头一件事：核 uid。不同账号（或取不到凭据）直接断开不回复——
/// 不给对面任何探测通道存在性的回音。
#[cfg(unix)]
async fn handle_unix_connection(app: AppHandle, stream: tokio::net::UnixStream) {
    use std::os::fd::AsRawFd as _;
    let peer_uid = peer::peer_uid(stream.as_raw_fd());
    if !uid_allowed(peer_uid, own_uid()) {
        log::warn!("[cli] 对端不是同一账号（uid 不符），已断开");
        return;
    }
    handle_common(app, stream).await;
}

// ── 协议（读一行 / 处理 / 回一行）─────────────────────────────────────────

/// 行读取（上限 [`MAX_LINE_BYTES`]，防撑内存）。EOF 且无内容 = 错误。
pub(crate) async fn read_line_async<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    cap: usize,
) -> std::io::Result<String> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 8192];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            if buf.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "client closed before sending a request",
                ));
            }
            break; // 没换行的最后一截也当一行收
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > cap {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
        if buf.contains(&b'\n') {
            break;
        }
    }
    let end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..end]).into_owned())
}

/// CLI 侧的同款行读取（同步 socket，供 cli.rs 用）。
pub fn read_line_sync<S: std::io::Read>(stream: &mut S, cap: usize) -> std::io::Result<String> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 8192];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            if buf.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "no reply",
                ));
            }
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > cap {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "reply too large",
            ));
        }
        if buf.contains(&b'\n') {
            break;
        }
    }
    let end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..end]).into_owned())
}

fn ok_reply(id: &Value, data: Value) -> String {
    json!({ "id": id, "ok": true, "data": data }).to_string()
}

fn err_reply(id: &Value, code: &str, message: &str) -> String {
    json!({ "id": id, "ok": false, "error": { "code": code, "message": message } }).to_string()
}

/// 日志行（纯函数便于单测锁定红线）：只含命令名与结果，绝不带 args/回复。
/// 命令名只在白名单内才原样记录——`cmd` 来自请求方，未过滤的原样入日志
/// 等于给同账号的任何本地进程开了往应用日志写任意行的口子（协调者复核）；
/// 白名单外的（含空/非字符串）一律记 `cmd=<unknown>`。
fn log_line_for(cmd: &str, ok: bool) -> String {
    let logged = if known(cmd) { cmd } else { "<unknown>" };
    format!("[cli] cmd={logged} ok={ok}")
}

/// 白名单：命令行用得到、且不搬数据的 7 个远程办公命令（协调者定的）。
/// 纯函数，单测锁「未知命令进不来」。
fn known(cmd: &str) -> bool {
    matches!(
        cmd,
        "remote_host_start"
            | "remote_host_stop"
            | "remote_host_status"
            | "remote_host_rotate_code"
            | "remote_host_set_control"
            | "remote_host_pair_info"
            | "remote_view_open"
    )
}

async fn handle_common<S>(app: AppHandle, mut stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let line = match tokio::time::timeout(
        REQUEST_TIMEOUT,
        read_line_async(&mut stream, MAX_REQUEST_BYTES),
    )
    .await
    {
        Ok(Ok(line)) => line,
        Ok(Err(e)) => {
            // 读不到合法请求：只说类别，不回显内容
            log::warn!("[cli] 读请求失败（{}），断开", e.kind());
            return;
        }
        Err(_) => {
            log::warn!("[cli] 读请求超时，断开");
            return;
        }
    };

    // 请求体坏：回 bad-request（id 尽力回显），然后断开。
    let req: Value = match serde_json::from_str(&line) {
        Ok(v) => v,
        Err(e) => {
            let reply = err_reply(
                &Value::Null,
                "bad-request",
                &format!("request is not valid JSON: {e}"),
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.write_all(b"\n").await;
            let _ = stream.flush().await;
            return;
        }
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or_default();
    let args = req.get("args").cloned().unwrap_or(json!({}));

    let (reply, ok) = if cmd.is_empty() {
        (err_reply(&id, "bad-request", "missing cmd"), false)
    } else if !known(cmd) {
        // 错误回包也不回显请求方的 cmd 原文（不往回喂原始字符串）。
        (err_reply(&id, "unknown-cmd", "未知或未开放的命令"), false)
    } else {
        match dispatch(&app, cmd, &args).await {
            Ok(data) => (ok_reply(&id, data), true),
            Err((code, message)) => (err_reply(&id, &code, &message), false),
        }
    };
    // 红线：日志只有命令名与结果真假
    log::info!("{}", log_line_for(cmd, ok));
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.write_all(b"\n").await;
    let _ = stream.flush().await;
}

// ── 分发（复用 #[tauri::command] 函数本体）────────────────────────────────

/// CLI 与前端点按钮走的是同一个函数：remote/commands.rs 的
/// `#[tauri::command]` fn 本体就是普通 async fn，直接调用。
/// 返回 `Err((code, message))` 直接进回包的 error 字段。
async fn dispatch(app: &AppHandle, cmd: &str, args: &Value) -> Result<Value, (String, String)> {
    use crate::remote::commands as rc;

    fn cmd_err(e: String) -> (String, String) {
        ("command-failed".into(), e)
    }
    fn arg_str(args: &Value, key: &str) -> Result<String, (String, String)> {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| ("bad-args".into(), format!("missing string arg '{key}'")))
    }
    fn arg_bool(args: &Value, key: &str) -> Result<bool, (String, String)> {
        args.get(key)
            .and_then(Value::as_bool)
            .ok_or_else(|| ("bad-args".into(), format!("missing bool arg '{key}'")))
    }

    match cmd {
        "remote_host_status" => {
            serde_json::to_value(rc::remote_host_status().await.map_err(cmd_err)?)
                .map_err(|e| cmd_err(e.to_string()))
        }
        "remote_host_start" => {
            serde_json::to_value(rc::remote_host_start(app.clone()).await.map_err(cmd_err)?)
                .map_err(|e| cmd_err(e.to_string()))
        }
        "remote_host_stop" => rc::remote_host_stop()
            .await
            .map(|_| Value::Null)
            .map_err(cmd_err),
        "remote_host_rotate_code" => {
            serde_json::to_value(rc::remote_host_rotate_code().await.map_err(cmd_err)?)
                .map_err(|e| cmd_err(e.to_string()))
        }
        "remote_host_set_control" => {
            let on = arg_bool(args, "on")?;
            serde_json::to_value(rc::remote_host_set_control(on).await.map_err(cmd_err)?)
                .map_err(|e| cmd_err(e.to_string()))
        }
        "remote_host_pair_info" => rc::remote_host_pair_info().await.map_err(cmd_err),
        "remote_view_open" => {
            let url = arg_str(args, "url")?;
            rc::remote_view_open(app.clone(), url)
                .await
                .map(|_| Value::Null)
                .map_err(cmd_err)
        }
        // known() 已经拦住，这里只是让 match 穷尽；不回显请求方的 cmd 原文
        _ => Err(("unknown-cmd".into(), "未知或未开放的命令".into())),
    }
}

// ── 服务入口 ──────────────────────────────────────────────────────────────

/// GUI 进程里的常驻 accept 循环。任何失败只 warn：CLI 通道不工作不影响 GUI。
pub async fn serve(app: AppHandle) {
    #[cfg(unix)]
    serve_unix(app).await;
    #[cfg(windows)]
    serve_windows(app).await;
}

#[cfg(unix)]
async fn serve_unix(app: AppHandle) {
    let path = match socket_path() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("[cli] 数据目录解析失败，CLI 通道不起：{e}");
            return;
        }
    };
    if !stale_socket(&path) {
        // 另一份 Pixie 正在跑、占着通道：本进程让路，不删它的 socket。
        log::info!(
            "[cli] 另一份 Pixie 正在运行，CLI 通道让路（{}）",
            path.display()
        );
        return;
    }
    // 死文件（或目录刚建好还没绑过）：删了重建
    let _ = std::fs::remove_file(&path);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            log::warn!("[cli] CLI 通道绑定失败（{}）：{e}", path.display());
            return;
        }
    };
    // 0600：其它账号连不上（EACCES），同账号才进 uid 复核
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            log::warn!("[cli] socket 权限设置失败：{e}");
        }
    }
    log::info!("[cli] 命令行通道就绪：{}", path.display());
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let app = app.clone();
                tauri::async_runtime::spawn(handle_unix_connection(app, stream));
            }
            Err(e) => {
                log::warn!("[cli] accept 失败：{e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Windows：命名管道（tokio 自带，不加第三方 crate）。逐用户隔离靠默认
/// DACL（创建者之外的账户不可写），没有 unix 那样的 uid 复核。
/// 本机（macOS）不实跑这条分支，由 CI 编译检查覆盖。
#[cfg(windows)]
async fn serve_windows(app: AppHandle) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut server = match ServerOptions::new()
        .first_pipe_instance(true)
        .create(PIPE_NAME)
    {
        Ok(s) => s,
        Err(e) => {
            log::warn!("[cli] 命名管道创建失败（另一份 Pixie 在跑？）：{e}");
            return;
        }
    };
    log::info!("[cli] 命令行通道就绪（命名管道）");
    loop {
        let connected = server.connect().await;
        let current = server;
        server = match ServerOptions::new().create(PIPE_NAME) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("[cli] 下一管道实例创建失败：{e}");
                return;
            }
        };
        if let Err(e) = connected {
            log::warn!("[cli] 管道连接失败：{e}");
            continue;
        }
        let app = app.clone();
        tauri::async_runtime::spawn(handle_common(app, current));
    }
}

// ── 测试 ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uid_check_rejects_mismatch_and_missing() {
        // 相同 uid 放行
        assert!(uid_allowed(Some(501), 501));
        // 不同账号拒绝（本任务的硬校验）
        assert!(!uid_allowed(Some(502), 501));
        assert!(!uid_allowed(Some(0), 501));
        // 内核没给凭据：宁可错杀
        assert!(!uid_allowed(None, 501));
    }

    #[cfg(unix)]
    #[test]
    fn stale_socket_liveness_by_real_listener() {
        let dir = std::env::temp_dir().join(format!(
            "pixie-cli-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // 活的：真 listener 接着 → 不是 stale
        let live = dir.join("live.sock");
        let listener = std::os::unix::net::UnixListener::bind(&live).unwrap();
        assert!(!stale_socket(&live));
        drop(listener);
        // 死的：listener 已关（连接被拒）
        assert!(stale_socket(&live));
        // 死的：普通文件不是 socket
        let file = dir.join("plain");
        std::fs::write(&file, "x").unwrap();
        assert!(stale_socket(&file));
        // 死的：根本不存在
        assert!(stale_socket(&dir.join("missing.sock")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_commands_are_rejected() {
        // 两个「去授权」权限命令永不入白名单：agent 跑 CLI 不能触发授权弹窗
        // 剪贴板/文件传输/下载目录/m0 这次不放行（要搬数据，单独评审）——
        // 都必须给出 unknown-cmd。
        for cmd in [
            "remote_host_request_screen_permission",
            "remote_host_request_accessibility_permission",
            "remote_clipboard_read",
            "remote_clipboard_write",
            "remote_file_begin",
            "remote_file_data",
            "remote_file_end",
            "remote_file_fail",
            "remote_downloads_path",
            "remote_m0_report",
            "exec",
            "read_config",
            "",
        ] {
            assert!(!known(cmd), "{cmd} 不应在白名单里");
        }
        // 放行的 7 个
        for cmd in [
            "remote_host_start",
            "remote_host_stop",
            "remote_host_status",
            "remote_host_rotate_code",
            "remote_host_set_control",
            "remote_host_pair_info",
            "remote_view_open",
        ] {
            assert!(known(cmd), "{cmd} 应在白名单里");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn peer_uid_of_a_self_socket_is_own_uid() {
        // 真走一遍 getsockopt：进程内 UDS pair 的对端就是自己
        use std::os::fd::AsRawFd as _;
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(peer::peer_uid(a.as_raw_fd()), Some(own_uid()));
    }

    #[test]
    fn log_lines_carry_no_payload() {
        // 红线锁定：日志行只有命令名与结果，任何 args/回复内容都进不来
        assert_eq!(
            log_line_for("remote_host_pair_info", true),
            "[cli] cmd=remote_host_pair_info ok=true"
        );
        assert_eq!(
            log_line_for("remote_host_start", false),
            "[cli] cmd=remote_host_start ok=false"
        );
        // 请求方给的未知 cmd 原样入日志 = 任意行写入应用日志的口子：
        // 白名单外一律 <unknown>（协调者复核）。
        assert_eq!(
            log_line_for("evil\nline", true),
            "[cli] cmd=<unknown> ok=true"
        );
        assert_eq!(log_line_for("", true), "[cli] cmd=<unknown> ok=true");
    }

    #[test]
    fn replies_round_trip() {
        let ok = parse_reply(&ok_reply(&json!(1), json!({"running": true}))).unwrap();
        assert_eq!(ok["running"], true);

        let err = parse_reply(&err_reply(&json!(1), "unknown-cmd", "x"));
        match err {
            Err(IpcError::Command { code, message }) => {
                assert_eq!(code, "unknown-cmd");
                assert_eq!(message, "x");
            }
            other => panic!("应解析成 Command 错误，得到 {other:?}"),
        }

        // 坏 JSON / 缺 ok 字段：Broken
        assert!(matches!(parse_reply("not json"), Err(IpcError::Broken(_))));
        assert!(matches!(
            parse_reply(r#"{"id":1,"data":{}}"#),
            Err(IpcError::Broken(_))
        ));
    }

    #[test]
    fn request_encoding_carries_cmd_and_args() {
        let line = encode_request("remote_host_set_control", json!({"on": false}));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["id"], 1);
        assert_eq!(v["cmd"], "remote_host_set_control");
        assert_eq!(v["args"]["on"], false);
    }

    #[tokio::test]
    async fn read_line_async_caps_and_splits() {
        use tokio::io::AsyncWriteExt as _;
        // 正常一行
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        client.write_all(b"{\"cmd\":\"x\"}\n").await.unwrap();
        drop(client);
        let line = read_line_async(&mut server, MAX_REQUEST_BYTES)
            .await
            .unwrap();
        assert_eq!(line, "{\"cmd\":\"x\"}");

        // 超上限拒绝
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        client.write_all(&vec![b'a'; 4096]).await.unwrap();
        drop(client);
        let err = read_line_async(&mut server, 1024).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
