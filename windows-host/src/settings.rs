//! Persistent host settings (%LOCALAPPDATA%\sill-host\settings.json).

use crate::identity::{data_dir, write_atomic};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    #[serde(rename = "maxFPS")]
    pub max_fps: u32,
    pub bitrate: u64,
    #[serde(rename = "captureScale")]
    pub capture_scale: f64,
    #[serde(rename = "prioritizeSpeed")]
    pub prioritize_speed: bool,
    #[serde(rename = "virtualDisplay")]
    pub virtual_display: bool,
    pub paused: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_fps: 60,
            bitrate: 40_000_000,
            capture_scale: 2.0,
            prioritize_speed: false,
            virtual_display: false,
            paused: false,
        }
    }
}

impl Settings {
    fn path() -> PathBuf {
        data_dir().join("settings.json")
    }

    pub fn load() -> Self {
        std::fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(b) = serde_json::to_vec_pretty(self) {
            let _ = write_atomic(&Self::path(), &b);
        }
    }
}
