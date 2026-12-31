//! Native Linux device center. Authentication and sessions use the Farwing client stack.
#[path = "linux/center.rs"]
mod center;
#[path = "linux/cli.rs"]
mod cli;
#[path = "linux/chat.rs"]
mod chat;
#[path = "file_picker.rs"]
pub(crate) mod file_picker;
use crate::desktop::device_status;
#[path = "linux/device_switch.rs"]
mod device_switch;
#[path = "linux/joins.rs"]
mod joins;
#[path = "linux/login.rs"]
mod login;
#[path = "linux/settings.rs"]
mod settings;
use crate::desktop::updates;
#[path = "linux/updates.rs"]
mod update_dialog;
#[path = "viewer_shortcuts.rs"]
pub(crate) mod viewer_shortcuts;
#[path = "viewer/linux.rs"]
pub(crate) mod viewer;
#[path = "linux/viewers.rs"]
mod viewers;
pub(crate) use crate::desktop::wallpaper;
#[path = "linux/windows.rs"]
mod windows;

use crate::account::api::{DeviceInfo, DeviceList};
use crate::account::client::{AuthenticatedClient, NoSavedSession};
use crate::account::login::{self as account_login, Credentials};
use crate::account::server::{ProfileServer as _, ServerConfig};
use crate::i18n::t;
use crate::media::{ConnectionMediaOptions, LocalDisplayInfo, local_display_or_default};
use crate::session::controller::devices::{Command, Devices, Update};
use anyhow::Result;
use clap::Parser;
use std::sync::{Arc, mpsc};

#[derive(Parser)]
#[command(
    name = "Farwing",
    version,
    about = "Farwing remote desktop client for Linux"
)]
struct Arguments {
    #[arg(long)]
    profile: Option<String>,
    #[arg(long)]
    log_level: Option<String>,
    #[command(subcommand)]
    command: Option<cli::Command>,
}

pub fn run() -> Result<()> {
    let args = Arguments::parse();
    crate::product::init_profile(args.profile.as_deref())?;
    crate::i18n::init();
    let _logging = crate::diagnostics::logging::init(args.log_level.as_deref(), None)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let launch = if let Some(command) = args.command {
        match runtime.block_on(cli::run(command))? {
            Some(launch) => Some(launch),
            None => return Ok(()),
        }
    } else {
        None
    };
    let _shortcuts = viewer_shortcuts::Watcher::new(&viewer_shortcuts::RUNTIME)
        .inspect_err(|error| tracing::warn!(%error, "shortcut settings watcher unavailable"))
        .ok();
    let entered = runtime.enter();
    let result = windows::run(launch);
    drop(entered);
    crate::features::clipboard::shutdown();
    runtime.block_on(crate::session::controller::shutdown_services());
    result
}

enum Event {
    Account(u64, Result<Option<Arc<AuthenticatedClient>>>),
    LoginProgress(u64, account_login::LoginProgress),
    ServerChecked(ServerConfig, Result<crate::account::compat::ServerCheck, crate::account::compat::CheckError>),
    Devices(u64, Update),
    RefreshDevices(u64),
    SignedOut(u64, Option<String>),
    Center(u64, Result<center::Update>),
    Notices(u64, Result<farwing_protocol::api::NoticeList>),
    OpenNotification(u64, crate::platform::notifications::Target),
}

struct DeviceCenter {
    ctx: egui::Context,
    wake: Arc<dyn Fn() + Send + Sync>,
    runtime: tokio::runtime::Handle,
    sender: mpsc::Sender<Event>,
    events: mpsc::Receiver<Event>,
    sign_in: login::LoginScreen,
    login_open: bool,
    login_status: Option<&'static str>,
    generation: u64,
    account: Option<(Arc<AuthenticatedClient>, Arc<DeviceList>)>,
    devices: Option<Devices>,
    logout: Option<tokio::task::JoinHandle<()>>,
    pending_join: Option<(joins::JoinRequest, ConnectionMediaOptions)>,
    center: center::State,
    wallpapers: wallpaper::Wallpapers,
    viewers: viewers::Windows,
    joins: joins::JoinUi,
    settings: settings::SettingsUi,
    media: ConnectionMediaOptions,
    local_display: LocalDisplayInfo,
    updates: updates::UpdateCheck,
    busy: bool,
    error: Option<String>,
}

impl DeviceCenter {
    fn new(
        runtime: tokio::runtime::Handle,
        ctx: egui::Context,
        wake: Arc<dyn Fn() + Send + Sync>,
        launch: Option<cli::Launch>,
    ) -> Self {
        let (sender, events) = mpsc::channel();
        let source = ServerConfig::load().map_err(|error| format!("{error:#}"));
        let (server, fingerprint, error) = match &source {
            Ok(Some(config)) => (
                config.origin().to_owned(),
                config.pinned_fingerprint().unwrap_or_default(),
                None,
            ),
            Ok(None) => (String::new(), String::new(), None),
            Err(error) => (String::new(), String::new(), Some(error.clone())),
        };
        let mut settings = settings::SettingsUi::default();
        let media = crate::media::preferences::load().unwrap_or_else(|error| {
            settings.error = Some(format!("{error:#}"));
            ConnectionMediaOptions::default()
        });
        let mut state = Self {
            updates: updates::UpdateCheck::start(&ctx, updates::ReleaseSource::Selected(source)),
            ctx,
            wake,
            runtime,
            sender,
            events,
            sign_in: login::LoginScreen::new(server, fingerprint),
            login_open: false,
            login_status: None,
            generation: 0,
            account: None,
            devices: None,
            logout: None,
            pending_join: None,
            center: center::State::default(),
            wallpapers: wallpaper::Wallpapers::default(),
            viewers: viewers::Windows::default(),
            joins: joins::JoinUi::default(),
            settings,
            media,
            local_display: local_display_or_default(),
            busy: false,
            error,
        };
        if let Some(cli::Launch::Account { client, device, options }) = launch {
            state.start_account(client.clone());
            state.connect_media(client, device, options);
        } else {
            if !state.sign_in.server().is_empty() {
                state.account(None);
            }
            if let Some(cli::Launch::Join { request, options }) = launch {
                if state.busy && request.uses_saved_account() {
                    state.pending_join = Some((request, options));
                } else {
                    state.open_join_media(request, options);
                }
            }
        }
        state
    }

    fn account(&mut self, login: Option<Credentials>) {
        self.generation += 1;
        let generation = self.generation;
        self.busy = true;
        self.error = None;
        self.login_status = Some(if login.is_some() {
            t().app.signing_in
        } else {
            t().app.restoring_sign_in
        });
        let sender = self.sender.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let result = async {
                if let Some(credentials) = login {
                    account_login::login_with_progress(credentials, |stage| {
                        let _ = sender.send(Event::LoginProgress(generation, stage));
                        ctx.request_repaint();
                    })
                    .await?;
                }
                let client = match AuthenticatedClient::from_saved_session() {
                    Ok(client) => Arc::new(client),
                    Err(error) if error.is::<NoSavedSession>() => return Ok(None),
                    Err(error) => return Err(error),
                };
                Ok(Some(client))
            }
            .await;
            let _ = sender.send(Event::Account(generation, result));
            ctx.request_repaint();
        });
    }

    fn start_account(&mut self, client: Arc<AuthenticatedClient>) {
        let id = client.device_id();
        let mut list = crate::transport::NETWORK.records.device_list(client.user_id())
            .filter(|list| list.current_device.device_id == id)
            .unwrap_or_else(|| DeviceList {
                current_device: DeviceInfo {
                    device_id: id,
                    alias: client.suggested_device_name(),
                    platform: crate::product::PLATFORM,
                    version_name: crate::product::VERSION.into(),
                    ..Default::default()
                },
                devices: Vec::new(),
                shared: Vec::new(),
            });
        list.sort();
        let generation = self.generation;
        let sender = self.sender.clone();
        let wake = self.wake.clone();
        self.devices = Some(Devices::start(client.clone(), move |update| {
            let _ = sender.send(Event::Devices(generation, update));
            wake();
        }));
        self.login_open = false;
        self.start_chat(&client);
        self.account = Some((client, Arc::new(list)));
    }

    fn device_command(&self, command: Command) {
        if let Some(devices) = &self.devices {
            devices.send(command);
        }
    }

    fn connect(&mut self, client: Arc<AuthenticatedClient>, device: DeviceInfo) {
        self.connect_media(client, device, self.media);
    }

    fn connect_media(
        &mut self,
        client: Arc<AuthenticatedClient>,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    ) -> egui::ViewportId {
        self.viewers.open(
            &self.ctx,
            &self.runtime,
            Some(client),
            joins::JoinRequest::account(device),
            options,
        )
    }

    fn show_join(&mut self, ui: &mut egui::Ui) {
        match self.joins.show(ui, &self.runtime, self.account.as_ref().map(|(_, list)| list.as_ref())) {
            Some(joins::JoinAction::Account(device)) => {
                if let Some((client, _)) = &self.account {
                    self.connect(Arc::clone(client), device);
                }
            }
            Some(joins::JoinAction::Join(request)) => self.open_join(request),
            None => {}
        }
    }

    fn open_join(&mut self, request: joins::JoinRequest) {
        self.open_join_media(request, self.media);
    }

    fn open_join_media(&mut self, request: joins::JoinRequest, options: ConnectionMediaOptions) {
        let client = self.account.as_ref().map(|(client, _)| Arc::clone(client));
        self.viewers.open(&self.ctx, &self.runtime, client, request, options);
    }

    fn signed_out(&mut self, client: Arc<AuthenticatedClient>) {
        self.end_account(client, None);
    }

    fn end_account(&mut self, client: Arc<AuthenticatedClient>, reason: Option<String>) {
        self.generation += 1;
        let generation = self.generation;
        let devices = self.devices.take();
        let mut viewers = std::mem::take(&mut self.viewers);
        viewers.close_all("sign_out");
        self.account = None;
        self.center = center::State::default();
        self.wallpapers.clear();
        self.joins = joins::JoinUi::default();
        self.busy = true;
        self.login_status = Some(t().app.signing_out);
        let sender = self.sender.clone();
        let ctx = self.ctx.clone();
        self.logout = Some(self.runtime.spawn(async move {
            if let Some(devices) = devices {
                devices.close().await;
            }
            viewers.shutdown().await;
            let error = if let Some(reason) = reason {
                client.close().await;
                Some(reason)
            } else {
                let result = client.logout().await;
                result.local_error.or(result.remote_error)
            };
            let _ = sender.send(Event::SignedOut(generation, error));
            ctx.request_repaint();
        }));
    }

    fn show_error(&mut self, error: anyhow::Error) {
        self.error = Some(format!("{error:#}"));
    }
}

impl Drop for DeviceCenter {
    fn drop(&mut self) {
        self.viewers.close_all("device_center_dropped");
        self.runtime.block_on(async {
            self.viewers.shutdown().await;
            if let Some(devices) = self.devices.take() {
                devices.close().await;
            }
            if let Some((client, _)) = self.account.take() {
                client.close().await;
            }
            if let Some(task) = self.logout.take() {
                let _ = task.await;
            }
        });
    }
}

impl DeviceCenter {
    fn logic(&mut self, window: &winit::window::Window) {
        self.wallpapers.poll(&self.ctx);
        self.updates.poll();
        self.process_events(window);
    }

    fn process_events(&mut self, window: &winit::window::Window) {
        let focused = window.has_focus() && window.is_minimized() != Some(true);
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Account(generation, _)
                | Event::LoginProgress(generation, _)
                | Event::Devices(generation, _)
                | Event::RefreshDevices(generation)
                | Event::Notices(generation, _)
                | Event::OpenNotification(generation, _)
                | Event::SignedOut(generation, _)
                | Event::Center(generation, _) if generation != self.generation => continue,
                Event::Account(_, result) => {
                    self.busy = false;
                    self.login_status = None;
                    self.finish_account_check(&result);
                    let pending = self.pending_join.take();
                    match result {
                        Ok(client) => {
                            if let Some(client) = client {
                                self.start_account(client);
                            }
                            if let Some((request, options)) = pending {
                                self.open_join_media(request, options);
                            }
                        }
                        Err(error) => self.show_error(error),
                    }
                }
                Event::ServerChecked(config, check) => self.server_checked(config, check),
                Event::LoginProgress(_, stage) => {
                    use account_login::LoginProgress::*;
                    self.login_status = Some(match stage {
                        ValidatingSavedSession => t().app.restoring_sign_in,
                        RegisteringDevice => t().app.registering_device,
                        DeviceRegistered => t().app.device_registered,
                        SubmittingCredentials => t().app.signing_in,
                    });
                }
                Event::Devices(_, update) => self.update_devices(update),
                Event::RefreshDevices(_) => self.device_command(Command::Refresh),
                Event::SignedOut(_, error) => {
                    self.logout = None;
                    self.login_status = None;
                    self.busy = false;
                    self.error = error;
                }
                Event::Center(_, result) => self.finish_center(result),
                Event::Notices(_, result) => self.finish_notices(result, focused),
                Event::OpenNotification(_, target) => {
                    if self.account.as_ref().is_some_and(|(client, _)| client.is_active()) {
                        self.open_notification(target);
                        window.set_minimized(false);
                        window.focus_window();
                        window.request_redraw();
                    }
                }
            }
        }
        self.poll_chat_notices(focused);
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        if self.login_open {
            self.login_page(ui);
        } else {
            self.devices_page(ui);
        }
        self.show_center_tools(ui.ctx());
        self.viewers.show(
            ui.ctx(),
            &self.runtime,
            self.account.as_ref(),
            &self.sender,
            self.generation,
            self.media,
            self.center.refreshing,
        );
        crate::ui::controls::show_notices(ui.ctx());
    }
}
