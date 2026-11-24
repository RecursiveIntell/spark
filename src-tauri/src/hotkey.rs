//! Shared shortcut edge reducer. Portal lifecycle is owned by global_shortcuts.
use tauri::{AppHandle, Manager};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode { Hold, Toggle }

impl Mode {
    pub fn parse(value: &str) -> Self {
        if value == "toggle" { Self::Toggle } else { Self::Hold }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edge { Activated, Deactivated }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action { None, Start, Stop }

#[derive(Default)]
pub struct Reducer {
    pressed: bool,
    pressed_mode: Option<Mode>,
    owns_recording: bool,
}

impl Reducer {
    pub fn owns_recording(&self) -> bool {
        self.owns_recording
    }

    pub fn edge(&mut self, mode: Mode, edge: Edge, recording: bool) -> Action {
        match edge {
            Edge::Activated => {
                if self.pressed { return Action::None; }
                self.pressed = true;
                self.pressed_mode = Some(mode);
                match mode {
                    Mode::Hold if !recording => Action::Start,
                    Mode::Hold => Action::None,
                    Mode::Toggle if recording => { self.owns_recording = false; Action::Stop }
                    Mode::Toggle => Action::Start,
                }
            }
            Edge::Deactivated => {
                if !self.pressed { return Action::None; }
                self.pressed = false;
                let mode = self.pressed_mode.take().unwrap_or(mode);
                if mode == Mode::Hold && self.owns_recording {
                    self.owns_recording = false;
                    Action::Stop
                } else {
                    Action::None
                }
            }
        }
    }
    pub fn start_result(&mut self, success: bool) { self.owns_recording = success; }
}

pub fn focused_window_label(app: &AppHandle) -> String {
    for label in ["capture", "main"] {
        if let Some(window) = app.get_webview_window(label) {
            if window.is_focused().unwrap_or(false) { return label.to_string(); }
        }
    }
    // When Spark is in the background, dictate into the main editor's current idea.
    "main".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_starts_on_press_and_stops_on_release() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, false), Action::Start);
        r.start_result(true);
        assert_eq!(r.edge(Mode::Hold, Edge::Deactivated, true), Action::Stop);
        assert!(!r.owns_recording());
    }

    #[test]
    fn repeated_press_is_idempotent_and_manual_recording_is_not_owned() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, true), Action::None);
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, true), Action::None);
        assert_eq!(r.edge(Mode::Hold, Edge::Deactivated, true), Action::None);
    }

    #[test]
    fn failed_hold_start_does_not_stop_on_release() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, false), Action::Start);
        r.start_result(false);
        assert_eq!(r.edge(Mode::Hold, Edge::Deactivated, false), Action::None);
    }

    #[test]
    fn toggle_fires_once_on_press_and_ignores_release() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Toggle, Edge::Activated, false), Action::Start);
        assert_eq!(r.edge(Mode::Toggle, Edge::Activated, false), Action::None);
        assert_eq!(r.edge(Mode::Toggle, Edge::Deactivated, true), Action::None);
        assert_eq!(r.edge(Mode::Toggle, Edge::Activated, true), Action::Stop);
        assert_eq!(r.edge(Mode::Toggle, Edge::Deactivated, false), Action::None);
    }

    #[test]
    fn mode_is_captured_at_press_for_matching_release() {
        let mut r = Reducer::default();
        assert_eq!(r.edge(Mode::Hold, Edge::Activated, false), Action::Start);
        r.start_result(true);
        // The preference can change before release; the matching hold still stops.
        assert_eq!(r.edge(Mode::Toggle, Edge::Deactivated, true), Action::Stop);
    }
}