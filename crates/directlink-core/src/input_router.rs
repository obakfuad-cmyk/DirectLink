//! Decides what each connected computer may do with the keyboard, mouse and gamepads.

use std::collections::HashMap;

use directlink_proto::{Capabilities, InputEvent};

use crate::traits::{CoreError, InputInjector};

/// Held keys are released when a peer has been silent for this long.
pub const INPUT_WATCHDOG_TIMEOUT_MS: u64 = 500;

/// Left and right keys in the modifier byte of a USB keyboard report.
const CTRL: u8 = 0x11;
const SHIFT: u8 = 0x22;
const ALT: u8 = 0x44;
const HID_KEY_BACKSPACE: u8 = 0x2A;

/// Detect the Global Host Panic Hotkey (`Ctrl+Alt+Shift+Backspace`).
pub fn is_panic_hotkey(modifiers: u8, usage_id: u8, pressed: bool) -> bool {
    let ctrl = (modifiers & CTRL) != 0;
    let alt = (modifiers & ALT) != 0;
    let shift = (modifiers & SHIFT) != 0;
    pressed && ctrl && alt && shift && usage_id == HID_KEY_BACKSPACE
}

/// Per-peer permission & deadman watchdog state inside `CoopInputRouter`.
struct PeerInputSession {
    capabilities: Capabilities,
    assigned_gamepad_slot: u8,
    last_event_ms: u64,
}

/// Host-side multi-peer Co-Op input router enforcing `Capabilities`, isolated gamepad slots,
/// 500 ms stuck-key deadman watchdog, and the Global Host Panic Hotkey (`Ctrl+Alt+Shift+Backspace`).
pub struct CoopInputRouter<I: InputInjector> {
    injector: I,
    peers: HashMap<u64, PeerInputSession>,
    panic_triggered: bool,
}

impl<I: InputInjector> CoopInputRouter<I> {
    pub fn new(injector: I) -> Self {
        Self {
            injector,
            peers: HashMap::new(),
            panic_triggered: false,
        }
    }

    pub fn injector(&self) -> &I {
        &self.injector
    }

    pub fn injector_mut(&mut self) -> &mut I {
        &mut self.injector
    }

    pub fn register_peer(&mut self, peer_id: u64, capabilities: Capabilities, assigned_gamepad_slot: u8) {
        self.peers.insert(
            peer_id,
            PeerInputSession {
                capabilities,
                assigned_gamepad_slot: assigned_gamepad_slot.min(7),
                last_event_ms: 0,
            },
        );
    }

    /// Change what a peer may do, effective immediately. Anything it holds is released, so taking
    /// the keyboard away cannot leave a key down.
    pub fn set_capabilities(&mut self, peer_id: u64, caps: Capabilities) -> Result<(), CoreError> {
        if let Some(p) = self.peers.get_mut(&peer_id) {
            if p.capabilities != caps {
                p.capabilities = caps;
                return self.injector.release_all();
            }
        }
        Ok(())
    }

    /// Note that a peer is alive without dispatching anything, which holds off the watchdog.
    pub fn touch(&mut self, peer_id: u64, now_ms: u64) {
        if let Some(p) = self.peers.get_mut(&peer_id) {
            p.last_event_ms = now_ms;
        }
    }

    /// Release everything held, for when a session ends.
    pub fn release_all(&mut self) -> Result<(), CoreError> {
        self.injector.release_all()
    }

    pub fn panic_triggered(&self) -> bool {
        self.panic_triggered
    }

    /// Trigger emergency panic revoke (`Ctrl+Alt+Shift+Backspace`): release all inputs and clear peers.
    pub fn trigger_panic(&mut self) -> Result<(), CoreError> {
        self.panic_triggered = true;
        self.peers.clear();
        self.injector.release_all()
    }

    /// Dispatch a peer input event ONLY if granted by that peer's Host-owned `Capabilities`.
    pub fn dispatch(&mut self, peer_id: u64, now_ms: u64, event: &InputEvent) -> Result<bool, CoreError> {
        let Some(session) = self.peers.get_mut(&peer_id) else {
            return Ok(false);
        };

        if let InputEvent::HidKey {
            usage_id,
            pressed,
            modifiers,
        } = event
        {
            if is_panic_hotkey(*modifiers, *usage_id, *pressed) {
                self.trigger_panic()?;
                return Ok(false);
            }
        }

        let required = match event {
            InputEvent::HidKey { .. } => Capabilities::KEYBOARD_SCANCODE,
            InputEvent::UnicodeText(_) => Capabilities::KEYBOARD_UNICODE,
            InputEvent::MouseMoveAbs { .. }
            | InputEvent::MouseMoveRel { .. }
            | InputEvent::MouseButton { .. }
            | InputEvent::MouseWheel { .. } => Capabilities::MOUSE,
            InputEvent::GamepadState { .. } => Capabilities::GAMEPAD,
            InputEvent::Stylus { .. } => Capabilities::STYLUS,
            InputEvent::GamepadRumble { .. } | InputEvent::CursorModeSwitch { .. } => {
                return Ok(false);
            }
        };

        if !session.capabilities.contains(required) {
            return Ok(false);
        }

        session.last_event_ms = now_ms;

        // Isolate co-op guest gamepad writes strictly to the Host-assigned slot.
        if let InputEvent::GamepadState {
            buttons,
            left_trigger,
            right_trigger,
            thumb_lx,
            thumb_ly,
            thumb_rx,
            thumb_ry,
            ..
        } = event
        {
            let isolated = InputEvent::GamepadState {
                slot: session.assigned_gamepad_slot,
                buttons: *buttons,
                left_trigger: *left_trigger,
                right_trigger: *right_trigger,
                thumb_lx: *thumb_lx,
                thumb_ly: *thumb_ly,
                thumb_rx: *thumb_rx,
                thumb_ry: *thumb_ry,
            };
            self.injector.inject_event(&isolated)?;
            return Ok(true);
        }

        self.injector.inject_event(event)?;
        Ok(true)
    }

    /// Run the 500 ms deadman stuck-key watchdog; returns `true` if `release_all()` was fired.
    pub fn poll_watchdog(&mut self, now_ms: u64) -> Result<bool, CoreError> {
        let stale = self
            .peers
            .values()
            .any(|s| s.last_event_ms > 0 && now_ms.saturating_sub(s.last_event_ms) >= INPUT_WATCHDOG_TIMEOUT_MS);
        if stale {
            self.injector.release_all()?;
            return Ok(true);
        }
        Ok(false)
    }
}
