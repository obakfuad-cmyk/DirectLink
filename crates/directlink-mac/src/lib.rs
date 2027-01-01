//! The Mac app. Empty on other systems.
#![cfg(target_os = "macos")]

pub mod app;
pub mod cli;
pub mod input;
pub mod metal;
pub mod test_host;
pub mod window;
