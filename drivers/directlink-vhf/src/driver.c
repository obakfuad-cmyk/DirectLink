/*++
 * DirectLink KMDF Virtual HID Framework (VHF) Composite Driver
 *
 * Includes mandatory EvtFileCleanup + 500 ms WdfTimer deadman watchdog so
 * disconnects, crashes, or stalls NEVER leave stuck keys or buttons on the Host.
 --*/
#include <ntddk.h>
#include <wdf.h>
#include <vhf.h>
#include "../include/vhf_ioctl.h"
#include "descriptors.h"

typedef struct _DLVHF_DEVICE_CTX {
    VHFHANDLE           VhfHandle;
    WDFTIMER            WatchdogTimer;
    WDFSPINLOCK         StateLock;
    LARGE_INTEGER       LastInputTick100ns;
    BOOLEAN             AnyInputDepressed;
    DLVHF_RUMBLE_REPORT Rumble[DLVHF_MAX_GAMEPADS];
} DLVHF_DEVICE_CTX, *PDLVHF_DEVICE_CTX;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DLVHF_DEVICE_CTX, DlVhfGetCtx)

DRIVER_INITIALIZE DriverEntry;
EVT_WDF_DRIVER_DEVICE_ADD DlVhfEvtDeviceAdd;
EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL DlVhfEvtIoDeviceControl;
EVT_WDF_FILE_CLEANUP DlVhfEvtFileCleanup;
EVT_WDF_TIMER DlVhfEvtWatchdogTimer;

static NTSTATUS SubmitAllUpReports(_In_ PDLVHF_DEVICE_CTX ctx) {
    DLVHF_KEYBOARD_REPORT kbd;
    DLVHF_MOUSE_REPORT mouse;
    HID_XFER_PACKET pkt;
    NTSTATUS status;

    RtlZeroMemory(&kbd, sizeof(kbd));
    kbd.ReportId = 1;
    pkt.reportBuffer = (PUCHAR)&kbd;
    pkt.reportBufferLen = sizeof(kbd);
    pkt.reportId = 1;
    status = VhfReadReportSubmit(ctx->VhfHandle, &pkt);

    RtlZeroMemory(&mouse, sizeof(mouse));
    mouse.ReportId = 2;
    pkt.reportBuffer = (PUCHAR)&mouse;
    pkt.reportBufferLen = sizeof(mouse);
    pkt.reportId = 2;
    (void)VhfReadReportSubmit(ctx->VhfHandle, &pkt);

    for (UINT8 slot = 0; slot < DLVHF_MAX_GAMEPADS; ++slot) {
        DLVHF_GAMEPAD_REPORT pad;
        RtlZeroMemory(&pad, sizeof(pad));
        pad.ReportId = 3;
        pad.Slot = slot;
        pkt.reportBuffer = (PUCHAR)&pad;
        pkt.reportBufferLen = sizeof(pad);
        pkt.reportId = 3;
        (void)VhfReadReportSubmit(ctx->VhfHandle, &pkt);
    }

    ctx->AnyInputDepressed = FALSE;
    return status;
}

VOID DlVhfEvtFileCleanup(_In_ WDFFILEOBJECT FileObject) {
    WDFDEVICE device = WdfFileObjectGetDevice(FileObject);
    PDLVHF_DEVICE_CTX ctx = DlVhfGetCtx(device);
    /* Mandatory crash/disconnect safety: release every held key/button immediately. */
    WdfSpinLockAcquire(ctx->StateLock);
    (void)SubmitAllUpReports(ctx);
    WdfSpinLockRelease(ctx->StateLock);
}

VOID DlVhfEvtWatchdogTimer(_In_ WDFTIMER Timer) {
    WDFDEVICE device = WdfTimerGetParentObject(Timer);
    PDLVHF_DEVICE_CTX ctx = DlVhfGetCtx(device);
    LARGE_INTEGER now;
    KeQueryTickCount(&now);
    ULONG timeInc = KeQueryTimeIncrement();

    WdfSpinLockAcquire(ctx->StateLock);
    if (ctx->AnyInputDepressed) {
        LONGLONG elapsed100ns = (now.QuadPart - ctx->LastInputTick100ns.QuadPart) * (LONGLONG)timeInc;
        if (elapsed100ns >= (LONGLONG)DLVHF_WATCHDOG_TIMEOUT_MS * 10000LL) {
            (void)SubmitAllUpReports(ctx);
        }
    }
    WdfSpinLockRelease(ctx->StateLock);
}

VOID DlVhfEvtIoDeviceControl(
    _In_ WDFQUEUE Queue,
    _In_ WDFREQUEST Request,
    _In_ size_t OutputBufferLength,
    _In_ size_t InputBufferLength,
    _In_ ULONG IoControlCode
) {
    WDFDEVICE device = WdfIoQueueGetDevice(Queue);
    PDLVHF_DEVICE_CTX ctx = DlVhfGetCtx(device);
    NTSTATUS status = STATUS_INVALID_DEVICE_REQUEST;
    PVOID inBuf = NULL;
    PVOID outBuf = NULL;
    size_t bytesReturned = 0;

    UNREFERENCED_PARAMETER(OutputBufferLength);

    switch (IoControlCode) {
    case IOCTL_DLVHF_SUBMIT_KEYBOARD: {
        if (InputBufferLength != sizeof(DLVHF_KEYBOARD_REPORT)) {
            status = STATUS_INVALID_BUFFER_SIZE;
            break;
        }
        status = WdfRequestRetrieveInputBuffer(Request, sizeof(DLVHF_KEYBOARD_REPORT), &inBuf, NULL);
        if (NT_SUCCESS(status)) {
            HID_XFER_PACKET pkt = { (PUCHAR)inBuf, sizeof(DLVHF_KEYBOARD_REPORT), 1 };
            status = VhfReadReportSubmit(ctx->VhfHandle, &pkt);
            WdfSpinLockAcquire(ctx->StateLock);
            KeQueryTickCount(&ctx->LastInputTick100ns);
            ctx->AnyInputDepressed = TRUE;
            WdfSpinLockRelease(ctx->StateLock);
        }
        break;
    }
    case IOCTL_DLVHF_SUBMIT_MOUSE: {
        if (InputBufferLength != sizeof(DLVHF_MOUSE_REPORT)) {
            status = STATUS_INVALID_BUFFER_SIZE;
            break;
        }
        status = WdfRequestRetrieveInputBuffer(Request, sizeof(DLVHF_MOUSE_REPORT), &inBuf, NULL);
        if (NT_SUCCESS(status)) {
            HID_XFER_PACKET pkt = { (PUCHAR)inBuf, sizeof(DLVHF_MOUSE_REPORT), 2 };
            status = VhfReadReportSubmit(ctx->VhfHandle, &pkt);
            WdfSpinLockAcquire(ctx->StateLock);
            KeQueryTickCount(&ctx->LastInputTick100ns);
            WdfSpinLockRelease(ctx->StateLock);
        }
        break;
    }
    case IOCTL_DLVHF_SUBMIT_GAMEPAD: {
        if (InputBufferLength != sizeof(DLVHF_GAMEPAD_REPORT)) {
            status = STATUS_INVALID_BUFFER_SIZE;
            break;
        }
        status = WdfRequestRetrieveInputBuffer(Request, sizeof(DLVHF_GAMEPAD_REPORT), &inBuf, NULL);
        if (NT_SUCCESS(status)) {
            HID_XFER_PACKET pkt = { (PUCHAR)inBuf, sizeof(DLVHF_GAMEPAD_REPORT), 3 };
            status = VhfReadReportSubmit(ctx->VhfHandle, &pkt);
            WdfSpinLockAcquire(ctx->StateLock);
            KeQueryTickCount(&ctx->LastInputTick100ns);
            ctx->AnyInputDepressed = TRUE;
            WdfSpinLockRelease(ctx->StateLock);
        }
        break;
    }
    case IOCTL_DLVHF_GET_RUMBLE: {
        status = WdfRequestRetrieveOutputBuffer(Request, sizeof(DLVHF_RUMBLE_REPORT), &outBuf, NULL);
        if (NT_SUCCESS(status)) {
            RtlCopyMemory(outBuf, &ctx->Rumble[0], sizeof(DLVHF_RUMBLE_REPORT));
            bytesReturned = sizeof(DLVHF_RUMBLE_REPORT);
        }
        break;
    }
    case IOCTL_DLVHF_KEEPALIVE: {
        WdfSpinLockAcquire(ctx->StateLock);
        KeQueryTickCount(&ctx->LastInputTick100ns);
        WdfSpinLockRelease(ctx->StateLock);
        status = STATUS_SUCCESS;
        break;
    }
    case IOCTL_DLVHF_RELEASE_ALL: {
        WdfSpinLockAcquire(ctx->StateLock);
        status = SubmitAllUpReports(ctx);
        WdfSpinLockRelease(ctx->StateLock);
        break;
    }
    default:
        break;
    }

    WdfRequestCompleteWithInformation(Request, status, bytesReturned);
}

NTSTATUS DlVhfEvtDeviceAdd(_In_ WDFDRIVER Driver, _Inout_ PWDFDEVICE_INIT DeviceInit) {
    NTSTATUS status;
    WDF_OBJECT_ATTRIBUTES attrs;
    WDF_FILEOBJECT_CONFIG fileCfg;
    WDF_IO_QUEUE_CONFIG qCfg;
    WDF_TIMER_CONFIG timerCfg;
    VHF_CONFIG vhfCfg;
    WDFDEVICE device;
    PDLVHF_DEVICE_CTX ctx;
    DECLARE_CONST_UNICODE_STRING(sddl, DLVHF_SDDL);
    DECLARE_CONST_UNICODE_STRING(symLink, DLVHF_DOS_DEVICE_NAME);

    UNREFERENCED_PARAMETER(Driver);

    status = WdfDeviceInitAssignSDDLString(DeviceInit, &sddl);
    if (!NT_SUCCESS(status)) return status;

    WDF_FILEOBJECT_CONFIG_INIT(&fileCfg, WDF_NO_EVENT_CALLBACK, WDF_NO_EVENT_CALLBACK, DlVhfEvtFileCleanup);
    WdfDeviceInitSetFileObjectConfig(DeviceInit, &fileCfg, WDF_NO_OBJECT_ATTRIBUTES);

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, DLVHF_DEVICE_CTX);
    status = WdfDeviceCreate(&DeviceInit, &attrs, &device);
    if (!NT_SUCCESS(status)) return status;

    ctx = DlVhfGetCtx(device);
    RtlZeroMemory(ctx, sizeof(*ctx));

    status = WdfSpinLockCreate(WDF_NO_OBJECT_ATTRIBUTES, &ctx->StateLock);
    if (!NT_SUCCESS(status)) return status;

    VHF_CONFIG_INIT(
        &vhfCfg,
        WdfDeviceWdmGetDeviceObject(device),
        sizeof(g_DirectLinkHidReportDescriptor),
        (PUCHAR)g_DirectLinkHidReportDescriptor
    );
    vhfCfg.VendorID = 0x1209; /* pid.codes open-source test VID */
    vhfCfg.ProductID = 0xD110;
    vhfCfg.VersionNumber = 0x0100;
    vhfCfg.VhfClientContext = ctx;

    status = VhfCreate(&vhfCfg, &ctx->VhfHandle);
    if (!NT_SUCCESS(status)) return status;
    status = VhfStart(ctx->VhfHandle);
    if (!NT_SUCCESS(status)) return status;

    status = WdfDeviceCreateSymbolicLink(device, &symLink);
    if (!NT_SUCCESS(status)) return status;

    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&qCfg, WdfIoQueueDispatchSequential);
    qCfg.EvtIoDeviceControl = DlVhfEvtIoDeviceControl;
    status = WdfIoQueueCreate(device, &qCfg, WDF_NO_OBJECT_ATTRIBUTES, WDF_NO_HANDLE);
    if (!NT_SUCCESS(status)) return status;

    /* 100 ms periodic poll checking the 500 ms stuck-key deadman watchdog */
    WDF_TIMER_CONFIG_INIT_PERIODIC(&timerCfg, DlVhfEvtWatchdogTimer, 100);
    WDF_OBJECT_ATTRIBUTES_INIT(&attrs);
    attrs.ParentObject = device;
    status = WdfTimerCreate(&timerCfg, &attrs, &ctx->WatchdogTimer);
    if (!NT_SUCCESS(status)) return status;
    WdfTimerStart(ctx->WatchdogTimer, WDF_REL_TIMEOUT_IN_MS(100));

    return STATUS_SUCCESS;
}

NTSTATUS DriverEntry(_In_ PDRIVER_OBJECT DriverObject, _In_ PUNICODE_STRING RegistryPath) {
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, DlVhfEvtDeviceAdd);
    return WdfDriverCreate(DriverObject, RegistryPath, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}
