use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::Emitter;

use crate::accounts::Conn;
use crate::packs::{self, BaseSnapshot, CachedHash, ModState, PackManifest, Upstream};
use crate::server::{Progress, RemoteManifest, RemoteMod, VersionEntry};
use crate::subscribe::{self, OpGuard, OpKind};
use crate::vfs::{self, SwapError};

const SERVER_KIND: &str = "server";
/// Starts the error for a fork whose local source was deleted. The frontend matches it to offer Unlink.
pub const SOURCE_DELETED: &str = "The pack this fork came from was deleted";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncKind {
    /// Updated in the source, untouched in the fork
    TakeSource,
    /// New in the source, not in the fork
    Add,
    /// Removed from the source, still in the fork
    OfferRemove,
    /// Updated in the source, removed from the fork
    StaysRemoved,
    /// The source and the fork both changed it, to different files
    Conflict,
}

impl SyncKind {
    /// Rows a sync applies without asking
    pub fn is_automatic(self) -> bool {
        matches!(self, SyncKind::TakeSource | SyncKind::Add)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncChoice {
    /// Take the source's state, which for OfferRemove means removing the mod
    Take,
    /// Keep the fork's state
    Keep,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SyncItem {
    pub mod_id: String,
    pub name: String,
    pub kind: SyncKind,
    pub default_choice: SyncChoice,
    pub source: Option<ModState>,
    pub fork: Option<ModState>,
    /// The fork's other mods that place some of the same game files as the source's copy
    #[serde(default)]
    pub clashes: Vec<crate::loose::Clash>,
}

/// Compares a fork with its source against the base they share, one row per mod that needs showing, sorted by mod id.
/// A mod the source did not change, or that the fork already matches, gives no row.
pub fn plan_sync(base: &BTreeMap<String, ModState>, source: &BTreeMap<String, ModState>, fork: &BTreeMap<String, ModState>) -> Vec<SyncItem> {
    let mut ids: Vec<&String> = base.keys().chain(source.keys()).collect();
    ids.sort();
    ids.dedup();
    let mut items = Vec::new();
    for id in ids {
        let (b, s, f) = (base.get(id), source.get(id), fork.get(id));
        let kind = match (b, s, f) {
            (Some(b), Some(s), _) if b.hash == s.hash => continue,
            (_, Some(s), Some(f)) if f.hash == s.hash => continue,
            (Some(_), Some(_), None) => SyncKind::StaysRemoved,
            (Some(b), Some(_), Some(f)) if f.hash == b.hash => SyncKind::TakeSource,
            (None, Some(_), None) => SyncKind::Add,
            (_, Some(_), Some(_)) => SyncKind::Conflict,
            // A mod the fork changed and the source removed is also only offered
            (Some(_), None, Some(_)) => SyncKind::OfferRemove,
            (_, None, _) => continue,
        };
        let default_choice = if kind.is_automatic() { SyncChoice::Take } else { SyncChoice::Keep };
        let name = s.or(f).or(b).map(|m| m.name.clone()).unwrap_or_default();
        items.push(SyncItem { mod_id: id.clone(), name, kind, default_choice, source: s.cloned(), fork: f.cloned(), clashes: Vec::new() });
    }
    items
}

/// The base to save after a sync. It becomes the source's state, except that every row of `plan` whose mod id
/// is not in `settled` keeps its old base entry, or stays absent, so it shows again next time.
/// `settled` holds the rows that were applied or decided either way. A StaysRemoved row needs no decision and always settles.
pub fn next_base(
    base: &BTreeMap<String, ModState>,
    source: &BTreeMap<String, ModState>,
    plan: &[SyncItem],
    settled: &[String],
) -> BTreeMap<String, ModState> {
    let mut next = source.clone();
    for item in plan {
        if item.kind == SyncKind::StaysRemoved || settled.contains(&item.mod_id) {
            continue;
        }
        match base.get(&item.mod_id) {
            Some(old) => next.insert(item.mod_id.clone(), old.clone()),
            None => next.remove(&item.mod_id),
        };
    }
    next
}

/// Where a fork's source mods come from
#[allow(clippy::large_enum_variant)]
enum Origin {
    /// The source's folder in this library, with its server's newer version when it has to be updated first
    Installed { dir: PathBuf, manifest: PackManifest, newer: Option<(Conn, RemoteManifest)> },
    /// A linked source that is not installed, read from its server
    Remote { conn: Conn, manifest: RemoteManifest },
}

impl Origin {
    fn name(&self) -> String {
        match self {
            Origin::Installed { newer: Some((_, r)), .. } | Origin::Remote { manifest: r, .. } => r.name.clone(),
            Origin::Installed { manifest, .. } => manifest.name.clone(),
        }
    }

    fn version(&self) -> Option<String> {
        match self {
            Origin::Installed { newer: Some((_, r)), .. } | Origin::Remote { manifest: r, .. } => Some(r.version.clone()),
            Origin::Installed { manifest, .. } => manifest.version.clone(),
        }
    }

    // The state the sync applies, which for an outdated installed copy is its server's
    fn states(&self) -> Result<BTreeMap<String, ModState>, String> {
        match self {
            Origin::Installed { newer: Some((_, r)), .. } | Origin::Remote { manifest: r, .. } => Ok(crate::publish::remote_states(r)),
            Origin::Installed { dir, manifest, .. } => states_cached(dir, manifest, true),
        }
    }

    /// The source's folder of a mod, when its files are on disk
    fn mod_dir(&self, id: &str) -> Option<PathBuf> {
        match self {
            Origin::Installed { dir, newer: None, .. } => Some(dir.join(id)),
            _ => None,
        }
    }

    fn detail(&self, id: &str) -> ModDetail {
        match self {
            Origin::Installed { newer: Some((_, r)), .. } | Origin::Remote { manifest: r, .. } => match r.mods.iter().find(|m| m.id == id) {
                Some(m) => remote_detail(m, r.published_at),
                None => ModDetail::default(),
            },
            Origin::Installed { dir, .. } => dir_detail(&dir.join(id)),
        }
    }
}

fn upstream_server(up: &Upstream) -> Option<&str> {
    up.source.as_ref().filter(|s| s.kind == SERVER_KIND).and_then(|s| s.server.as_deref())
}

fn installed_pack(mods_dir: &Path, pack_id: &str) -> Option<PackManifest> {
    packs::parse_key(&format!("{}/1", pack_id)).ok()?;
    packs::read_manifest(&mods_dir.join(pack_id))
}

fn find_source(mods_dir: &Path, fork: &PackManifest, base_name: &str, connect: &dyn Fn(&str) -> Conn) -> Result<Origin, String> {
    let up = fork.upstream.as_ref().ok_or_else(|| format!("{} has no source to sync from", fork.name))?;
    let dir = mods_dir.join(&up.pack_id);
    let installed = installed_pack(mods_dir, &up.pack_id);
    let Some(server) = upstream_server(up) else {
        return match installed {
            Some(manifest) => Ok(Origin::Installed { dir, manifest, newer: None }),
            None if up.source.is_some() => Err(subscribe::DRIVE_GONE.to_string()),
            None => Err(format!("{}. Unlink it to stop syncing.", SOURCE_DELETED)),
        };
    };
    let conn = connect(server);
    let name = installed.as_ref().map_or(base_name, |m| m.name.as_str()).to_string();
    match (subscribe::fetch_source(&conn, &up.pack_id, &name), installed) {
        (Ok(remote), Some(manifest)) => {
            let newer = (manifest.version.as_deref() != Some(remote.version.as_str())).then_some((conn, remote));
            Ok(Origin::Installed { dir, manifest, newer })
        }
        (Ok(remote), None) => Ok(Origin::Remote { conn, manifest: remote }),
        (Err(e), Some(manifest)) => {
            eprintln!("[FORKSYNC] Using the installed copy of {}: {}", name, e);
            Ok(Origin::Installed { dir, manifest, newer: None })
        }
        (Err(e), None) => Err(e),
    }
}

// pack_mod_states, saving the hash cache when every mod was hashed and nothing else is writing the pack
fn states_cached(pack_dir: &Path, manifest: &PackManifest, trust_records: bool) -> Result<BTreeMap<String, ModState>, String> {
    let mut fresh: BTreeMap<String, CachedHash> = BTreeMap::new();
    let states = vfs::pack_mod_states(pack_dir, manifest, trust_records, &mut fresh)?;
    let complete = !trust_records || manifest.installed_hashes.is_empty();
    if complete && fresh != manifest.local_hashes {
        if let Some(_op) = OpGuard::begin(pack_dir, OpKind::Local) {
            if let Some(mut m) = packs::read_manifest(pack_dir) {
                m.local_hashes = fresh;
                if let Err(e) = packs::write_manifest(pack_dir, &m) {
                    eprintln!("[FORKSYNC] Could not save the hash cache of {}: {}", manifest.pack_id, e);
                }
            }
        }
    }
    Ok(states)
}

fn read_fork(mods_dir: &Path, fork_id: &str) -> Result<PackManifest, String> {
    installed_pack(mods_dir, fork_id).ok_or_else(|| format!("No modpack folder for {:?}", fork_id))
}

fn fork_base(fork_dir: &Path, fork: &PackManifest) -> Result<BaseSnapshot, String> {
    packs::read_changelog(fork_dir)
        .base
        .ok_or_else(|| format!("{} has no record of the mods it was forked with, so it cannot sync", fork.name))
}

/// What the player sees of a mod when the fork and the source both changed it
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct ModDetail {
    pub version: Option<String>,
    /// The Nexus file it was installed from
    pub file: Option<String>,
    /// Addons turned on
    pub addons: Vec<String>,
    /// Files placed through deploy rules. None when only the server's list is known.
    pub loose_files: Option<usize>,
    /// Seconds since the epoch, of the newest file or of the source's publish
    pub changed: Option<u64>,
}

fn dir_detail(dir: &Path) -> ModDetail {
    let meta = vfs::read_meta(dir);
    // Files of one mod often share a name, so the file's own version is what tells them apart
    let file = meta.as_ref().and_then(|m| m.get("installed_file")).and_then(|f| {
        let name = f.get("name")?.as_str()?;
        Some(match f.get("version").and_then(|v| v.as_str()) {
            Some(v) => format!("{} {}", name, v),
            None => name.to_string(),
        })
    });
    let addons = crate::hashing::addon_states(dir).into_iter().filter(|(_, on)| *on).map(|(name, _)| name).collect();
    let changed = crate::hashing::list_mod_files(dir)
        .unwrap_or_default()
        .iter()
        .filter(|(rel, _, _)| !crate::hashing::is_meta_file(rel))
        .filter_map(|(_, full, _)| crate::hashing::mtime_ns(full))
        .max()
        .map(|ns| ns / 1_000_000_000);
    ModDetail { version: vfs::meta_version(meta.as_ref()), file, addons, loose_files: Some(crate::loose::loose_files(dir).len()), changed }
}

fn remote_detail(m: &RemoteMod, published_at: u64) -> ModDetail {
    let addons = m.addons.iter().filter(|(_, on)| **on).map(|(name, _)| name.clone()).collect();
    ModDetail { version: m.version.clone(), file: None, addons, loose_files: None, changed: Some(published_at) }
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LeftKind {
    /// Added by the fork, not in the source
    Yours,
    /// Added by both with the same files, so it joins the base
    Same,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct LeftAlone {
    pub mod_id: String,
    pub name: String,
    pub kind: LeftKind,
    pub source: Option<ModState>,
    pub fork: Option<ModState>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Compare {
    pub fork: ModDetail,
    pub source: ModDetail,
}

#[derive(Serialize, Debug)]
pub struct SyncPreview {
    pub source_name: String,
    pub source_version: Option<String>,
    /// The source's version when the fork was made or last synced
    pub forked_version: Option<String>,
    /// The installed copy of the source is older than its server's, so the sync updates it first
    pub updates_source: bool,
    pub items: Vec<SyncItem>,
    pub left_alone: Vec<LeftAlone>,
    /// Keyed by mod id, for each conflict
    pub compare: BTreeMap<String, Compare>,
}

struct Compared {
    origin: Origin,
    base: BaseSnapshot,
    source: BTreeMap<String, ModState>,
    fork: BTreeMap<String, ModState>,
    plan: Vec<SyncItem>,
}

fn compare_fork(mods_dir: &Path, fork_id: &str, connect: &dyn Fn(&str) -> Conn) -> Result<Compared, String> {
    let fork_dir = mods_dir.join(fork_id);
    let manifest = read_fork(mods_dir, fork_id)?;
    let base = fork_base(&fork_dir, &manifest)?;
    let origin = find_source(mods_dir, &manifest, &base.name, connect)?;
    let source = origin.states()?;
    let fork = states_cached(&fork_dir, &manifest, false)?;
    let plan = plan_sync(&base.mods, &source, &fork);
    Ok(Compared { origin, base, source, fork, plan })
}

// Marks each row that brings in a source mod placing game files one of the fork's other mods already places
fn mark_clashes(plan: &mut [SyncItem], origin: &Origin, fork_dir: &Path, fork: &BTreeMap<String, ModState>) {
    for item in plan.iter_mut().filter(|i| i.source.is_some()) {
        let Some(dir) = origin.mod_dir(&item.mod_id) else { continue };
        let mine = crate::loose::game_paths(&dir, &crate::loose::mod_rules(&dir));
        let others: Vec<(String, PathBuf)> =
            fork.iter().filter(|(id, _)| **id != item.mod_id).map(|(id, m)| (m.name.clone(), fork_dir.join(id))).collect();
        item.clashes = crate::loose::clashes(&mine, others.iter().map(|(n, d)| (n.clone(), d.as_path())));
    }
}

fn preview_in(mods_dir: &Path, fork_id: &str, connect: &dyn Fn(&str) -> Conn) -> Result<SyncPreview, String> {
    let mut c = compare_fork(mods_dir, fork_id, connect)?;
    let fork_dir = mods_dir.join(fork_id);
    mark_clashes(&mut c.plan, &c.origin, &fork_dir, &c.fork);
    let mut left_alone = Vec::new();
    for (id, mine) in c.fork.iter().filter(|(id, _)| !c.base.mods.contains_key(*id)) {
        let kind = match c.source.get(id) {
            None => LeftKind::Yours,
            Some(s) if s.hash == mine.hash => LeftKind::Same,
            Some(_) => continue,
        };
        left_alone.push(LeftAlone { mod_id: id.clone(), name: mine.name.clone(), kind, source: c.source.get(id).cloned(), fork: Some(mine.clone()) });
    }
    let compare = c
        .plan
        .iter()
        .filter(|i| i.kind == SyncKind::Conflict)
        .map(|i| (i.mod_id.clone(), Compare { fork: dir_detail(&fork_dir.join(&i.mod_id)), source: c.origin.detail(&i.mod_id) }))
        .collect();
    Ok(SyncPreview {
        source_name: c.origin.name(),
        source_version: c.origin.version(),
        forked_version: c.base.version.clone(),
        updates_source: matches!(c.origin, Origin::Installed { newer: Some(_), .. }),
        items: c.plan,
        left_alone,
        compare,
    })
}

#[derive(Serialize, Debug, PartialEq)]
pub struct ForkStatus {
    pub pack_id: String,
    pub source_version: Option<String>,
    /// Rows a sync would show, apart from mods that stay removed
    pub changes: usize,
    /// Of those, the ones the player decides
    pub needs_you: usize,
}

fn status_in(mods_dir: &Path, connect: &dyn Fn(&str) -> Conn) -> Vec<ForkStatus> {
    let mut out = Vec::new();
    for name in vfs::child_dirs(mods_dir).unwrap_or_default() {
        if !installed_pack(mods_dir, &name).is_some_and(|m| m.upstream.is_some()) {
            continue;
        }
        match compare_fork(mods_dir, &name, connect) {
            Ok(c) => {
                let rows: Vec<&SyncItem> = c.plan.iter().filter(|i| i.kind != SyncKind::StaysRemoved).collect();
                out.push(ForkStatus {
                    pack_id: name,
                    source_version: c.origin.version(),
                    changes: rows.len(),
                    needs_you: rows.iter().filter(|i| !i.kind.is_automatic()).count(),
                });
            }
            Err(e) => eprintln!("[FORKSYNC] Could not compare {} with its source: {}", name, e),
        }
    }
    out
}

#[derive(Serialize, Debug, Default)]
pub struct SyncSummary {
    /// Rows applied, mods taken from the source or removed
    pub applied: usize,
    /// "<key>: <error>" for each mod that could not be turned on again
    pub not_enabled: Vec<String>,
    /// Keys no longer in the library, from the fork and from an updated source
    pub removed_keys: Vec<String>,
    pub failed_deletes: Vec<String>,
}

fn synced_note(name: &str, version: Option<&str>) -> String {
    match version {
        Some(v) => format!("Synced from {} v{}", name, v.strip_prefix(['v', 'V']).unwrap_or(v)),
        None => format!("Synced from {}", name),
    }
}

/// Applies a sync under the fork's op. Rows not in choices take their default, so a missing automatic row is applied.
/// A row counts as settled, and leaves the next sync, once it is applied or the player picked for a row that needs them.
#[allow(clippy::too_many_arguments)]
fn sync_fork_dir(
    mods_dir: &Path,
    paks_dir: &Path,
    fork_id: &str,
    choices: &[(String, SyncChoice)],
    active: &dyn Fn(&str) -> bool,
    connect: &dyn Fn(&str) -> Conn,
    progress: &mut dyn FnMut(Progress),
) -> Result<SyncSummary, String> {
    let fork_dir = mods_dir.join(fork_id);
    let manifest = read_fork(mods_dir, fork_id)?;
    let op = OpGuard::begin_named(&fork_dir, OpKind::Download, &manifest.name)?;
    let base = fork_base(&fork_dir, &manifest)?;
    let mut summary = SyncSummary::default();

    let mut origin = find_source(mods_dir, &manifest, &base.name, connect)?;
    if let Origin::Installed { manifest: installed, newer: Some((conn, _)), .. } = &origin {
        let source_id = installed.pack_id.clone();
        let updated = subscribe::update_pack(conn, mods_dir, paks_dir, &source_id, active(&source_id), &[], progress)?;
        summary.removed_keys.extend(updated.removed_keys);
        let manifest = installed_pack(mods_dir, &source_id).ok_or_else(|| format!("No modpack folder for {:?}", source_id))?;
        origin = Origin::Installed { dir: mods_dir.join(&source_id), manifest, newer: None };
    }
    let (source_name, source_version) = (origin.name(), origin.version());
    let source = origin.states()?;
    let mine = states_cached(&fork_dir, &manifest, false)?;
    let plan = plan_sync(&base.mods, &source, &mine);

    let picked: BTreeMap<&str, SyncChoice> = choices.iter().map(|(id, c)| (id.as_str(), *c)).collect();
    let (mut taken, mut dropped, mut settled) = (Vec::new(), Vec::new(), Vec::new());
    for item in plan.iter().filter(|i| i.kind != SyncKind::StaysRemoved) {
        let choice = picked.get(item.mod_id.as_str()).copied();
        if choice.unwrap_or(item.default_choice) == SyncChoice::Take {
            if item.kind == SyncKind::OfferRemove { &mut dropped } else { &mut taken }.push(item.mod_id.clone());
        } else if choice.is_none() || item.kind.is_automatic() {
            continue;
        }
        settled.push(item.mod_id.clone());
    }
    summary.applied = taken.len() + dropped.len();

    // Read again, since hashing the fork may have saved its hash cache
    let mut next = read_fork(mods_dir, fork_id)?;
    let mut log = packs::read_changelog(&fork_dir);
    log.base = Some(BaseSnapshot { name: source_name.clone(), version: source_version.clone(), mods: next_base(&base.mods, &source, &plan, &settled) });
    if summary.applied == 0 {
        packs::write_changelog(&fork_dir, &log)?;
        return Ok(summary);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let notes = synced_note(&source_name, source_version.as_deref());
    log.entries.insert(0, VersionEntry { version: next.version.clone().unwrap_or_default(), published_at: now, notes, publisher: None });
    next.mod_ids.retain(|id| !dropped.contains(id));
    for id in &taken {
        if !next.mod_ids.contains(id) {
            next.mod_ids.push(id.clone());
        }
    }
    for id in taken.iter().chain(&dropped) {
        next.installed_hashes.remove(id);
        let prefix = format!("{}/", id);
        next.local_hashes.retain(|key, _| !key.starts_with(&prefix));
    }

    let staging = mods_dir.join(format!(".fork-{}", uuid::Uuid::new_v4()));
    let staged = staging.join(fork_id);
    let fork_on = active(fork_id);
    let built = (|| -> Result<(), String> {
        let source_root = match &origin {
            Origin::Installed { dir, .. } => dir.clone(),
            Origin::Remote { conn, manifest } => {
                let into = staging.join("source");
                if !taken.is_empty() {
                    subscribe::download_mods(conn, manifest, &taken, &into, &fork_dir, mods_dir, &|| op.cancelled(), progress)?;
                }
                into
            }
        };
        fs::create_dir_all(&staged).map_err(|e| format!("Failed to create staging folder: {}", e))?;
        let entries: Vec<_> = fs::read_dir(&fork_dir)
            .and_then(|d| d.collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("Failed to read {}: {}", fork_dir.display(), e))?;
        // The bar counts each top level entry kept plus each mod taken, and turning mods on after the swap
        let total = entries.len() + taken.len();
        let mut done = 0;
        let mut step = |done: &mut usize| {
            progress(crate::publish::progress_event(fork_id, "syncing", *done, total, None, (0, 0)));
            *done += 1;
        };
        for entry in entries {
            step(&mut done);
            let name = entry.file_name().to_string_lossy().to_string();
            let replaced = taken.contains(&name) || dropped.contains(&name);
            if replaced || name == "pack.json" || name == packs::CHANGELOG_FILE {
                continue;
            }
            let file_type = entry.file_type().map_err(|e| e.to_string())?;
            if file_type.is_dir() {
                vfs::link_tree(&entry.path(), &staged.join(&name))?;
            } else if file_type.is_file() {
                fs::copy(entry.path(), staged.join(&name)).map_err(|e| format!("Failed to copy {}: {}", entry.path().display(), e))?;
            }
        }
        for id in &taken {
            step(&mut done);
            let dir = staged.join(id);
            vfs::link_tree(&source_root.join(id), &dir)?;
            let on = if manifest.mod_ids.contains(id) { vfs::flag_enabled(&fork_dir.join(id)) } else { fork_on };
            vfs::clear_enabled_flag(&dir)?;
            if on {
                vfs::set_enabled_flag(&dir, true);
            }
        }
        packs::write_manifest(&staged, &next)?;
        packs::write_changelog(&staged, &log)
    })();
    if let Err(e) = built {
        return Err(vfs::abandon_staging(&staging, e));
    }

    match vfs::swap_pack(mods_dir, paks_dir, &staging, &staged, &fork_dir, fork_id) {
        Ok(()) => {}
        Err(SwapError::RolledBack(e)) => return Err(vfs::abandon_staging(&staging, e)),
        Err(SwapError::Stranded(e)) => return Err(e),
    }
    if paks_dir.is_dir() {
        let total = next.mod_ids.len();
        for (done, id) in next.mod_ids.iter().enumerate() {
            progress(crate::publish::progress_event(fork_id, "enabling", done, total, None, (0, 0)));
            let dir = fork_dir.join(id);
            if !vfs::flag_enabled(&dir) {
                continue;
            }
            let key = format!("{}/{}", fork_id, id);
            if let Err(e) = vfs::enable_key(mods_dir, paks_dir, &key) {
                vfs::set_enabled_flag(&dir, false);
                summary.not_enabled.push(format!("{}: {}", key, e));
            }
        }
        vfs::sweep_orphans(paks_dir, mods_dir);
    }
    if let Err(e) = fs::remove_dir_all(&staging) {
        if e.kind() != std::io::ErrorKind::NotFound {
            summary.failed_deletes.push(staging.display().to_string());
        }
    }
    packs::mark_pack_dirty(mods_dir, fork_id);
    summary.removed_keys.extend(dropped.iter().map(|id| format!("{}/{}", fork_id, id)));
    Ok(summary)
}

/// Records an installed pack as the source of a fork made before forks kept one. The changelog's base stays as it is.
fn link_source_in(mods_dir: &Path, fork_id: &str, source_id: &str) -> Result<PackManifest, String> {
    let fork_dir = mods_dir.join(fork_id);
    let fork = read_fork(mods_dir, fork_id)?;
    if fork_id.eq_ignore_ascii_case(source_id) {
        return Err("A pack cannot be its own source".to_string());
    }
    let source = installed_pack(mods_dir, source_id).ok_or_else(|| format!("No modpack folder for {:?}", source_id))?;
    let _op = OpGuard::begin_named(&fork_dir, OpKind::Local, &fork.name)?;
    let base = fork_base(&fork_dir, &fork)?;
    let mut next = read_fork(mods_dir, fork_id)?;
    next.upstream = Some(Upstream { pack_id: source.pack_id, source: source.source, version: base.version });
    packs::write_manifest(&fork_dir, &next)?;
    Ok(next)
}

fn unlink_source_in(mods_dir: &Path, fork_id: &str) -> Result<(), String> {
    let fork_dir = mods_dir.join(fork_id);
    let fork = read_fork(mods_dir, fork_id)?;
    let _op = OpGuard::begin_named(&fork_dir, OpKind::Local, &fork.name)?;
    let mut next = read_fork(mods_dir, fork_id)?;
    next.upstream = None;
    packs::write_manifest(&fork_dir, &next)
}

/// The pack a fork was made from or last synced with, as its changelog records it
#[derive(Serialize, Debug, PartialEq)]
pub struct ForkOrigin {
    pub name: String,
    pub version: Option<String>,
}

fn origin_in(mods_dir: &Path, fork_id: &str) -> Result<Option<ForkOrigin>, String> {
    read_fork(mods_dir, fork_id)?;
    Ok(packs::read_changelog(&mods_dir.join(fork_id)).base.map(|b| ForkOrigin { name: b.name, version: b.version }))
}

fn live(base: &str) -> Conn {
    Conn::live(base)
}

#[tauri::command]
pub async fn fork_sync_preview(app_handle: tauri::AppHandle, pack_id: String) -> Result<SyncPreview, String> {
    let mods_dir = vfs::get_mods_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || preview_in(&mods_dir, &pack_id, &live)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn sync_fork(app_handle: tauri::AppHandle, pack_id: String, choices: Vec<(String, SyncChoice)>) -> Result<SyncSummary, String> {
    let mods_dir = vfs::get_mods_dir(&app_handle)?;
    let paks_dir = subscribe::paks_or_placeholder(&app_handle, &mods_dir);
    let applied = crate::config::load_config(app_handle.clone())?.active_preset;
    let handle = app_handle.clone();
    let summary = tauri::async_runtime::spawn_blocking(move || {
        let active = |id: &str| applied.as_deref() == Some(format!("pack:{}", id).as_str());
        // Every step, the source's update included, shows on the fork
        let mut emit = |mut p: Progress| {
            p.pack_id = pack_id.clone();
            let _ = handle.emit("pack-progress", p);
        };
        sync_fork_dir(&mods_dir, &paks_dir, &pack_id, &choices, &active, &live, &mut emit)
    })
    .await
    .map_err(|e| e.to_string())??;
    if !summary.removed_keys.is_empty() {
        let mut config = crate::config::load_config(app_handle.clone())?;
        crate::config::strip_keys_from_presets(&mut config, &summary.removed_keys);
        crate::config::save_config(app_handle, config)
            .map_err(|e| format!("The fork was synced but saved presets could not be updated: {}", e))?;
    }
    Ok(summary)
}

#[tauri::command]
pub async fn fork_sync_status(app_handle: tauri::AppHandle) -> Result<Vec<ForkStatus>, String> {
    let mods_dir = vfs::get_mods_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || status_in(&mods_dir, &live)).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn fork_origin(app_handle: tauri::AppHandle, pack_id: String) -> Result<Option<ForkOrigin>, String> {
    let mods_dir = vfs::get_mods_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || origin_in(&mods_dir, &pack_id)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn link_fork_source(app_handle: tauri::AppHandle, pack_id: String, upstream_pack_id: String) -> Result<PackManifest, String> {
    let mods_dir = vfs::get_mods_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || link_source_in(&mods_dir, &pack_id, &upstream_pack_id))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn unlink_fork_source(app_handle: tauri::AppHandle, pack_id: String) -> Result<(), String> {
    let mods_dir = vfs::get_mods_dir(&app_handle)?;
    tauri::async_runtime::spawn_blocking(move || unlink_source_in(&mods_dir, &pack_id)).await.map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(name: &str, hash: &str) -> ModState {
        ModState { name: name.into(), hash: hash.into(), ..Default::default() }
    }

    fn map(items: &[(&str, &str)]) -> BTreeMap<String, ModState> {
        items.iter().map(|(id, hash)| (id.to_string(), st(&format!("Mod {}", id), hash))).collect()
    }

    fn one(base: &[(&str, &str)], source: &[(&str, &str)], fork: &[(&str, &str)]) -> Vec<(SyncKind, SyncChoice)> {
        plan_sync(&map(base), &map(source), &map(fork)).into_iter().map(|i| (i.kind, i.default_choice)).collect()
    }

    #[test]
    fn updated_in_source_unchanged_in_fork_takes_the_source() {
        let plan = plan_sync(&map(&[("1", "a")]), &map(&[("1", "b")]), &map(&[("1", "a")]));
        assert_eq!(plan, [SyncItem {
            mod_id: "1".into(), name: "Mod 1".into(), kind: SyncKind::TakeSource, default_choice: SyncChoice::Take,
            source: Some(st("Mod 1", "b")), fork: Some(st("Mod 1", "a")), clashes: Vec::new(),
        }]);
    }

    #[test]
    fn added_in_source_not_in_fork_is_added() {
        assert_eq!(one(&[], &[("1", "a")], &[]), [(SyncKind::Add, SyncChoice::Take)]);
    }

    #[test]
    fn removed_from_source_unchanged_in_fork_is_offered() {
        assert_eq!(one(&[("1", "a")], &[], &[("1", "a")]), [(SyncKind::OfferRemove, SyncChoice::Keep)]);
    }

    #[test]
    fn removed_from_source_changed_in_fork_is_offered() {
        assert_eq!(one(&[("1", "a")], &[], &[("1", "c")]), [(SyncKind::OfferRemove, SyncChoice::Keep)]);
    }

    #[test]
    fn removed_from_both_gives_nothing() {
        assert!(one(&[("1", "a")], &[], &[]).is_empty());
    }

    #[test]
    fn updated_in_source_removed_from_fork_stays_removed() {
        assert_eq!(one(&[("1", "a")], &[("1", "b")], &[]), [(SyncKind::StaysRemoved, SyncChoice::Keep)]);
    }

    #[test]
    fn updated_in_both_is_a_conflict() {
        assert_eq!(one(&[("1", "a")], &[("1", "b")], &[("1", "c")]), [(SyncKind::Conflict, SyncChoice::Keep)]);
    }

    #[test]
    fn updated_in_both_to_the_same_files_gives_nothing() {
        assert!(one(&[("1", "a")], &[("1", "b")], &[("1", "b")]).is_empty());
    }

    #[test]
    fn unchanged_in_source_gives_nothing_whatever_the_fork_did() {
        for fork in [&[("1", "a")][..], &[("1", "c")], &[]] {
            assert!(one(&[("1", "a")], &[("1", "a")], fork).is_empty());
        }
    }

    #[test]
    fn added_in_both_with_the_same_hash_gives_nothing() {
        assert!(one(&[], &[("1", "a")], &[("1", "a")]).is_empty());
    }

    #[test]
    fn added_in_both_with_another_hash_is_a_conflict() {
        assert_eq!(one(&[], &[("1", "a")], &[("1", "c")]), [(SyncKind::Conflict, SyncChoice::Keep)]);
    }

    #[test]
    fn added_only_in_fork_is_left_alone() {
        assert!(one(&[], &[], &[("1", "a")]).is_empty());
    }

    #[test]
    fn rows_are_sorted_by_mod_id_and_named_from_the_source() {
        let mut source = map(&[("1", "b"), ("3", "a")]);
        source.get_mut("1").unwrap().name = "Renamed".into();
        let plan = plan_sync(&map(&[("1", "a"), ("2", "a")]), &source, &map(&[("1", "a"), ("2", "a")]));
        let rows: Vec<_> = plan.iter().map(|i| (i.mod_id.as_str(), i.name.as_str(), i.kind)).collect();
        assert_eq!(rows, [("1", "Renamed", SyncKind::TakeSource), ("2", "Mod 2", SyncKind::OfferRemove), ("3", "Mod 3", SyncKind::Add)]);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ron-test-{}-{}", name, uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put_mod(pack_dir: &Path, id: &str, version: &str, pak: &[u8]) {
        let dir = pack_dir.join(id);
        fs::create_dir_all(&dir).unwrap();
        // Replaced, never written over, as installs do, since a fork shares the file with its source
        let _ = fs::remove_file(dir.join("a.pak"));
        fs::write(dir.join("a.pak"), pak).unwrap();
        fs::write(dir.join("metadata.json"), format!(r#"{{"name":"Mod {}","version":"{}"}}"#, id, version)).unwrap();
    }

    fn no_server(_: &str) -> Conn {
        panic!("a local source never reaches a server")
    }

    fn never(_: &str) -> bool {
        false
    }

    // Src v1 has mods 1, 2 and 3. The fork takes it, then Src becomes v2: 1 updated, 2 updated, 3 removed, 4 added.
    // The fork changes 2 too and turns 1 on.
    fn forked() -> (PathBuf, PathBuf) {
        let mods = scratch("forksync");
        let src = mods.join("Src");
        for id in ["1", "2", "3"] {
            put_mod(&src, id, "1", format!("{}-v1", id).as_bytes());
        }
        let man = PackManifest { pack_id: "Src".into(), name: "Src".into(), version: Some("1".into()), mod_ids: vec!["1".into(), "2".into(), "3".into()], ..Default::default() };
        packs::write_manifest(&src, &man).unwrap();
        vfs::fork_pack_dir(&mods, "Src", "Mine").unwrap();

        put_mod(&src, "1", "2", b"1-v2");
        put_mod(&src, "2", "2", b"2-v2");
        fs::remove_dir_all(src.join("3")).unwrap();
        put_mod(&src, "4", "1", b"4-v1");
        let man = PackManifest { version: Some("2".into()), mod_ids: vec!["1".into(), "2".into(), "4".into()], ..man };
        packs::write_manifest(&src, &man).unwrap();

        let fork = mods.join("Mine");
        put_mod(&fork, "2", "1b", b"2-mine");
        vfs::set_enabled_flag(&fork.join("1"), true);
        (mods, fork)
    }

    fn sync(mods: &Path, choices: &[(&str, SyncChoice)]) -> SyncSummary {
        let choices: Vec<(String, SyncChoice)> = choices.iter().map(|(id, c)| (id.to_string(), *c)).collect();
        sync_fork_dir(mods, &mods.join(".no-game-path"), "Mine", &choices, &never, &no_server, &mut |_| {}).unwrap()
    }

    fn rows(mods: &Path) -> Vec<(String, SyncKind)> {
        preview_in(mods, "Mine", &no_server).unwrap().items.into_iter().map(|i| (i.mod_id, i.kind)).collect()
    }

    fn row(id: &str, kind: SyncKind) -> (String, SyncKind) {
        (id.to_string(), kind)
    }

    // Gives a mod a voice line placed in the game, the same file for every mod
    fn put_voice(dir: &Path, name: &str) {
        fs::create_dir_all(dir.join("VO")).unwrap();
        fs::write(dir.join("VO/line.ogg"), name).unwrap();
        let meta = serde_json::json!({"name": name, "deploy": [{"from": "VO", "to": "ReadyOrNot/Content/VO_MOD/SWATJudge"}]});
        fs::write(dir.join("metadata.json"), meta.to_string()).unwrap();
    }

    #[test]
    fn preview_flags_a_source_mod_that_clashes_with_one_of_yours() {
        let (mods, fork) = forked();
        put_voice(&mods.join("Src/4"), "Mod 4");
        put_mod(&fork, "9", "1", b"mine-only");
        put_voice(&fork.join("9"), "Accent");
        let mut man = packs::read_manifest(&fork).unwrap();
        man.mod_ids.push("9".into());
        packs::write_manifest(&fork, &man).unwrap();

        let p = preview_in(&mods, "Mine", &no_server).unwrap();
        let flagged: Vec<_> = p.items.iter().filter(|i| !i.clashes.is_empty()).map(|i| (i.mod_id.as_str(), i.clashes.clone())).collect();
        assert_eq!(flagged, [("4", vec![crate::loose::Clash { name: "Accent".into(), files: 1 }])]);
    }

    #[test]
    fn preview_lists_the_rows_and_compares_conflicts() {
        let (mods, fork) = forked();
        put_mod(&fork, "9", "1", b"mine-only");
        let mut man = packs::read_manifest(&fork).unwrap();
        man.mod_ids.push("9".into());
        packs::write_manifest(&fork, &man).unwrap();

        let p = preview_in(&mods, "Mine", &no_server).unwrap();
        assert_eq!((p.source_name.as_str(), p.source_version.as_deref(), p.forked_version.as_deref()), ("Src", Some("2"), Some("1")));
        assert!(!p.updates_source);
        let got: Vec<_> = p.items.iter().map(|i| (i.mod_id.clone(), i.kind)).collect();
        assert_eq!(got, [row("1", SyncKind::TakeSource), row("2", SyncKind::Conflict), row("3", SyncKind::OfferRemove), row("4", SyncKind::Add)]);
        assert_eq!(p.left_alone.iter().map(|l| (l.mod_id.as_str(), l.kind)).collect::<Vec<_>>(), [("9", LeftKind::Yours)]);
        let c = &p.compare["2"];
        assert_eq!((c.fork.version.as_deref(), c.source.version.as_deref()), (Some("1b"), Some("2")));
    }

    #[test]
    fn sync_applies_automatic_rows_and_keeps_the_rest() {
        let (mods, fork) = forked();
        let summary = sync(&mods, &[]);
        assert_eq!(summary.applied, 2);
        assert_eq!(fs::read(fork.join("1/a.pak")).unwrap(), b"1-v2");
        assert_eq!(fs::read(fork.join("4/a.pak")).unwrap(), b"4-v1");
        assert_eq!(fs::read(fork.join("2/a.pak")).unwrap(), b"2-mine");
        assert!(fork.join("3/a.pak").is_file());
        assert!(vfs::flag_enabled(&fork.join("1")));
        assert!(!vfs::flag_enabled(&fork.join("4")));
        assert_eq!(packs::read_manifest(&fork).unwrap().mod_ids, ["1", "2", "3", "4"]);
        // The source still has its own files and flags
        assert_eq!(fs::read(mods.join("Src/1/a.pak")).unwrap(), b"1-v2");
        assert!(!vfs::flag_enabled(&mods.join("Src/1")));

        let log = packs::read_changelog(&fork);
        assert_eq!(log.entries[0].notes, "Synced from Src v2");
        let base = log.base.unwrap();
        assert_eq!(base.version.as_deref(), Some("2"));
        assert_eq!(base.mods.keys().collect::<Vec<_>>(), ["1", "2", "3", "4"]);
        // Undecided rows show again
        assert_eq!(rows(&mods), [row("2", SyncKind::Conflict), row("3", SyncKind::OfferRemove)]);
        assert!(!mods.read_dir().unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".fork-")));
    }

    #[test]
    fn decided_rows_settle_and_a_taken_removal_deletes_the_mod() {
        let (mods, fork) = forked();
        let summary = sync(&mods, &[("2", SyncChoice::Keep), ("3", SyncChoice::Take)]);
        assert_eq!(summary.applied, 3);
        assert_eq!(summary.removed_keys, ["Mine/3"]);
        assert!(!fork.join("3").exists());
        assert_eq!(fs::read(fork.join("2/a.pak")).unwrap(), b"2-mine");
        assert_eq!(packs::read_manifest(&fork).unwrap().mod_ids, ["1", "2", "4"]);
        assert!(rows(&mods).is_empty());
    }

    #[test]
    fn taking_the_source_in_a_conflict_keeps_the_mods_flag() {
        let (mods, fork) = forked();
        vfs::set_enabled_flag(&fork.join("2"), true);
        sync(&mods, &[("2", SyncChoice::Take)]);
        assert_eq!(fs::read(fork.join("2/a.pak")).unwrap(), b"2-v2");
        assert!(vfs::flag_enabled(&fork.join("2")));
        assert_eq!(rows(&mods), [row("3", SyncKind::OfferRemove)]);
    }

    #[test]
    fn a_skipped_automatic_row_shows_again() {
        let (mods, fork) = forked();
        let summary = sync(&mods, &[("1", SyncChoice::Keep), ("2", SyncChoice::Keep), ("3", SyncChoice::Keep)]);
        assert_eq!(summary.applied, 1);
        assert_eq!(fs::read(fork.join("1/a.pak")).unwrap(), b"1-v1");
        assert_eq!(rows(&mods), [row("1", SyncKind::TakeSource)]);
    }

    #[test]
    fn decisions_alone_write_only_the_base() {
        let (mods, fork) = forked();
        let summary = sync(&mods, &[("1", SyncChoice::Keep), ("2", SyncChoice::Keep), ("3", SyncChoice::Keep), ("4", SyncChoice::Keep)]);
        assert_eq!(summary.applied, 0);
        assert!(packs::read_changelog(&fork).entries.is_empty());
        assert_eq!(packs::read_manifest(&fork).unwrap().mod_ids, ["1", "2", "3"]);
        assert_eq!(rows(&mods), [row("1", SyncKind::TakeSource), row("4", SyncKind::Add)]);
    }

    #[test]
    fn sync_marks_a_published_fork_dirty() {
        let (mods, fork) = forked();
        let mut man = packs::read_manifest(&fork).unwrap();
        man.published = Some(packs::Published { server: Some("https://packs.test".into()), dirty: false });
        packs::write_manifest(&fork, &man).unwrap();
        sync(&mods, &[]);
        let man = packs::read_manifest(&fork).unwrap();
        assert!(man.published.unwrap().dirty);
        assert_eq!(man.upstream.unwrap().pack_id, "Src");
    }

    #[test]
    fn status_counts_changes_and_the_ones_that_need_you() {
        let (mods, _) = forked();
        assert_eq!(status_in(&mods, &no_server), [ForkStatus { pack_id: "Mine".into(), source_version: Some("2".into()), changes: 4, needs_you: 2 }]);
    }

    #[test]
    fn a_deleted_local_source_says_so() {
        let (mods, _) = forked();
        fs::remove_dir_all(mods.join("Src")).unwrap();
        assert!(preview_in(&mods, "Mine", &no_server).unwrap_err().starts_with(SOURCE_DELETED));
        assert!(status_in(&mods, &no_server).is_empty());
        unlink_source_in(&mods, "Mine").unwrap();
        assert!(packs::read_manifest(&mods.join("Mine")).unwrap().upstream.is_none());
    }

    #[test]
    fn an_old_fork_links_to_its_source_and_keeps_its_base() {
        let (mods, fork) = forked();
        let mut man = packs::read_manifest(&fork).unwrap();
        man.upstream = None;
        packs::write_manifest(&fork, &man).unwrap();
        let base = packs::read_changelog(&fork).base;
        assert!(preview_in(&mods, "Mine", &no_server).is_err());
        assert_eq!(origin_in(&mods, "Mine").unwrap(), Some(ForkOrigin { name: "Src".into(), version: Some("1".into()) }));
        assert_eq!(origin_in(&mods, "Src").unwrap(), None);

        let linked = link_source_in(&mods, "Mine", "Src").unwrap();
        assert_eq!(linked.upstream, Some(Upstream { pack_id: "Src".into(), source: None, version: Some("1".into()) }));
        assert_eq!(packs::read_changelog(&fork).base, base);
        assert_eq!(rows(&mods).len(), 4);
        assert!(link_source_in(&mods, "Mine", "Mine").is_err());
    }

    fn sample() -> (BTreeMap<String, ModState>, BTreeMap<String, ModState>, Vec<SyncItem>) {
        let base = map(&[("1", "a"), ("2", "a"), ("4", "a"), ("5", "a"), ("6", "a")]);
        let source = map(&[("1", "b"), ("3", "a"), ("4", "b"), ("5", "b"), ("6", "a"), ("7", "a")]);
        let fork = map(&[("1", "a"), ("2", "a"), ("5", "c"), ("6", "c"), ("7", "a"), ("8", "a")]);
        let plan = plan_sync(&base, &source, &fork);
        let kinds: Vec<_> = plan.iter().map(|i| (i.mod_id.as_str(), i.kind)).collect();
        assert_eq!(kinds, [("1", SyncKind::TakeSource), ("2", SyncKind::OfferRemove), ("3", SyncKind::Add), ("4", SyncKind::StaysRemoved), ("5", SyncKind::Conflict)]);
        (base, source, plan)
    }

    #[test]
    fn next_base_is_the_source_when_every_row_is_settled() {
        let (base, source, plan) = sample();
        let settled: Vec<String> = ["1", "2", "3", "5"].map(String::from).to_vec();
        assert_eq!(next_base(&base, &source, &plan, &settled), source);
    }

    #[test]
    fn next_base_keeps_unsettled_rows_as_they_were() {
        let (base, source, plan) = sample();
        let next = next_base(&base, &source, &plan, &[]);
        let hashes: Vec<_> = next.iter().map(|(id, m)| (id.as_str(), m.hash.as_str())).collect();
        assert_eq!(hashes, [("1", "a"), ("2", "a"), ("4", "b"), ("5", "a"), ("6", "a"), ("7", "a")]);
        assert!(plan_sync(&next, &source, &map(&[("1", "a"), ("2", "a")])).iter().any(|i| i.mod_id == "3" && i.kind == SyncKind::Add));
    }

    #[test]
    fn next_base_after_only_automatic_rows_shows_the_rest_again() {
        let (base, source, plan) = sample();
        let auto: Vec<String> = plan.iter().filter(|i| i.kind.is_automatic()).map(|i| i.mod_id.clone()).collect();
        let next = next_base(&base, &source, &plan, &auto);
        let fork = map(&[("1", "b"), ("2", "a"), ("3", "a"), ("5", "c"), ("6", "c"), ("7", "a"), ("8", "a")]);
        let again: Vec<_> = plan_sync(&next, &source, &fork).into_iter().map(|i| (i.mod_id, i.kind)).collect();
        assert_eq!(again, [("2".to_string(), SyncKind::OfferRemove), ("5".to_string(), SyncKind::Conflict)]);
    }
}
