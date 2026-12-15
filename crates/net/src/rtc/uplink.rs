//! Common sender setup. Track count, direction and codec selection belong to the caller.
use super::ConnectionCore;
use crate::rtcp_timing::RtcpTiming;
use crate::send::Transport;
use anyhow::Result;
use std::sync::Arc;
use webrtc::api::APIBuilder;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::ice_transport::ice_protocol::RTCIceProtocol;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;

pub fn sender_media(
    transport: &Transport,
    aggressive_punching: bool,
    keep: impl Fn(&farwing_rtc_wire::VideoCodec) -> bool,
) -> Result<(MediaEngine, Registry, SettingEngine)> {
    let mut registry = Registry::new();
    registry.add(Box::new(transport.clone()));
    registry.add(Box::new(RtcpTiming::new()));
    let mut media = MediaEngine::default();
    farwing_rtc_wire::register_codecs_where(&mut media, keep)?;
    // Append the browser extension last so forwarded packets keep identical IDs.
    farwing_rtc_wire::register_header_extensions(
        &mut media,
        &[farwing_rtc_wire::DEPENDENCY_DESCRIPTOR_URI],
    )?;
    let mut settings = ConnectionCore::settings(aggressive_punching);
    settings.enable_sender_rtx(true);
    settings.enable_sender_rsfec(true);
    Ok((media, registry, settings))
}

pub async fn open(
    transport: &Transport,
    ice_servers: Vec<RTCIceServer>,
    aggressive_punching: bool,
    receive_video: bool,
    keep: impl Fn(&farwing_rtc_wire::VideoCodec) -> bool,
) -> Result<Arc<RTCPeerConnection>> {
    let (mut media, mut registry, settings) = sender_media(transport, aggressive_punching, keep)?;
    if receive_video {
        registry.add(Box::new(
            webrtc::interceptor::nack::generator::Generator::builder(),
        ));
        registry.add(Box::new(
            webrtc::interceptor::report::receiver::ReceiverReport::builder(),
        ));
        registry =
            webrtc::api::interceptor_registry::configure_twcc_receiver_only(registry, &mut media)?;
    }
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_setting_engine(settings)
        .build();
    Ok(Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers,
            ..Default::default()
        })
        .await?,
    ))
}

/// One sender represents the shared DTLS transport of every track on the uplink.
pub fn bind(
    pc: &RTCPeerConnection,
    sender: &RTCRtpSender,
    transport: &Transport,
    on_state: impl Fn(RTCPeerConnectionState) + Send + Sync + 'static,
    on_route: impl Fn(&Transport, &'static str) + Send + Sync + 'static,
) {
    let state_transport = transport.clone();
    let dtls = Arc::downgrade(&sender.transport());
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let connected = state == RTCPeerConnectionState::Connected;
        state_transport.network(connected);
        on_state(state);
        let transport = state_transport.clone();
        let dtls = dtls.clone();
        Box::pin(async move {
            if connected && let Some(dtls) = dtls.upgrade() {
                transport.srtp_overhead(dtls.rtp_authentication_overhead().await);
            }
        })
    }));
    let transport = transport.clone();
    sender
        .transport()
        .ice_transport()
        .on_selected_candidate_pair_change(Box::new(move |pair| {
            let route = super::connection_route(
                pair.local.typ,
                &pair.local.address,
                pair.remote.typ,
                &pair.remote.address,
            );
            transport.route_changed();
            on_route(&transport, route);
            let tcp = pair.local.protocol == RTCIceProtocol::Tcp;
            let ipv6 = pair
                .local
                .address
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_ipv6());
            let transport = transport.clone();
            Box::pin(async move {
                let network = if ipv6 { 40 } else { 20 } + if tcp { 20 } else { 8 };
                transport.route(network, 1280);
            })
        }));
}
