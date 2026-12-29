//! Serializable display layout and session-owned virtual outputs. Identities
//! and source groups are backend-provided stable names, not monitor handles.
use super::{Journal, MAX_MANUAL, MAX_SCREENS, primary, refuse};
use crate::features::stream_control::wire::{DisplayKind, display_reason};
use crate::i18n::t;
use crate::media::capture::Screen;
use anyhow::{Context, Result, ensure};
use farwing_protocol::peer::error_code;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTarget {
    pub identity: String,
    pub source_group: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub rotation: i32,
    pub refresh_numerator: u32,
    pub refresh_denominator: u32,
    pub scan_line_ordering: i32,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTopology {
    pub targets: Vec<SavedTarget>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Virtual {
    pub guid: String,
    pub identity: Option<String>,
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    pub dpi: u32,
    pub kind: i32,
    pub modes: Vec<(u32, u32)>,
    pub layout: Option<SavedTarget>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Preference {
    /// The virtual displays it had added. A super screen is not kept: it
    /// replaces the host's layout and turns the host's own screens off, so
    /// it lasts only while its controller asked for it.
    pub manual: Vec<Virtual>,
}

impl Virtual {
    // Journal kind 2 predates the wire's DisplayKind::Exclusive (4).
    pub const MANUAL: i32 = 1;
    pub const EXCLUSIVE: i32 = 2;

    fn new((width, height): (u32, u32), dpi: u32, kind: i32) -> Self {
        Self {
            guid: uuid::Uuid::new_v4().to_string(),
            identity: None,
            width,
            height,
            hz: 144,
            dpi,
            kind,
            modes: vec![(width, height)],
            layout: None,
        }
    }
    pub fn exclusive(size: (u32, u32), dpi: u32) -> Self {
        Self::new(size, dpi, Self::EXCLUSIVE)
    }
    pub fn kind(&self) -> DisplayKind {
        if self.kind == Self::EXCLUSIVE {
            DisplayKind::Exclusive
        } else {
            DisplayKind::Virtual
        }
    }
    pub fn source_key(&self) -> String {
        format!("farwing-virtual/{}", self.guid)
    }
    pub fn recreated(&self, width: u32, height: u32, dpi: u32) -> Self {
        let mut spec = self.clone();
        spec.identity = None;
        spec.width = width;
        spec.height = height;
        spec.dpi = dpi;
        if !spec.modes.contains(&(width, height)) {
            spec.modes.push((width, height));
        }
        spec
    }
}

impl SavedTopology {
    pub fn target(&self, identity: &str) -> Option<&SavedTarget> {
        self.targets.iter().find(|t| t.identity == identity)
    }
    pub fn right_edge(&self) -> i64 {
        self.targets
            .iter()
            .map(|t| i64::from(t.left) + i64::from(t.width))
            .max()
            .unwrap_or(0)
    }
    /// Compose against the inventory *after* arrival, keeping any monitors
    /// that came back while waiting for the new output.
    pub fn place_virtual(&mut self, identity: &str, spec: &Virtual) -> Result<()> {
        self.targets.retain(|t| t.identity != identity);
        let (left, top) = spec
            .layout
            .as_ref()
            .filter(|layout| {
                !self.targets.iter().any(|old| {
                    i64::from(layout.left) < i64::from(old.left) + i64::from(old.width)
                        && i64::from(old.left) < i64::from(layout.left) + i64::from(spec.width)
                        && i64::from(layout.top) < i64::from(old.top) + i64::from(old.height)
                        && i64::from(old.top) < i64::from(layout.top) + i64::from(spec.height)
                })
            })
            .map_or_else(
                || (self.right_edge(), 0),
                |layout| (i64::from(layout.left), layout.top),
            );
        self.targets.push(SavedTarget {
            identity: identity.to_owned(),
            source_group: format!("virtual/{}", spec.guid),
            left: i32::try_from(left)?,
            top,
            width: spec.width,
            height: spec.height,
            rotation: 1,
            refresh_numerator: spec.hz,
            refresh_denominator: 1,
            scan_line_ordering: 1,
        });
        Ok(())
    }
    /// The last target was just added and verified by the backend.
    pub fn into_exclusive(mut self) -> Result<Self> {
        let mut only = self
            .targets
            .pop()
            .context(t().features.screen_super_layout_missing)?;
        only.left = 0;
        only.top = 0;
        Ok(Self {
            targets: vec![only],
        })
    }
}

impl Journal {
    pub fn manual_screen(
        &self,
        screens: &[Screen],
        size: (u32, u32),
        scale: u32,
    ) -> Result<Virtual> {
        if screens.len() >= MAX_SCREENS
            || self
                .owned
                .iter()
                .filter(|o| o.kind == Virtual::MANUAL)
                .count()
                >= MAX_MANUAL
        {
            return Err(refuse(error_code::BUSY, display_reason::LIMIT));
        }
        let dpi = if scale > 0 {
            scale
        } else {
            primary(screens).and_then(|s| s.dpi_scale).unwrap_or(100)
        };
        Ok(Virtual::new(size, dpi, Virtual::MANUAL))
    }
    pub fn owns(&self, identity: &str) -> bool {
        self.owned
            .iter()
            .any(|o| o.identity.as_deref() == Some(identity))
    }
    pub fn owned_screen(&self, screen: &Screen) -> Option<&Virtual> {
        let id = screen.identity.as_deref()?;
        self.owned
            .iter()
            .find(|o| o.identity.as_deref() == Some(id))
    }
    pub fn owned_index(&self, identity: &str) -> Result<usize> {
        self.owned
            .iter()
            .position(|o| o.identity.as_deref() == Some(identity))
            .context(t().features.screen_not_owned)
    }
    pub fn removable_index(&self, identity: &str) -> Result<usize> {
        let index = self.owned_index(identity)?;
        ensure!(
            self.owned[index].kind == Virtual::MANUAL,
            "{}",
            t().features.screen_remove_cannot_exit_super
        );
        Ok(index)
    }
    pub fn can_change_fallback(&self) -> bool {
        self.owned.is_empty() && self.super_baseline.is_none()
    }
    /// Manual extensions can stay attached when a physical display returns.
    /// Exclusive mode still owns the complete layout until it is restored.
    pub fn can_retire_fallback(&self) -> bool {
        self.super_baseline.is_none() && self.exclusive_outputs().next().is_none()
    }
    pub fn recreated_layout(
        &mut self,
        before: &SavedTopology,
        identity: &str,
        next: &str,
        width: u32,
        height: u32,
    ) -> SavedTopology {
        let mut layout = before.clone();
        if let Some(target) = layout.targets.iter_mut().find(|t| t.identity == identity) {
            target.identity = next.to_owned();
            target.width = width;
            target.height = height;
        }
        if let Some(saved) = self.super_baseline.as_mut() {
            for target in &mut saved.targets {
                if target.identity == identity {
                    target.identity = next.to_owned();
                }
            }
        }
        layout
    }
}
