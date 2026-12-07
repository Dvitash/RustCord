//! RustCord's two folders: config (settings, saved accounts, the log) and
//! cache (account snapshots, pictures, sounds). Nothing else asks the system
//! where they are.
//!
//! Unit tests get neither: whatever a test reaches that would read or write
//! one finds none, so `cargo test` never touches the files of the RustCord in
//! use. (A test that needs a folder passes a temporary one.)

use std::path::PathBuf;

fn project() -> Option<directories::ProjectDirs> {
    if cfg!(test) {
        return None;
    }
    directories::ProjectDirs::from("dev", "RustCord", "RustCord")
}

/// `%APPDATA%\RustCord\RustCord\config` on Windows, `~/.config/rustcord` on
/// Linux, `~/Library/Application Support/dev.RustCord.RustCord` on macOS.
pub fn config_dir() -> Option<PathBuf> {
    project().map(|d| d.config_dir().to_path_buf())
}

/// `%LOCALAPPDATA%\RustCord\RustCord\cache` on Windows, `~/.cache/rustcord`
/// on Linux, `~/Library/Caches/dev.RustCord.RustCord` on macOS.
pub fn cache_dir() -> Option<PathBuf> {
    project().map(|d| d.cache_dir().to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// No folder for tests, and no other way to find the real ones: a module
    /// that asked `directories` itself would hand a test the user's files.
    #[test]
    fn tests_never_reach_the_real_folders() {
        assert_eq!((super::config_dir(), super::cache_dir()), (None, None));
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let this = src.join("paths.rs");
        let mut dirs = vec![src];
        let mut asking: Vec<PathBuf> = Vec::new();
        while let Some(dir) = dirs.pop() {
            for path in std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()) {
                if path.is_dir() {
                    dirs.push(path);
                } else if path != this && path.extension().is_some_and(|x| x == "rs") && std::fs::read_to_string(&path).unwrap().contains("ProjectDirs") {
                    asking.push(path);
                }
            }
        }
        assert!(asking.is_empty(), "these find RustCord's folders without crate::paths: {asking:?}");
    }
}
