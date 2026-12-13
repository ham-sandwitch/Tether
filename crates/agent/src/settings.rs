//! Device-wide settings, stored as `settings.json`.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Name other devices see.
    pub device_name: String,
    /// Where received files are saved.
    pub download_dir: PathBuf,
    /// Notifications from these apps are not forwarded (matched by app name, case-insensitive).
    pub muted_apps: Vec<String>,
    /// Remote desktop frame rate.
    pub remote_fps: u32,
    /// Files copied on another computer are fetched for pasting up to this
    /// many megabytes per copy.
    pub clipboard_files_max_mb: u32,
    /// Files dragged to a screen edge go to the other computer (shared
    /// keyboard & mouse).
    pub drag_files: bool,
    /// Shared keyboard & mouse: a key that must be held to cross the edge.
    pub kvm_cross_modifier: tether_kvm::CrossModifier,
    /// Shared keyboard & mouse: the last few pixels by each corner don't cross.
    pub kvm_block_corners: bool,
    /// Shared keyboard & mouse: no crossing while a full-screen app is in front.
    pub kvm_fullscreen_guard: bool,
    /// Keep this computer's screen on while another computer views or
    /// controls it.
    pub keep_awake: bool,
    /// Mac laptops: keep running with the lid closed while another computer
    /// is connected, showing it a virtual screen the size of its window.
    /// Needs a one-time admin password (see `tether_system::install_sleep_switch`).
    pub lid_closed_mode: bool,
    /// Send this computer's sound along with its screen.
    pub share_audio: bool,
    /// Play the other computer's sound while viewing it.
    pub play_remote_audio: bool,
    /// Run when another computer's keyboard and mouse take over this one.
    pub on_kvm_enter: String,
    /// Run when they go back.
    pub on_kvm_leave: String,
}

fn default_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| {
            std::process::Command::new("scutil")
                .args(["--get", "ComputerName"])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
        .unwrap_or_else(|| "My computer".into())
}

impl Default for Settings {
    fn default() -> Self {
        let download_dir = directories::UserDirs::new()
            .and_then(|u| u.download_dir().map(|d| d.join("Tether")))
            .unwrap_or_else(|| std::env::temp_dir().join("Tether"));
        Self {
            device_name: default_name(),
            download_dir,
            muted_apps: Vec::new(),
            remote_fps: 30,
            clipboard_files_max_mb: 500,
            drag_files: true,
            kvm_cross_modifier: Default::default(),
            kvm_block_corners: false,
            kvm_fullscreen_guard: true,
            keep_awake: true,
            lid_closed_mode: false,
            share_audio: true,
            play_remote_audio: true,
            on_kvm_enter: String::new(),
            on_kvm_leave: String::new(),
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn is_muted(&self, app: &str) -> bool {
        self.muted_apps.iter().any(|m| m.eq_ignore_ascii_case(app))
    }
}
