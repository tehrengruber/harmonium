//! Reading the files a tool's arguments name, here in the agent's sandbox,
//! so the app is sent their contents and never opens a path itself; see
//! [`FileArg`] for why. Reading and writing the files the user edits, for
//! the same reason.

use crate::protocol::{FileArg, FileOp, FileOutcome, MAX_FILE_BYTES};
use base64::Engine as _;
use serde_json::{Map, Value};
use std::io::{Read as _, Write as _};
use std::path::Path;

/// Replace each of `names` in `arguments` — a path, as a string — with the
/// [`FileArg`] of the file it names. Relative paths are taken from
/// `workdir`. Any file this process can read is read: it runs with the
/// agent's own access, so that is what the agent could read anyway. `Err`
/// says why not, for the agent.
pub fn attach(
    arguments: &mut Map<String, Value>,
    names: &[String],
    workdir: &Path,
) -> Result<(), String> {
    for name in names {
        let Some(value) = arguments.get(name) else {
            continue;
        };
        let path = value
            .as_str()
            .ok_or_else(|| format!("`{name}` must be a path, as a string"))?;
        let file = read(path, workdir)?;
        arguments.insert(
            name.clone(),
            serde_json::to_value(file).expect("serializes"),
        );
    }
    Ok(())
}

/// Do what the app asks with a file. Any file this process can read or
/// write: it runs with the agent's own access, so that is what the agent
/// could do anyway.
pub fn serve(op: FileOp) -> FileOutcome {
    let result = match op {
        FileOp::Read { path } => absolute(&path)
            .and_then(|path| read(path, Path::new("/")))
            .map(|file| FileOutcome::Read { file }),
        FileOp::Write {
            path,
            content,
            expect,
        } => absolute(&path).and_then(|path| write(path, &content, expect.as_deref())),
    };
    result.unwrap_or_else(|error| FileOutcome::Failed { error })
}

/// The app sends back the paths [`read`] gave it, which are absolute.
fn absolute(path: &str) -> Result<&str, String> {
    if Path::new(path).is_absolute() {
        Ok(path)
    } else {
        Err(format!("{path} is not an absolute path"))
    }
}

fn decode(content: &str) -> Result<Vec<u8>, String> {
    if content.len() as u64 > MAX_FILE_BYTES.div_ceil(3) * 4 {
        return Err(format!("larger than {} MiB", MAX_FILE_BYTES / 1024 / 1024));
    }
    base64::engine::general_purpose::STANDARD
        .decode(content)
        .map_err(|error| format!("the content is not base64: {error}"))
}

/// Replace the file at `path` with `content`, if it holds `expect` (or,
/// for `None`, if there is none). Through a file beside it renamed over
/// it, so that nobody reading the file sees half of it; a symlink is
/// followed, and stays.
fn write(path: &str, content: &str, expect: Option<&str>) -> Result<FileOutcome, String> {
    let bytes = decode(content).map_err(|error| format!("cannot write {path}: {error}"))?;
    let current = match std::fs::symlink_metadata(path) {
        Ok(_) => Some(read(path, Path::new("/"))?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("cannot open {path}: {error}")),
    };
    let unchanged = match (&current, expect) {
        (None, None) => true,
        (Some(current), Some(expect)) => {
            let expected = decode(expect).map_err(|error| format!("{path}: {error}"))?;
            decode(&current.content)? == expected
        }
        _ => false,
    };
    if !unchanged {
        return Ok(FileOutcome::Changed { file: current });
    }
    // Resolved, so a symlink is written through, not replaced.
    let target = match &current {
        Some(current) => std::path::PathBuf::from(&current.path),
        None => std::path::PathBuf::from(path),
    };
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(format!("cannot write {path}: not a file's path"));
    };
    let partial = dir.join(format!(
        ".{}.harmonium-{}.partial",
        name.to_string_lossy(),
        std::process::id()
    ));
    let cannot = |error: std::io::Error| format!("cannot write {path}: {error}");
    // Left behind by a process of the same id that ended halfway.
    let _ = std::fs::remove_file(&partial);
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)?;
        if current.is_some() {
            let permissions = std::fs::metadata(&target)?.permissions();
            file.set_permissions(permissions)?;
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&partial, &target)
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&partial);
        return Err(cannot(error));
    }
    Ok(FileOutcome::Written)
}

/// The files the app has open for the user, each with what it last looked
/// like on disk, to tell it when one changes.
#[derive(Default)]
pub struct Watched {
    files: std::collections::HashMap<String, Option<Stamp>>,
}

/// What a file looks like from outside: enough to tell it was written.
/// `None` for no file.
type Stamp = (std::time::SystemTime, u64, u64);

fn stamp(path: &str) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len(), meta.ino()))
}

impl Watched {
    /// Watch `paths` from now on, and no others. A file watched already
    /// keeps what it looked like, so a change in between is still told.
    pub fn set(&mut self, paths: Vec<String>) {
        let mut files = std::collections::HashMap::new();
        for path in paths {
            let seen = self.files.remove(&path).unwrap_or_else(|| stamp(&path));
            files.insert(path, seen);
        }
        self.files = files;
    }

    /// The files that changed since this was last asked.
    pub fn changed(&mut self) -> Vec<String> {
        let mut changed = Vec::new();
        for (path, seen) in &mut self.files {
            let now = stamp(path);
            if now != *seen {
                *seen = now;
                changed.push(path.clone());
            }
        }
        changed
    }
}

fn read(path: &str, workdir: &Path) -> Result<FileArg, String> {
    let target = workdir
        .join(path)
        .canonicalize()
        .map_err(|error| format!("cannot open {path}: {error}"))?;
    let shown = target
        .to_str()
        .ok_or_else(|| format!("{path}: only UTF-8 paths are supported"))?
        .to_string();
    // Checked before opening: opening a FIFO would wait for a writer.
    let meta =
        std::fs::metadata(&target).map_err(|error| format!("cannot open {path}: {error}"))?;
    if !meta.is_file() {
        return Err(format!("{path} is not a regular file"));
    }
    let too_large = || format!("{path} is larger than {} MiB", MAX_FILE_BYTES / 1024 / 1024);
    if meta.len() > MAX_FILE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&target)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("cannot read {path}: {error}"))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large());
    }
    Ok(FileArg {
        path: shown,
        content: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Dir(std::path::PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("hm-files-{}-{name}", std::process::id()));
            std::fs::create_dir_all(dir.join("work/sub")).unwrap();
            std::fs::write(dir.join("work/sub/a.png"), b"pixels").unwrap();
            std::fs::write(dir.join("outside.png"), b"secret").unwrap();
            Dir(dir)
        }
        fn work(&self) -> std::path::PathBuf {
            self.0.join("work")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn attach_one(path: &str, workdir: &Path) -> Result<Value, String> {
        let mut arguments = json!({ "path": path, "other": 1 })
            .as_object()
            .unwrap()
            .clone();
        attach(&mut arguments, &["path".into()], workdir)?;
        assert_eq!(arguments["other"], 1, "another argument was touched");
        Ok(arguments["path"].clone())
    }

    #[test]
    fn a_file_is_sent_by_its_resolved_path_and_encoded() {
        let dir = Dir::new("resolved");
        let work = dir.work();
        let absolute = work.join("sub/a.png").canonicalize().unwrap();
        let expected = json!({ "path": absolute.to_str().unwrap(), "content": "cGl4ZWxz" });
        for path in [
            "sub/a.png",
            "./sub/../sub/a.png",
            absolute.to_str().unwrap(),
        ] {
            assert_eq!(attach_one(path, &work).unwrap(), expected, "{path}");
        }
        // Outside the working directory too, through `..` or a symlink.
        std::os::unix::fs::symlink(dir.0.join("outside.png"), work.join("link.png")).unwrap();
        let outside = dir.0.join("outside.png").canonicalize().unwrap();
        for path in ["../outside.png", "link.png"] {
            let sent = attach_one(path, &work).unwrap();
            assert_eq!(sent["path"], outside.to_str().unwrap(), "{path}");
            assert_eq!(sent["content"], "c2VjcmV0", "{path}");
        }
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn write_op(path: &Path, content: &[u8], expect: Option<&[u8]>) -> FileOutcome {
        serve(FileOp::Write {
            path: path.to_str().unwrap().into(),
            content: b64(content),
            expect: expect.map(b64),
        })
    }

    /// A write goes through only over what the user started from, so an
    /// agent's edit in between is never lost unseen.
    #[test]
    fn a_file_is_written_only_if_it_holds_what_was_expected() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Dir::new("write");
        let file = dir.work().join("sub/a.png").canonicalize().unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(
            write_op(&file, b"mine", Some(b"pixels")),
            FileOutcome::Written
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640, "the permissions were kept");
        let changed = write_op(&file, b"again", Some(b"pixels"));
        let FileOutcome::Changed { file: Some(now) } = changed else {
            panic!("overwritten: {changed:?}");
        };
        assert_eq!(now.content, b64(b"mine"), "answered with what it holds");
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
        assert_eq!(
            write_op(&file, b"x", None),
            FileOutcome::Changed { file: Some(now) },
            "expected none, and there is one"
        );
        let new = dir.work().canonicalize().unwrap().join("new.md");
        assert_eq!(
            write_op(&new, b"x", Some(b"y")),
            FileOutcome::Changed { file: None }
        );
        assert!(!new.exists());
        assert_eq!(write_op(&new, b"x", None), FileOutcome::Written);
        assert_eq!(std::fs::read(&new).unwrap(), b"x");
        let left: Vec<_> = std::fs::read_dir(dir.work())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains("partial"))
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
    }

    #[test]
    fn a_symlink_is_written_through() {
        let dir = Dir::new("link");
        let work = dir.work().canonicalize().unwrap();
        std::os::unix::fs::symlink(work.join("sub/a.png"), work.join("link.png")).unwrap();
        let link = work.join("link.png");
        assert_eq!(
            write_op(&link, b"mine", Some(b"pixels")),
            FileOutcome::Written
        );
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read(work.join("sub/a.png")).unwrap(), b"mine");
    }

    #[test]
    fn a_read_or_write_needs_an_absolute_path() {
        let dir = Dir::new("ops");
        let file = dir.work().join("sub/a.png");
        let read = serve(FileOp::Read {
            path: file.to_str().unwrap().into(),
        });
        assert!(matches!(read, FileOutcome::Read { file } if file.content == b64(b"pixels")));
        let relative = serve(FileOp::Read {
            path: "sub/a.png".into(),
        });
        assert!(matches!(relative, FileOutcome::Failed { error } if error.contains("absolute")));
        let broken = serve(FileOp::Write {
            path: file.to_str().unwrap().into(),
            content: "not base64!".into(),
            expect: None,
        });
        assert!(matches!(broken, FileOutcome::Failed { error } if error.contains("base64")));
    }

    /// A change is told once, whatever made it, and so is a file coming or
    /// going; a file no longer watched is not.
    #[test]
    fn a_watched_file_that_changes_is_told() {
        let dir = Dir::new("watch");
        let file = dir.work().join("sub/a.png");
        let path = file.to_str().unwrap().to_string();
        let mut watched = Watched::default();
        watched.set(vec![path.clone()]);
        assert!(watched.changed().is_empty(), "told without a change");
        std::fs::write(&file, b"longer pixels").unwrap();
        assert_eq!(watched.changed(), std::slice::from_ref(&path));
        assert!(watched.changed().is_empty(), "told twice");
        // Kept across a new list, so a change in between is told.
        std::fs::remove_file(&file).unwrap();
        watched.set(vec![path.clone()]);
        assert_eq!(watched.changed(), std::slice::from_ref(&path));
        watched.set(Vec::new());
        std::fs::write(&file, b"back").unwrap();
        assert!(watched.changed().is_empty(), "told for a file not watched");
    }

    #[test]
    fn only_regular_files_are_read() {
        let dir = Dir::new("kinds");
        assert!(attach_one("sub", &dir.work())
            .unwrap_err()
            .contains("not a regular file"));
        assert!(attach_one("missing.png", &dir.work())
            .unwrap_err()
            .contains("cannot open"));
        let mut arguments = json!({ "path": 3 }).as_object().unwrap().clone();
        assert!(attach(&mut arguments, &["path".into()], &dir.work()).is_err());
    }
}
