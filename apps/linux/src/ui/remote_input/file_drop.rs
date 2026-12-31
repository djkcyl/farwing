//! Receive copy-only drops on file transfer surfaces, not clipboard selections.
use super::{Capture, Seat, Wayland};
use anyhow::{Result, ensure};
use egui::ViewportId;
use std::{os::fd::AsFd, path::PathBuf, sync::Mutex, time::Duration};
use tokio::{io::AsyncReadExt, net::unix::pipe, sync::oneshot};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_registry::WlRegistry,
    },
};
use winit::{
    raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
    window::Window,
};

const URI_LIST: &str = "text/uri-list";
const LIST_LIMIT: u64 = 1024 * 1024;
type Target = (usize, ViewportId);

#[derive(Default)]
pub(super) struct Drops {
    pub(super) registry: Option<(WlRegistry, u32)>,
    manager: Option<WlDataDeviceManager>,
    targets: Vec<Target>,
    pending: Option<Pending>,
}

pub(super) struct Device {
    proxy: WlDataDevice,
    drag: Option<Drag>,
}

struct Drag {
    offer: WlDataOffer,
    target: Target,
}

struct Pending {
    drag: Drag,
    result: oneshot::Receiver<Result<Vec<PathBuf>>>,
}

impl Drop for Drag {
    fn drop(&mut self) {
        self.offer.destroy();
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.drag.take();
        self.proxy.release();
    }
}

impl Capture {
    // Bind one receiver per seat on the root queue. Binding one per file
    // window would give several devices the same offer on a shared display.
    pub(crate) fn file_drop(
        &mut self,
        window: &Window,
        targets: Vec<Target>,
    ) -> Option<(ViewportId, Vec<PathBuf>)> {
        if self.wayland.is_none() {
            if targets.is_empty() {
                return None;
            }
            let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
                return None;
            };
            let RawWindowHandle::Wayland(surface) = window.window_handle().ok()?.as_raw() else {
                return None;
            };
            self.wayland = Some(
                Wayland::new(display, surface)
                    .inspect_err(|error| tracing::warn!(%error, "Wayland file drops unavailable"))
                    .ok()?,
            );
        }
        let (state, queue) = self.wayland.as_mut()?;
        let drops = &mut state.drops;
        if drops.targets != targets {
            drops.targets = targets;
            drops.sync(&mut state.seats, &queue.handle());
        }
        // Winit reads the connection. Flush our own requests without a roundtrip.
        let _ = queue.flush();
        let pending = drops.pending.as_mut()?;
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(_) => {
                drops.pending = None;
                return None;
            }
        };
        let pending = drops.pending.take()?;
        if !drops.targets.contains(&pending.drag.target) {
            return None;
        }
        let paths = result
            .inspect_err(|error| tracing::warn!(%error, "invalid Wayland file drop"))
            .ok()?;
        pending.drag.offer.finish();
        Some((pending.drag.target.1, paths))
    }
}

impl Drops {
    pub(super) fn sync(&mut self, seats: &mut [Seat], qh: &QueueHandle<Wayland>) {
        if self.targets.is_empty() {
            self.pending = None;
            for seat in seats {
                seat.device = None;
            }
            return;
        }
        let Some((registry, name)) = &self.registry else {
            return;
        };
        let manager = self
            .manager
            .get_or_insert_with(|| registry.bind(*name, 3, qh, ()));
        for seat in seats {
            seat.device.get_or_insert_with(|| Device {
                proxy: manager.get_data_device(&seat.seat, qh, ()),
                drag: None,
            });
        }
    }
}

#[derive(Default)]
struct Offer {
    uris: bool,
    copy: bool,
}

delegate_noop!(Wayland: ignore WlDataDeviceManager);

impl Dispatch<WlDataOffer, Mutex<Offer>> for Wayland {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        data: &Mutex<Offer>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut data = data.lock().unwrap();
        match event {
            wl_data_offer::Event::Offer { mime_type } => data.uris |= mime_type == URI_LIST,
            wl_data_offer::Event::Action { dnd_action } => {
                data.copy = dnd_action == WEnum::Value(DndAction::Copy)
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for Wayland {
    event_created_child!(Wayland, WlDataDevice, [0 => (WlDataOffer, Mutex::<Offer>::default())]);

    fn event(
        state: &mut Self,
        proxy: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(device) = state
            .seats
            .iter_mut()
            .filter_map(|s| s.device.as_mut())
            .find(|d| &d.proxy == proxy)
        else {
            return;
        };
        let drops = &mut state.drops;
        match event {
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            wl_data_device::Event::Enter {
                serial,
                surface,
                id,
                ..
            } => {
                device.drag = None;
                let Some(offer) = id else { return };
                let surface = surface.id().as_ptr() as usize;
                if let Some(&target) = drops.targets.iter().find(|t| t.0 == surface)
                    && drops.pending.is_none()
                    && offer.data::<Mutex<Offer>>().unwrap().lock().unwrap().uris
                {
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                    offer.accept(serial, Some(URI_LIST.into()));
                    device.drag = Some(Drag { offer, target });
                } else {
                    offer.accept(serial, None);
                    offer.destroy();
                }
            }
            wl_data_device::Event::Leave => device.drag = None,
            wl_data_device::Event::Drop => {
                let Some(drag) = device.drag.take() else {
                    return;
                };
                if !drag
                    .offer
                    .data::<Mutex<Offer>>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .copy
                    || drops.pending.is_some()
                    || !drops.targets.contains(&drag.target)
                {
                    return;
                }
                match receive(drag) {
                    Ok(read) => drops.pending = Some(read),
                    Err(error) => tracing::warn!(%error, "failed to receive Wayland file drop"),
                }
            }
            _ => {}
        }
    }
}

fn receive(drag: Drag) -> Result<Pending> {
    let (writer, reader) = pipe::pipe()?;
    drag.offer
        .receive(URI_LIST.into(), writer.into_blocking_fd()?.as_fd());
    let (tx, result) = oneshot::channel();
    tokio::spawn(async move {
        let _ = tx.send(read_paths(reader).await);
    });
    Ok(Pending { drag, result })
}

async fn read_paths(reader: pipe::Receiver) -> Result<Vec<PathBuf>> {
    let mut data = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        reader.take(LIST_LIMIT + 1).read_to_end(&mut data),
    )
    .await??;
    ensure!(data.len() <= LIST_LIMIT as usize, "file drop too large");
    crate::features::clipboard::file_paths(URI_LIST, &data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn native_drop_pipe_decodes_local_files_and_rejects_remote_uris() {
        let (mut sender, reader) = pipe::pipe().unwrap();
        sender
            .write_all(b"# files\r\nfile:///tmp/a%20b\r\nfile://localhost/tmp/c\r\n")
            .await
            .unwrap();
        drop(sender);
        assert_eq!(
            read_paths(reader).await.unwrap(),
            [PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/c")]
        );
        let (mut sender, reader) = pipe::pipe().unwrap();
        sender
            .write_all(b"file://other/tmp/not-local\r\n")
            .await
            .unwrap();
        drop(sender);
        assert!(read_paths(reader).await.is_err());
    }
}
