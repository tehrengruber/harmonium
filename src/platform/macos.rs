//! macOS.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

pub use super::unix::*;

/// Where bash may be besides `PATH`: Homebrew's, on Apple silicon and on
/// Intel. The system's own, /bin/bash, is 3.2, too old.
pub const BASH_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];
/// What to do when no bash is new enough.
pub const INSTALL_BASH: &str = "macOS ships bash 3.2; install a current one with `brew install bash`.";

/// The system font, by the name CoreText knows it under.
pub const DEFAULT_UI_FONT: &str = ".SystemUIFont";
/// The monospace font every macOS has, Terminal.app's own.
pub const DEFAULT_TERMINAL_FONT: &str = "Menlo";

/// The longest path a Unix socket can be bound to: `sun_path` is 104 bytes
/// here, terminator included.
pub const MAX_SOCKET_PATH: usize = 103;

/// Where process `pid` currently is, asked of the kernel with
/// `proc_pidinfo`, which like Linux's `/proc` answers from the vnode the
/// process holds without touching the filesystem. `None` once the process is
/// gone, or not ours to ask about, and for a directory deleted underneath it.
///
/// That last one costs a `stat`. The kernel goes on reporting a deleted
/// directory's path and link count as they were, so whether the directory is
/// still there is asked of the filesystem: the path must name the very vnode
/// the process holds. Unlike on Linux, a worktree on a hung network share can
/// stall this.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: the buffer is as large as we say, and the kernel writes no more.
    let written = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, info.as_mut_ptr().cast(), size)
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
    use std::os::unix::fs::MetadataExt as _;
    (named.ino() == held.vst_ino && named.dev() as u32 == held.vst_dev).then_some(path)
}

/// Anonymous shared memory of `len` bytes, closed on exec. macOS has no
/// `memfd_create`: a POSIX shared memory object is created and unlinked at
/// once, so the descriptor is the only way to it, as with a memfd.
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
/// `RLIMIT_RSS` alike (EINVAL). A process that is to be held to a size has to
/// count its allocations itself.
pub fn limit_memory(_bytes: u64) -> io::Result<()> {
    Ok(())
}

/// Take on the environment a login shell would have.
///
/// An app started from the Finder or the Dock gets launchd's environment,
/// whose `PATH` is the system's alone: `claude`, `git` from Homebrew, `gh`,
/// anything the user's shell profile puts on the path is not found. So, unless
/// harmonium was started from a terminal and already has it, the user's shell
/// is run once as a login shell and what it ends up with is taken over: `PATH`
/// in place of ours, everything else only where we have nothing.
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
        if name.is_empty() || ["PWD", "OLDPWD", "SHLVL", "_", "TERM"].iter().any(|n| name == *n) {
            continue;
        }
        if name == "PATH" || std::env::var_os(name).is_none() {
            // SAFETY: called before any other thread exists.
            unsafe { std::env::set_var(name, value) };
        }
    }
}

/// What `env -0` prints in `shell` run as an interactive login shell, which
/// is what reads the profile files. Given a few seconds: a profile that
/// waits on something is not to hold up the app's start.
fn login_environment(shell: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    const MARKER: &[u8] = b"\0harmonium-environment\0";
    let mut child = Command::new(shell)
        .args(["-l", "-i", "-c", "printf '\\0harmonium-environment\\0'; /usr/bin/env -0"])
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
    let start = output.windows(MARKER.len()).position(|window| window == MARKER)? + MARKER.len();
    Some(output[start..].to_vec())
}
