/*++
 * DirectLink IddCx 1.4+ UMDF 2 Virtual Display Driver IOCTL Contract
 * Control device path: \\.\DirectLinkIddCx
 --*/
#ifndef DIRECTLINK_IDDCX_IOCTL_H
#define DIRECTLINK_IDDCX_IOCTL_H

#define DLIDDCX_USER_PATH "\\\\.\\DirectLinkIddCx"
#define FILE_DEVICE_DLIDDCX 0x8001

#define IOCTL_DLIDDCX_ADD_MONITOR \
    CTL_CODE(FILE_DEVICE_DLIDDCX, 0x900, METHOD_BUFFERED, FILE_WRITE_DATA)
#define IOCTL_DLIDDCX_REMOVE_MONITOR \
    CTL_CODE(FILE_DEVICE_DLIDDCX, 0x901, METHOD_BUFFERED, FILE_WRITE_DATA)
#define IOCTL_DLIDDCX_SET_PRIVACY_MODE \
    CTL_CODE(FILE_DEVICE_DLIDDCX, 0x902, METHOD_BUFFERED, FILE_WRITE_DATA)

#pragma pack(push, 1)
typedef struct _DLIDDCX_ADD_MONITOR_REQ {
    unsigned int Width;
    unsigned int Height;
    unsigned int RefreshHz;
    unsigned int Dpi;
} DLIDDCX_ADD_MONITOR_REQ;

typedef struct _DLIDDCX_ADD_MONITOR_RESP {
    unsigned char MonitorId;
} DLIDDCX_ADD_MONITOR_RESP;
#pragma pack(pop)

#endif /* DIRECTLINK_IDDCX_IOCTL_H */
