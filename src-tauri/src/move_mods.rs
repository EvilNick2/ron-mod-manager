//! Moving the mods folder, such as onto the game's drive so turning a mod on links it instead of copying it

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::vfs::{file_id, get_mods_dir, get_paks_dir, link_missing, pack_size, scan_dir, unlink_mod, LinkKind};

static MOVING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);

const CANCELLED: &str = "Moving your mods was cancelled";

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

fn check_target(old: &Path, new: &Path) -> Result<(), String> {
    if new == old {
        return Err("Your mods are already in that folder".to_string());
    }
    if new.starts_with(old) {
        return Err("The new folder is inside the current mods folder".to_string());
    }
    let has_files = fs::read_dir(new).is_ok_and(|mut d| d.next().is_some());
    if has_files {
        return Err(format!("{} already has files in it. Choose another folder or empty it first.", new.display()));
    }
    Ok(())
}

/// Copies a folder, giving files that share one file on disk (fork paks) one shared file again.
/// Checks each copy's size and stops between files once cancel is set.
fn copy_tree(from: &Path, to: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let total = pack_size(from);
    let mut done = 0;
    let mut copied: HashMap<(u64, u64), PathBuf> = HashMap::new();
    for entry in walkdir::WalkDir::new(from).follow_links(false) {
        let entry = entry.map_err(|e| format!("Could not read the mods folder: {}", e))?;
        let rel = entry.path().strip_prefix(from).map_err(|e| e.to_string())?;
        let dst = to.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&dst).map_err(|e| format!("Could not create {}: {}", dst.display(), e))?;
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let shared = file_id(entry.path()).filter(|f| f.links > 1).map(|f| f.id);
        let linked = shared.and_then(|id| copied.get(&id)).is_some_and(|first| fs::hard_link(first, &dst).is_ok());
        if linked {
            done += size;
            progress(done, total);
        } else {
            copy_file(entry.path(), &dst, cancel, &mut |n| {
                done += n;
                progress(done, total);
            })
            .map_err(|e| if e == CANCELLED { e } else { format!("Could not copy {}: {}", rel.display(), e) })?;
            if let Some(id) = shared {
                copied.insert(id, dst.clone());
            }
        }
        if fs::metadata(&dst).map(|m| m.len()).ok() != Some(size) {
            return Err(format!("The copy of {} does not match the original", rel.display()));
        }
    }
    Ok(())
}

// In chunks, so a large pak shows progress and a cancel stops it part way
fn copy_file(src: &Path, dst: &Path, cancel: &AtomicBool, on_chunk: &mut dyn FnMut(u64)) -> Result<(), String> {
    use std::io::{Read, Write};
    let mut from = fs::File::open(src).map_err(|e| e.to_string())?;
    let mut to = fs::File::create(dst).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 4 << 20];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let n = from.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        on_chunk(n as u64);
    }
}

#[cfg(windows)]
fn same_drive(old: &Path, new: &Path) -> bool {
    crate::vfs::drive_of(old) == crate::vfs::drive_of(new)
}

#[cfg(unix)]
fn same_drive(old: &Path, new: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| p.ancestors().find_map(|a| fs::metadata(a).ok()).map(|m| m.dev());
    dev(old) == dev(new)
}

fn make_parent(new: &Path) -> Result<(), String> {
    let parent = new.parent().ok_or("The new folder has no parent")?;
    fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {}", parent.display(), e))
}

/// Copies old to new after checking the drive has room. A failed copy is removed.
fn copy_in(old: &Path, new: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    make_parent(new)?;
    let parent = new.parent().unwrap_or(new);
    let need = pack_size(old);
    if let Some((free, _)) = crate::vfs::disk_space(parent) {
        if free < need {
            return Err(format!("{} has {} free, and your mods take {}", parent.display(), gb(free), gb(need)));
        }
    }
    copy_tree(old, new, cancel, progress).inspect_err(|_| {
        let _ = fs::remove_dir_all(new);
    })
}

/// Written before a move starts and removed once it ends, so a start after a crash part way can finish or undo it
#[derive(Serialize, Deserialize)]
struct Marker {
    old: PathBuf,
    new: PathBuf,
    /// The new folder's parent did not exist before, so an undo removes it again
    made_parent: bool,
}

pub(crate) const MARKER: &str = "moving-mods.json";

fn undo_new(m: &Marker) {
    let _ = fs::remove_dir_all(&m.new);
    if m.made_parent {
        if let Some(parent) = m.new.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

/// At startup: ends a move a crash cut short. Where the config already names the new folder the move
/// is finished, else it is undone, then the mods that are on are linked again from the folder in use.
pub(crate) fn recover(marker: &Path, mods_dir: &Path, paks_dir: Option<&Path>) {
    let Some(m) = fs::read_to_string(marker).ok().and_then(|t| serde_json::from_str::<Marker>(&t).ok()) else {
        let _ = fs::remove_file(marker);
        return;
    };
    if mods_dir == m.new {
        let _ = fs::remove_dir_all(&m.old);
    } else if mods_dir == m.old {
        // Startup makes the mods folder when it is missing, so an empty old means the rename went through
        let old_empty = fs::read_dir(&m.old).map_or(true, |mut d| d.next().is_none());
        if old_empty && m.new.is_dir() {
            let _ = fs::remove_dir(&m.old);
            let _ = fs::rename(&m.new, &m.old);
        } else {
            undo_new(&m);
        }
    }
    if let Some(paks_dir) = paks_dir {
        let enabled: Vec<String> = scan_dir(mods_dir).into_iter().filter(|m| m.enabled).map(|m| m.id).collect();
        for note in link_all(mods_dir, paks_dir, &enabled) {
            eprintln!("[MOVE] {}", note);
        }
    }
    let _ = fs::remove_file(marker);
}

// Links the keys again from dir, naming the ones that fail
fn link_all(dir: &Path, paks_dir: &Path, keys: &[String]) -> Vec<String> {
    keys.iter()
        .filter_map(|k| link_missing(dir, paks_dir, k).err().map(|e| format!("{} could not be turned back on: {}", k, e)))
        .collect()
}

/// Moves the mods folder from old to new, keeping the mods that are on turned on. On one drive the
/// folder is renamed, with those mods taken out of the game around it. Across drives it is copied
/// first, so they stay in the game until the copy is whole. save runs once new holds everything and
/// before old is removed, so a failure up to then leaves old as it was. marker is kept for the length
/// of the move. Returns notes on what did not go fully right.
pub(crate) fn move_mods(
    old: &Path,
    new: &Path,
    paks_dir: &Path,
    marker: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
    save: impl FnOnce() -> Result<(), String>,
) -> Result<Vec<String>, String> {
    check_target(old, new)?;
    if crate::subscribe::any_op_running(old) {
        return Err("A pack is busy, try again when it finishes".to_string());
    }
    let m = Marker { old: old.to_path_buf(), new: new.to_path_buf(), made_parent: new.parent().is_some_and(|p| !p.exists()) };
    let text = serde_json::to_string(&m).map_err(|e| e.to_string())?;
    fs::write(marker, text).map_err(|e| format!("Could not start the move: {}", e))?;
    let enabled: Vec<String> = scan_dir(old).into_iter().filter(|m| m.enabled).map(|m| m.id).collect();
    // Ends a failed move with old in use again
    let fail = |e: String, keys: &[String]| {
        undo_new(&m);
        link_all(old, paks_dir, keys);
        let _ = fs::remove_file(marker);
        Err(e)
    };
    let unlink_all = || -> Result<(), String> {
        for (i, key) in enabled.iter().enumerate() {
            if let Err(e) = unlink_mod(old, paks_dir, key) {
                link_all(old, paks_dir, &enabled[..i]);
                return Err(e);
            }
        }
        Ok(())
    };

    let copied = !same_drive(old, new);
    if copied {
        if let Err(e) = copy_in(old, new, cancel, progress) {
            return fail(e, &[]);
        }
        if let Err(e) = unlink_all() {
            return fail(e, &[]);
        }
    } else {
        if let Err(e) = unlink_all() {
            return fail(e, &[]);
        }
        // An empty folder there is in the way of the rename
        let renamed = make_parent(new).and_then(|_| {
            let _ = fs::remove_dir(new);
            fs::rename(old, new).map_err(|e| format!("Could not move the mods folder: {}", e))
        });
        if let Err(e) = renamed {
            return fail(e, &enabled);
        }
    }
    if let Err(e) = save() {
        if !copied {
            if let Err(back) = fs::rename(new, old) {
                // The mods are only in new now, the marker lets the next start put them back
                return Err(format!("{}. Your mods are in {} ({}), restart the manager to put them back.", e, new.display(), back));
            }
        }
        return fail(e, &enabled);
    }
    let mut notes = Vec::new();
    if copied {
        if let Err(e) = fs::remove_dir_all(old) {
            notes.push(format!("The old folder {} could not be removed, you can delete it yourself: {}", old.display(), e));
        }
    }
    notes.extend(link_all(new, paks_dir, &enabled));
    let _ = fs::remove_file(marker);
    Ok(notes)
}

#[derive(Serialize, Clone)]
struct MoveProgress {
    done: u64,
    total: u64,
}

// Clears MOVING on every way out
struct Moving;

impl Moving {
    fn begin() -> Result<Moving, String> {
        if MOVING.swap(true, Ordering::SeqCst) {
            return Err("Your mods are already moving".to_string());
        }
        CANCEL.store(false, Ordering::Relaxed);
        Ok(Moving)
    }
}

impl Drop for Moving {
    fn drop(&mut self) {
        MOVING.store(false, Ordering::SeqCst);
    }
}

/// Moves the mods folder under new_base and points the config at it
#[tauri::command]
pub async fn move_mods_folder(app_handle: AppHandle, new_base: String) -> Result<Vec<String>, String> {
    if crate::launch::launch_window_open() {
        return Err("Close the game's update check window first".to_string());
    }
    let old = get_mods_dir(&app_handle)?;
    let paks_dir = get_paks_dir(&app_handle)?;
    let new = PathBuf::from(&new_base).join("ReadyOrNot");
    tauri::async_runtime::spawn_blocking(move || {
        let _moving = Moving::begin()?;
        let handle = app_handle.clone();
        let mut last = std::time::Instant::now();
        let mut progress = |done, total| {
            // A few updates a second are enough for the bar
            if done == total || last.elapsed() >= std::time::Duration::from_millis(150) {
                last = std::time::Instant::now();
                let _ = handle.emit("mods-move-progress", MoveProgress { done, total });
            }
        };
        let save = || {
            let mut config = crate::config::load_config(app_handle.clone())?;
            config.mod_storage_path = Some(new_base);
            crate::config::save_config(app_handle.clone(), config)
        };
        let marker = crate::config::app_dir(&app_handle)?.join(MARKER);
        move_mods(&old, &new, &paks_dir, &marker, &CANCEL, &mut progress, save)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn cancel_mods_move() {
    CANCEL.store(true, Ordering::Relaxed);
}

// What a new user's mods are assumed to grow to when deciding whether the game drive has room
const WORST_CASE_MODS: u64 = 10_000_000_000;

/// Where to keep the mods instead, for a new user whose mods would be copied into a game on another
/// drive, when that drive keeps 15% free with the worst case of mods on it
fn suggest(mods_drive: Option<&str>, game_drive: Option<&str>, has_mods: bool, kind: LinkKind, space: Option<(u64, u64)>) -> Option<String> {
    let game = game_drive?;
    if kind != LinkKind::Copy || has_mods || mods_drive == Some(game) {
        return None;
    }
    let (free, total) = space?;
    let left = free.checked_sub(WORST_CASE_MODS)?;
    (left as f64 >= 0.15 * total as f64).then(|| format!("{}\\RoN Mod Manager", game))
}

/// The folder first setup offers for the mods, or None when there is nothing to offer or it was asked before
#[tauri::command]
pub async fn suggest_mods_base(app_handle: AppHandle) -> Result<Option<String>, String> {
    let config = crate::config::load_config(app_handle.clone())?;
    if config.mod_storage_path.is_some() || config.mods_base_asked == Some(true) || config.game_path.is_none() {
        return Ok(None);
    }
    let mods_dir = get_mods_dir(&app_handle)?;
    let paks_dir = get_paks_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || {
        let Ok(kind) = crate::vfs::probe_link_kind(&mods_dir, &paks_dir) else { return None };
        suggest(
            crate::vfs::drive_of(&mods_dir).as_deref(),
            crate::vfs::drive_of(&paks_dir).as_deref(),
            !scan_dir(&mods_dir).is_empty(),
            kind,
            crate::vfs::disk_space(&paks_dir),
        )
    })
    .await
    .map_err(|e| e.to_string())
}

/// Records the answer to the first setup offer, keeping the mods in base when one is given
#[tauri::command]
pub fn answer_mods_base(app_handle: AppHandle, base: Option<String>) -> Result<(), String> {
    let mut config = crate::config::load_config(app_handle.clone())?;
    config.mods_base_asked = Some(true);
    if base.is_some() {
        config.mod_storage_path = base;
    }
    crate::config::save_config(app_handle, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ron-test-{}-{}", name, uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(base: &Path, rel: &str, bytes: &[u8]) {
        let p = base.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }

    // A pak mod that is on and one that is off, in old, with the game's Paks under root
    fn setup(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = scratch(name);
        let old = root.join("a/ReadyOrNot");
        let paks = root.join("game/ReadyOrNot/Content/Paks");
        fs::create_dir_all(&paks).unwrap();
        put(&old, "183/x.pak", b"on");
        put(&old, "184/y.pak", b"off");
        crate::vfs::enable_key(&old, &paks, "183").unwrap();
        (root, old, paks)
    }

    #[test]
    fn moving_takes_the_mods_and_keeps_the_ones_on_linked() {
        let (root, old, paks) = setup("move-ok");
        let new = root.join("b/ReadyOrNot");
        let mut saved = false;
        let notes = move_mods(&old, &new, &paks, &root.join(MARKER), &AtomicBool::new(false), &mut |_, _| {}, || {
            saved = true;
            Ok(())
        })
        .unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert!(saved && !old.exists());
        assert_eq!(fs::read(paks.join("183_x.pak")).unwrap(), b"on");
        assert!(fs::read_link(paks.join("183_x.pak")).unwrap().starts_with(&new));
        assert!(!paks.join("184_y.pak").exists());
        assert!(crate::vfs::flag_enabled(&new.join("183")));
    }

    #[test]
    fn a_failed_save_leaves_the_old_folder_in_use() {
        let (root, old, paks) = setup("move-save-fails");
        let new = root.join("b/ReadyOrNot");
        let err = move_mods(&old, &new, &paks, &root.join(MARKER), &AtomicBool::new(false), &mut |_, _| {}, || Err("disk full".to_string())).unwrap_err();
        assert_eq!(err, "disk full");
        assert!(!new.exists());
        assert!(fs::read_link(paks.join("183_x.pak")).unwrap().starts_with(&old));
    }

    #[test]
    fn a_folder_with_files_is_refused() {
        let (root, old, paks) = setup("move-taken");
        let new = root.join("b/ReadyOrNot");
        put(&new, "other.txt", b"x");
        let err = move_mods(&old, &new, &paks, &root.join(MARKER), &AtomicBool::new(false), &mut |_, _| {}, || Ok(())).unwrap_err();
        assert!(err.contains("already has files"), "{err}");
        assert!(paks.join("183_x.pak").symlink_metadata().is_ok());
    }

    // What a crash part way through a move leaves: the mods that are on taken out, and the marker
    fn crashed(name: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let (root, old, paks) = setup(name);
        let new = root.join("b/ReadyOrNot");
        let marker = root.join(MARKER);
        let m = Marker { old: old.clone(), new: new.clone(), made_parent: true };
        fs::write(&marker, serde_json::to_string(&m).unwrap()).unwrap();
        unlink_mod(&old, &paks, "183").unwrap();
        (root, old, new, paks, marker)
    }

    #[test]
    fn a_crash_while_copying_is_undone_at_start() {
        let (root, old, new, paks, marker) = crashed("move-crash-copy");
        put(&new, "183/x.pak", b"o");
        recover(&marker, &old, Some(&paks));
        assert!(!root.join("b").exists() && !marker.exists());
        assert!(fs::read_link(paks.join("183_x.pak")).unwrap().starts_with(&old));
    }

    #[test]
    fn a_crash_after_the_rename_puts_the_folder_back() {
        let (_root, old, new, paks, marker) = crashed("move-crash-rename");
        fs::create_dir_all(new.parent().unwrap()).unwrap();
        fs::rename(&old, &new).unwrap();
        fs::create_dir_all(&old).unwrap();
        recover(&marker, &old, Some(&paks));
        assert_eq!(fs::read(old.join("184/y.pak")).unwrap(), b"off");
        assert!(!new.exists());
        assert!(fs::read_link(paks.join("183_x.pak")).unwrap().starts_with(&old));
    }

    #[test]
    fn a_crash_after_the_save_finishes_the_move() {
        let (_root, old, new, paks, marker) = crashed("move-crash-saved");
        copy_tree(&old, &new, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
        recover(&marker, &new, Some(&paks));
        assert!(!old.exists() && !marker.exists());
        assert!(fs::read_link(paks.join("183_x.pak")).unwrap().starts_with(&new));
    }

    #[test]
    fn first_setup_offers_the_game_drive_only_when_it_helps_and_fits() {
        const GB: u64 = 1_000_000_000;
        let roomy = Some((50 * GB, 100 * GB));
        let offer = |mods, game, has, kind, space| suggest(mods, game, has, kind, space);
        assert_eq!(offer(Some("C:"), Some("D:"), false, LinkKind::Copy, roomy).as_deref(), Some("D:\\RoN Mod Manager"));
        assert_eq!(offer(Some("C:"), Some("D:"), false, LinkKind::Symlink, roomy), None);
        assert_eq!(offer(Some("C:"), Some("D:"), true, LinkKind::Copy, roomy), None);
        assert_eq!(offer(Some("D:"), Some("D:"), false, LinkKind::Copy, roomy), None);
        assert_eq!(offer(None, None, false, LinkKind::Copy, roomy), None);
        // 25 GB free on 100 GB keeps exactly 15 GB, 24 GB does not
        assert!(offer(Some("C:"), Some("D:"), false, LinkKind::Copy, Some((25 * GB, 100 * GB))).is_some());
        assert_eq!(offer(Some("C:"), Some("D:"), false, LinkKind::Copy, Some((24 * GB, 100 * GB))), None);
        assert_eq!(offer(Some("C:"), Some("D:"), false, LinkKind::Copy, Some((5 * GB, 100 * GB))), None);
        assert_eq!(offer(Some("C:"), Some("D:"), false, LinkKind::Copy, None), None);
    }

    #[test]
    fn copying_keeps_shared_files_shared_and_reports_progress() {
        let root = scratch("move-copy");
        let from = root.join("from");
        put(&from, "P/183/x.pak", b"shared");
        fs::create_dir_all(from.join("F/183")).unwrap();
        fs::hard_link(from.join("P/183/x.pak"), from.join("F/183/x.pak")).unwrap();
        put(&from, "P/manifest.json", b"{}");
        let to = root.join("to");
        let mut last = (0, 0);
        copy_tree(&from, &to, &AtomicBool::new(false), &mut |d, t| last = (d, t)).unwrap();
        assert_eq!(file_id(&to.join("P/183/x.pak")).unwrap().id, file_id(&to.join("F/183/x.pak")).unwrap().id);
        assert_eq!(fs::read(to.join("P/manifest.json")).unwrap(), b"{}");
        assert_eq!(last.0, last.1);
    }

    #[test]
    fn a_cancelled_copy_stops() {
        let root = scratch("move-cancel");
        put(&root, "from/183/x.pak", b"pak");
        let err = copy_tree(&root.join("from"), &root.join("to"), &AtomicBool::new(true), &mut |_, _| {}).unwrap_err();
        assert_eq!(err, CANCELLED);
    }
}
