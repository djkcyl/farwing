//! Native Opus encoder and SDP input.
pub(crate) use farwing_client_core::media::audio::encoder::{Config, MAX_PACKET, Quality};
use opusic_c::{Application, Bitrate, Channels, Encoder, InbandFec, SampleRate};

pub(crate) fn create_encoder(config: Config) -> std::result::Result<Encoder, opusic_c::ErrorCode> {
    let mut e = Encoder::new(
        if config.stereo {
            Channels::Stereo
        } else {
            Channels::Mono
        },
        SampleRate::Hz48000,
        if config.stereo {
            Application::Audio
        } else {
            Application::Voip
        },
    )?;
    e.set_bitrate(Bitrate::Value(config.bitrate))?;
    e.set_complexity(9)?;
    e.set_vbr(!config.cbr)?;
    e.set_dtx(config.dtx)?;
    e.set_inband_fec(if config.fec {
        InbandFec::Mode1
    } else {
        InbandFec::Off
    })?;
    e.set_max_bandwidth(match config.max_playback_rate {
        0..=8000 => opusic_c::Bandwidth::Narrow,
        8001..=12000 => opusic_c::Bandwidth::Medium,
        12001..=16000 => opusic_c::Bandwidth::Wide,
        16001..=24000 => opusic_c::Bandwidth::Superwide,
        _ => opusic_c::Bandwidth::Full,
    })?;
    Ok(e)
}

#[cfg(all(windows, feature = "host"))]
pub(crate) fn remote_config(
    description: &webrtc::peer_connection::sdp::session_description::RTCSessionDescription,
) -> anyhow::Result<Option<Config>> {
    farwing_net::rtc::negotiation::remote_opus(description)?
        .map(|p| Config::negotiated(&p.fmtp, p.ptime))
        .transpose()
}
