//! Host admission, session permissions and validity of media leases.
use crate::i18n::t;
use anyhow::{Result, ensure};
use farwing_protocol::caps;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

/// The session ends as closed by the host, not as a media failure.
#[derive(Debug)]
pub struct ParticipantLimit;

impl std::fmt::Display for ParticipantLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(t().features.host_participant_limit)
    }
}
impl std::error::Error for ParticipantLimit {}

/// One authority belongs to one login or guest host.
pub struct Authority {
    active: bool,
    allowed: bool,
    permission: u64,
    media: u64,
    next_participant: u64,
    pub max_participants: u32,
    pub updating: bool,
    pub power_executing: bool,
}

impl Default for Authority {
    fn default() -> Self {
        Self {
            active: true,
            allowed: false,
            permission: 0,
            media: 0,
            next_participant: 1,
            max_participants: farwing_protocol::limits::DEFAULT_MAX_PARTICIPANTS,
            updating: false,
            power_executing: false,
        }
    }
}

#[derive(Clone, Copy)]
pub struct AccessRequest {
    generation: u64,
}

impl Authority {
    pub fn active(&self) -> bool {
        self.active
    }

    pub fn allowed(&self) -> bool {
        self.allowed
    }

    /// Loading settings or observing a resident host has no local session effects.
    pub fn restore(&mut self, allowed: bool, max_participants: u32) {
        self.allowed = allowed;
        self.max_participants = max_participants;
    }

    pub fn set_allowed(&mut self, allowed: bool) -> bool {
        if !self.active || self.allowed == allowed {
            return false;
        }
        self.allowed = allowed;
        self.invalidate();
        true
    }

    pub fn retire(&mut self) -> bool {
        if !self.active {
            return false;
        }
        self.active = false;
        self.invalidate();
        true
    }

    /// Revoke the current room's leases without changing the owner's settings.
    pub fn invalidate(&mut self) {
        self.permission = self.permission.wrapping_add(1);
    }

    pub fn request(&self) -> Option<AccessRequest> {
        (self.active && self.allowed).then_some(AccessRequest {
            generation: self.permission,
        })
    }

    pub fn requested(&self) -> bool {
        self.active && self.allowed && !self.power_executing
    }

    /// Called with the host's participant registry locked, after checking the
    /// requesting lease and its cancellation tokens in the same critical section.
    pub fn admit(&mut self, count: usize) -> Result<(u64, Lease)> {
        ensure!(!self.updating, "{}", t().features.upgrade_host_updating);
        ensure!(
            !self.power_executing,
            "{}",
            t().features.host_power_executing
        );
        let limit = self
            .max_participants
            .clamp(1, farwing_protocol::limits::MAX_PARTICIPANTS);
        if count >= limit as usize {
            return Err(ParticipantLimit.into());
        }
        let key = self.next_participant;
        self.next_participant = key.wrapping_add(1).max(1);
        let lease = Lease {
            permission: self.permission,
            media: Some(self.media),
            participant: Some(key),
            track: 0,
            stream_generation: None,
        };
        Ok((key, lease))
    }
}

pub type Streams = BTreeMap<usize, u64>;

#[derive(Clone, Copy)]
pub struct Lease {
    permission: u64,
    media: Option<u64>,
    pub participant: Option<u64>,
    pub track: usize,
    stream_generation: Option<u64>,
}

impl AccessRequest {
    pub fn lease(self) -> Lease {
        Lease {
            permission: self.generation,
            media: None,
            participant: None,
            track: 0,
            stream_generation: None,
        }
    }
}

impl Lease {
    /// A final file report may still settle after the participant has left.
    pub fn same_permission(self, owner: &Authority) -> bool {
        owner.active && self.permission == owner.permission
    }

    pub fn same_media(self, owner: &Authority) -> bool {
        self.media == Some(owner.media)
    }

    /// A missing stream registry means its participant already left.
    pub fn current(self, owner: &Authority, streams: Option<&Streams>) -> bool {
        self.same_permission(owner)
            && owner.allowed
            && self.media.is_none_or(|m| m == owner.media)
            && streams.is_some_and(|streams| {
                self.stream_generation
                    .is_none_or(|g| streams.get(&self.track) == Some(&g))
            })
    }

    pub fn begin_stream(mut self, streams: &mut Streams, track: usize) -> Self {
        self.track = track;
        self.stream_generation = Some(self.invalidate_stream(streams));
        self
    }

    pub fn invalidate_stream(self, streams: &mut Streams) -> u64 {
        let generation = streams.entry(self.track).or_default();
        *generation = generation.wrapping_add(1);
        *generation
    }

    pub fn finish_media(self, owner: &mut Authority) {
        if self.media.is_some() {
            owner.media = owner.media.wrapping_add(1);
        }
    }
}

/// The host can block or temporarily approve control for a single participant.
#[derive(Default, Clone, Copy)]
pub struct Control {
    pub blocked: bool,
    pub temporary: bool,
}

/// Bound grants are shared by all callbacks and tracks of one participant.
#[derive(Clone, Default)]
pub struct Grants {
    bound: Option<Arc<RwLock<Vec<String>>>>,
    control_limited: bool,
}

impl Grants {
    pub fn bind(&mut self, grants: &[String]) {
        self.bound = Some(Arc::new(RwLock::new(caps::normalize(grants))));
    }

    pub fn set_limit(&mut self, limit: Option<&[String]>) {
        self.control_limited = limit.is_some_and(|limit| !limit.iter().any(|c| c == caps::CONTROL));
    }

    pub fn control_limited(&self) -> bool {
        self.control_limited
    }

    pub fn replace(&self, grants: &[String]) {
        if let Some(bound) = &self.bound {
            *bound.write().unwrap_or_else(|e| e.into_inner()) = caps::normalize(grants);
        }
    }

    fn control_override(&self, control: Control) -> Option<bool> {
        if control.blocked {
            Some(false)
        } else if control.temporary && !self.control_limited {
            Some(true)
        } else {
            None
        }
    }

    pub fn effective(&self, control: Control) -> Vec<String> {
        let mut grants = self.bound.as_ref().map_or_else(Vec::new, |bound| {
            bound.read().unwrap_or_else(|e| e.into_inner()).clone()
        });
        match self.control_override(control) {
            Some(false) => grants.retain(|cap| cap != caps::CONTROL),
            Some(true) if !grants.iter().any(|c| c == caps::CONTROL) => {
                grants.push(caps::CONTROL.to_owned());
                grants = caps::normalize(&grants);
            }
            _ => {}
        }
        grants
    }

    /// Other checks may already hold the participant registry lock.
    pub fn granted(&self, cap: &str, control: impl FnOnce() -> Control) -> bool {
        if cap == caps::CONTROL
            && let Some(allowed) = self.control_override(control())
        {
            return allowed;
        }
        self.contains(cap)
    }

    fn contains(&self, cap: &str) -> bool {
        self.bound.as_ref().is_some_and(|bound| {
            bound
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|value| value == cap)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardSettings {
    pub enabled: bool,
    pub files: bool,
}

impl Default for ClipboardSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            files: true,
        }
    }
}

impl ClipboardSettings {
    /// Manual pull needs only clipboard permission. Automatic sync also
    /// needs control, and in a shared room it follows the control token.
    pub fn for_participant(
        self,
        grants: &Grants,
        control: impl FnOnce() -> Control,
        automatic: bool,
        participant: Option<u64>,
    ) -> Self {
        if !grants.contains(caps::CLIPBOARD)
            || (automatic
                && (!grants.granted(caps::CONTROL, control)
                    || (super::participants::members() > 1
                        && !super::participants::holds_control(participant))))
        {
            return Self {
                enabled: false,
                files: false,
            };
        }
        Self {
            enabled: self.enabled,
            files: self.files && grants.contains(caps::FILES),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_one_stream_leaves_other_tracks_live_until_retirement() -> Result<()> {
        let mut host = Authority::default();
        assert!(host.set_allowed(true));
        let room = host.request().unwrap().lease();
        let (key, peer) = host.admit(0)?;
        assert_eq!(peer.participant, Some(key));
        let mut streams = Streams::default();
        let first = peer.begin_stream(&mut streams, 0);
        let second = peer.begin_stream(&mut streams, 1);
        let replacement = peer.begin_stream(&mut streams, 0);
        assert!(!first.current(&host, Some(&streams)));
        assert!(second.current(&host, Some(&streams)));
        assert!(replacement.current(&host, Some(&streams)));
        second.invalidate_stream(&mut streams);
        assert!(!second.current(&host, Some(&streams)));
        assert!(replacement.current(&host, Some(&streams)));
        assert!(!peer.current(&host, None));
        assert!(peer.same_permission(&host));
        assert!(host.retire());
        assert!(!host.retire());
        assert!(!host.set_allowed(true));
        assert!(host.request().is_none());
        assert!(!room.current(&host, Some(&streams)));
        assert!(!replacement.current(&host, Some(&streams)));
        assert!(!peer.same_permission(&host));
        Ok(())
    }

    #[test]
    fn admission_observes_the_limit_and_keeps_existing_participants() -> Result<()> {
        let mut host = Authority::default();
        host.set_allowed(true);
        host.max_participants = 1;
        let (id, first) = host.admit(0)?;
        assert!(host.admit(1).err().unwrap().is::<ParticipantLimit>());
        host.max_participants = 2;
        host.updating = true;
        assert!(host.admit(1).is_err());
        host.updating = false;
        host.power_executing = true;
        assert!(host.admit(1).is_err());
        host.power_executing = false;
        let (other, _) = host.admit(1)?;
        assert_ne!(id, other);
        assert!(first.current(&host, Some(&Streams::default())));
        Ok(())
    }

    #[test]
    fn updated_grants_reach_clones_and_manual_pull_does_not_require_control() {
        let mut grants = Grants::default();
        grants.bind(&[
            caps::VIEW.into(),
            caps::CLIPBOARD.into(),
            caps::FILES.into(),
        ]);
        let copy = grants.clone();
        let settings = ClipboardSettings::default();
        let blocked = Control {
            temporary: true,
            blocked: true,
        };
        assert!(
            !settings
                .for_participant(&copy, || blocked, true, None)
                .enabled
        );
        let manual = settings.for_participant(&copy, || blocked, false, None);
        assert!(manual.enabled && manual.files);
        grants.replace(&[caps::VIEW.into(), caps::CLIPBOARD.into()]);
        let manual = settings.for_participant(&copy, || blocked, false, None);
        assert!(manual.enabled && !manual.files);
        let temporary = Control {
            temporary: true,
            blocked: false,
        };
        assert!(copy.granted(caps::CONTROL, || temporary));
        grants.set_limit(Some(&[caps::VIEW.into()]));
        assert!(!grants.granted(caps::CONTROL, || temporary));
        assert!(
            !grants
                .effective(temporary)
                .iter()
                .any(|cap| cap == caps::CONTROL)
        );
        grants.replace(&[caps::VIEW.into()]);
        assert!(
            !settings
                .for_participant(&copy, || blocked, false, None)
                .enabled
        );
    }
}
