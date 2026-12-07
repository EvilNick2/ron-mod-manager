//! Mod files that are not paks, and where in the game folder they go

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Places a folder of the mod's loose files in the game. `from` is inside the mod folder,
/// `to` is relative to the game root, the folder that holds ReadyOrNot/.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeployRule {
    pub from: String,
    pub to: String,
}

// Read me files, screenshots and links that come with a mod and have no place in the game
fn is_mod_doc(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    matches!(ext.as_str(), "txt" | "md" | "pdf" | "rtf" | "doc" | "docx" | "url" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
}

/// The mod's files that are not paks, addons, its own metadata or documents, sorted
pub(crate) fn loose_files(mod_dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, top: bool, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "__MACOSX" {
                continue;
            }
            if path.is_dir() {
                if name != "addons" {
                    walk(&path, false, out);
                }
            } else if path.is_file()
                && !crate::vfs::is_deployable(&path)
                && !is_mod_doc(&path)
                && !(top && crate::hashing::is_meta_file(&name))
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(mod_dir, true, &mut out);
    out.sort();
    out
}

// Folders at the game root, and the folders under ReadyOrNot/ a mod folder can name on its own
const ROOT_DIRS: [&str; 2] = ["ReadyOrNot", "Engine"];
const GAME_DIRS: [&str; 3] = ["Content", "Binaries", "Plugins"];
const SEARCH_DEPTH: usize = 4;

/// Where each folder of loose files most likely goes, in order of trust:
/// a folder named like a game folder (ReadyOrNot, Content, Binaries...) maps to it,
/// else a folder whose name the game install already has maps there, else no rule.
pub(crate) fn guess_rules(mod_dir: &Path, game_root: &Path) -> Vec<DeployRule> {
    let mut parents: Vec<Vec<String>> = loose_files(mod_dir)
        .iter()
        .filter_map(|f| f.parent()?.strip_prefix(mod_dir).ok().map(components))
        .filter(|c| !c.is_empty())
        .collect();
    parents.sort();
    parents.dedup();

    let mut rules: Vec<DeployRule> = parents
        .iter()
        .filter_map(|dir| by_game_name(dir).or_else(|| by_existing_folder(dir, game_root)))
        .collect();
    rules.sort();
    rules.dedup();
    // A rule inside another rule's folder is already covered by it
    let covered = |r: &DeployRule, rules: &[DeployRule]| {
        rules.iter().any(|o| o != r && r.from.starts_with(&format!("{}/", o.from)))
    };
    let all = rules.clone();
    rules.retain(|r| !covered(r, &all));
    rules
}

fn components(rel: &Path) -> Vec<String> {
    rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect()
}

fn by_game_name(dir: &[String]) -> Option<DeployRule> {
    fn named(names: &[&'static str], c: &str) -> Option<&'static str> {
        names.iter().find(|n| n.eq_ignore_ascii_case(c)).copied()
    }
    if let Some((i, name)) = dir.iter().enumerate().rev().find_map(|(i, c)| named(&ROOT_DIRS, c).map(|n| (i, n))) {
        return Some(DeployRule { from: dir[..=i].join("/"), to: name.to_string() });
    }
    let (i, name) = dir.iter().enumerate().find_map(|(i, c)| named(&GAME_DIRS, c).map(|n| (i, n)))?;
    Some(DeployRule { from: dir[..=i].join("/"), to: format!("ReadyOrNot/{}", name) })
}

// The deepest folder of the mod whose name a folder in the game also has
fn by_existing_folder(dir: &[String], game_root: &Path) -> Option<DeployRule> {
    (0..dir.len()).rev().find_map(|i| {
        let found = GAME_DIRS
            .iter()
            .find_map(|g| find_dir(&game_root.join("ReadyOrNot").join(g), &dir[i], SEARCH_DEPTH))?;
        let to = found.strip_prefix(game_root).ok()?;
        Some(DeployRule { from: dir[..=i].join("/"), to: components(to).join("/") })
    })
}

fn find_dir(base: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let mut dirs: Vec<PathBuf> = fs::read_dir(base)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    if let Some(hit) = dirs.iter().find(|d| d.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name))) {
        return Some(hit.clone());
    }
    dirs.iter().find_map(|d| find_dir(d, name, depth - 1))
}

/// Guessed rules for a mod's loose files, for the user to confirm or change
#[tauri::command]
pub fn guess_deploy_rules(app_handle: tauri::AppHandle, key: String) -> Result<Vec<DeployRule>, String> {
    let mods_dir = crate::vfs::get_mods_dir(&app_handle)?;
    let mod_dir = crate::packs::resolve_key(&mods_dir, &key)?;
    Ok(guess_rules(&mod_dir, &crate::vfs::get_game_root(&app_handle)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ron-test-{}-{}", name, uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(root: &Path, rel: &str, body: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn game() -> PathBuf {
        let g = scratch("game");
        for d in ["ReadyOrNot/Content/FMOD/Desktop", "ReadyOrNot/Content/Paks", "ReadyOrNot/Binaries/Win64", "Engine"] {
            fs::create_dir_all(g.join(d)).unwrap();
        }
        g
    }

    fn rule(from: &str, to: &str) -> DeployRule {
        DeployRule { from: from.into(), to: to.into() }
    }

    #[test]
    fn loose_files_skip_paks_addons_meta_and_documents() {
        let m = scratch("loose");
        for f in [
            "AUSSIE_OPERATOR/AVLP_readme.txt", "AUSSIE_OPERATOR/SWATJudge/[CALL]ArrestingTarget_0.wav",
            "AUSSIE_OPERATOR/SWATJudge/[CALL]ArrestingTarget_1.wav", "metadata.json", "thumbnail.jpg",
            "a.pak", "a.ucas", "addons/x.pak", "addons/x.ini", ".DS_Store", "__MACOSX/junk.wav",
            "Binaries/Win64/dwmapi.dll", "sub/metadata.json",
        ] {
            put(&m, f, b"x");
        }
        let got: Vec<_> = loose_files(&m).iter()
            .map(|p| p.strip_prefix(&m).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(got, [
            "AUSSIE_OPERATOR/SWATJudge/[CALL]ArrestingTarget_0.wav",
            "AUSSIE_OPERATOR/SWATJudge/[CALL]ArrestingTarget_1.wav",
            "Binaries/Win64/dwmapi.dll",
            "sub/metadata.json",
        ]);
    }

    #[test]
    fn a_folder_named_like_the_game_maps_to_it() {
        let g = game();
        let m = scratch("guess-named");
        put(&m, "Mod/ReadyOrNot/Content/VO/SWATJudge/a.wav", b"x");
        put(&m, "Mod/ReadyOrNot/Content/VO/SWATJudge/b.wav", b"x");
        put(&m, "binaries/Win64/dwmapi.dll", b"x");
        put(&m, "Content/Movies/intro.bk2", b"x");
        assert_eq!(guess_rules(&m, &g), [
            rule("Content", "ReadyOrNot/Content"),
            rule("Mod/ReadyOrNot", "ReadyOrNot"),
            rule("binaries", "ReadyOrNot/Binaries"),
        ]);
    }

    #[test]
    fn a_folder_the_game_has_maps_to_where_the_game_has_it() {
        let g = game();
        let m = scratch("guess-existing");
        put(&m, "Banks/desktop/Master.bank", b"x");
        assert_eq!(guess_rules(&m, &g), [rule("Banks/desktop", "ReadyOrNot/Content/FMOD/Desktop")]);
    }

    #[test]
    fn an_unknown_folder_gets_no_rule() {
        // Mod 183 on the current game, which has no Content/VO
        let g = game();
        let m = scratch("guess-none");
        put(&m, "AUSSIE_OPERATOR/AVLP_readme.txt", b"x");
        put(&m, "AUSSIE_OPERATOR/SWATJudge/a.wav", b"x");
        put(&m, "loose.wav", b"x");
        assert!(guess_rules(&m, &g).is_empty());
    }

    #[test]
    fn mod_183_maps_once_the_game_has_its_folder() {
        let g = game();
        fs::create_dir_all(g.join("ReadyOrNot/Content/VO/SWATJudge")).unwrap();
        let m = scratch("guess-183");
        put(&m, "AUSSIE_OPERATOR/SWATJudge/a.wav", b"x");
        assert_eq!(guess_rules(&m, &g), [rule("AUSSIE_OPERATOR/SWATJudge", "ReadyOrNot/Content/VO/SWATJudge")]);
    }
}
