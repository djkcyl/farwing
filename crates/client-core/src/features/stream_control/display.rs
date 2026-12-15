//! Remote display inventory, choices and the outcome of a display change.
use super::wire::{self, DisplayKind};
use crate::i18n::t;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteDisplayMode {
    pub width: u32,
    pub height: u32,
}

impl RemoteDisplayMode {
    fn of(size: &wire::Size) -> Option<Self> {
        (size.width > 0 && size.height > 0).then_some(Self {
            width: size.width,
            height: size.height,
        })
    }
    pub fn label(self) -> String {
        format!("{} × {}", self.width, self.height)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteDisplayInfo {
    pub kind: DisplayKind,
    pub preferred: Option<(u32, u32)>,
    pub current: RemoteDisplayMode,
    /// The mode before the session changed it; `None` while it has not.
    pub initial: Option<RemoteDisplayMode>,
    pub modes: Vec<RemoteDisplayMode>,
    pub current_dpi: u32,
    pub recommended_dpi: u32,
    pub dpis: Vec<u32>,
    pub hdr: bool,
    /// HDR on, or the host turns it on when asked (its virtual screens).
    pub hdr_available: bool,
    /// How the viewer turns the picture (a camera's mirror and rotation).
    pub orientation: crate::media::geometry::Orientation,
}

impl RemoteDisplayInfo {
    pub fn is_camera(&self) -> bool {
        self.kind == DisplayKind::Camera
    }
    fn of(display: &wire::Display) -> Option<Self> {
        let current = RemoteDisplayMode::of(&wire::Size {
            width: display.width,
            height: display.height,
        })?;
        let mut modes: Vec<_> = display
            .modes
            .iter()
            .filter_map(RemoteDisplayMode::of)
            .collect();
        modes.sort_by_key(|m| (m.width, m.height));
        modes.dedup();
        let mut dpis: Vec<_> = display.scales.iter().copied().filter(|v| *v > 0).collect();
        dpis.sort_unstable();
        dpis.dedup();
        Some(Self {
            kind: display.kind(),
            preferred: display
                .preferred
                .as_ref()
                .filter(|g| (1..=16384).contains(&g.width) && (1..=16384).contains(&g.height))
                .map(|g| (g.width, g.height)),
            current,
            initial: display.initial.as_ref().and_then(RemoteDisplayMode::of),
            modes,
            current_dpi: display.scale,
            recommended_dpi: display.recommended_scale,
            dpis,
            hdr: display.hdr,
            hdr_available: display.hdr || display.hdr_available,
            orientation: crate::media::geometry::Orientation {
                mirror: display.mirror,
                quarter_turns: (display.quarter_turns % 4) as u8,
            },
        })
    }
    /// Any size can be asked of it (a virtual display); others take their
    /// listed modes.
    pub fn resizable(&self) -> bool {
        matches!(self.kind, DisplayKind::Virtual | DisplayKind::Exclusive)
    }
    /// The mode `choice` asks for.
    pub fn mode_of(&self, choice: DisplayResolution) -> Option<RemoteDisplayMode> {
        match choice {
            DisplayResolution::Mode(mode) => Some(mode),
            DisplayResolution::Initial => self.initial,
            DisplayResolution::FollowLocal { width, height } => {
                Some(RemoteDisplayMode { width, height })
            }
        }
    }
    /// Whether the display can show `choice` itself (without a super
    /// screen).
    pub fn shows(&self, choice: DisplayResolution) -> bool {
        self.mode_of(choice)
            .is_some_and(|mode| self.resizable() || self.modes.contains(&mode))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayResolution {
    Mode(RemoteDisplayMode),
    Initial,
    FollowLocal { width: u32, height: u32 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayChangeRequest {
    pub resolution: Option<DisplayResolution>,
    // An explicit percentage, including the menu's currently recommended percentage.
    pub dpi: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct DisplayChangeStatus {
    pub pending: bool,
    pub message: String,
    pub error: bool,
    pub requested_resolution: Option<RemoteDisplayMode>,
    pub requested_resolution_choice: Option<DisplayResolution>,
    pub requested_dpi: Option<u32>,
}

#[derive(Default)]
pub struct DisplayChanges {
    pub status: BTreeMap<i32, DisplayChangeStatus>,
}

impl DisplayChanges {
    /// The host answered the change of display `id`.
    pub fn settle(&mut self, id: i32, error: Option<String>) {
        let Some(status) = self.status.get_mut(&id) else {
            return;
        };
        if let Some(error) = &error {
            tracing::warn!(screen_id = id, %error, "display change refused");
        }
        status.pending = false;
        status.error = error.is_some();
        status.message = error.unwrap_or_else(|| t().features.stream_display_applied.into());
    }
    pub fn cancel_all(&mut self, reason: &str) {
        for status in self.status.values_mut().filter(|s| s.pending) {
            status.pending = false;
            status.error = true;
            status.message = reason.into();
        }
    }
    /// A later list that no longer shows a settled change says so.
    pub fn observe(&mut self, screens: &[RemoteScreen]) {
        self.status
            .retain(|id, _| screens.iter().any(|s| s.id == *id));
        for (id, status) in &mut self.status {
            if status.pending || status.error {
                continue;
            }
            let Some(screen) = screens.iter().find(|s| s.id == *id) else {
                continue;
            };
            let matches = status
                .requested_resolution
                .is_none_or(|mode| mode == screen.display.current)
                && status
                    .requested_dpi
                    .is_none_or(|dpi| dpi == screen.display.current_dpi);
            status.message = if matches {
                t().features.stream_display_applied
            } else {
                t().features.stream_display_changed_remotely
            }
            .into();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemoteDisplayState {
    pub screen_id: i32,
    pub video_track_index: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteScreen {
    pub id: i32,
    pub name: String,
    pub primary: bool,
    pub video_track_index: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub display: RemoteDisplayInfo,
}

impl RemoteScreen {
    pub fn from_wire(display: wire::Display) -> Option<Self> {
        Some(Self {
            display: RemoteDisplayInfo::of(&display)?,
            id: display.id,
            name: display.name,
            primary: display.primary,
            video_track_index: display.track,
            refresh_hz: display.refresh_hz,
            width: display.width,
            height: display.height,
        })
    }

    /// What input and tabs bind to: the display and its kind.
    pub fn binding(&self) -> u64 {
        (self.id as u32 as u64) | ((self.display.kind as i32 as u32 as u64) << 32)
    }
    pub fn label(&self, catalog: &[Self]) -> String {
        let kind = self.display.kind;
        let number = catalog
            .iter()
            .filter(|s| s.display.kind == kind)
            .position(|s| s.id == self.id)
            .unwrap_or(0)
            + 1;
        match kind {
            wire::DisplayKind::Camera => self.name.clone(),
            wire::DisplayKind::Exclusive => t().features.stream_super_screen.into(),
            wire::DisplayKind::Virtual => (t().features.stream_virtual_screen_numbered)(number),
            _ => match crate::media::capture::monitor_name(&self.name) {
                Some(name) => (t().features.stream_display_numbered_named)(number, name),
                None => (t().features.stream_display_numbered)(number),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(kind: DisplayKind) -> RemoteDisplayInfo {
        let mode = |width, height| RemoteDisplayMode { width, height };
        RemoteDisplayInfo {
            kind,
            preferred: None,
            current: mode(1920, 1080),
            initial: Some(mode(3840, 2160)),
            modes: vec![mode(1920, 1080), mode(3840, 2160)],
            current_dpi: 100,
            recommended_dpi: 150,
            dpis: vec![100, 150],
            hdr: false,
            hdr_available: false,
            orientation: Default::default(),
        }
    }

    #[test]
    fn only_virtual_displays_take_unlisted_sizes() {
        let local = DisplayResolution::FollowLocal {
            width: 2560,
            height: 1600,
        };
        assert!(!info(DisplayKind::Physical).shows(local));
        assert!(info(DisplayKind::Physical).shows(DisplayResolution::Initial));
        assert!(info(DisplayKind::Virtual).shows(local));
        assert!(info(DisplayKind::Exclusive).shows(local));
        assert!(!info(DisplayKind::Fallback).shows(local));
    }
}
