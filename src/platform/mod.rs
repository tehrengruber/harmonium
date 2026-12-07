//! Everything that differs between the operating systems harmonium runs on.
//!
//! The rest of the code calls what is here and never asks which system it is
//! on: no `#[cfg(target_os)]` outside this module (tests aside). What Linux
//! and macOS share lives in `unix.rs`; each system's own file holds the rest
//! and re-exports from `unix.rs` what it shares.

#[cfg(unix)]
mod unix;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

pub mod keys;
