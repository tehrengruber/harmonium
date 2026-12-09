//! Reading the files a tool's arguments name, here in the agent's sandbox,
//! so the app is sent their contents and never opens a path itself; see
//! [`FileArg`] for why.

use crate::protocol::{FileArg, MAX_FILE_BYTES};
use base64::Engine as _;
use serde_json::{Map, Value};
use std::io::Read as _;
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
