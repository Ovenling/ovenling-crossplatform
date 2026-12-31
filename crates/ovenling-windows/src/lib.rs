//! Native desktop primitives. Products retain ownership of the message
//! loop, storage layout, user-facing policies and fallback behavior.
#![deny(unsafe_op_in_unsafe_fn)]

mod frame;
pub use frame::{Frame, Retries};

#[cfg(windows)]
mod session;
#[cfg(windows)]
pub use session::session_id;
#[cfg(all(windows, feature = "launcher"))]
pub use session::start_background;
#[cfg(all(windows, feature = "layered"))]
pub mod layered;
#[cfg(all(windows, feature = "registry"))]
pub mod registry;

#[cfg(all(windows, feature = "composition"))]
pub mod composition;
#[cfg(all(windows, feature = "dx12-27"))]
pub mod dx12_27;
#[cfg(all(windows, feature = "dx12-30"))]
pub mod dx12_30;
