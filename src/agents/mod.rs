//! Agents other than claude, each in a module of its own: its preset, and
//! whatever it needs to get from harmonium's environments what claude gets
//! through flags, hooks and a channel. Nothing outside these modules names
//! one of them; they hand core what it seeds as a [`crate::state::SeededAgent`].

#[cfg(feature = "opencode")]
pub mod opencode;
