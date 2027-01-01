//! DirectLink Windows dual-pipeline input router (KMDF VHF driver + SendInput fallback),
//! USB HID scancode mapping, Viewport IME suppression, Co-Op isolation, and multi-monitor modes.

pub mod client_capture;
pub mod injector;
pub mod multi_monitor;
pub mod scancode;
pub mod vhf_client;

pub use client_capture::ViewportImeGuard;
pub use injector::{
    classify_keyboard_route, is_panic_hotkey, CoopInputRouter, KeyboardDispatchRoute,
    WindowsInputInjector,
};
pub use multi_monitor::{IddCxController, ViewingMode, ViewingModeController};
pub use scancode::{
    hid_modifier_bit, hid_to_scancode, scancode_to_hid, HID_KEY_BACKSPACE, HID_KEY_F12,
    HID_KEY_LALT, HID_KEY_LCTRL, HID_KEY_LGUI, HID_KEY_LSHIFT, HID_KEY_RALT, HID_KEY_RCTRL,
    HID_KEY_RGUI, HID_KEY_RSHIFT, HID_KEY_SCROLL_LOCK, MOD_LALT, MOD_LCTRL, MOD_LGUI, MOD_LSHIFT,
    MOD_RALT, MOD_RCTRL, MOD_RGUI, MOD_RSHIFT,
};
pub use vhf_client::{
    DlvhfGamepadReport, DlvhfKeyboardReport, DlvhfMouseReport, DlvhfRumbleReport, VhfClient,
    DLVHF_MAX_GAMEPADS, DLVHF_WATCHDOG_TIMEOUT_MS, IOCTL_DLVHF_GET_RUMBLE, IOCTL_DLVHF_KEEPALIVE,
    IOCTL_DLVHF_RELEASE_ALL, IOCTL_DLVHF_SUBMIT_GAMEPAD, IOCTL_DLVHF_SUBMIT_KEYBOARD,
    IOCTL_DLVHF_SUBMIT_MOUSE,
};

#[cfg(test)]
mod tests {
    use super::*;
    use directlink_core::{InputInjector, InputPipelineStatus, VirtualDisplayController};
    use directlink_proto::{Capabilities, InputEvent};

    #[test]
    fn usb_hid_scancode_round_trips_including_avro_f12_and_extended_keys() {
        let keys = [
            0x04u8, // A
            0x1A,   // W
            0x28,   // Enter
            HID_KEY_BACKSPACE,
            HID_KEY_F12,
            HID_KEY_SCROLL_LOCK,
            0x4F, // Right Arrow (extended E0)
            0x52, // Up Arrow (extended E0)
            HID_KEY_LCTRL,
            HID_KEY_RALT,
            HID_KEY_LGUI,
            0x46, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5B, 0x5C, 0x5D, 0x5E, 0x5F, 0x60, 0x61,
            0x62, 0x63, 0x64, 0x65, // Print Screen, numpad, ISO key, Menu
        ];
        for hid in keys {
            let (scan, ext) = hid_to_scancode(hid).expect("hid->scan");
            assert_eq!(scancode_to_hid(scan, ext), Some(hid), "failed round-trip for HID 0x{hid:02x}");
        }
    }

    #[test]
    fn dual_pipeline_keyboard_routing_protects_avro() {
        let scancode = InputEvent::HidKey {
            usage_id: HID_KEY_F12,
            pressed: true,
            modifiers: 0,
        };
        let unicode = InputEvent::UnicodeText("বাংলা".to_owned());

        assert_eq!(
            classify_keyboard_route(&scancode, true),
            Some(KeyboardDispatchRoute::Pipeline1VhfHardware)
        );
        assert_eq!(
            classify_keyboard_route(&scancode, false),
            Some(KeyboardDispatchRoute::Pipeline1SendInputFallback)
        );
        // Unicode pre-composed text ALWAYS uses Pipeline 2 even when VHF is active.
        assert_eq!(
            classify_keyboard_route(&unicode, true),
            Some(KeyboardDispatchRoute::Pipeline2DirectUnicode)
        );
    }

    #[test]
    fn vhf_struct_sizes_match_c_header_byte_for_byte() {
        assert_eq!(std::mem::size_of::<DlvhfKeyboardReport>(), 24);
        assert_eq!(std::mem::size_of::<DlvhfMouseReport>(), 11);
        assert_eq!(std::mem::size_of::<DlvhfGamepadReport>(), 14);
        assert_eq!(std::mem::size_of::<DlvhfRumbleReport>(), 3);
    }

    #[test]
    fn portable_fallback_coop_isolation_watchdog_and_panic_hotkey() {
        let inj = WindowsInputInjector::new_dry_run(None);
        assert_eq!(inj.pipeline_status(), InputPipelineStatus::PortableSendInputFallback);

        let mut router = CoopInputRouter::new(inj);
        // Co-Op guest gets ONLY Gamepad slot 2
        router.register_peer(1, Capabilities::GUEST_COOP_DEFAULT, 2);
        // Trusted host-admin peer gets full input
        router.register_peer(2, Capabilities::TRUSTED_FULL, 0);

        // Guest allowed Gamepad, denied Keyboard & Mouse
        assert!(router
            .dispatch(
                1,
                100,
                &InputEvent::GamepadState {
                    slot: 0, // attempt to spoof slot 0 -> isolated to slot 2 inside router
                    buttons: 1,
                    left_trigger: 0,
                    right_trigger: 0,
                    thumb_lx: 0,
                    thumb_ly: 0,
                    thumb_rx: 0,
                    thumb_ry: 0,
                }
            )
            .expect("gamepad"));
        assert!(!router
            .dispatch(
                1,
                105,
                &InputEvent::HidKey {
                    usage_id: 0x1A,
                    pressed: true,
                    modifiers: 0,
                }
            )
            .expect("kbd denied"));

        // Trusted peer holds 'W' -> watchdog releases after 500 ms stall
        assert!(router
            .dispatch(
                2,
                200,
                &InputEvent::HidKey {
                    usage_id: 0x1A,
                    pressed: true,
                    modifiers: MOD_LALT,
                }
            )
            .expect("trusted w"));
        assert_eq!(router.injector().held_key_count(), 1);
        assert!(!router.poll_watchdog(500).expect("not stale yet"));
        assert!(router.poll_watchdog(700).expect("stale releases keys"));
        assert_eq!(router.injector().held_key_count(), 0);

        // Global Host Panic Hotkey (`Ctrl+Alt+Shift+Backspace`)
        assert!(is_panic_hotkey(
            MOD_LCTRL | MOD_LALT | MOD_LSHIFT,
            HID_KEY_BACKSPACE,
            true
        ));
        assert!(!router
            .dispatch(
                2,
                800,
                &InputEvent::HidKey {
                    usage_id: HID_KEY_BACKSPACE,
                    pressed: true,
                    modifiers: MOD_LCTRL | MOD_LALT | MOD_LSHIFT,
                }
            )
            .expect("panic"));
        assert!(router.panic_triggered());
    }

    #[test]
    fn numpad_and_navigation_keys_stay_distinct() {
        // Same scan code; only the extended flag tells numpad 7 from Home.
        assert_eq!(scancode_to_hid(0x47, false), Some(0x5F));
        assert_eq!(scancode_to_hid(0x47, true), Some(0x4A));
        // WM_KEYDOWN flags Num Lock as extended and Pause as not.
        assert_eq!(scancode_to_hid(0x45, true), Some(0x53));
        assert_eq!(scancode_to_hid(0x45, false), Some(0x48));
    }

    #[test]
    fn revoking_permissions_releases_held_keys_and_buttons() {
        let mut router = CoopInputRouter::new(WindowsInputInjector::new_dry_run(None));
        router.register_peer(1, Capabilities::TRUSTED_FULL, 0);
        let shift = InputEvent::HidKey { usage_id: HID_KEY_LSHIFT, pressed: true, modifiers: 0 };
        let click = InputEvent::MouseButton { button: 0, pressed: true };
        assert!(router.dispatch(1, 1, &shift).expect("shift"));
        assert!(router.dispatch(1, 1, &click).expect("click"));
        assert_eq!(router.injector().held_input_count(), 2);
        router.touch(1, 900);
        assert!(!router.poll_watchdog(1000).expect("alive"));

        router.set_capabilities(1, Capabilities::VIEW_ONLY).expect("revoke");
        assert_eq!(router.injector().held_input_count(), 0);
        assert!(!router.dispatch(1, 2, &click).expect("denied"));
    }

    #[test]
    fn viewing_modes_and_iddcx_graceful_unavailable_fallback() {
        let mut vm = ViewingModeController::default();
        vm.switch_to_monitor(2);
        assert_eq!(
            vm.mode(),
            ViewingMode::SingleScreenFastSwitch {
                active_monitor_id: 2
            }
        );

        let mut idd = IddCxController::probe();
        if !idd.is_available() {
            assert!(idd.create_virtual_display(2560, 1440, 144, 96).is_err());
            assert!(idd.set_privacy_mode(true).is_err());
        }
    }
}
