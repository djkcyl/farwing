//! Route this login's device updates to the device center.
use super::GuiEvent;
use crate::i18n::t;
pub(super) use farwing_client_core::account::device_sync::DeviceSync;
use farwing_client_core::account::device_sync::Event;
use std::sync::mpsc::Sender;

pub(super) fn to_gui(
    events: &Sender<GuiEvent>,
    generation: u64,
    name: String,
) -> impl FnMut(Event) + '_ {
    move |event| {
        let _ = events.send(match event {
            Event::Refreshing => GuiEvent::Working(t().app.syncing_devices.into()),
            Event::Devices(list) => GuiEvent::Devices(generation, list),
            Event::Catalog(result) => GuiEvent::Catalog(generation, result, name.clone()),
            Event::Detail(id, result) => GuiEvent::Detail(generation, id, result),
        });
    }
}
