//! UI-agnostic core of Dashy. No Tauri, no Slint: the frontends call in and
//! receive output through plain callbacks.

pub mod config;
pub mod pty;
