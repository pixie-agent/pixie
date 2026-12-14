use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};

pub struct PtySession {
    pub master: Arc<Mutex<Box<dyn portable_pty::MasterPty + Send>>>,
    pub writer: Arc<Mutex<Box<dyn std::io::Write + Send>>>,
    /// The child, kept so its exit can be reaped. Terminating it is NOT left
    /// to `Drop` — see [`terminate_child`].
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
}

/// End the process a PTY runs, together with anything it spawned.
///
/// `portable_pty`'s `Child::kill` only sends SIGHUP, on the assumption that
/// the process dies by default. An agent CLI does not: its TUI installs a
/// SIGHUP handler to clean up the screen and keeps running, so a terminal
/// that was closed (or re-spawned under the same id) would leave an orphaned
/// `claude` behind — one per open/close, each holding on to its session.
///
/// The child is a session leader (`setsid` in the pty spawn), so its pid
/// names its process group and `-pid` reaches the whole tree (`npm` → `node`
/// → `claude`) without touching Pixie. Escalate: SIGHUP lets a TUI restore
/// the terminal, SIGTERM is the ordinary request, SIGKILL is the guarantee.
///
/// The escalation runs on a detached thread and this returns as soon as
/// SIGHUP is out — an agent CLI that ignores it is gone within about a
/// second, but nobody is waiting on the close itself.
fn terminate_child(mut child: Box<dyn portable_pty::Child + Send + Sync>) {
    let Some(pid) = child.process_id() else {
        return;
    };
    #[cfg(unix)]
    {
        use std::io::ErrorKind;
        // Signal the group, ignoring "no such process" (already gone).
        let signal_group = |sig: libc::c_int| {
            if unsafe { libc::kill(-(pid as libc::pid_t), sig) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != ErrorKind::NotFound {
                    log::debug!("[pty] kill(-{pid}, {sig}) failed: {err}");
                }
            }
        };
        signal_group(libc::SIGHUP);
        // Give a well-behaved CLI a moment to exit on its own, then insist.
        std::thread::spawn(move || {
            for (sig, wait) in [
                (libc::SIGTERM, std::time::Duration::from_millis(200)),
                (libc::SIGKILL, std::time::Duration::from_millis(800)),
            ] {
                std::thread::sleep(wait);
                let waited = child.try_wait();
                log::debug!("[pty] terminate {pid}: try_wait before sig {sig} -> {waited:?}");
                match waited {
                    Ok(Some(_)) => return,
                    Ok(None) => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
                if unsafe { libc::kill(-(pid as libc::pid_t), sig) } != 0 {
                    // The group is gone; reap and stop.
                    let _ = child.try_wait();
                    return;
                }
            }
            let _ = child.wait();
        });
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

pub type PtyMap = Arc<Mutex<HashMap<String, PtySession>>>;

pub fn init_pty_map() -> PtyMap {
    Arc::new(Mutex::new(HashMap::new()))
}

fn utf8_locale() -> String {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            if value.to_uppercase().contains("UTF-8") || value.to_uppercase().contains("UTF8") {
                return value;
            }
        }
    }
    "en_US.UTF-8".to_string()
}

#[cfg(unix)]
fn make_writer(
    master: &mut Box<dyn portable_pty::MasterPty + Send>,
) -> Result<Box<dyn std::io::Write + Send>, String> {
    use std::os::unix::io::FromRawFd;
    let fd = master.as_raw_fd().ok_or("No fd")?;
    let dup_fd = unsafe { libc::dup(fd) };
    if dup_fd < 0 {
        return Err("Failed to dup fd".into());
    }
    let file = unsafe { std::fs::File::from_raw_fd(dup_fd) };
    Ok(Box::new(file))
}

#[cfg(not(unix))]
fn make_writer(
    master: &mut Box<dyn portable_pty::MasterPty + Send>,
) -> Result<Box<dyn std::io::Write + Send>, String> {
    master.take_writer().map_err(|e| format!("Failed: {}", e))
}

/// What a PTY runs. `Shell` is the user's login shell (the side panel
/// terminal); `Program` runs one command directly — how a conversation opens
/// an agent's native CLI, so the TUI gets the terminal instead of ACP.
pub struct PtyCommand {
    pub program: String,
    pub args: Vec<String>,
    /// Extra environment layered over the process environment. Empty for a
    /// shell. A program also gets `SHELL` exported so a CLI that shells out
    /// finds the user's shell rather than a bare `/bin/sh`.
    pub env: Vec<(String, String)>,
    /// A shell is started as a login shell (`-i -l`); a program is not — its
    /// own arguments are exactly what the caller asked to run.
    pub login_shell: bool,
}

impl PtyCommand {
    pub fn shell() -> Self {
        Self {
            program: std::env::var("SHELL").unwrap_or_else(|_| default_shell()),
            args: vec!["-i".to_string(), "-l".to_string()],
            env: Vec::new(),
            login_shell: true,
        }
    }

    pub fn program(program: String, args: Vec<String>, env: Vec<(String, String)>) -> Self {
        Self {
            program,
            args,
            env,
            login_shell: false,
        }
    }
}

fn default_shell() -> String {
    if cfg!(windows) {
        "powershell.exe".to_string()
    } else {
        "/bin/zsh".to_string()
    }
}

/// Build the command a PTY child runs: a terminal-type UTF-8 environment, plus
/// the command's own args/env/cwd. A program (an agent CLI) additionally gets
/// `SHELL` exported so it can shell out, and loses the nested-session markers.
/// A login shell is left as the user's own environment.
fn configure_command(cmd: &mut CommandBuilder, command: &PtyCommand, cwd: Option<&str>) {
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    let locale = utf8_locale();
    cmd.env("LANG", &locale);
    cmd.env("LC_CTYPE", &locale);
    if !command.login_shell {
        // CLIs shell out (git, the editor, hooks). A bare PTY child inherits
        // the GUI process environment, whose SHELL may be unset — pin it.
        if let Ok(shell) = std::env::var("SHELL") {
            cmd.env("SHELL", shell);
        }
    }
    for (key, value) in &command.env {
        cmd.env(key, value);
    }
    if !command.login_shell {
        // An agent CLI run directly must be a top-level session of its own.
        // Two sources can carry the nested-session markers: the environment
        // Pixie inherited, and the command's own `env`. The removal therefore
        // runs after both have been applied — `collect_env` strips them from
        // the latter too, but a registry entry may set one explicitly.
        for marker in crate::engine::shared::NESTED_SESSION_MARKERS {
            cmd.env_remove(marker);
        }
    }
    for arg in &command.args {
        cmd.arg(arg);
    }
    if let Some(dir) = cwd {
        cmd.cwd(dir);
    }
}

pub fn spawn_pty(
    pty_map: &PtyMap,
    id: &str,
    cwd: Option<&str>,
    rows: u16,
    cols: u16,
    command: PtyCommand,
    app: AppHandle,
) -> Result<(), String> {
    let pty_system = native_pty_system();
    let size = PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    };

    let mut pair = pty_system
        .openpty(size)
        .map_err(|e| format!("Failed to open PTY: {}", e))?;

    let mut cmd = CommandBuilder::new(&command.program);
    configure_command(&mut cmd, &command, cwd);

    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("Failed to spawn shell: {}", e))?;

    let writer = make_writer(&mut pair.master)?;
    let writer = Arc::new(Mutex::new(writer));
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("Failed to clone reader: {}", e))?;
    let master = Arc::new(Mutex::new(pair.master));

    let app_clone = app.clone();
    let id_clone = id.to_string();

    // Reader thread. Emits `pty-output` for data and a final `pty-exit` when
    // the child process terminates (EOF or read error), so the frontend can
    // react — e.g. show an exited overlay or auto-respawn the last terminal.
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let data = String::from_utf8_lossy(&buf[..n]).to_string();
                    let _ = app_clone.emit(
                        "pty-output",
                        serde_json::json!({ "id": id_clone, "data": data }),
                    );
                }
                Err(_) => break,
            }
        }
        let _ = app_clone.emit("pty-exit", serde_json::json!({ "id": id_clone }));
    });

    let mut map = pty_map.lock().unwrap();
    if let Some(old) = map.remove(id) {
        terminate_session(old);
    }
    map.insert(
        id.to_string(),
        PtySession {
            master,
            writer,
            child: Some(child),
        },
    );

    Ok(())
}

pub fn pty_write(pty_map: &PtyMap, id: &str, data: &str) -> Result<(), String> {
    let map = pty_map.lock().unwrap();
    let session = map.get(id).ok_or_else(|| "No PTY session".to_string())?;
    let mut writer = session.writer.lock().unwrap();
    use std::io::Write;
    writer
        .write_all(data.as_bytes())
        .map_err(|e| format!("Write error: {}", e))?;
    writer.flush().map_err(|e| format!("Flush error: {}", e))?;
    Ok(())
}

pub fn pty_resize(pty_map: &PtyMap, id: &str, rows: u16, cols: u16) -> Result<(), String> {
    let map = pty_map.lock().unwrap();
    let session = map.get(id).ok_or_else(|| "No PTY session".to_string())?;
    let master = session.master.lock().unwrap();
    master
        .resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("Resize error: {}", e))?;
    Ok(())
}

pub fn kill_pty(pty_map: &PtyMap, id: &str) {
    let mut map = pty_map.lock().unwrap();
    match map.remove(id) {
        Some(session) => {
            log::info!("[pty] kill {id}: terminating child");
            terminate_session(session);
        }
        None => log::info!("[pty] kill {id}: no such session (already exited or never spawned)"),
    }
}

/// Take a session apart: end its process, then close the pty. Closing the
/// master alone is not enough — see [`terminate_child`].
fn terminate_session(session: PtySession) {
    let PtySession {
        master,
        writer,
        child,
    } = session;
    if let Some(child) = child {
        terminate_child(child);
    }
    drop(writer);
    drop(master);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_pty_loses_nested_session_markers_but_keeps_its_own_env() {
        // Set the markers as the process env so `CommandBuilder::new` (which
        // snapshots the current environment) picks them up.
        // SAFETY: tests in this file are the only writers of these keys, and
        // this test sets and restores them within one call.
        unsafe {
            std::env::set_var("CLAUDE_CODE_CHILD_SESSION", "1");
            std::env::set_var("CLAUDE_CODE_SESSION_ID", "parent-session");
        }
        let mut cmd = CommandBuilder::new("claude");
        configure_command(
            &mut cmd,
            &PtyCommand::program(
                "claude".into(),
                vec!["--resume".into(), "x".into()],
                vec![("ANTHROPIC_API_KEY".to_string(), "k".to_string())],
            ),
            Some("/tmp"),
        );
        unsafe {
            std::env::remove_var("CLAUDE_CODE_CHILD_SESSION");
            std::env::remove_var("CLAUDE_CODE_SESSION_ID");
        }
        assert_eq!(cmd.get_env("CLAUDE_CODE_CHILD_SESSION"), None);
        assert_eq!(cmd.get_env("CLAUDE_CODE_SESSION_ID"), None);
        // The agent's own environment, and the terminal basics, survive.
        assert_eq!(
            cmd.get_env("ANTHROPIC_API_KEY"),
            Some(std::ffi::OsStr::new("k"))
        );
        assert_eq!(
            cmd.get_env("TERM"),
            Some(std::ffi::OsStr::new("xterm-256color"))
        );
        assert_eq!(cmd.get_cwd(), Some(&std::ffi::OsString::from("/tmp")));
    }

    #[test]
    fn a_login_shell_pty_is_left_alone() {
        unsafe {
            std::env::set_var("CLAUDE_CODE_CHILD_SESSION", "1");
        }
        let mut cmd = CommandBuilder::new("/bin/zsh");
        configure_command(&mut cmd, &PtyCommand::shell(), None);
        unsafe {
            std::env::remove_var("CLAUDE_CODE_CHILD_SESSION");
        }
        // The side-panel shell is the user's own; it inherits everything.
        assert_eq!(
            cmd.get_env("CLAUDE_CODE_CHILD_SESSION"),
            Some(std::ffi::OsStr::new("1"))
        );
    }

    #[test]
    fn a_spawned_program_pty_does_not_inherit_nested_session_markers() {
        // End to end through the real PTY: `get_env` on the builder is one
        // thing, what the child actually sees is what matters. Spawn `env`
        // the way `spawn_pty` does and read its output back. Both sources are
        // exercised: the environment Pixie inherited, and a marker set in the
        // command's own `env` — which is what `collect_env`'s `CLAUDE` prefix
        // pass-through used to hand to the CLI even after the inherited copy
        // had been removed.
        unsafe {
            std::env::set_var("CLAUDE_CODE_CHILD_SESSION", "1");
            std::env::set_var("CLAUDE_CODE_SESSION_ID", "parent-session");
        }
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new("/usr/bin/env");
        configure_command(
            &mut cmd,
            &PtyCommand::program(
                "claude".into(),
                vec![],
                vec![(
                    "CLAUDE_CODE_SESSION_ID".to_string(),
                    "from-command-env".to_string(),
                )],
            ),
            Some("/tmp"),
        );
        unsafe {
            std::env::remove_var("CLAUDE_CODE_CHILD_SESSION");
            std::env::remove_var("CLAUDE_CODE_SESSION_ID");
        }
        pair.slave.spawn_command(cmd).expect("spawn env");
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let mut out = String::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.push_str(&String::from_utf8_lossy(&buf[..n])),
                Err(_) => break,
            }
        }
        let keys: Vec<&str> = out.lines().filter_map(|l| l.split('=').next()).collect();
        for marker in crate::engine::shared::NESTED_SESSION_MARKERS {
            assert!(
                !keys.contains(marker),
                "{marker} leaked into the PTY child:\n{out}"
            );
        }
        assert!(!out.contains("from-command-env"), "{out}");
        // The terminal basics the CLI relies on are there.
        assert!(out.contains("TERM=xterm-256color"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn terminate_child_ends_a_process_that_ignores_sighup() {
        // What an agent CLI's TUI does: install a SIGHUP handler so it can
        // restore the terminal, and keep running. `portable_pty`'s `kill`
        // (SIGHUP only) leaves such a process alive — this is the regression
        // test for the orphaned `claude` per closed terminal.
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new("/usr/bin/perl");
        // Print the pid (flushed, newline-terminated) so the test can confirm
        // the handler is set and the process is the one it watches, then
        // sleep essentially forever; `IGNORE` makes SIGHUP a no-op.
        cmd.arg("-e");
        cmd.arg("$SIG{HUP} = 'IGNORE'; $| = 1; print \"$$\\n\"; sleep 600");
        let child = pair.slave.spawn_command(cmd).expect("spawn perl");
        let pid = child.process_id().expect("pid");
        // Read the pid line back through the pty on a helper thread, so the
        // test can bound the wait: a blocking `read` cannot be timed out, and
        // a silent child must not hang the suite.
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut line = Vec::new();
            let mut b = [0u8; 1];
            loop {
                match reader.read(&mut b) {
                    Ok(0) => break,
                    Ok(_) => {
                        if b[0] == b'\n' || b[0] == b'\r' {
                            break;
                        }
                        line.push(b[0]);
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&line).to_string());
        });
        let printed: i32 = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("child printed its pid")
            .trim()
            .parse()
            .expect("pid line");
        assert_eq!(printed as u32, pid);

        // Baseline: the SIGHUP-only "kill" this replaces does NOT end it.
        unsafe {
            assert_eq!(libc::kill(-(pid as libc::pid_t), libc::SIGHUP), 0);
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            is_running(pid),
            "a SIGHUP-ignoring process died on SIGHUP alone"
        );

        let started = std::time::Instant::now();
        terminate_child(child);
        // Poll until the process no longer runs. `kill(pid, 0)` cannot tell:
        // a process that died but was not yet reaped (the escalation thread
        // reaps it) still answers. Its state can: `Z` (zombie) and `E`
        // (exiting) have both stopped executing, and a missing entry is gone.
        let deadline = started + std::time::Duration::from_secs(10);
        while is_running(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "process {pid} survived termination"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // A process that honours SIGTERM stops at the SIGTERM step (~200ms),
        // long before SIGKILL (~1s).
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// Whether `pid` still executes. Zombie (`Z`) and exiting (`E`) processes
    /// do not, and neither does a pid that no longer exists. macOS prints
    /// extra flag characters around the state (`?Es`, `Z+`, …), so the whole
    /// string is searched rather than its first character.
    #[cfg(unix)]
    fn is_running(pid: u32) -> bool {
        let state = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        !state.is_empty() && !state.contains('Z') && !state.contains('E')
    }
}
