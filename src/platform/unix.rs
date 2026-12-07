//! What Linux and macOS share.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::PathBuf;
use std::process::Command;

/// Make `command` start confined: `shared` at descriptor `fd` and no other
/// inherited, its memory capped at `memory` bytes where the system allows,
/// `cpu_seconds` of CPU, no core dumps.
pub fn confine(
    command: &mut Command,
    shared: &File,
    fd: i32,
    memory: u64,
    cpu_seconds: u64,
) -> io::Result<()> {
    let shm = shared.as_raw_fd();
    let limit = move || -> io::Result<()> {
        let check =
            |result: libc::c_int| if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
        if shm == fd {
            // Already there, but marked to close on exec.
            check(unsafe { libc::fcntl(shm, libc::F_SETFD, 0) })?;
        } else {
            // A duplicate is not marked to close.
            check(unsafe { libc::dup2(shm, fd) })?;
        }
        super::limit_memory(memory)?;
        for (resource, value) in [(libc::RLIMIT_CPU, cpu_seconds), (libc::RLIMIT_CORE, 0)] {
            let limit = libc::rlimit { rlim_cur: value, rlim_max: value };
            check(unsafe { libc::setrlimit(resource, &limit) })?;
        }
        Ok(())
    };
    // SAFETY: between fork and exec only dup2, fcntl and setrlimit run,
    // which are async-signal-safe, and nothing is allocated.
    unsafe { std::os::unix::process::CommandExt::pre_exec(command, limit) };
    Ok(())
}

/// Where bash may be, in the order to try: on harmonium's own `PATH`, then
/// in the places the system knows of besides.
pub fn bash_candidates() -> Vec<String> {
    let on_path = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_default();
    on_path
        .into_iter()
        .chain(super::BASH_DIRS.iter().map(PathBuf::from))
        .map(|dir| dir.join("bash"))
        .filter(|candidate| candidate.is_file())
        .map(|candidate| candidate.to_string_lossy().into_owned())
        .collect()
}

/// `path` through any symlink on the way, as git reports it. macOS's
/// temporary directory is one.
pub fn real_path(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}
