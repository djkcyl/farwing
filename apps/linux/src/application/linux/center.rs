#[path = "activity.rs"]
mod activity;
#[path = "center_connections.rs"]
mod connections;
#[path = "device_details.rs"]
mod device_details;
#[path = "friends.rs"]
mod friends;

use self::connections::DeviceTab;
use super::{Command, DeviceCenter, Event, device_status};
use crate::account::api::{DeviceGroups, DeviceInfo, DeviceList, device_id_text, platform_label};
use crate::account::client::AuthenticatedClient;
use crate::account::server::{ProfileServer as _, ServerConfig};
use crate::i18n::t;
use crate::platform::notifications::{Notifications, Target};
use crate::session::controller::devices::Update as DeviceUpdate;
use crate::ui::center_icon::{Icon, paint_icon};
use crate::ui::controls::{self, DialogAction, DialogIcon};
use crate::ui::{branding, device_list, theme};
use anyhow::Result;
use egui::{Align, Layout, RichText, Sense, vec2};
use farwing_client_core::account::device_sync::{Event as SyncEvent, catalog::Catalog};
use farwing_client_core::session::presence::PresenceState;
use farwing_protocol::api::{AuthSession, Me, NoticeList};
use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Devices,
    Friends,
    Account,
    Records,
    Notices,
    Chat,
    Settings,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Devices => t().center.page_devices,
            Self::Friends => t().center.page_friends,
            Self::Account => t().center.this_account,
            Self::Records => t().records.page,
            Self::Notices => t().notices.page,
            Self::Chat => t().chat.page,
            Self::Settings => t().common.settings,
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    page: Page,
    load: bool,
    device_tab: Option<DeviceTab>,
    connections: connections::State,
    server_origin: Option<(Instant, Option<String>)>,
    restore_unreachable: bool,
    presence: Option<PresenceState>,
    presence_error: Option<String>,
    pub(super) refreshing: bool,
    catalog: Option<Arc<Catalog>>,
    catalog_error: Option<String>,
    list_error: Option<String>,
    power_pending: Option<String>,
    search: String,
    detail: Option<device_details::Details>,
    friends: friends::State,
    activity: activity::State,
    account: Option<(Me, Vec<AuthSession>)>,
    dialog: Option<Dialog>,
    message: Option<String>,
    files: std::collections::BTreeMap<String, crate::features::file_transfer::ui::Window>,
    ports: std::collections::BTreeMap<String, crate::features::port_mapping::ui::PortWindow>,
    desktop: Option<Notifications>,
    seen_notice: Option<i64>,
    checking_notices: bool,
    recheck_notices: bool,
    unread: u32,
    chat: Option<super::chat::LinuxChat>,
}

pub(super) enum Update {
    Friends(friends::Update),
    Activity(activity::Update),
    Account(Me, Vec<AuthSession>),
    Saved {
        lists: Result<crate::account::assist::SavedLists>,
        mutation: Option<Result<&'static str>>,
    },
    Revoked(String),
    Renamed(String, String, String),
    Removed(String, String),
    Message(String),
}

enum Dialog {
    SignOut,
    Revoke(AuthSession),
    RemoveDevice(DeviceInfo),
    Rename(DeviceInfo, String),
    Friend(friends::Dialog),
    Power(DeviceInfo, crate::account::power::PowerAction),
}

fn groups<'a>(catalog: Option<&'a Catalog>, devices: &DeviceList) -> std::borrow::Cow<'a, DeviceGroups> {
    use std::borrow::Cow;
    match catalog {
        Some(catalog) => Cow::Borrowed(&catalog.groups),
        // The profile's cached list can precede the first server response.
        None => Cow::Owned(DeviceGroups::from_list(devices)),
    }
}

pub(super) fn alias(device: &DeviceInfo) -> &str {
    if device.alias.trim().is_empty() {
        t().center.unnamed_device
    } else {
        &device.alias
    }
}

fn time(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .filter(|_| seconds > 0)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| t().center.never.to_owned())
}

fn modal(
    ctx: &egui::Context,
    id: &'static str,
    title: &str,
    icon: DialogIcon,
    width: f32,
    contents: impl FnOnce(&mut egui::Ui) -> Option<bool>,
) -> Option<bool> {
    let response = egui::Modal::new(egui::Id::new(id))
        .frame(controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(width.min(ctx.content_rect().width() - 48.0));
            let close = controls::dialog_header(ui, title, icon, true);
            let answer = contents(ui);
            if close { Some(false) } else { answer }
        });
    response
        .inner
        .or_else(|| response.should_close().then_some(false))
}

fn actions(ui: &mut egui::Ui, label: &str, enabled: bool, danger: bool) -> Option<bool> {
    let (yes, no) = controls::dialog_actions(
        ui,
        Some(DialogAction::new(label).enabled(enabled).danger(danger)),
        Some(t().common.cancel),
    );
    if yes { Some(true) } else { no.then_some(false) }
}

impl DeviceCenter {
    fn request_center<F, Fut>(&mut self, request: F)
    where
        F: FnOnce(Arc<AuthenticatedClient>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Update>> + Send + 'static,
    {
        let Some((client, _)) = &self.account else {
            return;
        };
        if self.busy {
            return;
        }
        let client = client.clone();
        let generation = self.generation;
        self.busy = true;
        self.error = None;
        let sender = self.sender.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let result = request(client).await;
            let _ = sender.send(Event::Center(generation, result));
            ctx.request_repaint();
        });
    }

    pub(super) fn finish_center(&mut self, result: Result<Update>) {
        use crate::account::device_change::DeviceChange;
        self.busy = false;
        if self.center.power_pending.take().is_some() {
            self.device_command(Command::RefreshStatus);
        }
        match result {
            Ok(Update::Friends(update)) => self.finish_friends(update),
            Ok(Update::Activity(update)) => {
                if let activity::Update::Notices(None, list, _) = &update {
                    self.center.unread = 0;
                    self.center.seen_notice = self.center.seen_notice.max(list.iter().map(|n| n.id).max());
                }
                self.center.activity.finish(update);
            }
            Ok(Update::Account(me, sessions)) => self.center.account = Some((me, sessions)),
            Ok(Update::Saved { lists, mutation }) => self.finish_saved(lists, mutation),
            Ok(Update::Revoked(id)) => {
                if let Some((_, sessions)) = &mut self.center.account {
                    sessions.retain(|session| session.device_id != id);
                }
            }
            Ok(Update::Renamed(id, alias, message)) => {
                self.device_command(Command::Change(DeviceChange::renamed(id, alias)));
                self.center.message = Some(message);
            }
            Ok(Update::Removed(id, message)) => {
                self.device_command(Command::Change(DeviceChange::removed(id)));
                self.center.detail = None;
                self.center.message = Some(message);
            }
            Ok(Update::Message(message)) => self.center.message = Some(message),
            Err(error) => {
                self.center.message = None;
                self.show_error(error);
            }
        }
    }

    pub(super) fn finish_notices(&mut self, result: Result<NoticeList>, focused: bool) {
        self.center.checking_notices = false;
        if let Ok(list) = result {
            let newest = list.notices.iter().map(|n| n.id).max();
            if !focused || self.center.page != Page::Notices {
                self.center.unread = list.unread;
            }
            if let Some(seen) = self.center.seen_notice {
                for notice in list.notices.iter().rev().filter(|n| !n.read && n.id > seen) {
                    if !focused && let Some(desktop) = &self.center.desktop {
                        // Keep device names, IP addresses and account details in the app.
                        let text = &t().notices;
                        desktop.show(Target::Account(notice.id), text.page, (text.kind)(&notice.kind));
                    } else if self.center.page == Page::Notices {
                        self.center.load = true;
                    }
                }
            }
            self.center.seen_notice = self.center.seen_notice.max(newest).or(Some(0));
        }
        if std::mem::take(&mut self.center.recheck_notices) {
            self.check_notices();
        }
    }

    fn check_notices(&mut self) {
        let Some((client, _)) = &self.account else { return };
        if self.center.checking_notices {
            self.center.recheck_notices = true;
            return;
        }
        self.center.checking_notices = true;
        let (client, sender, wake) = (client.clone(), self.sender.clone(), self.wake.clone());
        let generation = self.generation;
        self.runtime.spawn(async move {
            let result = client
                .request(|api| async move { api.notices(None, 20).await })
                .await;
            let _ = sender.send(Event::Notices(generation, result));
            wake();
        });
    }

    pub(super) fn poll_chat_notices(&mut self, focused: bool) {
        if let Some(chat) = &mut self.center.chat {
            chat.set_visibility(self.center.page == Page::Chat && self.center.detail.is_none(), focused);
            chat.poll_notices(if focused { None } else { self.center.desktop.as_ref() });
        }
    }

    pub(super) fn open_notification(&mut self, target: Target) {
        match target {
            Target::Chat(channel) => {
                self.navigate(Page::Chat);
                if let Some(chat) = &mut self.center.chat {
                    chat.open(channel);
                }
            }
            Target::Account(_) => self.navigate(Page::Notices),
        }
    }

    pub(super) fn file_viewports(&self) -> impl Iterator<Item = egui::ViewportId> + '_ {
        self.center.files.values().map(|window| window.id)
    }

    pub(super) fn show_center_tools(&mut self, ctx: &egui::Context) {
        self.center.files.retain(|_, window| window.show(ctx));
        self.center.ports.retain(|_, window| window.show(ctx));
    }

    pub(super) fn start_chat(&mut self, client: &Arc<AuthenticatedClient>) {
        let generation = self.generation;
        let (sender, wake) = (self.sender.clone(), self.wake.clone());
        self.center.desktop = Some(Notifications::start(&self.runtime, move |target| {
            let _ = sender.send(Event::OpenNotification(generation, target));
            wake();
        }));
        self.center.chat = Some(super::chat::LinuxChat::new(
            Arc::clone(client), self.runtime.clone(), self.ctx.clone(), self.wake.clone(),
        ));
    }

    fn navigate(&mut self, page: Page) {
        if self.center.page == Page::Settings && page != Page::Settings {
            self.settings.leave();
        }
        if page != Page::Chat && let Some(chat) = &self.center.chat {
            chat.set_visibility(false, false);
        }
        self.center.page = page;
        self.center.detail = None;
        self.center.load = true;
        self.center.message = None;
        self.error = None;
    }

    fn open_details(&mut self, device: &DeviceInfo) {
        self.center.detail = Some(device_details::Details {
            id: device.device_id.clone(),
            data: None,
            pending: false,
        });
        self.center.load = !self.center.catalog.as_ref().is_some_and(|catalog| {
            catalog.details.get(&device.device_id).is_some_and(|d| d.value.is_ok())
        });
        self.center.message = None;
        self.error = None;
    }

    fn refresh_page(&mut self) {
        if let Some(detail) = &mut self.center.detail {
            let id = detail.id.clone();
            detail.pending = true;
            self.wallpapers.refresh(&id);
            self.device_command(Command::Detail(id));
            self.device_command(Command::Refresh);
            return;
        }
        match self.center.page {
            Page::Friends => self.refresh_friends(),
            Page::Records => self.refresh_records(None),
            Page::Notices => self.refresh_notices(None),
            Page::Devices | Page::Chat | Page::Settings => {}
            Page::Account => self.request_center(|client| async move {
                let (me, sessions) =
                    tokio::try_join!(client.account_info(), client.auth_sessions())?;
                Ok(Update::Account(me, sessions.sessions))
            }),
        }
    }

    fn device_tab(&self) -> DeviceTab {
        self.center.device_tab.unwrap_or(if self.account.is_some() {
            DeviceTab::Mine
        } else {
            DeviceTab::Nearby
        })
    }

    fn refresh_visible(&mut self, client: Option<&Arc<AuthenticatedClient>>) {
        if self.center.page == Page::Devices && self.center.detail.is_none() {
            match self.device_tab() {
                DeviceTab::Nearby => self.joins.refresh_nearby(),
                DeviceTab::Recent if client.is_some() => self.refresh_saved(),
                DeviceTab::Recent => {}
                DeviceTab::Mine => self.device_command(Command::Refresh),
            }
        } else if client.is_some() {
            self.refresh_page();
        }
    }

    pub(super) fn finish_account_check(
        &mut self,
        result: &Result<Option<Arc<AuthenticatedClient>>>,
    ) {
        self.center.server_origin = None;
        self.center.restore_unreachable = !self.login_open
            && result
                .as_ref()
                .err()
                .and_then(crate::account::api::failure_code)
                .is_some_and(crate::account::session_restore::out_of_reach);
        if matches!(result, Ok(Some(_))) {
            self.center.load = self.center.page != Page::Devices
                || self.center.device_tab == Some(DeviceTab::Recent);
        }
    }

    pub(super) fn update_devices(&mut self, update: DeviceUpdate) {
        let Some((client, list)) = &mut self.account else {
            return;
        };
        match update {
            DeviceUpdate::CheckNotices => self.check_notices(),
            DeviceUpdate::Sync(SyncEvent::Refreshing) => self.center.refreshing = true,
            DeviceUpdate::Sync(SyncEvent::Devices(mut devices)) => {
                devices.sort();
                if let Some(detail) = &mut self.center.detail
                    && !devices.all().any(|d| d.device_id == detail.id)
                {
                    detail.pending = false;
                    detail.data = None;
                }
                *list = Arc::new(devices);
                self.center.refreshing = false;
                self.center.list_error = None;
            }
            DeviceUpdate::Sync(SyncEvent::Catalog(Ok(catalog))) => {
                if let Some(detail) = &mut self.center.detail
                    && catalog.groups.entries().any(|(_, d)| d.device_id == detail.id)
                {
                    detail.data = None;
                    if !detail.pending && !catalog.details.contains_key(&detail.id) {
                        self.center.load = true;
                    }
                }
                self.center.catalog = Some(Arc::new(catalog));
                self.center.catalog_error = None;
            }
            DeviceUpdate::Sync(SyncEvent::Catalog(Err(error))) => {
                self.center.catalog_error = Some(error);
            }
            DeviceUpdate::Sync(SyncEvent::Detail(id, result)) => {
                if let Some(detail) = self.center.detail.as_mut().filter(|d| d.id == id) {
                    detail.pending = false;
                    // Friends' devices aren't members of the account catalog.
                    detail.data = Some(result);
                }
            }
            DeviceUpdate::ListFailed(error) => {
                self.center.refreshing = false;
                self.center.list_error = Some(error);
            }
            DeviceUpdate::Presence(state) => {
                if matches!(state, PresenceState::Online) {
                    self.center.presence_error = None;
                }
                self.center.presence = Some(state);
            }
            DeviceUpdate::Warning(message) => self.center.presence_error = Some(message),
            DeviceUpdate::Ended(message) => {
                let client = client.clone();
                self.end_account(client, Some(message));
            }
        }
    }

    fn device_status(&self, device: &DeviceInfo) -> device_status::DeviceStatus {
        let viewer = self.viewers.activity(&device.device_id);
        device_status::resolve(
            device,
            self.account.as_ref().map(|(_, list)| list.current_device.device_id.as_str()),
            viewer.map(|(playing, _)| playing),
            viewer.is_some_and(|(_, closing)| closing),
            self.center.power_pending.as_ref() == Some(&device.device_id),
        )
    }

    fn status_bar(&mut self, root: &mut egui::Ui, client: Option<&Arc<AuthenticatedClient>>) {
        // Display the configured server, not the unsaved address in the login form.
        // Guest connections can configure the first server on their own.
        if self.center.server_origin.as_ref().is_none_or(|(at, _)| {
            at.elapsed() >= Duration::from_secs(2)
        }) {
            self.center.server_origin = Some((
                Instant::now(),
                ServerConfig::load().ok().flatten().map(|server| server.origin().to_owned()),
            ));
        }
        let origin = self
            .center
            .server_origin
            .as_ref()
            .and_then(|(_, origin)| origin.clone());
        let unreachable = client.map_or(self.center.restore_unreachable, |client| {
            client.server_unreachable()
        });
        let checking = self.login_status.is_some()
            || (client.is_some() && !unreachable && matches!(
                self.center.presence,
                None | Some(PresenceState::Connecting | PresenceState::Reconnecting)
            ));
        let text = &t().center;
        let (label, color) = if checking {
            (text.status_connecting, theme::ACCENT)
        } else if unreachable {
            (text.status_unreachable, theme::AMBER)
        } else if matches!(self.center.presence, Some(PresenceState::Online)) {
            (text.status_online, theme::GREEN)
        } else if client.is_some() {
            (t().common.offline, theme::MUTED)
        } else if origin.is_some() {
            (t().common.signed_out, theme::MUTED)
        } else {
            (text.status_no_server, theme::MUTED)
        };
        egui::Panel::bottom("linux-device-status")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(16, 6)),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    let (dot, _) = ui.allocate_exact_size(vec2(6.0, 6.0), Sense::hover());
                    ui.painter().circle_filled(dot.center(), 3.0, color);
                    ui.label(RichText::new(label).small());
                    if !checking && unreachable {
                        if ui
                            .add_enabled(!self.busy, egui::Link::new(text.reconnect_now))
                            .clicked()
                        {
                            if client.is_some() {
                                farwing_client_core::session::reconnect::now();
                                self.device_command(Command::Refresh);
                            } else {
                                self.account(None);
                            }
                        }
                    } else if !checking
                        && client.is_none()
                        && origin.is_none()
                        && ui
                            .add_enabled(!self.busy, egui::Link::new(text.status_set_up_server))
                            .clicked()
                    {
                        self.open_login();
                    }
                    if let Some(origin) = &origin {
                        ui.add(egui::Label::new(RichText::new(origin).small()).truncate())
                            .on_hover_text(origin);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                                .small()
                                .color(theme::MUTED),
                        );
                    });
                });
            });
    }

    fn sign_in_prompt(&mut self, ui: &mut egui::Ui) {
        device_list::empty(ui, t().common.signed_out);
        if ui
            .add_enabled(!self.busy, controls::primary(t().common.sign_in))
            .clicked()
        {
            self.open_login();
        }
    }

    pub(super) fn devices_page(&mut self, root: &mut egui::Ui) {
        let account = self.account.clone();
        let client = account.as_ref().map(|(client, _)| client);
        if client.is_some() {
            // Input ownership and background transfers can change without a device push.
            if matches!(self.center.page, Page::Devices | Page::Friends) || self.center.detail.is_some() {
                root.ctx().request_repaint_after(Duration::from_millis(250));
            }
        }
        let text = t();
        self.status_bar(root, client);
        egui::Panel::left("linux-device-navigation")
            .resizable(false)
            .exact_size(theme::SIDEBAR_WIDTH)
            .frame(
                egui::Frame::new()
                    .fill(theme::SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(12, 18)),
            )
            .show(root, |ui| self.navigation(ui, client));

        if self.center.load && !self.busy {
            self.center.load = false;
            self.refresh_visible(client);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin {
                        left: 28,
                        right: 28,
                        top: 24,
                        bottom: 0,
                    }),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    if self.center.detail.is_some()
                        && controls::back_button(
                            ui,
                            &(text.center.back_to)(self.center.page.title()),
                        )
                        .clicked()
                    {
                        self.center.detail = None;
                        self.error = None;
                        self.center.message = None;
                    }
                    let is_details = self.center.detail.is_some();
                    ui.heading(if is_details {
                        text.center.page_device_details
                    } else {
                        self.center.page.title()
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.busy || self.center.refreshing || self.center.detail.as_ref().is_some_and(|d| d.pending) {
                            ui.spinner();
                        }
                        let local_refresh = !is_details
                            && self.center.page == Page::Devices
                            && self.device_tab() == DeviceTab::Nearby;
                        if (local_refresh || (client.is_some() && !matches!(self.center.page, Page::Chat | Page::Settings)))
                            && ui
                                .add_enabled(
                                    !self.busy || local_refresh,
                                    controls::secondary(if is_details {
                                        text.center.refresh_details
                                    } else {
                                        text.common.refresh
                                    }),
                                )
                                .clicked()
                        {
                            self.refresh_visible(client);
                        }
                    });
                });
                let is_details = self.center.detail.is_some();
                if !is_details && self.center.page == Page::Devices {
                    self.show_join(ui);
                    ui.horizontal_wrapped(|ui| {
                        for tab in [DeviceTab::Mine, DeviceTab::Nearby, DeviceTab::Recent] {
                            if tab == DeviceTab::Mine && account.is_none() {
                                continue;
                            }
                            if ui.selectable_label(self.device_tab() == tab, tab.title()).clicked() {
                                self.center.device_tab = Some(tab);
                                self.center.load = true;
                                ui.ctx().request_repaint();
                            }
                        }
                    });
                }
                if let Some(error) = &self.error {
                    ui.colored_label(theme::RED, error);
                }
                if let Some(error) = self.center.list_error.as_ref()
                    .or(self.center.catalog_error.as_ref())
                    .or(self.center.presence_error.as_ref())
                {
                    ui.colored_label(theme::AMBER, error);
                }
                if let Some(message) = &self.center.message {
                    ui.colored_label(theme::GREEN, message);
                }
                ui.add_space(10.0);
                if (is_details || self.center.page != Page::Chat)
                    && self.center.chat.as_mut().is_some_and(|chat| chat.show_notice(ui))
                {
                    self.navigate(Page::Chat);
                }
                let is_details = self.center.detail.is_some();
                if !is_details && self.center.page == Page::Settings {
                    self.settings_page(ui);
                    return;
                }
                if !is_details && self.center.page == Page::Chat
                    && let Some((client, devices)) = &account
                    && let Some(page) = &mut self.center.chat
                {
                    if let Some(device) = page.show_with_devices(ui, Some(devices)) {
                        self.connect(client.clone(), device);
                    }
                    return;
                }
                controls::page_scroll("linux-center-page")
                    .id_salt((
                        self.center.page.title(),
                        self.center.detail.as_ref().map(|detail| &detail.id),
                    ))
                    .show(ui, |ui| {
                        if self.center.page == Page::Devices && !is_details {
                            match self.device_tab() {
                                DeviceTab::Nearby => self.joins.show_nearby(ui, &self.runtime),
                                DeviceTab::Recent => self.recent_connections(ui),
                                DeviceTab::Mine => {
                                    if let Some((client, devices)) = &account {
                                        self.device_groups(ui, client, devices);
                                    }
                                }
                            }
                        } else if let Some((client, devices)) = &account {
                            if is_details {
                                self.details_page(ui, client, devices);
                                return;
                            }
                            match self.center.page {
                                Page::Friends => self.friends_page(ui, client, devices),
                                Page::Account => self.account_page(ui, client),
                                Page::Records => self.records_page(ui),
                                Page::Notices => self.notices_page(ui),
                                Page::Devices | Page::Chat | Page::Settings => {}
                            }
                        } else {
                            self.sign_in_prompt(ui);
                        }
                    });
            });
        self.saved_dialog(root.ctx());
        if let Some((client, devices)) = &account
            && let Some(dialog) = self.center.dialog.take()
        {
            self.center_dialog(root.ctx(), client, devices, dialog);
        }
    }

    fn navigation(&mut self, ui: &mut egui::Ui, client: Option<&Arc<AuthenticatedClient>>) {
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
        let logo = branding::logo_size(theme::LOGO_SIDEBAR);
        branding::paint_logo(
            ui.painter(),
            row.center().x - logo.x * 0.5,
            row.center().y,
            theme::LOGO_SIDEBAR,
            theme::TEXT,
        );
        ui.add_space(22.0);
        for (page, icon) in [
            (Page::Devices, Icon::Monitor),
            (Page::Friends, Icon::Friends),
            (Page::Chat, Icon::Chat),
            (Page::Records, Icon::Records),
            (Page::Notices, Icon::Notices),
            (Page::Account, Icon::Info),
            (Page::Settings, Icon::Settings),
        ] {
            let enabled = !self.busy || client.is_none();
            let selected = self.center.page == page;
            let (row, response) = ui
                .add_enabled_ui(enabled, |ui| {
                    ui.allocate_exact_size(
                        vec2(ui.available_width(), theme::NAV_HEIGHT),
                        Sense::click(),
                    )
                })
                .inner;
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::SelectableLabel,
                    enabled,
                    selected,
                    page.title(),
                )
            });
            if selected || response.hovered() {
                ui.painter().rect_filled(
                    row,
                    theme::CONTROL_RADIUS,
                    if selected {
                        theme::SELECTED
                    } else {
                        theme::HOVER
                    },
                );
            }
            paint_icon(
                ui.painter(),
                egui::Rect::from_center_size(row.left_center() + vec2(20.0, 0.0), vec2(22.0, 22.0)),
                icon,
                if selected {
                    theme::ACCENT
                } else {
                    theme::MUTED
                },
            );
            ui.painter().text(
                row.left_center() + vec2(42.0, 0.0),
                egui::Align2::LEFT_CENTER,
                page.title(),
                egui::FontId::proportional(theme::BODY),
                theme::TEXT,
            );
            let unread = match page {
                Page::Notices => self.center.unread as usize,
                Page::Chat => self.center.chat.as_ref().map_or(0, |chat| chat.unread_count()),
                _ => 0,
            };
            if unread > 0 {
                ui.painter().text(
                    row.right_center() - vec2(10.0, 0.0),
                    egui::Align2::RIGHT_CENTER,
                    unread.to_string(),
                    egui::FontId::proportional(theme::SMALL),
                    theme::ACCENT,
                );
            }
            if response.clicked() && (!selected || self.center.detail.is_some()) {
                self.navigate(page);
            }
        }
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            let Some(client) = client else {
                if ui
                    .add_enabled(!self.busy, controls::secondary(t().common.sign_in))
                    .clicked()
                {
                    self.open_login();
                }
                ui.label(RichText::new(t().common.signed_out).color(theme::MUTED));
                ui.separator();
                return;
            };
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), theme::VIEWER_CAPTION_BUTTON),
                Layout::right_to_left(Align::Center),
                |ui| {
                    if ui
                        .add_enabled_ui(!self.busy, |ui| {
                            let (rect, response) =
                                controls::icon_button_area(ui, theme::VIEWER_CAPTION_BUTTON);
                            paint_icon(
                                ui.painter(),
                                rect,
                                Icon::Logout,
                                if response.hovered() {
                                    theme::TEXT
                                } else {
                                    theme::MUTED
                                },
                            );
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    t().common.sign_out,
                                )
                            });
                            response.on_hover_text(t().common.sign_out)
                        })
                        .inner
                        .clicked()
                    {
                        self.center.dialog = Some(Dialog::SignOut);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let account = client.account_name();
                        let name = if account.is_empty() {
                            t().center.signed_in
                        } else {
                            &account
                        };
                        ui.add(egui::Label::new(name).truncate())
                            .on_hover_text(name);
                    });
                },
            );
            ui.separator();
        });
    }

    fn device_groups(
        &mut self,
        ui: &mut egui::Ui,
        client: &Arc<AuthenticatedClient>,
        devices: &DeviceList,
    ) {
        device_list::toolbar(ui, &mut self.center.search, |_| {});
        let query = self.center.search.trim().to_lowercase();
        let catalog = self.center.catalog.clone();
        let groups = groups(catalog.as_deref(), devices);
        let current = &devices.current_device;
        let mut any = false;
        for (title, rows, exclude_current) in [
            (
                t().session.group_computers,
                groups.desktop_devices.as_slice(),
                true,
            ),
            (
                t().session.group_mobile,
                groups.mobile_devices.as_slice(),
                true,
            ),
            (
                t().center.page_this_device,
                std::slice::from_ref(current),
                false,
            ),
        ] {
            let shown: Vec<_> = rows
                .iter()
                .filter(|d| {
                    (!exclude_current || d.device_id != current.device_id)
                        && device_list::matches(
                            &query,
                            &[
                                alias(d),
                                &device_id_text(&d.device_id),
                                platform_label(d.platform),
                                &d.version_name,
                            ],
                        )
                })
                .collect();
            if !shown.is_empty() {
                device_list::heading(
                    ui,
                    title,
                    exclude_current.then_some(shown.len()),
                    !any,
                    |_| {},
                );
                any = true;
                for device in shown {
                    self.device_row(ui, client, device, !exclude_current);
                }
            }
        }
        if !any {
            device_list::empty(ui, t().center.no_matching_devices);
        }
    }

    fn device_row(
        &mut self,
        ui: &mut egui::Ui,
        client: &Arc<AuthenticatedClient>,
        device: &DeviceInfo,
        local: bool,
    ) {
        ui.push_id(&device.device_id, |ui| {
            let texture = self.wallpapers.texture(
                ui.ctx(),
                &device.device_id,
                &device.wallpaper_url,
                super::wallpaper::Size::Small,
            );
            let detail = format!(
                "{} · {}",
                platform_label(device.platform),
                device_id_text(&device.device_id)
            );
            let mut details = false;
            let mut connect = false;
            let selected = device_list::row(
                ui,
                &device_list::Row {
                    title: alias(device),
                    tile: device_list::Tile::of(texture.as_ref(), device.platform),
                    status: (!local).then(|| {
                        let status = self.device_status(device);
                        (status.label(), status.color())
                    }),
                    chips: &[],
                    extra_badges: None,
                    detail: &detail,
                    selected: Some(false),
                },
                |ui| {
                    details = ui
                        .add_enabled(!self.busy, controls::secondary(t().common.details))
                        .clicked();
                    if !local && can_view(device) {
                        connect = ui
                            .add_enabled(
                                !self.busy && device.is_connected(),
                                controls::primary(t().common.connect),
                            )
                            .clicked();
                    }
                },
            );
            if connect {
                self.connect(client.clone(), device.clone());
            } else if !self.busy && (selected || details) {
                self.open_details(device);
            }
        });
    }

    fn account_page(&mut self, ui: &mut egui::Ui, client: &Arc<AuthenticatedClient>) {
        let Some((me, sessions)) = &self.center.account else {
            return;
        };
        ui.label(format!("{} · {}", t().center.username, me.username));
        if !me.nickname.is_empty() && me.nickname != me.username {
            ui.label(&me.nickname);
        }
        ui.add_space(12.0);
        device_list::heading(
            ui,
            t().center.this_and_other_devices,
            Some(sessions.len()),
            true,
            |_| {},
        );
        for session in sessions {
            let current = session.current || session.device_id == client.device_id();
            controls::card().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        let name = if session.device_alias.is_empty() {
                            t().center.unnamed_device
                        } else {
                            &session.device_alias
                        };
                        ui.label(RichText::new(name).strong());
                        ui.label(format!(
                            "{} · {}",
                            platform_label(session.platform),
                            device_id_text(&session.device_id)
                        ));
                        ui.label(
                            RichText::new(format!(
                                "{} · {}",
                                time(session.created_at),
                                time(session.last_used_at)
                            ))
                            .small()
                            .color(theme::MUTED),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if current {
                            ui.label(t().center.page_this_device);
                        } else if ui
                            .add_enabled(
                                !self.busy,
                                controls::secondary((t().records.event)("auth.revoke")),
                            )
                            .clicked()
                        {
                            self.center.dialog = Some(Dialog::Revoke(session.clone()));
                        }
                    });
                });
            });
        }
    }

    fn center_dialog(
        &mut self,
        ctx: &egui::Context,
        client: &Arc<AuthenticatedClient>,
        devices: &DeviceList,
        dialog: Dialog,
    ) {
        let text = t();
        match dialog {
            Dialog::SignOut => {
                let answer = modal(
                    ctx,
                    "linux-sign-out",
                    text.center.sign_out_title,
                    DialogIcon::Warning,
                    420.0,
                    |ui| {
                        ui.label(text.center.sign_out_body);
                        actions(ui, text.common.sign_out, !self.busy, true)
                    },
                );
                match answer {
                    None => self.center.dialog = Some(Dialog::SignOut),
                    Some(true) => self.signed_out(client.clone()),
                    Some(false) => {}
                }
            }
            Dialog::Revoke(session) => {
                let label = (text.records.event)("auth.revoke");
                let answer = modal(
                    ctx,
                    "linux-revoke-login",
                    label,
                    DialogIcon::Warning,
                    420.0,
                    |ui| {
                        ui.label(&session.device_alias);
                        ui.label(device_id_text(&session.device_id));
                        actions(
                            ui,
                            label,
                            !self.busy
                                && !session.current
                                && session.device_id != client.device_id(),
                            true,
                        )
                    },
                );
                match answer {
                    None => self.center.dialog = Some(Dialog::Revoke(session)),
                    Some(true) => self.request_center(move |client| async move {
                        client.revoke_auth_session(&session.device_id).await?;
                        Ok(Update::Revoked(session.device_id))
                    }),
                    Some(false) => {}
                }
            }
            Dialog::Friend(dialog) => self.friend_dialog(ctx, devices, dialog),
            dialog => self.details_dialog(ctx, client, devices, dialog),
        }
    }
}

pub(super) fn can_view(device: &DeviceInfo) -> bool {
    device.platform.is_desktop()
        && device.controlled_support
        && device.controllable
        && (!device.is_shared() || device.granted(farwing_protocol::caps::VIEW))
}
