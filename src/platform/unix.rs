//! What Linux and macOS share.

use std::path::{Path, PathBuf};

/// Where harmonium keeps its data when `HARMONIUM_DATA_DIR` does not say:
/// the XDG data directory on Linux and on macOS alike. Not macOS's
/// `~/Library/Application Support`: worktrees live under it, and a path with
/// a space in it breaks the build scripts of many of the projects agents
/// work on.
pub fn default_data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        return Path::new(&xdg).join("harmonium");
    }
    if let Ok(home) = std::env::var("HOME") {
        return Path::new(&home).join(".local/share/harmonium");
    }
    PathBuf::from(".harmonium")
}
