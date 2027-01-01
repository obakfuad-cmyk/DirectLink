//! Keeps the displays on while someone watches them.

use objc2_core_foundation::CFString;

const LEVEL_ON: u32 = 255;
const USER_ACTIVE_LOCAL: u32 = 0;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(kind: &CFString, level: u32, name: &CFString, id: *mut u32) -> i32;
    fn IOPMAssertionDeclareUserActivity(name: &CFString, kind: u32, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

/// Turns sleeping displays on and keeps them on until dropped.
pub struct KeepAwake(Vec<u32>);

impl KeepAwake {
    pub fn new() -> Self {
        let name = CFString::from_str("DirectLink is sharing the screen");
        let kind = CFString::from_str("PreventUserIdleDisplaySleep");
        let (mut active, mut awake) = (0, 0);
        let mut ids = Vec::new();
        // SAFETY: The strings live through the calls, and the system writes one id each.
        unsafe {
            if IOPMAssertionDeclareUserActivity(&name, USER_ACTIVE_LOCAL, &mut active) == 0 {
                ids.push(active);
            }
            if IOPMAssertionCreateWithName(&kind, LEVEL_ON, &name, &mut awake) == 0 {
                ids.push(awake);
            }
        }
        Self(ids)
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        for id in &self.0 {
            // SAFETY: Ids from the calls above, released once.
            unsafe { IOPMAssertionRelease(*id) };
        }
    }
}
