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

/// Encodes a .wav as Ogg Vorbis at quality 6. The game only plays .ogg voice lines,
/// checked in game on 2026-12-07 with Nexus mod 183.
pub(crate) fn wav_to_ogg(wav: &Path, ogg: &Path) -> Result<(), String> {
    use std::num::{NonZeroU32, NonZeroU8};
    use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};
    let fail = |e: &dyn std::fmt::Display| format!("Could not convert {}: {}", wav.display(), e);

    let mut reader = hound::WavReader::open(wav).map_err(|e| fail(&e))?;
    let spec = reader.spec();
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>(),
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            reader.samples::<i32>().map(|s| s.map(|v| v as f32 * scale)).collect()
        }
    }
    .map_err(|e| fail(&e))?;
    let rate = NonZeroU32::new(spec.sample_rate).ok_or_else(|| fail(&"no sample rate"))?;
    let channels = u8::try_from(spec.channels).ok().and_then(NonZeroU8::new).ok_or_else(|| fail(&"unsupported channel count"))?;
    let width = channels.get() as usize;

    let tmp = ogg.with_extension("ogg.part");
    let write = || -> Result<(), String> {
        let sink = std::io::BufWriter::new(fs::File::create(&tmp).map_err(|e| fail(&e))?);
        let mut encoder = VorbisEncoderBuilder::new(rate, channels, sink)
            .map_err(|e| fail(&e))?
            .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr { target_quality: 0.6 })
            .build()
            .map_err(|e| fail(&e))?;
        // libvorbis suggests blocks of about 1024 frames
        for chunk in samples.chunks(1024 * width) {
            let mut block = vec![Vec::with_capacity(chunk.len() / width); width];
            for (i, s) in chunk.iter().enumerate() {
                block[i % width].push(*s);
            }
            encoder.encode_audio_block(&block).map_err(|e| fail(&e))?;
        }
        let mut sink = encoder.finish().map_err(|e| fail(&e))?;
        std::io::Write::flush(&mut sink).map_err(|e| fail(&e))?;
        fs::rename(&tmp, ogg).map_err(|e| fail(&e))
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Turns the mod's loose .wav files into .ogg next to them and removes the .wav, on several threads.
/// `progress` gets (done, total) from the calling thread. A file that fails stays as it was and is
/// named in the result.
pub(crate) fn convert_wavs(mod_dir: &Path, progress: &mut dyn FnMut(usize, usize)) -> Vec<String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let wavs: Vec<PathBuf> = loose_files(mod_dir)
        .into_iter()
        .filter(|f| f.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")))
        .collect();
    let total = wavs.len();
    if total == 0 {
        return Vec::new();
    }
    progress(0, total);
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8).min(total);
    let next = AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel::<(&PathBuf, Result<(), String>)>();
    let mut failed = Vec::new();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let (tx, next, wavs) = (tx.clone(), &next, &wavs);
            scope.spawn(move || {
                while let Some(wav) = wavs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let result = wav_to_ogg(wav, &wav.with_extension("ogg"));
                    if result.is_ok() {
                        let _ = fs::remove_file(wav);
                    }
                    if tx.send((wav, result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (done, (wav, result)) in rx.iter().enumerate() {
            if let Err(e) = result {
                eprintln!("[LOOSE] {}", e);
                failed.push(wav.strip_prefix(mod_dir).unwrap_or(wav).to_string_lossy().replace('\\', "/"));
            }
            progress(done + 1, total);
        }
    });
    failed.sort();
    failed
}

// Voice line folders go here, one folder per character such as SWATJudge.
// The game ignores Content/VO, which older mods name.
const VOICE_DIR: &str = "ReadyOrNot/Content/VO_MOD";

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
        .filter_map(|dir| {
            by_voice_folder(dir)
                .or_else(|| by_game_name(dir))
                .or_else(|| by_existing_folder(dir, game_root))
        })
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

// A VO or VO_MOD folder holds character folders. Else a SWAT* folder is one character's lines.
fn by_voice_folder(dir: &[String]) -> Option<DeployRule> {
    if let Some(i) = dir.iter().position(|c| c.eq_ignore_ascii_case("VO") || c.eq_ignore_ascii_case("VO_MOD")) {
        return Some(DeployRule { from: dir[..=i].join("/"), to: VOICE_DIR.to_string() });
    }
    let i = dir.iter().rposition(|c| c.len() > 4 && c[..4].eq_ignore_ascii_case("SWAT"))?;
    Some(DeployRule { from: dir[..=i].join("/"), to: format!("{}/{}", VOICE_DIR, dir[i]) })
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

/// What deploying a mod's loose files created, kept in `<mods_dir>/.deployed` so they can be removed.
/// Written before anything is created, so a crash leaves a record of every path that may exist.
#[derive(Serialize, Deserialize, Default, Debug)]
struct Deployed {
    key: String,
    links: Vec<DeployedLink>,
    // Folders made for the links, outermost first
    dirs: Vec<PathBuf>,
    // Game files moved aside for a link, put back on undeploy
    #[serde(default)]
    replaced: Vec<Replaced>,
}

#[derive(Serialize, Deserialize, Debug)]
struct Replaced {
    path: PathBuf,
    backup: PathBuf,
    sha256: String,
}

const BACKUPS: &str = ".backups";

fn locked(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied || (cfg!(windows) && e.raw_os_error() == Some(32))
}

fn io_error(what: &str, path: &Path, e: std::io::Error) -> String {
    if locked(&e) {
        "Close Ready or Not and try again".to_string()
    } else {
        format!("Could not {} {}: {}", what, path.display(), e)
    }
}

/// Moves a file, by rename when it can and else by copy, hash check and delete, for a mods folder
/// on another drive than the game. The copy is checked against `sha256` before the original goes.
fn move_checked(from: &Path, to: &Path, sha256: &str, rename: fn(&Path, &Path) -> std::io::Result<()>) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| io_error("create", parent, e))?;
    }
    if rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).map_err(|e| io_error("copy", from, e))?;
    if crate::hashing::sha256_file(to)? != sha256 {
        let _ = fs::remove_file(to);
        return Err(format!("The copy of {} did not match, nothing was changed", from.display()));
    }
    fs::remove_file(from).map_err(|e| {
        let _ = fs::remove_file(to);
        io_error("move", from, e)
    })
}

fn plain_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

#[derive(Serialize, Deserialize, Debug)]
struct DeployedLink {
    path: PathBuf,
    size: u64,
    /// The mod file placed there. None in records from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    src: Option<PathBuf>,
    /// The placed file's identity on disk, once placed. None for a symlink.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<(u64, u64)>,
}

const RECORDS: &str = ".deployed";

fn record_path(mods_dir: &Path, key: &str) -> PathBuf {
    mods_dir.join(RECORDS).join(format!("{}.json", key.replace('/', ".")))
}

fn read_record(path: &Path) -> Option<Deployed> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn all_records(mods_dir: &Path) -> Vec<(PathBuf, Deployed)> {
    let Ok(entries) = fs::read_dir(mods_dir.join(RECORDS)) else { return Vec::new() };
    entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter_map(|p| read_record(&p).map(|r| (p, r)))
        .collect()
}

/// The game root for a Paks folder at `<root>/ReadyOrNot/Content/Paks`
pub(crate) fn game_root_for(paks_dir: &Path) -> Option<PathBuf> {
    let tail: Vec<String> = paks_dir.components().rev().take(3).map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    (tail == ["paks", "content", "readyornot"]).then(|| paks_dir.ancestors().nth(3).map(Path::to_path_buf)).flatten()
}

/// The rules in a mod folder's metadata.json
pub(crate) fn mod_rules(mod_dir: &Path) -> Vec<DeployRule> {
    fs::read_to_string(mod_dir.join("metadata.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|m| serde_json::from_value(m.get("deploy")?.clone()).ok())
        .unwrap_or_default()
}

/// A rule's folders are relative, stay inside the mod and the game, and keep out of Paks, which has its own links
fn check_rule(rule: &DeployRule) -> Result<(PathBuf, PathBuf), String> {
    let bad = |what: &str| format!("The game files rule {} to {} has a bad {} path", rule.from, rule.to, what);
    let from = crate::subscribe::safe_rel_path(&rule.from).map_err(|_| bad("mod"))?;
    let to = crate::subscribe::safe_rel_path(&rule.to).map_err(|_| bad("game"))?;
    let lower: Vec<String> = to.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    if lower.starts_with(&["readyornot".to_string(), "content".to_string(), "paks".to_string()]) {
        return Err(bad("game"));
    }
    Ok((from, to))
}

/// Every (mod file, game path) pair the rules place
fn planned(mod_dir: &Path, game_root: &Path, rules: &[DeployRule]) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let files = loose_files(mod_dir);
    let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
    for rule in rules {
        let (from, to) = check_rule(rule)?;
        let base = mod_dir.join(&from);
        for file in files.iter().filter(|f| f.starts_with(&base)) {
            let dst = game_root.join(&to).join(file.strip_prefix(&base).unwrap_or(file));
            if out.iter().any(|(_, d)| d == &dst) {
                return Err(format!("Two of the mod's files would go to {}", dst.display()));
            }
            out.push((file.clone(), dst));
        }
    }
    Ok(out)
}

const APPROVALS: &str = ".program-files";
const PROGRAM_EXTENSIONS: [&str; 8] = ["dll", "exe", "asi", "so", "bat", "cmd", "ps1", "vbs"];

// A file the game or Windows could run, by extension or by going into a Binaries folder
fn is_program_file(game_rel: &Path) -> bool {
    let ext = game_rel.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    PROGRAM_EXTENSIONS.contains(&ext.as_str())
        || game_rel.components().any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("binaries"))
}

fn approvals_path(mods_dir: &Path, key: &str) -> PathBuf {
    mods_dir.join(APPROVALS).join(format!("{}.json", key.replace('/', ".")))
}

/// (game relative path, sha256 of the mod file) for each program file the mod places
fn program_files(mod_dir: &Path, game_root: &Path) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (src, dst) in planned(mod_dir, game_root, &mod_rules(mod_dir))? {
        let rel = dst.strip_prefix(game_root).unwrap_or(&dst);
        if is_program_file(rel) {
            out.push((rel.to_string_lossy().replace('\\', "/"), crate::hashing::sha256_file(&src)?));
        }
    }
    out.sort();
    Ok(out)
}

/// Program files a pack mod places that the user has not allowed, as they are now. A mod the user
/// set up themselves needs no allowing, a pack's rules and files are someone else's.
pub(crate) fn unapproved_program_files(mods_dir: &Path, key: &str, mod_dir: &Path, game_root: &Path) -> Result<Vec<String>, String> {
    if !matches!(crate::packs::parse_key(key), Ok(crate::packs::KeyKind::Pack { .. })) {
        return Ok(Vec::new());
    }
    let approved: Vec<(String, String)> = fs::read_to_string(approvals_path(mods_dir, key))
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default();
    Ok(program_files(mod_dir, game_root)?.into_iter().filter(|f| !approved.contains(f)).map(|(p, _)| p).collect())
}

pub(crate) fn approve_program_files(mods_dir: &Path, key: &str, mod_dir: &Path, game_root: &Path) -> Result<(), String> {
    let path = approvals_path(mods_dir, key);
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let files = program_files(mod_dir, game_root)?;
    fs::write(&path, serde_json::to_string_pretty(&files).map_err(|e| e.to_string())?).map_err(|e| format!("Could not save the allowed files: {}", e))
}

#[tauri::command]
pub fn program_files_to_allow(app_handle: tauri::AppHandle, key: String) -> Result<Vec<String>, String> {
    let mods_dir = crate::vfs::get_mods_dir(&app_handle)?;
    let mod_dir = crate::packs::resolve_key(&mods_dir, &key)?;
    unapproved_program_files(&mods_dir, &key, &mod_dir, &crate::vfs::get_game_root(&app_handle)?)
}

#[tauri::command]
pub fn allow_program_files(app_handle: tauri::AppHandle, key: String) -> Result<(), String> {
    let mods_dir = crate::vfs::get_mods_dir(&app_handle)?;
    let mod_dir = crate::packs::resolve_key(&mods_dir, &key)?;
    approve_program_files(&mods_dir, &key, &mod_dir, &crate::vfs::get_game_root(&app_handle)?)
}

fn mod_name(mods_dir: &Path, key: &str) -> String {
    crate::packs::resolve_key(mods_dir, key)
        .ok()
        .and_then(|d| crate::vfs::read_meta(&d))
        .and_then(|m| m.get("name")?.as_str().map(str::to_string))
        .unwrap_or_else(|| key.to_string())
}

/// Places the mod's loose files in the game by its deploy rules. Nothing is left behind on an error.
/// Returns how many files were placed.
pub(crate) fn deploy(mods_dir: &Path, paks_dir: &Path, key: &str, mod_dir: &Path) -> Result<usize, String> {
    let rules = mod_rules(mod_dir);
    if rules.is_empty() {
        return Ok(0);
    }
    let game_root = game_root_for(paks_dir).ok_or("The game folder is not set, so game files cannot be placed")?;
    let plan = planned(mod_dir, &game_root, &rules)?;
    let unapproved = unapproved_program_files(mods_dir, key, mod_dir, &game_root)?;
    if !unapproved.is_empty() {
        return Err(format!(
            "{} places program files in the game that you have not allowed: {}. Turn it on from its card to review them.",
            mod_name(mods_dir, key),
            unapproved.join(", ")
        ));
    }
    let others = all_records(mods_dir);
    let mut replaced = Vec::new();
    for (_, dst) in &plan {
        let Ok(meta) = dst.symlink_metadata() else { continue };
        let rel = dst.strip_prefix(&game_root).unwrap_or(dst);
        if let Some((_, r)) = others.iter().find(|(_, r)| r.key != key && r.links.iter().any(|l| &l.path == dst)) {
            return Err(format!("{} is already placed by {}. Turn that mod off first.", rel.display(), mod_name(mods_dir, &r.key)));
        }
        if !meta.is_file() {
            return Err(format!("{} is in the way in the game folder and is not a file", rel.display()));
        }
        // A game file: it is moved aside and put back when the mod is turned off
        replaced.push(Replaced { path: dst.clone(), backup: mods_dir.join(BACKUPS).join(rel), sha256: crate::hashing::sha256_file(dst)? });
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    for (_, dst) in &plan {
        let mut missing: Vec<PathBuf> = dst.ancestors().skip(1).take_while(|d| *d != game_root && !d.exists()).map(Path::to_path_buf).collect();
        missing.reverse();
        for d in missing {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    let mut record = Deployed {
        key: key.to_string(),
        links: plan
            .iter()
            .map(|(src, dst)| DeployedLink { path: dst.clone(), size: fs::metadata(src).map(|m| m.len()).unwrap_or(0), src: Some(src.clone()), id: None })
            .collect(),
        dirs: dirs.clone(),
        replaced,
    };
    let path = record_path(mods_dir, key);
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| format!("Could not record game files: {}", e))?;
    fs::write(&path, serde_json::to_string_pretty(&record).map_err(|e| e.to_string())?)
        .map_err(|e| format!("Could not record game files: {}", e))?;

    let place = || -> Result<(), String> {
        for d in &dirs {
            fs::create_dir(d).map_err(|e| format!("Could not create {}: {}", d.display(), e))?;
        }
        for r in &record.replaced {
            move_checked(&r.path, &r.backup, &r.sha256, plain_rename)?;
        }
        for (src, dst) in &plan {
            crate::vfs::create_link(src, dst).map_err(|e| format!("Could not place {}: {}", dst.display(), e))?;
        }
        Ok(())
    };
    if let Err(e) = place() {
        let _ = undeploy(mods_dir, key);
        return Err(e);
    }
    // Lets a later check know a hard link or copy as ours even once the mod file is gone
    for link in &mut record.links {
        link.id = crate::vfs::file_id(&link.path).map(|f| f.id);
    }
    if let Ok(text) = serde_json::to_string_pretty(&record) {
        let _ = fs::write(&path, text);
    }
    Ok(plan.len())
}

// A path is removed only while it still is the link this manager made. Only Windows places hard links and copies.
fn is_ours(link: &DeployedLink, mods_dir: &Path) -> bool {
    match fs::symlink_metadata(&link.path) {
        Ok(m) if m.file_type().is_symlink() => fs::read_link(&link.path).is_ok_and(|t| t.starts_with(mods_dir)),
        Ok(m) if cfg!(windows) && m.is_file() => placed_file_is_ours(link, m.len()),
        _ => false,
    }
}

// A hard link or copy is ours by the identity recorded when it was placed, else by being a hard link of the
// mod file or a copy with its bytes, since a game file of the same size is not ours. Records from before
// the mod file was kept fall back to the size.
fn placed_file_is_ours(link: &DeployedLink, len: u64) -> bool {
    let now = crate::vfs::file_id(&link.path).map(|f| f.id);
    if now.is_some() && now == link.id && len == link.size {
        return true;
    }
    let Some(src) = &link.src else { return link.id.is_none() && len == link.size };
    if now.is_some() && now == crate::vfs::file_id(src).map(|f| f.id) {
        return true;
    }
    len == link.size && same_bytes(&link.path, src)
}

fn same_bytes(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else { return false };
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let Ok(n) = fa.read(&mut ba) else { return false };
        if n == 0 {
            return fb.read(&mut bb).is_ok_and(|m| m == 0);
        }
        if fb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
}

/// Also finishes or rolls back a deploy a crash cut short, since each step leaves a state this reads:
/// our link is removed, a game file in its place is newer than the backup and stays, an empty place
/// gets the backup back.
fn undeploy_record(mods_dir: &Path, record_file: &Path, record: &Deployed) -> Result<usize, String> {
    let mut removed = 0;
    for link in &record.links {
        if !is_ours(link, mods_dir) {
            continue;
        }
        fs::remove_file(&link.path).map_err(|e| io_error("remove", &link.path, e))?;
        removed += 1;
    }
    for r in &record.replaced {
        if !r.backup.exists() {
            continue;
        }
        if r.path.symlink_metadata().is_ok() {
            // A game update or verify put a newer file there, the backup is stale
            let _ = fs::remove_file(&r.backup);
        } else {
            move_checked(&r.backup, &r.path, &r.sha256, plain_rename)?;
        }
        prune_backup_dirs(mods_dir, &r.backup);
    }
    // Innermost first, and only while empty, so nothing the game or the user put there goes
    for dir in record.dirs.iter().rev() {
        let _ = fs::remove_dir(dir);
    }
    fs::remove_file(record_file).map_err(|e| format!("Could not update the game files record: {}", e))?;
    Ok(removed)
}

// Empty folders left in .backups once a file goes back
fn prune_backup_dirs(mods_dir: &Path, backup: &Path) {
    let root = mods_dir.join(BACKUPS);
    for dir in backup.ancestors().skip(1).take_while(|d| d.starts_with(&root)) {
        if fs::remove_dir(dir).is_err() {
            break;
        }
    }
}

/// Removes the loose files deploy placed for key. Returns how many were removed.
pub(crate) fn undeploy(mods_dir: &Path, key: &str) -> Result<usize, String> {
    let path = record_path(mods_dir, key);
    match read_record(&path) {
        Some(record) => undeploy_record(mods_dir, &path, &record),
        None => Ok(0),
    }
}

/// The (mod file, game path) pairs of the key's deploy that are still in place as placed
pub(crate) fn placed_pairs(mods_dir: &Path, paks_dir: &Path, key: &str, mod_dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Some(record) = read_record(&record_path(mods_dir, key)) else { return Vec::new() };
    let Some(game_root) = game_root_for(paks_dir) else { return Vec::new() };
    let Ok(plan) = planned(mod_dir, &game_root, &mod_rules(mod_dir)) else { return Vec::new() };
    plan.into_iter()
        .filter(|(_, dst)| record.links.iter().any(|l| &l.path == dst && is_ours(l, mods_dir)))
        .collect()
}

pub(crate) fn is_deployed(mods_dir: &Path, key: &str) -> bool {
    record_path(mods_dir, key).exists()
}

/// Removes the game files of mods whose folder is gone. Returns how many files were removed.
pub(crate) fn sweep(mods_dir: &Path) -> usize {
    sweep_where(mods_dir, |d| !d.is_dir())
}

/// At startup, before any op: also rolls back the deploy of a mod that is not on, which is what a
/// crash during an enable leaves, as the enabled flag is set last. Not safe while an enable runs.
pub(crate) fn recover(mods_dir: &Path) -> usize {
    sweep_where(mods_dir, |d| !d.is_dir() || !crate::vfs::flag_enabled(d))
}

fn sweep_where(mods_dir: &Path, undo: impl Fn(&Path) -> bool) -> usize {
    let mut removed = 0;
    for (path, record) in all_records(mods_dir) {
        let off = crate::packs::resolve_key(mods_dir, &record.key).map_or(true, |d| undo(&d));
        if off {
            removed += undeploy_record(mods_dir, &path, &record).unwrap_or(0);
        }
    }
    removed
}

const TURNED_OFF: &str = ".turned-off-by-game.json";

/// Keys of mods turned off because the game changed the files they placed
pub(crate) fn turned_off_by_game(mods_dir: &Path) -> Vec<String> {
    fs::read_to_string(mods_dir.join(TURNED_OFF)).ok().and_then(|c| serde_json::from_str(&c).ok()).unwrap_or_default()
}

fn write_turned_off(mods_dir: &Path, keys: &[String]) {
    let path = mods_dir.join(TURNED_OFF);
    if keys.is_empty() {
        let _ = fs::remove_file(path);
    } else if let Ok(json) = serde_json::to_string_pretty(keys) {
        let _ = fs::write(path, json);
    }
}

pub(crate) fn clear_turned_off(mods_dir: &Path, key: &str) {
    let mut keys = turned_off_by_game(mods_dir);
    if keys.iter().any(|k| k == key) {
        keys.retain(|k| k != key);
        write_turned_off(mods_dir, &keys);
    }
}

/// At startup, after `recover`: a mod that is on but whose placed files are no longer the ones
/// the manager made had them replaced or removed by a game update or a Steam file check. It is
/// turned off, which keeps the game's new files and puts back what it can, and marked so the
/// card can say why. Returns the keys turned off.
pub(crate) fn turn_off_changed(mods_dir: &Path, paks_dir: &Path) -> Vec<String> {
    let mut turned_off = turned_off_by_game(mods_dir);
    let mut now = Vec::new();
    for (_, record) in all_records(mods_dir) {
        if record.links.iter().all(|l| is_ours(l, mods_dir)) {
            continue;
        }
        let key = record.key;
        let on = crate::packs::resolve_key(mods_dir, &key).is_ok_and(|d| d.is_dir() && crate::vfs::flag_enabled(&d));
        if !on {
            continue;
        }
        match crate::vfs::disable_key(mods_dir, paks_dir, &key) {
            Ok(()) => {
                eprintln!("[LOOSE] {} turned off, the game changed its files", key);
                if !turned_off.contains(&key) {
                    turned_off.push(key.clone());
                }
                now.push(key);
            }
            Err(e) => eprintln!("[LOOSE] Could not turn off {}: {}", key, e),
        }
    }
    write_turned_off(mods_dir, &turned_off);
    now
}

/// Turns a folder picked in the game folder into the game relative path a rule takes
pub(crate) fn game_relative(game_root: &Path, picked: &Path) -> Result<String, String> {
    let root = fs::canonicalize(game_root).unwrap_or_else(|_| game_root.to_path_buf());
    let picked = fs::canonicalize(picked).unwrap_or_else(|_| picked.to_path_buf());
    let rel = picked.strip_prefix(&root).map_err(|_| "That folder is not inside the game folder".to_string())?;
    if rel.as_os_str().is_empty() {
        return Err("Pick a folder inside the game folder, not the game folder itself".to_string());
    }
    Ok(components(rel).join("/"))
}

#[tauri::command]
pub async fn pick_game_subfolder(app_handle: tauri::AppHandle, start: Option<String>) -> Result<Option<String>, String> {
    let root = crate::vfs::get_game_root(&app_handle)?;
    // Opens at the deepest folder of the current value that exists, else at the game folder
    let mut dir = start
        .and_then(|s| crate::subscribe::safe_rel_path(&s).ok())
        .map(|rel| root.join(rel))
        .unwrap_or_else(|| root.clone());
    while !dir.is_dir() && dir.starts_with(&root) && dir != root {
        dir.pop();
    }
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Choose where in the game folder these files go")
        .set_directory(&dir)
        .pick_folder()
        .await;
    picked.map(|p| game_relative(&root, p.path())).transpose()
}

fn backup_files(mods_dir: &Path) -> Vec<walkdir::DirEntry> {
    walkdir::WalkDir::new(mods_dir.join(BACKUPS))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .collect()
}

#[derive(Serialize, Debug, PartialEq)]
pub struct BackupStats {
    pub files: usize,
    pub bytes: u64,
}

pub(crate) fn backup_stats(mods_dir: &Path) -> BackupStats {
    let files = backup_files(mods_dir);
    BackupStats { files: files.len(), bytes: files.iter().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum() }
}

#[derive(Serialize, Debug, Default)]
pub struct RestoreReport {
    /// Mods turned off, by name
    pub turned_off: Vec<String>,
    /// Game files put back from backups
    pub restored: usize,
    /// What could not be done, one line each
    pub failed: Vec<String>,
    /// Files still in the backups folder afterwards, with no mod to put them back for
    pub left: usize,
}

/// Turns off every mod with game files placed, which puts every backed up game file back.
/// For leaving the manager or a broken game. A mod whose pack is busy is skipped and named.
pub(crate) fn restore_all(mods_dir: &Path, paks_dir: &Path) -> RestoreReport {
    let before = backup_files(mods_dir).len();
    let mut report = RestoreReport::default();
    for (_, record) in all_records(mods_dir) {
        let key = &record.key;
        let name = mod_name(mods_dir, key);
        let _op = match crate::packs::parse_key(key) {
            Ok(crate::packs::KeyKind::Pack { pack_id, .. }) => {
                match crate::subscribe::OpGuard::begin(&mods_dir.join(&pack_id), crate::subscribe::OpKind::Local) {
                    Some(op) => Some(op),
                    None => {
                        report.failed.push(format!("{}: its pack is busy, try again when it finishes", name));
                        continue;
                    }
                }
            }
            _ => None,
        };
        let here = crate::packs::resolve_key(mods_dir, key).is_ok_and(|d| d.is_dir());
        let done = if here { crate::vfs::disable_key(mods_dir, paks_dir, key) } else { undeploy(mods_dir, key).map(|_| ()) };
        match done {
            Ok(()) => report.turned_off.push(name),
            Err(e) => report.failed.push(format!("{}: {}", name, e)),
        }
    }
    report.left = backup_files(mods_dir).len();
    report.restored = before.saturating_sub(report.left);
    report
}

#[tauri::command]
pub fn game_file_backups(app_handle: tauri::AppHandle) -> Result<BackupStats, String> {
    Ok(backup_stats(&crate::vfs::get_mods_dir(&app_handle)?))
}

#[tauri::command]
pub async fn restore_all_game_files(app_handle: tauri::AppHandle) -> Result<RestoreReport, String> {
    let mods_dir = crate::vfs::get_mods_dir(&app_handle)?;
    let paks_dir = crate::vfs::get_paks_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || restore_all(&mods_dir, &paks_dir)).await.map_err(|e| e.to_string())
}

/// A folder of the mod that holds loose files, itself or below it
#[derive(Serialize, Debug, PartialEq)]
pub struct LooseFolder {
    pub path: String,
    pub files: usize,
}

#[derive(Serialize, Debug)]
pub struct DeploySetup {
    pub folders: Vec<LooseFolder>,
    pub rules: Vec<DeployRule>,
    pub guesses: Vec<DeployRule>,
}

/// Every folder a rule could start from, with how many loose files sit at or below it
fn loose_folders(mod_dir: &Path) -> Vec<LooseFolder> {
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for file in loose_files(mod_dir) {
        let Some(rel) = file.parent().and_then(|p| p.strip_prefix(mod_dir).ok()) else { continue };
        let parts = components(rel);
        for i in 1..=parts.len() {
            *counts.entry(parts[..i].join("/")).or_default() += 1;
        }
    }
    counts.into_iter().map(|(path, files)| LooseFolder { path, files }).collect()
}

fn setup_for(mod_dir: &Path, game_root: &Path) -> DeploySetup {
    DeploySetup { folders: loose_folders(mod_dir), rules: mod_rules(mod_dir), guesses: guess_rules(mod_dir, game_root) }
}

#[tauri::command]
pub fn deploy_setup(app_handle: tauri::AppHandle, key: String) -> Result<DeploySetup, String> {
    let mods_dir = crate::vfs::get_mods_dir(&app_handle)?;
    let mod_dir = crate::packs::resolve_key(&mods_dir, &key)?;
    Ok(setup_for(&mod_dir, &crate::vfs::get_game_root(&app_handle)?))
}

fn write_rules(mod_dir: &Path, rules: &[DeployRule]) -> Result<(), String> {
    let path = mod_dir.join("metadata.json");
    let mut meta: serde_json::Value = fs::read_to_string(&path)
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let obj = meta.as_object_mut().ok_or("metadata.json is not an object")?;
    if rules.is_empty() {
        obj.remove("deploy");
    } else {
        obj.insert("deploy".to_string(), serde_json::to_value(rules).map_err(|e| e.to_string())?);
    }
    fs::write(&path, serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?)
        .map_err(|e| format!("Could not write {}: {}", path.display(), e))
}

/// Saves the rules, and for a mod that has its files placed, places them again by the new rules.
/// When the new rules cannot be placed the old ones are kept and placed back.
pub(crate) fn save_rules(mods_dir: &Path, paks_dir: &Path, key: &str, rules: &[DeployRule]) -> Result<(), String> {
    crate::packs::ensure_editable(mods_dir, key)?;
    let mod_dir = crate::packs::resolve_key(mods_dir, key)?;
    let files = loose_files(&mod_dir);
    for rule in rules {
        let (from, _) = check_rule(rule)?;
        if !files.iter().any(|f| f.starts_with(mod_dir.join(&from))) {
            return Err(format!("{} has no game files in it", rule.from));
        }
    }
    let old = mod_rules(&mod_dir);
    let placed = is_deployed(mods_dir, key);
    if placed {
        undeploy(mods_dir, key)?;
    }
    write_rules(&mod_dir, rules)?;
    if placed {
        if let Err(e) = deploy(mods_dir, paks_dir, key, &mod_dir) {
            write_rules(&mod_dir, &old)?;
            let _ = deploy(mods_dir, paks_dir, key, &mod_dir);
            return Err(e);
        }
    }
    crate::packs::mark_dirty(mods_dir, key);
    Ok(())
}

/// The game relative paths the rules place, lowercased with forward slashes since Windows ignores case.
/// Rules that cannot be placed give nothing.
pub(crate) fn game_paths(mod_dir: &Path, rules: &[DeployRule]) -> std::collections::BTreeSet<String> {
    planned(mod_dir, Path::new(""), rules)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, dst)| dst.to_string_lossy().replace('\\', "/").to_lowercase())
        .collect()
}

/// Another mod that places some of the same game files
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Clash {
    pub name: String,
    pub files: usize,
}

/// Each of `others`, as (name, folder), that places any of `mine`, with how many
pub(crate) fn clashes<'a>(mine: &std::collections::BTreeSet<String>, others: impl IntoIterator<Item = (String, &'a Path)>) -> Vec<Clash> {
    if mine.is_empty() {
        return Vec::new();
    }
    others
        .into_iter()
        .filter_map(|(name, dir)| {
            let rules = mod_rules(dir);
            let files = if rules.is_empty() { 0 } else { game_paths(dir, &rules).intersection(mine).count() };
            (files > 0).then_some(Clash { name, files })
        })
        .collect()
}

/// The mods that can be on with this one: the rest of its pack, or the other loose mods
fn peers(mods_dir: &Path, key: &str) -> Vec<String> {
    match crate::packs::parse_key(key) {
        Ok(crate::packs::KeyKind::Pack { pack_id, .. }) => crate::packs::read_manifest(&mods_dir.join(&pack_id))
            .map(|m| m.mod_ids.iter().map(|id| format!("{}/{}", pack_id, id)).collect())
            .unwrap_or_default(),
        Ok(crate::packs::KeyKind::Loose(_)) => fs::read_dir(mods_dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| matches!(crate::packs::parse_key(n), Ok(crate::packs::KeyKind::Loose(_))))
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
    .into_iter()
    .filter(|k| k != key)
    .collect()
}

pub(crate) fn clashes_for(mods_dir: &Path, key: &str, rules: &[DeployRule]) -> Result<Vec<Clash>, String> {
    let mine = game_paths(&crate::packs::resolve_key(mods_dir, key)?, rules);
    let dirs: Vec<(String, PathBuf)> = peers(mods_dir, key)
        .into_iter()
        .filter_map(|k| Some((mod_name(mods_dir, &k), crate::packs::resolve_key(mods_dir, &k).ok()?)))
        .collect();
    Ok(clashes(&mine, dirs.iter().map(|(n, d)| (n.clone(), d.as_path()))))
}

/// Mods that place some of the same game files as this one, by `rules` or else its saved rules
#[tauri::command]
pub fn deploy_clashes(app_handle: tauri::AppHandle, key: String, rules: Option<Vec<DeployRule>>) -> Result<Vec<Clash>, String> {
    let mods_dir = crate::vfs::get_mods_dir(&app_handle)?;
    let rules = match rules {
        Some(r) => r,
        None => mod_rules(&crate::packs::resolve_key(&mods_dir, &key)?),
    };
    clashes_for(&mods_dir, &key, &rules)
}

#[tauri::command]
pub async fn set_deploy_rules(app_handle: tauri::AppHandle, key: String, rules: Vec<DeployRule>) -> Result<(), String> {
    let mods_dir = crate::vfs::get_mods_dir(&app_handle)?;
    let paks_dir = crate::vfs::get_paks_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || save_rules(&mods_dir, &paks_dir, &key, &rules)).await.map_err(|e| e.to_string())?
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
        put(&m, "Mod/ReadyOrNot/Content/Splash/a.bmp.uasset", b"x");
        put(&m, "Mod/ReadyOrNot/Content/Splash/b.uexp", b"x");
        put(&m, "binaries/Win64/dwmapi.dll", b"x");
        put(&m, "Content/Movies/intro.bk2", b"x");
        put(&m, "Other/ReadyOrNot/Content/VO/SWATJudge/a.ogg", b"x");
        assert_eq!(guess_rules(&m, &g), [
            rule("Content", "ReadyOrNot/Content"),
            rule("Mod/ReadyOrNot", "ReadyOrNot"),
            rule("Other/ReadyOrNot/Content/VO", "ReadyOrNot/Content/VO_MOD"),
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
        let g = game();
        let m = scratch("guess-none");
        put(&m, "Stuff/readme.txt", b"x");
        put(&m, "Stuff/Sounds/a.ogg", b"x");
        put(&m, "loose.ogg", b"x");
        assert!(guess_rules(&m, &g).is_empty());
    }

    #[test]
    fn mod_183_maps_its_character_folder_to_vo_mod() {
        let g = game();
        let m = scratch("guess-183");
        put(&m, "AUSSIE_OPERATOR/AVLP_readme.txt", b"x");
        put(&m, "AUSSIE_OPERATOR/SWATJudge/a.ogg", b"x");
        assert_eq!(guess_rules(&m, &g), [rule("AUSSIE_OPERATOR/SWATJudge", "ReadyOrNot/Content/VO_MOD/SWATJudge")]);
    }

    #[test]
    fn a_vo_folder_maps_to_vo_mod_as_a_whole() {
        let g = game();
        let m = scratch("guess-vo");
        put(&m, "Mod/Content/VO/SWATJudge/a.ogg", b"x");
        put(&m, "Mod/Content/VO/SWATAlpha/a.ogg", b"x");
        assert_eq!(guess_rules(&m, &g), [rule("Mod/Content/VO", "ReadyOrNot/Content/VO_MOD")]);
    }

    // A mods folder and a game whose Paks folder sits where the manager expects
    fn setup(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = scratch(name);
        let (mods, game) = (root.join("mods"), root.join("game"));
        let paks = game.join("ReadyOrNot/Content/Paks");
        fs::create_dir_all(&paks).unwrap();
        fs::create_dir_all(game.join("ReadyOrNot/Content/Movies")).unwrap();
        put(&game, "ReadyOrNot/Content/Movies/intro.bk2", b"game file");
        fs::create_dir_all(&mods).unwrap();
        (mods, game, paks)
    }

    fn judge(mods: &Path, key: &str, to: &str) -> PathBuf {
        let dir = mods.join(key);
        put(&dir, "AUSSIE/SWATJudge/a.ogg", b"aa");
        put(&dir, "AUSSIE/SWATJudge/sub/b.ogg", b"bbb");
        put(&dir, "AUSSIE/readme.txt", b"x");
        let meta = serde_json::json!({"name": format!("Judge {}", key), "deploy": [{"from": "AUSSIE/SWATJudge", "to": to}]});
        fs::write(dir.join("metadata.json"), meta.to_string()).unwrap();
        dir
    }

    fn game_tree(game: &Path) -> Vec<String> {
        let mut out: Vec<String> = walkdir::WalkDir::new(game).into_iter().filter_map(Result::ok)
            .map(|e| e.path().strip_prefix(game).unwrap().to_string_lossy().replace('\\', "/")).collect();
        out.sort();
        out
    }

    #[test]
    fn game_root_is_three_up_from_paks() {
        assert_eq!(game_root_for(Path::new("/g/ReadyOrNot/Content/Paks")), Some(PathBuf::from("/g")));
        assert_eq!(game_root_for(Path::new("/tmp/paks")), None);
    }

    #[test]
    fn deploy_then_undeploy_leaves_the_game_as_it_was() {
        let (mods, game, paks) = setup("deploy-round");
        let dir = judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        let before = game_tree(&game);
        assert_eq!(deploy(&mods, &paks, "183", &dir).unwrap(), 2);
        assert_eq!(fs::read(game.join("ReadyOrNot/Content/VO_MOD/SWATJudge/sub/b.ogg")).unwrap(), b"bbb");
        assert!(!game.join("ReadyOrNot/Content/VO_MOD/SWATJudge/readme.txt").exists());
        assert!(is_deployed(&mods, "183"));
        assert_eq!(undeploy(&mods, "183").unwrap(), 2);
        assert_eq!(game_tree(&game), before);
        assert!(!is_deployed(&mods, "183"));
    }

    fn movie_mod(mods: &Path) -> PathBuf {
        let dir = mods.join("50");
        put(&dir, "Movies/intro.bk2", b"mod intro");
        put(&dir, "Movies/new.bk2", b"mod");
        fs::write(dir.join("metadata.json"), r#"{"deploy": [{"from": "Movies", "to": "ReadyOrNot/Content/Movies"}]}"#).unwrap();
        dir
    }

    #[test]
    fn a_replaced_game_file_comes_back_byte_for_byte() {
        let (mods, game, paks) = setup("replace-round");
        let dir = movie_mod(&mods);
        let intro = game.join("ReadyOrNot/Content/Movies/intro.bk2");
        let before = game_tree(&game);
        assert_eq!(deploy(&mods, &paks, "50", &dir).unwrap(), 2);
        assert_eq!(fs::read(&intro).unwrap(), b"mod intro");
        assert_eq!(fs::read(mods.join(".backups/ReadyOrNot/Content/Movies/intro.bk2")).unwrap(), b"game file");
        undeploy(&mods, "50").unwrap();
        assert_eq!(fs::read(&intro).unwrap(), b"game file");
        assert_eq!(game_tree(&game), before);
        assert!(!mods.join(".backups/ReadyOrNot").exists());
    }

    #[test]
    fn a_backup_on_another_drive_goes_by_copy_and_check() {
        let root = scratch("move-copy");
        let (from, to) = (root.join("game/a.bin"), root.join("backups/x/a.bin"));
        put(&root, "game/a.bin", b"original");
        let sha = crate::hashing::sha256_file(&from).unwrap();
        let no_rename: fn(&Path, &Path) -> std::io::Result<()> = |_, _| Err(std::io::Error::other("cross device"));
        move_checked(&from, &to, &sha, no_rename).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read(&to).unwrap(), b"original");
        put(&root, "game/b.bin", b"changed");
        let err = move_checked(&root.join("game/b.bin"), &root.join("backups/b.bin"), &sha, no_rename).unwrap_err();
        assert!(err.contains("did not match"), "{err}");
        assert!(root.join("game/b.bin").exists() && !root.join("backups/b.bin").exists());
    }

    #[test]
    fn a_game_update_over_our_link_keeps_the_new_file() {
        let (mods, game, paks) = setup("replace-updated");
        let dir = movie_mod(&mods);
        let intro = game.join("ReadyOrNot/Content/Movies/intro.bk2");
        deploy(&mods, &paks, "50", &dir).unwrap();
        fs::remove_file(&intro).unwrap();
        fs::write(&intro, b"patched game file").unwrap();
        undeploy(&mods, "50").unwrap();
        assert_eq!(fs::read(&intro).unwrap(), b"patched game file");
        assert!(!mods.join(".backups/ReadyOrNot/Content/Movies/intro.bk2").exists());
    }

    #[test]
    fn a_crash_mid_enable_is_rolled_back() {
        let (mods, game, paks) = setup("replace-crash");
        let dir = movie_mod(&mods);
        let intro = game.join("ReadyOrNot/Content/Movies/intro.bk2");
        deploy(&mods, &paks, "50", &dir).unwrap();
        let record = fs::read(record_path(&mods, "50")).unwrap();

        // Stopped after the backup move, before the link: the place is empty, the backup goes back
        fs::remove_file(&intro).unwrap();
        fs::remove_file(game.join("ReadyOrNot/Content/Movies/new.bk2")).unwrap();
        assert_eq!(sweep(&mods), 0, "the folder is there, only startup recovery rolls back");
        assert!(is_deployed(&mods, "50"));
        assert_eq!(recover(&mods), 0);
        assert_eq!(fs::read(&intro).unwrap(), b"game file");
        assert!(!is_deployed(&mods, "50"));

        // Stopped right after the record was written: the game file is still there and stays
        fs::write(record_path(&mods, "50"), &record).unwrap();
        recover(&mods);
        assert_eq!(fs::read(&intro).unwrap(), b"game file");
        assert!(!is_deployed(&mods, "50"));
    }

    #[test]
    fn a_placed_file_is_ours_by_identity_or_bytes_and_a_game_file_of_its_size_is_not() {
        let dir = scratch("ours");
        let src = dir.join("mod.bk2");
        fs::write(&src, b"mod movie").unwrap();
        let link = |path: &Path, src: Option<&Path>, id: Option<(u64, u64)>| DeployedLink {
            path: path.to_path_buf(),
            size: 9,
            src: src.map(Path::to_path_buf),
            id,
        };

        let game = dir.join("game.bk2");
        fs::write(&game, b"game file").unwrap();
        assert!(!placed_file_is_ours(&link(&game, Some(&src), None), 9));

        let copy = dir.join("copy.bk2");
        fs::copy(&src, &copy).unwrap();
        assert!(placed_file_is_ours(&link(&copy, Some(&src), None), 9));

        let hard = dir.join("hard.bk2");
        fs::hard_link(&src, &hard).unwrap();
        assert!(placed_file_is_ours(&link(&hard, Some(&src), None), 9));

        // The recorded identity holds once the mod file is gone
        let id = crate::vfs::file_id(&copy).map(|f| f.id);
        fs::remove_file(&hard).unwrap();
        fs::remove_file(&src).unwrap();
        assert!(placed_file_is_ours(&link(&copy, Some(&src), id), 9));
        assert!(!placed_file_is_ours(&link(&game, Some(&src), id), 9));

        // Records from before the mod file was kept go by size
        assert!(placed_file_is_ours(&link(&game, None, None), 9));
    }

    #[test]
    fn a_folder_in_the_way_is_refused() {
        let (mods, game, paks) = setup("replace-dir");
        let dir = movie_mod(&mods);
        fs::create_dir_all(game.join("ReadyOrNot/Content/Movies/new.bk2")).unwrap();
        assert!(deploy(&mods, &paks, "50", &dir).unwrap_err().contains("not a file"));
        assert_eq!(fs::read(game.join("ReadyOrNot/Content/Movies/intro.bk2")).unwrap(), b"game file");
        assert!(!is_deployed(&mods, "50"));
        assert!(record_of_none(&mods));
    }

    fn record_of_none(mods: &Path) -> bool {
        all_records(mods).is_empty()
    }

    #[test]
    fn two_mods_on_one_file_conflict_by_name() {
        let (mods, game, paks) = setup("deploy-conflict");
        let first = judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        let second = judge(&mods, "184", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        deploy(&mods, &paks, "183", &first).unwrap();
        let err = deploy(&mods, &paks, "184", &second).unwrap_err();
        assert!(err.contains("Judge 183"), "{err}");
        assert!(!is_deployed(&mods, "184"));
        assert_eq!(undeploy(&mods, "183").unwrap(), 2);
        assert!(!game.join("ReadyOrNot/Content/VO_MOD").exists());
    }

    #[test]
    fn a_bad_rule_is_refused() {
        let (mods, _game, paks) = setup("deploy-bad");
        for to in ["../outside", "/etc", "ReadyOrNot/Content/Paks/x", "readyornot/content/paks"] {
            let dir = judge(&mods, "183", to);
            assert!(deploy(&mods, &paks, "183", &dir).is_err(), "{to}");
            assert!(!is_deployed(&mods, "183"));
        }
    }

    #[test]
    fn a_folder_the_game_made_meanwhile_is_kept() {
        let (mods, game, paks) = setup("deploy-shared-dir");
        let dir = judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        deploy(&mods, &paks, "183", &dir).unwrap();
        put(&game, "ReadyOrNot/Content/VO_MOD/SWATAlpha/x.ogg", b"user");
        undeploy(&mods, "183").unwrap();
        assert!(!game.join("ReadyOrNot/Content/VO_MOD/SWATJudge").exists());
        assert!(game.join("ReadyOrNot/Content/VO_MOD/SWATAlpha/x.ogg").exists());
    }

    #[test]
    fn a_file_that_replaced_our_link_is_left_alone() {
        let (mods, game, paks) = setup("deploy-replaced");
        let dir = judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        deploy(&mods, &paks, "183", &dir).unwrap();
        let a = game.join("ReadyOrNot/Content/VO_MOD/SWATJudge/a.ogg");
        fs::remove_file(&a).unwrap();
        fs::write(&a, b"from a game update").unwrap();
        assert_eq!(undeploy(&mods, "183").unwrap(), 1);
        assert_eq!(fs::read(&a).unwrap(), b"from a game update");
    }

    #[test]
    fn restore_all_turns_off_mods_and_puts_game_files_back() {
        let (mods, game, paks) = setup("restore-all");
        movie_mod(&mods);
        judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        put(&mods, "300/a.pak", b"plain pak mod");
        let before = game_tree(&game);
        for key in ["50", "183", "300"] {
            crate::vfs::enable_key(&mods, &paks, key).unwrap();
        }
        assert_eq!(backup_stats(&mods), BackupStats { files: 1, bytes: 9 });

        let report = restore_all(&mods, &paks);
        let mut off = report.turned_off.clone();
        off.sort();
        assert_eq!(off, ["50", "Judge 183"]);
        assert_eq!((report.restored, report.left, report.failed.len()), (1, 0, 0));
        assert_eq!(fs::read(game.join("ReadyOrNot/Content/Movies/intro.bk2")).unwrap(), b"game file");
        assert!(!crate::vfs::flag_enabled(&mods.join("50")) && crate::vfs::flag_enabled(&mods.join("300")));
        let mut now = game_tree(&game);
        now.retain(|p| !p.starts_with("ReadyOrNot/Content/Paks/"));
        assert_eq!(now, before);
        assert_eq!(backup_stats(&mods), BackupStats { files: 0, bytes: 0 });
    }

    #[test]
    fn restore_all_skips_a_busy_pack() {
        let (mods, game, paks) = setup("restore-busy");
        judge(&mods, "P/183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        crate::packs::write_manifest(&mods.join("P"), &crate::packs::PackManifest {
            pack_id: "P".into(), name: "P".into(), mod_ids: vec!["183".into()], ..Default::default() }).unwrap();
        crate::vfs::enable_key(&mods, &paks, "P/183").unwrap();
        let busy = crate::subscribe::OpGuard::begin(&mods.join("P"), crate::subscribe::OpKind::Download).unwrap();
        let report = restore_all(&mods, &paks);
        assert!(report.turned_off.is_empty());
        assert!(report.failed[0].contains("busy"), "{:?}", report.failed);
        assert!(game.join("ReadyOrNot/Content/VO_MOD/SWATJudge/a.ogg").exists());
        drop(busy);
        assert_eq!(restore_all(&mods, &paks).turned_off, ["Judge P/183"]);
    }

    #[test]
    fn setup_lists_folders_with_counts_and_guesses() {
        let (mods, game, _paks) = setup("setup-list");
        let dir = judge(&mods, "183", "x");
        write_rules(&dir, &[]).unwrap();
        let s = setup_for(&dir, &game);
        assert_eq!(s.folders, [
            LooseFolder { path: "AUSSIE".into(), files: 2 },
            LooseFolder { path: "AUSSIE/SWATJudge".into(), files: 2 },
            LooseFolder { path: "AUSSIE/SWATJudge/sub".into(), files: 1 },
        ]);
        assert!(s.rules.is_empty());
        assert_eq!(s.guesses, [rule("AUSSIE/SWATJudge", "ReadyOrNot/Content/VO_MOD/SWATJudge")]);
    }

    #[test]
    fn saving_rules_on_a_placed_mod_moves_its_files() {
        let (mods, game, paks) = setup("save-rules");
        let dir = judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        crate::vfs::enable_key(&mods, &paks, "183").unwrap();
        save_rules(&mods, &paks, "183", &[rule("AUSSIE/SWATJudge", "ReadyOrNot/Content/VO_MOD/SWATAlpha")]).unwrap();
        assert!(!game.join("ReadyOrNot/Content/VO_MOD/SWATJudge").exists());
        assert!(game.join("ReadyOrNot/Content/VO_MOD/SWATAlpha/a.ogg").exists());
        assert_eq!(mod_rules(&dir), [rule("AUSSIE/SWATJudge", "ReadyOrNot/Content/VO_MOD/SWATAlpha")]);
    }

    #[test]
    fn rules_that_cannot_be_placed_keep_the_old_ones() {
        let (mods, game, paks) = setup("save-rules-bad");
        let dir = judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        let other = judge(&mods, "184", "ReadyOrNot/Content/VO_MOD/SWATAlpha");
        crate::vfs::enable_key(&mods, &paks, "183").unwrap();
        crate::vfs::enable_key(&mods, &paks, "184").unwrap();
        let err = save_rules(&mods, &paks, "183", &[rule("AUSSIE/SWATJudge", "ReadyOrNot/Content/VO_MOD/SWATAlpha")]).unwrap_err();
        assert!(err.contains("Judge 184"), "{err}");
        assert_eq!(mod_rules(&dir), [rule("AUSSIE/SWATJudge", "ReadyOrNot/Content/VO_MOD/SWATJudge")]);
        assert!(game.join("ReadyOrNot/Content/VO_MOD/SWATJudge/a.ogg").exists());
        assert!(save_rules(&mods, &paks, "183", &[rule("Nope", "ReadyOrNot/Content/X")]).is_err());
        assert!(save_rules(&mods, &paks, "183", &[rule("AUSSIE/SWATJudge", "../x")]).is_err());
        let _ = other;
    }

    #[test]
    fn clashes_name_mods_of_the_same_group_that_place_the_same_files() {
        let (mods, _game, _paks) = setup("clashes");
        judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        judge(&mods, "184", "readyornot/content/vo_mod/swatjudge");
        judge(&mods, "185", "ReadyOrNot/Content/VO_MOD/SWATAlpha");
        judge(&mods, "P/186", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        crate::packs::write_manifest(&mods.join("P"), &crate::packs::PackManifest {
            pack_id: "P".into(), name: "P".into(), mod_ids: vec!["186".into()], ..Default::default() }).unwrap();
        let saved = mod_rules(&mods.join("183"));
        assert_eq!(clashes_for(&mods, "183", &saved).unwrap(), [Clash { name: "Judge 184".into(), files: 2 }]);
        let moved = [rule("AUSSIE/SWATJudge", "ReadyOrNot/Content/VO_MOD/SWATAlpha")];
        assert_eq!(clashes_for(&mods, "183", &moved).unwrap(), [Clash { name: "Judge 185".into(), files: 2 }]);
        assert!(clashes_for(&mods, "P/186", &mod_rules(&mods.join("P/186"))).unwrap().is_empty());
        assert!(clashes_for(&mods, "183", &[]).unwrap().is_empty());
    }

    #[test]
    fn rules_cannot_be_set_on_a_linked_pack() {
        let (mods, _game, paks) = setup("save-rules-linked");
        judge(&mods, "P/183", "x");
        crate::packs::write_manifest(&mods.join("P"), &crate::packs::PackManifest {
            pack_id: "P".into(), name: "P".into(), mod_ids: vec!["183".into()],
            source: Some(crate::packs::PackSource { kind: "server".into(), ..Default::default() }), ..Default::default() }).unwrap();
        assert!(save_rules(&mods, &paks, "P/183", &[]).is_err());
    }

    fn pack_with(mods: &Path, files: &[(&str, &[u8])], rules: serde_json::Value) -> PathBuf {
        let dir = mods.join("P/77");
        for (rel, bytes) in files {
            put(&dir, rel, bytes);
        }
        fs::write(dir.join("metadata.json"), serde_json::json!({"name": "Tool", "deploy": rules}).to_string()).unwrap();
        crate::packs::write_manifest(&mods.join("P"), &crate::packs::PackManifest {
            pack_id: "P".into(), name: "P".into(), mod_ids: vec!["77".into()], ..Default::default() }).unwrap();
        dir
    }

    #[test]
    fn a_pack_mod_placing_a_dll_waits_for_the_user() {
        let (mods, game, paks) = setup("program-files");
        let dir = pack_with(&mods, &[("Win64/hook.dll", b"v1"), ("Win64/hook.ini", b"cfg")],
            serde_json::json!([{"from": "Win64", "to": "ReadyOrNot/Binaries/Win64"}]));
        let err = crate::vfs::enable_key(&mods, &paks, "P/77").unwrap_err();
        assert!(err.contains("ReadyOrNot/Binaries/Win64/hook.dll") && err.contains("hook.ini"), "{err}");
        assert!(!game.join("ReadyOrNot/Binaries").exists());

        approve_program_files(&mods, "P/77", &dir, &game).unwrap();
        assert!(unapproved_program_files(&mods, "P/77", &dir, &game).unwrap().is_empty());
        crate::vfs::enable_key(&mods, &paks, "P/77").unwrap();
        assert!(game.join("ReadyOrNot/Binaries/Win64/hook.dll").exists());

        // A pack update that changes the dll asks again
        crate::vfs::disable_key(&mods, &paks, "P/77").unwrap();
        fs::write(dir.join("Win64/hook.dll"), b"v2").unwrap();
        assert_eq!(unapproved_program_files(&mods, "P/77", &dir, &game).unwrap(), ["ReadyOrNot/Binaries/Win64/hook.dll"]);
        assert!(crate::vfs::enable_key(&mods, &paks, "P/77").is_err());
    }

    #[test]
    fn program_files_outside_packs_and_plain_files_in_packs_need_nothing() {
        let (mods, game, paks) = setup("program-files-free");
        put(&mods, "9/Win64/hook.dll", b"x");
        fs::write(mods.join("9/metadata.json"), r#"{"deploy": [{"from": "Win64", "to": "ReadyOrNot/Binaries/Win64"}]}"#).unwrap();
        crate::vfs::enable_key(&mods, &paks, "9").unwrap();
        let dir = pack_with(&mods, &[("VO/a.ogg", b"x")], serde_json::json!([{"from": "VO", "to": "ReadyOrNot/Content/VO_MOD"}]));
        assert!(unapproved_program_files(&mods, "P/77", &dir, &game).unwrap().is_empty());
        crate::vfs::enable_key(&mods, &paks, "P/77").unwrap();
    }

    #[test]
    fn a_pack_rule_pointing_outside_the_game_is_refused() {
        let (mods, game, paks) = setup("pack-bad-rule");
        for to in ["../outside", "/etc", "C:/Windows", "ReadyOrNot/Content/Paks", "ReadyOrNot\\..\\x"] {
            pack_with(&mods, &[("VO/a.ogg", b"x")], serde_json::json!([{"from": "VO", "to": to}]));
            let err = crate::vfs::enable_key(&mods, &paks, "P/77").unwrap_err();
            assert!(err.contains("bad game path"), "{to}: {err}");
        }
        assert!(!game.parent().unwrap().join("outside").exists());
    }

    #[test]
    fn a_game_update_over_placed_files_turns_the_mod_off_and_marks_it() {
        let (mods, game, paks) = setup("game-changed");
        movie_mod(&mods);
        judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        crate::vfs::enable_key(&mods, &paks, "50").unwrap();
        crate::vfs::enable_key(&mods, &paks, "183").unwrap();
        assert!(turn_off_changed(&mods, &paks).is_empty());

        // The update writes its own intro over the link
        let intro = game.join("ReadyOrNot/Content/Movies/intro.bk2");
        fs::remove_file(&intro).unwrap();
        fs::write(&intro, b"patched intro").unwrap();
        assert_eq!(turn_off_changed(&mods, &paks), ["50"]);
        assert_eq!(fs::read(&intro).unwrap(), b"patched intro");
        assert!(!game.join("ReadyOrNot/Content/Movies/new.bk2").exists());
        assert!(!crate::vfs::flag_enabled(&mods.join("50")) && !is_deployed(&mods, "50"));
        assert!(crate::vfs::flag_enabled(&mods.join("183")));
        let marked: Vec<_> = crate::vfs::scan_dir(&mods).into_iter().filter(|m| m.turned_off_by_game).map(|m| m.id).collect();
        assert_eq!(marked, ["50"]);

        // Turning it on again places it over the new file and clears the mark
        crate::vfs::enable_key(&mods, &paks, "50").unwrap();
        assert_eq!(fs::read(&intro).unwrap(), b"mod intro");
        assert!(turned_off_by_game(&mods).is_empty());
    }

    #[test]
    fn a_picked_folder_becomes_a_game_relative_path() {
        let (_mods, game, _paks) = setup("pick-rel");
        let vo = game.join("ReadyOrNot/Content/Movies");
        assert_eq!(game_relative(&game, &vo).unwrap(), "ReadyOrNot/Content/Movies");
        assert!(game_relative(&game, &game).unwrap_err().contains("not the game folder itself"));
        assert!(game_relative(&game, game.parent().unwrap()).unwrap_err().contains("not inside"));
    }

    #[test]
    fn recovery_keeps_mods_that_are_on() {
        let (mods, game, paks) = setup("recover-on");
        let on = judge(&mods, "200", "ReadyOrNot/Content/VO_MOD/SWATAlpha");
        crate::vfs::set_enabled_flag(&on, true);
        deploy(&mods, &paks, "200", &on).unwrap();
        assert_eq!(recover(&mods), 0);
        assert!(is_deployed(&mods, "200") && game.join("ReadyOrNot/Content/VO_MOD/SWATAlpha/a.ogg").exists());
    }

    #[test]
    fn sweep_removes_files_of_deleted_mods() {
        let (mods, game, paks) = setup("deploy-sweep");
        let dir = judge(&mods, "183", "ReadyOrNot/Content/VO_MOD/SWATJudge");
        let kept = judge(&mods, "200", "ReadyOrNot/Content/VO_MOD/SWATAlpha");
        deploy(&mods, &paks, "183", &dir).unwrap();
        deploy(&mods, &paks, "200", &kept).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(sweep(&mods), 2);
        assert!(!game.join("ReadyOrNot/Content/VO_MOD/SWATJudge").exists());
        assert!(is_deployed(&mods, "200") && !is_deployed(&mods, "183"));
    }

    fn write_wav(path: &Path, spec: hound::WavSpec, frames: usize) {
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..frames * spec.channels as usize {
            let v = ((i as f32) * 0.05).sin();
            match spec.sample_format {
                hound::SampleFormat::Float => w.write_sample(v).unwrap(),
                hound::SampleFormat::Int => w.write_sample((v * ((1i64 << (spec.bits_per_sample - 1)) - 1) as f32) as i32).unwrap(),
            }
        }
        w.finalize().unwrap();
    }

    #[test]
    fn wavs_become_ogg_vorbis_and_the_wavs_go() {
        let m = scratch("wav-ogg");
        let stereo24 = hound::WavSpec { channels: 2, sample_rate: 44100, bits_per_sample: 24, sample_format: hound::SampleFormat::Int };
        let mono16 = hound::WavSpec { channels: 1, sample_rate: 22050, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        fs::create_dir_all(m.join("SWATJudge")).unwrap();
        write_wav(&m.join("SWATJudge/[CALL]Pain_0.wav"), stereo24, 44100);
        write_wav(&m.join("SWATJudge/quiet.WAV"), mono16, 5000);
        put(&m, "SWATJudge/broken.wav", b"not a wav");
        put(&m, "addons/x.wav", b"left alone");

        let mut seen = Vec::new();
        assert_eq!(convert_wavs(&m, &mut |done, total| seen.push((done, total))), ["SWATJudge/broken.wav"]);
        assert_eq!(seen.first(), Some(&(0, 3)));
        assert_eq!(seen.last(), Some(&(3, 3)));
        assert_eq!(seen.len(), 4);
        assert!(!m.join("SWATJudge/[CALL]Pain_0.wav").exists() && !m.join("SWATJudge/quiet.WAV").exists());
        assert!(m.join("SWATJudge/broken.wav").exists() && !m.join("SWATJudge/broken.ogg").exists());
        assert!(m.join("addons/x.wav").exists());
        assert!(!m.join("SWATJudge/[CALL]Pain_0.ogg.part").exists());

        for (name, rate, channels) in [("[CALL]Pain_0.ogg", 44100, 2), ("quiet.ogg", 22050, 1)] {
            let bytes = fs::read(m.join("SWATJudge").join(name)).unwrap();
            assert_eq!(&bytes[..4], b"OggS");
            let decoder = vorbis_rs::VorbisDecoder::new(std::io::Cursor::new(bytes)).unwrap();
            assert_eq!((decoder.sampling_frequency().get(), decoder.channels().get()), (rate, channels));
        }
    }
}
