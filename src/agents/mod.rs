//! The agents harmonium knows how to run, each in a module of its own that
//! hands core a [`crate::state::Agent`]: its presets, what it adds to
//! harmonium's environments for its agent to use them, and for claude, the
//! spelling of the agent an empty command runs. Nothing outside these
//! modules names one of them.

#[cfg(feature = "claude")]
pub mod claude;
#[cfg(feature = "opencode")]
pub mod opencode;
#[cfg(feature = "pi")]
pub mod pi;
