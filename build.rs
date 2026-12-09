//! What the About page in the settings says about this build: the commit it
//! was built from, and the third-party notices to embed.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    println!("cargo::rerun-if-changed=build.rs");
    commit(&root);
    third_party_licenses(&root, &out);
}

/// The commit, its date, and whether the tree differed from it. Whether it
/// did changes with any edit, so this reruns whenever what is compiled in
/// does, as well as when HEAD moves or something is staged or committed.
fn commit(root: &Path) {
    for path in ["src", "assets", "Cargo.toml", "Cargo.lock", "LICENSE"] {
        println!("cargo::rerun-if-changed={path}");
    }
    let git = |args: &[&str]| -> Option<String> {
        // Without optional locks, status leaves the index alone: refreshing
        // it would change a file watched below and rerun this every build.
        let output = Command::new("git")
            .arg("--no-optional-locks")
            .args(args)
            .current_dir(root)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    for file in ["HEAD", "index", "packed-refs"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file]) {
            println!("cargo::rerun-if-changed={}", root.join(path).display());
        }
    }
    if let Some(head) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(path) = git(&["rev-parse", "--git-path", &head]) {
            println!("cargo::rerun-if-changed={}", root.join(path).display());
        }
    }
    // A build from a tarball has no repository: the page says so.
    let hash = git(&["rev-parse", "HEAD"]).unwrap_or_default();
    let date = git(&["show", "-s", "--format=%cs", "HEAD"]).unwrap_or_default();
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty());
    println!("cargo::rustc-env=HARMONIUM_COMMIT={hash}");
    println!("cargo::rustc-env=HARMONIUM_COMMIT_DATE={date}");
    println!("cargo::rustc-env=HARMONIUM_DIRTY={dirty}");
    println!(
        "cargo::rustc-env=HARMONIUM_PROFILE={}",
        std::env::var("PROFILE").unwrap_or_default()
    );
    println!(
        "cargo::rustc-env=HARMONIUM_TARGET={}",
        std::env::var("TARGET").unwrap_or_default()
    );
}

/// `packaging/third-party-licenses.sh`'s output, or the file
/// HARMONIUM_THIRD_PARTY_LICENSES names; empty when there is none, which a
/// development build usually is.
fn third_party_licenses(root: &Path, out: &Path) {
    println!("cargo::rerun-if-env-changed=HARMONIUM_THIRD_PARTY_LICENSES");
    let source = match std::env::var_os("HARMONIUM_THIRD_PARTY_LICENSES") {
        Some(path) => {
            let path = PathBuf::from(path);
            println!("cargo::rerun-if-changed={}", path.display());
            // Named on purpose, so a missing file is a mistake to stop at.
            assert!(
                path.is_file(),
                "HARMONIUM_THIRD_PARTY_LICENSES: no file {}",
                path.display()
            );
            Some(path)
        }
        None => {
            // The directory, not the file: a path that does not exist reads
            // as changed on every build, and the directory notices it appear.
            println!("cargo::rerun-if-changed=packaging");
            Some(root.join("packaging/THIRD-PARTY-LICENSES")).filter(|path| path.is_file())
        }
    };
    let text = source
        .map(|path| std::fs::read_to_string(path).expect("reading the third-party licenses"))
        .unwrap_or_default();
    std::fs::write(out.join("third-party-licenses"), text).unwrap();
}
