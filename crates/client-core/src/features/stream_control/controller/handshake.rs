//! Controller HELLO negotiation and permissions for one peer connection.
use crate::i18n::t;
use crate::protocol::peer::{self, Hello, ReceivedHello, channel};
use farwing_protocol::{caps, peer::Profile};
use std::time::Duration;
use tokio::time::{Interval, MissedTickBehavior};

#[derive(Clone, Copy, Default)]
pub struct HelloStatus {
    pub generation: u64,
    pub control_open: bool,
    pub session_open: bool,
    /// Only a reply to our HELLO completes negotiation.
    pub connected: bool,
}

impl HelloStatus {
    pub fn session_ready(self) -> bool {
        self.session_open && self.connected
    }

    pub fn ready(self) -> bool {
        self.control_open && self.session_ready()
    }
}

pub struct Handshake {
    local: Hello,
    status: HelloStatus,
    /// An empty feature table is still a known peer.
    peer: Option<Hello>,
    grants: Option<Vec<String>>,
    pub(super) annotation_images: bool,
}

impl Handshake {
    pub fn new(local: Hello) -> Self {
        Self {
            local,
            status: HelloStatus::default(),
            peer: None,
            grants: None,
            annotation_images: false,
        }
    }

    pub fn status(&self) -> HelloStatus {
        self.status
    }

    pub fn peer(&self) -> Option<&Hello> {
        self.peer.as_ref()
    }

    pub fn grants(&self) -> Option<&[String]> {
        self.grants.as_deref()
    }

    /// Opening SESSION preserves an answer that arrived on CONTROL first.
    pub fn set_channel_open(&mut self, label: &str, open: bool) -> bool {
        let status = &mut self.status;
        let reset = match label {
            channel::CONTROL => {
                let changed = status.control_open != open;
                status.control_open = open;
                changed
            }
            channel::SESSION => {
                let closed = status.session_open && !open;
                status.session_open = open;
                closed
            }
            _ => return false,
        };
        if reset {
            status.generation = status.generation.wrapping_add(1);
            status.connected = false;
        }
        if !open {
            status.connected = false;
            self.peer = None;
            self.grants = None;
            self.annotation_images = false;
        }
        true
    }

    /// A changed cursor colour of zero explicitly restores the host's colour.
    pub fn request(&self, color: Option<u32>) -> Vec<u8> {
        if let Some(color) = color {
            let mut hello = self.local.clone();
            hello.profile = Some(Profile { color });
            peer::hello_request(&hello)
        } else {
            peer::hello_request(&self.local)
        }
    }

    pub fn receive(&mut self, received: ReceivedHello) -> Option<Vec<u8>> {
        self.peer = Some(received.hello);
        if received.response {
            self.status.connected = true;
            None
        } else {
            Some(peer::hello_response(&self.local, received.request_id))
        }
    }

    /// Control changes have their own notice while this viewer is controlling.
    pub fn permissions(
        &mut self,
        grants: Vec<String>,
        controlling: bool,
        label: impl Fn(&str) -> &'static str,
    ) -> Option<String> {
        let notice = self
            .grants
            .as_ref()
            .filter(|old| **old != grants)
            .and_then(|old| {
                let added: Vec<_> = grants.iter().filter(|c| !old.contains(c)).collect();
                let removed: Vec<_> = old.iter().filter(|c| !grants.contains(c)).collect();
                if controlling
                    && added
                        .iter()
                        .chain(&removed)
                        .all(|cap| *cap == caps::CONTROL)
                {
                    return None;
                }
                let labels = |list: Vec<&String>| {
                    list.into_iter()
                        .map(|c| label(c))
                        .collect::<Vec<_>>()
                        .join("、")
                };
                Some((t().features.permissions_changed)(
                    &labels(added),
                    &labels(removed),
                ))
            });
        self.grants = Some(grants);
        notice
    }
}

#[derive(Default)]
pub struct HelloRetry {
    generation: Option<u64>,
    timer: Option<Interval>,
    attempts: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HelloAttempt {
    Wait,
    Send(u32),
    TimedOut,
}

impl HelloRetry {
    pub async fn tick(&mut self, status: HelloStatus) {
        if self.generation != Some(status.generation) {
            self.generation = Some(status.generation);
            self.attempts = 0;
            self.timer = status.control_open.then(|| {
                // The first request goes out immediately.
                let mut timer = tokio::time::interval(Duration::from_millis(500));
                timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
                timer
            });
        }
        if !status.control_open || status.connected {
            self.timer = None;
        }
        match &mut self.timer {
            Some(timer) => {
                timer.tick().await;
            }
            None => std::future::pending().await,
        }
    }

    /// Time offline does not count towards the unanswered request budget.
    pub fn attempt(&mut self, transport_connected: bool) -> HelloAttempt {
        if !transport_connected || self.timer.is_none() {
            return HelloAttempt::Wait;
        }
        if self.attempts >= 30 {
            self.timer = None;
            return HelloAttempt::TimedOut;
        }
        self.attempts += 1;
        HelloAttempt::Send(self.attempts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::peer::feature;

    #[test]
    fn local_features_and_reply_are_independent_of_the_hosts_table() -> anyhow::Result<()> {
        let mut state = Handshake::new(peer::hello(&[feature::FILES]));
        state.set_channel_open(channel::CONTROL, true);
        let profile = peer::decode_hello(&state.request(Some(0)))?.unwrap();
        assert_eq!(profile.hello.profile.unwrap().color, 0);
        let request = peer::hello_request(&peer::hello(&[]));
        let incoming = peer::decode_hello(&request)?.unwrap();
        let id = incoming.request_id;
        let response = state.receive(incoming).unwrap();
        let reply = peer::decode_hello(&response)?.unwrap();
        assert!(reply.response && reply.request_id == id);
        assert!(reply.hello.has(feature::FILES));
        assert!(!reply.hello.has(feature::PEN));
        assert!(state.peer().unwrap().features.is_empty());
        assert!(!state.status().connected);
        state.receive(reply);
        assert!(!state.status().ready());
        state.set_channel_open(channel::SESSION, true);
        assert!(state.status().ready());
        Ok(())
    }

    #[test]
    fn permissions_reset_with_either_channel_and_control_has_its_own_notice() {
        let mut state = Handshake::new(peer::hello(&[]));
        fn label(_: &str) -> &'static str {
            "grant"
        }
        for channel in [channel::CONTROL, channel::SESSION] {
            state.set_channel_open(channel, true);
            assert!(state.permissions(vec![], false, label).is_none());
            assert!(
                state
                    .permissions(vec![caps::CONTROL.into()], true, label)
                    .is_none()
            );
            assert!(
                state
                    .permissions(vec![caps::FILES.into()], true, label)
                    .is_some()
            );
            assert_eq!(state.grants().unwrap(), [caps::FILES]);
            state.set_channel_open(channel, false);
            assert!(state.grants().is_none());
        }
    }

    #[tokio::test]
    async fn retries_ignore_offline_ticks_and_restart_after_a_channel_break() {
        let mut state = Handshake::new(peer::hello(&[]));
        state.set_channel_open(channel::CONTROL, true);
        state.set_channel_open(channel::SESSION, true);
        let mut retry = HelloRetry::default();
        retry.tick(state.status()).await;
        for n in 1..=30 {
            assert_eq!(retry.attempt(false), HelloAttempt::Wait);
            assert_eq!(retry.attempt(true), HelloAttempt::Send(n));
        }
        assert_eq!(retry.attempt(true), HelloAttempt::TimedOut);
        assert_eq!(retry.attempt(true), HelloAttempt::Wait);
        state.set_channel_open(channel::SESSION, false);
        state.set_channel_open(channel::SESSION, true);
        retry.tick(state.status()).await;
        assert_eq!(retry.attempt(true), HelloAttempt::Send(1));
    }
}
