//! Capabilities advertised by the Windows host.
use crate::protocol::peer::{self, feature};
use farwing_client_core::features::stream_control::publisher;
pub(crate) use publisher::ConnectOptions;

pub(crate) use farwing_client_core::features::host::displays::refuse;

pub(crate) fn host_hello() -> peer::Hello {
    let mut hello = peer::hello(&[
        feature::DISPLAY_CONFIG,
        feature::DISPLAY_VIRTUAL,
        feature::CLIPBOARD,
        feature::CLIPBOARD_FILES,
        feature::FILES,
        feature::CURSOR_PARTICIPANTS,
        feature::VIDEO_RECOVERY,
        feature::ANNOTATION,
        feature::ANNOTATION_IMAGE,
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
