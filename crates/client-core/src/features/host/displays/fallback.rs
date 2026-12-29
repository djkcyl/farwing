//! A machine-owned fallback outlives the last viewer. Native code pins the
//! device and runs this maintenance policy only while no session owns the handoff.
use super::{SavedTarget, SavedTopology, validate_modes};
use crate::i18n::t;
use crate::media::capture::Screen;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
}

impl Mode {
    pub fn resolve(saved: Option<Self>, width: u32, height: u32) -> Result<Self> {
        let mode = saved.unwrap_or(Self {
            width: width.clamp(2, 16384),
            height: height.clamp(2, 16384),
            hz: 144,
        });
        validate_modes(&[(mode.width, mode.height)])?;
        ensure!(
            (1..=144).contains(&mode.hz),
            "{}",
            t().features.screen_fallback_refresh_invalid
        );
        Ok(mode)
    }

    /// Work on the fresh layout after arrival. If the driver activated this
    /// output already, preserve its placement and avoid another mode switch.
    pub fn place(
        self,
        layout: &mut SavedTopology,
        identity: &str,
        source_group: String,
    ) -> Result<bool> {
        if layout.target(identity).is_some() {
            return Ok(false);
        }
        let left = i32::try_from(layout.right_edge())?;
        layout.targets.push(SavedTarget {
            identity: identity.to_owned(),
            source_group,
            left,
            top: 0,
            width: self.width,
            height: self.height,
            rotation: 1,
            refresh_numerator: self.hz,
            refresh_denominator: 1,
            scan_line_ordering: 1,
        });
        Ok(true)
    }
}

/// A virtual output can be useful without being a durable replacement for
/// the machine's fallback. Its owner can unplug it at any time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Physical,
    LocalVirtual,
    SharedVirtual,
    Foreign,
}

#[derive(Clone, Copy)]
pub struct Output<'a> {
    pub identity: &'a str,
    pub active: bool,
    pub available: bool,
    pub role: Role,
}
impl Output<'_> {
    fn can_replace(self, own: Option<&str>) -> bool {
        self.active && self.available && self.role == Role::Physical && Some(self.identity) != own
    }
}

/// A known shared screen is usable only while attached to the desktop.
pub fn needed<'a>(mut outputs: impl Iterator<Item = Output<'a>>) -> bool {
    !outputs.any(|o| {
        o.available
            && match o.role {
                Role::Physical | Role::LocalVirtual => true,
                Role::SharedVirtual => o.active,
                Role::Foreign => false,
            }
    })
}

/// Prefer a desktop already in use to creating another headless output.
/// Installed adapters and inactive modes alone are not capture sources.
pub fn shared_screen<'a, 'b>(
    screens: &'a [Screen],
    outputs: impl Iterator<Item = Output<'b>>,
) -> Option<&'a Screen> {
    outputs
        .filter(|o| o.role == Role::SharedVirtual && o.active && o.available)
        .filter_map(|o| {
            screens
                .iter()
                .find(|s| s.identity.as_deref() == Some(o.identity))
        })
        .min_by_key(|s| !s.primary)
}

pub fn replacement<'a>(
    mut outputs: impl Iterator<Item = Output<'a>>,
    own: Option<&str>,
    leaving: &[String],
    requested: Option<&str>,
) -> Option<&'a str> {
    outputs
        .find(|o| {
            o.can_replace(own)
                && !leaving.iter().any(|id| id == o.identity)
                && requested.is_none_or(|id| id == o.identity)
        })
        .map(|o| o.identity)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action<'a> {
    Keep,
    Ensure,
    Retire(&'a str),
}

#[derive(Default)]
pub struct Maintenance {
    returning: Option<(String, Instant)>,
}

impl Maintenance {
    /// Keep timing the same monitor even if a hotplug reorders the inventory.
    pub fn ready<'a>(
        &mut self,
        candidates: impl Iterator<Item = &'a str>,
        now: Instant,
    ) -> Option<&'a str> {
        let preferred = self.returning.as_ref().map(|(id, _)| id.as_str());
        let Some(other) = candidates.min_by_key(|id| Some(*id) != preferred) else {
            self.returning = None;
            return None;
        };
        let (identity, since) = self
            .returning
            .get_or_insert_with(|| (other.to_owned(), now));
        if identity.as_str() != other {
            *identity = other.to_owned();
            *since = now;
        }
        (now.saturating_duration_since(*since) >= Duration::from_secs(2)).then_some(other)
    }

    pub fn observe<'a>(
        &mut self,
        own: Option<&str>,
        mut outputs: impl Iterator<Item = Output<'a>> + Clone,
        now: Instant,
    ) -> Action<'a> {
        let candidates = outputs
            .clone()
            .filter(|o| o.can_replace(own))
            .map(|o| o.identity);
        if let Some(other) = self.ready(candidates, now) {
            return Action::Retire(other);
        }
        if self.returning.is_some() {
            return Action::Keep;
        }
        if own.is_none() && !needed(outputs.clone()) {
            return Action::Keep;
        }
        let active = own.is_some_and(|id| {
            outputs
                .find(|o| o.identity == id)
                .is_some_and(|o| o.active && o.available)
        });
        if active { Action::Keep } else { Action::Ensure }
    }
}
