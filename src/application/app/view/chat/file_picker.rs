//! The native dialog runs independently of the device-center window.
use super::page::PickedFiles;
use crate::application::file_picker as native;
use farwing_protocol::chat::ChatLimits;

pub(super) enum FilePicker {
    Dialog(native::FilePicker),
    Clipboard,
}

impl FilePicker {
    pub(super) const MODAL: bool = native::FilePicker::MODAL;

    pub(super) fn open(title: &'static str, _limits: Option<&ChatLimits>) -> Self {
        Self::Dialog(native::FilePicker::open(title))
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) -> Option<PickedFiles> {
        match self {
            Self::Dialog(dialog) => dialog.poll(ctx).map(PickedFiles::Paths),
            Self::Clipboard => {
                let png = native::clipboard_png();
                Some(PickedFiles::Loaded(
                    png.into_iter()
                        .map(|data| ("image.png".into(), data))
                        .collect(),
                ))
            }
        }
    }
}
