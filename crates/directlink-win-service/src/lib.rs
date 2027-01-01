//! DirectLink unattended access helpers:
//! - Zero-admin per-user Windows auto-start (`HKCU\...\Run\DirectLinkHost`)
//! - Optional elevated pre-login Windows Service (`DirectLinkSvc`)
//! - Session-0 / Winlogon Secure Desktop detection

use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    CloseServiceHandle, CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW,
    SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SERVICE_AUTO_START, SERVICE_ERROR_NORMAL,
    SERVICE_QUERY_STATUS, SERVICE_WIN32_OWN_PROCESS,
};

const DELETE_ACCESS_RIGHT: u32 = 0x0001_0000;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS, UOI_NAME,
};

/// Service identifier registered when installing optional Secure Desktop support.
pub const SERVICE_NAME: &str = "DirectLinkSvc";

/// Registry Run key value name for zero-admin unattended auto-start.
pub const AUTOSTART_VALUE_NAME: &str = "DirectLinkHost";

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Format the command line launched at Windows sign-in for unattended hosting.
pub fn format_autostart_command(exe_path: &Path) -> String {
    format!("\"{}\" --unattended", exe_path.display())
}

/// Format the command line registered with the Windows Service Control Manager.
pub fn format_service_command(cli_exe_path: &Path) -> String {
    format!("\"{}\" host --unattended", cli_exe_path.display())
}

/// Query whether zero-admin per-user auto-start (`HKCU\...\Run\DirectLinkHost`) is enabled.
pub fn is_autostart_enabled() -> bool {
    let subkey = to_wide_null(RUN_SUBKEY);
    let val_name = to_wide_null(AUTOSTART_VALUE_NAME);
    let mut hkey = HKEY::default();
    // SAFETY: Balanced RegOpenKeyExW / RegCloseKey with valid null-terminated strings.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let res = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            None,
            None,
            None,
        );
        let _ = RegCloseKey(hkey);
        res.is_ok()
    }
}

/// Enable or disable zero-admin per-user auto-start on Windows sign-in.
pub fn set_autostart_enabled(exe_path: &Path, enabled: bool) -> Result<(), String> {
    let subkey = to_wide_null(RUN_SUBKEY);
    let val_name = to_wide_null(AUTOSTART_VALUE_NAME);
    let mut hkey = HKEY::default();

    // SAFETY: Balanced RegCreateKeyExW / RegCloseKey; all string/byte buffers valid for call duration.
    unsafe {
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if rc.is_err() {
            return Err(format!("failed to open HKCU Run key: {rc:?}"));
        }

        let op_res = if enabled {
            let cmd = format_autostart_command(exe_path);
            let wide_cmd = to_wide_null(&cmd);
            let byte_slice = std::slice::from_raw_parts(
                wide_cmd.as_ptr().cast::<u8>(),
                wide_cmd.len() * std::mem::size_of::<u16>(),
            );
            let set_rc = RegSetValueExW(
                hkey,
                PCWSTR(val_name.as_ptr()),
                0,
                REG_SZ,
                Some(byte_slice),
            );
            if set_rc.is_ok() {
                Ok(())
            } else {
                Err(format!("failed to write Run value: {set_rc:?}"))
            }
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            Ok(())
        };
        let _ = RegCloseKey(hkey);
        op_res
    }
}

/// Install `DirectLinkSvc` as an auto-start Windows Service (requires Administrator elevation).
pub fn install_windows_service(cli_exe_path: &Path) -> Result<(), String> {
    let svc_name = to_wide_null(SERVICE_NAME);
    let display = to_wide_null("DirectLink Unattended Host Service");
    let bin_path = to_wide_null(&format_service_command(cli_exe_path));

    // SAFETY: Balanced OpenSCManagerW / CreateServiceW / CloseServiceHandle calls.
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CREATE_SERVICE)
            .map_err(|e| format!("Administrator privileges required to install service: {e}"))?;
        let svc_res = CreateServiceW(
            scm,
            PCWSTR(svc_name.as_ptr()),
            PCWSTR(display.as_ptr()),
            SERVICE_QUERY_STATUS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(bin_path.as_ptr()),
            None,
            None,
            None,
            None,
            None,
        );
        match svc_res {
            Ok(svc) => {
                let _ = CloseServiceHandle(svc);
                let _ = CloseServiceHandle(scm);
                Ok(())
            }
            Err(e) => {
                let _ = CloseServiceHandle(scm);
                Err(format!("CreateServiceW failed: {e}"))
            }
        }
    }
}

/// Uninstall `DirectLinkSvc` from the Service Control Manager (requires Administrator elevation).
pub fn uninstall_windows_service() -> Result<(), String> {
    let svc_name = to_wide_null(SERVICE_NAME);
    // SAFETY: Balanced OpenSCManagerW / OpenServiceW / DeleteService / CloseServiceHandle calls.
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT)
            .map_err(|e| format!("Administrator privileges required to uninstall service: {e}"))?;
        let svc = OpenServiceW(scm, PCWSTR(svc_name.as_ptr()), DELETE_ACCESS_RIGHT).map_err(|e| {
            let _ = CloseServiceHandle(scm);
            format!("OpenServiceW failed: {e}")
        })?;
        let del_res = DeleteService(svc);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        del_res.map_err(|e| format!("DeleteService failed: {e}"))
    }
}

/// Classify whether a Windows desktop name represents a Secure Desktop (UAC / Lock Screen).
pub fn is_secure_desktop_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("Winlogon") || name.eq_ignore_ascii_case("Screen-saver")
}

/// Query the active physical console session ID.
pub fn active_console_session_id() -> u32 {
    // SAFETY: WTSGetActiveConsoleSessionId takes no arguments and cannot fail dangerously.
    unsafe { WTSGetActiveConsoleSessionId() }
}

/// Query the current input desktop name (e.g. `"Default"` vs `"Winlogon"`).
pub fn query_input_desktop_name() -> Option<String> {
    // SAFETY: OpenInputDesktop/CloseDesktop balanced properly; buffer sized explicitly.
    unsafe {
        let desk = OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS).ok()?;
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
        .is_ok();
        let _ = CloseDesktop(desk);
        if !ok {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }
}

/// Check if the Service Control Manager currently has `DirectLinkSvc` installed.
pub fn is_service_installed() -> bool {
    let wide = to_wide_null(SERVICE_NAME);
    // SAFETY: Balanced OpenSCManagerW / OpenServiceW / CloseServiceHandle calls.
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return false;
        };
        let installed = match OpenServiceW(scm, PCWSTR(wide.as_ptr()), SERVICE_QUERY_STATUS) {
            Ok(svc) => {
                let _ = CloseServiceHandle(svc);
                true
            }
            Err(_) => false,
        };
        let _ = CloseServiceHandle(scm);
        installed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_desktop_name_classification() {
        assert!(is_secure_desktop_name("Winlogon"));
        assert!(is_secure_desktop_name("winlogon"));
        assert!(is_secure_desktop_name("Screen-saver"));
        assert!(!is_secure_desktop_name("Default"));
    }

    #[test]
    fn autostart_and_service_command_formatting() {
        let gui = Path::new("C:\\Program Files\\DirectLink\\DirectLink.exe");
        assert_eq!(
            format_autostart_command(gui),
            "\"C:\\Program Files\\DirectLink\\DirectLink.exe\" --unattended"
        );
        let cli = Path::new("C:\\Program Files\\DirectLink\\directlink-cli.exe");
        assert_eq!(
            format_service_command(cli),
            "\"C:\\Program Files\\DirectLink\\directlink-cli.exe\" host --unattended"
        );
    }

    #[test]
    fn session_autostart_and_service_queries_do_not_panic() {
        let _sid = active_console_session_id();
        let _name = query_input_desktop_name();
        let _installed = is_service_installed();
        let _autostart = is_autostart_enabled();
    }
}
