//! Finds the game's Steam launch options and puts the manager in front of the game there.
//! Steam rewrites localconfig.vdf from memory when it exits, so writes only happen while it is closed.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tauri_plugin_opener::OpenerExt;

use crate::launch_opts;
use crate::vdf;

const DEFAULT_APP_ID: u64 = 1144200;
const BACKUP_SUFFIX: &str = "rmm-backup";

/// Where an app's launch options live
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub config: PathBuf,
    pub account: u32,
}

fn options_path(app_id: &str) -> [&str; 7] {
    ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", app_id, "LaunchOptions"]
}

/// The Steam roots that exist, each once even when reached through a symlink
fn roots() -> Vec<PathBuf> {
    let mut seen = Vec::new();
    for root in crate::usage::steam_roots() {
        if let Ok(real) = root.canonicalize() {
            if !seen.contains(&real) {
                seen.push(real);
            }
        }
    }
    seen
}

/// Every library a Steam root knows, the root itself first
fn libraries(root: &Path) -> Vec<PathBuf> {
    let mut libs = vec![root.to_path_buf()];
    let Ok(text) = fs::read_to_string(root.join("steamapps").join("libraryfolders.vdf")) else { return libs };
    for (key, _) in vdf::entries(&text, &["libraryfolders"]).unwrap_or_default() {
        if let Ok(Some(path)) = vdf::get(&text, &["libraryfolders", &key, "path"]) {
            let path = PathBuf::from(path);
            if !libs.contains(&path) {
                libs.push(path);
            }
        }
    }
    libs
}

/// The most recent login in loginusers.vdf, for when the manifest names no account with a folder
fn recent_account(root: &Path) -> Option<u32> {
    let text = fs::read_to_string(root.join("config").join("loginusers.vdf")).ok()?;
    let users = vdf::entries(&text, &["users"]).ok()?;
    users
        .iter()
        .find(|(id, _)| vdf::get(&text, &["users", id, "MostRecent"]).ok().flatten().as_deref() == Some("1"))
        .and_then(|(id, _)| vdf::account_of(id))
}

/// The localconfig.vdf of the account that owns the installed game
pub fn find_target(app_id: u64) -> Result<Target, String> {
    let manifest_name = format!("appmanifest_{}.acf", app_id);
    for root in roots() {
        for lib in libraries(&root) {
            let Ok(manifest) = fs::read_to_string(lib.join("steamapps").join(&manifest_name)) else { continue };
            let owner = vdf::owner_account(&manifest).filter(|a| root.join("userdata").join(a.to_string()).is_dir());
            let account = owner.or_else(|| recent_account(&root)).ok_or("Could not tell which Steam account owns the game")?;
            let config = root.join("userdata").join(account.to_string()).join("config").join("localconfig.vdf");
            if !config.is_file() {
                return Err(format!("Steam has no settings file for account {} yet. Start the game from Steam once.", account));
            }
            return Ok(Target { config, account });
        }
    }
    Err("Could not find Ready or Not in any Steam library".to_string())
}

pub fn read_options(target: &Target, app_id: u64) -> Result<String, String> {
    let text = fs::read_to_string(&target.config).map_err(|e| format!("Could not read {}: {}", target.config.display(), e))?;
    Ok(vdf::get(&text, &options_path(&app_id.to_string()))?.unwrap_or_default())
}

/// Writes new launch options. Refused while Steam runs, since Steam would put back the old ones when it exits.
pub fn write_options(target: &Target, app_id: u64, options: &str) -> Result<(), String> {
    if steam_running() {
        return Err(STEAM_RUNNING.to_string());
    }
    write_file(&target.config, app_id, options)
}

// Backup, then a temp file renamed over, then a read back. A failed check puts the old text back.
fn write_file(path: &Path, app_id: u64, options: &str) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("Could not read {}: {}", path.display(), e))?;
    let app = app_id.to_string();
    let key = options_path(&app);
    let updated = vdf::set(&text, &key, options)?;
    let backup = path.with_extension(format!("vdf.{}", BACKUP_SUFFIX));
    fs::write(&backup, &text).map_err(|e| format!("Could not back up Steam's settings: {}", e))?;
    let temp = path.with_extension("vdf.rmm-tmp");
    fs::write(&temp, &updated).map_err(|e| format!("Could not write Steam's settings: {}", e))?;
    fs::rename(&temp, path).map_err(|e| {
        let _ = fs::remove_file(&temp);
        format!("Could not replace Steam's settings: {}", e)
    })?;
    let check = fs::read_to_string(path).ok().and_then(|t| vdf::get(&t, &key).ok().flatten());
    if check.as_deref() != Some(options) {
        let _ = fs::write(path, &text);
        return Err("Steam's settings did not keep the change, so the old file was put back".to_string());
    }
    Ok(())
}

pub const STEAM_RUNNING: &str = "Steam is running";

#[cfg(target_os = "linux")]
pub fn steam_running() -> bool {
    let Ok(procs) = fs::read_dir("/proc") else { return false };
    procs.flatten().any(|p| fs::read_to_string(p.path().join("comm")).is_ok_and(|c| c.trim() == "steam"))
}

#[cfg(windows)]
pub fn steam_running() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq steam.exe", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("steam.exe"))
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn steam_running() -> bool {
    false
}

/// The path Steam should start. Inside an AppImage the running exe is a temporary mount, so the AppImage file is used.
pub fn manager_path() -> Result<String, String> {
    if let Ok(appimage) = std::env::var("APPIMAGE") {
        return Ok(appimage);
    }
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).map_err(|e| format!("Could not find the manager's own path: {}", e))
}

#[derive(Serialize, Debug, Default)]
pub struct LaunchStatus {
    /// None when the game's Steam settings were found
    pub error: Option<String>,
    pub account: Option<u32>,
    pub options: String,
    pub enabled: bool,
    /// The wrapper starts a manager at another path, e.g. after an AppImage moved
    pub stale_path: bool,
    /// Another account on this machine has the wrapper, the game's owner does not
    pub other_account: Option<u32>,
    pub steam_running: bool,
}

fn app_id(app: &tauri::AppHandle) -> u64 {
    crate::config::load_config(app.clone()).ok().and_then(|c| c.game_app_id).unwrap_or(DEFAULT_APP_ID)
}

fn other_wrapped_account(target: &Target, app_id: u64) -> Option<u32> {
    let userdata = target.config.parent()?.parent()?.parent()?;
    fs::read_dir(userdata).ok()?.flatten().find_map(|dir| {
        let account: u32 = dir.file_name().to_str()?.parse().ok()?;
        if account == target.account {
            return None;
        }
        let other = Target { config: dir.path().join("config").join("localconfig.vdf"), account };
        let options = read_options(&other, app_id).ok()?;
        launch_opts::wrapper_path(&options).map(|_| account)
    })
}

fn status(app_id: u64) -> LaunchStatus {
    let running = steam_running();
    let target = match find_target(app_id) {
        Ok(t) => t,
        Err(e) => return LaunchStatus { error: Some(e), steam_running: running, ..Default::default() },
    };
    let options = match read_options(&target, app_id) {
        Ok(o) => o,
        Err(e) => return LaunchStatus { error: Some(e), account: Some(target.account), steam_running: running, ..Default::default() },
    };
    let wrapped = launch_opts::wrapper_path(&options).map(str::to_string);
    let me = manager_path().ok();
    LaunchStatus {
        error: None,
        account: Some(target.account),
        enabled: wrapped.is_some(),
        stale_path: wrapped.is_some() && wrapped != me,
        other_account: if wrapped.is_none() { other_wrapped_account(&target, app_id) } else { None },
        options,
        steam_running: running,
    }
}

#[tauri::command]
pub async fn steam_launch_status(app_handle: tauri::AppHandle) -> LaunchStatus {
    let id = app_id(&app_handle);
    tauri::async_runtime::spawn_blocking(move || status(id)).await.unwrap_or_default()
}

/// Turns the update check on game start on or off. Errors with STEAM_RUNNING while Steam is open.
#[tauri::command]
pub async fn set_launch_check(app_handle: tauri::AppHandle, on: bool) -> Result<LaunchStatus, String> {
    let id = app_id(&app_handle);
    tauri::async_runtime::spawn_blocking(move || {
        let target = find_target(id)?;
        let options = read_options(&target, id)?;
        let updated = if on { launch_opts::wrap(&options, &manager_path()?) } else { launch_opts::unwrap(&options) };
        if updated != options {
            write_options(&target, id, &updated)?;
        }
        Ok(status(id))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Asks Steam to exit and waits up to 30 seconds for it to close
#[tauri::command]
pub async fn close_steam(app_handle: tauri::AppHandle) -> Result<bool, String> {
    if !steam_running() {
        return Ok(true);
    }
    app_handle.opener().open_url("steam://exit", None::<&str>).map_err(|e| format!("Could not ask Steam to close: {}", e))?;
    tauri::async_runtime::spawn_blocking(|| {
        (0..60).any(|_| {
            std::thread::sleep(Duration::from_millis(500));
            !steam_running()
        })
    })
    .await
    .map_err(|e| e.to_string())
}

/// Starts Steam again through its URL handler, which also covers the Flatpak install
#[tauri::command]
pub fn start_steam(app_handle: tauri::AppHandle) -> Result<(), String> {
    app_handle.opener().open_url("steam://open/main", None::<&str>).map_err(|e| format!("Could not start Steam: {}", e))
}

/// Points an existing wrapper at this manager when it moved. Only while Steam is closed, and never from dev builds.
pub fn fix_moved_manager(app: &tauri::AppHandle) {
    if cfg!(debug_assertions) || steam_running() {
        return;
    }
    let id = app_id(app);
    let Ok(target) = find_target(id) else { return };
    let Ok(options) = read_options(&target, id) else { return };
    let Ok(me) = manager_path() else { return };
    if launch_opts::wrapper_path(&options).is_some_and(|p| p != me) {
        if let Err(e) = write_options(&target, id, &launch_opts::wrap(&options, &me)) {
            eprintln!("[STEAM] Could not update the launch options to the moved manager: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rmm-steam-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const CONFIG: &str = "\"UserLocalConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"apps\"\n\t\t\t\t{\n\t\t\t\t\t\"1144200\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"LaunchOptions\"\t\t\"-dx12\"\n\t\t\t\t\t}\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n";

    #[test]
    fn reads_the_options() {
        let dir = scratch("read");
        let target = Target { config: dir.join("localconfig.vdf"), account: 1 };
        fs::write(&target.config, CONFIG).unwrap();
        assert_eq!(read_options(&target, 1144200).unwrap(), "-dx12");
        assert_eq!(read_options(&target, 730).unwrap(), "");
    }

    #[test]
    fn writing_backs_up_and_reads_back() {
        let dir = scratch("write");
        let target = Target { config: dir.join("localconfig.vdf"), account: 1 };
        fs::write(&target.config, CONFIG).unwrap();
        write_file(&target.config, 1144200, "\"/x/ron-mod-manager\" --launch %command% -dx12").unwrap();
        assert_eq!(read_options(&target, 1144200).unwrap(), "\"/x/ron-mod-manager\" --launch %command% -dx12");
        assert_eq!(fs::read_to_string(dir.join("localconfig.vdf.rmm-backup")).unwrap(), CONFIG);
        assert!(!dir.join("localconfig.vdf.rmm-tmp").exists());
    }

    #[test]
    fn a_missing_settings_file_is_an_error() {
        let target = Target { config: scratch("missing").join("localconfig.vdf"), account: 1 };
        assert!(read_options(&target, 1144200).is_err());
    }
}
