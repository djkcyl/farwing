//! The native dialog runs independently of the device-center window.
use super::page::PickedFiles;
use farwing_protocol::chat::ChatLimits;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

pub(super) enum FilePicker {
    Dialog(Receiver<Vec<PathBuf>>),
    Clipboard,
}

impl FilePicker {
    pub(super) const MODAL: bool = false;

    pub(super) fn open(title: &'static str, _limits: Option<&ChatLimits>) -> Self {
        Self::Dialog(crate::platform::windows::file_dialog::pick_files(
            title.into(),
        ))
    }

    pub(super) fn poll(&mut self, _ctx: &egui::Context) -> Option<PickedFiles> {
        match self {
            Self::Dialog(paths) => paths.try_recv().ok().map(PickedFiles::Paths),
            Self::Clipboard => {
                let png = crate::platform::windows::file_dialog::clipboard_png();
                Some(PickedFiles::Loaded(
                    png.into_iter()
                        .map(|data| ("image.png".into(), data))
                        .collect(),
                ))
            }
        }
    }
}
