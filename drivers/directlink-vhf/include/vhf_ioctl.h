/*++
 * DirectLink Virtual HID Framework (VHF) Composite Driver IOCTL Contract
 *
 * Shared byte-for-byte with Rust crate `directlink-win-input/src/vhf_client.rs`.
 * Control device path: \\.\DirectLinkVhf
 * SDDL DACL: D:P(A;;GA;;;SY)(A;;GA;;;BA)  (SYSTEM & Administrators only)
 *
 * Because reports are submitted via vhfkm -> hidclass -> kbdhid -> kbdclass,
 * Windows NEVER sets LLKHF_INJECTED (0x10), so keyboard tools and
 * Windows IMEs treat the keys as coming from a physical keyboard.
 --*/

#ifndef DIRECTLINK_VHF_IOCTL_H
#define DIRECTLINK_VHF_IOCTL_H

#ifdef _KERNEL_MODE
#include <ntddk.h>
#else
#include <windows.h>
#include <winioctl.h>
#endif

#define DLVHF_DEVICE_NAME     L"\\Device\\DirectLinkVhf"
#define DLVHF_DOS_DEVICE_NAME L"\\DosDevices\\DirectLinkVhf"
#define DLVHF_USER_PATH       "\\\\.\\DirectLinkVhf"
#define DLVHF_SDDL            L"D:P(A;;GA;;;SY)(A;;GA;;;BA)"

#define DLVHF_WATCHDOG_TIMEOUT_MS 500
#define DLVHF_MAX_GAMEPADS        8

#define FILE_DEVICE_DLVHF 0x8000

#define IOCTL_DLVHF_SUBMIT_KEYBOARD \
    CTL_CODE(FILE_DEVICE_DLVHF, 0x800, METHOD_BUFFERED, FILE_WRITE_DATA)

#define IOCTL_DLVHF_SUBMIT_MOUSE \
    CTL_CODE(FILE_DEVICE_DLVHF, 0x801, METHOD_BUFFERED, FILE_WRITE_DATA)

#define IOCTL_DLVHF_SUBMIT_GAMEPAD \
    CTL_CODE(FILE_DEVICE_DLVHF, 0x802, METHOD_BUFFERED, FILE_WRITE_DATA)

#define IOCTL_DLVHF_GET_RUMBLE \
    CTL_CODE(FILE_DEVICE_DLVHF, 0x803, METHOD_BUFFERED, FILE_READ_DATA)

#define IOCTL_DLVHF_KEEPALIVE \
    CTL_CODE(FILE_DEVICE_DLVHF, 0x804, METHOD_BUFFERED, FILE_WRITE_DATA)

#define IOCTL_DLVHF_RELEASE_ALL \
    CTL_CODE(FILE_DEVICE_DLVHF, 0x805, METHOD_BUFFERED, FILE_WRITE_DATA)

#pragma pack(push, 1)

/* Report ID 1: NKRO + Boot-compatible HID Keyboard (24 bytes total payload) */
typedef struct _DLVHF_KEYBOARD_REPORT {
    UINT8 ReportId;       /* Always 1 */
    UINT8 Modifiers;      /* Left/Right Ctrl, Shift, Alt, GUI bitmask */
    UINT8 BootKeys[6];    /* Boot 6-key rollover array */
    UINT8 NkroBitmap[16]; /* 128-key full NKRO bitmap (HID Usage Page 0x07, 0x00..0x7F) */
} DLVHF_KEYBOARD_REPORT;

/* Report ID 2: Relative/Absolute Mouse + High-Res Wheel/HWheel (11 bytes) */
typedef struct _DLVHF_MOUSE_REPORT {
    UINT8  ReportId;   /* Always 2 */
    UINT8  Buttons;    /* Bits 0..4: L, R, M, X1, X2 */
    UINT8  IsAbsolute; /* 0 = relative dx/dy, 1 = absolute 0..32767 */
    INT16  X;
    INT16  Y;
    INT16  Wheel;
    INT16  HWheel;
} DLVHF_MOUSE_REPORT;

/* Report ID 3: Virtual Gamepad Slot 0..7 (14 bytes) */
typedef struct _DLVHF_GAMEPAD_REPORT {
    UINT8  ReportId;     /* Always 3 */
    UINT8  Slot;         /* 0..7 */
    UINT16 Buttons;
    UINT8  LeftTrigger;
    UINT8  RightTrigger;
    INT16  ThumbLX;
    INT16  ThumbLY;
    INT16  ThumbRX;
    INT16  ThumbRY;
} DLVHF_GAMEPAD_REPORT;

/* Rumble output-report readback per slot (3 bytes) */
typedef struct _DLVHF_RUMBLE_REPORT {
    UINT8 Slot;
    UINT8 LargeMotor;
    UINT8 SmallMotor;
} DLVHF_RUMBLE_REPORT;

#pragma pack(pop)

#endif /* DIRECTLINK_VHF_IOCTL_H */
