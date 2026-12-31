//! Common resources shared across desktop backends. The default build has
//! no display, IPC or GPU dependencies.
#![forbid(unsafe_code)]

#[cfg(all(target_os = "linux", feature = "clipboard"))]
pub mod clipboard;
#[cfg(all(target_os = "linux", feature = "logind"))]
pub mod lifecycle;
pub mod memory;
pub mod notification;
#[cfg(feature = "software-painter")]
pub mod painter;
