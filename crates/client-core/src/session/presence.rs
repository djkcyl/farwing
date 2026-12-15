//! Presence state, account notifications and reconnect policy shared by all roles.
use super::signal::{SignalFailure, SignalSession};
use crate::account::api::{ApiFailure, RealtimeTicket};
use crate::account::device_change::DeviceChange;
use anyhow::Result;
use farwing_protocol::realtime::{Envelope, SessionEnd, reason, types};
use std::time::{Duration, Instant};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum PresenceState {
    Connecting,
    Online,
    Reconnecting,
    Offline,
}

pub enum PresenceEvent {
    State(PresenceState),
    Warning(String),
    DeviceChanged(DeviceChange),
    DevicesResync,
    AccountEnded,
}

static DEVICE_PUSHES: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
    std::sync::OnceLock::new();

fn device_push_sender() -> &'static tokio::sync::watch::Sender<u64> {
    DEVICE_PUSHES.get_or_init(|| tokio::sync::watch::channel(0).0)
}

/// Changes on every device push any presence connection of this process
/// receives (including a device coming online), so waiting for a device
/// need not poll.
pub fn device_pushes() -> tokio::sync::watch::Receiver<u64> {
    device_push_sender().subscribe()
}

pub fn note_device_push() {
    device_push_sender().send_modify(|count| *count = count.wrapping_add(1));
}

pub async fn run_account(
    signal: &mut SignalSession,
    until: impl std::future::Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(until);
    loop {
        tokio::select! {
            biased;
            _ = &mut until => return Ok(()),
            incoming = signal.next_presence() => {
                if let Some(envelope) = incoming? {
                    refuse_incoming(signal, &envelope).await;
                }
            }
        }
    }
}

/// A controller can still submit a request while its device list is stale.
pub async fn refuse_incoming(signal: &mut SignalSession, envelope: &Envelope) {
    if envelope.kind != types::SESSION_INCOMING {
        return;
    }
    if let Some(sid) = envelope.sid.as_deref() {
        let end = SessionEnd {
            reason: reason::REVOKED.into(),
        };
        let _ = signal
            .send_connected(Envelope::new(types::SESSION_END, end).with_sid(sid))
            .await;
    }
    tracing::info!("host incoming connection refused by local access policy");
}

// Presence rebuild backoff. Ticket-response and socket-open time are
// distinct: >=30s starts a random 1..5s backoff; repeated short failures
// double the delay up to the server limit.
pub struct PresenceRetry {
    backoff: bool,
    initial_requests: u8,
    delay_seconds: u32,
    maximum_seconds: u32,
    last_room_response: Option<Instant>,
}
impl Default for PresenceRetry {
    fn default() -> Self {
        Self {
            initial_requests: 0,
            backoff: false,
            delay_seconds: 0,
            maximum_seconds: farwing_protocol::timing::MAX_RECONNECT_DELAY_S,
            last_room_response: None,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Disconnect {
    Stop,
    CheckAccount,
    Retry(Duration),
}

impl Disconnect {
    /// Revoking a presence socket is not the same as disabling host access.
    pub fn session_ended() -> anyhow::Error {
        SignalFailure::Kicked(String::new()).into()
    }
}

impl PresenceRetry {
    pub fn state(&self) -> PresenceState {
        if self.backoff {
            PresenceState::Reconnecting
        } else {
            PresenceState::Connecting
        }
    }

    pub fn ticket_failed(&mut self, error: &anyhow::Error, direct: bool) -> Option<Duration> {
        if error
            .downcast_ref::<ApiFailure>()
            .is_some_and(|e| e.retires_account() || e.invalid_device())
        {
            return None;
        }
        if self.backoff {
            return Some(self.failed_backoff_request());
        }
        self.initial_requests += 1;
        if self.initial_requests >= 3 {
            if !direct {
                return None;
            }
            // Keep trying while the host is still serving direct participants.
            self.backoff = true;
        }
        Some(Duration::from_millis(500))
    }

    pub fn disconnected(&mut self, result: &Result<()>) -> Disconnect {
        match result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<SignalFailure>())
        {
            // Removal and disconnecting a valid device use the same close code.
            Some(SignalFailure::Kicked(why)) if why == reason::REVOKED => Disconnect::CheckAccount,
            Some(SignalFailure::Kicked(_)) => Disconnect::Stop,
            _ => {
                self.backoff = true;
                self.initial_requests = 0;
                Disconnect::Retry(self.lost_room())
            }
        }
    }

    pub fn room_response(&mut self, room: &RealtimeTicket) {
        if room.max_reconnect_delay_s > 0 {
            self.maximum_seconds = room.max_reconnect_delay_s;
        }
        self.last_room_response = Some(Instant::now());
    }
    fn lost_room(&mut self) -> Duration {
        if self
            .last_room_response
            .is_none_or(|time| time.elapsed() >= Duration::from_secs(30))
        {
            self.delay_seconds = rand::random_range(1..=5);
        } else {
            self.delay_seconds = self
                .delay_seconds
                .saturating_mul(2)
                .min(self.maximum_seconds);
        }
        self.delay_seconds = self.delay_seconds.max(1);
        Duration::from_secs(self.delay_seconds as u64)
    }
    fn failed_backoff_request(&mut self) -> Duration {
        self.delay_seconds = self
            .delay_seconds
            .saturating_mul(2)
            .min(self.maximum_seconds)
            .max(1);
        Duration::from_secs(self.delay_seconds as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::signal::router::Router;
    use std::sync::Arc;

    #[test]
    fn removal_confirms_the_login_but_replacement_stops_without_rechecking() {
        let mut retry = PresenceRetry::default();
        let closed = |reason: &str| Err(SignalFailure::Kicked(reason.to_owned()).into());
        assert_eq!(
            retry.disconnected(&closed(reason::REVOKED)),
            Disconnect::CheckAccount
        );
        assert_eq!(
            retry.disconnected(&closed(reason::REPLACED)),
            Disconnect::Stop
        );
        assert_eq!(
            Disconnect::session_ended().to_string(),
            crate::i18n::t().session.ended_session
        );
    }

    #[test]
    fn a_host_with_direct_peers_keeps_requesting_tickets() {
        let offline = anyhow::anyhow!("offline");
        for serving_direct in [false, true] {
            let mut retry = PresenceRetry::default();
            for _ in 0..2 {
                assert_eq!(
                    retry.ticket_failed(&offline, serving_direct),
                    Some(Duration::from_millis(500))
                );
            }
            assert_eq!(
                retry.ticket_failed(&offline, serving_direct).is_some(),
                serving_direct
            );
            if serving_direct {
                assert_eq!(
                    retry.ticket_failed(&offline, true),
                    Some(Duration::from_secs(1))
                );
            }
        }
    }

    #[tokio::test]
    async fn account_presence_refuses_incoming_sessions_without_going_offline() {
        let router = Router::new();
        let mut signal = SignalSession::offline(Arc::clone(&router));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for sid in ["first", "second"] {
            router.register(sid, tx.clone());
            router.inject(Envelope::new(types::RTC_CANDIDATE, ()).with_sid(sid));
            router.inject(Envelope::new(types::SESSION_INCOMING, ()).with_sid(sid));
        }
        let replies = async {
            for sid in ["first", "second"] {
                let reply = rx.recv().await.unwrap();
                assert_eq!(reply.kind, types::SESSION_END);
                assert_eq!(reply.sid.as_deref(), Some(sid));
                assert_eq!(reply.body::<SessionEnd>().unwrap().reason, reason::REVOKED);
            }
        };
        tokio::time::timeout(Duration::from_secs(2), run_account(&mut signal, replies))
            .await
            .unwrap()
            .unwrap();
        signal.close().await.unwrap();
    }
}
