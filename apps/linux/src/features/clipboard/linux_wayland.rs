//! One native Wayland selection, with data control ownership notifications.
use super::*;
use std::{io::Read, os::fd::AsRawFd, time::Instant};
use wl_clipboard_rs::{
    copy,
    paste::Seat,
    watch::{ClipboardEvent, ClipboardType, Offer, Watcher},
};

pub(super) fn paste_image() -> Result<Option<Vec<u8>>> {
    let mut watcher = match Watcher::new(ClipboardType::Regular, Seat::Unspecified) {
        Ok(watcher) => watcher,
        Err(wl_clipboard_rs::paste::Error::MissingProtocol { .. })
            if std::env::var_os("DISPLAY").is_some() =>
        {
            return x11::paste_image();
        }
        Err(error) => return Err(error.into()),
    };
    if let Some(ClipboardEvent::Changed {
        mime_types,
        mut offer,
        ..
    }) = watcher.next_event()?
        && !mime_types.iter().any(|mime| mime == SECRET_MIME)
        && let Some(mime) = IMAGE_TYPES
            .into_iter()
            .find(|&mime| mime_types.iter().any(|ty| ty == mime))
    {
        return contents(&mut offer, mime, MAX_DATA).map(Some);
    }
    Ok(None)
}

pub(super) fn watch(changes: watch::Sender<Arc<DesktopChange>>) -> Result<()> {
    let mut watcher = Watcher::new(ClipboardType::Regular, Seat::Unspecified)?;
    // The watcher initially reports the pre-existing selection. Only copies
    // made while automatic sharing is active are offered to the peer.
    watcher.next_event()?;
    changes.send_replace(Arc::new(DesktopChange::Suppressed));
    while let Some(event) = watcher.next_event()? {
        let change = match event {
            ClipboardEvent::Cleared { .. } => DesktopChange::Local(Vec::new()),
            ClipboardEvent::Changed {
                mime_types,
                mut offer,
                ..
            } => {
                changes.send_replace(Arc::new(DesktopChange::Suppressed));
                match read_selection(&mime_types, &mut offer) {
                    Ok(change) => change,
                    Err(error) => DesktopChange::Unavailable(error.to_string()),
                }
            }
        };
        changes.send_replace(Arc::new(change));
    }
    Ok(())
}

fn read_selection(types: &[String], offer: &mut Offer<'_>) -> Result<DesktopChange> {
    if ACTIVE.load(Ordering::Acquire) == 0
        || types
            .iter()
            .any(|mime| mime == REMOTE_MIME || mime == SECRET_MIME)
    {
        return Ok(DesktopChange::Suppressed);
    }
    let mut budget = MAX_DATA;
    let mut data = Vec::new();
    for mime in types.iter().filter(|mime| wants(mime)) {
        let bytes = contents(offer, mime, budget)?;
        budget -= bytes.len();
        data.push((mime.clone(), bytes));
    }
    Ok(if data.is_empty() {
        DesktopChange::Suppressed
    } else {
        DesktopChange::Local(data)
    })
}

fn contents(offer: &mut Offer<'_>, mime: &str, limit: usize) -> Result<Vec<u8>> {
    let mut reader = offer.receive(mime)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut descriptor = libc::pollfd {
        fd: reader.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut data = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "{}",
            t().features.clipboard_remote_timeout
        );
        // This is a read end of the data-control transfer pipe, with no
        // concurrent consumer; polling also observes EOF promptly.
        let ready = unsafe { libc::poll(&mut descriptor, 1, remaining.as_millis().max(1) as i32) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        ensure!(ready > 0, "{}", t().features.clipboard_remote_timeout);
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(data);
        }
        ensure!(
            count <= limit - data.len(),
            "{}",
            t().features.clipboard_send_over_budget
        );
        data.extend_from_slice(&buffer[..count]);
    }
}

pub(super) fn publish(formats: Vec<(String, Vec<u8>)>) -> Result<()> {
    copy::Options::new().copy_multi(
        formats
            .into_iter()
            .map(|(mime, data)| copy::MimeSource {
                mime_type: if mime == "text/plain;charset=utf-8" {
                    copy::MimeType::Text
                } else {
                    copy::MimeType::Specific(mime)
                },
                source: copy::Source::Bytes(data.into_boxed_slice()),
            })
            .collect(),
    )?;
    Ok(())
}
