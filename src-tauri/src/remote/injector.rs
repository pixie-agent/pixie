//! 辅助进程（注入器）桥 — p2p-screen 的 `p2ps-injector`（Swift）以 sidecar 方式驱动。
//!
//! 协议（stdin/stdout 各一行一个 JSON）：
//!   → `{"id":N,"op":"move","x":1,"y":2}`（op 字段见 input.rs 的 Op）
//!   ← `{"id":N,"ok":true,"events":[…]}` / `{"id":N,"ok":false,"error":"…"}`
//!   ← 异步事件：`{"event":"released"}` / `{"event":"permissions","ok":…}`
//!
//! id 直接沿用输入路由的任务号（单调递增 u64，一一对应，回执按它送回路由）。
//! 辅助进程路径由配置给入（`HostConfig::injector_path`）；没有配置时输入注入
//! 不可用：每条操作回 `no injector`，手机端会看到明确的错误而不是卡住。
//! `--dry-run` 只构造事件不投递（验收 / 测试用）。

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use super::input::Op;

// ---- 辅助功能（Accessibility）信任预检 ----
// 宿主进程（不是辅助进程）要往别的 App 投事件，系统看的是宿主自己的 TCC 授权。
// AXIsProcessTrusted 只查询不弹窗（弹授权界面的是 AXIsProcessTrustedWithOptions，
// 宿主绝不调它——授权只能由用户在电脑端点「去授权」触发）。
#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

/// 宿主进程当前有没有辅助功能权限（能往别的 App 投鼠标键盘事件）。
/// 非 macOS 没有这套 TCC，恒为 true。
pub fn accessibility_trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        // C Boolean 是 unsigned char：非 0 即真。
        unsafe { AXIsProcessTrusted() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// 会话的可操作状态（进 HostStatus.accessibility，前端按它显示）：
/// - "ok"：能操作（有辅助进程、宿主被信任）或 DEV_SAFE 的 dry-run（视为可用）；
/// - "missing"：只看可以，操作不行——有辅助进程但缺「辅助功能」授权（可引导
///   去授权）；
/// - "not-installed"：辅助进程根本没找到（sidecar 缺失 = 程序安装不完整）——
///   不是授权问题，「去授权」按钮无意义，前端给不同的卡片。
pub fn accessibility_state(dry_run: bool, has_injector: bool, ax_trusted: bool) -> &'static str {
    if dry_run || (has_injector && ax_trusted) {
        "ok"
    } else if !has_injector {
        "not-installed"
    } else {
        "missing"
    }
}

#[cfg(test)]
mod ax_tests {
    use super::accessibility_state;

    /// 四种判定：dry-run 视为可用；有辅助进程且被信任 → ok；有辅助进程但
    /// 没被信任 → missing（授权问题）；没有辅助进程 → not-installed（安装
    /// 问题，复核第 5 组：不能误导用户去点「去授权」）。
    #[test]
    fn accessibility_state_mapping() {
        assert_eq!(accessibility_state(true, false, false), "ok");
        assert_eq!(accessibility_state(true, true, true), "ok");
        assert_eq!(accessibility_state(false, true, true), "ok");
        assert_eq!(
            accessibility_state(false, true, false),
            "missing",
            "有辅助进程但宿主没被信任：只能看，操作要明确提示"
        );
        assert_eq!(
            accessibility_state(false, false, true),
            "not-installed",
            "辅助进程没找到是安装问题，不是授权问题"
        );
        assert_eq!(accessibility_state(false, false, false), "not-installed");
    }

    /// 本机 FFI 查询本身可用且不弹窗（结果两种都合法，只验证不 panic / 不挂起）。
    #[test]
    fn ax_trusted_query_runs() {
        let _ = super::accessibility_trusted();
    }
}

#[derive(Debug, PartialEq)]
pub enum InjectorEvent {
    /// 一条操作的回执（id = 输入路由的任务号）。
    Reply {
        id: u64,
        ok: bool,
        error: Option<String>,
    },
    /// 辅助进程自己已全部松开（看门狗 / stdin 关闭 / 信号）。
    Released,
    Permissions {
        ok: bool,
    },
    /// 进程退出。
    Exited,
}

pub struct InjectorHandle {
    cmd_tx: mpsc::Sender<(u64, Op)>,
    ctl_tx: mpsc::Sender<Ctl>,
}

enum Ctl {
    EnsureAlive,
    Shutdown,
}

impl InjectorHandle {
    /// 起辅助进程（path 为 None 时进入「不可用」模式：每条操作回错误）。
    /// 返回（句柄, 事件接收端）。
    pub fn spawn(path: Option<PathBuf>, dry_run: bool) -> (Self, mpsc::Receiver<InjectorEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<(u64, Op)>(256);
        let (ctl_tx, ctl_rx) = mpsc::channel::<Ctl>(8);
        let (ev_tx, ev_rx) = mpsc::channel::<InjectorEvent>(256);
        tokio::spawn(injector_loop(path, dry_run, cmd_rx, ctl_rx, ev_tx));
        (Self { cmd_tx, ctl_tx }, ev_rx)
    }

    /// 把一条路由任务交给辅助进程。
    pub async fn execute(&self, id: u64, op: Op) {
        let _ = self.cmd_tx.send((id, op)).await;
    }

    /// 进程退出后重启（不存活时是无害的空操作）。
    pub async fn ensure_alive(&self) {
        let _ = self.ctl_tx.send(Ctl::EnsureAlive).await;
    }

    pub async fn shutdown(&self) {
        let _ = self.ctl_tx.send(Ctl::Shutdown).await;
    }
}

/// 把一条 Op 拼成 p2ps-injector 的 stdin 行（`id` + 扁平的 op 字段）。
fn op_line(id: u64, op: &Op) -> String {
    let mut v = match op {
        Op::Move { x, y } => json!({ "op": "move", "x": x, "y": y }),
        Op::MoveRel { dx, dy } => json!({ "op": "moveRel", "dx": dx, "dy": dy }),
        Op::Wheel { dx, dy, mods } => json!({ "op": "wheel", "dx": dx, "dy": dy, "mods": mods }),
        Op::Button {
            button,
            down,
            count,
            mods,
        } => {
            json!({ "op": "button", "button": button, "down": down, "count": count, "mods": mods })
        }
        Op::Key { key, down, mods } => {
            json!({ "op": "key", "key": key, "down": down, "mods": mods })
        }
        Op::Modifier { m, down } => json!({ "op": "modifier", "mod": m, "down": down }),
        Op::Text { text } => json!({ "op": "text", "text": text }),
        Op::Release => json!({ "op": "release" }),
        Op::ReleaseHeld {
            keys,
            buttons,
            modifiers,
        } => {
            json!({ "op": "releaseKeys", "keys": keys, "buttons": buttons, "modifiers": modifiers })
        }
    };
    v["id"] = json!(id);
    v.to_string()
}

async fn injector_loop(
    path: Option<PathBuf>,
    dry_run: bool,
    mut cmd_rx: mpsc::Receiver<(u64, Op)>,
    mut ctl_rx: mpsc::Receiver<Ctl>,
    ev_tx: mpsc::Sender<InjectorEvent>,
) {
    // 没配置辅助进程：操作全部回错，协议里手机端能看到明确原因。
    if path.is_none() {
        while let Some((id, _op)) = cmd_rx.recv().await {
            let _ = ev_tx
                .send(InjectorEvent::Reply {
                    id,
                    ok: false,
                    error: Some("no injector configured".into()),
                })
                .await;
        }
        return;
    }
    let path = path.unwrap();

    loop {
        // 起进程（失败就退避重试；期间的操作按写失败回错）
        let mut child: Option<Child> = match spawn_child(&path, dry_run).await {
            Ok(c) => Some(c),
            Err(e) => {
                log::warn!("[remote] 辅助进程启动失败（2 秒后重试）：{e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                None
            }
        };

        // 读 stdout 的任务：回执 → Reply；异步事件 → Released/Permissions；EOF → Exited
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(256);
        if let Some(c) = child.as_mut() {
            let mut stdin = c.stdin.take();
            let ev = ev_tx.clone();
            tokio::spawn(async move {
                while let Some(line) = stdin_rx.recv().await {
                    let Some(s) = stdin.as_mut() else { break };
                    if s.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = s.write_all(b"\n").await;
                    let _ = s.flush().await;
                }
                // stdin 关闭：辅助进程的看门狗会全部松开
                let _ = ev.send(InjectorEvent::Released).await;
            });
            let stdout = c.stdout.take();
            let ev = ev_tx.clone();
            tokio::spawn(async move {
                if let Some(stdout) = stdout {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Some(evd) = parse_line(&line) {
                            if ev.send(evd).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = ev.send(InjectorEvent::Exited).await;
            });
        }

        // 主循环：转发操作 / 控制命令；子进程退出 → 重启
        loop {
            tokio::select! {
                biased;
                ctl = ctl_rx.recv() => match ctl {
                    None | Some(Ctl::Shutdown) => {
                        if let Some(c) = child.as_mut() {
                            let _ = c.start_kill();
                            let _ = c.wait().await;
                        }
                        return;
                    }
                    Some(Ctl::EnsureAlive) => {
                        let is_dead = child.as_mut().map(|c| !matches!(c.try_wait(), Ok(None))).unwrap_or(true);
                        if is_dead {
                            break; // 跳出去重启
                        }
                    }
                },
                cop = cmd_rx.recv() => {
                    let Some((id, op)) = cop else {
                        if let Some(c) = child.as_mut() {
                            let _ = c.start_kill();
                        }
                        return;
                    };
                    let line = op_line(id, &op);
                    if stdin_tx.send(line).await.is_err() {
                        // 子进程写不进去了：回错让路由走 retry/失败路径
                        let _ = ev_tx.send(InjectorEvent::Reply { id, ok: false, error: Some("injector not running".into()) }).await;
                    }
                },
            }
        }
    }
}

async fn spawn_child(path: &std::path::Path, dry_run: bool) -> Result<Child, String> {
    let mut cmd = Command::new(path);
    if dry_run {
        cmd.arg("--dry-run");
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    cmd.spawn().map_err(|e| e.to_string())
}

/// 解析辅助进程的一行输出。
fn parse_line(line: &str) -> Option<InjectorEvent> {
    let v: Value = serde_json::from_str(line).ok()?;
    if let Some(event) = v.get("event").and_then(Value::as_str) {
        return match event {
            "released" => Some(InjectorEvent::Released),
            "permissions" => Some(InjectorEvent::Permissions {
                ok: v.get("ok").and_then(Value::as_bool).unwrap_or(false),
            }),
            _ => None,
        };
    }
    let id = v.get("id").and_then(Value::as_u64)?;
    let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let error = v.get("error").and_then(Value::as_str).map(String::from);
    Some(InjectorEvent::Reply { id, ok, error })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_lines_match_injector_protocol() {
        assert_eq!(
            op_line(1, &Op::Move { x: 10, y: 20 }),
            r#"{"id":1,"op":"move","x":10,"y":20}"#
        );
        assert_eq!(
            op_line(2, &Op::MoveRel { dx: 1.5, dy: -2.0 }),
            r#"{"dx":1.5,"dy":-2.0,"id":2,"op":"moveRel"}"#
        );
        assert_eq!(
            op_line(
                3,
                &Op::Key {
                    key: "a".into(),
                    down: true,
                    mods: vec!["shift".into()]
                }
            ),
            r#"{"down":true,"id":3,"key":"a","mods":["shift"],"op":"key"}"#
        );
        assert_eq!(op_line(4, &Op::Release), r#"{"id":4,"op":"release"}"#);
        assert_eq!(
            op_line(
                5,
                &Op::ReleaseHeld {
                    keys: vec!["a".into()],
                    buttons: vec![],
                    modifiers: vec![]
                }
            ),
            r#"{"buttons":[],"id":5,"keys":["a"],"modifiers":[],"op":"releaseKeys"}"#
        );
    }

    #[test]
    fn parses_replies_and_events() {
        assert_eq!(
            parse_line(r#"{"id":7,"ok":true,"events":[]}"#),
            Some(InjectorEvent::Reply {
                id: 7,
                ok: true,
                error: None
            })
        );
        assert_eq!(
            parse_line(r#"{"id":8,"ok":false,"error":"boom"}"#),
            Some(InjectorEvent::Reply {
                id: 8,
                ok: false,
                error: Some("boom".into())
            })
        );
        assert_eq!(
            parse_line(r#"{"event":"released"}"#),
            Some(InjectorEvent::Released)
        );
        assert_eq!(
            parse_line(r#"{"event":"permissions","ok":false}"#),
            Some(InjectorEvent::Permissions { ok: false })
        );
        assert_eq!(parse_line("not json"), None);
    }

    #[tokio::test]
    async fn missing_path_acks_everything_with_error() {
        let (handle, mut rx) = InjectorHandle::spawn(None, false);
        handle.execute(42, Op::Release).await;
        match rx.recv().await {
            Some(InjectorEvent::Reply { id, ok, error }) => {
                assert_eq!(id, 42);
                assert!(!ok);
                assert!(error.unwrap().contains("no injector"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn dry_run_sidecar_roundtrip_when_binary_present() {
        // 用一个无处不在的「辅助进程替身」验证桥本身：回显 stdin 并补上 ok:true。
        // 真的 p2ps-injector 的回执形状由 parse_line 的单测覆盖；这里证明
        // spawn → 写 stdin → 读 stdout → 回执解析的整条链路。
        let dir = std::env::temp_dir().join(format!("pixie-injector-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-injector.sh");
        std::fs::write(
            &fake,
            "#!/bin/sh\nwhile IFS= read -r line; do printf '%s\\n' \"$line\" | sed 's/\"op\":/\"ok\":true,\"op\":/'; done\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (handle, mut rx) = InjectorHandle::spawn(Some(fake), false);
        handle.execute(9, Op::Release).await;
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        match got {
            Ok(Some(InjectorEvent::Reply { id, ok, .. })) => {
                assert_eq!(id, 9);
                assert!(ok);
            }
            other => panic!("unexpected: {other:?}"),
        }
        handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
