//! The native dialog runs independently of the device-center window.
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

pub(super) use crate::platform::windows::file_dialog::clipboard_png;

pub(super) struct FilePicker(Receiver<Vec<PathBuf>>);

impl FilePicker {
    pub(super) const MODAL: bool = false;

    pub(super) fn open(title: &'static str) -> Self {
        Self(crate::platform::windows::file_dialog::pick_files(
            title.into(),
        ))
    }

    pub(super) fn poll(&mut self, _ctx: &egui::Context) -> Option<Vec<PathBuf>> {
        self.0.try_recv().ok()
    }
}
