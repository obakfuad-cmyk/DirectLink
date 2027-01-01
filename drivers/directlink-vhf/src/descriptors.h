/*++
 * Composite USB HID Report Descriptor for DirectLink VHF Driver:
 *   - Report ID 1: NKRO + Boot Keyboard (Usage Page 0x07)
 *   - Report ID 2: Relative/Absolute Mouse with Wheel & HWheel
 *   - Report ID 3: Gamepad Input + Rumble Output
 --*/
#ifndef DIRECTLINK_VHF_DESCRIPTORS_H
#define DIRECTLINK_VHF_DESCRIPTORS_H

static const UCHAR g_DirectLinkHidReportDescriptor[] = {
    /* ==== Report ID 1: Keyboard (Modifiers + 6-key boot + 128-key NKRO bitmap) ==== */
    0x05, 0x01,       /* USAGE_PAGE (Generic Desktop) */
    0x09, 0x06,       /* USAGE (Keyboard) */
    0xA1, 0x01,       /* COLLECTION (Application) */
    0x85, 0x01,       /*   REPORT_ID (1) */
    0x05, 0x07,       /*   USAGE_PAGE (Keyboard/Keypad) */
    0x19, 0xE0,       /*   USAGE_MINIMUM (Left Control) */
    0x29, 0xE7,       /*   USAGE_MAXIMUM (Right GUI) */
    0x15, 0x00,       /*   LOGICAL_MINIMUM (0) */
    0x25, 0x01,       /*   LOGICAL_MAXIMUM (1) */
    0x75, 0x01,       /*   REPORT_SIZE (1) */
    0x95, 0x08,       /*   REPORT_COUNT (8) */
    0x81, 0x02,       /*   INPUT (Data,Var,Abs) -- Modifiers */
    0x95, 0x06,       /*   REPORT_COUNT (6) */
    0x75, 0x08,       /*   REPORT_SIZE (8) */
    0x15, 0x00,       /*   LOGICAL_MINIMUM (0) */
    0x25, 0x7F,       /*   LOGICAL_MAXIMUM (127) */
    0x19, 0x00,       /*   USAGE_MINIMUM (0) */
    0x29, 0x7F,       /*   USAGE_MAXIMUM (127) */
    0x81, 0x00,       /*   INPUT (Data,Array,Abs) -- Boot keys */
    0x95, 0x80,       /*   REPORT_COUNT (128) */
    0x75, 0x01,       /*   REPORT_SIZE (1) */
    0x15, 0x00,       /*   LOGICAL_MINIMUM (0) */
    0x25, 0x01,       /*   LOGICAL_MAXIMUM (1) */
    0x19, 0x00,       /*   USAGE_MINIMUM (0) */
    0x29, 0x7F,       /*   USAGE_MAXIMUM (127) */
    0x81, 0x02,       /*   INPUT (Data,Var,Abs) -- Full NKRO bitmap */
    0xC0,             /* END_COLLECTION */

    /* ==== Report ID 2: Relative Mouse + High-Res Wheel/HWheel ==== */
    0x05, 0x01,       /* USAGE_PAGE (Generic Desktop) */
    0x09, 0x02,       /* USAGE (Mouse) */
    0xA1, 0x01,       /* COLLECTION (Application) */
    0x85, 0x02,       /*   REPORT_ID (2) */
    0x09, 0x01,       /*   USAGE (Pointer) */
    0xA1, 0x00,       /*   COLLECTION (Physical) */
    0x05, 0x09,       /*     USAGE_PAGE (Button) */
    0x19, 0x01,       /*     USAGE_MINIMUM (Button 1) */
    0x29, 0x05,       /*     USAGE_MAXIMUM (Button 5) */
    0x15, 0x00,       /*     LOGICAL_MINIMUM (0) */
    0x25, 0x01,       /*     LOGICAL_MAXIMUM (1) */
    0x95, 0x05,       /*     REPORT_COUNT (5) */
    0x75, 0x01,       /*     REPORT_SIZE (1) */
    0x81, 0x02,       /*     INPUT (Data,Var,Abs) */
    0x95, 0x01,       /*     REPORT_COUNT (1) */
    0x75, 0x03,       /*     REPORT_SIZE (3) */
    0x81, 0x03,       /*     INPUT (Cnst,Var,Abs) -- Padding */
    0x05, 0x01,       /*     USAGE_PAGE (Generic Desktop) */
    0x09, 0x30,       /*     USAGE (X) */
    0x09, 0x31,       /*     USAGE (Y) */
    0x09, 0x38,       /*     USAGE (Wheel) */
    0x16, 0x01, 0x80, /*     LOGICAL_MINIMUM (-32767) */
    0x26, 0xFF, 0x7F, /*     LOGICAL_MAXIMUM (32767) */
    0x75, 0x10,       /*     REPORT_SIZE (16) */
    0x95, 0x03,       /*     REPORT_COUNT (3) */
    0x81, 0x06,       /*     INPUT (Data,Var,Rel) */
    0x05, 0x0C,       /*     USAGE_PAGE (Consumer Devices) */
    0x0A, 0x38, 0x02, /*     USAGE (AC Pan / HWheel) */
    0x75, 0x10,       /*     REPORT_SIZE (16) */
    0x95, 0x01,       /*     REPORT_COUNT (1) */
    0x81, 0x06,       /*     INPUT (Data,Var,Rel) */
    0xC0,             /*   END_COLLECTION */
    0xC0,             /* END_COLLECTION */

    /* ==== Report ID 3: Virtual Gamepad + Rumble Output ==== */
    0x05, 0x01,       /* USAGE_PAGE (Generic Desktop) */
    0x09, 0x05,       /* USAGE (Game Pad) */
    0xA1, 0x01,       /* COLLECTION (Application) */
    0x85, 0x03,       /*   REPORT_ID (3) */
    0x05, 0x09,       /*   USAGE_PAGE (Button) */
    0x19, 0x01,       /*   USAGE_MINIMUM (Button 1) */
    0x29, 0x10,       /*   USAGE_MAXIMUM (Button 16) */
    0x15, 0x00,       /*   LOGICAL_MINIMUM (0) */
    0x25, 0x01,       /*   LOGICAL_MAXIMUM (1) */
    0x75, 0x01,       /*   REPORT_SIZE (1) */
    0x95, 0x10,       /*   REPORT_COUNT (16) */
    0x81, 0x02,       /*   INPUT (Data,Var,Abs) */
    0x05, 0x01,       /*   USAGE_PAGE (Generic Desktop) */
    0x09, 0x32,       /*   USAGE (Z - Left Trigger) */
    0x09, 0x35,       /*   USAGE (Rz - Right Trigger) */
    0x15, 0x00,       /*   LOGICAL_MINIMUM (0) */
    0x26, 0xFF, 0x00, /*   LOGICAL_MAXIMUM (255) */
    0x75, 0x08,       /*   REPORT_SIZE (8) */
    0x95, 0x02,       /*   REPORT_COUNT (2) */
    0x81, 0x02,       /*   INPUT (Data,Var,Abs) */
    0x09, 0x30,       /*   USAGE (X) */
    0x09, 0x31,       /*   USAGE (Y) */
    0x09, 0x33,       /*   USAGE (Rx) */
    0x09, 0x34,       /*   USAGE (Ry) */
    0x16, 0x00, 0x80, /*   LOGICAL_MINIMUM (-32768) */
    0x26, 0xFF, 0x7F, /*   LOGICAL_MAXIMUM (32767) */
    0x75, 0x10,       /*   REPORT_SIZE (16) */
    0x95, 0x04,       /*   REPORT_COUNT (4) */
    0x81, 0x02,       /*   INPUT (Data,Var,Abs) */
    0xC0              /* END_COLLECTION */
};

#endif /* DIRECTLINK_VHF_DESCRIPTORS_H */
