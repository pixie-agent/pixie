use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Environment variables that mark a Claude Code process as nested inside
/// another agent's session. Pixie itself can carry them when it was launched
/// from inside a coding agent (a dev loop, a nested shell), and the `CLAUDE`
/// pass-through prefix would hand them to every agent it spawns. The CLI then
/// turns transcript saving off and reuses the parent's session id/socket —
/// which silently breaks "the page and the terminal share one session", since
/// a session whose transcript is never written cannot be resumed. They are
/// stripped at the single point where an agent's environment is assembled, so
/// the ACP process, the interactive PTY and the login flow all agree.
pub const NESTED_SESSION_MARKERS: &[&str] = &[
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_ENTRYPOINT",
];

pub const ENV_EXACT: &[&str] = &[
    "HOME",
    "USER",
    "LANG",
    "LC_ALL",
    "TERM",
    "TMPDIR",
    "NODE_EXTRA_CA_CERTS",
    "PATH",
    // Proxy variables (both cases): agents like codex are geo-restricted, and
    // without these the agent child can't use the user's proxy even when the
    // shell has one — the probe then 403s with a region block.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

async fn load_shell_env() -> HashMap<String, String> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());

    let output = tokio::process::Command::new(&shell)
        .args(["-i", "-l", "-c", "env"])
        .output()
        .await;

    let env_str = match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        _ => return HashMap::new(),
    };

    let mut env = HashMap::new();
    for line in env_str.lines() {
        if let Some((k, v)) = line.split_once('=') {
            env.insert(k.to_string(), v.to_string());
        }
    }
    env
}

pub async fn get_shell_env() -> &'static HashMap<String, String> {
    static SHELL_ENV: OnceLock<HashMap<String, String>> = OnceLock::new();
    if let Some(env) = SHELL_ENV.get() {
        return env;
    }
    let env = load_shell_env().await;
    SHELL_ENV.get_or_init(|| env)
}

static MODEL_CONFIGS: OnceLock<std::sync::Mutex<HashMap<String, HashMap<String, String>>>> =
    OnceLock::new();

fn get_model_configs() -> &'static std::sync::Mutex<HashMap<String, HashMap<String, String>>> {
    MODEL_CONFIGS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub fn set_engine_model_config(engine: &str, config: HashMap<String, String>) {
    if let Ok(mut guard) = get_model_configs().lock() {
        guard.insert(engine.to_string(), config);
    }
}

/// Get a single config value for an engine by key.
/// Returns None if the key is not set or the value is empty.
pub fn get_model_config_value(engine: &str, key: &str) -> Option<String> {
    if let Ok(guard) = get_model_configs().lock() {
        if let Some(overrides) = guard.get(engine) {
            if let Some(v) = overrides.get(key) {
                if !v.is_empty() {
                    return Some(v.clone());
                }
            }
        }
    }
    None
}

fn apply_engine_model_config_overrides(engine: &str, env: &mut HashMap<String, String>) {
    if let Ok(guard) = get_model_configs().lock() {
        if let Some(overrides) = guard.get(engine) {
            for (k, v) in overrides {
                if !v.is_empty() {
                    env.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

/// User home directory: `$HOME` on Unix, `%USERPROFILE%` on Windows.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Directories a version manager / package manager drops shims into without
/// necessarily touching the login shell's PATH — or that only exist in the
/// login shell's PATH, which a GUI-launched app (macOS launchd sets
/// `PATH=/usr/bin:/bin:/usr/sbin:/sbin`) never sees. Searching these makes a
/// CLI installed under volta/fnm/asdf/mise/cargo/npm-global discoverable even
/// when the host process PATH is the minimal launchd one.
fn extra_managed_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(&appdata).join("npm"));
        }
    } else {
        for p in [
            "/usr/local/bin",
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/bin",
            "/snap/bin",
        ] {
            dirs.push(PathBuf::from(p));
        }
    }
    dirs.push(home.join(".local/bin"));
    dirs.push(home.join(".cursor/bin"));
    dirs.push(home.join(".volta/bin"));
    dirs.push(home.join(".cargo/bin"));
    dirs.push(home.join(".asdf/shims"));
    dirs.push(home.join(".local/share/mise/shims"));
    dirs.push(home.join(".npm-global/bin"));
    if !cfg!(windows) {
        // Each nvm Node version ships its own `bin` dir (`npx`, global CLIs).
        let nvm_dir = home.join(".nvm/versions/node");
        if nvm_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&nvm_dir) {
                for entry in entries.flatten() {
                    dirs.push(entry.path().join("bin"));
                }
            }
        }
    }
    dirs
}

fn push_unique(dirs: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, dir: PathBuf) {
    if dir.as_os_str().is_empty() {
        return;
    }
    if seen.insert(dir.clone()) {
        dirs.push(dir);
    }
}

/// Order-preserving, deduplicated candidate search directories: the process
/// PATH first, then the login shell's PATH (where a GUI-launched app finds the
/// user's own installs), then the managed-bin dirs above. Pure — takes PATH
/// strings explicitly so tests can exercise the merge without mutating env.
pub fn resolve_candidate_dirs(
    process_path: Option<&str>,
    shell_path: Option<&str>,
    home: &Path,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Some(p) = process_path {
        for dir in std::env::split_paths(p) {
            push_unique(&mut dirs, &mut seen, dir);
        }
    }
    if let Some(p) = shell_path {
        for dir in std::env::split_paths(p) {
            push_unique(&mut dirs, &mut seen, dir);
        }
    }
    for dir in extra_managed_bin_dirs(home) {
        push_unique(&mut dirs, &mut seen, dir);
    }
    dirs
}

/// Search `dirs` for an existing file matching any of `names` (honoring
/// Windows PATHEXT: npm global bins are `foo.cmd` shims, not bare `foo`).
fn search_dirs(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    for dir in dirs {
        for name in names {
            for ext in exts {
                let candidate = dir.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn candidate_paths() -> Vec<PathBuf> {
    let process_path = std::env::var("PATH").ok();
    let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
    resolve_candidate_dirs(process_path.as_deref(), None, &home)
}

fn bail_not_found(names: &[&str], tool_label: &str, dirs: &[PathBuf]) -> anyhow::Result<PathBuf> {
    anyhow::bail!(
        "{tool_label} not found (looked for {}). Searched in: {}",
        names.join(", "),
        dirs.iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Read the login shell's `PATH` value, briefly cached (TTL) — one detection
/// pass over many agents spawns a single shell, but a manual refresh a little
/// later re-reads the PATH and picks up tools installed since launch. The
/// existing `get_shell_env` OnceLock cache is deliberately NOT reused here:
/// it never refreshes, so a `PATH` change after first spawn would stick.
///
/// A one-click install calls [`invalidate_login_shell_path`] right after the
/// installer exits, so the re-detection that follows never serves the
/// pre-install (negative) PATH from this cache.
pub async fn login_shell_path() -> String {
    if let Some(cached) = login_shell_cache()
        .lock()
        .ok()
        .and_then(|c| c.get(Instant::now()))
    {
        return cached;
    }
    let path = load_login_shell_path().await.unwrap_or_default();
    if let Ok(mut guard) = login_shell_cache().lock() {
        guard.set(Instant::now(), path.clone());
    }
    path
}

/// Drop the cached login-shell PATH so the next lookup re-reads it. Called
/// after an installer ran: the installer may have added a bin dir to the
/// shell profile, and the 10 s TTL would otherwise keep reporting the
/// freshly installed CLI as missing for the rest of that window.
pub fn invalidate_login_shell_path() {
    if let Ok(mut guard) = login_shell_cache().lock() {
        guard.invalidate();
    }
}

fn login_shell_cache() -> &'static StdMutex<TtlValue<String>> {
    static CACHE: OnceLock<StdMutex<TtlValue<String>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(TtlValue::new(Duration::from_secs(10))))
}

/// A single-slot TTL cache with an injectable clock, so the "fresh for
/// `ttl`, then re-read; invalidated immediately after an install" behavior is
/// unit-testable without sleeping.
#[derive(Debug, Clone)]
struct TtlValue<T> {
    ttl: Duration,
    slot: Option<(Instant, T)>,
}

impl<T: Clone> TtlValue<T> {
    fn new(ttl: Duration) -> Self {
        Self { ttl, slot: None }
    }

    fn get(&self, now: Instant) -> Option<T> {
        match &self.slot {
            Some((at, v)) if now.duration_since(*at) < self.ttl => Some(v.clone()),
            _ => None,
        }
    }

    fn set(&mut self, now: Instant, value: T) {
        self.slot = Some((now, value));
    }

    fn invalidate(&mut self) {
        self.slot = None;
    }
}

async fn load_login_shell_path() -> Option<String> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    let output = tokio::process::Command::new(&shell)
        .args(["-i", "-l", "-c", "printf %s \"$PATH\""])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Async, login-shell-aware variant of [`find_binary`]. The fast
/// `candidate_paths()` search (process PATH + managed dirs) runs first; on a
/// miss, the login shell's PATH is folded in too. This is what lets a
/// GUI-launched app find tools installed in the user's shell profile when the
/// launchd PATH doesn't include them.
pub async fn find_binary_with_shell(names: &[&str], tool_label: &str) -> anyhow::Result<PathBuf> {
    if let Some(path) = search_dirs(&candidate_paths(), names) {
        return Ok(path);
    }
    let shell_path = login_shell_path().await;
    if !shell_path.is_empty() {
        let process_path = std::env::var("PATH").ok();
        let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
        let dirs = resolve_candidate_dirs(process_path.as_deref(), Some(&shell_path), &home);
        if let Some(path) = search_dirs(&dirs, names) {
            return Ok(path);
        }
        return bail_not_found(names, tool_label, &dirs);
    }
    bail_not_found(names, tool_label, &candidate_paths())
}

/// Build a `Command` for an engine binary. On Windows, `.cmd`/`.bat` shims (npm
/// global bins like `claude.cmd`) can't be executed directly by `CreateProcess`
/// — they must run via `cmd.exe /c`. Real `.exe` binaries (and everything on
/// Unix) run directly. Callers still append args/stdio/env as usual.
pub fn engine_command(binary: &Path) -> tokio::process::Command {
    let needs_shell = cfg!(windows)
        && matches!(
            binary.extension().and_then(|e| e.to_str()),
            Some("cmd" | "bat")
        );
    if needs_shell {
        let mut c = tokio::process::Command::new("cmd.exe");
        c.arg("/c").arg(binary);
        c
    } else {
        tokio::process::Command::new(binary)
    }
}

pub fn extend_path(env: &mut HashMap<String, String>) {
    // These extras are Unix-only paths; on Windows PATH uses ';' as separator
    // and these dirs don't exist, so leave PATH alone there.
    if cfg!(windows) {
        return;
    }
    if let Some(path) = env.get_mut("PATH") {
        let extras = ["/usr/local/bin", "/opt/homebrew/bin", "/opt/homebrew/sbin"];
        let existing: Vec<&str> = path.split(':').collect();
        let missing: Vec<&str> = extras
            .iter()
            .filter(|e| !existing.contains(e))
            .copied()
            .collect();
        for extra in missing {
            path.push(':');
            path.push_str(extra);
        }
    }
}

/// Detach a spawned agent child from any controlling terminal by starting a new
/// session (`setsid`).
///
/// Agent CLIs such as CodeBuddy open `/dev/tty`. When Pixie is launched from a
/// terminal (e.g. `tauri dev`), the child inherits that controlling terminal
/// and — as a background process performing tty I/O — is repeatedly stopped by
/// SIGTTOU/SIGTTIN. A stopped process never exits but keeps its stdout pipe
/// open, so `read_child_stream` blocks forever and the turn never completes
/// (the reply hangs on "Streaming…" indefinitely). `setsid()` drops the
/// controlling terminal, so `/dev/tty` fails to open and the CLI runs fully
/// headless — exactly as it does when Pixie is launched without a terminal
/// (double-clicked app / no TTY), where it exits cleanly.
#[cfg(unix)]
pub fn detach_from_controlling_terminal(cmd: &mut tokio::process::Command) {
    // Safety: `setsid()` only changes the caller's session/process-group
    // membership; it is async-signal-safe. The closure runs in the child
    // between fork and exec, as `pre_exec` requires.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub fn detach_from_controlling_terminal(_cmd: &mut tokio::process::Command) {}

/// Merge process env + login-shell env, filtered by prefix/exact keys. This
/// is what makes an agent CLI find the API keys and endpoints the user set in
/// their shell profile, no matter which engine launches it.
/// Whether an environment variable travels with an agent: it is in `exact`, or
/// starts with one of `prefixes` — unless it is a nested-session marker, which
/// never does (see [`NESTED_SESSION_MARKERS`]).
pub fn env_passes_filter(key: &str, exact: &[&str], prefixes: &[&str]) -> bool {
    !NESTED_SESSION_MARKERS.contains(&key)
        && (exact.contains(&key) || prefixes.iter().any(|prefix| key.starts_with(prefix)))
}

pub async fn collect_env(
    engine_id: &str,
    prefixes: &[&str],
    exact: &[&str],
) -> HashMap<String, String> {
    let shell_env = get_shell_env().await;
    let mut merged: HashMap<String, String> = HashMap::new();

    let should_include = |key: &str| env_passes_filter(key, exact, prefixes);

    for (k, v) in std::env::vars() {
        if should_include(&k) {
            merged.insert(k, v);
        }
    }

    for (k, v) in shell_env {
        if should_include(k) {
            merged.insert(k.clone(), v.clone());
        }
    }

    extend_path(&mut merged);
    apply_engine_model_config_overrides(engine_id, &mut merged);
    merged
}

/// Spawn an engine command fire-and-forget (used for the one-click login flow).
/// stdout/stderr are discarded and the `Child` handle is dropped **without**
/// `kill_on_drop`, so the process keeps running — the login command opens a
/// browser and stays alive to receive the OAuth callback and write credentials.
pub async fn spawn_detached(
    binary: PathBuf,
    args: &[String],
    env: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let mut cmd = engine_command(&binary);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    detach_from_controlling_terminal(&mut cmd);
    cmd.spawn()
        .map_err(|e| anyhow::anyhow!("failed to spawn login process: {e}"))?;
    Ok(())
}

pub const MAX_TOOL_RESULT_CHARS: usize = 8_000;

/// Remove ANSI escape sequences (colors, cursor controls) and other control
/// characters from a string. Useful when parsing CLI output that may contain
/// terminal formatting codes (e.g. "\x1b[1m").
pub fn strip_ansi_and_controls(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            // ESC sequence. Common case: CSI "\x1b[ ... <final>"
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                // Skip parameters/intermediates until a final byte (@..~).
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1; // consume final byte
                }
                continue;
            }
            // Non-CSI escape: skip one byte if present.
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        // Drop other ASCII control chars except whitespace we may want to keep.
        if b < 0x20 && b != b'\n' && b != b'\r' && b != b'\t' {
            i += 1;
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn truncate_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max).collect();
    format!("{truncated}… (truncated)")
}

/// Run a CLI to completion and return its stdout, failing with the child's
/// own stderr/stdout when it exits non-zero. Used for the one-shot native
/// CLI features that stay outside the agent turn path (plugin management).
pub async fn run_cli_command(
    binary: &Path,
    args: &[String],
    env: &HashMap<String, String>,
) -> anyhow::Result<String> {
    let mut cmd = engine_command(binary);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let output = cmd
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("failed to execute {}: {e}", binary.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        anyhow::bail!("{}", if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pixie-shared-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn nested_session_markers_never_travel_with_an_agent() {
        // Claude's pass-through prefix is `CLAUDE`, which would match these.
        let exact = ENV_EXACT;
        let prefixes = ["ANTHROPIC_", "CLAUDE", "AWS_"];
        for marker in NESTED_SESSION_MARKERS {
            assert!(
                !env_passes_filter(marker, exact, &prefixes),
                "{marker} passed the filter"
            );
        }
        // Everything else under the prefix still does.
        assert!(env_passes_filter("CLAUDE_CONFIG_DIR", exact, &prefixes));
        assert!(env_passes_filter("ANTHROPIC_API_KEY", exact, &prefixes));
        assert!(env_passes_filter("HOME", exact, &prefixes));
        assert!(!env_passes_filter("UNRELATED", exact, &prefixes));
    }

    #[test]
    fn resolve_dirs_merges_process_and_shell_path() {
        let home = PathBuf::from("/Users/test");
        let dirs = resolve_candidate_dirs(
            Some("/usr/bin:/bin"),
            Some("/Users/test/.volta/bin:/Users/test/.cargo/bin"),
            &home,
        );
        assert!(dirs.contains(&PathBuf::from("/usr/bin")));
        assert!(dirs.contains(&PathBuf::from("/Users/test/.volta/bin")));
        assert!(dirs.contains(&PathBuf::from("/Users/test/.cargo/bin")));
        // Managed dirs are appended even when absent from both PATHs.
        assert!(dirs.contains(&home.join(".local/bin")));
    }

    #[test]
    fn resolve_dirs_deduplicates_overlapping_entries() {
        let home = PathBuf::from("/Users/test");
        let dirs = resolve_candidate_dirs(
            Some("/usr/local/bin:/opt/homebrew/bin"),
            Some("/usr/local/bin:/Users/test/.local/bin"),
            &home,
        );
        let count = dirs
            .iter()
            .filter(|d| d.as_os_str() == "/usr/local/bin")
            .count();
        assert_eq!(count, 1, "duplicate PATH entries must be collapsed");
    }

    #[test]
    fn search_dirs_finds_binary_only_in_shell_path() {
        let bin = tmp_dir("shell-only");
        let marker = bin.join("gemini");
        std::fs::write(&marker, "#!/bin/sh\n").expect("write fake binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o755));
        }

        let home = PathBuf::from("/Users/test");
        // GUI process PATH does NOT include `bin`; the login shell PATH does.
        let dirs =
            resolve_candidate_dirs(Some("/usr/bin:/bin"), Some(&bin.to_string_lossy()), &home);
        let found = search_dirs(&dirs, &["gemini"]).expect("binary must be found");
        assert_eq!(found, marker);

        let process_only = resolve_candidate_dirs(Some("/usr/bin:/bin"), None, &home);
        assert!(
            search_dirs(&process_only, &["gemini"]).is_none(),
            "binary must not be found through the GUI process PATH alone"
        );

        let _ = std::fs::remove_dir_all(&bin);
    }

    #[test]
    fn login_path_cache_expires_after_ttl() {
        let mut cache = TtlValue::new(Duration::from_secs(10));
        let t0 = Instant::now();
        assert!(cache.get(t0).is_none(), "empty cache must miss");
        cache.set(t0, "/old".to_string());
        assert_eq!(
            cache.get(t0 + Duration::from_secs(9)),
            Some("/old".to_string())
        );
        assert_eq!(
            cache.get(t0 + Duration::from_secs(11)),
            None,
            "stale entry must miss"
        );
    }

    #[test]
    fn login_path_cache_invalidation_beats_ttl() {
        // The post-install path: a negative (pre-install) PATH was cached a
        // moment ago and is still fresh, but the installer has run since.
        let mut cache = TtlValue::new(Duration::from_secs(10));
        let t0 = Instant::now();
        cache.set(t0, "/no-cli-yet".to_string());
        cache.invalidate();
        assert!(
            cache.get(t0 + Duration::from_secs(1)).is_none(),
            "an invalidated entry must not be served even inside the TTL"
        );
        // A re-read right after stores the new value and serves it again.
        cache.set(t0 + Duration::from_secs(1), "/with-cli".to_string());
        assert_eq!(
            cache.get(t0 + Duration::from_secs(2)),
            Some("/with-cli".to_string())
        );
    }

    #[test]
    #[cfg(unix)]
    fn nvm_symlinked_cli_is_found_under_launchd_path_without_login_shell() {
        // An nvm-installed CLI (`npm i -g @google/gemini-cli`) lives in
        // ~/.nvm/versions/node/<v>/bin and is a symlink into lib/node_modules.
        // A GUI-launched app has PATH=/usr/bin:/bin:/usr/sbin:/sbin and, when
        // the login-shell PATH is unavailable, only the managed-dir scan to
        // rely on — the symlink must be followed and the file reported.
        let home = tmp_dir("nvm-home");
        let bin = home.join(".nvm/versions/node/v22.22.1/bin");
        let lib =
            home.join(".nvm/versions/node/v22.22.1/lib/node_modules/@google/gemini-cli/bundle");
        std::fs::create_dir_all(&bin).expect("mkdir bin");
        std::fs::create_dir_all(&lib).expect("mkdir lib");
        let target = lib.join("gemini.js");
        std::fs::write(&target, "#!/usr/bin/env node\n").expect("write target");
        let link = bin.join("gemini");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        let dirs = resolve_candidate_dirs(Some("/usr/bin:/bin:/usr/sbin:/sbin"), None, &home);
        let found = search_dirs(&dirs, &["gemini"]).expect("nvm CLI must be found");
        assert_eq!(found, link);

        let _ = std::fs::remove_dir_all(&home);
    }
}
