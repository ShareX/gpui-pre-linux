#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

pub use linux::{current_platform, linux_platform};
#[cfg(any(feature = "wayland", feature = "x11"))]
pub use linux::external_drop; // ShareX patch: #436
#[cfg(any(feature = "wayland", feature = "x11"))]
pub use linux::file_drag; // ShareX patch: #422
