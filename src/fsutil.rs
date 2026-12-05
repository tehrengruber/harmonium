//! Writing files so that a reader — or the next start, after a crash or a
//! power cut — sees either the whole old file or the whole new one.

use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

/// Write `contents` to `path` by way of a temporary file in the same directory,
/// created with `mode` when one is given — so a file meant for its owner
/// alone is never readable by anyone else, not even while it is written.
/// A reader then sees either the whole old file or the whole new one, and a
/// crash mid-write can't leave a half-written session behind — which, now that
/// an unparseable state file stops harmonium, would be a session that refuses
/// to start.
///
/// The data and the directory entry naming it are both flushed to the disk
/// before this returns, so the guarantee covers losing power and not just
/// losing the process. Without the flushes the rename can reach the platter
/// ahead of the bytes it renames, and the file comes back after a power cut
/// present, correctly named, and full of zeroes.
pub fn write_atomic(path: &Path, contents: &[u8], mode: Option<u32>) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    // The pid keeps two harmoniums from writing one temporary file.
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(name);
    let written = (|| {
        let mut options = std::fs::File::options();
        options.write(true).create(true).truncate(true);
        if let Some(mode) = mode {
            options.mode(mode);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(contents)
            .with_context(|| format!("writing {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("flushing {}", tmp.display()))?;
        drop(file);
        std::fs::rename(&tmp, path)
            .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
        // Flushing the directory is what makes the rename itself durable. Not
        // every filesystem lets a directory be opened for it; one that refuses
        // has no rename of its own left in flight, so this isn't an error.
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The temporary file a save goes through is an implementation detail of
    /// the atomic replace, not something the data directory should collect —
    /// and one left behind would be read back as a stray terminal scrollback.
    #[test]
    fn an_atomic_write_leaves_no_temporary_file_behind() {
        let dir = std::env::temp_dir().join(format!("harmonium-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state.json");
        write_atomic(&file, b"first", None).unwrap();
        write_atomic(&file, b"second", None).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "second");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("state.json")]);
    }

    #[test]
    fn a_private_file_is_written_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("harmonium-private-{}", std::process::id()));
        let file = dir.join("token.json");
        write_atomic(&file, b"secret", Some(0o600)).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
        let _ = std::fs::remove_dir_all(dir);
    }
}
