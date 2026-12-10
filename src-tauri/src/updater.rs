//! In-app update checks against GitHub Releases.
//!
//! Data-safety rules:
//! * The installer is always pointed at the directory the running executable lives in
//!   (`/D=<install dir>`), so an update never lands in a second location.
//! * Before an installer is started, `data/` (encrypted database), `ssh_keys/` and a
//!   snapshot of the webview's saved servers/keys/settings are copied to a backup folder
//!   outside the install directory. The installer never writes to that folder.
//! * The installer runs in passive mode, which skips the "uninstall first" page, so the
//!   existing installation is updated in place and user data is never deleted.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::Manager;

const RELEASES_API: &str = "https://api.github.com/repos/codejq/nebulaterm-ai/releases/latest";
const RELEASES_PAGE_PREFIX: &str = "https://github.com/codejq/nebulaterm-ai/";
const USER_AGENT: &str = "NebulaTerm-AI-Updater";
const MAX_INSTALLER_BYTES: u64 = 300 * 1024 * 1024;
const BACKUPS_TO_KEEP: usize = 10;
const LOCAL_STORAGE_FILE: &str = "localStorage.json";

#[derive(Debug, Serialize)]
pub struct AppInfo {
    version: String,
    install_dir: String,
    data_dir: String,
    backup_dir: String,
    platform: String,
    can_self_update: bool,
}

#[derive(Debug, Serialize)]
pub struct UpdateInfo {
    current_version: String,
    latest_version: String,
    update_available: bool,
    release_url: String,
    release_notes: String,
    asset_name: Option<String>,
    asset_url: Option<String>,
    asset_sha256: Option<String>,
    can_self_update: bool,
    install_dir: String,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

/// Directory containing the running executable (the install directory).
pub fn install_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Failed to get executable path: {}", e))?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "Failed to get executable parent directory".to_string())
}

fn backups_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Failed to resolve app data directory: {}", e))?;
    Ok(base.join("backups"))
}

/// A development build (run from cargo's target directory) must never replace itself.
fn is_dev_build(dir: &Path) -> bool {
    let s = dir.to_string_lossy().replace('\\', "/").to_lowercase();
    s.contains("/target/debug") || s.contains("/target/release")
}

fn can_self_update(dir: &Path) -> bool {
    cfg!(windows) && !is_dev_build(dir)
}

/// Parse "v1.2.3", "1.2.3-beta" etc. into numeric parts (pre-release suffix ignored).
pub fn parse_version(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches(|c| c == 'v' || c == 'V')
        .split(|c| c == '-' || c == '+')
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.trim().parse::<u64>().unwrap_or(0))
        .collect()
}

/// True if `latest` is strictly newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let mut a = parse_version(latest);
    let mut b = parse_version(current);
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

/// Pick the NSIS setup for this CPU architecture from a release.
fn pick_windows_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    let arch = if cfg!(target_arch = "aarch64") { "_arm64" } else if cfg!(target_arch = "x86") { "_x86" } else { "_x64" };
    let setups: Vec<&GhAsset> = assets
        .iter()
        .filter(|a| a.name.to_lowercase().ends_with("-setup.exe"))
        .collect();
    setups
        .iter()
        .find(|a| a.name.contains(arch))
        .or_else(|| setups.first())
        .copied()
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent(USER_AGENT)
        .build()
}

fn fetch_latest_release() -> Result<GhRelease, String> {
    let release: GhRelease = http_agent()
        .get(RELEASES_API)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("Update check failed: {}", e))?
        .into_json()
        .map_err(|e| format!("Update check returned invalid data: {}", e))?;
    if release.draft || release.prerelease {
        return Err("Latest release is not a stable release".to_string());
    }
    Ok(release)
}

#[tauri::command]
pub async fn get_app_info(app: tauri::AppHandle) -> Result<AppInfo, String> {
    let dir = install_dir()?;
    Ok(AppInfo {
        version: app.package_info().version.to_string(),
        install_dir: dir.to_string_lossy().to_string(),
        data_dir: dir.join("data").to_string_lossy().to_string(),
        backup_dir: backups_root(&app)?.to_string_lossy().to_string(),
        platform: std::env::consts::OS.to_string(),
        can_self_update: can_self_update(&dir),
    })
}

#[tauri::command]
pub async fn check_for_update(app: tauri::AppHandle) -> Result<UpdateInfo, String> {
    let current = app.package_info().version.to_string();
    let dir = install_dir()?;
    let release = tauri::async_runtime::spawn_blocking(fetch_latest_release)
        .await
        .map_err(|e| format!("Update check failed: {}", e))??;

    let latest = release.tag_name.trim_start_matches(|c| c == 'v' || c == 'V').to_string();
    let asset = if cfg!(windows) { pick_windows_asset(&release.assets) } else { None };

    Ok(UpdateInfo {
        update_available: is_newer(&latest, &current),
        current_version: current,
        latest_version: latest,
        release_url: release.html_url,
        release_notes: release.body.unwrap_or_default(),
        asset_name: asset.map(|a| a.name.clone()),
        asset_url: asset.map(|a| a.browser_download_url.clone()),
        asset_sha256: asset
            .and_then(|a| a.digest.clone())
            .and_then(|d| d.strip_prefix("sha256:").map(|h| h.to_lowercase())),
        can_self_update: can_self_update(&dir) && asset.is_some(),
        install_dir: dir.to_string_lossy().to_string(),
    })
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn prune_old_backups(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    // Folder names start with a zero-padded timestamp, so lexical order is chronological.
    dirs.sort();
    if dirs.len() > BACKUPS_TO_KEEP {
        for old in &dirs[..dirs.len() - BACKUPS_TO_KEEP] {
            let _ = std::fs::remove_dir_all(old);
        }
    }
}

/// Copy all user data to a new timestamped backup folder outside the install directory.
pub fn backup_user_data_to(
    root: &Path,
    install: &Path,
    version: &str,
    local_storage_snapshot: Option<&str>,
) -> Result<PathBuf, String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dest = root.join(format!("{:012}-v{}", ts, version));
    std::fs::create_dir_all(&dest).map_err(|e| format!("Failed to create backup folder: {}", e))?;

    for name in ["data", "ssh_keys"] {
        let src = install.join(name);
        if src.is_dir() {
            copy_dir_recursive(&src, &dest.join(name))
                .map_err(|e| format!("Failed to back up {}: {}", name, e))?;
        }
    }
    if let Some(snapshot) = local_storage_snapshot {
        // Only keep it if it is valid JSON; never write a broken snapshot.
        if serde_json::from_str::<serde_json::Value>(snapshot).is_ok() {
            std::fs::write(dest.join(LOCAL_STORAGE_FILE), snapshot)
                .map_err(|e| format!("Failed to back up saved settings: {}", e))?;
        }
    }
    prune_old_backups(root);
    Ok(dest)
}

#[tauri::command]
pub async fn backup_user_data(app: tauri::AppHandle, local_storage_snapshot: Option<String>) -> Result<String, String> {
    let root = backups_root(&app)?;
    let dest = backup_user_data_to(
        &root,
        &install_dir()?,
        &app.package_info().version.to_string(),
        local_storage_snapshot.as_deref(),
    )?;
    Ok(dest.to_string_lossy().to_string())
}

/// Most recent saved-servers/settings snapshot, used to restore the webview storage
/// if it was ever wiped. Returns None when there is no backup.
pub fn latest_local_storage_backup_in(root: &Path) -> Option<String> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.join(LOCAL_STORAGE_FILE).is_file())
        .collect();
    dirs.sort();
    dirs.last()
        .and_then(|d| std::fs::read_to_string(d.join(LOCAL_STORAGE_FILE)).ok())
}

#[tauri::command]
pub async fn get_local_storage_backup(app: tauri::AppHandle) -> Result<Option<String>, String> {
    Ok(latest_local_storage_backup_in(&backups_root(&app)?))
}

fn download_installer(url: &str, dest: &Path, expected_sha256: Option<&str>) -> Result<(), String> {
    if !url.starts_with(RELEASES_PAGE_PREFIX) {
        return Err("Refusing to download an update from an unexpected location".to_string());
    }
    let resp = http_agent()
        .get(url)
        .call()
        .map_err(|e| format!("Download failed: {}", e))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(MAX_INSTALLER_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Download failed: {}", e))?;
    if bytes.len() < 1024 || &bytes[..2] != b"MZ" {
        return Err("Downloaded file is not a valid Windows installer".to_string());
    }
    if let Some(expected) = expected_sha256 {
        let actual = format!("{:x}", Sha256::digest(&bytes));
        if !actual.eq_ignore_ascii_case(expected) {
            return Err("Downloaded installer failed its checksum verification".to_string());
        }
    }
    std::fs::write(dest, &bytes).map_err(|e| format!("Failed to save installer: {}", e))
}

#[cfg(windows)]
fn launch_installer(installer: &Path, install: &Path) -> Result<(), String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    // /P  = passive (progress only, skips the uninstall-first page, keeps user data)
    // /R  = restart the app when done
    // /D= = install into the current install directory (must be last and unquoted)
    let install_str = install.to_string_lossy().trim_end_matches('\\').to_string();
    let params = HSTRING::from(format!("/P /R /D={}", install_str));
    let file = HSTRING::from(installer.as_os_str());
    let verb = HSTRING::from("open");
    // ShellExecute (unlike CreateProcess) shows the UAC prompt when the install needs elevation.
    let result = unsafe {
        ShellExecuteW(HWND::default(), &verb, &file, &params, PCWSTR::null(), SW_SHOWNORMAL)
    };
    if (result.0 as isize) <= 32 {
        return Err(format!("Failed to start the installer (code {})", result.0 as isize));
    }
    Ok(())
}

#[cfg(not(windows))]
fn launch_installer(_installer: &Path, _install: &Path) -> Result<(), String> {
    Err("Automatic install is only available on Windows".to_string())
}

#[tauri::command]
pub async fn install_update(
    app: tauri::AppHandle,
    asset_url: String,
    asset_name: String,
    asset_sha256: Option<String>,
    local_storage_snapshot: Option<String>,
) -> Result<String, String> {
    let install = install_dir()?;
    if !can_self_update(&install) {
        return Err("Automatic install is not available for this build. Download the update from the release page.".to_string());
    }
    if asset_name.contains('/') || asset_name.contains('\\') || !asset_name.to_lowercase().ends_with("-setup.exe") {
        return Err("Unexpected installer name".to_string());
    }

    // 1. Back up all user data before anything else. Abort the update if this fails.
    let backup = backup_user_data_to(
        &backups_root(&app)?,
        &install,
        &app.package_info().version.to_string(),
        local_storage_snapshot.as_deref(),
    )?;

    // 2. Download and verify the installer into a temp folder (never into the install dir).
    let tmp_dir = std::env::temp_dir().join("NebulaTerm-AI-update");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("Failed to create temp folder: {}", e))?;
    let installer = tmp_dir.join(&asset_name);
    {
        let url = asset_url.clone();
        let dest = installer.clone();
        let sha = asset_sha256.clone();
        tauri::async_runtime::spawn_blocking(move || download_installer(&url, &dest, sha.as_deref()))
            .await
            .map_err(|e| format!("Download failed: {}", e))??;
    }

    // 3. Start the installer for the current install directory, then quit so files can be replaced.
    launch_installer(&installer, &install)?;
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        handle.exit(0);
    });

    Ok(format!(
        "Installing update into {}. Your data was backed up to {}",
        install.to_string_lossy(),
        backup.to_string_lossy()
    ))
}

/// Open the GitHub release page in the default browser (used on macOS/Linux or as a fallback).
#[tauri::command]
pub async fn open_release_page(url: String) -> Result<(), String> {
    if !url.starts_with(RELEASES_PAGE_PREFIX) {
        return Err("Unexpected release URL".to_string());
    }
    #[cfg(windows)]
    let result = {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer").arg(&url).creation_flags(0x0800_0000).spawn()
    };
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open").arg(&url).spawn();
    result.map(|_| ()).map_err(|e| format!("Failed to open browser: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("1.0.25", "1.0.24"));
        assert!(is_newer("v1.1.0", "1.0.99"));
        assert!(is_newer("2.0", "1.9.9"));
        assert!(!is_newer("1.0.24", "1.0.24"));
        assert!(!is_newer("v1.0.23", "1.0.24"));
        assert!(!is_newer("1.0.24-beta", "1.0.24"));
    }

    #[test]
    fn picks_matching_setup_asset() {
        let assets = vec![
            GhAsset { name: "NebulaTerm-AI_1.0.25_x64_en-US.msi".into(), browser_download_url: "m".into(), digest: None },
            GhAsset { name: "NebulaTerm-AI_1.0.25_x64-setup.exe".into(), browser_download_url: "s".into(), digest: None },
            GhAsset { name: "NebulaTerm-AI_1.0.25_amd64.deb".into(), browser_download_url: "d".into(), digest: None },
        ];
        assert_eq!(pick_windows_asset(&assets).unwrap().browser_download_url, "s");
    }

    #[test]
    fn detects_dev_builds() {
        assert!(is_dev_build(Path::new(r"C:\repo\src-tauri\target\debug")));
        assert!(is_dev_build(Path::new("/home/u/repo/src-tauri/target/release")));
        assert!(!is_dev_build(Path::new(r"C:\Users\a\AppData\Local\NebulaTerm-AI")));
    }

    #[test]
    fn backup_copies_data_and_never_touches_source() {
        let install = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(install.path().join("data")).unwrap();
        std::fs::write(install.path().join("data").join("nebulaterm.db"), b"db-bytes").unwrap();
        std::fs::create_dir_all(install.path().join("ssh_keys")).unwrap();
        std::fs::write(install.path().join("ssh_keys").join("k.key"), b"key").unwrap();

        let snapshot = r#"{"nebula_servers":"[]"}"#;
        let dest = backup_user_data_to(backups.path(), install.path(), "1.0.24", Some(snapshot)).unwrap();

        assert_eq!(std::fs::read(dest.join("data").join("nebulaterm.db")).unwrap(), b"db-bytes");
        assert_eq!(std::fs::read(dest.join("ssh_keys").join("k.key")).unwrap(), b"key");
        // Source is untouched.
        assert_eq!(std::fs::read(install.path().join("data").join("nebulaterm.db")).unwrap(), b"db-bytes");
        assert_eq!(latest_local_storage_backup_in(backups.path()).as_deref(), Some(snapshot));
    }

    #[test]
    fn invalid_snapshot_is_not_written() {
        let install = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        backup_user_data_to(backups.path(), install.path(), "1.0.24", Some("not json")).unwrap();
        assert!(latest_local_storage_backup_in(backups.path()).is_none());
    }
}
