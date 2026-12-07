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

/// Turns the mod's loose .wav files into .ogg next to them and removes the .wav.
/// A file that fails stays as it was and is named in the result.
pub(crate) fn convert_wavs(mod_dir: &Path) -> Vec<String> {
    let mut failed = Vec::new();
    for wav in loose_files(mod_dir) {
        if !wav.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")) {
            continue;
        }
        match wav_to_ogg(&wav, &wav.with_extension("ogg")) {
            Ok(()) => {
                let _ = fs::remove_file(&wav);
            }
            Err(e) => {
                eprintln!("[LOOSE] {}", e);
                failed.push(wav.strip_prefix(mod_dir).unwrap_or(&wav).to_string_lossy().to_string());
            }
        }
    }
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

        assert_eq!(convert_wavs(&m), ["SWATJudge/broken.wav"]);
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
