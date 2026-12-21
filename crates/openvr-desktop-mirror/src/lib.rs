//! Capture a desktop window and forward dashboard input without moving the system cursor.
//!
//! Windows uses Windows Graphics Capture and D3D11. Linux requires X11 Composite,
//! Damage and XRes, plus a cooperating client for pointer events.

#[cfg(windows)]
pub mod windows;
#[cfg(target_os = "linux")]
pub mod x11;
