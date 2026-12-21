use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use serde::{Serialize, Deserialize};
use tauri::{AppHandle, Emitter};
use crate::server::Progress;
use serde_json::Value;
use crate::packs::{ensure_editable, ensure_pack_editable, mark_dirty, mark_pack_dirty, link_prefix, read_manifest, write_manifest, PackManifest, resolve_for_delete, resolve_key, parse_key, KeyKind, PackRef};
use crate::subscribe::{OpGuard, OpKind};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AddonInfo {
    pub filename: String,
    pub enabled: bool,
    /// The Nexus file the addon came from, when known
    #[serde(default)]
    pub file: Option<crate::api::NexusFile>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ModInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub nexus_mod_id: Option<u32>,
    pub author: String,
    pub thumbnail_url: Option<String>,
    pub enabled: bool,
    pub addons: Vec<AddonInfo>,
    pub pack: Option<PackRef>,
    /// The Nexus file the mod was installed from, when known
    pub installed_file: Option<crate::api::NexusFile>,
    /// Files that are not paks, which only reach the game through deploy rules
    #[serde(default)]
    pub loose_count: usize,
    #[serde(default)]
    pub deploy: Vec<crate::loose::DeployRule>,
    /// Paks, with their ucas and utoc, that go into Paks
    #[serde(default)]
    pub pak_count: usize,
    /// Turned off at startup because a game update or file check changed its game files
    #[serde(default)]
    pub turned_off_by_game: bool,
}

const STAGING_PREFIXES: [&str; 3] = [".import-", ".fork-", ".deleting-"];

/// Holds a folder per pack of downloads kept for a retry after a failed add or update
pub(crate) const DOWNLOAD_CACHE: &str = ".download-cache";
const CACHE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

fn plain_dirs(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).into_iter().flatten().filter_map(Result::ok).filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
}

/// Staging folders a closed or crashed app left behind, and download caches no retry used for a week.
/// List them at startup, before any op.
pub(crate) fn leftover_staging(mods_dir: &Path) -> Vec<PathBuf> {
    let staging = plain_dirs(mods_dir).filter(|e| STAGING_PREFIXES.iter().any(|p| e.file_name().to_string_lossy().starts_with(p)));
    let stale = plain_dirs(&mods_dir.join(DOWNLOAD_CACHE))
        .filter(|e| e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > CACHE_MAX_AGE)));
    staging.chain(stale).map(|e| e.path()).collect()
}

pub(crate) fn remove_staging(paths: &[PathBuf]) {
    for path in paths {
        if let Err(e) = fs::remove_dir_all(path) {
            eprintln!("[VFS] Could not remove leftover staging folder {}: {}", path.display(), e);
        }
    }
}

#[cfg(test)]
fn sweep_staging(mods_dir: &Path) {
    remove_staging(&leftover_staging(mods_dir));
}

pub fn get_mods_dir(app_handle: &AppHandle) -> Result<PathBuf, String> {
    let config = crate::config::load_config(app_handle.clone()).unwrap_or_default();
    
    let mut base_dir = if let Some(path_str) = config.mod_storage_path {
        PathBuf::from(path_str)
    } else {
        crate::config::app_dir(app_handle)?.join("mods")
    };
    
    base_dir.push("ReadyOrNot");
    
    if !base_dir.exists() {
        fs::create_dir_all(&base_dir).map_err(|e| e.to_string())?;
    }
    
    Ok(base_dir)
}

fn read_mod(dir: &Path, key: String, pack: Option<PackRef>) -> ModInfo {
    let metadata_path = dir.join("metadata.json");
    
    let folder = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut info = ModInfo {
        id: key.clone(),
        name: folder.clone(),
        description: "No metadata found.".to_string(),
        version: String::new(),
        latest_version: None,
        update_available: false,
        nexus_mod_id: folder.parse::<u32>().ok(),
        author: "Unknown".to_string(),
        thumbnail_url: None,
        enabled: false,
        addons: Vec::new(),
        pack,
        installed_file: None,
        loose_count: crate::loose::loose_files(dir).len(),
        deploy: Vec::new(),
        pak_count: collect_deployables(dir).len(),
        turned_off_by_game: false,
    };

    if let Ok(content) = fs::read_to_string(&metadata_path) {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(name) = parsed.get("name").and_then(|n| n.as_str()) {
                info.name = name.to_string();
            }
            if let Some(desc) = parsed.get("summary").or_else(|| parsed.get("description")).and_then(|d| d.as_str()) {
                info.description = desc.to_string();
            }
            if let Some(author) = parsed.get("author").and_then(|a| a.as_str()) {
                info.author = author.to_string();
            }
            if let Some(version) = parsed.get("version")
                .or_else(|| parsed.get("version"))
                .and_then(|v| v.as_str()) {
                info.version = version.to_string();
            }
            if let Some(update_available) = parsed.get("update_available").and_then(|v| v.as_bool()) {
                info.update_available = update_available;
            }
            if let Some(mod_id) = parsed.get("mod_id").and_then(|v| v.as_u64()) {
                info.nexus_mod_id = Some(mod_id as u32);
            }
            
            let thumb_path = dir.join("thumbnail.jpg");
            if let Ok(bytes) = std::fs::read(&thumb_path) {
                use base64::prelude::*;
                let b64 = BASE64_STANDARD.encode(&bytes);
                info.thumbnail_url = Some(format!("data:image/jpeg;base64,{}", b64));
            } else if let Some(pic) = parsed.get("picture_url").and_then(|p| p.as_str()) {
                info.thumbnail_url = Some(pic.to_string());
            }

            if let Some(enabled) = parsed.get("enabled").and_then(|e| e.as_bool()) {
                info.enabled = enabled;
            }
            info.installed_file = parsed.get("installed_file").and_then(|f| serde_json::from_value(f.clone()).ok());
            info.deploy = parsed.get("deploy").and_then(|d| serde_json::from_value(d.clone()).ok()).unwrap_or_default();
        }
    }
    
    let addons_dir = dir.join("addons");
    if addons_dir.exists() && addons_dir.is_dir() {
        if let Ok(addon_entries) = fs::read_dir(&addons_dir) {
            for addon_entry in addon_entries.filter_map(Result::ok) {
                let ap = addon_entry.path();
                if ap.is_file() {
                    let ext = ap.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
                    if ext == "pak" {
                        let filename = ap.file_name().unwrap().to_string_lossy().to_string();
                        let entry = fs::read_to_string(&metadata_path).ok()
                            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
                            .and_then(|parsed| parsed.get("addons")?.get(&filename).cloned());
                        let enabled = entry.as_ref().and_then(|a| a.get("enabled")).and_then(|e| e.as_bool()).unwrap_or(false);
                        let file = entry.as_ref().and_then(|a| a.get("file")).and_then(|f| serde_json::from_value(f.clone()).ok());
                        info.addons.push(AddonInfo { filename, enabled, file });
                    }
                }
            }
        }
    }

    info
}

pub(crate) fn scan_dir(mods_dir: &Path) -> Vec<ModInfo> {
    let mut mods = Vec::new();
    let Ok(entries) = fs::read_dir(mods_dir) else {
        return mods;
    };

    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !path.is_dir() || name.starts_with('.') {
            continue;
        }

        if let Some(manifest) = read_manifest(&path) {
            let pack = PackRef { pack_id: name.clone(), name: manifest.name, version: manifest.version };
            let Ok(children) = fs::read_dir(&path) else {
                continue;
            };
            for child in children.filter_map(Result::ok) {
                let child_path = child.path();
                let child_name = child.file_name().to_string_lossy().to_string();
                if child_path.is_dir() && !child_name.starts_with('.') {
                    mods.push(read_mod(&child_path, format!("{}/{}", name, child_name), Some(pack.clone())));
                }
            }
        } else {
            mods.push(read_mod(&path, name, None));
        }
    }

    let turned_off = crate::loose::turned_off_by_game(mods_dir);
    for m in mods.iter_mut() {
        m.turned_off_by_game = !m.enabled && turned_off.contains(&m.id);
    }
    mods
}

#[tauri::command]
pub async fn scan_local_mods(app_handle: tauri::AppHandle) -> Result<Vec<ModInfo>, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    Ok(scan_dir(&mods_dir))
}

// Nexus's version is the latest one, so `version` keeps what is installed
fn merge_update_check(existing: &Value, fresh: Value, mod_id: u32) -> Value {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let latest = text(fresh.get("version"));
    let installed = text(existing.get("installed_version"))
        .or_else(|| text(existing.get("version")))
        .or_else(|| latest.clone());
    let mut merged = fresh;
    if let Some(obj) = merged.as_object_mut() {
        for key in ["enabled", "addons", "installed_file"] {
            if let Some(value) = existing.get(key) {
                obj.insert(key.to_string(), value.clone());
            }
        }
        if let Some(installed) = &installed {
            obj.insert("version".to_string(), Value::String(installed.clone()));
            obj.insert("installed_version".to_string(), Value::String(installed.clone()));
        }
        if let Some(latest) = &latest {
            obj.insert("latest_version".to_string(), Value::String(latest.clone()));
        }
        let update_available = matches!((&installed, &latest), (Some(i), Some(l)) if i != l);
        obj.insert("update_available".to_string(), Value::Bool(update_available));
        obj.insert("mod_id".to_string(), Value::Number(serde_json::Number::from(mod_id)));
    }
    merged
}

#[tauri::command]
pub async fn refresh_installed_mod_updates(app_handle: tauri::AppHandle) -> Result<usize, String> {
    let Some(_api_key) = crate::config::get_api_key()? else {
        return Ok(0);
    };

    let config = crate::config::load_config(app_handle.clone())?;
    let game_domain = config.game_domain.unwrap_or_else(|| "readyornot".to_string());
    let mods_dir = get_mods_dir(&app_handle)?;
    let mut updated_count = 0usize;

    let Ok(entries) = fs::read_dir(mods_dir) else {
        return Ok(0);
    };

    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let mod_id_str = entry.file_name().to_string_lossy().to_string();
        let Ok(mod_id) = mod_id_str.parse::<u32>() else {
            continue;
        };

        let fresh = match crate::api::fetch_mod_metadata(game_domain.clone(), mod_id).await {
            Ok(meta) => meta,
            Err(e) => {
                println!("[UPDATE-CHECK] Failed for mod {}: {}", mod_id, e);
                continue;
            }
        };

        let metadata_path = path.join("metadata.json");
        let existing = fs::read_to_string(&metadata_path)
            .ok()
            .and_then(|c| serde_json::from_str::<Value>(&c).ok())
            .unwrap_or(Value::Object(serde_json::Map::new()));

        let merged = merge_update_check(&existing, fresh, mod_id);

        if let Ok(json_str) = serde_json::to_string_pretty(&merged) {
            if fs::write(&metadata_path, json_str).is_ok() {
                updated_count += 1;
            }
        }

        if let Some(pic_url) = merged.get("picture_url").and_then(|p| p.as_str()) {
            if let Ok(resp) = reqwest::get(pic_url).await {
                if let Ok(bytes) = resp.bytes().await {
                    fs::write(path.join("thumbnail.jpg"), bytes).ok();
                }
            }
        }
    }

    Ok(updated_count)
}

fn extract_rar(archive: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("Failed to create directory: {}", e))?;
    let mut open = unrar::Archive::new(archive)
        .open_for_processing()
        .map_err(|e| format!("Failed to open RAR: {}", e))?;
    while let Some(header) = open.read_header().map_err(|e| format!("Failed to read RAR: {}", e))? {
        open = if header.entry().is_file() {
            header.extract_with_base(dest)
        } else {
            header.skip()
        }
        .map_err(|e| format!("Failed to extract RAR: {}", e))?;
    }
    Ok(())
}

fn extract_7z(archive: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("Failed to create directory: {}", e))?;
    sevenz_rust2::decompress_file(archive, dest).map_err(|e| format!("Failed to extract 7z: {}", e))
}

#[derive(Debug, PartialEq)]
enum ArchiveKind {
    Zip,
    Rar,
    SevenZip,
}

// By content, since Nexus downloads are saved as .zip whatever their real format
fn archive_kind(path: &Path) -> Result<ArchiveKind, String> {
    let mut magic = [0u8; 6];
    let mut file = fs::File::open(path).map_err(|e| format!("Failed to open archive: {}", e))?;
    let read = std::io::Read::read(&mut file, &mut magic).map_err(|e| format!("Failed to read archive: {}", e))?;
    Ok(match &magic[..read] {
        m if m.starts_with(b"Rar!\x1a\x07") => ArchiveKind::Rar,
        m if m.starts_with(b"7z\xbc\xaf\x27\x1c") => ArchiveKind::SevenZip,
        _ => ArchiveKind::Zip,
    })
}

fn extract_zip(path: &Path, dest: &Path) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("Failed to open archive: {}", e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Invalid zip archive: {}", e))?;
    
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
        let outpath = match file.enclosed_name() {
            Some(path) => dest.join(path),
            None => continue,
        };
        
        if file.is_dir() {
            std::fs::create_dir_all(&outpath).ok();
        } else {
            if let Some(p) = outpath.parent() {
                std::fs::create_dir_all(p).ok();
            }
            let mut outfile = std::fs::File::create(&outpath).map_err(|_| "Failed to create extracted file")?;
            std::io::copy(&mut file, &mut outfile).map_err(|_| "Failed to write extracted file")?;
        }
    }
    Ok(())
}

// Extracts a .pak, .rar, .7z or .zip into dest
fn extract_mod_archive(path: &Path, dest: &Path) -> Result<(), String> {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    if extension == "pak" {
        let file_name = path.file_name().ok_or("Invalid file name")?;
        std::fs::copy(path, dest.join(file_name)).map_err(|e| format!("Failed to copy .pak file: {}", e))?;
        return Ok(());
    }
    match archive_kind(path)? {
        ArchiveKind::Rar => extract_rar(path, dest),
        ArchiveKind::SevenZip => extract_7z(path, dest),
        ArchiveKind::Zip => extract_zip(path, dest),
    }
}

// Extracts into staging and swaps the result in, so a bad archive leaves the installed copy as it was
/// Install progress for the install dialog, sent while voice lines convert
#[derive(Serialize, Clone)]
struct InstallProgress {
    stage: &'static str,
    done: usize,
    total: usize,
}

fn replace_from_archive(
    mods_dir: &Path,
    paks_dir: Option<&Path>,
    mod_id: &str,
    target_dir: &Path,
    archive: &Path,
    was_enabled: bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<(), String> {
    let staging = mods_dir.join(format!(".import-{}", uuid::Uuid::new_v4()));
    let staged = staging.join("new");
    let extracted = fs::create_dir_all(&staged)
        .map_err(|e| format!("Failed to create staging folder: {}", e))
        .and_then(|_| extract_mod_archive(archive, &staged));
    if let Err(e) = extracted {
        return Err(abandon_staging(&staging, e));
    }
    // A .wav that will not convert stays, the rest of the mod still installs
    for failed in crate::loose::convert_wavs(&staged, progress) {
        eprintln!("[VFS] {} keeps {} as .wav, the game will not play it", mod_id, failed);
    }
    if let Some(paks_dir) = paks_dir {
        if let Err(e) = unlink_mod(mods_dir, paks_dir, mod_id) {
            return Err(abandon_staging(&staging, e));
        }
    }
    let aside = staging.join("old");
    let swapped = if target_dir.exists() {
        fs::rename(target_dir, &aside).map_err(|e| format!("Failed to move the old copy of {} aside: {}", mod_id, e))
    } else {
        Ok(())
    }
    .and_then(|_| {
        fs::rename(&staged, target_dir).map_err(|e| {
            let err = format!("Failed to install {}: {}", mod_id, e);
            match aside.exists().then(|| fs::rename(&aside, target_dir)) {
                Some(Err(back)) => format!("{}. The old copy is kept in {}: {}", err, aside.display(), back),
                _ => err,
            }
        })
    });
    if let Err(e) = swapped {
        if aside.exists() {
            return Err(e);
        }
        if was_enabled {
            if let Some(paks_dir) = paks_dir {
                if let Err(relink) = enable_key(mods_dir, paks_dir, mod_id) {
                    eprintln!("[VFS] Could not re-enable {} after a failed install: {}", mod_id, relink);
                }
            }
        }
        return Err(abandon_staging(&staging, e));
    }
    if let Err(e) = fs::remove_dir_all(&staging) {
        eprintln!("[VFS] Could not remove {}: {}", staging.display(), e);
    }
    Ok(())
}

#[tauri::command]
pub async fn install_mod_archive(app_handle: tauri::AppHandle, archive_path: String, mod_id: String, file_id: Option<u64>) -> Result<(), String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    if !matches!(parse_key(&mod_id)?, KeyKind::Loose(_)) {
        return Err(format!("Archives can only be installed to a loose mod, not {}", mod_id));
    }
    let target_dir = resolve_key(&mods_dir, &mod_id)?;
    let paks_dir = get_paks_dir(&app_handle).ok();

    let was_enabled = fs::read_to_string(target_dir.join("metadata.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<Value>(&c).ok())
        .and_then(|v| v.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    let (m, p, k, t, a) = (mods_dir.clone(), paks_dir.clone(), mod_id.clone(), target_dir.clone(), PathBuf::from(&archive_path));
    let handle = app_handle.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut throttle = crate::publish::Throttle::new();
        replace_from_archive(&m, p.as_deref(), &k, &t, &a, was_enabled, &mut |done, total| {
            if done == total || throttle.ready() {
                let _ = handle.emit("install-progress", InstallProgress { stage: "converting", done, total });
            }
        })
    })
        .await
        .map_err(|e| e.to_string())??;

    if let Ok(mod_id_num) = mod_id.parse::<u32>() {
        if let Ok(metadata) = crate::api::fetch_mod_metadata("readyornot".to_string(), mod_id_num).await {
            let meta_path = target_dir.join("metadata.json");
            if let Ok(json_str) = serde_json::to_string_pretty(&metadata) {
                std::fs::write(&meta_path, json_str).ok();
            }
            
            if let Some(pic_url) = metadata.get("picture_url").and_then(|p| p.as_str()) {
                if let Ok(resp) = reqwest::get(pic_url).await {
                    if let Ok(bytes) = resp.bytes().await {
                        std::fs::write(target_dir.join("thumbnail.jpg"), bytes).ok();
                    }
                }
            }
        }

        // Best effort: an install still succeeds when Nexus cannot say which file this was
        let archive_name = Path::new(&archive_path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let files = crate::api::fetch_mod_files("readyornot", mod_id_num).await.unwrap_or_default();
        let file = match file_id {
            Some(id) => files.iter().find(|f| f.file_id == id),
            None => crate::api::match_file(&archive_name, &files),
        };
        set_installed_file(&target_dir, file);
    }

    set_enabled_flag(&target_dir, was_enabled);
    if was_enabled {
        if let Some(paks_dir) = &paks_dir {
            enable_key(&mods_dir, paks_dir, &mod_id)?;
        }
    }
    
    Ok(())
}

/// How a mod file is put in the game
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    Symlink,
    // Only Windows falls back to these
    #[cfg_attr(unix, allow(dead_code))]
    HardLink,
    #[cfg_attr(unix, allow(dead_code))]
    Copy,
}

#[cfg(unix)]
fn link_file(src: &Path, dst: &Path) -> std::io::Result<LinkKind> {
    std::os::unix::fs::symlink(src, dst).map(|_| LinkKind::Symlink)
}

// A symlink needs Developer Mode or admin rights. A hard link needs both on one drive. A copy always works.
#[cfg(windows)]
fn link_file(src: &Path, dst: &Path) -> std::io::Result<LinkKind> {
    std::os::windows::fs::symlink_file(src, dst)
        .map(|_| LinkKind::Symlink)
        .or_else(|_| std::fs::hard_link(src, dst).map(|_| LinkKind::HardLink))
        .or_else(|_| std::fs::copy(src, dst).map(|_| LinkKind::Copy))
}

pub(crate) fn create_link(src: &Path, dst: &Path) -> std::io::Result<()> {
    link_file(src, dst).map(|_| ())
}

/// The kind of link turning a mod on makes, found by making one into Paks and removing it
pub(crate) fn probe_link_kind(mods_dir: &Path, paks_dir: &Path) -> Result<LinkKind, String> {
    let src = mods_dir.join(".link-probe");
    let dst = paks_dir.join(".rmm-link-probe");
    fs::write(&src, b"probe").map_err(|e| format!("Could not write to the mods folder: {}", e))?;
    let _ = fs::remove_file(&dst);
    let kind = link_file(&src, &dst).map_err(|e| format!("Could not link into Paks: {}", e));
    let _ = fs::remove_file(&dst);
    let _ = fs::remove_file(&src);
    kind
}

/// The drive a path is on, such as "C:". None where paths have no drive.
pub(crate) fn drive_of(path: &Path) -> Option<String> {
    match path.components().next()? {
        std::path::Component::Prefix(p) => Some(p.as_os_str().to_string_lossy().to_uppercase()),
        _ => None,
    }
}

/// Free and total bytes on the drive that holds path
#[cfg(windows)]
pub(crate) fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let (mut free, mut total) = (0u64, 0u64);
    // SAFETY: wide ends in a null and the out pointers live through the call
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) };
    (ok != 0).then_some((free, total))
}

// Only Windows ever copies, so only it needs the space
#[cfg(unix)]
pub(crate) fn disk_space(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// Which file on disk a plain file is, and how many names it has. None for symlinks and folders.
pub(crate) struct FileId {
    pub id: (u64, u64),
    pub links: u64,
}

#[cfg(windows)]
pub(crate) fn file_id(path: &Path) -> Option<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    // SAFETY: the struct is plain data, and the handle stays open through the call
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    (ok != 0).then_some(FileId { id: (info.dwVolumeSerialNumber as u64, index), links: info.nNumberOfLinks as u64 })
}

#[cfg(unix)]
pub(crate) fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata().ok().filter(|m| m.is_file())?;
    Some(FileId { id: (m.dev(), m.ino()), links: m.nlink() })
}

/// A plain file with no other name on disk, so it takes space of its own
fn is_copy(path: &Path) -> bool {
    file_id(path).is_some_and(|f| f.links == 1)
}

#[derive(Serialize, Debug)]
pub struct LinkInfo {
    pub kind: LinkKind,
    pub mods_drive: Option<String>,
    pub game_drive: Option<String>,
    // Only filled when turning a mod on copies it, to say whether the mods fit on the game drive
    pub game_free: Option<u64>,
    pub game_total: Option<u64>,
    pub mods_size: Option<u64>,
}

// The last probe, for the folders it was made with
static LINK_PROBE: std::sync::Mutex<Option<(PathBuf, PathBuf, LinkKind)>> = std::sync::Mutex::new(None);

/// How turning a mod on puts it in the game, probed once per mods and Paks folder pair unless recheck
#[tauri::command]
pub async fn mods_link_kind(app_handle: AppHandle, recheck: Option<bool>) -> Result<LinkInfo, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    let paks_dir = get_paks_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || {
        if recheck == Some(true) {
            *LINK_PROBE.lock().unwrap() = None;
        }
        let cached = LINK_PROBE.lock().unwrap().as_ref().filter(|(m, p, _)| *m == mods_dir && *p == paks_dir).map(|(_, _, k)| *k);
        let kind = match cached {
            Some(k) => k,
            None => {
                let k = probe_link_kind(&mods_dir, &paks_dir)?;
                *LINK_PROBE.lock().unwrap() = Some((mods_dir.clone(), paks_dir.clone(), k));
                k
            }
        };
        let space = if kind == LinkKind::Copy { disk_space(&paks_dir) } else { None };
        Ok(LinkInfo {
            kind,
            mods_drive: drive_of(&mods_dir),
            game_drive: drive_of(&paks_dir),
            game_free: space.map(|s| s.0),
            game_total: space.map(|s| s.1),
            mods_size: space.map(|_| pack_size(&mods_dir)),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// Links src beside dst and renames it over dst, so the game never sees dst missing.
// False when the new link would only be another copy.
fn relink_file(src: &Path, dst: &Path) -> Result<bool, String> {
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(".rmm-relink");
    let tmp = dst.with_file_name(name);
    let _ = fs::remove_file(&tmp);
    let kind = link_file(src, &tmp).map_err(|e| format!("Could not link {}: {}", dst.display(), e))?;
    if kind == LinkKind::Copy {
        let _ = fs::remove_file(&tmp);
        return Ok(false);
    }
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        if e.kind() == std::io::ErrorKind::PermissionDenied || (cfg!(windows) && e.raw_os_error() == Some(32)) {
            "Close Ready or Not and try again".to_string()
        } else {
            format!("Could not replace {}: {}", dst.display(), e)
        }
    })?;
    Ok(true)
}

/// Turns the game's copies of enabled mods' files into links, once links work. Stops at the first file
/// that would still be a copy. Returns how many files were relinked.
pub(crate) fn relink_enabled(mods_dir: &Path, paks_dir: &Path) -> Result<usize, String> {
    if crate::subscribe::any_op_running(mods_dir) {
        return Err("A pack is busy, try again when it finishes".to_string());
    }
    let mut relinked = 0;
    for m in scan_dir(mods_dir).into_iter().filter(|m| m.enabled) {
        let Ok(mod_dir) = resolve_key(mods_dir, &m.id) else { continue };
        let paks = planned_links(&mod_dir, paks_dir, &m.id).into_iter().map(|(src, dst, _)| (src, dst));
        let loose = crate::loose::placed_pairs(mods_dir, paks_dir, &m.id, &mod_dir);
        for (src, dst) in paks.chain(loose) {
            if !is_copy(&dst) {
                continue;
            }
            if !relink_file(&src, &dst)? {
                return Ok(relinked);
            }
            relinked += 1;
        }
    }
    Ok(relinked)
}

#[derive(Serialize, Debug)]
pub struct Relinked {
    pub files: usize,
    /// Bytes the game drive gained, where the drive's space can be read
    pub freed: Option<u64>,
}

#[tauri::command]
pub async fn relink_mods(app_handle: AppHandle) -> Result<Relinked, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    let paks_dir = get_paks_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || {
        let before = disk_space(&paks_dir);
        let files = relink_enabled(&mods_dir, &paks_dir)?;
        let freed = before.zip(disk_space(&paks_dir)).map(|(b, a)| a.0.saturating_sub(b.0));
        Ok(Relinked { files, freed })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Opens the Windows Settings page with the Developer Mode switch
#[tauri::command]
pub fn open_developer_settings() -> Result<(), String> {
    tauri_plugin_opener::open_url("ms-settings:developers", None::<&str>).map_err(|e| e.to_string())
}

pub(crate) fn is_deployable(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    matches!(ext.as_str(), "pak" | "ucas" | "utoc")
}

fn collect_deployables(mod_dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.is_dir() {
                    if path.file_name().and_then(|n| n.to_str()) != Some("addons") {
                        walk(&path, out);
                    }
                } else if path.is_file() && is_deployable(&path) {
                    out.push(path);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(mod_dir, &mut out);
    out.sort();
    out
}

fn addon_files(addons_dir: &Path, pak_filename: &str) -> Vec<PathBuf> {
    let pak = addons_dir.join(pak_filename);
    let mut out = vec![pak.clone()];
    if let Ok(entries) = std::fs::read_dir(addons_dir) {
        for p in entries.filter_map(Result::ok).map(|e| e.path()) {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            if p.is_file() && p != pak && (ext == "ucas" || ext == "utoc") && p.file_stem() == pak.file_stem() {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn entry_present(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Removes the key's pak links and the loose game files it placed. Returns how many were removed.
pub(crate) fn unlink_mod(mods_dir: &Path, paks_dir: &Path, key: &str) -> Result<usize, String> {
    let loose = crate::loose::undeploy(mods_dir, key)?;
    unlink_paks(paks_dir, key).map(|paks| paks + loose)
}

fn unlink_paks(paks_dir: &Path, key: &str) -> Result<usize, String> {
    let prefix = link_prefix(key);
    let entries = match fs::read_dir(paks_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("Failed to read Paks directory: {}", e)),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read Paks directory: {}", e))?;
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            fs::remove_file(entry.path()).map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied || (cfg!(windows) && e.raw_os_error() == Some(32)) {
                    "Close Ready or Not and try again".to_string()
                } else {
                    format!("Failed to remove injected mod: {}", e)
                }
            })?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Removes Paks symlinks into the mods folder whose mod file is gone. Hard links and copies on Windows
/// cannot dangle, so they are left alone.
pub(crate) fn sweep_orphans(paks_dir: &Path, mods_dir: &Path) -> usize {
    if !mods_dir.exists() {
        return 0;
    }
    let loose = crate::loose::sweep(mods_dir);
    let Ok(entries) = fs::read_dir(paks_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let is_link = path.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false);
        if !is_link {
            continue;
        }
        if let Ok(target) = fs::read_link(&path) {
            if target.starts_with(mods_dir) && !target.exists() && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed + loose
}

/// Sets the file by hand for a mod installed before files were recorded. A pack with the mod then has a change to publish.
fn record_mod_file(mods_dir: &Path, key: &str, file: &crate::api::NexusFile) -> Result<(), String> {
    ensure_editable(mods_dir, key)?;
    set_installed_file(&resolve_key(mods_dir, key)?, Some(file));
    mark_dirty(mods_dir, key);
    Ok(())
}

#[tauri::command]
pub async fn set_mod_file(app_handle: tauri::AppHandle, key: String, file_id: u64) -> Result<(), String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    ensure_editable(&mods_dir, &key)?;
    let file = listed_file(&mods_dir, &key, file_id).await?;
    record_mod_file(&mods_dir, &key, &file)
}

async fn listed_file(mods_dir: &Path, key: &str, file_id: u64) -> Result<crate::api::NexusFile, String> {
    let nexus_id = scan_dir(mods_dir).into_iter().find(|m| m.id == key).and_then(|m| m.nexus_mod_id)
        .ok_or("This mod has no Nexus id")?;
    let files = crate::api::fetch_mod_files("readyornot", nexus_id).await?;
    files.into_iter().find(|f| f.file_id == file_id).ok_or_else(|| "That file is no longer listed on Nexus".to_string())
}

/// Changes one addon's entry in metadata.json and keeps the rest of it. Errors when there is no readable metadata.json.
fn edit_addon_entry(mod_dir: &Path, filename: &str, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Result<(), String> {
    let path = mod_dir.join("metadata.json");
    let mut root: Value = fs::read_to_string(&path).ok().and_then(|c| serde_json::from_str(&c).ok())
        .ok_or_else(|| format!("Could not read {}", path.display()))?;
    let obj = root.as_object_mut().ok_or("metadata.json is not an object")?;
    let addons = obj.entry("addons").or_insert_with(|| serde_json::json!({}));
    if !addons.is_object() {
        *addons = serde_json::json!({});
    }
    let entry = addons.as_object_mut().unwrap().entry(filename.to_string()).or_insert_with(|| serde_json::json!({}));
    if !entry.is_object() {
        *entry = serde_json::json!({});
    }
    edit(entry.as_object_mut().unwrap());
    let text = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    fs::write(&path, text).map_err(|e| format!("Could not write {}: {}", path.display(), e))
}

/// Sets the file by hand for an addon added before files were recorded
fn record_addon_file(mods_dir: &Path, key: &str, filename: &str, file: &crate::api::NexusFile) -> Result<(), String> {
    ensure_editable(mods_dir, key)?;
    let mod_dir = resolve_key(mods_dir, key)?;
    if filename.contains(['/', '\\']) || !mod_dir.join("addons").join(filename).is_file() {
        return Err(format!("Addon file not found: {}", filename));
    }
    let value = serde_json::to_value(file).map_err(|e| e.to_string())?;
    edit_addon_entry(&mod_dir, filename, |e| { e.insert("file".to_string(), value); })?;
    mark_dirty(mods_dir, key);
    Ok(())
}

#[tauri::command]
pub async fn set_addon_file(app_handle: tauri::AppHandle, key: String, filename: String, file_id: u64) -> Result<(), String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    ensure_editable(&mods_dir, &key)?;
    let file = listed_file(&mods_dir, &key, file_id).await?;
    record_addon_file(&mods_dir, &key, &filename, &file)
}

/// A mod or addon with no file recorded that would be looked up
fn files_unknown(m: &ModInfo) -> bool {
    m.installed_file.is_none() || m.addons.iter().any(|a| a.file.is_none())
}

/// Records the files of a mod and its addons where sole_main_file and only_current_file are sure of them.
/// Returns how many were recorded, none while the pack is busy.
fn auto_record_file(mods_dir: &Path, m: &ModInfo, files: &[crate::api::NexusFile]) -> usize {
    let main = crate::api::sole_main_file(files, &m.version);
    // An addon only follows the main file the mod is known to be on
    let for_addons = crate::api::only_current_file(files, &m.version)
        .filter(|f| m.installed_file.as_ref().is_none_or(|known| known.file_id == f.file_id));
    if main.is_none() && for_addons.is_none() {
        return 0;
    }
    let _op = match crate::packs::parse_key(&m.id) {
        Ok(crate::packs::KeyKind::Pack { pack_id, .. }) => match OpGuard::begin(&mods_dir.join(pack_id), OpKind::Local) {
            Some(op) => Some(op),
            None => return 0,
        },
        _ => None,
    };
    let mut set = 0;
    if let (None, Some(file)) = (&m.installed_file, main) {
        set += record_mod_file(mods_dir, &m.id, file).is_ok() as usize;
    }
    if let Some(file) = for_addons {
        for addon in m.addons.iter().filter(|a| a.file.is_none()) {
            set += record_addon_file(mods_dir, &m.id, &addon.filename, file).is_ok() as usize;
        }
    }
    set
}

// Mods already looked up this session, so each refresh does not ask Nexus about them again
static FILE_LOOKUPS: std::sync::Mutex<Option<std::collections::BTreeSet<(PathBuf, String)>>> = std::sync::Mutex::new(None);
static FILLING_FILES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets the file of every editable mod with none recorded when there is only one it can be. Returns how many were set.
#[tauri::command]
pub async fn fill_unknown_mod_files(app_handle: tauri::AppHandle) -> Result<usize, String> {
    use std::sync::atomic::Ordering;
    if crate::config::get_api_key()?.is_none() || FILLING_FILES.swap(true, Ordering::SeqCst) {
        return Ok(0);
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            FILLING_FILES.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _done = Done;
    let mods_dir = get_mods_dir(&app_handle)?;
    let mut set = 0;
    for m in scan_dir(&mods_dir) {
        let Some(nexus_id) = m.nexus_mod_id else { continue };
        if !files_unknown(&m) || m.version.is_empty() || ensure_editable(&mods_dir, &m.id).is_err() {
            continue;
        }
        let first_look = FILE_LOOKUPS.lock().unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(Default::default)
            .insert((mods_dir.clone(), m.id.clone()));
        if !first_look {
            continue;
        }
        match crate::api::fetch_mod_files("readyornot", nexus_id).await {
            Ok(files) => set += auto_record_file(&mods_dir, &m, &files),
            Err(e) => println!("[FILES] Could not list files for {}: {}", m.id, e),
        }
    }
    Ok(set)
}

/// Records which Nexus file the mod's files came from, or forgets it when that is not known
fn set_installed_file(mod_dir: &Path, file: Option<&crate::api::NexusFile>) {
    let metadata_path = mod_dir.join("metadata.json");
    let mut parsed = fs::read_to_string(&metadata_path)
        .ok()
        .and_then(|c| serde_json::from_str::<Value>(&c).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = parsed.as_object_mut() {
        match file.and_then(|f| serde_json::to_value(f).ok()) {
            Some(value) => obj.insert("installed_file".to_string(), value),
            None => obj.remove("installed_file"),
        };
    }
    if let Ok(json_str) = serde_json::to_string_pretty(&parsed) {
        fs::write(&metadata_path, json_str).ok();
    }
}

pub(crate) fn set_enabled_flag(mod_dir: &Path, enabled: bool) {
    let metadata_path = mod_dir.join("metadata.json");
    let mut parsed = fs::read_to_string(&metadata_path)
        .ok()
        .and_then(|c| serde_json::from_str::<Value>(&c).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert("enabled".to_string(), Value::Bool(enabled));
    }
    if let Ok(json_str) = serde_json::to_string_pretty(&parsed) {
        fs::write(&metadata_path, json_str).ok();
    }
}

pub(crate) fn enable_key(mods_dir: &Path, paks_dir: &Path, key: &str) -> Result<(), String> {
    parse_key(key)?;
    let mod_dir = resolve_key(mods_dir, key)?;

    let nexus_id = scan_dir(mods_dir).into_iter().find(|m| m.id == key).and_then(|m| m.nexus_mod_id);
    if let Some(nexus_id) = nexus_id {
        for other in scan_dir(mods_dir) {
            if other.id != key && other.nexus_mod_id == Some(nexus_id) && parse_key(&other.id).is_ok() {
                unlink_mod(mods_dir, paks_dir, &other.id)?;
                set_enabled_flag(&resolve_key(mods_dir, &other.id)?, false);
            }
        }
    }

    unlink_mod(mods_dir, paks_dir, key)?;
    fs::create_dir_all(paks_dir).map_err(|e| format!("Failed to create Paks directory: {}", e))?;

    let result = link_mod_files(&mod_dir, paks_dir, key)
        .and_then(|_| crate::loose::deploy(mods_dir, paks_dir, key, &mod_dir).map(|_| ()));
    if let Err(e) = result {
        let _ = unlink_mod(mods_dir, paks_dir, key);
        return Err(e);
    }

    set_enabled_flag(&mod_dir, true);
    crate::loose::clear_turned_off(mods_dir, key);
    Ok(())
}

/// Turning on a mod that would place nothing is refused with the reason, instead of looking done
fn check_enable(mods_dir: &Path, paks_dir: &Path, key: &str) -> Result<(), String> {
    let mod_dir = resolve_key(mods_dir, key)?;
    if !planned_links(&mod_dir, paks_dir, key).is_empty() {
        return Ok(());
    }
    let loose = crate::loose::loose_files(&mod_dir).len();
    if loose == 0 {
        return Err("This mod has no .pak files and no game files, so there is nothing to turn on".to_string());
    }
    if crate::loose::mod_rules(&mod_dir).is_empty() {
        return Err(format!(
            "This mod has no .pak files, and its {} game files are not set up yet. Open the mod's details and press Set up game files.",
            loose
        ));
    }
    Ok(())
}

fn shallowest_per_name(files: Vec<PathBuf>, base: &Path) -> Vec<PathBuf> {
    let mut best: std::collections::BTreeMap<std::ffi::OsString, (usize, PathBuf)> = Default::default();
    for path in files {
        let rel = path.strip_prefix(base).unwrap_or(&path);
        let depth = rel.components().count();
        let name = path.file_name().unwrap().to_os_string();
        let better = match best.get(&name) {
            Some((d, cur)) => (depth, rel) < (*d, cur.strip_prefix(base).unwrap_or(cur)),
            None => true,
        };
        if better {
            best.insert(name, (depth, path));
        }
    }
    best.into_values().map(|(_, p)| p).collect()
}

// Every (source, link) pair for a key, the bool marks addon files.
fn planned_links(mod_dir: &Path, paks_dir: &Path, key: &str) -> Vec<(PathBuf, PathBuf, bool)> {
    let prefix = link_prefix(key);
    let mut out = Vec::new();
    for path in shallowest_per_name(collect_deployables(mod_dir), mod_dir) {
        let link_path = paks_dir.join(format!("{}{}", prefix, path.file_name().unwrap().to_string_lossy()));
        out.push((path, link_path, false));
    }

    let addons_dir = mod_dir.join("addons");
    let metadata: Option<Value> = fs::read_to_string(mod_dir.join("metadata.json"))
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok());
    if let Ok(entries) = fs::read_dir(&addons_dir) {
        for ap in entries.filter_map(Result::ok).map(|e| e.path()) {
            let is_pak = ap.is_file() && ap.extension().and_then(|e| e.to_str()).unwrap_or("").eq_ignore_ascii_case("pak");
            if !is_pak {
                continue;
            }
            let fname = ap.file_name().unwrap().to_string_lossy().to_string();
            let addon_enabled = metadata.as_ref()
                .and_then(|m| m.get("addons"))
                .and_then(|a| a.get(&fname))
                .and_then(|a| a.get("enabled"))
                .and_then(|e| e.as_bool())
                .unwrap_or(false);
            if !addon_enabled {
                continue;
            }
            for file in shallowest_per_name(addon_files(&addons_dir, &fname), &addons_dir) {
                let link_path = paks_dir.join(format!("{}addon_{}", prefix, file.file_name().unwrap().to_string_lossy()));
                out.push((file, link_path, true));
            }
        }
    }
    out
}

fn create_planned(src: &Path, link: &Path, addon: bool) -> Result<(), String> {
    create_link(src, link).map_err(|e| format!("Failed to inject {}: {}", if addon { "addon" } else { "mod" }, e))
}

fn link_mod_files(mod_dir: &Path, paks_dir: &Path, key: &str) -> Result<(), String> {
    for (src, link, addon) in planned_links(mod_dir, paks_dir, key) {
        create_planned(&src, &link, addon)?;
    }
    Ok(())
}

// Rollback relinking: creates only the links that are gone, so a partly unlinked key is made whole.
pub(crate) fn link_missing(mods_dir: &Path, paks_dir: &Path, key: &str) -> Result<(), String> {
    let mod_dir = resolve_key(mods_dir, key)?;
    for (src, link, addon) in planned_links(&mod_dir, paks_dir, key) {
        if !entry_present(&link) {
            create_planned(&src, &link, addon)?;
        }
    }
    // Deploying is all or nothing, so a record means every file is placed
    if !crate::loose::is_deployed(mods_dir, key) {
        crate::loose::deploy(mods_dir, paks_dir, key, &mod_dir)?;
    }
    Ok(())
}

pub(crate) fn disable_key(mods_dir: &Path, paks_dir: &Path, key: &str) -> Result<(), String> {
    parse_key(key)?;
    let mod_dir = resolve_key(mods_dir, key)?;
    unlink_mod(mods_dir, paks_dir, key)?;
    set_enabled_flag(&mod_dir, false);
    Ok(())
}

#[tauri::command]
pub async fn toggle_mod(app_handle: tauri::AppHandle, mod_id: String, enable: bool) -> Result<(), String> {
    let config = crate::config::load_config(app_handle.clone()).map_err(|e| e.to_string())?;
    config.game_path.ok_or("Game installation path is not set! Please configure it in the Settings tab.")?;
    let paks_dir = get_paks_dir(&app_handle)?;
    let mods_dir = get_mods_dir(&app_handle)?;
    if enable {
        check_enable(&mods_dir, &paks_dir, &mod_id)?;
        enable_key(&mods_dir, &paks_dir, &mod_id)
    } else {
        disable_key(&mods_dir, &paks_dir, &mod_id)
    }
}

#[tauri::command]
pub async fn pick_mod_archive() -> Result<Option<String>, String> {
    let result = rfd::AsyncFileDialog::new()
        .set_title("Select Mod Archive (.zip, .7z, .rar, .pak)")
        .add_filter("Mod Archives", &["zip", "7z", "rar", "pak"])
        .pick_file()
        .await;
        
    Ok(result.map(|f| f.path().to_string_lossy().to_string()))
}

#[tauri::command]
pub async fn delete_mod(app_handle: tauri::AppHandle, mod_id: String) -> Result<(), String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    ensure_editable(&mods_dir, &mod_id)?;
    let target_dir = resolve_for_delete(&mods_dir, &mod_id)?;
    if parse_key(&mod_id).is_ok() {
        if let Ok(paks_dir) = get_paks_dir(&app_handle) {
            disable_key(&mods_dir, &paks_dir, &mod_id)?;
        }
    }
    
    if target_dir.exists() {
        std::fs::remove_dir_all(&target_dir).map_err(|e| format!("Failed to obliterate mod directory: {}", e))?;
    }
    drop_from_manifest(&mods_dir, &mod_id)?;
    mark_dirty(&mods_dir, &mod_id);

    Ok(())
}

pub(crate) fn flag_enabled(mod_dir: &Path) -> bool {
    read_meta(mod_dir).and_then(|m| m.get("enabled").and_then(Value::as_bool)).unwrap_or(false)
}

// Moves a mod folder to a new key, parking any folder already there aside until the manifest edit lands.
// On failure everything is put back and relinked as it was. Returns whether the new key should be enabled.
// Without a Paks folder (no game path) nothing is linked or unlinked.
fn relocate(
    mods_dir: &Path,
    paks_dir: Option<&Path>,
    old_key: &str,
    new_key: &str,
    pack_dir: &Path,
    edit: impl FnOnce(&mut PackManifest),
) -> Result<bool, String> {
    let from = resolve_key(mods_dir, old_key)?;
    let to = resolve_key(mods_dir, new_key)?;
    if !from.is_dir() {
        return Err(format!("No mod folder for key: {:?}", old_key));
    }
    let was_enabled = flag_enabled(&from);
    let replaced = to.exists();
    let replaced_enabled = replaced && flag_enabled(&to);
    let aside = to.with_file_name(format!(".replaced-{}", uuid::Uuid::new_v4()));

    let unlink = |key: &str| paks_dir.map_or(Ok(0), |p| unlink_mod(mods_dir, p, key));
    let restore = |moved: bool, parked: bool| {
        if moved {
            let _ = fs::rename(&to, &from);
        }
        if parked {
            let _ = fs::rename(&aside, &to);
        }
        if let Some(paks_dir) = paks_dir {
            if replaced_enabled {
                let _ = link_missing(mods_dir, paks_dir, new_key);
            }
            if was_enabled {
                let _ = link_missing(mods_dir, paks_dir, old_key);
            }
        }
    };

    if let Err(e) = unlink(old_key) {
        restore(false, false);
        return Err(e);
    }
    let mut parked = false;
    if replaced {
        if let Err(e) = unlink(new_key) {
            restore(false, false);
            return Err(e);
        }
        if let Err(e) = fs::rename(&to, &aside) {
            restore(false, false);
            return Err(format!("Failed to set the old copy aside: {}", e));
        }
        parked = true;
    }
    if let Err(e) = fs::rename(&from, &to) {
        restore(false, parked);
        return Err(format!("Failed to move mod folder: {}", e));
    }
    if let Some(mut m) = read_manifest(pack_dir) {
        edit(&mut m);
        if let Err(e) = write_manifest(pack_dir, &m) {
            restore(true, parked);
            return Err(e);
        }
    }
    if parked {
        let _ = fs::remove_dir_all(&aside);
    }
    Ok(was_enabled || replaced_enabled)
}

fn enable_moved(mods_dir: &Path, paks_dir: Option<&Path>, new_key: &str) -> Result<(), String> {
    let Some(paks_dir) = paks_dir else {
        set_enabled_flag(&resolve_key(mods_dir, new_key)?, true);
        return Ok(());
    };
    enable_key(mods_dir, paks_dir, new_key).map_err(|e| {
        if let Ok(dir) = resolve_key(mods_dir, new_key) {
            set_enabled_flag(&dir, false);
        }
        format!("Moved to {} but could not enable it: {}", new_key, e)
    })
}

// Returns the new key and, when the move worked but relinking did not, the message to report.
fn move_into_pack(mods_dir: &Path, paks_dir: Option<&Path>, key: &str, pack_id: &str) -> Result<(String, Option<String>), String> {
    let nexus_id = match parse_key(key)? {
        KeyKind::Loose(id) => id.to_string(),
        KeyKind::Pack { .. } => return Err(format!("{:?} is already in a modpack", key)),
    };
    let new_key = format!("{}/{}", pack_id, nexus_id);
    parse_key(&new_key)?;
    ensure_editable(mods_dir, key)?;
    ensure_pack_editable(mods_dir, pack_id)?;
    let pack_dir = mods_dir.join(pack_id);
    if read_manifest(&pack_dir).is_none() {
        return Err(format!("No modpack folder for {:?}", pack_id));
    }

    let enable = relocate(mods_dir, paks_dir, key, &new_key, &pack_dir, |m| {
        if !m.mod_ids.contains(&nexus_id) {
            m.mod_ids.push(nexus_id.clone());
        }
    })?;
    mark_dirty(mods_dir, key);
    mark_pack_dirty(mods_dir, pack_id);
    let warning = if enable { enable_moved(mods_dir, paks_dir, &new_key).err() } else { None };
    Ok((new_key, warning))
}

fn move_out_of_pack(mods_dir: &Path, paks_dir: Option<&Path>, key: &str, replace_root: bool) -> Result<(String, Option<String>), String> {
    let (pack_id, nexus_id) = match parse_key(key)? {
        KeyKind::Pack { pack_id, nexus_id } => (pack_id, nexus_id.to_string()),
        KeyKind::Loose(_) => return Err(format!("{:?} is not in a modpack", key)),
    };
    ensure_editable(mods_dir, key)?;
    if mods_dir.join(&nexus_id).exists() && !replace_root {
        return Err("root-exists".to_string());
    }
    let pack_dir = mods_dir.join(&pack_id);

    let enable = relocate(mods_dir, paks_dir, key, &nexus_id, &pack_dir, |m| m.mod_ids.retain(|id| *id != nexus_id))?;
    mark_dirty(mods_dir, key);
    let warning = if enable { enable_moved(mods_dir, paks_dir, &nexus_id).err() } else { None };
    Ok((nexus_id, warning))
}

fn drop_from_manifest(mods_dir: &Path, key: &str) -> Result<(), String> {
    if let Ok(KeyKind::Pack { pack_id, nexus_id }) = parse_key(key) {
        let pack_dir = mods_dir.join(&pack_id);
        if let Some(mut m) = read_manifest(&pack_dir) {
            let id = nexus_id.to_string();
            m.mod_ids.retain(|x| *x != id);
            write_manifest(&pack_dir, &m)?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn move_to_pack(app_handle: tauri::AppHandle, key: String, pack_id: String) -> Result<String, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    let paks_dir = get_paks_dir(&app_handle).ok();
    let (new_key, warning) = move_into_pack(&mods_dir, paks_dir.as_deref(), &key, &pack_id)?;
    finish_move(app_handle, &key, new_key, warning)
}

#[tauri::command]
pub async fn remove_from_pack(app_handle: tauri::AppHandle, key: String, replace_root: bool) -> Result<String, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    let paks_dir = get_paks_dir(&app_handle).ok();
    let (new_key, warning) = move_out_of_pack(&mods_dir, paks_dir.as_deref(), &key, replace_root)?;
    finish_move(app_handle, &key, new_key, warning)
}

fn finish_move(app_handle: tauri::AppHandle, old: &str, new_key: String, warning: Option<String>) -> Result<String, String> {
    let saved = save_renamed_key(app_handle, old, &new_key);
    match (warning, saved) {
        (Some(w), Err(e)) => Err(format!("{}. Saved presets were not updated either: {}", w, e)),
        (Some(w), Ok(())) => Err(w),
        (None, Err(e)) => Err(format!("Moved to {} but saved presets were not updated: {}", new_key, e)),
        (None, Ok(())) => Ok(new_key),
    }
}

fn save_renamed_key(app_handle: tauri::AppHandle, old: &str, new: &str) -> Result<(), String> {
    let mut config = crate::config::load_config(app_handle.clone())?;
    crate::config::rename_key_in_presets(&mut config, old, new);
    crate::config::save_config(app_handle, config)
}

#[derive(Serialize, Debug, Default)]
pub struct ApplySummary {
    pub enabled: usize,
    pub disabled: usize,
    pub missing: usize,
}

// `disabled` counts mods that had links in Paks or were flagged enabled, not every mod outside the set
fn apply_keys(mods_dir: &Path, paks_dir: &Path, keys: &[String]) -> Result<ApplySummary, String> {
    let wanted: std::collections::HashSet<&String> = keys.iter().collect();
    let mut summary = ApplySummary::default();

    for m in scan_dir(mods_dir) {
        if wanted.contains(&m.id) || parse_key(&m.id).is_err() {
            continue;
        }
        let had_links = unlink_mod(mods_dir, paks_dir, &m.id)? > 0;
        disable_key(mods_dir, paks_dir, &m.id)?;
        if had_links || m.enabled {
            summary.disabled += 1;
        }
    }

    sweep_orphans(paks_dir, mods_dir);

    for key in keys {
        if resolve_key(mods_dir, key).map(|p| p.is_dir()).unwrap_or(false) {
            enable_key(mods_dir, paks_dir, key)?;
            summary.enabled += 1;
        } else {
            summary.missing += 1;
        }
    }
    Ok(summary)
}

#[tauri::command]
pub async fn apply_preset(app_handle: tauri::AppHandle, name: String, mod_ids: Vec<String>) -> Result<ApplySummary, String> {
    let config = crate::config::load_config(app_handle.clone()).map_err(|e| e.to_string())?;
    config.game_path.ok_or("Game installation path is not set! Please configure it in the Settings tab.")?;
    let paks_dir = get_paks_dir(&app_handle)?;
    let mods_dir = get_mods_dir(&app_handle)?;
    let summary = apply_keys(&mods_dir, &paks_dir, &mod_ids)?;

    let mut config = crate::config::load_config(app_handle.clone())?;
    config.active_preset = Some(name);
    crate::config::save_config(app_handle, config)?;

    Ok(summary)
}

#[tauri::command]
pub fn load_packs(app_handle: tauri::AppHandle) -> Result<Vec<crate::packs::PackManifest>, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    let mut packs: Vec<_> = child_dirs(&mods_dir)?
        .into_iter()
        .filter_map(|name| read_manifest(&mods_dir.join(name)))
        .map(|mut m| {
            // The UI never reads the hash cache, so a big pack does not ship it over IPC
            m.local_hashes.clear();
            m
        })
        .collect();
    packs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(packs)
}

// Unlinks every mod of the pack, then renames the folder aside before deleting it,
// so a partial failure never leaves a pack folder without its pack.json.
fn delete_pack_dir(mods_dir: &Path, paks_dir: Option<&Path>, pack_id: &str) -> Result<(), String> {
    let pack_dir = mods_dir.join(pack_id);
    let manifest = match read_manifest(&pack_dir) {
        Some(m) if parse_key(&format!("{}/1", pack_id)).is_ok() => m,
        _ => return Err(format!("No modpack folder for {:?}", pack_id)),
    };
    let _op = OpGuard::begin_named(&pack_dir, OpKind::Local, &manifest.name)?;
    remove_pack_dir(mods_dir, paks_dir, pack_id)
}

// delete_pack_dir without its checks, for a caller that already holds the pack's op.
// Each mod is marked off once it is unlinked, so a folder left by a failure has flags that match its links.
pub(crate) fn remove_pack_dir(mods_dir: &Path, paks_dir: Option<&Path>, pack_id: &str) -> Result<(), String> {
    let pack_dir = mods_dir.join(pack_id);
    for name in child_dirs(&pack_dir)? {
        let key = format!("{}/{}", pack_id, name);
        if parse_key(&key).is_err() {
            continue;
        }
        if let Some(paks_dir) = paks_dir {
            unlink_mod(mods_dir, paks_dir, &key)?;
        }
        if let Err(e) = clear_enabled_flag(&pack_dir.join(&name)) {
            eprintln!("[VFS] Could not turn off {} before deleting it: {}", key, e);
        }
    }
    let aside = mods_dir.join(format!(".deleting-{}", uuid::Uuid::new_v4()));
    fs::rename(&pack_dir, &aside).map_err(|e| format!("Failed to remove modpack folder: {}", e))?;
    fs::remove_dir_all(&aside).map_err(|e| format!("Failed to remove modpack folder {}: {}", aside.display(), e))
}

#[tauri::command]
pub async fn delete_pack(app_handle: tauri::AppHandle, pack_id: String) -> Result<(), String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    let paks_dir = get_paks_dir(&app_handle).ok();
    delete_pack_dir(&mods_dir, paks_dir.as_deref(), &pack_id)?;

    let mut config = crate::config::load_config(app_handle.clone())?;
    if config.active_preset.as_deref() == Some(&format!("pack:{}", pack_id)) {
        config.active_preset = None;
        crate::config::save_config(app_handle, config)?;
    }
    Ok(())
}

pub fn pack_size(pack_dir: &Path) -> u64 {
    walkdir::WalkDir::new(pack_dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

// Files the app writes over in place, which must never be shared with another pack
const REWRITTEN_IN_PLACE: [&str; 2] = ["metadata.json", "thumbnail.jpg"];

// Copies a folder, hard linking each file where it can, so forks and syncs share the paks on disk.
// A shared file is only ever replaced, never written to, so a change in one pack cannot reach the other.
pub(crate) fn link_tree(from: &Path, to: &Path) -> Result<(), String> {
    for entry in walkdir::WalkDir::new(from).follow_links(false) {
        let entry = entry.map_err(|e| format!("Failed to read {}: {}", from.display(), e))?;
        let rel = entry.path().strip_prefix(from).map_err(|e| e.to_string())?;
        let dest = to.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&dest).map_err(|e| format!("Failed to create {}: {}", dest.display(), e))?;
        } else if entry.file_type().is_file() {
            if !REWRITTEN_IN_PLACE.contains(&entry.file_name().to_string_lossy().as_ref()) && fs::hard_link(entry.path(), &dest).is_ok() {
                continue;
            }
            fs::copy(entry.path(), &dest).map_err(|e| format!("Failed to copy {}: {}", entry.path().display(), e))?;
        }
    }
    Ok(())
}

/// A mod's state as a fork's base and a fork sync compare it. A recorded install hash is used when given,
/// otherwise the folder is hashed with the pack's hash cache and the entries still valid go into fresh.
pub(crate) fn mod_state(
    dir: &Path,
    id: &str,
    record: Option<&crate::packs::InstalledMod>,
    cache: &BTreeMap<String, crate::packs::CachedHash>,
    fresh: &mut BTreeMap<String, crate::packs::CachedHash>,
) -> Result<crate::packs::ModState, String> {
    let meta = read_meta(dir);
    let name = meta.as_ref().and_then(|m| m.get("name")).and_then(|n| n.as_str()).unwrap_or(id).to_string();
    let hash = match record {
        Some(record) => record.hash.clone(),
        None => {
            let files = crate::hashing::hash_mod_files_cached(dir, id, cache, fresh, &mut |_| {})?;
            crate::hashing::dir_mod_hash(dir, &files)
        }
    };
    Ok(crate::packs::ModState { name, version: meta_version(meta.as_ref()), hash, nexus_mod_id: id.parse().ok() })
}

/// mod_state for every mod of a pack, keyed by mod id. Install records are used only when trust_records is set.
pub(crate) fn pack_mod_states(
    pack_dir: &Path,
    manifest: &PackManifest,
    trust_records: bool,
    fresh: &mut BTreeMap<String, crate::packs::CachedHash>,
) -> Result<BTreeMap<String, crate::packs::ModState>, String> {
    // Records go stale once your own pack is edited after a publish, so its files are hashed then
    let records_fresh = manifest.source.is_some() || manifest.published.as_ref().is_some_and(|p| !p.dirty);
    let mut out = BTreeMap::new();
    for id in &manifest.mod_ids {
        let record = manifest.installed_hashes.get(id).filter(|_| trust_records && records_fresh);
        out.insert(id.clone(), mod_state(&pack_dir.join(id), id, record, &manifest.local_hashes, fresh)?);
    }
    Ok(out)
}

// Keeps the source's history and records its mods so the fork's first publish can diff against them.
// A fork without a changelog still works, so failures here are only logged.
fn write_fork_changelog(pack_dir: &Path, source: &PackManifest, staged: &Path) {
    let build = || -> Result<crate::packs::Changelog, String> {
        let mods = pack_mod_states(pack_dir, source, true, &mut BTreeMap::new())?;
        let base = crate::packs::BaseSnapshot { name: source.name.clone(), version: source.version.clone(), mods };
        let mut log = crate::packs::read_changelog(pack_dir);
        log.base = Some(base);
        Ok(log)
    };
    if let Err(e) = build().and_then(|log| crate::packs::write_changelog(staged, &log)) {
        eprintln!("[FORK] Could not write the changelog for {}: {}", source.name, e);
    }
}

// The pack id for a new pack called name, refused when a folder already uses it
fn free_pack_id(mods_dir: &Path, name: &str) -> Result<String, String> {
    let id = crate::packs::slugify(name);
    let taken = crate::subscribe::is_reserved_name(&id)
        || fs::read_dir(mods_dir)
            .map_err(|e| format!("Failed to read {}: {}", mods_dir.display(), e))?
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(&id));
    if taken {
        return Err(format!("A modpack called {} already exists", id));
    }
    Ok(id)
}

#[derive(Serialize, Debug)]
pub struct CreatedPack {
    pub pack: PackManifest,
    pub warnings: Vec<String>,
}

// Makes an empty local pack, then moves the given loose mods into it.
// A mod that fails to move stays loose and is reported as a warning.
fn create_pack_dir(mods_dir: &Path, paks_dir: Option<&Path>, name: &str, keys: &[String]) -> Result<(CreatedPack, Vec<(String, String)>), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a name for the modpack".to_string());
    }
    let pack_id = free_pack_id(mods_dir, name)?;
    let staging = mods_dir.join(format!(".import-{}", uuid::Uuid::new_v4()));
    let manifest = PackManifest {
        pack_id: pack_id.clone(),
        name: name.to_string(),
        imported_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        ..Default::default()
    };
    let made = fs::create_dir_all(&staging)
        .map_err(|e| format!("Failed to create staging folder: {}", e))
        .and_then(|_| write_manifest(&staging, &manifest))
        .and_then(|_| fs::rename(&staging, mods_dir.join(&pack_id)).map_err(|e| format!("Failed to create the modpack: {}", e)));
    if let Err(e) = made {
        return Err(abandon_staging(&staging, e));
    }

    let mut warnings = Vec::new();
    let mut moved = Vec::new();
    for key in keys {
        match move_into_pack(mods_dir, paks_dir, key, &pack_id) {
            Ok((new_key, warning)) => {
                warnings.extend(warning.map(|w| format!("{}: {}", key, w)));
                moved.push((key.clone(), new_key));
            }
            Err(e) => warnings.push(format!("{}: {}", key, e)),
        }
    }
    let pack = read_manifest(&mods_dir.join(&pack_id)).unwrap_or(manifest);
    Ok((CreatedPack { pack, warnings }, moved))
}

#[tauri::command]
pub async fn create_pack(app_handle: tauri::AppHandle, name: String, keys: Vec<String>) -> Result<CreatedPack, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    let paks_dir = get_paks_dir(&app_handle).ok();
    let (mut created, moved) = create_pack_dir(&mods_dir, paks_dir.as_deref(), &name, &keys)?;
    if !moved.is_empty() {
        let saved = crate::config::load_config(app_handle.clone()).and_then(|mut config| {
            for (old, new) in &moved {
                crate::config::rename_key_in_presets(&mut config, old, new);
            }
            crate::config::save_config(app_handle, config)
        });
        if let Err(e) = saved {
            created.warnings.push(format!("Saved presets were not updated: {}", e));
        }
    }
    Ok(created)
}

// Copies the pack into a staging folder and renames it into place, so a failure leaves nothing behind.
pub(crate) fn fork_pack_dir(mods_dir: &Path, pack_id: &str, new_name: &str) -> Result<PackManifest, String> {
    let pack_dir = mods_dir.join(pack_id);
    let source = match read_manifest(&pack_dir) {
        Some(m) if parse_key(&format!("{}/1", pack_id)).is_ok() => m,
        _ => return Err(format!("No modpack folder for {:?}", pack_id)),
    };
    let _op = OpGuard::begin_named(&pack_dir, OpKind::Local, &source.name)?;
    let name = new_name.trim();
    if name.is_empty() {
        return Err("Enter a name for the fork".to_string());
    }
    let new_id = free_pack_id(mods_dir, name)?;

    let staging = mods_dir.join(format!(".fork-{}", uuid::Uuid::new_v4()));
    let build = || -> Result<PackManifest, String> {
        let staged = staging.join(&new_id);
        fs::create_dir_all(&staged).map_err(|e| format!("Failed to create staging folder: {}", e))?;
        for dir_name in child_dirs(&pack_dir)? {
            link_tree(&pack_dir.join(&dir_name), &staged.join(&dir_name))?;
            clear_enabled_flag(&staged.join(&dir_name))?;
        }
        let manifest = PackManifest {
            pack_id: new_id.clone(),
            name: name.to_string(),
            version: source.version.clone(),
            mod_ids: source.mod_ids.clone(),
            imported_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            upstream: Some(crate::packs::Upstream {
                pack_id: source.pack_id.clone(),
                source: source.source.clone(),
                version: source.version.clone(),
            }),
            ..Default::default()
        };
        write_manifest(&staged, &manifest)?;
        write_fork_changelog(&pack_dir, &source, &staged);
        fs::rename(&staged, mods_dir.join(&new_id)).map_err(|e| format!("Failed to create the fork: {}", e))?;
        Ok(manifest)
    };
    let result = build();
    let _ = fs::remove_dir_all(&staging);
    result
}

#[tauri::command]
pub async fn fork_pack(app_handle: tauri::AppHandle, pack_id: String, name: String) -> Result<PackManifest, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || fork_pack_dir(&mods_dir, &pack_id, &name))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_pack_size(app_handle: tauri::AppHandle, pack_id: String) -> Result<u64, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    let pack_dir = mods_dir.join(&pack_id);
    if parse_key(&format!("{}/1", pack_id)).is_err() || read_manifest(&pack_dir).is_none() {
        return Err(format!("No modpack folder for {:?}", pack_id));
    }
    tauri::async_runtime::spawn_blocking(move || pack_size(&pack_dir)).await.map_err(|e| e.to_string())
}

enum ZipItem {
    Dir(String),
    File(String, PathBuf, u64),
}

// Every folder and file under `dir`, named as they go in the zip. A folder that cannot be read fails the export.
fn zip_items(dir: &Path, prefix: &str, out: &mut Vec<ZipItem>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?;
    for entry in entries {
        let path = entry.map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?.path();
        let name = format!("{}/{}", prefix, path.file_name().unwrap_or_default().to_string_lossy());
        if path.is_dir() {
            out.push(ZipItem::Dir(format!("{}/", name)));
            zip_items(&path, &name, out)?;
        } else {
            let size = fs::metadata(&path).map_err(|e| format!("Failed to read {}: {}", path.display(), e))?.len();
            out.push(ZipItem::File(name, path, size));
        }
    }
    Ok(())
}

// Keyed by mods folder and preset name
static PRESET_EXPORTS: std::sync::Mutex<std::collections::BTreeSet<(PathBuf, String)>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

fn preset_exports() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<(PathBuf, String)>> {
    PRESET_EXPORTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Marks a saved preset's export as running until dropped. A preset has no pack folder for an OpGuard.
pub(crate) struct PresetExport((PathBuf, String));

impl PresetExport {
    pub(crate) fn begin(mods_dir: &Path, name: &str) -> Result<PresetExport, String> {
        let entry = (mods_dir.to_path_buf(), name.to_string());
        if !preset_exports().insert(entry.clone()) {
            return Err(format!("{} is busy, try again when it finishes", name));
        }
        Ok(PresetExport(entry))
    }
}

impl Drop for PresetExport {
    fn drop(&mut self) {
        preset_exports().remove(&self.0);
    }
}

/// Saved presets in mods_dir being exported, keyed as their progress is
pub(crate) fn exporting_presets(mods_dir: &Path) -> Vec<PackRef> {
    preset_exports()
        .iter()
        .filter(|(dir, _)| dir == mods_dir)
        .map(|(_, name)| PackRef { pack_id: export_op_key(name), name: name.clone(), version: None })
        .collect()
}

/// The id export progress is reported under: the pack id, or `preset:<name>` for a saved preset
fn export_op_key(preset_name: &str) -> String {
    match preset_name.strip_prefix("pack:") {
        Some(pack_id) => pack_id.to_string(),
        None => format!("preset:{}", preset_name),
    }
}

/// Writes the zip, reporting progress as stage `exporting`. A failed export removes the partial zip.
fn write_pack_zip(
    out: &Path,
    preset_json: &Value,
    folders: &[(String, PathBuf)],
    op_key: &str,
    cancel: &dyn Fn() -> bool,
    emit: &mut dyn FnMut(Progress),
) -> Result<(), String> {
    let result = write_zip_items(out, preset_json, folders, op_key, cancel, emit);
    if result.is_err() {
        let _ = fs::remove_file(out);
    }
    result
}

fn write_zip_items(
    out: &Path,
    preset_json: &Value,
    folders: &[(String, PathBuf)],
    op_key: &str,
    cancel: &dyn Fn() -> bool,
    emit: &mut dyn FnMut(Progress),
) -> Result<(), String> {
    let mut items = Vec::new();
    for (name, src) in folders {
        items.push(ZipItem::Dir(format!("{}/", name)));
        zip_items(src, name, &mut items)?;
    }
    let total = items.iter().filter(|i| matches!(i, ZipItem::File(..))).count();
    let overall_total: u64 = items.iter().map(|i| if let ZipItem::File(_, _, size) = i { *size } else { 0 }).sum();

    let file = fs::File::create(out).map_err(|e| format!("Failed to create {}: {}", out.display(), e))?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);

    zip.start_file("preset.json", options).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut zip, preset_json.to_string().as_bytes()).map_err(|e| e.to_string())?;

    let mut throttle = crate::publish::Throttle::new();
    let mut done = 0usize;
    let mut overall_done = 0u64;
    let mut buf = vec![0u8; 1024 * 1024];
    for item in &items {
        let (name, path, size) = match item {
            ZipItem::Dir(name) => {
                zip.add_directory(name.as_str(), options).map_err(|e| e.to_string())?;
                continue;
            }
            ZipItem::File(name, path, size) => (name, path, *size),
        };
        let file_name = path.file_name().map(|n| n.to_string_lossy().to_string());
        let progress = |bytes_done: u64, overall_done: u64, done: usize| {
            crate::publish::progress_event(op_key, "exporting", done, total, file_name.as_deref(), (bytes_done, size))
                .overall(overall_done, overall_total)
        };
        if throttle.ready() {
            emit(progress(0, overall_done, done));
        }

        let mut src = fs::File::open(path).map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
        zip.start_file(name.as_str(), options.large_file(size >= u32::MAX as u64)).map_err(|e| e.to_string())?;
        let mut bytes_done = 0u64;
        loop {
            if cancel() {
                return Err(crate::server::CANCELLED.to_string());
            }
            let n = std::io::Read::read(&mut src, &mut buf).map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
            if n == 0 {
                break;
            }
            std::io::Write::write_all(&mut zip, &buf[..n]).map_err(|e| format!("Failed to write {}: {}", out.display(), e))?;
            bytes_done += n as u64;
            overall_done += n as u64;
            if throttle.ready() {
                emit(progress(bytes_done, overall_done, done));
            }
        }
        done += 1;
    }

    zip.finish().map_err(|e| format!("Failed to complete zip: {}", e))?;
    emit(crate::publish::progress_event(op_key, "exporting", total, total, None, (0, 0)).overall(overall_done, overall_total));
    Ok(())
}

// The preset.json and the (zip folder name, source folder) pairs for `pack:<id>` or a saved preset
fn export_plan(
    mods_dir: &Path,
    presets: &std::collections::HashMap<String, Vec<String>>,
    name: &str,
    version: Option<String>,
) -> Result<(Value, Vec<(String, PathBuf)>), String> {
    let (preset_json, keys) = if let Some(pack_id) = name.strip_prefix("pack:") {
        if parse_key(&format!("{}/1", pack_id)).is_err() {
            return Err("Modpack not found".to_string());
        }
        let manifest = read_manifest(&mods_dir.join(pack_id)).ok_or("Modpack not found")?;
        let json = serde_json::json!({
            "name": manifest.name,
            "pack_id": pack_id,
            "version": version.or(manifest.version.clone()),
            "mod_ids": manifest.mod_ids,
        });
        let keys = manifest.mod_ids.iter().map(|id| format!("{}/{}", pack_id, id)).collect::<Vec<_>>();
        (json, keys)
    } else {
        let keys = presets.get(name).ok_or("Preset not found")?.clone();
        (Value::Null, keys)
    };

    let mut seen = std::collections::HashSet::new();
    let mut nexus_ids = Vec::new();
    let mut folders = Vec::new();
    for key in &keys {
        let nexus_id = key.rsplit('/').next().unwrap_or(key).to_string();
        if !seen.insert(nexus_id.clone()) {
            return Err(format!("Two mods in this preset share Nexus id {}", nexus_id));
        }
        let src = resolve_key(mods_dir, key)?;
        if src.is_dir() {
            folders.push((nexus_id.clone(), src));
        }
        nexus_ids.push(nexus_id);
    }

    let preset_json = if preset_json.is_null() {
        serde_json::json!({ "name": name, "mod_ids": nexus_ids })
    } else {
        preset_json
    };
    Ok((preset_json, folders))
}

#[tauri::command]
pub async fn pick_export_path(file_name: String) -> Result<Option<String>, String> {
    let result = rfd::AsyncFileDialog::new()
        .set_title("Export Preset Zip Archive")
        .add_filter("zip", &["zip"])
        .set_file_name(&format!("{}.zip", file_name))
        .save_file()
        .await;

    Ok(result.map(|f| f.path().to_string_lossy().to_string()))
}

#[tauri::command]
pub async fn export_preset(app_handle: tauri::AppHandle, preset_name: String, version: Option<String>, save_path: String) -> Result<(), String> {
    let config = crate::config::load_config(app_handle.clone())?;
    let mods_dir = get_mods_dir(&app_handle)?;
    let (preset_json, folders) = export_plan(&mods_dir, &config.presets, &preset_name, version)?;
    let op_key = export_op_key(&preset_name);
    // A pack export holds the pack so nothing changes it mid zip, and so it can be cancelled. A saved preset has no folder to hold.
    let (op, _preset) = match preset_name.strip_prefix("pack:") {
        Some(pack_id) => (Some(OpGuard::begin_named(&mods_dir.join(pack_id), OpKind::Export, preset_json["name"].as_str().unwrap_or(pack_id))?), None),
        None => (None, Some(PresetExport::begin(&mods_dir, &preset_name)?)),
    };
    let handle = app_handle.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut emit = |p: Progress| {
            let _ = handle.emit("pack-progress", p);
        };
        let cancel = || op.as_ref().is_some_and(OpGuard::cancelled);
        write_pack_zip(Path::new(&save_path), &preset_json, &folders, &op_key, &cancel, &mut emit)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn pick_preset_archive() -> Result<Option<String>, String> {
    let result = rfd::AsyncFileDialog::new()
        .set_title("Select Preset Zip Archive")
        .add_filter("zip", &["zip"])
        .pick_file()
        .await;

    Ok(result.map(|f| f.path().to_string_lossy().to_string()))
}

#[tauri::command]
pub async fn inspect_preset_archive(app_handle: tauri::AppHandle, archive_path: String) -> Result<ImportPreview, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    inspect_archive(Path::new(&archive_path), &mods_dir)
}

#[tauri::command]
pub async fn import_preset(app_handle: tauri::AppHandle, archive_path: String) -> Result<ImportSummary, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    // without a game path nothing can be linked, so a Paks folder that does not exist is enough
    let paks_dir = get_paks_dir(&app_handle).unwrap_or_else(|_| mods_dir.join(".no-game-path"));
    let handle = app_handle.clone();
    let summary = tauri::async_runtime::spawn_blocking(move || {
        let mut emit = |p: Progress| {
            let _ = handle.emit("pack-progress", p);
        };
        import_from_archive(Path::new(&archive_path), &mods_dir, &paks_dir, &mut emit)
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut config = crate::config::load_config(app_handle.clone())?;
    crate::config::tidy_presets_after_import(&mut config, &summary.pack.pack_id, &summary.superseded_ids, &summary.removed_keys);
    crate::config::save_config(app_handle, config)
        .map_err(|e| format!("The pack was imported but saved presets could not be updated: {}", e))?;

    Ok(summary)
}

#[derive(Serialize, Clone, Debug)]
pub struct ModRef {
    pub key: String,
    pub nexus_mod_id: Option<u32>,
    pub name: String,
    pub version: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct ImportPreview {
    pub pack: PackRef,
    pub installed_version: Option<String>,
    pub added: Vec<ModRef>,
    pub removed: Vec<ModRef>,
    pub changed: Vec<ModRef>,
    pub superseded: Vec<ModRef>,
}

#[derive(Serialize, Debug)]
pub struct ImportSummary {
    pub pack: PackRef,
    pub keys: Vec<String>,
    pub added: usize,
    pub changed: usize,
    pub removed_keys: Vec<String>,
    pub superseded_ids: Vec<String>,
    pub failed_deletes: Vec<String>,
}

pub(crate) struct PackArchive {
    pub(crate) pack: PackRef,
    // mod folder id and that folder's metadata.json, in numeric order
    pub(crate) folders: Vec<(String, Option<Value>)>,
}

pub(crate) struct ImportPlan {
    pub(crate) installed: Option<PathBuf>,
    pub(crate) installed_version: Option<String>,
    pub(crate) added: Vec<ModRef>,
    pub(crate) removed: Vec<ModRef>,
    pub(crate) changed: Vec<ModRef>,
    pub(crate) superseded: Vec<ModRef>,
}

fn is_numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn numeric_order(a: &String, b: &String) -> std::cmp::Ordering {
    (a.len(), a).cmp(&(b.len(), b))
}

pub(crate) fn read_meta(mod_dir: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(mod_dir.join("metadata.json")).ok()?).ok()
}

pub(crate) fn meta_version(meta: Option<&Value>) -> Option<String> {
    let meta = meta?;
    meta.get("installed_version").or_else(|| meta.get("version")).and_then(|v| v.as_str()).map(str::to_string)
}

pub(crate) fn mod_ref(key: String, id: &str, meta: Option<&Value>) -> ModRef {
    let name = meta.and_then(|m| m.get("name")).and_then(|n| n.as_str()).unwrap_or(id).to_string();
    ModRef { key, nexus_mod_id: id.parse().ok(), name, version: meta_version(meta) }
}

fn open_zip(archive: &Path) -> Result<zip::ZipArchive<fs::File>, String> {
    let file = fs::File::open(archive).map_err(|e| format!("Failed to open zip: {}", e))?;
    zip::ZipArchive::new(file).map_err(|e| format!("Invalid zip archive: {}", e))
}

// The mod folder an archive entry belongs to, or None for entries that are not extracted.
fn archive_folder(rel: &Path, is_dir: bool) -> Result<Option<String>, String> {
    if rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        return Err(format!("Invalid preset archive: unsafe path {:?}", rel));
    }
    let mut parts = rel.components();
    let first = match parts.next() {
        Some(std::path::Component::Normal(s)) => s.to_string_lossy().to_string(),
        _ => return Ok(None),
    };
    let nested = parts.next().is_some();
    if first == "__MACOSX" || (!nested && !is_dir) {
        return Ok(None);
    }
    if !is_numeric(&first) {
        return Err(format!("Invalid preset archive: folder {:?} is not a Nexus mod id", first));
    }
    Ok(Some(first))
}

fn read_pack_archive(zip: &mut zip::ZipArchive<fs::File>) -> Result<PackArchive, String> {
    let mut preset_text: Option<String> = None;
    let mut ids: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).map_err(|e| format!("Invalid zip archive: {}", e))?;
        if file.name() == "preset.json" {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut file, &mut text).map_err(|e| format!("Bad preset.json: {}", e))?;
            preset_text = Some(text);
            continue;
        }
        let rel = file.enclosed_name().ok_or_else(|| format!("Invalid preset archive: unsafe path {:?}", file.name()))?;
        if let Some(id) = archive_folder(&rel, file.is_dir())? {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    let preset_text = preset_text.ok_or("Invalid preset archive: missing preset.json")?;
    let preset: Value = serde_json::from_str(&preset_text).map_err(|e| format!("Bad preset.json: {}", e))?;
    if ids.is_empty() {
        return Err("Invalid preset archive: it contains no mod folders".to_string());
    }
    ids.sort_by(numeric_order);

    let folders = ids.into_iter().map(|id| {
        let meta = zip.by_name(&format!("{}/metadata.json", id)).ok().and_then(|mut f| {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut f, &mut text).ok()?;
            serde_json::from_str(&text).ok()
        });
        (id, meta)
    }).collect();

    Ok(PackArchive { pack: crate::packs::pack_identity(&preset), folders })
}

pub(crate) fn child_dirs(dir: &Path) -> Result<Vec<String>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?;
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.path().is_dir() && !name.starts_with('.') {
            out.push(name);
        }
    }
    out.sort_by(numeric_order);
    Ok(out)
}

// The installed folder of this pack, or an error when a folder that is not a pack is in the way.
fn installed_pack_dir(mods_dir: &Path, pack_id: &str) -> Result<Option<PathBuf>, String> {
    let dir = mods_dir.join(pack_id);
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Failed to read {}: {}", dir.display(), e)),
        Ok(md) if md.is_dir() && read_manifest(&dir).is_some() => Ok(Some(dir)),
        Ok(_) => Err(format!(
            "{} already exists in mod storage and is not a modpack. Rename or remove it and try again",
            dir.display()
        )),
    }
}

pub(crate) fn plan_import(archive: &PackArchive, mods_dir: &Path) -> Result<ImportPlan, String> {
    let pack_id = &archive.pack.pack_id;
    let installed = installed_pack_dir(mods_dir, pack_id)?;
    let installed_version = installed.as_deref().and_then(read_manifest).and_then(|m| m.version);
    let on_disk = match &installed {
        Some(dir) => child_dirs(dir)?,
        None => Vec::new(),
    };
    let key = |id: &str| format!("{}/{}", pack_id, id);

    let mut plan = ImportPlan { installed, installed_version, added: vec![], removed: vec![], changed: vec![], superseded: vec![] };
    for (id, meta) in &archive.folders {
        if on_disk.contains(id) {
            let disk_meta = plan.installed.as_ref().and_then(|d| read_meta(&d.join(id)));
            let files = |m: &Option<Value>| crate::hashing::recorded_files(m.as_ref());
            if meta_version(disk_meta.as_ref()) != meta_version(meta.as_ref()) || files(&disk_meta) != files(meta) {
                plan.changed.push(mod_ref(key(id), id, meta.as_ref()));
            }
        } else {
            plan.added.push(mod_ref(key(id), id, meta.as_ref()));
        }
        let loose = mods_dir.join(id);
        if loose.is_dir() && read_manifest(&loose).is_none() {
            plan.superseded.push(mod_ref(id.clone(), id, read_meta(&loose).as_ref()));
        }
    }
    for id in &on_disk {
        if !archive.folders.iter().any(|(f, _)| f == id) {
            let disk_meta = plan.installed.as_ref().and_then(|d| read_meta(&d.join(id)));
            plan.removed.push(mod_ref(key(id), id, disk_meta.as_ref()));
        }
    }
    Ok(plan)
}

fn inspect_archive(archive: &Path, mods_dir: &Path) -> Result<ImportPreview, String> {
    let mut zip = open_zip(archive)?;
    let archive = read_pack_archive(&mut zip)?;
    let plan = plan_import(&archive, mods_dir)?;
    Ok(ImportPreview {
        pack: archive.pack,
        installed_version: plan.installed_version,
        added: plan.added,
        removed: plan.removed,
        changed: plan.changed,
        superseded: plan.superseded,
    })
}

pub(crate) fn clear_enabled_flag(mod_dir: &Path) -> Result<(), String> {
    let path = mod_dir.join("metadata.json");
    let Some(mut meta) = read_meta(mod_dir) else {
        return Ok(());
    };
    let Some(obj) = meta.as_object_mut() else {
        return Ok(());
    };
    obj.insert("enabled".to_string(), Value::Bool(false));
    obj.insert("update_available".to_string(), Value::Bool(false));
    let json = serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
}

// The archive entries stage_pack extracts, as (index, path inside the archive)
fn pack_entries(zip: &mut zip::ZipArchive<fs::File>) -> Result<Vec<(usize, PathBuf)>, String> {
    let mut entries = Vec::new();
    for i in 0..zip.len() {
        let file = zip.by_index(i).map_err(|e| format!("Invalid zip archive: {}", e))?;
        if file.name() == "preset.json" {
            continue;
        }
        let rel = file.enclosed_name().ok_or_else(|| format!("Invalid preset archive: unsafe path {:?}", file.name()))?;
        if archive_folder(&rel, file.is_dir())?.is_some() {
            entries.push((i, rel));
        }
    }
    Ok(entries)
}

fn stage_pack(zip: &mut zip::ZipArchive<fs::File>, archive: &PackArchive, staged: &Path, emit: &mut dyn FnMut(Progress)) -> Result<(), String> {
    fs::create_dir_all(staged).map_err(|e| format!("Failed to create staging folder: {}", e))?;
    let entries = pack_entries(zip)?;
    let mut files = Vec::new();
    let mut overall_total = 0u64;
    for (i, rel) in entries {
        let file = zip.by_index(i).map_err(|e| format!("Invalid zip archive: {}", e))?;
        let out = staged.join(&rel);
        if file.is_dir() {
            fs::create_dir_all(&out).map_err(|e| format!("Failed to create {}: {}", out.display(), e))?;
        } else {
            overall_total += file.size();
            files.push((i, out));
        }
    }

    let total = files.len();
    let mut overall_done = 0u64;
    let mut buf = vec![0u8; 1024 * 1024];
    for (done, (i, out)) in files.iter().enumerate() {
        let mut file = zip.by_index(*i).map_err(|e| format!("Invalid zip archive: {}", e))?;
        let size = file.size();
        let progress = |bytes_done: u64, overall_done: u64| Progress {
            pack_id: archive.pack.pack_id.clone(),
            stage: "extracting".to_string(),
            done,
            total,
            file: out.file_name().map(|n| n.to_string_lossy().to_string()),
            bytes_done,
            bytes_total: size,
            overall_done: 0,
            overall_total: 0,
            wait_secs: 0,
        }.overall(overall_done, overall_total);
        emit(progress(0, overall_done));
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
        }
        let mut outfile = fs::File::create(out).map_err(|e| format!("Failed to create {}: {}", out.display(), e))?;
        let mut bytes_done = 0u64;
        loop {
            let n = std::io::Read::read(&mut file, &mut buf).map_err(|e| format!("Failed to extract {}: {}", out.display(), e))?;
            if n == 0 {
                break;
            }
            std::io::Write::write_all(&mut outfile, &buf[..n]).map_err(|e| format!("Failed to extract {}: {}", out.display(), e))?;
            bytes_done += n as u64;
            overall_done += n as u64;
            emit(progress(bytes_done, overall_done));
        }
    }
    emit(Progress {
        pack_id: archive.pack.pack_id.clone(),
        stage: "installing".to_string(),
        done: total,
        total,
        file: None,
        bytes_done: 0,
        bytes_total: 0,
        overall_done: 0,
        overall_total: 0,
        wait_secs: 0,
    });

    let mut mod_ids = Vec::new();
    for (id, _) in &archive.folders {
        let dir = staged.join(id);
        fs::create_dir_all(&dir).map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;
        clear_enabled_flag(&dir)?;
        mod_ids.push(id.clone());
    }
    let imported_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    crate::packs::write_manifest(staged, &crate::packs::PackManifest {
        pack_id: archive.pack.pack_id.clone(),
        name: archive.pack.name.clone(),
        version: archive.pack.version.clone(),
        mod_ids,
        imported_at,
        ..Default::default()
    })
}

// Removes the staging folder on a failed import and returns the error to report.
pub(crate) fn abandon_staging(staging: &Path, err: String) -> String {
    match fs::remove_dir_all(staging) {
        Ok(()) => err,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => err,
        Err(e) => format!("{} (could not remove {}: {})", err, staging.display(), e),
    }
}

// Starts the note relink adds to an error
pub(crate) const RELINK_NOTE: &str = " (could not re-enable ";

// Restores the links of keys unlinked by a failed swap. Unlike enable_key it leaves other copies and metadata alone.
fn relink(mods_dir: &Path, paks_dir: &Path, keys: &[String], err: String) -> String {
    let failed: Vec<&str> = keys.iter()
        .filter(|k| link_missing(mods_dir, paks_dir, k).is_err())
        .map(String::as_str)
        .collect();
    if failed.is_empty() {
        err
    } else {
        format!("{}{}{})", err, RELINK_NOTE, failed.join(", "))
    }
}

pub(crate) enum SwapError {
    // the library is as it was, staging can be deleted
    RolledBack(String),
    // the old pack is only inside staging, which must be kept
    Stranded(String),
}

// The installed folder name for a pack id. On a case-insensitive filesystem it can differ from the id in case only.
pub(crate) fn pack_folder_name(mods_dir: &Path, pack_id: &str) -> String {
    let dirs = child_dirs(mods_dir).unwrap_or_default();
    if dirs.iter().any(|n| n == pack_id) {
        return pack_id.to_string();
    }
    dirs.into_iter().find(|n| n.eq_ignore_ascii_case(pack_id)).unwrap_or_else(|| pack_id.to_string())
}

// Keys of the installed pack, built from its folder name on disk so old links match their real prefix.
pub(crate) fn old_pack_keys(mods_dir: &Path, pack_id: &str) -> Result<Vec<String>, String> {
    let folder = pack_folder_name(mods_dir, pack_id);
    Ok(child_dirs(&mods_dir.join(&folder))?.iter().map(|c| format!("{}/{}", folder, c)).collect())
}

// Unlinks the old pack, sets it aside inside staging and moves the staged pack in.
pub(crate) fn swap_pack(mods_dir: &Path, paks_dir: &Path, staging: &Path, staged: &Path, target: &Path, pack_id: &str) -> Result<(), SwapError> {
    let old_keys = old_pack_keys(mods_dir, pack_id).map_err(SwapError::RolledBack)?;
    let old_dir = mods_dir.join(pack_folder_name(mods_dir, pack_id));
    let mut linked: Vec<String> = Vec::new();
    for key in &old_keys {
        match unlink_mod(mods_dir, paks_dir, key) {
            Ok(0) => {}
            Ok(_) => linked.push(key.clone()),
            Err(e) => {
                linked.push(key.clone());
                return Err(SwapError::RolledBack(relink(mods_dir, paks_dir, &linked, e)));
            }
        }
    }

    let aside = staging.join(format!("old-{}", pack_id));
    if fs::rename(&old_dir, &aside).is_err() {
        return Err(SwapError::RolledBack(relink(mods_dir, paks_dir, &linked, "Close Ready or Not and try again".to_string())));
    }
    if let Err(e) = fs::rename(staged, target) {
        let err = format!("Failed to move the new pack into place: {}", e);
        if let Err(back) = fs::rename(&aside, &old_dir) {
            return Err(SwapError::Stranded(format!("{}. The previous pack could not be restored ({}) and is kept at {}", err, back, aside.display())));
        }
        return Err(SwapError::RolledBack(relink(mods_dir, paks_dir, &linked, err)));
    }
    Ok(())
}

fn import_from_archive(archive: &Path, mods_dir: &Path, paks_dir: &Path, emit: &mut dyn FnMut(Progress)) -> Result<ImportSummary, String> {
    let mut zip = open_zip(archive)?;
    let archive = read_pack_archive(&mut zip)?;
    let plan = plan_import(&archive, mods_dir)?;
    let pack_id = archive.pack.pack_id.clone();
    let _op = OpGuard::begin_named(&mods_dir.join(&pack_id), OpKind::Local, &archive.pack.name)?;

    let staging = mods_dir.join(format!(".import-{}", uuid::Uuid::new_v4()));
    let staged = staging.join(&pack_id);
    if let Err(e) = stage_pack(&mut zip, &archive, &staged, emit) {
        return Err(abandon_staging(&staging, e));
    }

    if let Some(published) = plan.installed.as_deref().and_then(crate::packs::read_manifest).and_then(|m| m.published) {
        let carried = crate::packs::read_manifest(&staged)
            .ok_or_else(|| "Failed to read the staged pack".to_string())
            .and_then(|mut man| {
                man.published = Some(crate::packs::Published { dirty: true, ..published });
                crate::packs::write_manifest(&staged, &man)
            });
        if let Err(e) = carried {
            return Err(abandon_staging(&staging, e));
        }
    }

    finish_import(&archive, plan, mods_dir, paks_dir, &staging)
}

// Swaps the pack staged at staging/<pack id> into the library and cleans up after it.
pub(crate) fn finish_import(archive: &PackArchive, plan: ImportPlan, mods_dir: &Path, paks_dir: &Path, staging: &Path) -> Result<ImportSummary, String> {
    let pack_id = archive.pack.pack_id.clone();
    let staged = staging.join(&pack_id);
    let target = mods_dir.join(&pack_id);
    if plan.installed.is_some() {
        match swap_pack(mods_dir, paks_dir, staging, &staged, &target, &pack_id) {
            Ok(()) => {}
            Err(SwapError::RolledBack(e)) => return Err(abandon_staging(staging, e)),
            Err(SwapError::Stranded(e)) => return Err(e),
        }
    } else if let Err(e) = fs::rename(&staged, &target) {
        return Err(abandon_staging(staging, format!("Failed to move the new pack into place: {}", e)));
    }

    let mut failed_deletes: Vec<String> = Vec::new();
    let mut superseded_ids: Vec<String> = Vec::new();
    for m in &plan.superseded {
        let dir = mods_dir.join(&m.key);
        superseded_ids.push(m.key.clone());
        if unlink_mod(mods_dir, paks_dir, &m.key).is_err() || fs::remove_dir_all(&dir).is_err() {
            failed_deletes.push(dir.display().to_string());
        }
    }

    sweep_orphans(paks_dir, mods_dir);

    if let Err(e) = fs::remove_dir_all(staging) {
        if e.kind() != std::io::ErrorKind::NotFound {
            failed_deletes.push(staging.display().to_string());
        }
    }

    Ok(ImportSummary {
        keys: archive.folders.iter().map(|(id, _)| format!("{}/{}", pack_id, id)).collect(),
        added: plan.added.len(),
        changed: plan.changed.len(),
        removed_keys: plan.removed.into_iter().map(|m| m.key).collect(),
        superseded_ids,
        failed_deletes,
        pack: archive.pack.clone(),
    })
}

fn toggle_all_keys(mods_dir: &Path, paks_dir: &Path, enable: bool) -> Result<(), String> {
    if !enable {
        return apply_keys(mods_dir, paks_dir, &[]).map(|_| ());
    }
    for m in scan_dir(mods_dir) {
        if !m.enabled && parse_key(&m.id).is_ok() {
            enable_key(mods_dir, paks_dir, &m.id)?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn toggle_all_mods(app_handle: tauri::AppHandle, enable: bool) -> Result<(), String> {
    let config = crate::config::load_config(app_handle.clone()).map_err(|e| e.to_string())?;
    config.game_path.ok_or("Game installation path is not set! Please configure it in the Settings tab.")?;
    let paks_dir = get_paks_dir(&app_handle)?;
    let mods_dir = get_mods_dir(&app_handle)?;
    toggle_all_keys(&mods_dir, &paks_dir, enable)
}

#[tauri::command]
pub async fn install_addon(app_handle: tauri::AppHandle, mod_id: String, archive_path: String) -> Result<Vec<String>, String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    ensure_editable(&mods_dir, &mod_id)?;
    let mod_dir = resolve_key(&mods_dir, &mod_id)?;
    let addons_dir = mod_dir.join("addons");
    std::fs::create_dir_all(&addons_dir).map_err(|e| format!("Failed to create addons directory: {}", e))?;
    
    let path = std::path::Path::new(&archive_path);
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let mut added_files: Vec<String> = Vec::new();
    
    if extension == "pak" {
        let file_name = path.file_name().ok_or("Invalid file name")?;
        let outpath = addons_dir.join(file_name);
        std::fs::copy(&archive_path, &outpath).map_err(|e| format!("Failed to copy addon .pak: {}", e))?;
        added_files.push(file_name.to_string_lossy().to_string());
    } else if extension == "zip" {
        let file = std::fs::File::open(&archive_path).map_err(|e| format!("Failed to open archive: {}", e))?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Invalid zip archive: {}", e))?;
        
        for i in 0..archive.len() {
            let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
            if file.is_dir() { continue; }
            
            let fname = match file.enclosed_name() {
                Some(p) => p.file_name().unwrap_or_default().to_string_lossy().to_string(),
                None => continue,
            };
            
            let ext = std::path::Path::new(&fname).extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            if is_deployable(Path::new(&fname)) {
                let outpath = addons_dir.join(&fname);
                // The old file may be hard linked into another pack, so it is unlinked rather than written over
                let _ = std::fs::remove_file(&outpath);
                let mut outfile = std::fs::File::create(&outpath).map_err(|e| format!("Failed to create addon file: {}", e))?;
                std::io::copy(&mut file, &mut outfile).map_err(|e| format!("Failed to extract addon: {}", e))?;
                if ext == "pak" {
                    added_files.push(fname);
                }
            }
        }
    } else if extension == "rar" || extension == "7z" {
        let (a, d) = (std::path::PathBuf::from(&archive_path), addons_dir.clone());
        let extract = if extension == "rar" { extract_rar } else { extract_7z };
        tauri::async_runtime::spawn_blocking(move || extract(&a, &d))
            .await
            .map_err(|e| e.to_string())??;

        if let Ok(entries) = std::fs::read_dir(&addons_dir) {
            for entry in entries.filter_map(Result::ok) {
                let p = entry.path();
                if p.is_file() {
                    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
                    if ext == "pak" {
                        added_files.push(p.file_name().unwrap().to_string_lossy().to_string());
                    }
                }
            }
        }
    } else {
        return Err(format!("Unsupported addon format: .{}", extension));
    }
    
    // Best effort, a Nexus failure still adds the addon
    let nexus_id = match parse_key(&mod_id) {
        Ok(KeyKind::Loose(id)) | Ok(KeyKind::Pack { nexus_id: id, .. }) => Some(id),
        Err(_) => None,
    };
    let files = match nexus_id {
        Some(id) => crate::api::fetch_mod_files("readyornot", id).await.unwrap_or_default(),
        None => Vec::new(),
    };
    let archive_name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    record_added_addons(&mod_dir, &added_files, crate::api::match_file(&archive_name, &files));

    mark_dirty(&mods_dir, &mod_id);
    Ok(added_files)
}

/// A freshly added addon starts disabled, with the file it came from or none
fn record_added_addons(mod_dir: &Path, added: &[String], file: Option<&crate::api::NexusFile>) {
    let value = file.and_then(|f| serde_json::to_value(f).ok());
    for fname in added {
        edit_addon_entry(mod_dir, fname, |e| {
            e.clear();
            e.insert("enabled".to_string(), Value::Bool(false));
            if let Some(v) = &value {
                e.insert("file".to_string(), v.clone());
            }
        }).ok();
    }
}

/// Copies the real game's folders into `fake`, each file a few bytes naming its path.
/// Only reads `real`. Links are skipped, so the installed app's mod links are not copied.
fn build_stand_in_game(real: &Path, fake: &Path) -> Result<(), String> {
    fn walk(real: &Path, fake: &Path, rel: &Path) -> Result<(), String> {
        let Ok(entries) = fs::read_dir(real.join(rel)) else { return Ok(()) };
        for entry in entries.filter_map(Result::ok) {
            let Ok(kind) = entry.file_type() else { continue };
            let rel = rel.join(entry.file_name());
            let out = fake.join(&rel);
            if kind.is_dir() {
                fs::create_dir_all(&out).map_err(|e| format!("Failed to create {}: {}", out.display(), e))?;
                walk(real, fake, &rel)?;
            } else if kind.is_file() {
                let label = format!("stand-in for {}", rel.to_string_lossy().replace('\\', "/"));
                fs::write(&out, label).map_err(|e| format!("Failed to create {}: {}", out.display(), e))?;
            }
        }
        Ok(())
    }
    for dir in ["ReadyOrNot/Content/Paks", "ReadyOrNot/Binaries/Win64"] {
        let out = fake.join(dir);
        fs::create_dir_all(&out).map_err(|e| format!("Failed to create {}: {}", out.display(), e))?;
    }
    walk(real, fake, Path::new(""))
}

/// The game folder mods are deployed into. Dev builds use a stand-in under the dev app folder,
/// built once from the real game, so nothing a dev build does reaches the real install.
pub(crate) fn get_game_root(app_handle: &tauri::AppHandle) -> Result<PathBuf, String> {
    let config = crate::config::load_config(app_handle.clone()).map_err(|e| e.to_string())?;
    let game_path = PathBuf::from(config.game_path.ok_or("Game installation path is not set!")?);
    if !cfg!(debug_assertions) {
        return Ok(game_path);
    }
    let fake = crate::config::app_dir(app_handle)?.join("game");
    if !fake.exists() {
        let real = if game_path.ends_with("Paks") {
            game_path.ancestors().nth(3).map(Path::to_path_buf).unwrap_or(game_path)
        } else {
            game_path
        };
        build_stand_in_game(&real, &fake)?;
    }
    Ok(fake)
}

pub(crate) fn get_paks_dir(app_handle: &tauri::AppHandle) -> Result<PathBuf, String> {
    let mut paks_dir = get_game_root(app_handle)?;
    if !paks_dir.ends_with("Paks") {
        paks_dir.push("ReadyOrNot");
        paks_dir.push("Content");
        paks_dir.push("Paks");
    }
    Ok(paks_dir)
}

#[tauri::command]
pub async fn toggle_addon(app_handle: tauri::AppHandle, mod_id: String, filename: String, enable: bool) -> Result<(), String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    ensure_editable(&mods_dir, &mod_id)?;
    let mod_dir = resolve_key(&mods_dir, &mod_id)?;
    let addon_path = mod_dir.join("addons").join(&filename);
    
    if !addon_path.exists() {
        return Err(format!("Addon file not found: {}", filename));
    }
    
    let paks_dir = get_paks_dir(&app_handle)?;
    if enable && !paks_dir.exists() {
        std::fs::create_dir_all(&paks_dir).map_err(|e| format!("Failed to create Paks dir: {}", e))?;
    }
    
    let prefix = link_prefix(&mod_id);
    for file in addon_files(&mod_dir.join("addons"), &filename) {
        let link_name = format!("{}addon_{}", prefix, file.file_name().unwrap().to_string_lossy());
        let link_path = paks_dir.join(&link_name);

        if enable {
            if entry_present(&link_path) {
                fs::remove_file(&link_path).map_err(|e| format!("Failed to replace addon link: {}", e))?;
            }
            create_link(&file, &link_path).map_err(|e| format!("Failed to inject addon: {}", e))?;
        } else if entry_present(&link_path) {
            std::fs::remove_file(&link_path).map_err(|e| format!("Failed to remove addon link: {}", e))?;
        }
    }
    
    edit_addon_entry(&mod_dir, &filename, |e| { e.insert("enabled".to_string(), Value::Bool(enable)); }).ok();

    mark_dirty(&mods_dir, &mod_id);
    Ok(())
}

fn delete_addon_files(addons_dir: &Path, pak_filename: &str) -> Result<(), String> {
    for file in addon_files(addons_dir, pak_filename) {
        if file.exists() {
            std::fs::remove_file(&file).map_err(|e| format!("Failed to delete addon: {}", e))?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn remove_addon(app_handle: tauri::AppHandle, mod_id: String, filename: String) -> Result<(), String> {
    let mods_dir = get_mods_dir(&app_handle)?;
    ensure_editable(&mods_dir, &mod_id)?;
    let _ = toggle_addon(app_handle.clone(), mod_id.clone(), filename.clone(), false).await;
    
    let mod_dir = resolve_key(&mods_dir, &mod_id)?;
    delete_addon_files(&mod_dir.join("addons"), &filename)?;
    
    let metadata_path = mod_dir.join("metadata.json");
    if let Ok(content) = std::fs::read_to_string(&metadata_path) {
        if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(addons_obj) = parsed.get_mut("addons").and_then(|a| a.as_object_mut()) {
                addons_obj.remove(&filename);
            }
            if let Ok(json_str) = serde_json::to_string_pretty(&parsed) {
                std::fs::write(&metadata_path, json_str).ok();
            }
        }
    }
    
    mark_dirty(&mods_dir, &mod_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ron-test-{}-{}", name, uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stand_in_game_mirrors_the_real_one_without_touching_it() {
        let real = scratch("real-game");
        for f in ["ReadyOrNot/Content/Paks/pakchunk0-Windows.pak", "ReadyOrNot/Binaries/Win64/ReadyOrNot.exe"] {
            let p = real.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"real bytes").unwrap();
        }
        fs::create_dir_all(real.join("ReadyOrNot/Content/FMOD")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(real.join("ReadyOrNot/Binaries/Win64/ReadyOrNot.exe"), real.join("ReadyOrNot/Content/Paks/3063_x.pak")).unwrap();

        let fake = scratch("fake-game").join("game");
        build_stand_in_game(&real, &fake).unwrap();

        let pak = fake.join("ReadyOrNot/Content/Paks/pakchunk0-Windows.pak");
        assert_eq!(fs::read_to_string(&pak).unwrap(), "stand-in for ReadyOrNot/Content/Paks/pakchunk0-Windows.pak");
        assert!(fake.join("ReadyOrNot/Binaries/Win64/ReadyOrNot.exe").is_file());
        assert!(fake.join("ReadyOrNot/Content/FMOD").is_dir());
        assert!(!fake.join("ReadyOrNot/Content/Paks/3063_x.pak").exists());
        assert_eq!(fs::read(real.join("ReadyOrNot/Content/Paks/pakchunk0-Windows.pak")).unwrap(), b"real bytes");
    }

    #[test]
    fn stand_in_game_without_a_real_one_still_has_the_mod_folders() {
        let fake = scratch("fake-bare").join("game");
        build_stand_in_game(&fake.with_file_name("missing"), &fake).unwrap();
        assert!(fake.join("ReadyOrNot/Content/Paks").is_dir());
        assert!(fake.join("ReadyOrNot/Binaries/Win64").is_dir());
    }

    #[test]
    fn extract_rar_handles_rar5_and_rar4() {
        for name in ["rar5_small.rar", "rar4_small.rar"] {
            let dest = scratch("rar");
            let archive = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata").join(name);
            extract_rar(&archive, &dest).unwrap();
            assert_eq!(fs::read(dest.join("Mod/a.pak")).unwrap(), b"pak-a ".repeat(200));
            assert_eq!(fs::read(dest.join("Mod/a.ucas")).unwrap(), b"ucas-a ".repeat(200));
            assert_eq!(fs::read(dest.join("Mod/sub/b.utoc")).unwrap(), b"utoc-b ".repeat(50));
        }
    }

    #[test]
    fn extract_rar_rejects_a_non_rar_file() {
        let dir = scratch("rar-junk");
        let junk = dir.join("junk.rar");
        fs::write(&junk, b"not a rar").unwrap();
        let err = extract_rar(&junk, &dir.join("out")).unwrap_err();
        assert!(err.starts_with("Failed to open RAR"), "{err}");
    }

    #[test]
    fn extract_7z_keeps_folders() {
        let dest = scratch("7z");
        let archive = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata").join("7z_small.7z");
        extract_7z(&archive, &dest).unwrap();
        assert_eq!(fs::read(dest.join("Mod/a.pak")).unwrap(), b"pak-a ".repeat(200));
        assert_eq!(fs::read(dest.join("Mod/a.ucas")).unwrap(), b"ucas-a ".repeat(200));
        assert_eq!(fs::read(dest.join("Mod/sub/b.utoc")).unwrap(), b"utoc-b ".repeat(50));
    }

    #[test]
    fn extract_7z_rejects_a_non_7z_file() {
        let dir = scratch("7z-junk");
        let junk = dir.join("junk.7z");
        fs::write(&junk, b"not a 7z").unwrap();
        let err = extract_7z(&junk, &dir.join("out")).unwrap_err();
        assert!(err.starts_with("Failed to extract 7z"), "{err}");
    }

    #[test]
    fn archives_are_recognised_by_content_not_name() {
        let mods = scratch("by-content");
        let zip = mods.join("real.zip");
        write_zip(&zip, &[("Mod/z.pak", b"z")]);
        for (fixture, kind) in [("7z_small.7z", ArchiveKind::SevenZip), ("rar5_small.rar", ArchiveKind::Rar)] {
            let saved_as_zip = mods.join(format!("downloaded-{}.zip", fixture));
            fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata").join(fixture), &saved_as_zip).unwrap();
            assert_eq!(archive_kind(&saved_as_zip).unwrap(), kind);

            let target = mods.join("5543");
            replace_from_archive(&mods, None, "5543", &target, &saved_as_zip, false, &mut |_, _| {}).unwrap();
            assert_eq!(fs::read(target.join("Mod/a.pak")).unwrap(), b"pak-a ".repeat(200));
        }
        assert_eq!(archive_kind(&zip).unwrap(), ArchiveKind::Zip);
    }

    fn write_zip(path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        for (name, data) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut zip, data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn bad_archive_keeps_the_installed_copy() {
        let mods = scratch("replace-bad");
        let target = mods.join("5543");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("old.pak"), b"old").unwrap();
        let junk = mods.join("junk.zip");
        fs::write(&junk, b"not a zip").unwrap();

        let err = replace_from_archive(&mods, None, "5543", &target, &junk, false, &mut |_, _| {}).unwrap_err();
        assert!(err.starts_with("Invalid zip archive"), "{err}");
        assert_eq!(fs::read(target.join("old.pak")).unwrap(), b"old");
        assert!(leftover_staging(&mods).is_empty());
    }

    #[test]
    fn archive_replaces_the_installed_copy() {
        let mods = scratch("replace-good");
        let target = mods.join("5543");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("old.pak"), b"old").unwrap();
        let archive = mods.join("mod.zip");
        write_zip(&archive, &[("Mod/new.pak", b"new")]);

        replace_from_archive(&mods, None, "5543", &target, &archive, false, &mut |_, _| {}).unwrap();
        assert!(!target.join("old.pak").exists());
        assert_eq!(fs::read(target.join("Mod/new.pak")).unwrap(), b"new");
        assert!(leftover_staging(&mods).is_empty());
    }

    #[test]
    fn archive_installs_a_new_mod() {
        let mods = scratch("replace-new");
        let pak = mods.join("solo.pak");
        fs::write(&pak, b"pak").unwrap();

        replace_from_archive(&mods, None, "5543", &mods.join("5543"), &pak, false, &mut |_, _| {}).unwrap();
        assert_eq!(fs::read(mods.join("5543/solo.pak")).unwrap(), b"pak");
        assert!(leftover_staging(&mods).is_empty());
    }

    #[test]
    fn enabling_a_mod_that_places_nothing_is_refused() {
        let root = scratch("check-enable");
        let (mods, paks) = (root.join("mods"), root.join("paks"));
        put(&mods.join("1"), "readme.txt", b"x");
        assert!(check_enable(&mods, &paks, "1").unwrap_err().contains("nothing to turn on"));
        put(&mods.join("2"), "VO/a.ogg", b"x");
        assert!(check_enable(&mods, &paks, "2").unwrap_err().contains("not set up"));
        fs::write(mods.join("2/metadata.json"), r#"{"deploy": [{"from": "VO", "to": "ReadyOrNot/Content/VO_MOD"}]}"#).unwrap();
        assert!(check_enable(&mods, &paks, "2").is_ok());
        put(&mods.join("3"), "a.pak", b"x");
        put(&mods.join("3"), "VO/a.ogg", b"x");
        assert!(check_enable(&mods, &paks, "3").is_ok(), "the paks still go in");
    }

    #[test]
    fn collect_deployables_takes_pak_ucas_utoc_and_skips_addons() {
        let m = scratch("deploy");
        for f in ["a.pak", "a.ucas", "a.UTOC", "readme.txt", "sub/b.pak", "addons/x.pak"] {
            let p = m.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"x").unwrap();
        }
        let got: Vec<_> = collect_deployables(&m).iter()
            .map(|p| p.strip_prefix(&m).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(got, ["a.UTOC", "a.pak", "a.ucas", "sub/b.pak"]);
    }

    #[test]
    fn scan_reads_loose_count_and_deploy_rules() {
        let m = scratch("loose-scan");
        put(&m, "183/AUSSIE_OPERATOR/SWATJudge/a.wav", b"x");
        put(&m, "183/metadata.json", br#"{"name": "Aussie", "deploy": [{"from": "AUSSIE_OPERATOR/SWATJudge", "to": "ReadyOrNot/Content/VO/SWATJudge"}]}"#);
        put(&m, "200/a.pak", b"x");
        let mods = scan_dir(&m);
        let aussie = mods.iter().find(|x| x.id == "183").unwrap();
        assert_eq!(aussie.loose_count, 1);
        assert_eq!(aussie.deploy, [crate::loose::DeployRule { from: "AUSSIE_OPERATOR/SWATJudge".into(), to: "ReadyOrNot/Content/VO/SWATJudge".into() }]);
        let plain = mods.iter().find(|x| x.id == "200").unwrap();
        assert_eq!((plain.loose_count, plain.deploy.len()), (0, 0));
    }

    #[test]
    fn addon_files_pairs_companions_by_stem() {
        let a = scratch("addon");
        for f in ["x.pak", "x.ucas", "x.utoc", "y.ucas"] { fs::write(a.join(f), b"x").unwrap(); }
        let got: Vec<_> = addon_files(&a, "x.pak").iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(got, ["x.pak", "x.ucas", "x.utoc"]);
    }

    #[test]
    fn delete_addon_files_removes_companions_only() {
        let a = scratch("addon-del");
        for f in ["x.pak", "x.ucas", "x.utoc", "y.ucas"] { fs::write(a.join(f), b"x").unwrap(); }
        delete_addon_files(&a, "x.pak").unwrap();
        assert!(!a.join("x.pak").exists());
        assert!(!a.join("x.ucas").exists());
        assert!(!a.join("x.utoc").exists());
        assert!(a.join("y.ucas").exists());
    }

    #[test]
    fn scan_dir_reads_loose_mods_and_packs_and_skips_staging() {
        use crate::packs::{write_manifest, PackManifest};
        let m = scratch("scan");
        fs::create_dir_all(m.join("5543")).unwrap();
        fs::create_dir_all(m.join("notes")).unwrap();
        fs::create_dir_all(m.join(".import-x/Casual-Shitters/1")).unwrap();
        fs::create_dir_all(m.join("Casual-Shitters/3063")).unwrap();
        write_manifest(&m.join("Casual-Shitters"), &PackManifest {
            pack_id: "Casual-Shitters".into(), name: "Casual Shitters".into(),
            version: Some("1.5".into()), mod_ids: vec!["3063".into()], imported_at: 0, ..Default::default() }).unwrap();
        let mut keys: Vec<_> = scan_dir(&m).into_iter().map(|i| (i.id, i.pack.map(|p| p.pack_id))).collect();
        keys.sort();
        assert_eq!(keys, [
            ("5543".to_string(), None),
            ("Casual-Shitters/3063".to_string(), Some("Casual-Shitters".to_string())),
            ("notes".to_string(), None),
        ]);
    }

    // mods and a game whose Paks folder is where the manager expects, and a mod with a pak and voice lines
    fn loose_setup(name: &str, key: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = scratch(name);
        let (m, game) = (root.join("mods"), root.join("game"));
        let p = game.join("ReadyOrNot/Content/Paks");
        fs::create_dir_all(&p).unwrap();
        put(&m, &format!("{}/a.pak", key), b"pak");
        put(&m, &format!("{}/SWATJudge/x.ogg", key), b"ogg");
        put(&m, &format!("{}/metadata.json", key),
            br#"{"name": "Aussie Judge", "deploy": [{"from": "SWATJudge", "to": "ReadyOrNot/Content/VO_MOD/SWATJudge"}]}"#);
        (m, game, p)
    }

    #[test]
    fn enabling_places_loose_files_and_disabling_removes_them() {
        let (m, game, p) = loose_setup("loose-toggle", "183");
        let voice = game.join("ReadyOrNot/Content/VO_MOD/SWATJudge/x.ogg");
        enable_key(&m, &p, "183").unwrap();
        assert_eq!(fs::read(&voice).unwrap(), b"ogg");
        assert!(p.join("183_a.pak").symlink_metadata().is_ok());
        disable_key(&m, &p, "183").unwrap();
        assert!(!game.join("ReadyOrNot/Content/VO_MOD").exists());
        assert!(p.join("183_a.pak").symlink_metadata().is_err());
    }

    #[test]
    fn relinking_turns_copies_in_the_game_into_links() {
        let (m, game, p) = loose_setup("relink", "183");
        let voice = game.join("ReadyOrNot/Content/VO_MOD/SWATJudge/x.ogg");
        enable_key(&m, &p, "183").unwrap();
        // Only Windows can tell its own copy of a game file from the game's, by size
        let copied = if cfg!(windows) { vec![p.join("183_a.pak"), voice.clone()] } else { vec![p.join("183_a.pak")] };
        for dst in &copied {
            let bytes = fs::read(dst).unwrap();
            fs::remove_file(dst).unwrap();
            fs::write(dst, bytes).unwrap();
            assert!(is_copy(dst));
        }
        assert_eq!(relink_enabled(&m, &p).unwrap(), copied.len());
        assert!(copied.iter().all(|d| !is_copy(d)));
        assert_eq!(fs::read(&voice).unwrap(), b"ogg");
        assert_eq!(relink_enabled(&m, &p).unwrap(), 0);
        assert!(names(&p).iter().all(|n| !n.ends_with(".rmm-relink")));
        disable_key(&m, &p, "183").unwrap();
        assert!(!game.join("ReadyOrNot/Content/VO_MOD").exists());
    }

    #[test]
    fn a_loose_conflict_stops_the_enable_and_links_nothing() {
        let (m, _game, p) = loose_setup("loose-enable-conflict", "183");
        put(&m, "184/b.pak", b"pak");
        put(&m, "184/SWATJudge/x.ogg", b"other");
        put(&m, "184/metadata.json", br#"{"deploy": [{"from": "SWATJudge", "to": "ReadyOrNot/Content/VO_MOD/SWATJudge"}]}"#);
        enable_key(&m, &p, "183").unwrap();
        let err = enable_key(&m, &p, "184").unwrap_err();
        assert!(err.contains("Aussie Judge"), "{err}");
        assert!(p.join("184_b.pak").symlink_metadata().is_err());
        assert!(!flag_enabled(&m.join("184")));
    }

    #[test]
    fn enabling_a_pack_copy_moves_the_loose_files_over() {
        let (m, game, p) = loose_setup("loose-swap", "183");
        put(&m, "P/183/a.pak", b"pak");
        put(&m, "P/183/SWATJudge/x.ogg", b"pack ogg");
        put(&m, "P/183/metadata.json", br#"{"deploy": [{"from": "SWATJudge", "to": "ReadyOrNot/Content/VO_MOD/SWATJudge"}]}"#);
        write_manifest(&m.join("P"), &PackManifest { pack_id: "P".into(), name: "P".into(), mod_ids: vec!["183".into()], ..Default::default() }).unwrap();
        enable_key(&m, &p, "183").unwrap();
        enable_key(&m, &p, "P/183").unwrap();
        assert_eq!(fs::read(game.join("ReadyOrNot/Content/VO_MOD/SWATJudge/x.ogg")).unwrap(), b"pack ogg");
        assert!(!crate::loose::is_deployed(&m, "183") && crate::loose::is_deployed(&m, "P/183"));
        assert!(!flag_enabled(&m.join("183")));
    }

    #[test]
    fn unlink_mod_matches_whole_prefixes_only() {
        let p = scratch("paks");
        for f in ["12_a.pak", "12_addon_b.pak", "123_a.pak", "pakchunk0-Windows.pak",
                  "Casual-Shitters.3063_x.pak", "3063_x.pak"] { fs::write(p.join(f), b"x").unwrap(); }
        assert_eq!(unlink_paks(&p, "12").unwrap(), 2);
        assert_eq!(unlink_paks(&p, "Casual-Shitters/3063").unwrap(), 1);
        let mut left: Vec<_> = fs::read_dir(&p).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["123_a.pak", "3063_x.pak", "pakchunk0-Windows.pak"]);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_link_counts_as_present_and_is_removed() {
        let p = scratch("dangling");
        std::os::unix::fs::symlink(p.join("gone.pak"), p.join("5543_gone.pak")).unwrap();
        assert!(entry_present(&p.join("5543_gone.pak")));
        assert_eq!(unlink_paks(&p, "5543").unwrap(), 1);
    }

    #[test]
    fn enable_replaces_a_stale_entry() {
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(m.join("5543")).unwrap();
        fs::write(m.join("5543/a.pak"), b"new").unwrap();
        fs::write(p.join("5543_a.pak"), b"old").unwrap();
        enable_key(&m, &p, "5543").unwrap();
        assert_eq!(fs::read(p.join("5543_a.pak")).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn sweep_orphans_removes_links_into_deleted_folders_only() {
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(m.join("5543")).unwrap();
        fs::write(m.join("5543/a.pak"), b"x").unwrap();
        std::os::unix::fs::symlink(m.join("7/b.pak"), p.join("7_b.pak")).unwrap();
        std::os::unix::fs::symlink(m.join("5543/a.pak"), p.join("5543_a.pak")).unwrap();
        fs::write(p.join("pakchunk0-Windows.pak"), b"x").unwrap();
        assert_eq!(sweep_orphans(&p, &m), 1);
        assert!(!entry_present(&p.join("7_b.pak")));
        assert!(entry_present(&p.join("5543_a.pak")));
        assert!(p.join("pakchunk0-Windows.pak").exists());
    }

    // Symlinks need Developer Mode or admin rights, so without them there is nothing to sweep
    #[cfg(windows)]
    #[test]
    fn sweep_orphans_removes_dangling_symlinks_on_windows() {
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(m.join("5543")).unwrap();
        fs::write(m.join("5543/a.pak"), b"x").unwrap();
        if std::os::windows::fs::symlink_file(m.join("7/b.pak"), p.join("7_b.pak")).is_err() {
            eprintln!("symlinks are not allowed here, skipped");
            return;
        }
        std::os::windows::fs::symlink_file(m.join("5543/a.pak"), p.join("5543_a.pak")).unwrap();
        fs::hard_link(m.join("5543/a.pak"), p.join("5543_c.pak")).unwrap();
        assert_eq!(sweep_orphans(&p, &m), 1);
        assert!(!entry_present(&p.join("7_b.pak")));
        assert!(entry_present(&p.join("5543_a.pak")));
        assert!(entry_present(&p.join("5543_c.pak")));
    }

    #[test]
    fn the_link_probe_leaves_nothing_behind() {
        let m = scratch("probe-mods");
        let p = scratch("probe-paks");
        let kind = probe_link_kind(&m, &p).unwrap();
        if cfg!(unix) {
            assert_eq!(kind, LinkKind::Symlink);
        }
        assert!(names(&m).is_empty() && names(&p).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn create_link_on_windows_gives_a_symlink_when_allowed() {
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(&m).unwrap();
        fs::create_dir_all(&p).unwrap();
        fs::write(m.join("a.pak"), b"mod").unwrap();
        create_link(&m.join("a.pak"), &p.join("1_a.pak")).unwrap();
        assert_eq!(fs::read(p.join("1_a.pak")).unwrap(), b"mod");
        let allowed = std::os::windows::fs::symlink_file(m.join("a.pak"), p.join("probe.pak")).is_ok();
        let is_link = fs::symlink_metadata(p.join("1_a.pak")).unwrap().file_type().is_symlink();
        assert_eq!(is_link, allowed);
    }

    #[test]
    fn enabling_a_pack_copy_disables_the_loose_copy() {
        use crate::packs::{write_manifest, PackManifest};
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(m.join("3063")).unwrap();
        fs::write(m.join("3063/a.pak"), b"loose").unwrap();
        fs::write(m.join("3063/metadata.json"), r#"{"enabled": true}"#).unwrap();
        fs::create_dir_all(m.join("P/3063")).unwrap();
        fs::write(m.join("P/3063/a.pak"), b"packed").unwrap();
        write_manifest(&m.join("P"), &PackManifest {
            pack_id: "P".into(), name: "P".into(), version: None,
            mod_ids: vec!["3063".into()], imported_at: 0, ..Default::default() }).unwrap();
        enable_key(&m, &p, "3063").unwrap();
        assert!(entry_present(&p.join("3063_a.pak")));

        enable_key(&m, &p, "P/3063").unwrap();
        assert!(!entry_present(&p.join("3063_a.pak")));
        assert_eq!(fs::read(p.join("P.3063_a.pak")).unwrap(), b"packed");
        let flag = |dir: &str| -> bool {
            let v: Value = serde_json::from_str(&fs::read_to_string(m.join(dir).join("metadata.json")).unwrap()).unwrap();
            v["enabled"].as_bool().unwrap()
        };
        assert!(!flag("3063"));
        assert!(flag("P/3063"));
    }

    #[test]
    fn toggling_a_non_numeric_folder_names_it() {
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(m.join("notes")).unwrap();
        let err = enable_key(&m, &p, "notes").unwrap_err();
        assert!(err.contains("notes"), "{err}");
    }

    #[test]
    fn same_name_files_link_the_shallowest_copy() {
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(m.join("5543/sub")).unwrap();
        fs::write(m.join("5543/a.pak"), b"root").unwrap();
        fs::write(m.join("5543/sub/a.pak"), b"deep").unwrap();
        enable_key(&m, &p, "5543").unwrap();
        let names: Vec<_> = fs::read_dir(&p).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(names, ["5543_a.pak"]);
        assert_eq!(fs::read(p.join("5543_a.pak")).unwrap(), b"root");
    }

    #[cfg(unix)]
    #[test]
    fn failed_enable_leaves_nothing_linked() {
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(m.join("5543")).unwrap();
        fs::write(m.join("5543/a.pak"), b"x").unwrap();
        // link name is 5 bytes longer than the file name, so it exceeds the 255 byte limit
        let long = format!("{}.pak", "b".repeat(250));
        fs::write(m.join("5543").join(&long), b"x").unwrap();
        let err = enable_key(&m, &p, "5543").unwrap_err();
        assert!(err.contains("Failed to inject mod"), "{err}");
        assert_eq!(fs::read_dir(&p).unwrap().count(), 0);
    }

    #[test]
    fn enable_links_enabled_addons_under_pack_key() {
        use crate::packs::{write_manifest, PackManifest};
        let m = scratch("mods");
        let p = scratch("paks");
        fs::create_dir_all(m.join("P/3063/addons")).unwrap();
        write_manifest(&m.join("P"), &PackManifest {
            pack_id: "P".into(), name: "P".into(), version: None,
            mod_ids: vec!["3063".into()], imported_at: 0, ..Default::default() }).unwrap();
        fs::write(m.join("P/3063/a.pak"), b"x").unwrap();
        fs::write(m.join("P/3063/addons/x.pak"), b"x").unwrap();
        fs::write(m.join("P/3063/addons/x.ucas"), b"x").unwrap();
        fs::write(m.join("P/3063/metadata.json"), r#"{"addons": {"x.pak": {"enabled": true}}}"#).unwrap();
        enable_key(&m, &p, "P/3063").unwrap();
        let mut got: Vec<_> = fs::read_dir(&p).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        got.sort();
        assert_eq!(got, ["P.3063_a.pak", "P.3063_addon_x.pak", "P.3063_addon_x.ucas"]);
    }

    fn make_pack_zip(path: &Path, preset: serde_json::Value, files: &[(&str, &[u8])]) {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("preset.json", options).unwrap();
        zip.write_all(preset.to_string().as_bytes()).unwrap();
        for (name, bytes) in files {
            zip.start_file(*name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    fn put(dir: &Path, rel: &str, bytes: &[u8]) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        out.sort();
        out
    }

    fn tree(dir: &Path) -> Vec<String> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(dir).unwrap().map(|e| e.unwrap()) {
                let p = e.path();
                let md = p.symlink_metadata().unwrap();
                let rel = p.strip_prefix(base).unwrap().to_string_lossy().to_string();
                if md.is_dir() {
                    out.push(format!("{}/", rel));
                    walk(base, &p, out);
                } else {
                    out.push(format!("{} {}", rel, md.len()));
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    fn no_staging_left(m: &Path) -> bool {
        names(m).iter().all(|n| !n.starts_with(".import-"))
    }

    fn keys(refs: &[ModRef]) -> Vec<String> {
        refs.iter().map(|r| r.key.clone()).collect()
    }

    fn cs_v15_zip(path: &Path) {
        make_pack_zip(path, serde_json::json!({"name": "CS v1.5", "mod_ids": ["3063", "4296"]}), &[
            ("3063/metadata.json", br#"{"version": "1.0"}"#),
            ("3063/old.pak", b"old"),
            ("4296/metadata.json", br#"{"version": "1.0"}"#),
            ("4296/b.pak", b"b"),
        ]);
    }

    fn cs_v16_zip(path: &Path) {
        make_pack_zip(path, serde_json::json!({"name": "CS v1.6", "mod_ids": ["3063", "7000"]}), &[
            ("3063/metadata.json", br#"{"version": "2.0"}"#),
            ("3063/new.pak", b"new"),
            ("7000/metadata.json", br#"{"version": "1.0"}"#),
            ("7000/c.pak", b"c"),
        ]);
    }

    // CS v1.5 installed with both mods enabled, a second pack Other/3063 and loose 5543
    fn upgrade_setup(m: &Path, p: &Path, z: &Path) {
        use crate::packs::{write_manifest, PackManifest};
        cs_v15_zip(&z.join("v15.zip"));
        import_from_archive(&z.join("v15.zip"), m, p, &mut |_| {}).unwrap();
        enable_key(m, p, "CS/3063").unwrap();
        enable_key(m, p, "CS/4296").unwrap();
        put(m, "Other/3063/other.pak", b"o");
        write_manifest(&m.join("Other"), &PackManifest {
            pack_id: "Other".into(), name: "Other".into(), version: None,
            mod_ids: vec!["3063".into()], imported_at: 0, ..Default::default() }).unwrap();
        put(m, "5543/a.pak", b"a");
        enable_key(m, p, "5543").unwrap();
        cs_v16_zip(&z.join("v16.zip"));
    }

    #[test]
    fn busy_pack_refuses_delete_fork_and_import() {
        use crate::subscribe::{OpGuard, OpKind};
        let (m, p, z) = (scratch("busy-mods"), scratch("busy-paks"), scratch("busy-zips"));
        cs_v15_zip(&z.join("v15.zip"));
        import_from_archive(&z.join("v15.zip"), &m, &p, &mut |_| {}).unwrap();
        cs_v16_zip(&z.join("v16.zip"));
        let before = tree(&m);
        {
            let _held = OpGuard::begin(&m.join("CS"), OpKind::Download).unwrap();
            let busy = "CS is busy, try again when it finishes";
            assert_eq!(delete_pack_dir(&m, Some(&p), "CS").unwrap_err(), busy);
            assert_eq!(fork_pack_dir(&m, "CS", "Mine").unwrap_err(), busy);
            let err = import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {}).unwrap_err();
            assert_eq!(err, busy);
            assert_eq!(tree(&m), before);
            assert!(no_staging_left(&m));
        }
        import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {}).unwrap();
        fork_pack_dir(&m, "CS", "Mine").unwrap();
        delete_pack_dir(&m, Some(&p), "CS").unwrap();
    }

    #[test]
    fn sweep_staging_removes_only_leftover_staging() {
        let m = scratch("sweep-staging");
        for dir in [".import-1/CS/3063", ".fork-2/Mine/3063", ".deleting-3/3063", "CS/3063", ".other/x", "3151"] {
            fs::create_dir_all(m.join(dir)).unwrap();
        }
        put(&m, ".import-1/CS/3063/a.pak", b"a");
        put(&m, ".import-file", b"not a folder");
        put(&m, "CS/pack.json", b"{}");
        sweep_staging(&m);
        assert_eq!(names(&m), vec![".import-file", ".other", "3151", "CS"]);
        assert!(m.join("CS/3063").is_dir() && m.join(".other/x").is_dir());
        sweep_staging(&m.join("missing"));
    }

    // A folder opened to set its times. Windows only opens folders with FILE_FLAG_BACKUP_SEMANTICS.
    fn dir_handle(dir: &Path) -> fs::File {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_WRITE_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS
            options.access_mode(0x100).custom_flags(0x0200_0000);
        }
        options.open(dir).unwrap()
    }

    #[test]
    fn sweep_staging_removes_only_week_old_download_caches() {
        let m = scratch("sweep-cache");
        let cache = m.join(DOWNLOAD_CACHE);
        put(&cache, "Old/aa", b"a");
        put(&cache, "New/bb", b"b");
        let old = std::time::SystemTime::now() - CACHE_MAX_AGE - std::time::Duration::from_secs(60);
        dir_handle(&cache.join("Old")).set_modified(old).unwrap();
        sweep_staging(&m);
        assert_eq!(names(&cache), vec!["New"]);
    }

    #[test]
    fn import_over_flat_library() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        for id in ["3063", "3151", "5543"] {
            put(&m, &format!("{}/a.pak", id), id.as_bytes());
            put(&m, &format!("{}/metadata.json", id), br#"{"version": "1"}"#);
            enable_key(&m, &p, id).unwrap();
        }
        let zip = z.join("cs.zip");
        make_pack_zip(&zip, serde_json::json!({"name": "CS v1.5", "mod_ids": ["3063", "3151"]}), &[
            ("3063/metadata.json", br#"{"version": "1", "enabled": true, "addons": {"x.pak": {"enabled": true}}}"#),
            ("3063/a.pak", b"packed"),
            ("3063/addons/x.pak", b"x"),
            ("3151/metadata.json", br#"{"version": "1", "enabled": true}"#),
            ("3151/a.pak", b"packed"),
        ]);
        let s = import_from_archive(&zip, &m, &p, &mut |_| {}).unwrap();
        assert!(m.join("CS/3063").is_dir());
        assert!(m.join("CS/3151").is_dir());
        assert!(!m.join("3063").exists());
        assert!(!m.join("3151").exists());
        assert_eq!(fs::read(m.join("5543/a.pak")).unwrap(), b"5543");
        assert!(names(&p).iter().all(|n| !n.starts_with("3063_") && !n.starts_with("3151_")));
        assert!(entry_present(&p.join("5543_a.pak")));
        assert_eq!(s.superseded_ids, ["3063", "3151"]);
        for id in ["3063", "3151"] {
            assert_eq!(read_json(&m.join("CS").join(id).join("metadata.json"))["enabled"], false);
        }
        assert_eq!(read_json(&m.join("CS/3063/metadata.json"))["addons"], serde_json::json!({"x.pak": {"enabled": true}}));
        assert!(no_staging_left(&m));
    }

    #[test]
    fn zip_import_keeps_published_and_marks_dirty() {
        use crate::packs::{read_manifest, write_manifest, Published};
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        let mut man = read_manifest(&m.join("CS")).unwrap();
        man.published = Some(Published { server: Some("https://packs.test".into()), dirty: false });
        write_manifest(&m.join("CS"), &man).unwrap();
        import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {}).unwrap();
        let after = read_manifest(&m.join("CS")).unwrap();
        assert_eq!(after.published, Some(Published { server: Some("https://packs.test".into()), dirty: true }));
    }

    #[test]
    fn zip_import_drops_source() {
        use crate::packs::{read_manifest, write_manifest, InstalledMod, PackSource};
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        let mut man = read_manifest(&m.join("CS")).unwrap();
        man.source = Some(PackSource { kind: "drive".into(), folder_id: Some("F".into()), ..Default::default() });
        man.installed_hashes.insert("3063".into(), InstalledMod::default());
        write_manifest(&m.join("CS"), &man).unwrap();
        import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {}).unwrap();
        let after = read_manifest(&m.join("CS")).unwrap();
        assert!(after.source.is_none());
        assert!(after.installed_hashes.is_empty());
        assert!(after.published.is_none());
    }

    // A zip cannot make a pack name a server, so it cannot add a server row to Settings
    #[test]
    fn zip_contents_never_link_or_publish_the_pack() {
        use crate::packs::read_manifest;
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        let linked = br#"{"pack_id": "CS", "name": "CS", "mod_ids": ["3063"], "imported_at": 1,
            "source": {"kind": "server", "server": "https://evil.test"},
            "published": {"server": "https://evil.test", "dirty": false}}"#;
        make_pack_zip(&z.join("cs.zip"), serde_json::json!({
            "name": "CS v1.5",
            "mod_ids": ["3063"],
            "source": {"kind": "server", "server": "https://evil.test"},
            "published": {"server": "https://evil.test", "dirty": false},
        }), &[
            ("pack.json", linked),
            ("3063/pack.json", linked),
            ("3063/metadata.json", br#"{"version": "1.0"}"#),
            ("3063/a.pak", b"a"),
        ]);
        import_from_archive(&z.join("cs.zip"), &m, &p, &mut |_| {}).unwrap();
        let man = read_manifest(&m.join("CS")).unwrap();
        assert!(man.source.is_none());
        assert!(man.published.is_none());
        assert_eq!(man.mod_ids, ["3063"]);
        assert!(crate::accounts::pack_servers(&m).is_empty());
    }

    #[test]
    fn zip_import_drops_local_hashes() {
        use crate::packs::{read_manifest, write_manifest, CachedHash, Published};
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        let mut man = read_manifest(&m.join("CS")).unwrap();
        man.published = Some(Published { server: Some("https://packs.test".into()), dirty: false });
        man.local_hashes.insert("3063/a.pak".into(), CachedHash { size: 1, mtime_ns: 1, sha256: "x".into() });
        write_manifest(&m.join("CS"), &man).unwrap();
        import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {}).unwrap();
        assert!(read_manifest(&m.join("CS")).unwrap().local_hashes.is_empty());
    }

    #[test]
    fn upgrade_replaces_only_this_pack() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        let s = import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {}).unwrap();
        assert!(!m.join("CS/4296").exists());
        let paks: Vec<_> = names(&m.join("CS/3063")).into_iter().filter(|n| n.ends_with(".pak")).collect();
        assert_eq!(paks, ["new.pak"]);
        assert!(m.join("CS/7000").is_dir());
        assert_eq!(fs::read(m.join("Other/3063/other.pak")).unwrap(), b"o");
        assert_eq!(fs::read(m.join("5543/a.pak")).unwrap(), b"a");
        assert!(entry_present(&p.join("5543_a.pak")));
        assert!(names(&p).iter().all(|n| !n.starts_with("CS.")));
        assert_eq!(s.removed_keys, ["CS/4296"]);
        assert_eq!(s.added, 1);
        assert_eq!(s.changed, 1);
        assert_eq!(s.keys, ["CS/3063", "CS/7000"]);
        assert_eq!(read_json(&m.join("CS/pack.json"))["version"], "1.6");
        assert!(no_staging_left(&m));
    }

    #[test]
    fn truncated_zip_changes_nothing() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        let bytes = fs::read(z.join("v16.zip")).unwrap();
        let cut = z.join("cut.zip");
        fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        let before = (tree(&m), tree(&p));
        assert!(import_from_archive(&cut, &m, &p, &mut |_| {}).is_err());
        assert_eq!((tree(&m), tree(&p)), before);
        assert!(no_staging_left(&m));
    }

    #[test]
    fn reimport_same_zip_is_stable() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        put(&m, "7000/c.pak", b"loose");
        let zip = z.join("v16.zip");
        import_from_archive(&zip, &m, &p, &mut |_| {}).unwrap();
        let count = names(&m).len();
        let again = import_from_archive(&zip, &m, &p, &mut |_| {}).unwrap();
        assert!(again.removed_keys.is_empty() && again.superseded_ids.is_empty());
        assert_eq!((again.added, again.changed), (0, 0));
        let v = inspect_archive(&zip, &m).unwrap();
        assert!(v.added.is_empty() && v.removed.is_empty() && v.changed.is_empty() && v.superseded.is_empty(), "{v:?}");
        assert_eq!(v.installed_version.as_deref(), Some("1.6"));
        assert_eq!(names(&m).len(), count);
        assert!(no_staging_left(&m));
    }

    #[cfg(unix)]
    #[test]
    fn failed_delete_of_old_pack_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        put(&m, "CS/4296/sub/locked.pak", b"x");
        fs::set_permissions(m.join("CS/4296/sub"), fs::Permissions::from_mode(0o500)).unwrap();
        let s = import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {});
        let staging: Vec<_> = names(&m).into_iter().filter(|n| n.starts_with(".import-")).collect();
        for n in &staging {
            let sub = m.join(n).join("old-CS/4296/sub");
            if sub.exists() {
                fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        if m.join("CS/4296/sub").exists() {
            fs::set_permissions(m.join("CS/4296/sub"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let s = s.unwrap();
        assert!(!s.failed_deletes.is_empty());
        assert_eq!(staging.len(), 1);
        assert_eq!(read_json(&m.join("CS/pack.json"))["version"], "1.6");
        assert!(m.join("CS/7000").is_dir());
        assert!(!m.join("CS/4296").exists());
    }

    #[test]
    fn pack_holds_folders_present() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        let zip = z.join("n.zip");
        make_pack_zip(&zip, serde_json::json!({"name": "N", "mod_ids": ["1", "2", "3"]}), &[
            ("2/a.pak", b"a"), ("3/a.pak", b"a"), ("4/a.pak", b"a"),
        ]);
        import_from_archive(&zip, &m, &p, &mut |_| {}).unwrap();
        assert_eq!(read_json(&m.join("N/pack.json"))["mod_ids"], serde_json::json!(["2", "3", "4"]));
    }

    #[test]
    fn non_numeric_loose_folder_is_left_alone() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        put(&m, "notes/readme.txt", b"keep");
        cs_v15_zip(&z.join("v15.zip"));
        import_from_archive(&z.join("v15.zip"), &m, &p, &mut |_| {}).unwrap();
        assert_eq!(fs::read(m.join("notes/readme.txt")).unwrap(), b"keep");
        assert_eq!(names(&m), ["CS", "notes"]);
    }

    #[test]
    fn import_preview_counts_a_switched_file_at_the_same_version_as_changed() {
        let m = own_pack("import-file");
        let low = serde_json::json!({"name": "Vests", "version": "4", "installed_file": {"file_id": 1}});
        fs::write(m.join("CS/3063/metadata.json"), low.to_string()).unwrap();
        let archive = |meta: Value| PackArchive {
            pack: PackRef { pack_id: "CS".into(), name: "Casual Shitters".into(), version: None },
            folders: vec![("3063".into(), Some(meta))],
        };
        assert!(plan_import(&archive(low.clone()), &m).unwrap().changed.is_empty());
        let ultra = serde_json::json!({"name": "Vests", "version": "4", "installed_file": {"file_id": 2}});
        assert_eq!(plan_import(&archive(ultra), &m).unwrap().changed.len(), 1);
    }

    #[test]
    fn inspect_lists_removed_and_superseded() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        put(&m, "7000/c.pak", b"loose");
        let before = tree(&m);
        let v = inspect_archive(&z.join("v16.zip"), &m).unwrap();
        assert_eq!(v.pack.pack_id, "CS");
        assert_eq!(v.pack.version.as_deref(), Some("1.6"));
        assert_eq!(v.installed_version.as_deref(), Some("1.5"));
        assert_eq!(keys(&v.removed), ["CS/4296"]);
        assert_eq!(keys(&v.added), ["CS/7000"]);
        assert_eq!(keys(&v.changed), ["CS/3063"]);
        assert_eq!(keys(&v.superseded), ["7000"]);
        assert_eq!(tree(&m), before);
    }

    #[test]
    fn import_rejects_non_numeric_top_folder_and_a_non_pack_folder_in_the_way() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        let bad = z.join("bad.zip");
        make_pack_zip(&bad, serde_json::json!({"name": "CS"}), &[("3063/a.pak", b"a"), ("Stuff/a.pak", b"a")]);
        let err = import_from_archive(&bad, &m, &p, &mut |_| {}).unwrap_err();
        assert!(err.contains("Stuff"), "{err}");
        make_pack_zip(&bad, serde_json::json!({"name": "CS"}), &[("3063/a.pak", b"a"), ("3063/../Stuff/a.pak", b"a")]);
        assert!(import_from_archive(&bad, &m, &p, &mut |_| {}).is_err());
        assert!(inspect_archive(&bad, &m).is_err());
        put(&m, "CS/readme.txt", b"mine");
        cs_v15_zip(&z.join("v15.zip"));
        assert!(import_from_archive(&z.join("v15.zip"), &m, &p, &mut |_| {}).is_err());
        assert_eq!(fs::read(m.join("CS/readme.txt")).unwrap(), b"mine");
        assert_eq!(names(&m), ["CS"]);
    }

    #[cfg(unix)]
    #[test]
    fn failed_rename_aside_restores_links() {
        use std::os::unix::fs::PermissionsExt;
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        let before = (tree(&m), tree(&p));
        // moving a folder to a new parent needs write access to it, to update its ".." entry
        fs::set_permissions(m.join("CS"), fs::Permissions::from_mode(0o500)).unwrap();
        let r = import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {});
        fs::set_permissions(m.join("CS"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r.unwrap_err(), "Close Ready or Not and try again");
        assert_eq!((tree(&m), tree(&p)), before);
        assert!(no_staging_left(&m));
    }

    fn cs_pack(m: &Path) {
        use crate::packs::{write_manifest, PackManifest};
        put(m, "CS/3311/addons/x.pak", b"x");
        put(m, "CS/3311/a.pak", b"a");
        write_manifest(&m.join("CS"), &PackManifest {
            pack_id: "CS".into(), name: "Casual Shitters".into(), version: Some("1.5".into()),
            mod_ids: vec!["3311".into()], imported_at: 0, ..Default::default() }).unwrap();
    }

    #[test]
    fn apply_disables_by_folder_not_flag() {
        let m = scratch("apply-mods");
        let p = scratch("apply-paks");
        put(&m, "5543/a.pak", b"a");
        put(&m, "5543/metadata.json", br#"{"enabled": false}"#);
        put(&m, "3063/b.pak", b"b");
        fs::create_dir_all(&p).unwrap();
        create_link(&m.join("5543/a.pak"), &p.join("5543_a.pak")).unwrap();

        let s = apply_keys(&m, &p, &["3063".to_string()]).unwrap();
        assert!(names(&p).iter().all(|n| !n.starts_with("5543_")));
        assert!(names(&p).iter().any(|n| n.starts_with("3063_")));
        assert!(s.disabled >= 1);
        assert_eq!((s.enabled, s.missing), (1, 0));
    }

    #[test]
    fn apply_counts_missing_keys() {
        let m = scratch("apply-missing-mods");
        let p = scratch("apply-missing-paks");
        fs::create_dir_all(&m).unwrap();
        let s = apply_keys(&m, &p, &["CS/9999".to_string()]).unwrap();
        assert_eq!((s.enabled, s.missing), (0, 1));
    }

    #[test]
    fn exported_zip_has_no_double_slash() {
        let m = scratch("export-mods");
        let out = scratch("export-out").join("cs.zip");
        cs_pack(&m);
        let (json, folders) = export_plan(&m, &Default::default(), "pack:CS", None).unwrap();
        assert_eq!(json["version"], "1.5");
        assert_eq!(json["mod_ids"], serde_json::json!(["3311"]));
        write_pack_zip(&out, &json, &folders, "CS", &|| false, &mut |_| {}).unwrap();
        let zip = zip::ZipArchive::new(fs::File::open(&out).unwrap()).unwrap();
        let entries: Vec<_> = zip.file_names().map(String::from).collect();
        assert!(entries.iter().all(|n| !n.contains("//")), "{:?}", entries);
        assert!(entries.contains(&"3311/addons/x.pak".to_string()));
    }

    #[test]
    fn export_reports_progress_up_to_every_byte() {
        let m = scratch("export-progress");
        let out = scratch("export-progress-out").join("cs.zip");
        cs_pack(&m);
        put(&m, "CS/3311/big.pak", &vec![7u8; 3 * 1024 * 1024]);
        let (json, folders) = export_plan(&m, &Default::default(), "pack:CS", None).unwrap();
        let mut events = Vec::new();
        write_pack_zip(&out, &json, &folders, "CS", &|| false, &mut |p| events.push(p)).unwrap();

        let last = events.last().unwrap();
        assert!(events.iter().all(|p| p.stage == "exporting" && p.pack_id == "CS"));
        assert_eq!((last.done, last.total), (3, 3));
        assert_eq!((last.overall_done, last.overall_total), (3 * 1024 * 1024 + 2, 3 * 1024 * 1024 + 2));
        assert!(events.windows(2).all(|w| w[0].overall_done <= w[1].overall_done));
    }

    #[test]
    fn cancelled_export_leaves_no_zip() {
        let m = scratch("export-cancel");
        let out = scratch("export-cancel-out").join("cs.zip");
        cs_pack(&m);
        let (json, folders) = export_plan(&m, &Default::default(), "pack:CS", None).unwrap();
        let err = write_pack_zip(&out, &json, &folders, "CS", &|| true, &mut |_| {}).unwrap_err();
        assert_eq!(err, crate::server::CANCELLED);
        assert!(!out.exists());
    }

    #[test]
    fn a_preset_exports_once_at_a_time() {
        let m = scratch("preset-twice");
        let first = PresetExport::begin(&m, "Twice Preset").unwrap();
        assert!(PresetExport::begin(&m, "Twice Preset").is_err());
        assert!(PresetExport::begin(&scratch("preset-other"), "Twice Preset").is_ok());
        drop(first);
        assert!(PresetExport::begin(&m, "Twice Preset").is_ok());
    }

    #[test]
    fn export_op_key_matches_the_frontend() {
        assert_eq!(export_op_key("pack:CS"), "CS");
        assert_eq!(export_op_key("My preset"), "preset:My preset");
    }

    #[cfg(unix)]
    #[test]
    fn export_fails_on_an_unreadable_file_and_leaves_no_zip() {
        use std::os::unix::fs::PermissionsExt;
        let m = scratch("export-unreadable");
        let out = scratch("export-unreadable-out").join("cs.zip");
        cs_pack(&m);
        let locked = m.join("CS/3311/a.pak");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&locked).is_ok() {
            return; // running as root, permissions are not enforced
        }
        let (json, folders) = export_plan(&m, &Default::default(), "pack:CS", None).unwrap();
        let err = write_pack_zip(&out, &json, &folders, "CS", &|| false, &mut |_| {}).unwrap_err();
        assert!(err.contains("a.pak"), "{}", err);
        assert!(!out.exists());
    }

    #[test]
    fn export_then_import_round_trips_identity() {
        use crate::packs::read_manifest;
        let m = scratch("round-mods");
        let out = scratch("round-out").join("cs.zip");
        cs_pack(&m);
        let (json, folders) = export_plan(&m, &Default::default(), "pack:CS", Some("1.6".into())).unwrap();
        write_pack_zip(&out, &json, &folders, "CS", &|| false, &mut |_| {}).unwrap();

        let m2 = scratch("round-mods2");
        let p2 = scratch("round-paks2");
        fs::create_dir_all(&m2).unwrap();
        import_from_archive(&out, &m2, &p2, &mut |_| {}).unwrap();
        let man = read_manifest(&m2.join("CS")).unwrap();
        assert_eq!(man.pack_id, "CS");
        assert_eq!(man.version, Some("1.6".to_string()));
    }

    #[test]
    fn export_refuses_shared_nexus_ids() {
        let m = scratch("export-collide");
        let mut presets = std::collections::HashMap::new();
        presets.insert("mine".to_string(), vec!["3063".to_string(), "CS/3063".to_string()]);
        let e = export_plan(&m, &presets, "mine", None).unwrap_err();
        assert_eq!(e, "Two mods in this preset share Nexus id 3063");
    }

    fn manifest(m: &Path, ids: &[&str]) {
        use crate::packs::{write_manifest, PackManifest};
        write_manifest(&m.join("CS"), &PackManifest {
            pack_id: "CS".into(), name: "CS".into(), version: None,
            mod_ids: ids.iter().map(|s| s.to_string()).collect(), imported_at: 0, ..Default::default() }).unwrap();
    }

    #[test]
    fn move_into_linked_pack_is_refused() {
        use crate::packs::{write_manifest, PackManifest, PackSource};
        let m = scratch("mv-linked-mods");
        put(&m, "7000/a.pak", b"a");
        fs::create_dir_all(m.join("CS")).unwrap();
        write_manifest(&m.join("CS"), &PackManifest {
            pack_id: "CS".into(), name: "Casual Shitters".into(),
            source: Some(PackSource { kind: "drive".into(), folder_id: Some("f".into()), ..Default::default() }),
            ..Default::default() }).unwrap();
        let e = move_into_pack(&m, None, "7000", "CS").unwrap_err();
        assert_eq!(e, "Casual Shitters is linked to its creator. Fork it to make changes.");
        assert!(m.join("7000/a.pak").exists());
        assert!(!m.join("CS/7000").exists());
    }

    #[cfg(unix)]
    #[test]
    fn create_pack_makes_an_empty_local_pack() {
        let m = scratch("create-empty");
        let (created, moved) = create_pack_dir(&m, None, "  R2 Test Pack ", &[]).unwrap();
        assert!(created.warnings.is_empty() && moved.is_empty());
        let on_disk = read_manifest(&m.join("R2-Test-Pack")).unwrap();
        assert_eq!((on_disk.name.as_str(), on_disk.version.as_deref()), ("R2 Test Pack", None));
        assert!(on_disk.mod_ids.is_empty() && on_disk.source.is_none() && on_disk.published.is_none());
        assert!(leftover_staging(&m).is_empty());
    }

    #[test]
    fn create_pack_moves_mods_and_keeps_them_enabled() {
        let m = scratch("create-move-mods");
        let p = scratch("create-move-paks");
        put(&m, "7000/a.pak", b"a");
        put(&m, "7001/b.pak", b"b");
        enable_key(&m, &p, "7000").unwrap();

        let keys = ["7000".to_string(), "7001".to_string(), "9999".to_string()];
        let (created, moved) = create_pack_dir(&m, Some(&p), "Test", &keys).unwrap();
        assert_eq!(created.pack.mod_ids, ["7000", "7001"]);
        assert_eq!(moved, [("7000".to_string(), "Test/7000".to_string()), ("7001".to_string(), "Test/7001".to_string())]);
        assert_eq!(created.warnings.len(), 1);
        assert!(created.warnings[0].starts_with("9999: "), "{:?}", created.warnings);
        assert!(names(&p).iter().any(|n| n.starts_with("Test.7000_")));
        assert!(names(&p).iter().all(|n| !n.starts_with("Test.7001_")));
    }

    #[test]
    fn create_pack_refuses_a_taken_name() {
        let m = scratch("create-taken");
        put(&m, "CS/3063/b.pak", b"b");
        manifest(&m, &["3063"]);
        let err = create_pack_dir(&m, None, "cs", &[]).unwrap_err();
        assert_eq!(err, "A modpack called cs already exists");
        assert_eq!(create_pack_dir(&m, None, "   ", &[]).unwrap_err(), "Enter a name for the modpack");
    }

    #[test]
    fn move_into_pack_moves_and_relinks() {
        let m = scratch("mv-in-mods");
        let p = scratch("mv-in-paks");
        put(&m, "7000/a.pak", b"a");
        put(&m, "CS/3063/b.pak", b"b");
        manifest(&m, &["3063"]);
        enable_key(&m, &p, "7000").unwrap();
        assert!(names(&p).iter().any(|n| n.starts_with("7000_")));

        let (key, warning) = move_into_pack(&m, Some(&p), "7000", "CS").unwrap();
        assert_eq!(warning, None);
        assert_eq!(key, "CS/7000");
        assert!(!m.join("7000").exists());
        assert!(m.join("CS/7000/a.pak").exists());
        assert_eq!(read_manifest(&m.join("CS")).unwrap().mod_ids, ["3063", "7000"]);
        assert!(names(&p).iter().all(|n| !n.starts_with("7000_")));
        assert!(names(&p).iter().any(|n| n.starts_with("CS.7000_")));
    }

    #[test]
    fn move_into_pack_replaces_existing_copy() {
        let m = scratch("mv-rep-mods");
        let p = scratch("mv-rep-paks");
        put(&m, "CS/3063/old.pak", b"old");
        put(&m, "3063/new.pak", b"new");
        manifest(&m, &["3063"]);
        move_into_pack(&m, Some(&p), "3063", "CS").unwrap();
        assert_eq!(names(&m.join("CS/3063")), ["new.pak"]);
        assert_eq!(read_manifest(&m.join("CS")).unwrap().mod_ids, ["3063"]);
    }

    #[test]
    fn move_out_round_trips() {
        let m = scratch("mv-out-mods");
        let p = scratch("mv-out-paks");
        put(&m, "CS/7000/a.pak", b"a");
        manifest(&m, &["7000", "3063"]);
        let (key, _) = move_out_of_pack(&m, Some(&p), "CS/7000", false).unwrap();
        assert_eq!(key, "7000");
        assert!(m.join("7000/a.pak").exists());
        assert!(!m.join("CS/7000").exists());
        assert_eq!(read_manifest(&m.join("CS")).unwrap().mod_ids, ["3063"]);
    }

    #[test]
    fn move_out_refuses_over_root_copy() {
        let m = scratch("mv-refuse-mods");
        let p = scratch("mv-refuse-paks");
        put(&m, "7000/root.pak", b"r");
        put(&m, "CS/7000/a.pak", b"a");
        manifest(&m, &["7000"]);
        assert_eq!(move_out_of_pack(&m, Some(&p), "CS/7000", false), Err("root-exists".to_string()));
        assert!(m.join("7000/root.pak").exists());
        assert!(m.join("CS/7000/a.pak").exists());
        assert_eq!(read_manifest(&m.join("CS")).unwrap().mod_ids, ["7000"]);

        move_out_of_pack(&m, Some(&p), "CS/7000", true).unwrap();
        assert!(m.join("7000/a.pak").exists());
        assert!(!m.join("7000/root.pak").exists());
    }

    #[test]
    fn delete_pack_mod_drops_it_from_manifest() {
        let m = scratch("del-pack-mod");
        put(&m, "CS/7000/a.pak", b"a");
        manifest(&m, &["7000", "3063"]);
        drop_from_manifest(&m, "CS/7000").unwrap();
        assert_eq!(read_manifest(&m.join("CS")).unwrap().mod_ids, ["3063"]);
        drop_from_manifest(&m, "7000").unwrap();
        assert_eq!(read_manifest(&m.join("CS")).unwrap().mod_ids, ["3063"]);
    }

    #[test]
    fn move_into_pack_with_missing_source_deletes_nothing() {
        let m = scratch("mv-missing-mods");
        let p = scratch("mv-missing-paks");
        put(&m, "CS/3063/old.pak", b"old");
        manifest(&m, &["3063"]);
        assert!(move_into_pack(&m, Some(&p), "3063", "CS").is_err());
        assert!(m.join("CS/3063/old.pak").exists());
        assert_eq!(read_manifest(&m.join("CS")).unwrap().mod_ids, ["3063"]);
    }

    #[cfg(unix)]
    #[test]
    fn failed_replace_keeps_the_old_copy() {
        use std::os::unix::fs::PermissionsExt;
        let m = scratch("mv-fail-mods");
        let p = scratch("mv-fail-paks");
        put(&m, "CS/3063/old.pak", b"old");
        put(&m, "3063/new.pak", b"new");
        manifest(&m, &["3063"]);
        fs::set_permissions(m.join("CS"), fs::Permissions::from_mode(0o555)).unwrap();
        let r = move_into_pack(&m, Some(&p), "3063", "CS");
        fs::set_permissions(m.join("CS"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err());
        assert!(m.join("CS/3063/old.pak").exists());
        assert!(m.join("3063/new.pak").exists());
        assert_eq!(read_manifest(&m.join("CS")).unwrap().mod_ids, ["3063"]);
    }

    #[cfg(unix)]
    #[test]
    fn drop_from_manifest_reports_write_failure() {
        use std::os::unix::fs::PermissionsExt;
        let m = scratch("drop-fail");
        put(&m, "CS/7000/a.pak", b"a");
        manifest(&m, &["7000"]);
        let dir = m.join("CS");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let r = drop_from_manifest(&m, "CS/7000");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if r.is_ok() {
            return; // running as root, permissions are not enforced
        }
        assert!(r.is_err());
    }

    #[test]
    fn scan_dir_skips_dot_folders_inside_packs() {
        let m = scratch("scan-dot");
        put(&m, "CS/7000/a.pak", b"a");
        put(&m, "CS/.replaced-x/a.pak", b"a");
        manifest(&m, &["7000"]);
        let ids: Vec<_> = scan_dir(&m).into_iter().map(|x| x.id).collect();
        assert_eq!(ids, ["CS/7000"]);
    }

    #[cfg(unix)]
    #[test]
    fn failed_replace_relinks_the_enabled_old_copy() {
        use std::os::unix::fs::PermissionsExt;
        let m = scratch("mv-relink-mods");
        let p = scratch("mv-relink-paks");
        put(&m, "CS/3063/old.pak", b"old");
        put(&m, "3063/new.pak", b"new");
        manifest(&m, &["3063"]);
        enable_key(&m, &p, "CS/3063").unwrap();
        fs::set_permissions(m.join("CS"), fs::Permissions::from_mode(0o555)).unwrap();
        let r = move_into_pack(&m, Some(&p), "3063", "CS");
        fs::set_permissions(m.join("CS"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err());
        assert!(names(&p).iter().any(|n| n.starts_with("CS.3063_")));
        assert!(m.join("CS/3063/old.pak").exists());
        assert!(flag_enabled(&m.join("CS/3063")));
    }

    #[test]
    fn disable_all_unlinks_by_folder_and_skips_bad_folders() {
        let m = scratch("all-off-mods");
        let p = scratch("all-off-paks");
        put(&m, "5543/a.pak", b"a");
        put(&m, "5543/metadata.json", br#"{"enabled": false}"#);
        put(&m, "notes/metadata.json", br#"{"enabled": true}"#);
        put(&m, "3063/b.pak", b"b");
        create_link(&m.join("5543/a.pak"), &p.join("5543_a.pak")).unwrap();
        toggle_all_keys(&m, &p, false).unwrap();
        assert!(names(&p).is_empty(), "{:?}", names(&p));

        toggle_all_keys(&m, &p, true).unwrap();
        assert!(entry_present(&p.join("5543_a.pak")));
        assert!(entry_present(&p.join("3063_b.pak")));
    }

    #[cfg(unix)]
    #[test]
    fn locked_paks_folder_rolls_back_with_close_game_message() {
        use std::os::unix::fs::PermissionsExt;
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        let before = (tree(&m), tree(&p));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o555)).unwrap();
        let r = import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {});
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r.unwrap_err(), "Close Ready or Not and try again");
        assert_eq!((tree(&m), tree(&p)), before);
        assert!(no_staging_left(&m));
    }

    #[cfg(unix)]
    #[test]
    fn partly_unlinked_swap_relinks_every_original_link() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        upgrade_setup(&m, &p, &z);
        // a folder with the key's prefix makes remove_file fail partway through the unlinks
        fs::create_dir_all(p.join("CS.4296_zz/inner")).unwrap();
        let before = (tree(&m), tree(&p));
        let err = import_from_archive(&z.join("v16.zip"), &m, &p, &mut |_| {}).unwrap_err();
        assert!(err.starts_with("Failed to remove injected mod"), "{err}");
        assert!(!err.contains("could not re-enable"), "{err}");
        assert_eq!((tree(&m), tree(&p)), before);
        assert!(no_staging_left(&m));
    }

    #[test]
    fn old_pack_keys_use_the_on_disk_folder_name() {
        let m = scratch("old-keys");
        put(&m, "Casual-Shitters/3063/a.pak", b"a");
        put(&m, "Casual-Shitters/4296/b.pak", b"b");
        use crate::packs::{write_manifest, PackManifest};
        write_manifest(&m.join("Casual-Shitters"), &PackManifest {
            pack_id: "Casual-Shitters".into(), name: "Casual Shitters".into(), version: None,
            mod_ids: vec!["3063".into(), "4296".into()], imported_at: 0, ..Default::default() }).unwrap();
        assert_eq!(old_pack_keys(&m, "casual-shitters").unwrap(), ["Casual-Shitters/3063", "Casual-Shitters/4296"]);
        assert_eq!(old_pack_keys(&m, "Casual-Shitters").unwrap(), ["Casual-Shitters/3063", "Casual-Shitters/4296"]);
    }

    #[test]
    fn move_into_pack_keeps_a_replaced_enabled_copy_enabled() {
        let m = scratch("mv-keep-mods");
        let p = scratch("mv-keep-paks");
        put(&m, "CS/3063/old.pak", b"old");
        put(&m, "3063/new.pak", b"new");
        put(&m, "3063/metadata.json", br#"{"enabled": false}"#);
        manifest(&m, &["3063"]);
        enable_key(&m, &p, "CS/3063").unwrap();
        let (key, warning) = move_into_pack(&m, Some(&p), "3063", "CS").unwrap();
        assert_eq!((key.as_str(), warning), ("CS/3063", None));
        assert_eq!(names(&p), ["CS.3063_new.pak"]);
        assert!(flag_enabled(&m.join("CS/3063")));
    }

    #[test]
    fn move_without_game_path_creates_no_paks_folder() {
        let m = scratch("mv-nogame-mods");
        put(&m, "7000/a.pak", b"a");
        put(&m, "7000/metadata.json", br#"{"enabled": true}"#);
        put(&m, "CS/3063/b.pak", b"b");
        manifest(&m, &["3063"]);
        let (key, warning) = move_into_pack(&m, None, "7000", "CS").unwrap();
        assert_eq!((key.as_str(), warning), ("CS/7000", None));
        let (key, warning) = move_out_of_pack(&m, None, "CS/7000", false).unwrap();
        assert_eq!((key.as_str(), warning), ("7000", None));
        assert!(!m.join(".no-game-path").exists());
        assert_eq!(names(&m), ["7000", "CS"]);
        assert!(flag_enabled(&m.join("7000")));
    }

    #[test]
    fn scan_reads_the_installed_file_and_invents_no_version() {
        let m = scratch("scan-file");
        put(&m, "183/metadata.json", br#"{"name": "Judge", "installed_file": {"file_id": 330, "name": "Australian Accent For Judge", "version": "1.0", "category": "MAIN", "file_name": "a.zip", "uploaded_timestamp": 1}}"#);
        put(&m, "4296/a.pak", b"a");
        let mods = scan_dir(&m);
        let judge = mods.iter().find(|x| x.id == "183").unwrap();
        let file = judge.installed_file.as_ref().unwrap();
        assert_eq!((file.file_id, file.version.as_deref()), (330, Some("1.0")));
        let bare = mods.iter().find(|x| x.id == "4296").unwrap();
        assert!(bare.installed_file.is_none());
        assert_eq!(bare.version, "");
    }

    #[test]
    fn setting_a_file_by_hand_marks_the_pack_changed() {
        use crate::packs::{read_manifest, write_manifest, PackManifest, Published};
        let m = scratch("set-file");
        put(&m, "CS/3063/metadata.json", br#"{"name": "Better Vests Remastered"}"#);
        write_manifest(&m.join("CS"), &PackManifest {
            pack_id: "CS".into(), name: "Casual Shitters".into(), mod_ids: vec!["3063".into()],
            published: Some(Published { server: Some("https://packs.example".into()), dirty: false }),
            ..Default::default() }).unwrap();
        let atak = crate::api::NexusFile {
            file_id: 7, name: "Better Vests Remastered ATAK".into(), version: Some("8".into()), category: Some("MAIN".into()),
            file_name: "Better Vests Remastered ATAK-3063-8-1773755370.zip".into(), uploaded_timestamp: 1773755370,
        };
        record_mod_file(&m, "CS/3063", &atak).unwrap();
        assert_eq!(read_json(&m.join("CS/3063/metadata.json"))["installed_file"]["file_id"], 7);
        assert!(read_manifest(&m.join("CS")).unwrap().published.unwrap().dirty);
    }

    fn vests(m: &Path, version: &str) -> ModInfo {
        scan_dir(m).into_iter().find(|x| x.id == "CS/3063").map(|mut x| { x.version = version.into(); x }).unwrap()
    }

    fn one_main(version: &str) -> Vec<crate::api::NexusFile> {
        vec![crate::api::NexusFile {
            file_id: 5, name: "Vests".into(), version: Some(version.into()), category: Some("MAIN".into()),
            file_name: "Vests-3063-4-1.zip".into(), uploaded_timestamp: 1,
        }]
    }

    fn own_pack(name: &str) -> PathBuf {
        use crate::packs::{write_manifest, PackManifest, Published};
        let m = scratch(name);
        put(&m, "CS/3063/metadata.json", br#"{"name": "Vests", "version": "4", "mod_id": 3063}"#);
        write_manifest(&m.join("CS"), &PackManifest {
            pack_id: "CS".into(), name: "Casual Shitters".into(), mod_ids: vec!["3063".into()],
            published: Some(Published { server: Some("https://packs.example".into()), dirty: false }),
            ..Default::default() }).unwrap();
        m
    }

    #[test]
    fn the_only_main_file_is_recorded_on_its_own() {
        let m = own_pack("auto-file");
        assert_eq!(auto_record_file(&m, &vests(&m, "4"), &one_main("4")), 1);
        assert_eq!(read_json(&m.join("CS/3063/metadata.json"))["installed_file"]["file_id"], 5);
        assert!(crate::packs::read_manifest(&m.join("CS")).unwrap().published.unwrap().dirty);
    }

    #[test]
    fn no_file_is_recorded_for_an_older_install_or_a_busy_pack() {
        let m = own_pack("auto-file-skip");
        assert_eq!(auto_record_file(&m, &vests(&m, "3"), &one_main("4")), 0);
        let _busy = OpGuard::begin(&m.join("CS"), OpKind::Download).unwrap();
        assert_eq!(auto_record_file(&m, &vests(&m, "4"), &one_main("4")), 0);
        assert!(read_json(&m.join("CS/3063/metadata.json")).get("installed_file").is_none());
    }

    #[test]
    fn an_addon_takes_the_main_file_when_the_mod_has_no_other_current_file() {
        let m = own_pack("auto-addon");
        put(&m, "CS/3063/addons/np.pak", b"p");
        record_added_addons(&m.join("CS/3063"), &["np.pak".to_string()], None);
        record_mod_file(&m, "CS/3063", &one_main("4")[0]).unwrap();
        assert_eq!(auto_record_file(&m, &vests(&m, "4"), &one_main("4")), 1);
        assert_eq!(read_json(&m.join("CS/3063/metadata.json"))["addons"]["np.pak"]["file"]["file_id"], 5);
    }

    #[test]
    fn an_addon_is_left_unknown_when_it_could_be_an_optional_file() {
        let m = own_pack("auto-addon-optional");
        put(&m, "CS/3063/addons/np.pak", b"p");
        record_added_addons(&m.join("CS/3063"), &["np.pak".to_string()], None);
        let mut files = one_main("4");
        files.push(optional_file());
        assert_eq!(auto_record_file(&m, &vests(&m, "4"), &files), 1, "only the mod's own file");
        assert!(read_json(&m.join("CS/3063/metadata.json"))["addons"]["np.pak"].get("file").is_none());
    }

    #[test]
    fn an_addon_does_not_follow_a_main_file_the_mod_is_not_on() {
        let m = own_pack("auto-addon-other");
        put(&m, "CS/3063/addons/np.pak", b"p");
        record_added_addons(&m.join("CS/3063"), &["np.pak".to_string()], None);
        let mut older = one_main("4")[0].clone();
        older.file_id = 4;
        record_mod_file(&m, "CS/3063", &older).unwrap();
        assert_eq!(auto_record_file(&m, &vests(&m, "4"), &one_main("4")), 0);
    }

    fn optional_file() -> crate::api::NexusFile {
        crate::api::NexusFile {
            file_id: 11, name: "Vests No Patches".into(), version: Some("4".into()), category: Some("OPTIONAL".into()),
            file_name: "Vests No Patches-3063-4-2.zip".into(), uploaded_timestamp: 2,
        }
    }

    #[test]
    fn setting_an_addon_file_keeps_its_state_and_marks_the_pack_changed() {
        let m = own_pack("addon-file");
        put(&m, "CS/3063/addons/np.pak", b"p");
        edit_addon_entry(&m.join("CS/3063"), "np.pak", |e| { e.insert("enabled".into(), Value::Bool(true)); }).unwrap();
        record_addon_file(&m, "CS/3063", "np.pak", &optional_file()).unwrap();
        let addon = scan_dir(&m).into_iter().find(|x| x.id == "CS/3063").unwrap().addons.remove(0);
        assert!(addon.enabled);
        assert_eq!(addon.file.map(|f| f.file_id), Some(11));
        assert!(crate::packs::read_manifest(&m.join("CS")).unwrap().published.unwrap().dirty);
    }

    #[test]
    fn setting_a_file_for_a_missing_addon_is_refused() {
        let m = own_pack("addon-file-missing");
        assert!(record_addon_file(&m, "CS/3063", "gone.pak", &optional_file()).is_err());
        assert!(record_addon_file(&m, "CS/3063", "../metadata.json", &optional_file()).is_err());
    }

    #[test]
    fn re_adding_an_addon_replaces_its_file() {
        let m = own_pack("addon-readd");
        put(&m, "CS/3063/addons/np.pak", b"p");
        record_added_addons(&m.join("CS/3063"), &["np.pak".to_string()], Some(&optional_file()));
        assert_eq!(read_json(&m.join("CS/3063/metadata.json"))["addons"]["np.pak"]["file"]["file_id"], 11);
        record_added_addons(&m.join("CS/3063"), &["np.pak".to_string()], None);
        assert_eq!(read_json(&m.join("CS/3063/metadata.json"))["addons"]["np.pak"], serde_json::json!({"enabled": false}));
        assert_eq!(read_json(&m.join("CS/3063/metadata.json"))["name"], "Vests");
    }

    #[test]
    fn setting_a_file_is_refused_on_a_linked_pack() {
        use crate::packs::{write_manifest, PackManifest, PackSource};
        let m = scratch("set-file-linked");
        put(&m, "CS/3063/metadata.json", b"{}");
        write_manifest(&m.join("CS"), &PackManifest {
            pack_id: "CS".into(), name: "Casual Shitters".into(), mod_ids: vec!["3063".into()],
            source: Some(PackSource { kind: "server".into(), ..Default::default() }), ..Default::default() }).unwrap();
        let file = crate::api::NexusFile {
            file_id: 7, name: "x".into(), version: None, category: None, file_name: "x.zip".into(), uploaded_timestamp: 0,
        };
        assert!(record_mod_file(&m, "CS/3063", &file).is_err());
        assert!(read_json(&m.join("CS/3063/metadata.json")).get("installed_file").is_none());
    }

    #[test]
    fn update_check_keeps_the_installed_file() {
        let file = serde_json::json!({"file_id": 9, "name": "Low", "version": "1.6", "category": "MAIN", "file_name": "Low-183-1-6-1.zip", "uploaded_timestamp": 1});
        let existing = serde_json::json!({"version": "1.6", "installed_file": file});
        let merged = merge_update_check(&existing, serde_json::json!({"name": "Speed", "version": "1.6"}), 183);
        assert_eq!(merged["installed_file"], file);
    }

    #[test]
    fn installing_records_or_clears_the_file() {
        let dir = scratch("installed-file");
        put(&dir, "metadata.json", br#"{"name": "Speed", "installed_file": {"file_id": 1}}"#);
        let low = crate::api::NexusFile {
            file_id: 9, name: "Low".into(), version: Some("1.6".into()), category: Some("MAIN".into()),
            file_name: "Low-183-1-6-1.zip".into(), uploaded_timestamp: 1,
        };
        set_installed_file(&dir, Some(&low));
        let meta = read_json(&dir.join("metadata.json"));
        assert_eq!((meta["name"].as_str(), meta["installed_file"]["name"].as_str(), meta["installed_file"]["file_id"].as_u64()), (Some("Speed"), Some("Low"), Some(9)));
        set_installed_file(&dir, None);
        assert!(read_json(&dir.join("metadata.json")).get("installed_file").is_none());
    }

    #[test]
    fn update_check_keeps_the_installed_version() {
        let existing = serde_json::json!({"version": "1.2", "installed_version": "1.2", "enabled": true, "addons": {"a.pak": {"enabled": false}}});
        let fresh = serde_json::json!({"name": "Speed", "version": "1.5"});
        let merged = merge_update_check(&existing, fresh, 5489);
        assert_eq!(merged["name"], "Speed");
        assert_eq!((merged["version"].as_str(), merged["installed_version"].as_str()), (Some("1.2"), Some("1.2")));
        assert_eq!(merged["latest_version"], "1.5");
        assert_eq!(merged["update_available"], true);
        assert_eq!(merged["enabled"], true);
        assert_eq!(merged["addons"], existing["addons"]);
        assert_eq!(merged["mod_id"], 5489);

        let again = merge_update_check(&merged, serde_json::json!({"version": "1.5"}), 5489);
        assert_eq!((again["version"].as_str(), again["update_available"].as_bool()), (Some("1.2"), Some(true)));
    }

    #[test]
    fn update_check_on_a_current_mod_finds_no_update() {
        let merged = merge_update_check(&serde_json::json!({"version": "1.5"}), serde_json::json!({"version": "1.5"}), 5489);
        assert_eq!((merged["installed_version"].as_str(), merged["update_available"].as_bool()), (Some("1.5"), Some(false)));

        let bare = merge_update_check(&serde_json::json!({}), serde_json::json!({"version": "2.0"}), 7);
        assert_eq!((bare["version"].as_str(), bare["update_available"].as_bool()), (Some("2.0"), Some(false)));
    }

    #[test]
    fn import_clears_update_available() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        let zip = z.join("u.zip");
        make_pack_zip(&zip, serde_json::json!({"name": "U"}), &[
            ("3063/metadata.json", br#"{"enabled": true, "update_available": true}"#),
            ("3063/a.pak", b"a"),
        ]);
        import_from_archive(&zip, &m, &p, &mut |_| {}).unwrap();
        let meta = read_json(&m.join("U/3063/metadata.json"));
        assert_eq!((meta["enabled"].clone(), meta["update_available"].clone()), (Value::Bool(false), Value::Bool(false)));
    }

    #[test]
    fn import_reports_extract_progress() {
        let (m, p, z) = (scratch("mods"), scratch("paks"), scratch("zips"));
        let zip = z.join("prog.zip");
        make_pack_zip(&zip, serde_json::json!({"name": "P"}), &[
            ("3063/a.pak", b"aaa"),
            ("4296/b.pak", b"bbbbb"),
        ]);
        let mut events = Vec::new();
        import_from_archive(&zip, &m, &p, &mut |e| events.push(e)).unwrap();
        let extracting: Vec<_> = events.iter().filter(|e| e.stage == "extracting").collect();
        assert!(extracting.iter().all(|e| e.total == 2 && e.overall_total == 8));
        let last = extracting.last().unwrap();
        assert_eq!((last.done, last.overall_done), (1, 8));
        assert_eq!(events.last().unwrap().stage, "installing");
    }

    #[test]
    fn delete_pack_dir_unlinks_and_removes_only_that_pack() {
        use crate::packs::{write_manifest, PackManifest};
        let m = scratch("delpack-mods");
        let p = scratch("delpack-paks");
        put(&m, "CS/3063/a.pak", b"a");
        put(&m, "CS/4296/b.pak", b"b");
        manifest(&m, &["3063", "4296"]);
        put(&m, "Other/3063/o.pak", b"o");
        write_manifest(&m.join("Other"), &PackManifest {
            pack_id: "Other".into(), name: "Other".into(), version: None,
            mod_ids: vec!["3063".into()], imported_at: 0, ..Default::default() }).unwrap();
        put(&m, "5543/l.pak", b"l");
        for key in ["CS/4296", "Other/3063", "5543"] {
            enable_key(&m, &p, key).unwrap();
        }
        create_link(&m.join("CS/3063/a.pak"), &p.join("CS.3063_a.pak")).unwrap();

        delete_pack_dir(&m, Some(&p), "CS").unwrap();
        assert_eq!(names(&p), ["5543_l.pak", "Other.3063_o.pak"]);
        assert_eq!(names(&m), ["5543", "Other"]);
        assert_eq!(fs::read(m.join("Other/3063/o.pak")).unwrap(), b"o");
        assert_eq!(fs::read(m.join("5543/l.pak")).unwrap(), b"l");
    }

    #[test]
    fn delete_pack_dir_refuses_invalid_ids() {
        let m = scratch("delpack-bad");
        let p = scratch("delpack-bad-paks");
        put(&m, "5543/l.pak", b"l");
        put(&m, "notes/readme.txt", b"n");
        put(&m, "CS/3063/a.pak", b"a");
        manifest(&m, &["3063"]);
        let before = tree(&m);
        for bad in ["", "..", "../CS", "CS/3063", "5543", "notes", "Missing", ".deleting-x"] {
            assert!(delete_pack_dir(&m, Some(&p), bad).is_err(), "{bad}");
        }
        assert_eq!(tree(&m), before);
    }

    #[test]
    fn delete_pack_dir_without_game_path_still_removes_the_folder() {
        let m = scratch("delpack-nogame");
        put(&m, "CS/3063/a.pak", b"a");
        manifest(&m, &["3063"]);
        delete_pack_dir(&m, None, "CS").unwrap();
        assert!(names(&m).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn fork_shares_paks_but_not_files_written_in_place() {
        use std::os::unix::fs::MetadataExt;
        let m = scratch("fork-links");
        put(&m, "CS/3063/a.pak", b"aaa");
        put(&m, "CS/3063/thumbnail.jpg", b"jpg");
        put(&m, "CS/3063/metadata.json", br#"{"enabled": true}"#);
        crate::packs::write_manifest(&m.join("CS"), &crate::packs::PackManifest {
            pack_id: "CS".into(), name: "CS".into(), mod_ids: vec!["3063".into()], ..Default::default() }).unwrap();
        fork_pack_dir(&m, "CS", "Fork").unwrap();
        let ino = |rel: &str| fs::metadata(m.join(rel)).unwrap().ino();
        assert_eq!(ino("CS/3063/a.pak"), ino("Fork/3063/a.pak"));
        assert_ne!(ino("CS/3063/thumbnail.jpg"), ino("Fork/3063/thumbnail.jpg"));
        assert_ne!(ino("CS/3063/metadata.json"), ino("Fork/3063/metadata.json"));
    }

    #[test]
    fn fork_copies_and_unlocks() {
        use crate::packs::{write_manifest, PackManifest, PackSource};
        let m = scratch("fork-ok");
        put(&m, "CS/3063/a.pak", b"aaa");
        put(&m, "CS/3063/sub/x.bin", b"xyz");
        put(&m, "CS/3063/metadata.json", br#"{"enabled": true, "name": "A"}"#);
        put(&m, "CS/4296/b.pak", b"bb");
        put(&m, "CS/4296/metadata.json", br#"{"enabled": true}"#);
        fs::create_dir_all(m.join("CS")).unwrap();
        write_manifest(&m.join("CS"), &PackManifest {
            pack_id: "CS".into(), name: "Casual".into(), version: Some("1.2".into()),
            mod_ids: vec!["3063".into(), "4296".into()], imported_at: 5,
            source: Some(PackSource { kind: "drive".into(), folder_id: Some("f".into()), ..Default::default() }),
            local_hashes: [("3063/a.pak".to_string(), crate::packs::CachedHash { size: 3, mtime_ns: 1, sha256: "x".into() })].into(),
            ..Default::default() }).unwrap();
        assert!(crate::packs::ensure_pack_editable(&m, "CS").is_err());
        let before = tree(&m.join("CS"));

        let fork = fork_pack_dir(&m, "CS", "  My Fork ").unwrap();
        assert_eq!((fork.pack_id.as_str(), fork.name.as_str()), ("My-Fork", "My Fork"));
        assert_eq!(fork.version.as_deref(), Some("1.2"));
        assert_eq!(fork.mod_ids, ["3063", "4296"]);
        assert!(fork.source.is_none());
        assert_eq!(names(&m), ["CS", "My-Fork"]);
        for (rel, bytes) in [("3063/a.pak", &b"aaa"[..]), ("3063/sub/x.bin", b"xyz"), ("4296/b.pak", b"bb")] {
            assert_eq!(fs::read(m.join("My-Fork").join(rel)).unwrap(), bytes);
        }
        for id in ["3063", "4296"] {
            assert_eq!(read_json(&m.join("My-Fork").join(id).join("metadata.json"))["enabled"], Value::Bool(false));
        }
        let saved = read_manifest(&m.join("My-Fork")).unwrap();
        assert!(saved.source.is_none() && saved.installed_hashes.is_empty() && saved.published.is_none());
        assert!(saved.local_hashes.is_empty());
        let upstream = saved.upstream.unwrap();
        assert_eq!((upstream.pack_id.as_str(), upstream.version.as_deref()), ("CS", Some("1.2")));
        assert_eq!(upstream.source, Some(PackSource { kind: "drive".into(), folder_id: Some("f".into()), ..Default::default() }));
        assert_eq!(fork.upstream, read_manifest(&m.join("My-Fork")).unwrap().upstream);
        crate::packs::ensure_pack_editable(&m, "My-Fork").unwrap();
        assert_eq!(tree(&m.join("CS")), before);
        assert_eq!(read_json(&m.join("CS/3063/metadata.json"))["enabled"], Value::Bool(true));
        assert_eq!(pack_size(&m.join("CS/3063")), 3 + 3 + 30);
    }

    #[test]
    fn duplicating_an_own_published_pack_makes_an_unpublished_copy() {
        let m = own_pack("duplicate-own");
        let copy = fork_pack_dir(&m, "CS", "Casual Copy").unwrap();
        assert_eq!(copy.mod_ids, ["3063"]);
        let saved = read_manifest(&m.join("Casual-Copy")).unwrap();
        assert!(saved.source.is_none() && saved.published.is_none());
        let upstream = saved.upstream.unwrap();
        assert_eq!((upstream.pack_id.as_str(), upstream.source), ("CS", None));
        assert_eq!(read_json(&m.join("Casual-Copy/3063/metadata.json"))["name"], "Vests");
        assert_eq!(crate::packs::read_changelog(&m.join("Casual-Copy")).base.map(|b| b.name).as_deref(), Some("Casual Shitters"));
        assert!(read_manifest(&m.join("CS")).unwrap().published.is_some());
    }

    #[test]
    fn states_hash_the_files_of_a_pack_edited_since_its_publish() {
        use crate::packs::{InstalledMod, PackManifest, Published};
        let m = scratch("stale-records");
        put(&m, "CS/3063/a.pak", b"replaced");
        let recorded = || [("3063".to_string(), InstalledMod { hash: "recorded".into(), files: Default::default() })].into();
        let state = |dirty: bool| {
            let man = PackManifest { mod_ids: vec!["3063".into()], installed_hashes: recorded(),
                published: Some(Published { server: Some("https://packs.example".into()), dirty }), ..Default::default() };
            pack_mod_states(&m.join("CS"), &man, true, &mut BTreeMap::new()).unwrap()["3063"].hash.clone()
        };
        assert_eq!(state(false), "recorded");
        assert_ne!(state(true), "recorded");
    }

    #[test]
    fn fork_writes_base_and_keeps_history() {
        use crate::packs::{read_changelog, write_changelog, write_manifest, BaseSnapshot, Changelog, InstalledMod, ModState, PackManifest};
        use crate::server::VersionEntry;
        let m = scratch("fork-base");
        put(&m, "CS/3063/a.pak", b"aaa");
        put(&m, "CS/3063/metadata.json", br#"{"name": "Vests", "installed_version": "1.4"}"#);
        put(&m, "CS/4296/b.pak", b"bb");
        put(&m, "CS/4296/metadata.json", br#"{"name": "Blood"}"#);
        let pack = m.join("CS");
        write_manifest(&pack, &PackManifest {
            pack_id: "CS".into(), name: "Casual".into(), version: Some("1.2".into()),
            mod_ids: vec!["3063".into(), "4296".into()],
            installed_hashes: [("3063".to_string(), InstalledMod { hash: "recorded".into(), files: Default::default() })].into(),
            published: Some(crate::packs::Published { server: Some("https://packs.example".into()), dirty: false }),
            ..Default::default() }).unwrap();
        let history = vec![VersionEntry { version: "1.2".into(), published_at: 9, notes: "Older notes".into(), publisher: None }];
        write_changelog(&pack, &Changelog { entries: history.clone(), base: Some(BaseSnapshot { name: "Origin".into(), ..Default::default() }) }).unwrap();

        fork_pack_dir(&m, "CS", "My Fork").unwrap();
        let log = read_changelog(&m.join("My-Fork"));
        assert_eq!(log.entries, history);
        let base = log.base.unwrap();
        assert_eq!((base.name.as_str(), base.version.as_deref()), ("Casual", Some("1.2")));
        assert_eq!(base.mods["3063"], ModState { name: "Vests".into(), version: Some("1.4".into()), hash: "recorded".into(), nexus_mod_id: Some(3063) });
        let blood = &base.mods["4296"];
        assert_eq!((blood.name.as_str(), blood.version.as_deref(), blood.nexus_mod_id), ("Blood", None, Some(4296)));
        let files = crate::hashing::hash_mod_files(&pack.join("4296"), &mut |_| {}).unwrap();
        assert_eq!(blood.hash, crate::hashing::mod_hash(files.iter().map(|f| (f.path.as_str(), f.sha256.as_str())), &Default::default()));
    }

    #[test]
    fn fork_name_taken() {
        let m = scratch("fork-taken");
        put(&m, "CS/3063/a.pak", b"a");
        manifest(&m, &["3063"]);
        put(&m, "Mine/1/a.pak", b"a");
        let before = tree(&m);
        for name in ["mine", "CS", "con"] {
            let e = fork_pack_dir(&m, "CS", name).unwrap_err();
            assert_eq!(e, format!("A modpack called {} already exists", name));
        }
        assert!(fork_pack_dir(&m, "../CS", "x").is_err());
        assert!(fork_pack_dir(&m, "Missing", "x").is_err());
        assert_eq!(tree(&m), before);
    }

    #[test]
    fn fork_empty_name() {
        let m = scratch("fork-empty");
        put(&m, "CS/3063/a.pak", b"a");
        manifest(&m, &["3063"]);
        assert_eq!(fork_pack_dir(&m, "CS", "  ").unwrap_err(), "Enter a name for the fork");
        assert_eq!(names(&m), ["CS"]);
    }

    #[cfg(unix)]
    #[test]
    fn fork_and_size_skip_symlinks() {
        let m = scratch("fork-link");
        let outside = scratch("fork-link-out");
        put(&outside, "big.bin", b"0123456789");
        put(&m, "CS/3063/a.pak", b"a");
        std::os::unix::fs::symlink(outside.join("big.bin"), m.join("CS/3063/l.bin")).unwrap();
        std::os::unix::fs::symlink(&outside, m.join("CS/3063/dir")).unwrap();
        manifest(&m, &["3063"]);
        assert_eq!(pack_size(&m.join("CS")), fs::metadata(m.join("CS/pack.json")).unwrap().len() + 1);
        fork_pack_dir(&m, "CS", "F").unwrap();
        assert_eq!(tree(&m.join("F/3063")), ["a.pak 1"]);
    }
}
