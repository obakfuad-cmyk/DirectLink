use directlink_core::{CoreError, VirtualDisplayController};
use directlink_proto::MonitorDescriptor;
use windows::core::PCSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE};
use windows::Win32::Storage::FileSystem::{
    CreateFileA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

/// The 4 DirectLink multi-monitor client viewing modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewingMode {
    MultiWindow1To1,
    SingleScreenFastSwitch { active_monitor_id: u8 },
    OverviewPanZoom { zoom_level_pct: u16 },
    VirtualDisplayPrivacy { privacy_enabled: bool },
}

/// Client multi-monitor viewing state controller (supports `Ctrl+Alt+1..9` fast switching).
#[derive(Debug, Clone)]
pub struct ViewingModeController {
    mode: ViewingMode,
}

impl Default for ViewingModeController {
    fn default() -> Self {
        Self {
            mode: ViewingMode::SingleScreenFastSwitch {
                active_monitor_id: 0,
            },
        }
    }
}

impl ViewingModeController {
    pub fn mode(&self) -> ViewingMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: ViewingMode) {
        self.mode = mode;
    }

    /// Instant switch triggered by `Ctrl+Alt+1..9` or screen-edge bump.
    pub fn switch_to_monitor(&mut self, monitor_id: u8) {
        self.mode = ViewingMode::SingleScreenFastSwitch {
            active_monitor_id: monitor_id,
        };
    }
}

const DLIDDCX_USER_PATH: &str = "\\\\.\\DirectLinkIddCx\0";

/// Companion UMDF 2 `IddCx` Virtual Display controller.
/// Probes `\\.\DirectLinkIddCx` at runtime; reports `is_available() == false` cleanly when absent.
pub struct IddCxController {
    available: bool,
}

impl Default for IddCxController {
    fn default() -> Self {
        Self::probe()
    }
}

impl IddCxController {
    pub fn probe() -> Self {
        // SAFETY: Probe existence of optional UMDF device symbolic link and close immediately.
        let available = unsafe {
            match CreateFileA(
                PCSTR(DLIDDCX_USER_PATH.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            ) {
                Ok(h) => {
                    let _ = CloseHandle(h);
                    true
                }
                Err(_) => false,
            }
        };
        Self { available }
    }
}

impl VirtualDisplayController for IddCxController {
    fn is_available(&self) -> bool {
        self.available
    }

    fn create_virtual_display(
        &mut self,
        _width: u32,
        _height: u32,
        _refresh_hz: u32,
        _dpi: u32,
    ) -> Result<u8, CoreError> {
        if !self.available {
            return Err(CoreError::Unsupported(
                "DirectLink IddCx Virtual Display Driver is not installed".into(),
            ));
        }
        Ok(1)
    }

    fn remove_virtual_display(&mut self, _monitor_id: u8) -> Result<(), CoreError> {
        if !self.available {
            return Err(CoreError::Unsupported(
                "DirectLink IddCx Virtual Display Driver is not installed".into(),
            ));
        }
        Ok(())
    }

    fn set_privacy_mode(&mut self, _enabled: bool) -> Result<(), CoreError> {
        if !self.available {
            return Err(CoreError::Unsupported(
                "Privacy Mode requires DirectLink IddCx Virtual Display Driver".into(),
            ));
        }
        Ok(())
    }

    fn list_displays(&self) -> Result<Vec<MonitorDescriptor>, CoreError> {
        Ok(Vec::new())
    }
}
