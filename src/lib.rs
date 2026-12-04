pub mod artifact;
pub mod board_entry;
pub mod config;
pub mod core;
pub mod desktop;
pub mod lifecycle;
pub mod lock;
pub mod ssh;
pub mod tunnel;
pub mod types;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
