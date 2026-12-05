//! Reviewing an agent's changes and sending the comments to it.
//!
//! Built on [`crate::mcp`]: a review reaches the agent as a channel message.

// Grows into the extension; until then only its tests use it.
#[allow(dead_code)]
mod anchor;
#[allow(dead_code)]
mod diff;
#[allow(dead_code)]
mod message;
#[allow(dead_code)]
mod repo;
#[allow(dead_code)]
mod state;
#[allow(dead_code)]
mod store;
#[allow(dead_code)]
mod tools;
