//! A receiving controller and a publisher exchange CONTROL over FCT and
//! SESSION over the negotiated reliable data channel.
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use farwing_client_core::features::stream_control::{
    controller::viewer::ViewerControl,
    wire::{self, SessionBody},
};
use farwing_client_core::protocol::peer::{self, channel};
use farwing_client_core::session::controller::video::preferred_track;
use farwing_net::{
    channel::Channel,
    fct::{ControlReceiver, FctControl},
    rtc::{
        ConnectionCore,
        controller::{ControllerPeer, PeerState},
    },
};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

enum Event {
    Open(Channel),
    Connected,
    Hello(u16, Bytes),
    Session(Bytes),
}

pub struct Endpoint {
    pub receiver: ControlReceiver,
    fct: FctControl,
    events: mpsc::UnboundedReceiver<Event>,
}

impl Endpoint {
    fn new(core: &ConnectionCore) -> (Self, mpsc::UnboundedSender<Event>) {
        let (tx, events) = mpsc::unbounded_channel();
        let control = tx.clone();
        let receiver: ControlReceiver = Arc::new(move |id, data| {
            let _ = control.send(Event::Hello(id, Bytes::copy_from_slice(data)));
            Ok(())
        });
        (
            Self {
                receiver,
                fct: core.control.clone(),
                events,
            },
            tx,
        )
    }

    async fn next(&mut self) -> Result<Event> {
        self.events.recv().await.context("channel closed")
    }

    async fn open(&mut self, mut viewer: Option<&mut ViewerControl>) -> Result<(Channel, Channel)> {
        let mut control = None;
        let mut session = None;
        while control.is_none()
            || session.is_none()
            || viewer.as_ref().is_some_and(|v| !v.transport_connected())
        {
            match self.next().await? {
                Event::Connected => viewer.as_mut().unwrap().set_transport_connected(true),
                Event::Open(ch) => {
                    if let Some(viewer) = &mut viewer {
                        viewer.set_channel_open(ch.label(), true);
                    }
                    if ch.label() == channel::CONTROL {
                        self.fct.set_control_stream(ch.id(), true);
                        control = Some(ch);
                    } else {
                        session = Some(ch);
                    }
                }
                _ => bail!("unexpected application frame before both channels opened"),
            }
        }
        ensure!(self.fct.is_negotiated(), "expected negotiated FCT");
        Ok((control.unwrap(), session.unwrap()))
    }

    async fn hello(&mut self, ch: &Channel) -> Result<peer::ReceivedHello> {
        let Event::Hello(id, bytes) = self.next().await? else {
            bail!("expected FCT HELLO")
        };
        assert_eq!(id, ch.id());
        peer::decode_hello(&bytes)?.context("missing peer HELLO")
    }

    async fn session(&mut self) -> Result<wire::Received> {
        let Event::Session(bytes) = self.next().await? else {
            bail!("expected SESSION message")
        };
        wire::decode(&bytes)?.context("missing SESSION frame")
    }
}

fn observe(ch: &Channel, events: &mpsc::UnboundedSender<Event>) {
    if ch.label() == channel::SESSION {
        let tx = events.clone();
        ch.on_message(Box::new(move |data| {
            let _ = tx.send(Event::Session(data));
            Box::pin(async {})
        }));
    } else if ch.label() != channel::CONTROL {
        return;
    }
    let tx = events.clone();
    let opened = ch.downgrade();
    ch.on_open(Box::new(move || {
        if let Some(ch) = opened.upgrade() {
            let _ = tx.send(Event::Open(ch));
        }
        Box::pin(async {})
    }));
}

pub fn host_channels(core: &ConnectionCore) -> Endpoint {
    let (endpoint, tx) = Endpoint::new(core);
    core.on_channel(Box::new(move |ch| {
        observe(&ch, &tx);
        Box::pin(async {})
    }));
    endpoint
}

pub fn controller_channels(peer: &ControllerPeer, channels: &[Channel]) -> Endpoint {
    let (endpoint, tx) = Endpoint::new(peer.core());
    for ch in channels {
        observe(ch, &tx);
    }
    peer.on_state(move |state| {
        if state == PeerState::Connected {
            let _ = tx.send(Event::Connected);
        }
    });
    endpoint
}

pub async fn start_viewing(viewer: Endpoint, host: Endpoint) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), exchange(viewer, host))
        .await
        .context("timed out opening viewer channels or requesting capture")?
}

async fn exchange(mut viewer: Endpoint, mut host: Endpoint) -> Result<()> {
    let mut control = ViewerControl::new(peer::hello(&[]));
    let ((viewer_control, viewer_session), (host_control, host_session)) =
        tokio::try_join!(viewer.open(Some(&mut control)), host.open(None))?;

    let hello = control.hello_request(None).context("HELLO unavailable")?;
    viewer.fct.send_control(&viewer_control, hello).await?;
    let request = host.hello(&host_control).await?;
    assert!(!request.response && request.hello.features.is_empty());
    let reply = peer::hello_response(&peer::hello(&[]), request.request_id);
    host.fct.send_control(&host_control, reply).await?;
    let answer = viewer.hello(&viewer_control).await?;
    assert!(answer.response && answer.request_id == request.request_id);
    assert!(control.receive_hello(answer).is_none());
    assert!(control.handshake.status().ready());

    let displays = |revision, track| {
        SessionBody::Displays(wire::Displays {
            revision,
            active: 7,
            displays: vec![wire::Display {
                id: 7,
                width: 1280,
                height: 720,
                primary: true,
                track,
                ..Default::default()
            }],
        })
    };
    host_session
        .send_all([wire::push(displays(1, -1)).into()], || true)
        .await?;
    let Some(SessionBody::Displays(list)) = viewer.session().await?.body else {
        bail!("expected display list")
    };
    control.apply_displays(list);
    let id = control.first_screen().context("no desktop available")?;
    let (sequence, request) = control.capture(id, true)?;
    viewer_session.send_all([request.into()], || true).await?;
    let capture = host.session().await?;
    assert!(!capture.response && capture.sequence() == sequence);
    assert!(matches!(
        capture.body,
        Some(SessionBody::Capture(wire::CaptureControl {
            screen_id: 7,
            start: true,
            ..
        }))
    ));
    let reply = wire::response(capture.request_id, displays(2, 0));
    host_session.send_all([reply.into()], || true).await?;
    let response = viewer.session().await?;
    assert!(response.response && response.sequence() == sequence);
    let Some(SessionBody::Displays(list)) = response.body else {
        bail!("missing capture response")
    };
    control.apply_displays(list);
    assert_eq!(preferred_track(&control.screens, Some(id), None), Some(0));
    Ok(())
}
