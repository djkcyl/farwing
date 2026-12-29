use crate::media::CodecPreference;

pub(super) const MOUSE_MODE_MENU: bool = true;
pub(super) const MICROPHONE_TOGGLE_IN_MENU: bool = false;
// The presenter discards the menu when it receives the audio window transition.
pub(super) const CLOSE_ON_AUDIO_ONLY_REQUEST: bool = false;

pub(super) fn codec_preferences() -> impl Iterator<Item = CodecPreference> {
    CodecPreference::PREFERRED.into_iter()
}
