//! SESSION requests awaiting the host's answer: one table, each entry with
//! its own deadline. An answer, a failed send, a timeout or a closed channel
//! settles an entry exactly once.
use super::StreamControlSettings;
use crate::features::stream_control::wire;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// What an answer settles.
pub enum Waiting {
    /// A `Capture` request of an awaiting caller.
    Capture(tokio::sync::oneshot::Sender<std::result::Result<(), String>>),
    /// A mode or scale change of display `id`.
    Display(i32),
    /// The display topology operation.
    Topology,
    /// A stream change: the settings it carries, whether they are the
    /// user's to save, and what the host held before.
    Stream {
        settings: StreamControlSettings,
        persist: bool,
        before: wire::StreamSettings,
    },
    /// The remote microphone on or off.
    Microphone,
    /// A take (`true`) or release of the control token.
    Turn { take: bool },
    /// A camera's parameters or adjustment.
    Camera,
    /// Hearing the host's microphone.
    Listen,
}

/// Why a request failed: the host's reason (empty when it did not answer)
/// and the text this device shows.
#[derive(Clone, Debug)]
pub struct Refused {
    pub reason: String,
    pub text: String,
}

impl Refused {
    /// A failure without the host's reason (not sent, no answer).
    pub fn local(text: impl Into<String>) -> Self {
        Self {
            reason: String::new(),
            text: text.into(),
        }
    }
}

#[derive(Default)]
pub struct Requests {
    pending: BTreeMap<u32, (Waiting, Instant)>,
}

impl Requests {
    pub fn insert(&mut self, id: u32, waiting: Waiting, timeout: Duration) {
        self.pending.insert(id, (waiting, Instant::now() + timeout));
    }
    pub fn take(&mut self, id: u32) -> Option<Waiting> {
        self.pending.remove(&id).map(|(waiting, _)| waiting)
    }
    /// The entries past their deadline, removed.
    pub fn expired(&mut self) -> Vec<(u32, Waiting)> {
        let now = Instant::now();
        let ids: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, (_, deadline))| *deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| self.take(id).map(|waiting| (id, waiting)))
            .collect()
    }
    /// Every entry, removed (the channel closed).
    pub fn drain(&mut self) -> Vec<(u32, Waiting)> {
        std::mem::take(&mut self.pending)
            .into_iter()
            .map(|(id, (waiting, _))| (id, waiting))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_expiry_and_disconnect_each_settle_only_remaining_requests() {
        let mut requests = Requests::default();
        requests.insert(1, Waiting::Microphone, Duration::ZERO);
        requests.insert(2, Waiting::Listen, Duration::ZERO);
        requests.insert(3, Waiting::Camera, Duration::from_secs(60));
        assert!(matches!(requests.take(1), Some(Waiting::Microphone)));
        assert!(matches!(
            requests.expired().as_slice(),
            [(2, Waiting::Listen)]
        ));
        assert!(matches!(
            requests.drain().as_slice(),
            [(3, Waiting::Camera)]
        ));
        assert!(requests.take(3).is_none());
    }
}
