//! Persistent user configuration for DirectLink (`config.json` in `session::config_dir()`).

use std::path::{Path, PathBuf};

use directlink_proto::{Capabilities, ImePipelineMode};
use serde::{Deserialize, Serialize};

/// Largest picture the client asks the host for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamResolution {
    Res1080p,
    Res1440p,
    Res4k,
}

impl StreamResolution {
    pub const ALL: [Self; 3] = [Self::Res1080p, Self::Res1440p, Self::Res4k];

    pub fn dimensions(self) -> (u16, u16) {
        match self {
            Self::Res1080p => (1920, 1080),
            Self::Res1440p => (2560, 1440),
            Self::Res4k => (3840, 2160),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Res1080p => "1080p",
            Self::Res1440p => "1440p",
            Self::Res4k => "4K",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Appearance {
    System,
    Light,
    Dark,
}

/// Persistent DirectLink application settings. Missing fields take their default, so older files
/// keep loading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Name shown to other computers.
    pub device_name: String,
    /// Allow connections to this PC whenever DirectLink runs.
    pub unattended_enabled: bool,
    /// UDP port of the host endpoint.
    pub listen_port: u16,
    /// Turn unknown computers away. When false, ask the person at this PC.
    pub trusted_only_unattended: bool,
    /// What connected computers may do here (`Capabilities` bits).
    pub permissions: u32,
    pub resolution: StreamResolution,
    pub max_bitrate_mbps: u16,
    pub play_audio: bool,
    pub sync_clipboard: bool,
    /// Send Alt+Tab, the Windows key and similar to the other PC while in full screen.
    pub system_keys_fullscreen: bool,
    pub keyboard_mode: ImePipelineMode,
    /// On a Mac: the Command key acts as Ctrl on the other PC. Otherwise it is the Windows key.
    pub command_is_ctrl: bool,
    pub appearance: Appearance,
    /// The "still running in the tray" notice has been shown.
    pub tray_hint_shown: bool,
}

/// The name the user gave this computer.
fn computer_name() -> String {
    #[cfg(target_os = "macos")]
    let (name, fallback) = (
        std::process::Command::new("/usr/sbin/scutil")
            .args(["--get", "ComputerName"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_owned()),
        "Mac",
    );
    #[cfg(not(target_os = "macos"))]
    let (name, fallback) = (std::env::var("COMPUTERNAME").ok(), "Windows-PC");
    name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| fallback.to_owned())
}

impl Default for AppConfig {
    fn default() -> Self {
        let device_name = computer_name();
        Self {
            device_name,
            unattended_enabled: false,
            listen_port: 44330,
            trusted_only_unattended: true,
            permissions: Capabilities::TRUSTED_FULL.bits(),
            resolution: StreamResolution::Res1440p,
            max_bitrate_mbps: 100,
            play_audio: true,
            sync_clipboard: true,
            system_keys_fullscreen: true,
            keyboard_mode: ImePipelineMode::HostHardwareScancode,
            command_is_ctrl: true,
            appearance: Appearance::System,
            tray_hint_shown: false,
        }
    }
}

impl AppConfig {
    pub fn load_or_default(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("config.tmp");
        std::fs::write(&tmp, &json).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn default_path(config_dir: &Path) -> PathBuf {
        config_dir.join("config.json")
    }

    pub fn capabilities(&self) -> Capabilities {
        Capabilities::from_bits_truncate(self.permissions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_from_an_older_version_keeps_its_values() {
        let old = r#"{"device_name":"Desk","unattended_enabled":true,"listen_port":5000,"trusted_only_unattended":true}"#;
        let cfg: AppConfig = serde_json::from_str(old).expect("loads");
        assert!(cfg.unattended_enabled && cfg.listen_port == 5000 && cfg.device_name == "Desk");
        assert_eq!(cfg.capabilities(), Capabilities::TRUSTED_FULL);
        assert!(cfg.play_audio);
    }
}
