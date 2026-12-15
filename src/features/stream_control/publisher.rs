//! Sending-side business protocol; deliberately separate from viewer consumers.
use super::wire::{SessionBody, microphone_state};
use super::MAX_CUSTOM_BITRATE_MBPS;
use anyhow::Result;
use crate::media::capture::Screen;
use crate::media::publish::{VideoConfig, format, parameters};
use crate::protocol::peer::{self, feature};

mod displays;
pub(crate) use displays::{display_list, receive_session, refuse};

/// A `MicrophonePolicy` request of the controller.
pub(crate) struct MicrophonePolicy {
    pub enabled: bool,
    request_id: u32,
}
pub(crate) fn microphone_policy(bytes: &[u8]) -> Result<Option<MicrophonePolicy>> {
    let Some(received) = super::wire::decode(bytes)? else {
        return Ok(None);
    };
    let Some(SessionBody::MicrophonePolicy(policy)) = received.body else {
        return Ok(None);
    };
    anyhow::ensure!(received.request_id != 0, "麦克风请求缺少标识");
    Ok(Some(MicrophonePolicy {
        enabled: policy.enabled,
        request_id: received.request_id,
    }))
}
impl MicrophonePolicy {
    /// The answer: carried out, or the refusal's code and reason.
    pub fn response(&self, result: std::result::Result<(), (&str, &str)>) -> Vec<u8> {
        super::wire::answer(self.request_id, result)
    }
}

/// A `ControlTurn` request of the controller.
pub(crate) struct ControlTurn {
    pub take: bool,
    pub automatic: bool,
    pub ask: bool,
    request_id: u32,
}
pub(crate) fn control_turn(bytes: &[u8]) -> Result<Option<ControlTurn>> {
    let Some(received) = super::wire::decode(bytes)? else {
        return Ok(None);
    };
    let Some(SessionBody::ControlTurn(request)) = received.body else {
        return Ok(None);
    };
    anyhow::ensure!(received.request_id != 0, "控制权请求缺少标识");
    Ok(Some(ControlTurn {
        take: request.take,
        automatic: request.automatic,
        ask: request.ask,
        request_id: received.request_id,
    }))
}
impl ControlTurn {
    /// The answer: carried out (taken or given back), or the refusal's code
    /// and reason.
    pub fn response(&self, result: std::result::Result<(), (&str, &str)>) -> Vec<u8> {
        super::wire::answer(self.request_id, result)
    }
}

/// Host virtual microphone state (one of [`microphone_state`]).
pub(crate) fn microphone_event(state: i32) -> Vec<u8> {
    debug_assert!(matches!(
        state,
        microphone_state::ACTIVE | microphone_state::INACTIVE | microphone_state::RESTART
    ));
    super::wire::push(SessionBody::Microphone(super::wire::MicrophoneState { state }))
}

/// `HOST_EVENT` announcing a locally confirmed update of this host.
pub(crate) fn update_started() -> Vec<u8> {
    crate::protocol::host_event::encode(crate::protocol::host_event::kind::UPDATING, "")
}

pub(crate) use farwing_client_core::session::host::ConnectOptions;

/// Clipboard support of a peer: 0 none, 1 text and images, 2 also files.
fn clipboard_level(features: &peer::Hello) -> i32 {
    if features.has(feature::CLIPBOARD_FILES) {
        2
    } else if features.has(feature::CLIPBOARD) {
        1
    } else {
        0
    }
}

fn host_hello() -> peer::Hello {
    let mut hello = peer::hello(&[
        feature::DISPLAY_CONFIG,
        feature::DISPLAY_VIRTUAL,
        feature::CLIPBOARD,
        feature::CLIPBOARD_FILES,
        feature::FILES,
        feature::CURSOR_PARTICIPANTS,
        feature::VIDEO_RECOVERY,
        feature::ANNOTATION,
    ]);
    if crate::platform::pointer_input_available() {
        hello.features.insert(feature::TOUCH.into(), 1);
        hello.features.insert(feature::PEN.into(), 1);
    }
    if crate::platform::secure_attention_available() {
        hello.features.insert(feature::INPUT_SAS.into(), 1);
    }
    hello
}

/// `HELLO` sent by the host when its control channel opens.
pub(crate) fn hello_request() -> Vec<u8> {
    peer::hello_request(&host_hello())
}


#[derive(Default)]
pub(crate) struct Received {
    pub messages: Vec<Vec<u8>>,
    pub handshake_complete: bool,
    pub handshake_request: bool,
    pub cursor_color: Option<u32>,
    pub refresh_state: bool,
    pub clipboard: Option<i32>,
    pub files: Option<crate::features::file_transfer::host::Capabilities>,
    pub media_active: Option<bool>,
}
impl From<Vec<Vec<u8>>> for Received {
    fn from(messages: Vec<Vec<u8>>) -> Self {
        Self {
            messages,
            ..Default::default()
        }
    }
}
/// The host's quality of `quality`.
pub(crate) fn quality_of(
    quality: farwing_protocol::session::Quality,
) -> parameters::Quality {
    use parameters::Quality;
    use crate::media::geometry::Tier;
    use farwing_protocol::session::Quality as Q;
    match quality {
        Q::Low => Quality::Tier(Tier::P720),
        Q::Standard => Quality::Tier(Tier::P1080),
        Q::High => Quality::Tier(Tier::P1440),
        Q::Ultra => Quality::Tier(Tier::P2160),
        Q::Auto => Quality::Auto,
        Q::Custom => Quality::Custom,
        Q::Lossless => Quality::Lossless,
    }
}

/// The frame rates a stream takes.
const FPS: std::ops::RangeInclusive<u32> = 1..=240;
/// The custom bitrates a stream takes (kbit/s).
const BITRATE_KBPS: std::ops::RangeInclusive<u32> = 1_000..=MAX_CUSTOM_BITRATE_MBPS * 1_000;

/// Whether the host takes `settings`.
pub(crate) fn valid(settings: &farwing_protocol::session::StreamSettings) -> bool {
    FPS.contains(&settings.fps)
        && (settings.quality != farwing_protocol::session::Quality::Custom
            || BITRATE_KBPS.contains(&settings.bitrate_kbps))
}

/// `config` asking for `settings`; `auto_start` is the tier automatic
/// quality starts from. The format is chosen separately ([`configure`]).
pub(crate) fn config_of(
    settings: &farwing_protocol::session::StreamSettings,
    auto_start: crate::media::geometry::Tier,
    mut config: VideoConfig,
) -> VideoConfig {
    use farwing_protocol::session::WeakNetwork;
    let fps = settings.fps.clamp(*FPS.start(), *FPS.end());
    config.fps = fps.min(config.maximum_fps.max(1));
    config.requested_fps = fps;
    config.fps_limit = fps;
    config.quality = quality_of(settings.quality);
    config.auto_tier = auto_start;
    config.bitrate = if settings.quality == farwing_protocol::session::Quality::Custom {
        settings
            .bitrate_kbps
            .clamp(*BITRATE_KBPS.start(), *BITRATE_KBPS.end())
            * 1_000
    } else {
        0
    };
    config.cursor_capture = settings.cursor;
    config.weak_network = match settings.weak_network {
        WeakNetwork::Bitrate => parameters::WeakNetwork::Bitrate,
        WeakNetwork::FrameRate => parameters::WeakNetwork::FrameRate,
    };
    config.cinema = settings.cinema;
    config.requested_codec = settings.codec.map(format::Codec::of);
    config
}

/// Choose the format of `config` for `screen`: the requested codec, 4:4:4
/// and HDR where they are possible.
pub(crate) fn configure(
    settings: &farwing_protocol::session::StreamSettings,
    screen: &Screen,
    config: &mut VideoConfig,
    negotiated: &format::Negotiated,
) -> Result<()> {
    let mut next = config_of(settings, config.auto_tier, *config);
    next.revision = next.revision.wrapping_add(1);
    negotiated.apply_requested(
        &mut next,
        if settings.chroma444 { 3 } else { 1 },
        settings.hdr,
        (screen.width, screen.height),
    )?;
    *config = next;
    tracing::info!(
        fps = config.fps,
        quality = ?config.quality,
        format = ?config.format,
        maximum = ?config.maximum,
        "host stream settings applied"
    );
    Ok(())
}

/// Host side of the peer `HELLO` on a control or session channel.
pub(crate) fn receive(bytes: &[u8]) -> Result<Received> {
    let Some(received) = peer::decode_hello(bytes)? else {
        return Ok(Received::default());
    };
    let hello = &received.hello;
    tracing::debug!(
        response = received.response,
        peer_version = %hello.client_version,
        "host peer HELLO received"
    );
    Ok(Received {
        handshake_complete: received.response,
        handshake_request: !received.response,
        cursor_color: hello.profile.as_ref().map(|profile| profile.color),
        messages: if received.response {
            Vec::new()
        } else {
            vec![peer::hello_response(&host_hello(), received.request_id)]
        },
        clipboard: Some(clipboard_level(hello)),
        files: Some(
            crate::features::file_transfer::host::Capabilities::from_feature(
                hello.has(feature::FILES),
            ),
        ),
        ..Default::default()
    })
}

/// Whether this host accepts files on the clipboard.
pub(crate) fn clipboard_permission(enabled: bool) -> Vec<u8> {
    super::wire::push(SessionBody::ClipboardFiles(super::wire::ClipboardPermission {
        enabled,
    }))
}
