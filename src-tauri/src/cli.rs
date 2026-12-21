//! CLI mode for the Pixie binary: `pixie task ...` lets agents (and users)
//! manage scheduled tasks against the SAME data files the GUI reads. The app's
//! scheduler re-reads `scheduled_tasks.json` on every tick (60s), so a task
//! created here is picked up by a running app within a minute — no IPC needed.
//!
//! Invoked as `pixie <subcommand>`; any other argv falls through to the GUI
//! (`main.rs`), so LaunchServices' stray launch args never trigger CLI mode.
//! Dev builds inherit the launching app's `PIXIE_DATA_DIR`, which is exactly
//! how an agent inside a dev-session bot workspace lands on the right profile.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::{
    atomic_write, canonicalize_plain, compute_next_run, data_dir, existing_directory_no_symlink,
    Bot, ScheduleSpec, ScheduledTask, BOTS_FILE,
};

/// Handle CLI argv. Returns true if this argv was CLI traffic (the handlers
/// always end in `process::exit`, so main() should simply return); false means
/// "not CLI, launch the GUI".
pub fn dispatch(args: std::env::ArgsOs) -> bool {
    let mut it = args.skip(1); // drop argv[0]
    let first = match it.next() {
        Some(a) => a.to_string_lossy().into_owned(),
        None => return false,
    };
    match first.as_str() {
        "task" => cli_task(it),
        "install-cli" => install_cli(it.any(|a| a == "--force")),
        "--version" | "-V" => {
            println!("pixie {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        "--help" | "-h" | "help" => {
            print_help();
            std::process::exit(0);
        }
        // Unknown first arg: treat as GUI launch (macOS may pass random args).
        _ => false,
    }
}

fn cli_task(args: impl Iterator<Item = std::ffi::OsString>) -> ! {
    // dispatch() already consumed the `task` token; what's left is ours.
    let raw: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
    let sub = raw.first().map(String::as_str).unwrap_or("");
    let rest = if raw.is_empty() { &[][..] } else { &raw[1..] };
    let result = match sub {
        "list" => cmd_list(rest),
        "create" => cmd_create(rest),
        "delete" => cmd_delete(rest),
        "enable" => cmd_set_enabled(rest, true),
        "disable" => cmd_set_enabled(rest, false),
        _ => {
            eprintln!("error: unknown subcommand '{sub}'");
            print_task_usage();
            std::process::exit(2);
        }
    };
    match result {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

// --- storage (same files as the GUI) ----------------------------------------

fn load_tasks_in(dir: &std::path::Path) -> Result<Vec<ScheduledTask>, String> {
    let p = dir.join("scheduled_tasks.json");
    match std::fs::read_to_string(&p) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .map_err(|e| format!("{} is not valid JSON: {e}", p.display())),
        _ => Ok(Vec::new()),
    }
}

fn save_tasks_in(dir: &std::path::Path, tasks: &[ScheduledTask]) -> Result<(), String> {
    let p = dir.join("scheduled_tasks.json");
    let json = serde_json::to_string_pretty(tasks).map_err(|e| e.to_string())?;
    atomic_write(&p, &json)
}

fn load_tasks() -> Result<(PathBuf, Vec<ScheduledTask>), String> {
    let dir = data_dir()?;
    let tasks = load_tasks_in(&dir)?;
    Ok((dir, tasks))
}

// --- flags -------------------------------------------------------------------

#[derive(Default)]
struct Flags {
    values: Vec<(String, String)>,
    bare: Vec<String>,
    positional: Vec<String>,
}

fn parse_flags(items: &[String]) -> Result<Flags, String> {
    let mut f = Flags::default();
    let mut i = 0;
    while i < items.len() {
        let item = &items[i];
        if let Some(eq) = item.strip_prefix("--") {
            let (key, inline_val) = match eq.split_once('=') {
                Some((k, v)) => (k.to_string(), Some(v.to_string())),
                None => (eq.to_string(), None),
            };
            match inline_val {
                Some(v) => f.values.push((key, v)),
                None => match items.get(i + 1) {
                    // "--flag value" — unless the next token is another flag.
                    Some(next) if !next.starts_with("--") => {
                        f.values.push((key, next.clone()));
                        i += 1;
                    }
                    _ => f.bare.push(key),
                },
            }
        } else {
            f.positional.push(item.clone());
        }
        i += 1;
    }
    Ok(f)
}

impl Flags {
    fn value(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    fn has(&self, key: &str) -> bool {
        self.bare.iter().any(|k| k == key) || self.value(key).is_some()
    }
}

fn parse_hh_mm(s: &str) -> Result<(u32, u32), String> {
    let (h, m) = s
        .split_once(':')
        .ok_or_else(|| format!("expected HH:MM, got '{s}'"))?;
    let h: u32 = h.parse().map_err(|_| format!("bad hour in '{s}'"))?;
    let m: u32 = m.parse().map_err(|_| format!("bad minute in '{s}'"))?;
    if h > 23 || m > 59 {
        return Err(format!("time out of range: '{s}'"));
    }
    Ok((h, m))
}

/// Exactly one schedule flag must be present.
fn schedule_from_flags(f: &Flags) -> Result<ScheduleSpec, String> {
    let chosen: Vec<&str> = ["daily", "weekdays", "every-minutes", "every-hours"]
        .into_iter()
        .filter(|k| f.has(k))
        .collect();
    if chosen.len() != 1 {
        return Err("provide exactly one of --daily HH:MM | --weekdays HH:MM | --every-minutes N | --every-hours N".to_string());
    }
    match chosen[0] {
        // Each value is looked up with an explicit error: a bare `--daily` at
        // the end of the line lands in `bare`, and `.unwrap()` would panic.
        "daily" => {
            let (h, m) = parse_hh_mm(f.value("daily").ok_or(DAILY_NEEDS_TIME)?)?;
            Ok(ScheduleSpec::DailyTime { hour: h, minute: m })
        }
        "weekdays" => {
            let (h, m) = parse_hh_mm(f.value("weekdays").ok_or(WEEKDAYS_NEEDS_TIME)?)?;
            Ok(ScheduleSpec::WeekdaysTime { hour: h, minute: m })
        }
        "every-minutes" => {
            let n: u32 = f
                .value("every-minutes")
                .ok_or(EVERY_MINUTES_NEEDS_NUMBER)?
                .parse()
                .map_err(|_| EVERY_MINUTES_NEEDS_NUMBER.to_string())?;
            if n == 0 {
                return Err("--every-minutes must be >= 1".to_string());
            }
            Ok(ScheduleSpec::EveryNMinutes { minutes: n })
        }
        _ => {
            let n: u32 = f
                .value("every-hours")
                .ok_or(EVERY_HOURS_NEEDS_NUMBER)?
                .parse()
                .map_err(|_| EVERY_HOURS_NEEDS_NUMBER.to_string())?;
            if n == 0 {
                return Err("--every-hours must be >= 1".to_string());
            }
            Ok(ScheduleSpec::EveryNHours { hours: n })
        }
    }
}

/// Usage errors for schedule flags given without a value.
const DAILY_NEEDS_TIME: &str = "--daily needs a time (HH:MM), e.g. --daily 09:30";
const WEEKDAYS_NEEDS_TIME: &str = "--weekdays needs a time (HH:MM), e.g. --weekdays 09:30";
const EVERY_MINUTES_NEEDS_NUMBER: &str = "--every-minutes needs a number, e.g. --every-minutes 30";
const EVERY_HOURS_NEEDS_NUMBER: &str = "--every-hours needs a number, e.g. --every-hours 6";

/// Naive `~` expansion; agents normally pass absolute paths anyway.
fn expand_tilde(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(rest)
                .to_string_lossy()
                .into_owned();
        }
    }
    p.to_string()
}

// --- commands ----------------------------------------------------------------

fn cmd_list(args: &[String]) -> Result<(), String> {
    let f = parse_flags(args)?;
    let json = f.has("json");
    let (_, tasks) = load_tasks()?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&tasks).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    if tasks.is_empty() {
        println!("no scheduled tasks");
        return Ok(());
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for t in &tasks {
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}",
            t.id,
            if t.enabled { "enabled" } else { "disabled" },
            t.engine,
            t.model.as_deref().unwrap_or("-"),
            t.next_run.as_deref().unwrap_or("-"),
            t.name
        );
    }
    Ok(())
}

/// Build the task from parsed flags — separated from I/O for tests. `workspace`
/// is already validated and canonical (see `resolve_workspace`) and `engine`
/// is the engine the task will run on.
fn build_task(
    name: &str,
    workspace: &str,
    prompt: &str,
    engine: &str,
    f: &Flags,
) -> Result<ScheduledTask, String> {
    if name.is_empty() {
        return Err("--name is required".to_string());
    }
    if workspace.is_empty() {
        return Err("--workspace is required".to_string());
    }
    if prompt.is_empty() {
        return Err("--prompt is required".to_string());
    }
    let schedule = schedule_from_flags(f)?;
    let enabled = !f.has("disabled");
    let model = f
        .value("model")
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    Ok(ScheduledTask {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_string(),
        workspace: workspace.to_string(),
        prompt: prompt.to_string(),
        schedule,
        enabled,
        engine: engine.to_string(),
        model,
        next_run: None,
        last_run: None,
    })
}

/// Validate `--workspace` the way the scheduler treats a task's folder — but
/// before the task is stored: an existing directory whose path contains no
/// symlink, returned in canonical form (which is what gets stored). Nothing is
/// created here, so a typo fails with an explanation now instead of as an
/// unexplained error when the task first fires.
fn resolve_workspace(arg: &str) -> Result<PathBuf, String> {
    existing_directory_no_symlink(Path::new(&expand_tilde(arg)), "Task workspace")
}

/// Whether two workspace paths name the same directory. Both are canonicalised
/// the same way first, so a bot workspace spelled differently still matches.
fn same_directory(a: &Path, b: &Path) -> bool {
    match (canonicalize_plain(a), canonicalize_plain(b)) {
        (Ok(a), Ok(b)) => a == b,
        // Neither resolves (or only one does): fall back to the literal paths.
        _ => a == b,
    }
}

/// The bot in this data dir's `bots.json` that owns `workspace`: its engine and
/// name. Compared in canonical form. A legacy engine id is normalized the way
/// the scheduler resolves it at run time. `None` when no bot owns the directory,
/// the bot has no engine, or the file is missing or unreadable.
fn bot_for_workspace(data_dir: &Path, workspace: &Path) -> Option<(String, String)> {
    let bots: Vec<Bot> = std::fs::read_to_string(data_dir.join(BOTS_FILE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())?;
    bots.iter()
        .find(|bot| same_directory(Path::new(&bot.workspace), workspace))
        .map(|bot| {
            let engine = crate::engine::normalize_engine_id(&bot.engine)
                .map(str::to_string)
                .unwrap_or_else(|_| bot.engine.clone());
            (engine, bot.name.clone())
        })
        .filter(|(engine, _)| !engine.trim().is_empty())
}

/// Engine for a task created without `--engine`, and the bot it came from:
/// the bot that owns the task's workspace or — when none does — the bot that
/// owns `cwd` (a bot scheduling a task for another folder). `None` means
/// neither belongs to a bot.
fn inferred_engine(
    data_dir: &Path,
    workspace: &Path,
    cwd: Option<&Path>,
) -> Option<(String, String)> {
    bot_for_workspace(data_dir, workspace)
        .or_else(|| cwd.and_then(|cwd| bot_for_workspace(data_dir, cwd)))
}

/// The engine a new task runs on: `--engine` when given, otherwise the bot's
/// (see `inferred_engine`), otherwise `builtin` — the GUI's default. The second
/// element names the bot the engine was taken from, for the output line.
fn engine_for_task(
    f: &Flags,
    data_dir: &Path,
    workspace: &Path,
    cwd: Option<&Path>,
) -> (String, Option<String>) {
    if let Some(engine) = f.value("engine").map(str::trim).filter(|e| !e.is_empty()) {
        return (engine.to_string(), None);
    }
    match inferred_engine(data_dir, workspace, cwd) {
        Some((engine, bot)) => (engine, Some(bot)),
        None => ("builtin".to_string(), None),
    }
}

fn cmd_create(args: &[String]) -> Result<(), String> {
    let f = parse_flags(args)?;
    let Some(workspace_arg) = f.value("workspace") else {
        return Err("--workspace is required".to_string());
    };
    // Checked before anything is written: the scheduler must never meet a task
    // whose folder does not exist.
    let workspace = resolve_workspace(workspace_arg)?;
    let cwd = std::env::current_dir().ok();
    let (engine, inferred_from_bot) = engine_for_task(&f, &data_dir()?, &workspace, cwd.as_deref());
    let mut task = build_task(
        f.value("name").unwrap_or(""),
        &workspace.to_string_lossy(),
        f.value("prompt").unwrap_or(""),
        &engine,
        &f,
    )?;
    // Mirror create_scheduled_task: the first pending fire is computed now.
    task.next_run = if task.enabled {
        compute_next_run(&task.schedule, chrono::Utc::now())
    } else {
        None
    };
    let (dir, mut tasks) = load_tasks()?;
    let id = task.id.clone();
    let next = task.next_run.clone();
    tasks.push(task);
    save_tasks_in(&dir, &tasks)?;
    println!("created {id} next_run={}", next.as_deref().unwrap_or("-"));
    if let Some(bot) = inferred_from_bot {
        println!("engine {engine} (no --engine given: taken from bot '{bot}')");
    }
    Ok(())
}

fn cmd_delete(args: &[String]) -> Result<(), String> {
    let f = parse_flags(args)?;
    let Some(id) = f.positional.first() else {
        return Err("usage: pixie task delete <id>".to_string());
    };
    let (dir, mut tasks) = load_tasks()?;
    let before = tasks.len();
    tasks.retain(|t| &t.id != id);
    if tasks.len() == before {
        return Err(format!("task '{id}' not found"));
    }
    save_tasks_in(&dir, &tasks)?;
    println!("deleted {id}");
    Ok(())
}

fn cmd_set_enabled(args: &[String], enabled: bool) -> Result<(), String> {
    let f = parse_flags(args)?;
    let Some(id) = f.positional.first() else {
        return Err(format!(
            "usage: pixie task {} <id>",
            if enabled { "enable" } else { "disable" }
        ));
    };
    let (dir, mut tasks) = load_tasks()?;
    let next_display = {
        let task = tasks
            .iter_mut()
            .find(|t| &t.id == id)
            .ok_or_else(|| format!("task '{id}' not found"))?;
        task.enabled = enabled;
        // Mirror toggle_scheduled_task: a disabled task has no pending fire.
        task.next_run = if enabled {
            compute_next_run(&task.schedule, chrono::Utc::now())
        } else {
            None
        };
        task.next_run.clone()
    };
    save_tasks_in(&dir, &tasks)?;
    println!(
        "{} {id} next_run={}",
        if enabled { "enabled" } else { "disabled" },
        next_display.as_deref().unwrap_or("-")
    );
    Ok(())
}

// --- install-cli ---------------------------------------------------------------

/// What placing the `pixie` link at a candidate path resulted in.
#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum LinkOutcome {
    /// There was no entry: the link was created.
    Created,
    /// An entry that was not this binary was replaced (`--force`).
    Replaced,
    /// The entry already leads to this binary: nothing was written.
    AlreadyInstalled,
}

/// Create the `pixie` symlink at `link`, or verify the entry already there.
/// An existing entry that does not lead to `exe` is somebody else's — for a
/// dev binary typically the release build's link — and is left alone unless
/// `force` is set. `Ok(None)` means the directory is missing or not writable,
/// so the caller tries the next one; `Err` is a decision the user must see.
#[cfg(unix)]
fn place_cli_link(link: &Path, exe: &Path, force: bool) -> Result<Option<LinkOutcome>, String> {
    use std::os::unix::fs::symlink;
    let mut replaced_other = false;
    match std::fs::symlink_metadata(link) {
        Ok(_) => {
            if link_leads_to(link, exe) {
                return Ok(Some(LinkOutcome::AlreadyInstalled));
            }
            if !force {
                return Err(format!(
                    "{} already exists and leads to {}, not to this Pixie. Nothing was changed; re-run with --force to replace it.",
                    link.display(),
                    entry_target(link)
                ));
            }
            replaced_other = true;
            std::fs::remove_file(link)
                .map_err(|e| format!("could not replace {}: {e}", link.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // Unreadable directory, a component that is not a directory, …
        Err(_) => return Ok(None),
    }
    if let Err(e) = symlink(exe, link) {
        return if replaced_other {
            // The old entry is already gone: say so instead of moving on.
            Err(format!(
                "removed the old {} but could not create the new link: {e}",
                link.display()
            ))
        } else {
            // No such directory, or no permission to write in it.
            Ok(None)
        };
    }
    Ok(Some(if replaced_other {
        LinkOutcome::Replaced
    } else {
        LinkOutcome::Created
    }))
}

/// Where an existing `link` points, for messages: the symlink target, or a
/// note that the entry is not a symlink at all.
#[cfg(unix)]
fn entry_target(link: &Path) -> String {
    match std::fs::read_link(link) {
        Ok(target) => format!("{}", target.display()),
        Err(_) => "a file that is not a symlink".to_string(),
    }
}

/// Whether the entry at `link` is this very `exe`, however either path is
/// spelled (through other symlinks, relatively, …).
#[cfg(unix)]
fn link_leads_to(link: &Path, exe: &Path) -> bool {
    std::fs::read_link(link).is_ok_and(|target| target == exe)
        || matches!(
            (std::fs::canonicalize(link), exe.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Symlink `pixie` onto the user's PATH so agents can run `pixie task …`.
/// Candidate directories are tried in order, and an existing `pixie` in any of
/// them decides the outcome — it is either this binary already, or it stays
/// unless `--force` was given. Never a silent overwrite, and never a second
/// entry added next to a foreign one.
#[cfg(unix)]
fn install_cli(force: bool) -> ! {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: cannot locate the running binary: {e}");
            std::process::exit(1);
        }
    };
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let link = Path::new(dir).join("pixie");
        match place_cli_link(&link, &exe, force) {
            Ok(None) => continue,
            Ok(Some(LinkOutcome::Created)) => {
                println!("installed: {} -> {}", link.display(), exe.display());
                println!("agents can now run `pixie task create ...`");
                std::process::exit(0);
            }
            Ok(Some(LinkOutcome::Replaced)) => {
                println!("replaced: {} -> {}", link.display(), exe.display());
                std::process::exit(0);
            }
            Ok(Some(LinkOutcome::AlreadyInstalled)) => {
                println!("already installed: {} -> {}", link.display(), exe.display());
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    eprintln!("could not write to /opt/homebrew/bin or /usr/local/bin.");
    eprintln!("Install manually with:");
    eprintln!("  sudo ln -sf {} /usr/local/bin/pixie", exe.display());
    std::process::exit(1);
}

#[cfg(not(unix))]
fn install_cli(_force: bool) -> ! {
    eprintln!("install-cli is not supported on this platform yet");
    std::process::exit(1);
}

// --- help ----------------------------------------------------------------------

fn print_help() {
    println!(
        "pixie {} — Pixie CLI (scheduled tasks)",
        env!("CARGO_PKG_VERSION")
    );
    println!();
    print_task_usage();
    println!("  pixie install-cli [--force]  symlink `pixie` onto your PATH");
    println!("        (an existing `pixie` that is not this build is kept unless --force)");
    println!("  pixie --version");
}

fn print_task_usage() {
    println!("usage:");
    println!("  pixie task list [--json]");
    println!("  pixie task create --name N --workspace DIR --prompt P");
    println!("        (--daily HH:MM | --weekdays HH:MM | --every-minutes N | --every-hours N)");
    println!("        [--engine ID] [--model ID] [--disabled]");
    println!("        DIR must be an existing directory. Without --engine the task runs on");
    println!("        the engine of the bot that owns DIR.");
    println!("  pixie task delete <id>");
    println!("  pixie task enable <id>");
    println!("  pixie task disable <id>");
}

// --- tests ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(items: &[&str]) -> Flags {
        parse_flags(&items.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    /// A fresh directory per test, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("pixie-cli-{tag}-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        /// The temp dir in canonical form: on macOS `temp_dir()` sits behind
        /// the `/var` symlink, which the workspace check refuses.
        fn canonical(&self) -> PathBuf {
            self.0.canonicalize().unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn create_flags_build_a_complete_task() {
        let f = flags(&[
            "--name",
            "CLI测试",
            "--workspace",
            "/tmp/ws",
            "--prompt",
            "hi",
            "--daily",
            "09:30",
            "--engine",
            "acp/claude",
            "--model",
            "claude-sonnet-5-5",
        ]);
        let t = build_task(
            f.value("name").unwrap(),
            f.value("workspace").unwrap(),
            f.value("prompt").unwrap(),
            "acp/claude",
            &f,
        )
        .unwrap();
        assert_eq!(t.name, "CLI测试");
        assert_eq!(t.engine, "acp/claude");
        assert_eq!(t.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(t.enabled);
        assert_eq!(
            t.schedule,
            ScheduleSpec::DailyTime {
                hour: 9,
                minute: 30
            }
        );
        assert!(!t.id.is_empty());
    }

    #[test]
    fn zero_or_two_schedule_flags_are_rejected() {
        let none = flags(&["--name", "x", "--workspace", "/tmp", "--prompt", "p"]);
        assert!(schedule_from_flags(&none).is_err());

        let both = flags(&[
            "--name",
            "x",
            "--workspace",
            "/tmp",
            "--prompt",
            "p",
            "--daily",
            "09:00",
            "--every-minutes",
            "5",
        ]);
        assert!(schedule_from_flags(&both).is_err());

        let step = flags(&["--every-minutes", "15"]);
        assert_eq!(
            schedule_from_flags(&step).unwrap(),
            ScheduleSpec::EveryNMinutes { minutes: 15 }
        );
    }

    #[test]
    fn schedule_flag_without_a_value_is_a_usage_error() {
        // A bare flag at the end of the line, or one followed by another flag.
        for (items, expected) in [
            (vec!["--daily"], "--daily needs a time"),
            (vec!["--daily", "--disabled"], "--daily needs a time"),
            (vec!["--weekdays"], "--weekdays needs a time"),
            (vec!["--every-minutes"], "--every-minutes needs a number"),
            (
                vec!["--every-minutes", "--prompt", "p"],
                "--every-minutes needs a number",
            ),
            (vec!["--every-hours"], "--every-hours needs a number"),
        ] {
            let f = flags(&items);
            let err = schedule_from_flags(&f).unwrap_err();
            assert!(err.contains(expected), "{items:?}: {err}");
        }
        // A value that is present but malformed keeps its own message.
        let f = flags(&["--daily", "25:99"]);
        assert!(schedule_from_flags(&f)
            .unwrap_err()
            .contains("out of range"));
    }

    #[test]
    fn missing_required_flags_name_the_flag() {
        let f = flags(&["--workspace", "/tmp", "--prompt", "p", "--daily", "09:00"]);
        let err = build_task(
            "",
            f.value("workspace").unwrap(),
            f.value("prompt").unwrap(),
            "builtin",
            &f,
        )
        .unwrap_err();
        assert!(err.contains("--name"), "{err}");
    }

    #[test]
    fn bare_disabled_flag_disables() {
        let f = flags(&[
            "--name",
            "x",
            "--workspace",
            "/tmp",
            "--prompt",
            "p",
            "--daily",
            "09:00",
            "--disabled",
        ]);
        assert!(f.has("disabled"));
    }

    #[test]
    fn omitted_engine_comes_from_the_bot_owning_the_workspace() {
        let tmp = TempDir::new("engine");
        let data_dir = tmp.canonical();
        let ws_a = data_dir.join("bot-a");
        let ws_b = data_dir.join("bot-b");
        let elsewhere = data_dir.join("elsewhere");
        for ws in [&ws_a, &ws_b, &elsewhere] {
            std::fs::create_dir(ws).unwrap();
        }
        let bot = |id: &str, workspace: &Path, engine: &str| {
            serde_json::json!({
                "id": id,
                "name": id,
                "workspace": workspace.to_string_lossy(),
                "engine": engine,
            })
        };
        std::fs::write(
            data_dir.join(BOTS_FILE),
            serde_json::to_string(&vec![
                bot("BotA", &ws_a, "acp/claude"),
                bot("BotB", &ws_b, "acp/codex"),
            ])
            .unwrap(),
        )
        .unwrap();
        let no_engine = flags(&["--name", "x", "--prompt", "p", "--daily", "09:00"]);

        // No --engine: the bot owning the workspace lends its engine.
        assert_eq!(
            engine_for_task(&no_engine, &data_dir, &ws_a, Some(&elsewhere)),
            ("acp/claude".to_string(), Some("BotA".to_string()))
        );
        assert_eq!(
            engine_for_task(&no_engine, &data_dir, &ws_b, Some(&elsewhere)),
            ("acp/codex".to_string(), Some("BotB".to_string()))
        );
        // --engine always wins.
        let explicit = flags(&["--engine", "builtin"]);
        assert_eq!(
            engine_for_task(&explicit, &data_dir, &ws_a, Some(&elsewhere)),
            ("builtin".to_string(), None)
        );

        // A folder no bot owns, scheduled from inside a bot's workspace: that
        // bot's engine (a bot making a task for another directory).
        assert_eq!(
            engine_for_task(&no_engine, &data_dir, &elsewhere, Some(&ws_a)),
            ("acp/claude".to_string(), Some("BotA".to_string()))
        );
        // The workspace's own bot wins over the calling bot.
        assert_eq!(
            engine_for_task(&no_engine, &data_dir, &ws_b, Some(&ws_a)),
            ("acp/codex".to_string(), Some("BotB".to_string()))
        );
        // No bot involved at all: the GUI's default.
        assert_eq!(
            engine_for_task(&no_engine, &data_dir, &elsewhere, Some(&elsewhere)),
            ("builtin".to_string(), None)
        );
        assert_eq!(
            engine_for_task(&no_engine, &data_dir, &elsewhere, None),
            ("builtin".to_string(), None)
        );
    }

    #[cfg(unix)]
    #[test]
    fn bot_workspace_spelled_through_a_symlink_still_matches() {
        let tmp = TempDir::new("engine-link");
        let data_dir = tmp.canonical();
        let real = data_dir.join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = data_dir.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        // bots.json names the workspace through the symlink; the task's
        // workspace is the canonical path. Both resolve to one directory.
        std::fs::write(
            data_dir.join(BOTS_FILE),
            format!(
                r#"[{{"id":"b","name":"B","workspace":{},"engine":"acp/gemini"}}]"#,
                serde_json::to_string(&alias.to_string_lossy()).unwrap()
            ),
        )
        .unwrap();
        let got = engine_for_task(&flags(&[]), &data_dir, &real, None);
        assert_eq!(got, ("acp/gemini".to_string(), Some("B".to_string())));
    }

    #[test]
    fn without_a_usable_bot_the_default_engine_is_builtin() {
        let tmp = TempDir::new("nobots");
        let data_dir = tmp.canonical();
        let ws = data_dir.join("ws");
        std::fs::create_dir(&ws).unwrap();
        // No bots.json at all.
        assert_eq!(
            engine_for_task(&flags(&[]), &data_dir, &ws, Some(&ws)),
            ("builtin".to_string(), None)
        );
        // A bot with a blank engine lends nothing; a corrupt file neither.
        for bots_json in [
            format!(
                r#"[{{"id":"b","name":"B","workspace":{},"engine":""}}]"#,
                serde_json::to_string(&ws.to_string_lossy()).unwrap()
            ),
            "not json".to_string(),
        ] {
            std::fs::write(data_dir.join(BOTS_FILE), bots_json).unwrap();
            assert_eq!(
                engine_for_task(&flags(&[]), &data_dir, &ws, Some(&ws)),
                ("builtin".to_string(), None)
            );
        }
    }

    #[test]
    fn workspace_must_be_an_existing_directory() {
        let tmp = TempDir::new("ws");
        let root = tmp.canonical();
        let ws = root.join("ws");
        std::fs::create_dir(&ws).unwrap();

        // Existing: accepted, in canonical form (a trailing slash is folded).
        assert_eq!(
            resolve_workspace(&format!("{}/", ws.display())).unwrap(),
            ws
        );

        // Missing: refused — and NOT created, which the scheduler used to do.
        let typo = root.join("typo");
        let err = resolve_workspace(&typo.to_string_lossy()).unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
        assert!(!typo.exists());

        // A file where a directory is expected.
        let file = root.join("a-file");
        std::fs::write(&file, "x").unwrap();
        let err = resolve_workspace(&file.to_string_lossy()).unwrap_err();
        assert!(err.contains("is not a directory"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn workspace_reached_through_a_symlink_is_refused() {
        let tmp = TempDir::new("ws-link");
        let root = tmp.canonical();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // The directory itself is a symlink: the message names the culprit.
        let err = resolve_workspace(&link.to_string_lossy()).unwrap_err();
        assert!(err.contains("symlink directory"), "{err}");
        assert!(err.contains(&format!("('{}')", link.display())), "{err}");

        // So is one of its ancestors.
        std::fs::create_dir(real.join("ws")).unwrap();
        let err = resolve_workspace(&link.join("ws").to_string_lossy()).unwrap_err();
        assert!(err.contains("symlink directory"), "{err}");
        assert!(err.contains(&format!("('{}')", link.display())), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn install_cli_never_replaces_someone_elses_link_without_force() {
        let tmp = TempDir::new("install");
        // A symlink may name a target that does not exist (yet).
        let exe = tmp.0.join("pixie-dev");
        let other = tmp.0.join("pixie-release");
        let link = tmp.0.join("pixie");

        // Nothing there yet: the link is created, and re-running is a no-op.
        assert_eq!(
            place_cli_link(&link, &exe, false),
            Ok(Some(LinkOutcome::Created))
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), exe);
        assert_eq!(
            place_cli_link(&link, &exe, false),
            Ok(Some(LinkOutcome::AlreadyInstalled))
        );

        // Another build's link is kept, with the way out in the message.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let err = place_cli_link(&link, &exe, false).unwrap_err();
        assert!(err.contains("--force"), "{err}");
        let other_path = other.to_string_lossy().into_owned();
        assert!(err.contains(&other_path), "{err}");
        assert_eq!(std::fs::read_link(&link).unwrap(), other);

        // --force replaces it.
        assert_eq!(
            place_cli_link(&link, &exe, true),
            Ok(Some(LinkOutcome::Replaced))
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), exe);

        // A regular file is protected the same way.
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, "a wrapper script").unwrap();
        let err = place_cli_link(&link, &exe, false).unwrap_err();
        assert!(err.contains("not a symlink"), "{err}");
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "a wrapper script");
        assert_eq!(
            place_cli_link(&link, &exe, true),
            Ok(Some(LinkOutcome::Replaced))
        );

        // A directory that cannot hold the link is skipped, not a conflict.
        let missing_dir = tmp.0.join("no-such-dir").join("pixie");
        assert_eq!(place_cli_link(&missing_dir, &exe, false), Ok(None));
    }

    #[cfg(unix)]
    #[test]
    fn install_cli_recognises_this_binary_under_another_spelling() {
        // The link was made from a path that is a symlink to the binary.
        let tmp = TempDir::new("install-self");
        let exe = tmp.0.join("real-pixie");
        std::fs::write(&exe, "bin").unwrap();
        let alias = tmp.0.join("alias-pixie");
        std::os::unix::fs::symlink(&exe, &alias).unwrap();
        let link = tmp.0.join("pixie");
        std::os::unix::fs::symlink(&alias, &link).unwrap();
        assert_eq!(
            place_cli_link(&link, &exe, false),
            Ok(Some(LinkOutcome::AlreadyInstalled))
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), alias);
    }

    #[test]
    fn tasks_round_trip_through_a_directory() {
        let dir =
            std::env::temp_dir().join(format!("pixie-cli-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let f = flags(&[
            "--name",
            "rt",
            "--workspace",
            "/tmp",
            "--prompt",
            "p",
            "--every-hours",
            "2",
        ]);
        let mut task = build_task(
            f.value("name").unwrap(),
            f.value("workspace").unwrap(),
            f.value("prompt").unwrap(),
            "builtin",
            &f,
        )
        .unwrap();
        task.next_run = compute_next_run(&task.schedule, chrono::Utc::now());

        // Empty dir reads as no tasks.
        assert!(load_tasks_in(&dir).unwrap().is_empty());

        save_tasks_in(&dir, &[task.clone()]).unwrap();
        let loaded = load_tasks_in(&dir).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, task.id);
        assert_eq!(loaded[0].model, task.model);

        // Delete semantics match cmd_delete.
        let mut tasks = loaded;
        tasks.retain(|t| t.id != task.id);
        save_tasks_in(&dir, &tasks).unwrap();
        assert!(load_tasks_in(&dir).unwrap().is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }
}
