//! macOS.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub use super::unix::*;

/// A dot directory in the home, as developer tools keep theirs. Not
/// `~/Library/Application Support`: agents' worktrees are under it, and the
/// space in that path breaks many projects' build scripts.
pub fn default_data_dir() -> PathBuf {
    match std::env::var("HOME") {
        Ok(home) => Path::new(&home).join(".harmonium"),
        Err(_) => PathBuf::from(".harmonium"),
    }
}

/// Homebrew's, on Apple silicon and on Intel. /bin/bash is 3.2, too old.
pub const BASH_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];
/// What to do when no bash is new enough.
pub const INSTALL_BASH: &str =
    "macOS ships bash 3.2; install a current one with `brew install bash`.";

/// The system font, by the name CoreText knows it under.
pub const DEFAULT_UI_FONT: &str = ".SystemUIFont";
/// The monospace font every macOS has, Terminal.app's own.
pub const DEFAULT_TERMINAL_FONT: &str = "Menlo";

/// The longest path a Unix socket can be bound to: `sun_path` is 104 bytes
/// here, terminator included.
pub const MAX_SOCKET_PATH: usize = 103;

/// Where process `pid` currently is, from `proc_pidinfo`.
///
/// The kernel goes on reporting a deleted directory's path as it was, so the
/// path is `stat`ed and must still name the vnode the process holds. Unlike
/// on Linux, a worktree on a hung network share can stall that.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: the buffer is as large as we say, and the kernel writes no more.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: filled in by the kernel, and zeroed before that.
    let info = unsafe { info.assume_init() };
    let held = info.pvi_cdir.vip_vi.vi_stat;
    // `vip_path` is one MAXPATHLEN-byte C string, declared as 32 rows of 32.
    let path = info.pvi_cdir.vip_path.as_flattened();
    // SAFETY: c_char and u8 have the same size and alignment.
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(path.as_ptr().cast(), path.len()) };
    let path = CStr::from_bytes_until_nul(bytes).ok()?;
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes()));
    let named = std::fs::metadata(&path).ok()?;
    (named.ino() == held.vst_ino && named.dev() as u32 == held.vst_dev).then_some(path)
}

/// Anonymous shared memory of `len` bytes, closed on exec. No `memfd_create`
/// here: a POSIX shared memory object is unlinked as soon as it is created,
/// which leaves the descriptor as the only way to it.
pub fn shared_memory(name: &CStr, len: u64) -> io::Result<File> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    // Names are at most 31 bytes (PSHMNAMLEN), slash included.
    let prefix: String = name.to_string_lossy().chars().take(12).collect();
    let unique = format!(
        "/{prefix}-{}-{}\0",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let unique = CStr::from_bytes_with_nul(unique.as_bytes()).map_err(io::Error::other)?;
    // SAFETY: a valid C string; the descriptor returned is ours.
    let fd = unsafe {
        libc::shm_open(
            unique.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just created, and owned by nothing else.
    let file = unsafe { File::from_raw_fd(fd) };
    // SAFETY: a valid C string.
    unsafe { libc::shm_unlink(unique.as_ptr()) };
    // SAFETY: a descriptor we own.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // A shared memory object's size can be set once, which this is.
    file.set_len(len)?;
    Ok(file)
}

/// Nothing: macOS refuses to lower `RLIMIT_AS`, `RLIMIT_DATA` and
/// `RLIMIT_RSS` alike (EINVAL), so `harmonium-pdf` counts its own heap.
pub(super) fn limit_memory(_bytes: u64) -> io::Result<()> {
    Ok(())
}

/// Take on the environment of the user's login shell: `PATH` in place of
/// ours, everything else only where we have nothing. An app started from the
/// Finder or the Dock has launchd's bare `PATH`, without Homebrew's `git`,
/// `claude` or `gh`. Skipped when started from a terminal (`TERM` is set).
///
/// Call first thing in `main`, before any thread is started.
pub fn inherit_login_environment() {
    if std::env::var_os("TERM").is_some() {
        return;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let Some(output) = login_environment(&shell) else {
        return;
    };
    for entry in output.split(|byte| *byte == 0) {
        let Some(split) = entry.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let (name, value) = (&entry[..split], &entry[split + 1..]);
        let name = std::ffi::OsStr::from_bytes(name);
        let value = std::ffi::OsStr::from_bytes(value);
        if name.is_empty()
            || ["PWD", "OLDPWD", "SHLVL", "_", "TERM"]
                .iter()
                .any(|n| name == *n)
        {
            continue;
        }
        if name == "PATH" || std::env::var_os(name).is_none() {
            // SAFETY: called before any other thread exists.
            unsafe { std::env::set_var(name, value) };
        }
    }
}

/// What `env -0` prints in `shell` run as an interactive login shell, the
/// one that reads all the profile files. A profile that hangs is given up on
/// after a few seconds.
fn login_environment(shell: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    const MARKER: &[u8] = b"\0harmonium-environment\0";
    let mut child = Command::new(shell)
        .args([
            "-l",
            "-i",
            "-c",
            "printf '\\0harmonium-environment\\0'; /usr/bin/env -0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.read_to_end(&mut output);
        let _ = done.send(output);
    });
    let output = result.recv_timeout(std::time::Duration::from_secs(5)).ok();
    if output.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let output = output?;
    // Whatever the profile printed itself comes before the marker.
    let start = output
        .windows(MARKER.len())
        .position(|window| window == MARKER)?
        + MARKER.len();
    Some(output[start..].to_vec())
}

/// Make `harmonium-mcp` in the app bundle read-only, as the packages install
/// it on Linux. Done by the app, on its first start, rather than shipped so:
/// lifting Gatekeeper's quarantine (`xattr -dr`) writes to every file in the
/// bundle, and is refused on a read-only one. Best effort, since a bundle the
/// user cannot write is already what this asks for.
pub fn seal_shipped_binary(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if metadata.mode() & 0o222 != 0 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555));
    }
}
