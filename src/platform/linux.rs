//! Linux.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd as _;
use std::path::{Path, PathBuf};

pub use super::unix::*;

/// The XDG data directory.
pub fn default_data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        return Path::new(&xdg).join("harmonium");
    }
    if let Ok(home) = std::env::var("HOME") {
        return Path::new(&home).join(".local/share/harmonium");
    }
    PathBuf::from(".harmonium")
}

/// Where bash may be besides `PATH`. Every Linux has a new enough one there.
pub const BASH_DIRS: &[&str] = &[];
/// What to do when no bash is new enough.
pub const INSTALL_BASH: &str = "Install a current bash with the system's package manager.";

pub const DEFAULT_UI_FONT: &str = "DejaVu Sans";
pub const DEFAULT_TERMINAL_FONT: &str = "DejaVu Sans Mono";

/// The longest path a Unix socket can be bound to: `sun_path` is 108 bytes,
/// terminator included.
pub const MAX_SOCKET_PATH: usize = 107;

/// Where process `pid` currently is: a `readlink` the kernel answers from
/// the dentry cache, so even a worktree on a hung network share can't stall
/// it. A deleted directory is marked `(deleted)`, which is why there is no
/// `is_dir()` here.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    let deleted = cwd.as_os_str().as_encoded_bytes().ends_with(b" (deleted)");
    (!deleted).then_some(cwd)
}

/// Anonymous shared memory of `len` bytes, closed on exec. Sparse: only the
/// pages that are written take memory.
pub fn shared_memory(name: &CStr, len: u64) -> io::Result<File> {
    // SAFETY: a valid C string; the descriptor returned is ours.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just created, and owned by nothing else.
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(len)?;
    Ok(file)
}

/// Cap the address space of the process this runs in, between fork and exec.
pub(super) fn limit_memory(bytes: u64) -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    // SAFETY: a plain system call on a value we own.
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A desktop session already gives its apps the user's environment.
pub fn inherit_login_environment() {}

/// The packages install `harmonium-mcp` read-only already, and a build
/// tree's copy is cargo's to replace.
pub fn seal_shipped_binary(_path: &Path) {}
