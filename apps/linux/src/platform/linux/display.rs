use std::{env, os::unix::net::UnixStream, path::PathBuf};

use anyhow::{Context, Result};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum,
    protocol::{wl_output, wl_registry},
};
use wayland_protocols_plasma::output_order::v1::client::kde_output_order_v1;
use x11rb::{
    connection::Connection as _,
    protocol::randr::{ConnectionExt as _, ModeFlag},
};

use crate::media::LocalDisplayInfo;

#[derive(Default)]
struct DisplayMode {
    width: u32,
    height: u32,
    refresh_hz: u32,
    primary: bool,
}

pub fn detect_local_display() -> Result<LocalDisplayInfo> {
    let modes = match env::var_os("WAYLAND_DISPLAY").filter(|name| !name.is_empty()) {
        Some(name) => {
            wayland_modes(PathBuf::from(name)).context("failed to query Wayland outputs")?
        }
        None => x11_modes().context("failed to query RandR outputs")?,
    };
    select_display(&modes)
}

fn select_display(modes: &[DisplayMode]) -> Result<LocalDisplayInfo> {
    let active = modes
        .iter()
        .filter(|mode| mode.width > 0 && mode.height > 0);
    let display = active
        .clone()
        .max_by_key(|mode| (mode.primary, u64::from(mode.width) * u64::from(mode.height)))
        .context("no active local display")?;
    let refresh_hz = active
        .map(|mode| mode.refresh_hz)
        .max()
        .unwrap_or(30)
        .max(30);
    Ok(LocalDisplayInfo {
        width: display.width,
        height: display.height,
        refresh_hz,
    })
}

#[derive(Default)]
struct WaylandOutput {
    name: Option<String>,
    mode: DisplayMode,
    rotated: bool,
}

#[derive(Default)]
struct WaylandOutputs {
    outputs: Vec<WaylandOutput>,
    primary: Option<String>,
    pending_primary: Option<String>,
}

impl WaylandOutputs {
    fn modes(self) -> Vec<DisplayMode> {
        self.outputs
            .into_iter()
            .map(|mut output| {
                output.mode.primary = self.primary.is_some() && output.name == self.primary;
                if output.rotated {
                    std::mem::swap(&mut output.mode.width, &mut output.mode.height);
                }
                output.mode
            })
            .collect()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandOutputs {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" => {
                    let _: wl_output::WlOutput =
                        registry.bind(name, version.min(4), queue, state.outputs.len());
                    state.outputs.push(WaylandOutput::default());
                }
                "kde_output_order_v1" => {
                    let _: kde_output_order_v1::KdeOutputOrderV1 =
                        registry.bind(name, 1, queue, ());
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<kde_output_order_v1::KdeOutputOrderV1, ()> for WaylandOutputs {
    fn event(
        state: &mut Self,
        _: &kde_output_order_v1::KdeOutputOrderV1,
        event: kde_output_order_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Plasma identifies outputs by wl_output.name. Only a complete list is authoritative.
        match event {
            kde_output_order_v1::Event::Output { output_name } => {
                state.pending_primary.get_or_insert(output_name);
            }
            kde_output_order_v1::Event::Done => state.primary = state.pending_primary.take(),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for WaylandOutputs {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let output = &mut state.outputs[*index];
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            wl_output::Event::Geometry { transform, .. } => {
                use wl_output::Transform;
                output.rotated = matches!(
                    transform,
                    WEnum::Value(
                        Transform::_90
                            | Transform::_270
                            | Transform::Flipped90
                            | Transform::Flipped270
                    )
                );
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) && width > 0 && height > 0 => {
                output.mode.width = width as u32;
                output.mode.height = height as u32;
                output.mode.refresh_hz = (refresh.max(0) as u32 + 500) / 1000;
            }
            _ => {}
        }
    }
}

fn wayland_modes(mut socket: PathBuf) -> Result<Vec<DisplayMode>> {
    if !socket.is_absolute() {
        socket = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is unset")?)
            .join(socket);
    }
    // Use a separate connection so a probe never consumes the GUI's inherited WAYLAND_SOCKET.
    let conn = Connection::from_socket(UnixStream::connect(socket)?)?;
    let mut queue = conn.new_event_queue();
    let _registry = conn.display().get_registry(&queue.handle(), ());
    let mut outputs = WaylandOutputs::default();
    // Discover globals, then read modes, names and any compositor-provided order.
    queue.roundtrip(&mut outputs)?;
    queue.roundtrip(&mut outputs)?;
    Ok(outputs.modes())
}

fn x11_modes() -> Result<Vec<DisplayMode>> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let primary = conn.randr_get_output_primary(root)?;
    let resources = conn.randr_get_screen_resources_current(root)?.reply()?;
    let primary = primary.reply()?.output;
    let mut modes = Vec::new();
    for crtc in resources.crtcs {
        let crtc = conn
            .randr_get_crtc_info(crtc, resources.config_timestamp)?
            .reply()?;
        if crtc.outputs.is_empty() || crtc.mode == 0 {
            continue;
        }
        let refresh_hz = resources
            .modes
            .iter()
            .find(|mode| mode.id == crtc.mode)
            .map_or(0, |mode| {
                let mut lines = f64::from(mode.vtotal);
                if mode.mode_flags.contains(ModeFlag::DOUBLE_SCAN) {
                    lines *= 2.0;
                }
                if mode.mode_flags.contains(ModeFlag::INTERLACE) {
                    lines /= 2.0;
                }
                let pixels = f64::from(mode.htotal) * lines;
                if pixels > 0.0 {
                    (f64::from(mode.dot_clock) / pixels).round() as u32
                } else {
                    0
                }
            });
        modes.push(DisplayMode {
            width: crtc.width.into(),
            height: crtc.height.into(),
            refresh_hz,
            primary: crtc.outputs.contains(&primary),
        });
    }
    Ok(modes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_supplies_geometry_and_fastest_active_output_supplies_refresh() {
        let display = |primary: Option<&str>| {
            let outputs = WaylandOutputs {
                primary: primary.map(str::to_owned),
                outputs: vec![
                    WaylandOutput {
                        name: Some("DP-1".into()),
                        mode: DisplayMode {
                            width: 2560,
                            height: 1440,
                            refresh_hz: 120,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    WaylandOutput {
                        name: Some("DP-2".into()),
                        rotated: true,
                        mode: DisplayMode {
                            width: 2240,
                            height: 1400,
                            refresh_hz: 60,
                            ..Default::default()
                        },
                    },
                    WaylandOutput {
                        mode: DisplayMode {
                            refresh_hz: 240,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            select_display(&outputs.modes()).unwrap()
        };
        assert_eq!(
            display(Some("DP-2")),
            LocalDisplayInfo {
                width: 1400,
                height: 2240,
                refresh_hz: 120
            }
        );
        for primary in [None, Some("missing")] {
            assert_eq!(
                display(primary),
                LocalDisplayInfo {
                    width: 2560,
                    height: 1440,
                    refresh_hz: 120
                }
            );
        }
    }
}
