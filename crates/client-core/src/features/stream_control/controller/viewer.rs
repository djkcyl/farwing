//! Viewing control shared by a receive-only client and the full desktop controller.
//! Local endpoints consume the transitions they support.
use super::handshake::Handshake;
use crate::features::stream_control::{
    display::RemoteScreen,
    wire::{self, CaptureControl, SessionBody},
};
use crate::i18n::t;
use crate::protocol::peer::{Hello, ReceivedHello};
use anyhow::{Result, ensure};

pub struct ViewerControl {
    pub handshake: Handshake,
    transport_connected: bool,
    displays_revision: Option<u64>,
    pub screens_generation: u64,
    pub screens: Vec<RemoteScreen>,
    pub current_screen_id: i32,
    /// SESSION and annotation requests share this sequence.
    pub next_sequence: i64,
}

impl ViewerControl {
    pub fn new(local: Hello) -> Self {
        Self {
            handshake: Handshake::new(local),
            transport_connected: false,
            displays_revision: None,
            screens_generation: 0,
            screens: Vec::new(),
            current_screen_id: 0,
            next_sequence: 1,
        }
    }

    pub fn set_transport_connected(&mut self, connected: bool) {
        self.transport_connected = connected;
    }

    pub fn transport_connected(&self) -> bool {
        self.transport_connected
    }

    pub fn set_channel_open(&mut self, label: &str, open: bool) -> bool {
        if !self.handshake.set_channel_open(label, open) {
            return false;
        }
        if !open {
            // Retain the old picture for the UI, but wait for a fresh list before capture.
            self.displays_revision = None;
        }
        true
    }

    pub fn hello_request(&self, color: Option<u32>) -> Option<Vec<u8>> {
        let status = self.handshake.status();
        (self.transport_connected && status.control_open && !status.connected)
            .then(|| self.handshake.request(color))
    }

    pub fn receive_hello(&mut self, received: ReceivedHello) -> Option<Vec<u8>> {
        self.handshake.receive(received)
    }

    /// None for a stale list. The result tells an input owner if any binding was lost.
    pub fn apply_displays(&mut self, list: wire::Displays) -> Option<bool> {
        if self
            .displays_revision
            .is_some_and(|revision| list.revision < revision)
        {
            return None;
        }
        self.displays_revision = Some(list.revision);
        self.screens_generation = self.screens_generation.wrapping_add(1);
        self.current_screen_id = list.active;
        let screens: Vec<_> = list
            .displays
            .into_iter()
            .filter_map(RemoteScreen::from_wire)
            .collect();
        let lost = self.screens.iter().any(|old| {
            !screens.iter().any(|new| {
                old.binding() == new.binding() && old.video_track_index == new.video_track_index
            })
        });
        self.screens = screens;
        Some(lost)
    }

    pub fn first_screen(&self) -> Option<i32> {
        if !self.transport_connected
            || !self.handshake.status().ready()
            || self.displays_revision.is_none()
        {
            return None;
        }
        self.screens
            .iter()
            .find(|screen| screen.id >= 0 && !screen.display.is_camera())
            .map(|screen| screen.id)
    }

    pub fn ensure_ready(&self) -> Result<()> {
        let status = self.handshake.status();
        ensure!(
            status.control_open,
            "{}",
            t().features.stream_control_channel_closed
        );
        ensure!(
            status.session_open,
            "{}",
            t().features.stream_session_channel_closed
        );
        ensure!(
            status.connected,
            "{}",
            t().features.stream_peer_negotiation_pending
        );
        Ok(())
    }

    pub fn request(&mut self, body: SessionBody) -> (i64, Vec<u8>) {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        (sequence, wire::request(sequence, body))
    }

    pub fn capture(&mut self, screen_id: i32, start: bool) -> Result<(i64, Vec<u8>)> {
        self.ensure_ready()?;
        ensure!(
            screen_id >= 0 && self.screens.iter().any(|s| s.id == screen_id),
            "{}",
            t().features.stream_display_unavailable
        );
        Ok(self.request(SessionBody::Capture(CaptureControl {
            screen_id,
            start,
            track: None,
        })))
    }

    /// The all-screen operation keeps its slots during an audio-only interval.
    pub fn capture_all(&mut self, start: bool) -> Result<(i64, Vec<u8>)> {
        self.ensure_ready()?;
        Ok(self.request(SessionBody::Capture(CaptureControl {
            screen_id: -1,
            start,
            track: None,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::peer::{self, channel};

    fn displays(revision: u64, id: i32) -> wire::Displays {
        wire::Displays {
            revision,
            active: id,
            displays: vec![wire::Display {
                id,
                width: 1280,
                height: 720,
                track: 0,
                ..Default::default()
            }],
        }
    }

    #[test]
    fn receive_only_viewer_can_capture_with_just_control_and_session() -> Result<()> {
        let mut viewer = ViewerControl::new(peer::hello(&[]));
        viewer.set_channel_open(channel::CONTROL, true);
        assert!(viewer.hello_request(None).is_none());
        viewer.set_transport_connected(true);
        let hello = peer::decode_hello(&viewer.hello_request(None).unwrap())?.unwrap();
        assert!(hello.hello.features.is_empty());
        let reply = peer::hello_response(&peer::hello(&[]), hello.request_id);
        viewer.receive_hello(peer::decode_hello(&reply)?.unwrap());
        assert!(viewer.hello_request(None).is_none());
        assert_eq!(viewer.apply_displays(displays(2, 9)), Some(false));
        assert_eq!(viewer.first_screen(), None);
        viewer.set_channel_open(channel::SESSION, true);
        assert_eq!(viewer.apply_displays(displays(1, 7)), None);
        assert_eq!(viewer.first_screen(), Some(9));
        assert!(viewer.capture(7, true).is_err());
        assert!(viewer.capture(-1, true).is_err());
        let (sequence, frame) = viewer.capture(9, true)?;
        let request = wire::decode(&frame)?.unwrap();
        assert_eq!(request.sequence(), sequence);
        assert!(matches!(
            request.body,
            Some(SessionBody::Capture(CaptureControl {
                screen_id: 9,
                start: true,
                track: None
            }))
        ));
        assert_eq!(viewer.apply_displays(displays(3, 10)), Some(true));
        viewer.set_channel_open(channel::SESSION, false);
        assert!(viewer.capture(10, true).is_err());
        viewer.set_channel_open(channel::SESSION, true);
        viewer.receive_hello(peer::decode_hello(&reply)?.unwrap());
        assert_eq!(viewer.first_screen(), None);
        viewer.apply_displays(displays(1, 4));
        assert_eq!(viewer.first_screen(), Some(4));
        Ok(())
    }
}
