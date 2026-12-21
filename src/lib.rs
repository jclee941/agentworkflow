//! `agentworkflow`: lightweight autonomous workflow control loop for
//! Antigravity, Codex, and T3 Code.

pub mod classifier;
pub mod cli;
pub mod hooks;
pub mod state;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
