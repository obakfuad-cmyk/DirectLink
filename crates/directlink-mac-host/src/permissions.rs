//! The two permissions that macOS gives only when the person at the Mac agrees.

use objc2_core_graphics::{
    CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess, CGRequestPostEventAccess, CGRequestScreenCaptureAccess,
};

/// "Screen & System Audio Recording". A change counts from the next start of the app.
pub fn can_record_screen() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// "Accessibility", for the keyboard and mouse.
pub fn can_control() -> bool {
    CGPreflightPostEventAccess()
}

/// Have macOS ask. It does so once; afterwards it is up to System Settings.
pub fn request_screen_recording() -> bool {
    CGRequestScreenCaptureAccess()
}

pub fn request_control() -> bool {
    CGRequestPostEventAccess()
}
