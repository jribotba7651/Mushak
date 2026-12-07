//! Look-and-feel preferences for the settings window.
//!
//! Deliberately *not* part of `config.toml`. The resident process watches that
//! file's mtime and reacts to any change by re-sending `ApplyDeviceConfig` +
//! `ApplyControlDiverts` to the mouse — so persisting the theme there would
//! push HID++ traffic to the device every time someone toggled dark/light.
//! This file is owned by the settings process alone.

use super::theme::{Accent, Theme};
use crate::config::app_dir;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct UiPrefs {
    pub theme: Theme,
    pub accent: Accent,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub button_names: std::collections::BTreeMap<String, String>,
    /// Where the window was when last moved, resized or closed. `None` until
    /// the user first changes it, so a fresh install opens exactly as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowGeometry>,
}

/// The settings window's normal (not maximised) outer rect, and whether it was
/// maximised over it.
///
/// Stored in *physical* pixels, in virtual-screen coordinates, together with
/// the DPI they were measured at. Positions cannot sensibly be logical points:
/// with per-monitor DPI there is no single logical space spanning monitors at
/// different scales, and Win32 hands out physical pixels anyway. The DPI is
/// that of the canvas (miniquad's `dpi_scale()`, fixed per run), so if the
/// display scale changed between runs the size is rescaled and the window keeps
/// its size in points, which is what Ply lays out against.
///
/// Every field defaults, so a table with *missing* fields cannot make the rest
/// of `ui.toml` (theme, button names) fail to load. A wrongly typed value (say
/// `x = "left"`) still fails the whole file, as it would for any other field.
/// Out-of-range numbers parse but are rejected when the window is restored.
#[derive(Serialize, Deserialize, Default, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(default)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub dpi: u32,
    pub maximized: bool,
}

fn path() -> Option<PathBuf> {
    app_dir().ok().map(|d| d.join("ui.toml"))
}

impl UiPrefs {
    pub fn load() -> Self {
        let Some(p) = path() else {
            return Self::default();
        };
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Write via a temporary file and rename it over `ui.toml`, so a crash or
    /// the process being killed mid-write (more likely now that the window
    /// geometry is saved in the background) cannot leave a truncated file
    /// that loads as all defaults. `rename` replaces the destination
    /// atomically on NTFS (`MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`).
    pub fn try_save(&self) -> anyhow::Result<()> {
        let dest = path().ok_or_else(|| anyhow::anyhow!("Could not locate the settings folder"))?;
        let tmp = dest.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    pub fn save(&self) {
        if let Err(e) = self.try_save() {
            tracing::warn!("saving ui prefs failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_without_window_geometry_still_load() {
        let prefs: UiPrefs = toml::from_str("theme = \"light\"\n").unwrap();
        assert!(prefs.window.is_none());
    }

    #[test]
    fn window_geometry_round_trips() {
        let prefs = UiPrefs {
            window: Some(WindowGeometry {
                x: -1200,
                y: 40,
                width: 968,
                height: 668,
                dpi: 144,
                maximized: true,
            }),
            ..Default::default()
        };
        let text = toml::to_string_pretty(&prefs).unwrap();
        let back: UiPrefs = toml::from_str(&text).unwrap();
        assert_eq!(back.window, prefs.window);
    }

    #[test]
    fn partial_window_table_keeps_other_prefs() {
        let prefs: UiPrefs = toml::from_str("theme = \"light\"\n[window]\nx = 5\n").unwrap();
        assert!(matches!(prefs.theme, Theme::Light));
        assert_eq!(prefs.window.unwrap().width, 0);
    }
}
