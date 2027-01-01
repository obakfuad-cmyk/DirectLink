//! What a Mac needs to share its screen: capture, sound, pointer shape, input and permissions.
//! Empty on other systems.
#![cfg(target_os = "macos")]

pub mod awake;
pub mod capture;
pub mod cursor;
pub mod display;
pub mod input;
pub mod permissions;
pub mod sound;

pub use awake::KeepAwake;
pub use capture::ScreenCapture;
pub use cursor::cursor_shape;
pub use display::{displays, monitors, Display};
pub use input::MacInputInjector;
pub use sound::{start_sound_capture, SoundCapture};
