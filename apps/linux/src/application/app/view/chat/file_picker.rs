//! Native Linux file and image selection for the chat page.
use super::page::PickedFiles;
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use ashpd::desktop::{ResponseError, file_chooser::SelectedFiles};
use farwing_protocol::chat::{ChatLimits, limits::MAX_IMAGE_BYTES};
use std::{io::Read, os::unix::ffi::OsStrExt, path::PathBuf};
use tokio::{process::Command, sync::oneshot};

type Files = Vec<(String, Vec<u8>)>;

pub(super) enum FilePicker {
    Pending(oneshot::Receiver<Result<Files, String>>),
    Failed(String),
}

impl FilePicker {
    // The original channel owns the selection even if the desktop does not
    // enforce modality across the two windows.
    pub(super) const MODAL: bool = true;

    pub(super) fn open(title: &'static str, limits: Option<&ChatLimits>) -> Self {
        let limits = limits.cloned();
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let selection = tokio::select! {
                _ = tx.closed() => return,
                selected = choose(title, limits.is_some()) => selected,
            };
            let result = match selection {
                Ok(paths) => tokio::task::spawn_blocking(move || read_files(paths, limits))
                    .await
                    .unwrap_or_else(|_| Err(t().chat.file_picker_failed.into())),
                Err(error) => {
                    tracing::warn!(%error, "cannot open chat file selection");
                    Err(t().chat.file_picker_failed.into())
                }
            };
            let _ = tx.send(result);
        });
        Self::Pending(rx)
    }

    pub(super) fn paste() -> Self {
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let result = crate::features::clipboard::paste_image()
                .map(|image| image.into_iter().collect())
                .map_err(|error| {
                    tracing::warn!(%error, "cannot paste chat image");
                    t().features.clipboard_unavailable.to_owned()
                });
            let _ = tx.send(result);
        });
        Self::Pending(rx)
    }

    /// None while open, Some(empty) on cancellation or error dismissal.
    pub(super) fn poll(&mut self, ctx: &egui::Context) -> Option<PickedFiles> {
        match self {
            Self::Pending(rx) => {
                match rx.try_recv() {
                    Ok(Ok(files)) => return Some(PickedFiles::Loaded(files)),
                    Ok(Err(message)) => *self = Self::Failed(message),
                    Err(oneshot::error::TryRecvError::Closed) => {
                        *self = Self::Failed(t().chat.file_picker_failed.into())
                    }
                    Err(oneshot::error::TryRecvError::Empty) => {
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                        return None;
                    }
                }
                ctx.request_repaint();
                None
            }
            Self::Failed(message) => {
                let modal = egui::Modal::new(egui::Id::new("chat-file-error"))
                    .frame(crate::ui::controls::dialog_frame())
                    .show(ctx, |ui| {
                        ui.set_width(360.0);
                        ui.label(message.as_str());
                        ui.button(t().common.close).clicked()
                    });
                (modal.inner || modal.should_close()).then(|| PickedFiles::Loaded(Vec::new()))
            }
        }
    }
}

async fn choose(title: &'static str, multiple: bool) -> Result<Vec<PathBuf>> {
    let selection = SelectedFiles::open_file()
        .title(title)
        .modal(true)
        .multiple(multiple)
        .send()
        .await
        .and_then(|request| request.response());
    match selection {
        Ok(files) => files
            .uris()
            .iter()
            .map(|uri| {
                url::Url::parse(uri.as_str())?
                    .to_file_path()
                    .map_err(|_| anyhow::anyhow!("non-local selection"))
            })
            .collect(),
        Err(
            ashpd::Error::Response(ResponseError::Cancelled)
            | ashpd::Error::Portal(
                ashpd::PortalError::Cancelled(_) | ashpd::PortalError::WindowDestroyed(_),
            ),
        ) => Ok(Vec::new()),
        Err(
            error @ (ashpd::Error::PortalNotFound(_)
            | ashpd::Error::Zbus(_)
            | ashpd::Error::IO(_)
            | ashpd::Error::Portal(ashpd::PortalError::ZBus(_))),
        ) => {
            tracing::debug!(%error, "file chooser portal unavailable; trying Zenity");
            zenity(title, multiple).await
        }
        Err(error) => Err(error.into()),
    }
}

async fn zenity(title: &str, multiple: bool) -> Result<Vec<PathBuf>> {
    // Zenity prints raw paths. Spaces, newlines and its default `|` separator
    // are all valid file name bytes.
    let separator = uuid::Uuid::new_v4().to_string();
    let mut cmd = Command::new("zenity");
    cmd.args(["--file-selection", "--title", title]);
    if multiple {
        cmd.args(["--multiple", "--separator", &separator]);
    }
    let output = cmd
        .kill_on_drop(true)
        .output()
        .await
        .context("start Zenity")?;
    if output.status.code() == Some(1) {
        return Ok(Vec::new());
    }
    ensure!(
        output.status.success(),
        "Zenity exited with {}",
        output.status
    );
    let mut paths = Vec::new();
    let mut rest = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    while let Some(at) = rest
        .windows(separator.len())
        .position(|w| w == separator.as_bytes())
    {
        paths.push(PathBuf::from(std::ffi::OsStr::from_bytes(&rest[..at])));
        rest = &rest[at + separator.len()..];
    }
    paths.push(PathBuf::from(std::ffi::OsStr::from_bytes(rest)));
    Ok(paths)
}

fn read_files(paths: Vec<PathBuf>, limits: Option<ChatLimits>) -> Result<Files, String> {
    let (count, max) = match limits {
        Some(limits) => (limits.max_attachments as usize, limits.max_attachment_bytes),
        None => (1, MAX_IMAGE_BYTES as u64),
    };
    if paths.len() > count {
        return Err((t().chat.too_many_files)(count));
    }
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let failed = || (t().session.file_read_failed)(&path.to_string_lossy());
        if !path.is_absolute() || !path.is_file() {
            return Err(failed());
        }
        let name = path
            .file_name()
            .ok_or_else(failed)?
            .to_string_lossy()
            .into_owned();
        let file = std::fs::File::open(&path).map_err(|_| failed())?;
        let mut bytes = Vec::new();
        file.take(max.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| failed())?;
        if bytes.len() as u64 > max {
            return Err((t().chat.too_large)(&name));
        }
        files.push((name, bytes));
    }
    Ok(files)
}
