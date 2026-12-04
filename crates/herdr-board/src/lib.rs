pub mod board;
pub mod cli;
pub mod config;
pub mod core;
pub mod handoff;
pub mod inbox;
pub mod poll;
pub mod state;
pub mod tasks;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
