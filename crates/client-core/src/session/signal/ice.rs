//! In-session ICE recovery. Connection rebuilds are owned by the viewing session.
use std::time::Duration;
use tokio::time::Instant;

const SETTLE: Duration = Duration::from_secs(2);
const REOPEN: Duration = Duration::from_millis(200);

pub enum NetworkEvent {
    Route,
    Resume,
}

pub struct IceRecovery<Path> {
    path: Path,
    check_path: bool,
    forced: bool,
    on_reopen: bool,
    deadline: Option<Instant>,
    attempts: u32,
}

impl<Path: PartialEq> IceRecovery<Path> {
    pub fn new(path: Path) -> Self {
        Self {
            path,
            check_path: false,
            forced: false,
            on_reopen: false,
            deadline: None,
            attempts: 0,
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn network_event(&mut self, event: NetworkEvent, now: Instant) {
        match event {
            NetworkEvent::Route => self.check_path = true,
            NetworkEvent::Resume => self.forced = true,
        }
        self.deadline.get_or_insert(now + SETTLE);
    }

    pub fn relays_replaced(&mut self, now: Instant) {
        self.forced = true;
        self.deadline = Some(now);
    }

    pub fn signaling_opened(&mut self, disconnected: bool, now: Instant) {
        if std::mem::take(&mut self.on_reopen) || disconnected {
            self.forced = true;
            self.deadline = Some(now + REOPEN);
        }
    }

    pub fn disconnected(&mut self, now: Instant) {
        self.deadline.get_or_insert(now + SETTLE);
    }

    pub fn connected(&mut self) {
        self.attempts = 0;
        if !self.check_path && !self.forced {
            self.deadline = None;
        }
    }

    /// Sample the default route only once, after a burst of interface notifications.
    pub fn restart_due(
        &mut self,
        disconnected: bool,
        signaling_online: bool,
        current_path: impl FnOnce() -> Path,
    ) -> Option<u32> {
        self.deadline = None;
        let mut required = std::mem::take(&mut self.forced) || disconnected;
        if std::mem::take(&mut self.check_path) {
            let path = current_path();
            required |= self.path != path;
            self.path = path;
        }
        if !required || self.attempts >= 3 {
            return None;
        }
        if !signaling_online {
            self.on_reopen = true;
            return None;
        }
        self.attempts += 1;
        Some(self.attempts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_changed_path_or_resume_restarts_a_healthy_peer() {
        let mut recovery = IceRecovery::new(1);
        let now = Instant::now();
        recovery.network_event(NetworkEvent::Route, now);
        recovery.network_event(NetworkEvent::Route, now + Duration::from_millis(50));
        assert_eq!(recovery.deadline(), Some(now + Duration::from_secs(2)));
        assert_eq!(recovery.restart_due(false, true, || 1), None);
        recovery.network_event(NetworkEvent::Route, now);
        assert_eq!(recovery.restart_due(false, true, || 2), Some(1));
        recovery.network_event(NetworkEvent::Resume, now);
        recovery.connected();
        assert!(recovery.deadline().is_some());
        assert_eq!(
            recovery.restart_due(false, true, || unreachable!()),
            Some(1)
        );
    }

    #[test]
    fn offline_restart_waits_for_signaling_and_connected_resets_the_budget() {
        let mut recovery = IceRecovery::new(());
        let now = Instant::now();
        recovery.disconnected(now);
        recovery.connected();
        assert_eq!(recovery.deadline(), None);
        recovery.relays_replaced(now);
        assert_eq!(recovery.deadline(), Some(now));
        assert_eq!(recovery.restart_due(false, false, || ()), None);
        recovery.signaling_opened(false, now);
        assert_eq!(recovery.deadline(), Some(now + Duration::from_millis(200)));
        assert_eq!(recovery.restart_due(false, true, || ()), Some(1));
        for expected in [Some(2), Some(3), None] {
            recovery.disconnected(now);
            assert_eq!(recovery.restart_due(true, true, || ()), expected);
        }
        recovery.connected();
        recovery.disconnected(now);
        assert_eq!(recovery.restart_due(true, true, || ()), Some(1));
    }
}
