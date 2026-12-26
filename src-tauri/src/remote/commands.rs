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
use std::sync::{Mutex, OnceLock};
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
    app.path()
        .download_dir()
        .map_err(|e| e.to_string())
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
        .insert(id, FileSave { path, file, written: 0, declared_size: size });
    Ok(())
}

#[tauri::command]
pub async fn remote_file_data(id: String, data_b64: String) -> Result<(), String> {
    let data = base64::engine::general_purpose::STANDARD
        .decode(data_b64.as_bytes())
        .map_err(|e| format!("bad base64: {e}"))?;
    let mut map = file_saves().lock().map_err(|_| "file map poisoned")?;
    let save = map.get_mut(&id).ok_or_else(|| "unknown file id".to_string())?;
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
    let save = map.remove(&id).ok_or_else(|| "unknown file id".to_string())?;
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
    log::warn!("[remote] m0 report reached rust: {}", &line[..line.len().min(80)]);
    if !super::viewer::m0_report_allowed() {
        return Ok(()); // 生产：静默忽略
    }
    let mut path = std::env::temp_dir();
    path.push("pixie-m0-report.jsonl");
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| e.to_string())?;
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
