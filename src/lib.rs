//! Shared library for the LiveLink binaries.

/// Default LiveLink server port for every entry point (`livelink`,
/// `livelink-server`, `lvp`, player windows). An explicit `-P` on any of
/// them overrides it, and `PORT` in the environment overrides the default
/// alone, so a hand-started server and the windows that reach it agree.
pub const DEFAULT_SERVER_PORT: u16 = 3001;

pub mod api;
pub mod cli;
pub mod config;
pub mod core;
pub mod cueloop;
pub mod player_ui;
pub mod queue;
pub mod services;
pub mod ui;
pub mod server;

#[cfg(test)]
mod core_test;
