use crate::media::CodecPreference;
use crate::desktop::viewer::stream_menu::MenuOptions;

pub(super) struct Options;

impl MenuOptions for Options {
    const MOUSE_MODE_MENU: bool = true;
    const MICROPHONE_TOGGLE_IN_MENU: bool = false;
    // The presenter discards the menu when it receives the audio window transition.
    const CLOSE_ON_AUDIO_ONLY_REQUEST: bool = false;

    fn codec_preferences() -> impl Iterator<Item = CodecPreference> {
        CodecPreference::PREFERRED.into_iter()
    }
}
