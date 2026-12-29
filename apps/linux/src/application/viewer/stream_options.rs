use crate::media::{CodecPreference, decoder};

pub(super) const MOUSE_MODE_MENU: bool = false;
pub(super) const MICROPHONE_TOGGLE_IN_MENU: bool = true;
pub(super) const CLOSE_ON_AUDIO_ONLY_REQUEST: bool = true;

pub(super) fn codec_preferences() -> impl Iterator<Item = CodecPreference> {
    decoder::codec_preferences().filter(|choice| !choice.restricted())
}
