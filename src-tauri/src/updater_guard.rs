//! Guard + error mapping for in-place app updates (tauri-plugin-updater).
//!
//! Why this exists: on macOS the updater plugin (2.10.1) installs a new
//! version by extracting the downloaded `.app` into a temp dir and then
//! `std::fs::rename`-ing the *currently running* app bundle into a temp
//! backup before moving the new one into place. `rename(2)` cannot cross
//! filesystems, so when Pixie does not run from the boot volume's
//! Applications folder — e.g. it was opened straight from a mounted `.dmg`
//! or an external drive — the rename fails with `EXDEV`
//! ("Cross-device link (os error 18)"). The plugin only reroutes on
//! `PermissionDenied`, so that raw OS error used to surface verbatim in the
//! About card. Here we (a) detect the situation *before* downloading anything
//! and (b) map a residual EXDEV to a sentinel the frontend translates into a
//! localized, actionable message.

use std::path::{Path, PathBuf};

/// Sentinel error string returned by the update commands when the running app
/// cannot be replaced in place because it is not on the same volume as the
/// updater's temp dir. The frontend recognizes this marker and shows the
/// localized `updater.notFromApplications` message instead of the raw string.
pub const NOT_IN_PLACE_ERROR: &str = "pixie-updater: not in place";

/// Recognizes the cross-device (EXDEV) rename failure that
/// tauri-plugin-updater surfaces on macOS when the running app bundle is on a
/// different volume than its temp dir. Pure; unit-tested.
pub fn is_cross_device_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    if m.contains("cross-device link") || m.contains("exdev") {
        return true;
    }
    // errno 18 (EXDEV) spelled as "os error 18" — but not longer errnos
    // sharing the prefix (180, 181, …).
    const NEEDLE: &str = "os error 18";
    m.match_indices(NEEDLE).any(|(i, _)| {
        !m[i + NEEDLE.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    })
}

/// Finds the `.app` bundle containing `exe` (macOS layout
/// `Foo.app/Contents/MacOS/binary`), scanning ancestors-or-self for the
/// nearest path whose extension is `app`. Pure path manipulation;
/// unit-tested.
pub fn app_bundle_of(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        })
        .map(Path::to_path_buf)
}

/// Would `rename` between the app bundle's volume and the temp dir's volume
/// fail as EXDEV? Pure over `st_dev` ids; unit-tested. `None` means "unknown"
/// (stat failed, non-unix platform, …) — never blocks in that case so the
/// real updater runs and produces the real error, which we then map.
pub fn rename_would_cross_volumes(bundle_dev: Option<u64>, temp_dev: Option<u64>) -> bool {
    match (bundle_dev, temp_dev) {
        (Some(b), Some(t)) => b != t,
        _ => false,
    }
}

#[cfg(unix)]
fn volume_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn volume_of(_path: &Path) -> Option<u64> {
    None
}

/// True when the running Pixie sits on a different volume than the temp dir
/// the updater extracts into — i.e. the plugin's in-place rename would fail
/// with EXDEV and the update cannot be installed from here. Fails open
/// whenever it cannot tell (dev `cargo tauri dev` binary, stat errors,
/// non-macOS layouts without an `.app` bundle).
pub fn update_blocked_in_place() -> bool {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let Some(bundle) = app_bundle_of(&exe) else {
        return false;
    };
    let bundle_dev = volume_of(&bundle);
    let temp_dev = volume_of(&std::env::temp_dir());
    let blocked = rename_would_cross_volumes(bundle_dev, temp_dev);
    if blocked {
        log::info!(
            "[updater] app bundle {:?} is on another volume than the temp dir; \
             in-place update not possible",
            bundle
        );
    }
    blocked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_device_error_matches_plugin_variants() {
        // Exact text the plugin surfaces (io::Error Display, transparent).
        assert!(is_cross_device_error("Cross-device link (os error 18)"));
        // Our backend prefixes install failures before mapping.
        assert!(is_cross_device_error(
            "Download/install failed: Cross-device link (os error 18)"
        ));
        // Bare variants / errno only.
        assert!(is_cross_device_error("os error 18"));
        assert!(is_cross_device_error("rename failed: EXDEV"));
        // Case-insensitive.
        assert!(is_cross_device_error("CROSS-DEVICE LINK"));
    }

    #[test]
    fn cross_device_error_ignores_other_errors() {
        assert!(!is_cross_device_error("Permission denied (os error 13)"));
        assert!(!is_cross_device_error(""));
        assert!(!is_cross_device_error("network timeout"));
        // os error 180 should not match "os error 18".
        assert!(!is_cross_device_error("os error 180"));
        assert!(!is_cross_device_error(
            "Could not fetch a valid release JSON from the remote"
        ));
    }

    #[test]
    fn app_bundle_found_from_exe_path() {
        let bundle = app_bundle_of(Path::new(
            "/Applications/Pixie.app/Contents/MacOS/pixie",
        ))
        .unwrap();
        assert_eq!(bundle, Path::new("/Applications/Pixie.app"));

        let bundle = app_bundle_of(Path::new(
            "/Volumes/Pixie 1.1/Pixie.app/Contents/MacOS/pixie",
        ))
        .unwrap();
        assert_eq!(bundle, Path::new("/Volumes/Pixie 1.1/Pixie.app"));

        // Nested: nearest `.app` ancestor wins.
        let bundle = app_bundle_of(Path::new(
            "/opt/Foo.app/Contents/Resources/Inner.app/Contents/MacOS/x",
        ))
        .unwrap();
        assert_eq!(bundle, Path::new("/opt/Foo.app/Contents/Resources/Inner.app"));

        // Case-insensitive extension.
        assert!(app_bundle_of(Path::new("/opt/Bar.APP/Contents/MacOS/x")).is_some());
    }

    #[test]
    fn app_bundle_absent_for_plain_binaries() {
        assert_eq!(app_bundle_of(Path::new("/usr/bin/ls")), None);
        assert_eq!(app_bundle_of(Path::new("target/debug/pixie")), None);
        assert_eq!(app_bundle_of(Path::new("/opt/homebrew/bin/pixie")), None);
    }

    #[test]
    fn volume_comparison_blocks_only_when_known_and_different() {
        assert!(rename_would_cross_volumes(Some(1), Some(2)));
        assert!(rename_would_cross_volumes(Some(16777240), Some(26214401)));
        assert!(!rename_would_cross_volumes(Some(16777240), Some(16777240)));
        // Unknown sides → fail open.
        assert!(!rename_would_cross_volumes(None, Some(1)));
        assert!(!rename_would_cross_volumes(Some(1), None));
        assert!(!rename_would_cross_volumes(None, None));
    }
}
