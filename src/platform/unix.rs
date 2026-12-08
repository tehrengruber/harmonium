//! What Linux and macOS share.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::PathBuf;
use std::process::{ChildStdout, Command};
use std::time::Duration;

/// Make `command` start confined: `shared` at descriptor `fd` and no other
/// inherited, and the limits of [`limit`].
pub fn confine(
    command: &mut Command,
    shared: &File,
    fd: i32,
    memory: u64,
    cpu_seconds: u64,
) -> io::Result<()> {
    let shm = shared.as_raw_fd();
    let setup = move || -> io::Result<()> {
        if shm == fd {
            // Already there, but marked to close on exec.
            check(unsafe { libc::fcntl(shm, libc::F_SETFD, 0) })?;
        } else {
            // A duplicate is not marked to close.
            check(unsafe { libc::dup2(shm, fd) })?;
        }
        limits(memory, cpu_seconds)
    };
    // SAFETY: between fork and exec only dup2, fcntl and setrlimit run,
    // which are async-signal-safe, and nothing is allocated.
    unsafe { std::os::unix::process::CommandExt::pre_exec(command, setup) };
    Ok(())
}

/// Make `command` start with its memory capped at `memory` bytes where the
/// system allows, `cpu_seconds` of CPU, and no core dumps.
pub fn limit(command: &mut Command, memory: u64, cpu_seconds: u64) {
    // SAFETY: between fork and exec only setrlimit runs, which is
    // async-signal-safe, and nothing is allocated.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, move || limits(memory, cpu_seconds))
    };
}

/// Run between fork and exec.
fn limits(memory: u64, cpu_seconds: u64) -> io::Result<()> {
    super::limit_memory(memory)?;
    for (resource, value) in [(libc::RLIMIT_CPU, cpu_seconds), (libc::RLIMIT_CORE, 0)] {
        let limit = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        check(unsafe { libc::setrlimit(resource, &limit) })?;
    }
    Ok(())
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Wait until `output` has something to read or has closed, for at most
/// `timeout`; `TimedOut` past it.
pub fn wait_readable(output: &ChildStdout, timeout: Duration) -> io::Result<()> {
    let mut poll = libc::pollfd {
        fd: output.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
    loop {
        // SAFETY: one valid pollfd, for the duration of the call.
        match unsafe { libc::poll(&mut poll, 1, millis) } {
            0 => return Err(io::Error::from(io::ErrorKind::TimedOut)),
            ready if ready > 0 => return Ok(()),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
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
