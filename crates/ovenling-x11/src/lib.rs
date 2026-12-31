//! Native X11 primitives. The caller selects the backend before connecting.
//! All positions are physical pixels in the root window's coordinate system.
#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
mod capture;
mod desktop;
mod surface;
pub use anyhow::Result;
pub use desktop::{Desktop, Monitor, Rect, WindowInfo};
pub use surface::Surface;
pub use x11rb;
pub use xkeysym::Keysym;
pub mod dnd;
mod keyboard;
pub mod publisher;
pub mod selection;
pub use keyboard::Keyboard;
