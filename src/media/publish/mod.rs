//! Native publishing threads and per-track sending.

#[cfg(feature = "host")]
pub(crate) mod encode_group;
#[cfg(feature = "host")]
pub(crate) mod pipeline;
pub(crate) mod sending;
#[cfg(feature = "controller")]
pub(crate) mod video;

#[cfg(feature = "host")]
pub(crate) use farwing_client_core::media::publish::{
    ActiveEncoding, EncoderCodec, EncoderMode, EncodingSettings, VideoConfig, send_control,
};
pub(crate) use farwing_client_core::media::publish::{format, parameters, recovery};
pub(crate) use sending::transport;

/// For measurements, restrict this process to one encoder family.
#[cfg(feature = "host")]
pub(crate) fn backend_filter() -> Option<format::Backend> {
    use format::Backend;
    static ONLY: std::sync::OnceLock<Option<Backend>> = std::sync::OnceLock::new();
    *ONLY.get_or_init(|| {
        let name = std::env::var("FARWING_HOST_ENCODER").ok()?;
        match name.to_ascii_lowercase().as_str() {
            "nvidia" => Some(Backend::Nvidia),
            "amd" => Some(Backend::Amd),
            "intel" => Some(Backend::Intel),
            "software" => Some(Backend::Software),
            _ => None,
        }
    })
}
