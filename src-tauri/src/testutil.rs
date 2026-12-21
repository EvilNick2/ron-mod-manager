//! Folders for tests. A test run keeps its folders under one root, and the next run removes roots older
//! than an hour, since the test harness has no point at the end of a run to remove them.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

const ROOT: &str = "ron-mod-manager-tests";
const KEEP: Duration = Duration::from_secs(60 * 60);
// Names the test folders had before they shared one root
const OLD_PREFIXES: [&str; 4] = ["ron-test-", "ron-config-", "ron-usage-", "rmm-steam-"];

/// An empty folder that is this test's alone
pub fn scratch(name: &str) -> PathBuf {
    let dir = run_root().join(format!("{}-{}", name, uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_root() -> &'static Path {
    static RUN: OnceLock<PathBuf> = OnceLock::new();
    RUN.get_or_init(|| {
        let tmp = std::env::temp_dir();
        let root = tmp.join(ROOT);
        remove_old(&root, |_| true);
        remove_old(&tmp, |name| OLD_PREFIXES.iter().any(|p| name.starts_with(p)));
        root.join(format!("run-{}", uuid::Uuid::new_v4()))
    })
}

// Another run going at the same time only has folders newer than an hour, so they stay
fn remove_old(dir: &Path, wanted: impl Fn(&str) -> bool) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > KEEP));
        if old && entry.file_type().is_ok_and(|t| t.is_dir()) && wanted(&entry.file_name().to_string_lossy()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_old_folders_with_a_test_name_are_removed() {
        let dir = scratch("cleanup");
        let hour_ago = SystemTime::now() - KEEP - Duration::from_secs(60);
        for name in ["ron-test-old", "ron-test-new", "someone-else-old"] {
            fs::create_dir(dir.join(name)).unwrap();
        }
        for name in ["ron-test-old", "someone-else-old"] {
            let mut options = fs::OpenOptions::new();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // FILE_WRITE_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS
                options.access_mode(0x100).custom_flags(0x0200_0000);
            }
            options.open(dir.join(name)).unwrap().set_modified(hour_ago).unwrap();
        }
        remove_old(&dir, |name| name.starts_with("ron-test-"));
        let mut left: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["ron-test-new", "someone-else-old"]);
    }
}
