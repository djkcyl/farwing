//! macOS keeps the system shortcuts of its own: capturing them in fullscreen
//! (Cmd-Tab, Mission Control keys) needs a CGEventTap plus the user granting
//! Accessibility permission in System Settings — too heavy for this round
//! (shortcut: inert until then, Cmd-Tab and friends switch away even in
//! fullscreen).
pub(super) struct Shortcuts;

impl Shortcuts {
    pub(super) fn new(_window: &winit::window::Window) -> Option<Self> {
        // Returning None keeps `Player.shortcuts` empty, exactly like a
        // Linux session whose compositor offers no inhibitor.
        None
    }

    pub(super) fn update(
        &mut self,
        _gate: super::input_gate::InputGate,
        _context: &egui::Context,
        _intercepts: bool,
    ) {
    }
}
