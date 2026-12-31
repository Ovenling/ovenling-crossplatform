//! Bounded connection and dispatch helpers for application-owned Wayland queues.
#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

mod connect;
mod dispatch;
mod setup;
pub use connect::*;
pub use dispatch::{dispatch_once, read_once};
pub use setup::*;
