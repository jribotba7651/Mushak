//! Settings window (runs as the `--settings` subprocess). This process owns no
//! hooks, HID handle, or tray — it only edits `config.toml` and reads live
//! device status from the status file the resident process publishes. Keeping
//! the GPU-backed GUI out of the always-resident process is what keeps idle RAM
//! low.

mod actions;
mod buttons;
mod chrome;
mod device_tab;
mod fonts;
mod gestures_tab;
mod icons;
mod mouse_view;
mod picker;
mod profiles_tab;
mod scroll;
#[cfg(debug_assertions)]
mod smoke;
mod theme;
mod uiprefs;
mod widgets;

use crate::config::{Action, Config, Modifier};
use crate::statusfile::{self, SharedStatus};
use crate::{conflicts, state};
use conflicts::KillOutcome;
use ply_engine::prelude::*;
use std::time::{Duration, Instant};
use theme::{Palette, Theme};
use uiprefs::{UiPrefs, WindowGeometry};
use widgets::Ui2;

#[cfg(debug_assertions)]
pub fn run_ui_smoke() {
    smoke::run();
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Buttons,
    Gestures,
    Profiles,
    Device,
}

impl Section {
    fn available(self, device: &crate::hidpp::device::DeviceStatus) -> bool {
        match self {
            // Gesture actions are saved software mappings and can be edited offline.
            Self::Gestures => !device.connected || device.capabilities.gestures,
            Self::Buttons => {
                !device.connected
                    || scroll::available(device)
                    || !device.capabilities.buttons.is_empty()
                    || device.capabilities.gestures
            }
            _ => true,
        }
    }
    const ALL: [Section; 4] = [
        Section::Device,
        Section::Profiles,
        Section::Buttons,
        Section::Gestures,
    ];
    fn label(self) -> &'static str {
        match self {
            Section::Buttons => "Mouse controls",
            Section::Gestures => "Gestures",
            Section::Profiles => "Profiles",
            Section::Device => "Device",
        }
    }
    fn icon(self) -> &'static ply_engine::prelude::GraphicAsset {
        match self {
            Section::Buttons => &icons::NAV_BUTTONS,
            Section::Gestures => &icons::NAV_GESTURES,
            Section::Profiles => &icons::NAV_PROFILES,
            Section::Device => &icons::NAV_DEVICE,
        }
    }
    fn id(self) -> &'static str {
        match self {
            Section::Buttons => "nav_buttons",
            Section::Gestures => "nav_gestures",
            Section::Profiles => "nav_profiles",
            Section::Device => "nav_device",
        }
    }
}

#[derive(Clone, Copy)]
enum ResumeState {
    Idle,
    Requested { pid: u32, at: Instant },
    Failed,
    Confirmed(Instant),
}

pub struct App {
    pub section: Section,
    /// Editable working copy, persisted to config.toml on change.
    pub draft: Config,
    pub prefs: UiPrefs,
    pub pal: Palette,
    /// Selected profile for the Buttons section (0 = default, 1.. = profiles[n-1]).
    pub selected_profile: usize,
    /// "Pick a running window" countdown + target profile index.
    pub pick_deadline: Option<Instant>,
    pub pick_target: usize,
    own_exe: String,
    /// Cached conflicting-driver scan.
    pub conflict_names: Vec<String>,
    pub conflict_dismissed: bool,
    /// Result of the last "Quit Options+" press, shown in the banner.
    pub kill_outcome: Option<KillOutcome>,
    conflict_next_check: Instant,
    /// Live device status read from the resident process.
    pub device_view: SharedStatus,
    status_next_check: Instant,
    resume: ResumeState,
    show_resume_steps: Option<bool>,
    compact_diagram: bool,
    /// The OS title bar is stripped after the first frame, once the window exists.
    framed: bool,
    /// Window geometry as last written to `ui.toml` (or as placed at start-up),
    /// so only a real move, resize or maximise is ever saved.
    window_saved: Option<WindowGeometry>,
    /// A geometry change and when it was first seen, waiting for the window to
    /// hold still before it is written.
    window_pending: Option<(WindowGeometry, Instant)>,
    /// Buttons section: is the profile dropdown open?
    pub profile_menu_open: bool,
    /// Device section: is the HID++ feature list expanded?
    pub hidpp_expanded: bool,
    /// Action picker state. `None` when closed.
    pub picker: Option<PickerTarget>,
    /// A mouse marker to attach the action picker to. List pickers stay centered.
    pub picker_anchor: Option<&'static str>,
    pub picker_row_label: Option<String>,
    pub naming_button: bool,
    renaming_profile: Option<usize>,
    profile_name_error: Option<&'static str>,
    pub name_save_failed: bool,
    shortcut_editor: bool,
    picker_fresh: bool,
    pub picker_query: String,
    picker_category: usize,
    picker_dpi: [u16; 2],
    picker_speed_editor: bool,
    wheel_presets: bool,
    wheel_draft: Option<crate::config::DeviceConfig>,
    scrolling_tab: bool,
    wheel_switch: Option<(PickerTarget, &'static str)>,
    saved_notice: Option<(String, Section, usize, Instant)>,
    failed_assignment: Option<(crate::config::Action, &'static str)>,
    picker_feedback: Option<Instant>,
    pending_action: Option<crate::config::Action>,
    pub custom_mods: Vec<Modifier>,
    pub custom_key: Option<u16>,
    pub capturing_key: bool,
}

/// What the action picker is currently editing.
#[derive(Clone, PartialEq, Eq)]
pub enum PickerTarget {
    /// Slot name: back / forward / middle / control_<four-digit HID++ ID>.
    Button(String),
    /// Slot name: tap / up / down / left / right.
    Gesture(String),
}

impl PickerTarget {
    fn opens_scroll(&self, device: &crate::hidpp::device::DeviceStatus) -> bool {
        matches!(self, Self::Button(slot) if slot == "middle") && scroll::available(device)
    }

    fn can_open(&self, device: &crate::hidpp::device::DeviceStatus) -> bool {
        self.available(device) || self.opens_scroll(device)
    }

    fn available(&self, device: &crate::hidpp::device::DeviceStatus) -> bool {
        match self {
            Self::Gesture(_) => Section::Gestures.available(device),
            Self::Button(slot) if device.connected => device
                .capabilities
                .buttons
                .iter()
                .any(|button| button.slot == *slot),
            Self::Button(slot) => {
                matches!(slot.as_str(), "back" | "forward" | "middle")
                    || slot
                        .strip_prefix("control_")
                        .and_then(buttons::control_id)
                        .is_some()
            }
        }
    }
}

impl App {
    fn new() -> Self {
        let own_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|f| f.to_string_lossy().to_string()))
            .unwrap_or_default();
        let prefs = UiPrefs::load();
        App {
            section: Section::Buttons,
            draft: (*state::config()).clone(),
            pal: Palette::resolve(prefs.theme, prefs.accent),
            prefs,
            selected_profile: 0,
            pick_deadline: None,
            pick_target: 0,
            own_exe,
            conflict_names: conflicts::detect(),
            conflict_dismissed: false,
            kill_outcome: None,
            conflict_next_check: Instant::now() + Duration::from_secs(3),
            device_view: statusfile::read(),
            resume: ResumeState::Idle,
            show_resume_steps: None,
            compact_diagram: false,
            status_next_check: Instant::now() + Duration::from_millis(500),
            framed: false,
            window_saved: None,
            window_pending: None,
            profile_menu_open: false,
            hidpp_expanded: false,
            picker: None,
            picker_anchor: None,
            picker_row_label: None,
            naming_button: false,
            renaming_profile: None,
            profile_name_error: None,
            name_save_failed: false,
            shortcut_editor: false,
            picker_fresh: false,
            picker_query: String::new(),
            picker_category: 0,
            picker_dpi: [800, 1600],
            picker_speed_editor: false,
            wheel_presets: false,
            wheel_draft: None,
            scrolling_tab: false,
            wheel_switch: None,
            saved_notice: None,
            failed_assignment: None,
            picker_feedback: None,
            pending_action: None,
            custom_mods: Vec::new(),
            custom_key: None,
            capturing_key: false,
        }
    }

    pub fn profile_at(&self, idx: usize) -> Option<&crate::config::Profile> {
        if idx == 0 {
            Some(&self.draft.default_profile)
        } else {
            self.draft.profiles.get(idx - 1)
        }
    }

    /// Which profile row, if any, is waiting on a window pick.
    pub fn pick_target_index(&self) -> Option<usize> {
        self.pick_deadline.map(|_| self.pick_target)
    }

    pub fn pick_seconds_left(&self) -> u64 {
        self.pick_deadline
            .map(|d| d.saturating_duration_since(Instant::now()).as_secs() + 1)
            .unwrap_or(0)
    }

    pub fn open_picker(&mut self, target: PickerTarget) {
        // Seed the custom builder from the current binding, so reopening a
        // custom combo shows what it already is.
        let current = self.action_for(&target);
        match &current {
            crate::config::Action::Key { mods, vk }
                if actions::display(&current).kind == actions::Kind::Custom =>
            {
                self.custom_mods = mods.clone();
                self.custom_key = Some(*vk);
            }
            _ => {
                self.custom_mods.clear();
                self.custom_key = None;
            }
        }
        self.shortcut_editor = self.custom_key.is_some();
        self.picker_feedback = None;
        self.pending_action = None;
        self.saved_notice = None;
        self.wheel_presets = false;
        self.picker_speed_editor = false;
        self.picker_dpi = match current {
            Action::ChangePointerSpeed { first, second } => [first, second],
            _ => [800, 1600],
        };
        self.failed_assignment = None;
        self.wheel_switch = None;
        self.scrolling_tab = target.opens_scroll(&self.device_view.device);
        self.wheel_draft = self.scrolling_tab.then(|| self.draft.device.clone());
        self.picker = Some(target);
        self.picker_anchor = None;
        self.picker_row_label = None;
        self.naming_button = false;
        self.name_save_failed = false;
        self.picker_fresh = true;
        self.picker_query.clear();
        self.picker_category = actions::presets()
            .iter()
            .find(|p| (p.action)() == current)
            .and_then(|p| {
                actions::Category::ORDER
                    .iter()
                    .position(|category| *category == p.cat)
            })
            .map_or(0, |index| index + 1);
        self.capturing_key = false;
        self.profile_menu_open = false;
    }

    pub fn close_picker(&mut self) {
        self.wheel_switch = None;
        self.wheel_draft = None;
        self.scrolling_tab = false;
        self.pending_action = None;
        self.failed_assignment = None;
        self.picker = None;
        self.picker_anchor = None;
        self.picker_row_label = None;
        self.naming_button = false;
        self.name_save_failed = false;
        self.capturing_key = false;
    }

    pub fn open_button_popover(&mut self, target: PickerTarget, anchor: &'static str) {
        self.open_picker(target);
        self.picker_anchor = Some(anchor);
    }

    /// The action currently bound to a picker target.
    pub fn action_for(&self, target: &PickerTarget) -> crate::config::Action {
        match target {
            PickerTarget::Button(slot) => self
                .profile_at(self.selected_profile)
                .map(|p| match slot.as_str() {
                    "back" => p.buttons.back.clone(),
                    "forward" => p.buttons.forward.clone(),
                    "middle" => p.buttons.middle.clone(),
                    _ => slot
                        .strip_prefix("control_")
                        .and_then(|key| p.buttons.controls.get(key))
                        .cloned()
                        .unwrap_or_default(),
                })
                .unwrap_or_default(),
            PickerTarget::Gesture(slot) => {
                let g = self.selected_gestures();
                match slot.as_str() {
                    "tap" => g.tap.clone(),
                    "up" => g.up.clone(),
                    "down" => g.down.clone(),
                    "left" => g.left.clone(),
                    _ => g.right.clone(),
                }
            }
        }
    }

    pub fn assign_action(&mut self, target: &PickerTarget, action: crate::config::Action) {
        let previous = self.draft.clone();
        let update_binding =
            self.wheel_draft.is_none() || target.available(&self.device_view.device);
        let pending = action.clone();
        if let Some(wheel) = &self.wheel_draft {
            self.draft.device = wheel.clone();
        }
        match target {
            PickerTarget::Button(slot) => {
                let idx = self.selected_profile;
                let slot = slot.clone();
                if let Some(p) = self.profile_at_mut(idx).filter(|_| update_binding) {
                    match slot.as_str() {
                        "back" => p.buttons.back = action,
                        "forward" => p.buttons.forward = action,
                        "middle" => p.buttons.middle = action,
                        _ => {
                            if let Some(key) = slot.strip_prefix("control_") {
                                if action == crate::config::Action::PassThrough {
                                    p.buttons.controls.remove(key);
                                } else {
                                    p.buttons.controls.insert(key.to_owned(), action);
                                }
                            }
                        }
                    }
                }
            }
            PickerTarget::Gesture(slot) => {
                let g = self.selected_gestures_mut();
                match slot.as_str() {
                    "tap" => g.tap = action,
                    "up" => g.up = action,
                    "down" => g.down = action,
                    "left" => g.left = action,
                    _ => g.right = action,
                }
            }
        }
        self.failed_assignment = match self.draft.save() {
            Ok(()) => {
                state::set_config(self.draft.clone());
                None
            }
            Err(error) => {
                tracing::error!("saving action failed: {error:#}");
                self.draft = previous;
                let cause = error
                    .downcast_ref::<std::io::Error>()
                    .and_then(|e| e.raw_os_error());
                let recovery = match cause {
                    Some(32 | 33) => "Close any editor using the settings file, then try again. Your previous assignment is still active.",
                    Some(5) => "Windows denied write access. Check the settings file permissions and try again.",
                    Some(112) => "The drive is full. Free up space and try again.",
                    _ => "Check that the settings folder is writable, then try again.",
                };
                Some((pending, recovery))
            }
        };
    }

    /// While the picker is capturing, the next key press becomes the custom key.
    fn poll_key_capture(&mut self) {
        if !self.capturing_key {
            return;
        }
        for (code, vk) in KEY_MAP {
            if is_key_pressed(code) {
                self.custom_key = Some(vk);
                self.capturing_key = false;

                // Adopt the modifiers physically held at capture time, so that
                // pressing Ctrl+C records Ctrl+C. But only when something *was*
                // held: pressing a bare key must not wipe modifiers the user
                // picked with the chips beforehand.
                let mut held = Vec::new();
                if is_key_down(KeyCode::LeftControl) || is_key_down(KeyCode::RightControl) {
                    held.push(Modifier::Ctrl);
                }
                if is_key_down(KeyCode::LeftAlt) || is_key_down(KeyCode::RightAlt) {
                    held.push(Modifier::Alt);
                }
                if is_key_down(KeyCode::LeftShift) || is_key_down(KeyCode::RightShift) {
                    held.push(Modifier::Shift);
                }
                if is_key_down(KeyCode::LeftSuper) || is_key_down(KeyCode::RightSuper) {
                    held.push(Modifier::Win);
                }
                if !held.is_empty() {
                    self.custom_mods = held;
                }
                return;
            }
        }
    }

    /// Persist the draft. The resident process notices the file change and
    /// applies any device-affecting settings.
    pub fn commit_config(&mut self) -> bool {
        if let Err(e) = self.draft.save() {
            tracing::error!("saving config failed: {e:#}");
            return false;
        }
        state::set_config(self.draft.clone());
        true
    }

    /// The window's current geometry in the form `ui.toml` stores it.
    fn window_geometry() -> Option<WindowGeometry> {
        let (r, maximized) = chrome::placement()?;
        Some(WindowGeometry {
            x: r.left,
            y: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
            dpi: chrome::canvas_dpi(),
            maximized,
        })
    }

    /// Put the window where `ui.toml` says it last was, then take that as the
    /// baseline. With nothing saved this leaves the window exactly as
    /// `make_frameless` sized it.
    fn restore_window(&mut self) {
        if let Some(g) = self.prefs.window {
            match chrome::saved_normal_rect(
                g.x,
                g.y,
                g.width,
                g.height,
                g.dpi,
                chrome::canvas_dpi(),
            ) {
                Some(r) => chrome::restore_placement(r, g.maximized),
                None => tracing::warn!("ignoring out-of-range window geometry in ui.toml"),
            }
        }
        self.window_saved = Self::window_geometry();
    }

    /// Save the window geometry once it has held still for a second. Called
    /// every frame; frames keep coming at least once a second from the status
    /// timer, so a change is written shortly after the drag or resize ends,
    /// never during it and never every frame.
    fn track_window(&mut self) {
        let Some(g) = Self::window_geometry() else {
            return;
        };
        if Some(g) == self.window_saved {
            self.window_pending = None;
            return;
        }
        match self.window_pending {
            Some((p, since)) if p == g => {
                if since.elapsed() >= Duration::from_secs(1) {
                    self.save_window(g);
                }
            }
            _ => self.window_pending = Some((g, Instant::now())),
        }
    }

    /// Write any unsaved geometry now; the window is about to close.
    pub fn flush_window(&mut self) {
        if let Some(g) = Self::window_geometry().filter(|g| Some(*g) != self.window_saved) {
            self.save_window(g);
        }
    }

    fn save_window(&mut self, g: WindowGeometry) {
        self.prefs.window = Some(g);
        self.prefs.save();
        self.window_saved = Some(g);
        self.window_pending = None;
    }

    pub fn toggle_theme(&mut self) {
        self.prefs.theme = self.prefs.theme.toggled();
        self.pal = Palette::resolve(self.prefs.theme, self.prefs.accent);
        self.prefs.save();
    }

    /// True while the mouse is reachable. Hardware settings need a live device;
    /// saved gesture actions can be edited without one.
    pub fn mouse_awake(&self) -> bool {
        self.device_view.device.connected
    }

    pub fn show_conflict(&self) -> bool {
        !self.conflict_names.is_empty() && !self.conflict_dismissed
    }

    fn resume_steps_visible(&self) -> bool {
        self.device_view.paused
            && (matches!(self.resume, ResumeState::Failed) || self.device_view.resume_pid.is_none())
            && self.show_resume_steps.unwrap_or(false)
    }

    fn accept_status(&mut self, update: SharedStatus) {
        if self.wheel_draft.is_some() {
            let old = &self.device_view.device;
            let new = &update.device;
            let a = &old.capabilities;
            let b = &new.capabilities;
            if !scroll::available(new)
                || old.name != new.name
                || old.connection != new.connection
                || (
                    a.smartshift,
                    a.smartshift_max_threshold,
                    a.hires_scroll,
                    a.wheel_multiplier,
                    a.invert_scroll,
                ) != (
                    b.smartshift,
                    b.smartshift_max_threshold,
                    b.hires_scroll,
                    b.wheel_multiplier,
                    b.invert_scroll,
                )
                || self
                    .picker
                    .as_ref()
                    .is_some_and(|p| p.available(old) != p.available(new))
            {
                self.close_picker();
            }
        }
        let changed = self.device_view.paused != update.paused
            || self.device_view.resume_pid != update.resume_pid;
        if changed {
            self.show_resume_steps = None;
            self.resume = match self.resume {
                ResumeState::Requested { pid, .. }
                    if !update.paused && update.resume_pid == Some(pid) =>
                {
                    ResumeState::Confirmed(Instant::now())
                }
                _ => ResumeState::Idle,
            };
        }
        self.device_view = update;
    }

    fn expire_resume_feedback(&mut self) {
        match self.resume {
            ResumeState::Confirmed(at) if at.elapsed() >= Duration::from_secs(3) => {
                self.resume = ResumeState::Idle
            }
            ResumeState::Requested { at, .. } if at.elapsed() >= Duration::from_secs(5) => {
                self.resume = ResumeState::Failed;
                self.show_resume_steps = Some(true);
            }
            _ => {}
        }
    }

    fn poll_timers(&mut self) {
        let now = Instant::now();
        if now >= self.conflict_next_check {
            self.conflict_names = conflicts::detect();
            if self.conflict_names.is_empty() {
                // Nothing to warn about any more; a later relaunch of Options+
                // should raise a fresh banner rather than stay dismissed.
                self.conflict_dismissed = false;
                self.kill_outcome = None;
            }
            self.conflict_next_check = now + Duration::from_secs(3);
        }
        if now >= self.status_next_check {
            if let Some(update) = statusfile::read_update() {
                self.accept_status(update);
            }
            self.expire_resume_feedback();
            if self
                .picker
                .as_ref()
                .is_some_and(|target| !target.can_open(&self.device_view.device))
            {
                self.close_picker();
            }
            self.status_next_check = now + Duration::from_millis(500);
        }
        if let Some(deadline) = self.pick_deadline {
            if now >= deadline {
                self.pick_deadline = None;
                self.capture_foreground_window();
            }
        }
    }

    fn capture_foreground_window(&mut self) {
        let Some(proc) = crate::profiles::foreground_process_name() else {
            return;
        };
        if proc.eq_ignore_ascii_case(&self.own_exe) {
            return;
        }
        let target = self.pick_target;
        if let Some(profile) = self.profile_at_mut(target) {
            if !profile
                .match_processes
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&proc))
            {
                let confirmation = format!("Added {proc} to {}", profile.name);
                profile.match_processes.push(proc);
                if self.commit_config() {
                    self.saved_notice = Some((
                        confirmation,
                        Section::Profiles,
                        self.selected_profile,
                        Instant::now(),
                    ));
                } else if let Some(profile) = self.profile_at_mut(target) {
                    profile.match_processes.pop();
                }
            }
        }
    }

    fn inline_mapping_notice(&self) -> bool {
        screen_width() < 840.0 && matches!(self.section, Section::Buttons | Section::Gestures)
    }

    pub fn profile_at_mut(&mut self, idx: usize) -> Option<&mut crate::config::Profile> {
        if idx == 0 {
            Some(&mut self.draft.default_profile)
        } else {
            self.draft.profiles.get_mut(idx - 1)
        }
    }

    pub fn profile_names(&self) -> Vec<String> {
        let mut names = vec![self.draft.default_profile.name.clone()];
        for p in &self.draft.profiles {
            names.push(p.name.clone());
        }
        names
    }

    pub fn quit_options_plus(&mut self) {
        let outcome = conflicts::kill_all();
        tracing::info!(
            "quit Options+: {} killed, {} failed",
            outcome.killed,
            outcome.failed.len()
        );
        if outcome.all_gone() {
            self.conflict_names.clear();
        }
        self.kill_outcome = Some(outcome);
        // Re-scan promptly rather than waiting out the 3s cadence.
        self.conflict_next_check = Instant::now() + Duration::from_millis(400);
    }
}

/// The design's window size, in logical points.
pub const DESIGN_W: f32 = 968.0;
pub const DESIGN_H: f32 = 668.0;

/// macroquad key -> Win32 virtual-key, for the picker's custom-combo capture.
/// Modifiers are deliberately absent: they are read separately so that holding
/// Ctrl and pressing C captures "Ctrl+C", not "Ctrl".
const KEY_MAP: [(KeyCode, u16); 68] = [
    (KeyCode::A, 0x41),
    (KeyCode::B, 0x42),
    (KeyCode::C, 0x43),
    (KeyCode::D, 0x44),
    (KeyCode::E, 0x45),
    (KeyCode::F, 0x46),
    (KeyCode::G, 0x47),
    (KeyCode::H, 0x48),
    (KeyCode::I, 0x49),
    (KeyCode::J, 0x4A),
    (KeyCode::K, 0x4B),
    (KeyCode::L, 0x4C),
    (KeyCode::M, 0x4D),
    (KeyCode::N, 0x4E),
    (KeyCode::O, 0x4F),
    (KeyCode::P, 0x50),
    (KeyCode::Q, 0x51),
    (KeyCode::R, 0x52),
    (KeyCode::S, 0x53),
    (KeyCode::T, 0x54),
    (KeyCode::U, 0x55),
    (KeyCode::V, 0x56),
    (KeyCode::W, 0x57),
    (KeyCode::X, 0x58),
    (KeyCode::Y, 0x59),
    (KeyCode::Z, 0x5A),
    (KeyCode::F1, 0x70),
    (KeyCode::F2, 0x71),
    (KeyCode::F3, 0x72),
    (KeyCode::F4, 0x73),
    (KeyCode::F5, 0x74),
    (KeyCode::F6, 0x75),
    (KeyCode::F7, 0x76),
    (KeyCode::F8, 0x77),
    (KeyCode::F9, 0x78),
    (KeyCode::F10, 0x79),
    (KeyCode::F11, 0x7A),
    (KeyCode::F12, 0x7B),
    (KeyCode::Left, 0x25),
    (KeyCode::Up, 0x26),
    (KeyCode::Right, 0x27),
    (KeyCode::Down, 0x28),
    (KeyCode::Tab, 0x09),
    (KeyCode::Space, 0x20),
    // Enter, Backspace, digits and punctuation, so shortcuts
    // such as Ctrl+/ (comment toggle) or a bare Enter can be recorded. The
    // punctuation codes are the US-layout VK_OEM_* keys Windows reports for
    // those physical keys. Navigation keys that need KEYEVENTF_EXTENDEDKEY
    // (Delete, Home, End, ...) are left out until the injector sets it, and
    // Print Screen too: Windows sends it no key-down, so it never registers.
    (KeyCode::Enter, 0x0D),
    (KeyCode::KpEnter, 0x0D),
    (KeyCode::Backspace, 0x08),
    (KeyCode::Key0, 0x30),
    (KeyCode::Key1, 0x31),
    (KeyCode::Key2, 0x32),
    (KeyCode::Key3, 0x33),
    (KeyCode::Key4, 0x34),
    (KeyCode::Key5, 0x35),
    (KeyCode::Key6, 0x36),
    (KeyCode::Key7, 0x37),
    (KeyCode::Key8, 0x38),
    (KeyCode::Key9, 0x39),
    (KeyCode::Semicolon, 0xBA),
    (KeyCode::Equal, 0xBB),
    (KeyCode::Comma, 0xBC),
    (KeyCode::Minus, 0xBD),
    (KeyCode::Period, 0xBE),
    (KeyCode::Slash, 0xBF),
    (KeyCode::GraveAccent, 0xC0),
    (KeyCode::LeftBracket, 0xDB),
    (KeyCode::Backslash, 0xDC),
    (KeyCode::RightBracket, 0xDD),
    (KeyCode::Apostrophe, 0xDE),
];

/// Entry point for the `--settings` subprocess.
pub fn run() {
    let conf = macroquad::conf::Conf {
        miniquad_conf: miniquad::conf::Conf {
            window_title: "Mushak Settings".to_string(),
            window_width: 968,
            window_height: 668,
            high_dpi: true,
            window_resizable: true,
            // Not optional: miniquad defaults this to its own logo, so leaving
            // it out puts the miniquad mark on our taskbar button.
            icon: Some(icons::window_icon()),
            platform: miniquad::conf::Platform {
                // Idle at ~zero CPU: only redraw when something happens. The
                // frame loop calls schedule_update() while anything is
                // animating or counting down.
                blocking_event_loop: true,
                ..Default::default()
            },
            ..Default::default()
        },
        update_on: Some(macroquad::conf::UpdateTrigger {
            key_down: true,
            mouse_down: true,
            mouse_up: true,
            mouse_motion: true,
            mouse_wheel: true,
            touch: true,
            specific_key: None,
        }),
        ..Default::default()
    };
    macroquad::Window::from_config(conf, frame_loop());
}

async fn frame_loop() {
    let mut ply = Ply::<()>::new(&fonts::SANS).await;
    // Must happen before the first begin(): layout measures text, and Ply only
    // loads a font during the render pass that follows.
    fonts::preload().await;
    let mut app = App::new();

    loop {
        app.poll_timers();
        app.poll_key_capture();

        clear_background(app.pal.win.into());
        let mut ui = ply.begin();
        window(&mut ui, &mut app);
        ui.show(|_| {}).await;

        if !app.framed {
            // miniquad has created the window by the time the first frame is
            // presented, so the HWND is live now.
            chrome::make_frameless(DESIGN_W, DESIGN_H);
            app.restore_window();
            chrome::start_status_timer();
            app.framed = true;
        } else {
            app.track_window();
        }

        // blocking_event_loop parks the loop until input arrives; anything
        // time-driven has to ask for its own frame.
        if app.pick_deadline.is_some()
            || app.picker_feedback.is_some()
            || app.saved_notice.is_some()
        {
            miniquad::window::schedule_update();
        }

        next_frame().await;
    }
}

/// The whole window: title bar, optional conflict banner, then rail + content.
fn window(ui: &mut Ui2, app: &mut App) {
    let pal = app.pal;
    if app
        .saved_notice
        .as_ref()
        .is_some_and(|(_, section, profile, when)| {
            *section != app.section
                || *profile != app.selected_profile
                || when.elapsed() >= Duration::from_secs(2)
        })
    {
        app.saved_notice = None;
    }
    ui.element()
        .width(grow!())
        .height(grow!())
        .background_color(pal.win)
        .layout(|l| l.direction(TopToBottom))
        .children(|ui| {
            titlebar(ui, app);
            ui.element()
                .width(grow!())
                .height(grow!())
                .layout(|l| l.direction(LeftToRight))
                .children(|ui| {
                    rail(ui, app);
                    ui.element()
                        .width(grow!())
                        .height(grow!())
                        .layout(|l| l.direction(TopToBottom))
                        .children(|ui| {
                            content(ui, app);
                            if app.show_conflict() {
                                widgets::conflict_banner(ui, app);
                            }
                        });
                });
            // Last, so it floats over everything.
            picker::overlay(ui, app);
            if let Some((message, _, _, _)) = &app.saved_notice {
                if app.picker.is_none() && !app.inline_mapping_notice() {
                    ui.element()
                        .height(fixed!(36.0))
                        .width(fit!())
                        .corner_radius(8.0)
                        .floating(|f| {
                            f.attach_root()
                                .anchor((Right, Bottom), (Right, Bottom))
                                .offset((-20.0, -16.0))
                                .z_index(60)
                                .passthrough()
                        })
                        .background_color(pal.pop)
                        .border(|b| b.all(1).color(pal.line_strong))
                        .layout(|l| {
                            l.direction(LeftToRight)
                                .gap(8)
                                .align(CenterX, CenterY)
                                .padding((0, 14, 0, 14))
                        })
                        .children(|ui| {
                            widgets::icon(ui, &icons::CHECK, 16.0, pal.good);
                            ui.text(message, |t| {
                                t.font(&fonts::SANS_SEMIBOLD).font_size(14).color(pal.text)
                            });
                        });
                }
            }
        });
}

fn titlebar(ui: &mut Ui2, app: &mut App) {
    let pal = app.pal;
    let paused = app.device_view.paused;
    // A press on a maximised title bar only becomes a drag once the pointer
    // moves; this frame may be the one where it does.
    chrome::poll_titlebar_drag();
    ui.element()
        .id("titlebar")
        .width(grow!())
        .height(fixed!(46.0))
        .background_color(pal.rail)
        .layout(|l| {
            l.direction(LeftToRight)
                .align(Left, CenterY)
                .gap(11)
                .padding((0, 10, 0, 15))
        })
        .border(|b| b.bottom(1).color(pal.line))
        .children(|ui| {
            // Only the brand and empty space start a native drag. A click on a
            // child command otherwise posts HTCAPTION and steals the button-up.
            ui.element()
                .id("titlebar_brand")
                .height(grow!())
                .width(fit!())
                .layout(|l| l.direction(LeftToRight).align(Left, CenterY).gap(11))
                .children(|ui| {
                    if ui.just_pressed() {
                        chrome::titlebar_press();
                    }
                    widgets::icon(
                        ui,
                        if paused {
                            &icons::MODAK_PAUSED
                        } else {
                            &icons::MODAK_ACTIVE
                        },
                        24.0,
                        theme::WHITE,
                    );
                    ui.text("Mushak", |t| {
                        t.font(&fonts::DISPLAY_BOLD).font_size(17).color(pal.text)
                    });
                    if screen_width() >= 840.0 {
                        ui.element()
                            .width(fixed!(1.0))
                            .height(fixed!(15.0))
                            .background_color(pal.line_strong)
                            .empty();
                        ui.text("Mouse settings", |t| {
                            t.font(&fonts::SANS).font_size(13).color(pal.muted)
                        });
                    }
                });
            if paused {
                widgets::paused_status(ui, app);
            } else if matches!(app.resume, ResumeState::Confirmed(_)) {
                ui.element()
                    .height(fixed!(28.0))
                    .corner_radius(8.0)
                    .background_color(Palette::mix(pal.good, 15.0, pal.win))
                    .layout(|l| {
                        l.direction(LeftToRight)
                            .align(Left, CenterY)
                            .gap(6)
                            .padding((0, 9, 0, 9))
                    })
                    .children(|ui| {
                        widgets::icon(ui, &icons::CHECK, 14.0, pal.good);
                        ui.text("Remapping resumed", |t| {
                            t.font(&fonts::SANS_SEMIBOLD).font_size(13).color(pal.text)
                        });
                    });
            }
            ui.element()
                .id("titlebar_drag_space")
                .width(grow!())
                .height(grow!())
                .children(|ui| {
                    if ui.just_pressed() {
                        chrome::titlebar_press();
                    }
                });
            widgets::titlebar_buttons(ui, app);
        });
}

fn rail_width() -> f32 {
    if screen_width() < 840.0 {
        158.0
    } else {
        204.0
    }
}

fn rail(ui: &mut Ui2, app: &mut App) {
    let pal = app.pal;
    let current = app.section;
    let short = screen_height() < 430.0;
    let mut clicked: Option<Section> = None;
    ui.element()
        .width(fixed!(rail_width()))
        .height(grow!())
        .background_color(pal.rail)
        .overflow(|o| {
            if short {
                o.scroll_y();
            }
            o
        })
        .layout(|l| {
            if short {
                l.direction(TopToBottom).gap(2).padding((6, 10, 6, 10))
            } else {
                l.direction(TopToBottom).gap(4).padding((20, 12, 12, 12))
            }
        })
        .border(|b| b.right(1).color(pal.line))
        .children(|ui| {
            // Keep device information and profiles in reach as hardware comes and goes.
            for s in Section::ALL {
                if !s.available(&app.device_view.device) {
                    continue;
                }
                if widgets::nav_item(ui, &pal, s, s == current, short) {
                    clicked = Some(s);
                }
            }
            // Status card sits at the bottom of the rail.
            ui.element().width(grow!()).height(grow!()).empty();
            widgets::status_card(ui, app, short);
        });
    if let Some(s) = clicked {
        app.profile_menu_open = false;
        app.section = s;
        app.show_resume_steps = Some(false);
    }
}

fn content(ui: &mut Ui2, app: &mut App) {
    if app.section != Section::Profiles {
        app.renaming_profile = None;
        app.profile_name_error = None;
    }
    if !app.section.available(&app.device_view.device) {
        app.section = Section::Device;
    }
    let pal = app.pal;
    let help = app.resume_steps_visible();
    ui.element()
        .id(if help {
            "tray_help_content"
        } else {
            "settings_content"
        })
        .width(grow!())
        .height(grow!())
        .overflow(|o| {
            o.scroll_y().scrollbar(|s| {
                s.width(6.0)
                    .corner_radius(6.0)
                    .thumb_color(pal.line_strong)
                    .track_color(pal.win)
            })
        })
        // The column stops at 824pt; centre it so a maximised or wide window
        // does not leave all the extra space on the right.
        .layout(|l| l.align(CenterX, Top))
        .children(|ui| {
            ui.element()
                .id("content_column")
                .width(grow!(0.0, 824.0))
                .height(fit!())
                .layout(|l| l.direction(TopToBottom).padding((24, 28, 24, 28)))
                .children(|ui| {
                    if help {
                        widgets::resume_help(ui, app);
                    } else {
                        match app.section {
                            Section::Buttons => buttons::section(ui, app),
                            Section::Gestures => gestures_tab::section(ui, app),
                            Section::Profiles => profiles_tab::section(ui, app),
                            Section::Device => device_tab::section(ui, app),
                        }
                    }
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hidpp::device::DeviceStatus;
    #[test]
    fn disconnected_mouse_keeps_saved_gesture_configuration_editable() {
        for name in [
            "Wireless Mouse MX Master 2S",
            "MX Master 3S",
            "MX Master 4",
            "Other mouse",
        ] {
            let device = DeviceStatus {
                name: Some(name.into()),
                ..Default::default()
            };
            assert!(
                Section::Gestures.available(&device),
                "{name}: gesture settings must remain visible offline"
            );
            for slot in ["tap", "up", "down", "left", "right"] {
                assert!(
                    PickerTarget::Gesture(slot.into()).available(&device),
                    "{name}: saved {slot} must be configurable offline"
                );
            }
        }
    }

    #[test]
    fn settings_follow_capabilities_instead_of_connection_alone() {
        let mut device = DeviceStatus {
            connected: true,
            ..Default::default()
        };
        assert!(!scroll::available(&device));
        assert!(!Section::Gestures.available(&device));
        assert!(!PickerTarget::Gesture("tap".into()).available(&device));
        device.capabilities.hires_scroll = true;
        assert!(scroll::available(&device));
        assert!(!Section::Gestures.available(&device));
        device.capabilities.gestures = true;
        assert!(Section::Gestures.available(&device));
        assert!(Section::Buttons.available(&device));
        device.connected = false;
        assert!(!scroll::available(&device));
        assert!(Section::Gestures.available(&device));
    }
}

impl App {
    fn selected_gestures(&self) -> &crate::config::GestureConfig {
        self.profile_at(self.selected_profile)
            .and_then(|p| p.gestures.as_ref())
            .unwrap_or(&self.draft.gestures)
    }
    fn selected_gestures_mut(&mut self) -> &mut crate::config::GestureConfig {
        if self.selected_profile == 0 {
            return &mut self.draft.gestures;
        }
        let defaults = self.draft.gestures.clone();
        self.draft.profiles[self.selected_profile - 1]
            .gestures
            .get_or_insert(defaults)
    }
}
