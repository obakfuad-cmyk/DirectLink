# DirectLink Companion Windows Kernel/UMDF Drivers

These drivers are intentionally decoupled from the Cargo workspace build so that
`cargo build --workspace` and `cargo test --workspace` succeed on any Windows
machine with standard Rust + MSVC **without** requiring the Windows Driver Kit (WDK).

Planned Phase 4 companion projects:

- `drivers/directlink-vhf/` — C / KMDF Virtual HID Framework (VHF) composite driver:
  - NKRO + Boot HID Keyboard (no `LLKHF_INJECTED` flag -> native Avro Keyboard / Bijoy / Windows IME support)
  - Relative & Absolute High-Res Wheel Mouse
  - Dynamic Multi-Slot Virtual Gamepads with rumble output-report readback
  - Mandatory `EvtFileCleanup` + 500 ms kernel watchdog timer emitting all-up HID reports
- `drivers/directlink-iddcx/` — C++ / UMDF 2 `IddCx` 1.4+ Indirect Display Driver:
  - Headless & client-matched virtual monitors
  - True Privacy Mode monitor blanking with guaranteed topology restore on disconnect/crash

Use `cargo xtask check-env` to inspect MSVC / Windows SDK / WDK availability, and
`cargo xtask build-driver` once the WDK is installed.
