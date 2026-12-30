//! Windows file selection for chat and viewer windows.
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

#[cfg(feature = "desktop")]
pub(crate) use crate::platform::windows::file_dialog::clipboard_png;

pub(crate) struct FilePicker(Receiver<Vec<PathBuf>>);

impl FilePicker {
    #[cfg(feature = "desktop")]
    pub(crate) const MODAL: bool = false;

    #[cfg(feature = "desktop")]
    pub(crate) fn open(title: &'static str) -> Self {
        Self(crate::platform::windows::file_dialog::pick_files(
            title, false,
        ))
    }

    pub(crate) fn image(title: &'static str) -> Self {
        Self(crate::platform::windows::file_dialog::pick_files(
            title, true,
        ))
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context) -> Option<Vec<PathBuf>> {
        match self.0.try_recv() {
            Ok(files) => Some(files),
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
                None
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Vec::new()),
        }
    }
}
