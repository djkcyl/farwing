use crate::media::{CodecPreference, decoder};
use crate::desktop::viewer::stream_menu::MenuOptions;

pub(super) struct Options;

impl MenuOptions for Options {
    const MOUSE_MODE_MENU: bool = false;
    const MICROPHONE_TOGGLE_IN_MENU: bool = true;
    const CLOSE_ON_AUDIO_ONLY_REQUEST: bool = true;

    fn codec_preferences() -> impl Iterator<Item = CodecPreference> {
        decoder::codec_preferences(crate::media::selection::ProcessingMode::Automatic)
            .filter(|choice| !choice.restricted())
    }
}
