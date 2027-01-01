use std::ffi::c_void;

use directlink_core::InputPipelineStatus;
use windows::core::PCSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

/// Matches `drivers/directlink-vhf/include/vhf_ioctl.h` byte-for-byte.
pub const DLVHF_USER_PATH: &str = "\\\\.\\DirectLinkVhf\0";
pub const DLVHF_WATCHDOG_TIMEOUT_MS: u64 = 500;
pub const DLVHF_MAX_GAMEPADS: usize = 8;

const FILE_DEVICE_DLVHF: u32 = 0x8000;
const METHOD_BUFFERED: u32 = 0;
const FILE_READ_DATA: u32 = 1;
const FILE_WRITE_DATA: u32 = 2;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

pub const IOCTL_DLVHF_SUBMIT_KEYBOARD: u32 =
    ctl_code(FILE_DEVICE_DLVHF, 0x800, METHOD_BUFFERED, FILE_WRITE_DATA);
pub const IOCTL_DLVHF_SUBMIT_MOUSE: u32 =
    ctl_code(FILE_DEVICE_DLVHF, 0x801, METHOD_BUFFERED, FILE_WRITE_DATA);
pub const IOCTL_DLVHF_SUBMIT_GAMEPAD: u32 =
    ctl_code(FILE_DEVICE_DLVHF, 0x802, METHOD_BUFFERED, FILE_WRITE_DATA);
pub const IOCTL_DLVHF_GET_RUMBLE: u32 =
    ctl_code(FILE_DEVICE_DLVHF, 0x803, METHOD_BUFFERED, FILE_READ_DATA);
pub const IOCTL_DLVHF_KEEPALIVE: u32 =
    ctl_code(FILE_DEVICE_DLVHF, 0x804, METHOD_BUFFERED, FILE_WRITE_DATA);
pub const IOCTL_DLVHF_RELEASE_ALL: u32 =
    ctl_code(FILE_DEVICE_DLVHF, 0x805, METHOD_BUFFERED, FILE_WRITE_DATA);

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DlvhfKeyboardReport {
    pub report_id: u8,
    pub modifiers: u8,
    pub boot_keys: [u8; 6],
    pub nkro_bitmap: [u8; 16],
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DlvhfMouseReport {
    pub report_id: u8,
    pub buttons: u8,
    pub is_absolute: u8,
    pub x: i16,
    pub y: i16,
    pub wheel: i16,
    pub hwheel: i16,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DlvhfGamepadReport {
    pub report_id: u8,
    pub slot: u8,
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DlvhfRumbleReport {
    pub slot: u8,
    pub large_motor: u8,
    pub small_motor: u8,
}

/// User-mode IOCTL handle to the companion KMDF VHF composite driver (`\\.\DirectLinkVhf`).
pub struct VhfClient {
    handle: Option<HANDLE>,
}

// SAFETY: Windows device handles opened without overlapped thread affinity can be safely sent across threads.
unsafe impl Send for VhfClient {}

impl VhfClient {
    /// Attempt to open `\\.\DirectLinkVhf`; returns `handle: None` cleanly in Portable Mode.
    pub fn try_open() -> Self {
        // SAFETY: Valid null-terminated device path; invalid handle cleanly yields None.
        let handle = unsafe {
            CreateFileA(
                PCSTR(DLVHF_USER_PATH.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .ok()
        };
        Self { handle }
    }

    pub fn disconnected() -> Self {
        Self { handle: None }
    }

    pub fn is_connected(&self) -> bool {
        self.handle.is_some()
    }

    pub fn status(&self) -> InputPipelineStatus {
        if self.is_connected() {
            InputPipelineStatus::VhfKernelDriver
        } else {
            InputPipelineStatus::PortableSendInputFallback
        }
    }

    pub fn submit_keyboard(&self, report: &DlvhfKeyboardReport) -> bool {
        self.ioctl_write(IOCTL_DLVHF_SUBMIT_KEYBOARD, report)
    }

    pub fn submit_mouse(&self, report: &DlvhfMouseReport) -> bool {
        self.ioctl_write(IOCTL_DLVHF_SUBMIT_MOUSE, report)
    }

    pub fn submit_gamepad(&self, report: &DlvhfGamepadReport) -> bool {
        self.ioctl_write(IOCTL_DLVHF_SUBMIT_GAMEPAD, report)
    }

    pub fn release_all(&self) -> bool {
        let dummy: u8 = 0;
        self.ioctl_write(IOCTL_DLVHF_RELEASE_ALL, &dummy)
    }

    pub fn keepalive(&self) -> bool {
        let dummy: u8 = 0;
        self.ioctl_write(IOCTL_DLVHF_KEEPALIVE, &dummy)
    }

    fn ioctl_write<T>(&self, code: u32, payload: &T) -> bool {
        let Some(handle) = self.handle else {
            return false;
        };
        let mut returned = 0u32;
        // SAFETY: `payload` is a valid repr(C, packed) struct whose exact byte size is passed to DeviceIoControl.
        unsafe {
            DeviceIoControl(
                handle,
                code,
                Some((payload as *const T).cast::<c_void>()),
                std::mem::size_of::<T>() as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
            .is_ok()
        }
    }
}

impl Drop for VhfClient {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = self.release_all();
            // SAFETY: Handle was returned by CreateFileA and is closed exactly once.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}
