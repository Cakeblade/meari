//! Platform-independent tray logic and Windows daemon controls.
//!
//! Provides CLI argument parsing, daemon discovery and locking, authenticated
//! HTTP client helpers, tray state modeling, and status icon rendering.

mod args;
mod auth;
#[cfg(windows)]
mod client;
mod daemon;
mod icon;
mod model;
#[cfg(windows)]
mod start;

pub use args::{Args, ArgsError, parse_args, resolve_state_dir};
pub use auth::{ApiToken, TokenError, read_token, validate_login_url};
#[cfg(windows)]
pub use client::DaemonClient;
pub use daemon::{
    TrayLock, TrayLockError, daemon_args, daemon_program, daemon_running, discover, lock_tray,
};
pub use icon::{ICON_SIZE, icon_rgba};
pub use model::{TrayModel, TrayState, View, new_issue_message, notification_app_id, tray_state};
#[cfg(windows)]
pub use start::{StartOutcome, start_daemon};
