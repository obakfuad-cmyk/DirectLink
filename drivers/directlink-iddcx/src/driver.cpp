// DirectLink UMDF 2 Indirect Display Driver (IddCx 1.4+) Entry Scaffold
// Requires WDK + IddCx headers to compile via `cargo xtask build-driver`.
// Supports headless/client-matched virtual monitors and Privacy Mode topology restoration.
#include <windows.h>
#include <wdf.h>
#include <IddCx.h>
#include "../include/iddcx_ioctl.h"

extern "C" NTSTATUS DriverEntry(
    _In_ PDRIVER_OBJECT DriverObject,
    _In_ PUNICODE_STRING RegistryPath
) {
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, WDF_NO_EVENT_CALLBACK);
    return WdfDriverCreate(DriverObject, RegistryPath, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}
