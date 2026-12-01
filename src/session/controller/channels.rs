//! Controller-side channel bindings, shared by every lease on the same connection.
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::{NativeEndpoints, StreamControlHandle};
use crate::media::{ConnectionMediaOptions, ConnectionMediaProfile, LocalDisplayInfo, TransportChoice};
use crate::protocol::peer::{self, feature};
use crate::transport::rtc::{IceServer, NativePeer};
use anyhow::Result;
use farwing_client_core::session::controller::channels::{self, SessionChannels};
use farwing_client_core::session::controller::peer::SessionPeer;
use farwing_net::channel::Channel;
use farwing_net::rtc::ConnectionCore;
use std::sync::Arc;

impl NativePeer {
    pub async fn new(ice_servers: Vec<IceServer>, transport: TransportChoice) -> Result<Self> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        connect(ice_servers, transport, profile).await
    }
}

pub(super) async fn connect(
    ice_servers: Vec<IceServer>,
    transport: TransportChoice,
    profile: ConnectionMediaProfile,
) -> Result<NativePeer> {
    // The shared peer is bound with the shared stream controls; the wrapper
    // of them that carries the devices of this application comes out beside.
    let mut native = None;
    let slot = &mut native;
    let peer = SessionPeer::with_channels(
        ice_servers,
        transport,
        crate::transport::nat::config(),
        async move |core: &ConnectionCore, performance| {
            let channels = core.open_channels().await?;
            // The controller opens every channel before negotiation.
            core.on_channel(Box::new(move |channel| {
                tracing::warn!(label = channel.label(), "ignored a data channel opened by the host");
                Box::pin(async {})
            }));
            let (bound, stream_control) = bind(core, channels, performance, profile);
            *slot = Some(stream_control);
            Ok(bound)
        },
    )
    .await?;
    Ok(NativePeer::assemble(peer, native.expect("the channels were bound")))
}

impl NativeEndpoints {
    pub(crate) fn native() -> Self {
        crate::features::remote_input::use_platform_timer();
        Self {
            microphone: crate::media::microphone::Microphone::new(),
            clipboard: crate::features::clipboard::Clipboard::new(),
            drag_drop: crate::features::drag_drop::controller::Controller::new(
                crate::features::drag_drop::Windows,
            ),
            files: Arc::new(crate::features::file_transfer::Transport::default()),
            mouse: Default::default(),
            audio: crate::media::audio::AudioPlayback::new(),
        }
    }
}

fn controller_hello() -> peer::Hello {
    let mut hello = peer::hello(&[
        feature::TOUCH,
        feature::PEN,
        feature::DISPLAY_CONFIG,
        feature::DISPLAY_VIRTUAL,
        feature::CLIPBOARD,
        feature::CLIPBOARD_FILES,
        feature::FILES,
        feature::CURSOR_PARTICIPANTS,
    ]);
    if crate::features::stream_control::controller_recovery() {
        hello.features.insert(feature::VIDEO_RECOVERY.into(), 1);
    }
    hello
}

/// Bind the channels of a session to the shared features and to the ones of
/// this application; the stream controls come back with its devices.
fn bind(
    core: &ConnectionCore,
    local_channels: Vec<Channel>,
    performance: PerformanceMonitor,
    profile: ConnectionMediaProfile,
) -> (SessionChannels, StreamControlHandle) {
    let (stream_control, control_messages, echo_responses) =
        StreamControlHandle::new(profile, performance, NativeEndpoints::native(), controller_hello());
    let bound = channels::bind(
        core,
        local_channels,
        (*stream_control).clone(),
        control_messages,
        echo_responses,
        Arc::new(stream_control.drag_drop().clone()),
    );
    (bound, stream_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{file_transfer, port_mapping};
    use crate::protocol::host_event::encode_permissions;
    use crate::protocol::peer::channel as label;
    use bytes::Bytes;
    use farwing_net::nat;
    use farwing_protocol::caps;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn controller_routes_session_and_fct_to_the_same_transfer() -> Result<()> {
        let core = ConnectionCore::new(
            Default::default(),
            webrtc::interceptor::registry::Registry::new(),
            ConnectionCore::settings(false),
            Default::default(),
            nat::Config {
                aggressive_punching: false,
                port_mapping: false,
                discovery: Arc::new(nat::Discovery::new(|| None)),
            },
        )
        .await?;
        let (channels, stream_control) = bind(
            &core,
            core.open_channels().await?,
            PerformanceMonitor::new(""),
            ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?,
        );
        let control = &stream_control;
        let mapping = &channels.port_mapping;
        control.set_transport_connected(true);
        control.set_data_channel_open(label::CONTROL, true);
        let local = peer::decode_hello(&control.hello_request(None).unwrap())?.unwrap();
        assert!(local.hello.has(feature::FILES));
        let route = async |label: &str, data: Vec<u8>| {
            channels::route_message(label, &Bytes::from(data), control, mapping, &(), None).await;
        };
        let hello = peer::hello(&[peer::feature::FILES]);
        (channels.control_receiver)(0, &peer::hello_response(&hello, 1))?;
        let grants = vec![caps::FILES.to_owned(), caps::PORTS.to_owned()];
        route(label::SESSION, encode_permissions(grants.clone())).await;
        assert_eq!(control.granted(), Some(grants));
        let files = control.file_transfer();
        let transfer = files.register(CancellationToken::new())?;
        let credit = files.credit(&transfer).await? + 100;
        route(label::BULK, file_transfer::wire::flow(transfer.id, credit)).await;
        assert_eq!(files.credit(&transfer).await?, credit);

        // A port stream can have the same number as a file transfer.
        let (_port, mut received) = mapping.register(transfer.id, CancellationToken::new())?;
        route(label::TUNNEL, port_mapping::wire::encode_flow(transfer.id, credit + 1)).await;
        assert_eq!(files.credit(&transfer).await?, credit);
        let packet = Bytes::from_static(b"test");
        route(label::DGRAM, port_mapping::wire::encode_datagram(transfer.id, packet.clone())).await;
        assert!(matches!(received.try_recv()?, port_mapping::Inbound::Datagram(data) if data == packet));

        (channels.control_receiver)(0, &encode_permissions(vec![caps::PORTS.into()]))?;
        assert!(transfer.stopped());
        assert!(mapping.contains(transfer.id));
        channels.workers.close().await;
        core.close().await
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::features::file_transfer::{Inbound, wire};
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use crate::protocol::host_event;
    use crate::transport::transfer::{Chunk, kind};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn linux_routes_file_frames_and_stops_the_stream_on_revocation() {
        let profile = ConnectionMediaOptions::default()
            .resolve(LocalDisplayInfo::FALLBACK)
            .unwrap();
        let (control, _outgoing, _echo) =
            StreamControlHandle::new(profile, PerformanceMonitor::new(""));
        let mapping = Arc::new(crate::features::port_mapping::Transport::default());
        use farwing_protocol::caps::{FILES, VIEW};
        control
            .handle_protocol_message(&peer::hello_response(peer::Role::Controller, 1))
            .unwrap();
        control
            .handle_protocol_message(&host_event::encode_permissions(vec![VIEW.into(), FILES.into()]))
            .unwrap();
        let mut transfer = control
            .file_transfer()
            .register(CancellationToken::new())
            .unwrap();

        let done = wire::ItemDone::new(transfer.id, 2, wire::code::OK);
        route_message(
            label::SESSION,
            &wire::item_done(done.clone()).into(),
            &control,
            &mapping,
            None,
        )
        .await;
        assert!(matches!(transfer.inbound.try_recv().unwrap(), Inbound::ItemDone(value) if value == done));

        let chunk = Chunk {
            stream: transfer.id,
            kind: kind::FILE,
            offset: 0,
            data: Bytes::from_static(b"file"),
            last: true,
            entry: 2,
        };
        route_message(
            label::BULK,
            &wire::chunk(&chunk).into(),
            &control,
            &mapping,
            None,
        )
        .await;
        assert!(matches!(transfer.inbound.try_recv().unwrap(), Inbound::Chunk(value) if value == chunk));

        control
            .handle_protocol_message(&host_event::encode_permissions(vec![VIEW.into()]))
            .unwrap();
        assert!(transfer.stopped());
    }
}
