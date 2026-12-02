use super::{model::FileEntry, service::*};
use crate::account::{api::DeviceInfo, client::AuthenticatedClient};
use crate::i18n::t;
use crate::media::ConnectionMediaOptions;
#[cfg(windows)]
use crate::ui::window_manager;
use crate::ui::{controls, theme};
use anyhow::Result;
use egui::{RichText, vec2};
use std::sync::Arc;
mod browser;
mod queue;
use crate::ui::controls::files::{self, Icon};
use browser::Pane;

#[cfg(windows)]
pub(crate) fn open(
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    options: ConnectionMediaOptions,
) -> Result<()> {
    crate::account::api::validate_device_id(&device.device_id)?;
    let runtime = tokio::runtime::Handle::current();
    let key = format!("files:{}:{}", client.device_id(), device.device_id);
    let viewport = viewport(&device.alias);
    window_manager::send(window_manager::Request::Open {
        key,
        config: crate::ui::WindowConfig {
            viewport,
            centered: true,
            notification: false,
        },
        factory: Box::new(move |ctx, _| {
            theme::configure(ctx);
            let _enter = runtime.enter();
            Box::new(Window::start(client, device, options))
        }),
    })
}

fn viewport(alias: &str) -> egui::ViewportBuilder {
    egui::ViewportBuilder::default()
        .with_title(format!(
            "{} · {} · {}",
            crate::APP_NAME,
            alias,
            t().features.transfer_title
        ))
        .with_icon(crate::ui::branding::icon())
        .with_inner_size(theme::FILES_WINDOW_SIZE)
        .with_min_inner_size(theme::FILES_WINDOW_MIN)
}

pub(crate) struct Window {
    #[cfg(target_os = "linux")]
    id: egui::ViewportId,
    client: Arc<AuthenticatedClient>,
    alias: String,
    handle: Handle,
    local: Pane,
    remote: Pane,
    ready: bool,
    connection_generation: u64,
    dialog: Option<Dialog>,
    error: Option<String>,
    policy: i32,
    mutation: u64,
    split: f32,
    queue: queue::Queue,
    active_remote: bool,
}

enum Dialog {
    Transfer(Vec<Record>),
    Create(bool, String, String),
    Rename(bool, String, String),
    Delete(bool, FileEntry),
    Cancel(String),
}
enum Action {
    Browse(String),
    History(String),
    Transfer,
    Create,
    Rename(FileEntry),
    Delete(FileEntry),
}
#[cfg(windows)]
impl crate::ui::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui) {
        if !self.client.is_active() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.draw(ui);
    }
}

impl Window {
    fn start(
        client: Arc<AuthenticatedClient>,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    ) -> Self {
        #[cfg(target_os = "linux")]
        let id = egui::ViewportId::from_hash_of(("files", client.device_id(), &device.device_id));
        let alias = device.alias.clone();
        let handle = super::service::start(Arc::clone(&client), device, options);
        let previous = handle.snapshot();
        #[cfg(windows)]
        let default_local = super::storage::default_local_directory()
            .map(|p| p.to_string_lossy().into_owned());
        let local = if !previous.local.path.is_empty() {
            previous.local.path.clone()
        } else {
            #[cfg(windows)]
            let default_local = default_local.filter(|p| std::path::Path::new(p).is_dir());
            #[cfg(target_os = "linux")]
            let default_local = super::storage::default_local_directory()
                .and_then(|p| p.into_os_string().into_string().ok());
            default_local.unwrap_or_else(|| ":/".into())
        };
        let remote = if previous.remote.path.is_empty() {
            ":/".into()
        } else {
            previous.remote.path.clone()
        };
        let _ = handle.send(Command::Browse(false, local.clone()));
        Self {
            #[cfg(target_os = "linux")]
            id,
            client,
            alias,
            handle,
            local: Pane::new(local, false),
            remote: Pane::new(remote, true),
            ready: false,
            connection_generation: 0,
            dialog: None,
            error: None,
            policy: 2,
            mutation: 0,
            split: 0.5,
            queue: queue::Queue::default(),
            active_remote: false,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn open(
        client: Arc<AuthenticatedClient>,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    ) -> Result<Self> {
        crate::account::api::validate_device_id(&device.device_id)?;
        Ok(Self::start(client, device, options))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn focus(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd_to(self.id, egui::ViewportCommand::Focus);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn show(&mut self, ctx: &egui::Context) -> bool {
        if !self.client.is_active() {
            return false;
        }
        let open = ctx.show_viewport_immediate(self.id, viewport(&self.alias), |ui, class| {
            if class == egui::ViewportClass::EmbeddedWindow
                || ui.input(|i| i.viewport().close_requested())
            {
                return false;
            }
            self.draw(ui);
            controls::show_notices(ui.ctx());
            true
        });
        if !open {
            ctx.request_repaint();
        }
        open
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let s = self.handle.snapshot();
        if s.connected && (!self.ready || self.connection_generation != s.connection_generation) {
            self.ready = true;
            self.connection_generation = s.connection_generation;
            self.submit(Command::Browse(true, self.remote.path.clone()));
        }
        if !s.connected {
            self.ready = false;
        }
        if self.mutation != s.mutation {
            self.refresh();
        }
        self.mutation = s.mutation;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(theme::FILES_MARGIN),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.;
                ui.horizontal(|ui| {
                    let (icon, _) = ui.allocate_exact_size(vec2(26., 30.), egui::Sense::hover());
                    files::paint_icon(ui.painter(), icon, Icon::Computer, theme::MUTED);
                    ui.label(RichText::new(&self.alias).strong());
                    ui.add_space(8.);
                    ui.label(
                        RichText::new(if s.connected {
                            format!("● {}", t().features.transfer_connected)
                        } else if s.connecting {
                            t().features.transfer_connecting.to_owned()
                        } else {
                            t().features.transfer_not_connected.to_owned()
                        })
                        .size(theme::SMALL)
                        .color(if s.connected {
                            theme::GREEN
                        } else {
                            theme::MUTED
                        }),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                !s.connecting,
                                controls::quiet_button(if s.connected {
                                    t().features.transfer_refresh_both
                                } else {
                                    t().features.transfer_reconnect
                                }),
                            )
                            .clicked()
                        {
                            if s.connected {
                                self.refresh();
                            } else {
                                self.submit(Command::Connect);
                            }
                        }
                    });
                });
                if let Some(error) = self.error.take() {
                    crate::ui::controls::notice(
                        ui.ctx(),
                        "file-operation-error",
                        t().features.transfer_title,
                        crate::ui::controls::DialogIcon::Error,
                        error,
                    );
                }
                crate::ui::controls::observe_notice(
                    ui.ctx(),
                    "file-service-error",
                    t().features.transfer_title,
                    crate::ui::controls::DialogIcon::Error,
                    s.error.as_deref(),
                );
                ui.add_space(4.);
                let area = ui.available_rect_before_wrap();
                let queue_height = if self.queue.collapsed {
                    38.
                } else {
                    self.queue.height.clamp(
                        140.,
                        (area.height() - theme::FILES_PANE_MIN_HEIGHT - theme::FILES_SPLITTER)
                            .max(140.),
                    )
                };
                let panes = egui::Rect::from_min_max(
                    area.min,
                    area.right_bottom() - vec2(0., queue_height + theme::FILES_SPLITTER),
                );
                let min = (theme::FILES_PANE_MIN / panes.width()).min(0.49);
                self.split = self.split.clamp(min, 1. - min);
                let divider_x = panes.left() + panes.width() * self.split;
                let divider = egui::Rect::from_min_max(
                    egui::pos2(divider_x - theme::FILES_SPLITTER / 2., panes.top()),
                    egui::pos2(divider_x + theme::FILES_SPLITTER / 2., panes.bottom()),
                );
                let split_response =
                    files::divider(ui, divider, ui.id().with("file-pane-divider"), true);
                if split_response.dragged()
                    && let Some(pos) = split_response.interact_pointer_pos()
                {
                    self.split = ((pos.x - panes.left()) / panes.width()).clamp(min, 1. - min);
                }
                let left = egui::Rect::from_min_max(panes.min, divider.left_bottom());
                let right = egui::Rect::from_min_max(divider.right_top(), panes.max);
                let keyboard = self.dialog.is_none();
                let a = browser::show(
                    ui,
                    left,
                    &mut self.local,
                    &s.local,
                    false,
                    &self.alias,
                    s.connected,
                    !s.operation_busy,
                    &mut self.active_remote,
                    keyboard,
                );
                let b = browser::show(
                    ui,
                    right,
                    &mut self.remote,
                    &s.remote,
                    true,
                    &self.alias,
                    s.connected,
                    s.connected && !s.operation_busy,
                    &mut self.active_remote,
                    keyboard,
                );
                if let Some(a) = a {
                    self.action(false, a, &s);
                }
                if let Some(b) = b {
                    self.action(true, b, &s);
                }
                let separator = egui::Rect::from_min_size(
                    panes.left_bottom(),
                    vec2(panes.width(), theme::FILES_SPLITTER),
                );
                let response =
                    files::divider(ui, separator, ui.id().with("file-queue-divider"), false);
                if response.dragged()
                    && let Some(pos) = response.interact_pointer_pos()
                {
                    self.queue.collapsed = false;
                    self.queue.height = (area.bottom() - pos.y).clamp(
                        140.,
                        (area.height() - theme::FILES_PANE_MIN_HEIGHT - theme::FILES_SPLITTER)
                            .max(140.),
                    );
                }
                let queue_rect = egui::Rect::from_min_max(separator.left_bottom(), area.max);
                if let Some(action) = queue::show(ui, queue_rect, &mut self.queue, &s, &self.alias)
                {
                    match action {
                        queue::Action::Command(c) => self.submit(c),
                        queue::Action::Cancel(key) => self.dialog = Some(Dialog::Cancel(key)),
                    }
                }
                ui.allocate_rect(area, egui::Sense::hover());
            });
        self.dialog(ui.ctx());
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(150));
    }
    fn submit(&mut self, c: Command) {
        self.error = self.handle.send(c).err().map(|e| e.to_string());
    }
    fn refresh(&mut self) {
        self.submit(Command::Browse(false, self.local.path.clone()));
        if self.ready {
            self.submit(Command::Browse(true, self.remote.path.clone()));
        }
    }
    fn action(&mut self, remote: bool, a: Action, s: &Snapshot) {
        match a {
            Action::Browse(path) => {
                let pane = if remote {
                    &mut self.remote
                } else {
                    &mut self.local
                };
                pane.visit(&path);
                self.submit(Command::Browse(remote, path));
            }
            Action::History(path) => self.submit(Command::Browse(remote, path)),
            Action::Create => {
                self.dialog = Some(Dialog::Create(
                    remote,
                    if remote {
                        self.remote.path.clone()
                    } else {
                        self.local.path.clone()
                    },
                    String::new(),
                ))
            }
            Action::Rename(e) => self.dialog = Some(Dialog::Rename(remote, e.full_path, e.name)),
            Action::Delete(e) => self.dialog = Some(Dialog::Delete(remote, e)),
            Action::Transfer => {
                let pane = if remote { &self.remote } else { &self.local };
                let entries = if remote {
                    &s.remote.entries
                } else {
                    &s.local.entries
                };
                let target = if remote {
                    &self.local.path
                } else {
                    &self.remote.path
                };
                let destination = if remote { &s.local } else { &s.remote };
                if destination.busy || destination.error.is_some() || destination.path.is_empty() {
                    self.error = Some(t().features.transfer_destination_unavailable.into());
                    return;
                }
                if target == ":/" {
                    self.error = Some(t().features.transfer_destination_not_open.into());
                    return;
                }
                let records = entries
                    .iter()
                    .filter(|e| pane.selection.contains(&e.full_path))
                    .map(|e| {
                        Record::new(
                            if remote {
                                Direction::Download
                            } else {
                                Direction::Upload
                            },
                            e.full_path.clone(),
                            target.clone(),
                            self.policy,
                        )
                    })
                    .collect::<Vec<_>>();
                if !records.is_empty() {
                    self.dialog = Some(Dialog::Transfer(records));
                }
            }
        }
    }
    fn dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.dialog else { return };
        let (yes, no) = operation_prompt(ctx, d, &mut self.policy);
        if yes {
            let d = self.dialog.take().unwrap();
            match d {
                Dialog::Transfer(mut r) => {
                    for r in &mut r {
                        r.policy = self.policy;
                    }
                    self.submit(Command::Add(r));
                }
                Dialog::Create(a, b, c) => self.submit(Command::Create(a, b, c)),
                Dialog::Rename(a, b, c) => self.submit(Command::Rename(a, b, c)),
                Dialog::Delete(a, e) => {
                    self.submit(Command::Delete(a, e.full_path, e.entry_type < 4))
                }
                Dialog::Cancel(k) => self.submit(Command::Cancel(k)),
            }
        } else if no {
            self.dialog = None;
        }
    }
}
fn operation_prompt(ctx: &egui::Context, d: &mut Dialog, policy: &mut i32) -> (bool, bool) {
    let mut yes = false;
    let mut no = false;
    let response = egui::Modal::new(egui::Id::new("file-operation"))
        .frame(controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(theme::FILES_DIALOG_WIDTH);
            let text = &t().features;
            let title = match d {
                Dialog::Transfer(r) => {
                    if r.first().is_some_and(|r| r.direction == Direction::Upload) {
                        text.transfer_send_files
                    } else {
                        text.transfer_receive_files
                    }
                }
                Dialog::Create(..) => text.transfer_new_folder,
                Dialog::Rename(..) => text.transfer_rename,
                Dialog::Delete(..) => text.transfer_delete_title,
                Dialog::Cancel(..) => text.transfer_cancel_title,
            };
            no = crate::ui::controls::dialog_header(
                ui,
                title,
                match d {
                    Dialog::Create(..) | Dialog::Rename(..) => controls::DialogIcon::Edit,
                    Dialog::Cancel(..) | Dialog::Delete(..) => controls::DialogIcon::Warning,
                    Dialog::Transfer(..) => controls::DialogIcon::Files,
                },
                true,
            );
            match d {
                Dialog::Transfer(records) => {
                    ui.label((text.transfer_items)(records.len()));
                    egui::ScrollArea::vertical()
                        .id_salt("file-transfer-confirm-items")
                        .max_height(120.)
                        .show(ui, |ui| {
                            for record in records.iter() {
                                ui.add(egui::Label::new(&record.source).truncate());
                            }
                        });
                    if let Some(r) = records.first() {
                        ui.label((text.transfer_destination)(&r.destination));
                    }
                    ui.add_space(12.);
                    egui::ComboBox::from_id_salt("file-conflict")
                        .selected_text(match *policy {
                            1 => text.transfer_conflict_overwrite,
                            3 => text.transfer_conflict_skip,
                            _ => text.transfer_conflict_keep_both,
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(policy, 2, text.transfer_conflict_keep_both);
                            ui.selectable_value(policy, 1, text.transfer_conflict_overwrite);
                            ui.selectable_value(policy, 3, text.transfer_conflict_skip);
                        });
                }
                Dialog::Create(_, path, name) => {
                    ui.label(path.as_str());
                    ui.add_sized(
                        [ui.available_width(), theme::CONTROL_HEIGHT],
                        controls::singleline(name, theme::CONTROL_HEIGHT),
                    );
                }
                Dialog::Rename(_, path, name) => {
                    ui.label(path.as_str());
                    ui.add_sized(
                        [ui.available_width(), theme::CONTROL_HEIGHT],
                        controls::singleline(name, theme::CONTROL_HEIGHT),
                    );
                }
                Dialog::Delete(remote, e) => {
                    ui.label((text.transfer_side_path)(
                        if *remote { text.transfer_remote } else { text.transfer_local },
                        &e.full_path,
                    ));
                    ui.label(if e.entry_type < 4 {
                        text.transfer_delete_folder_body
                    } else {
                        text.transfer_delete_file_body
                    });
                }
                Dialog::Cancel(_) => {
                    ui.label(text.transfer_cancel_keeps_completed);
                }
            }
            let (accept, dismiss) = crate::ui::controls::dialog_actions(
                ui,
                Some(
                    crate::ui::controls::DialogAction::new(text.transfer_confirm)
                        .danger(matches!(d, Dialog::Delete(..))),
                ),
                Some(t().common.cancel),
            );
            yes = accept;
            no |= dismiss;
        });
    (yes, no || response.should_close())
}

fn size(n: u64) -> String {
    if n >= 1 << 30 {
        format!("{:.1} GiB", n as f64 / (1u64 << 30) as f64)
    } else if n >= 1 << 20 {
        format!("{:.1} MiB", n as f64 / (1u64 << 20) as f64)
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.)
    } else {
        format!("{n} B")
    }
}
