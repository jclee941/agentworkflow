//! `agentworkflow`: lightweight autonomous workflow control loop for
//! Antigravity, Codex, and T3 Code.

pub mod classifier;
pub mod cli;
pub mod codex;
pub mod config;
pub mod context;
pub mod dup;
pub mod github;
pub mod hooks;
pub mod install;
pub mod metrics;
pub mod plan;
pub mod pr;
pub mod quality;
pub mod routing;
pub mod state;
pub mod swarm;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
