use crate::account::{
    compat::{self, CheckError, ServerCheck},
    login::Credentials,
    server::{ProfileServer as _, ServerConfig},
};
use crate::i18n::t;
use crate::ui::{controls, login, theme};
use anyhow::Result;
use egui::{Align, Layout, RichText};

impl super::DeviceCenter {
    pub(super) fn open_login(&mut self) {
        self.error = None;
        match ServerConfig::load() {
            Ok(Some(config)) => {
                self.sign_in.server = config.origin().to_owned();
                self.sign_in.fingerprint = config.pinned_fingerprint().unwrap_or_default();
                self.sign_in.step = Step::Account;
            }
            Ok(None) => self.sign_in.edit_server(),
            Err(error) => {
                self.sign_in.edit_server();
                self.show_error(error);
            }
        }
        self.login_open = true;
    }

    pub(super) fn login_page(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("linux-login-navigation")
            .resizable(false)
            .frame(egui::Frame::new().inner_margin(egui::Margin::same(12)))
            .show(ui, |ui| {
                if ui
                    .add_enabled(!self.busy, controls::secondary(t().common.cancel))
                    .clicked()
                {
                    self.login_open = false;
                    self.sign_in.password.clear();
                    self.error = None;
                }
            });
        if !self.login_open {
            return;
        }
        match self.sign_in.show(ui, self.login_status, &mut self.error) {
            Some(Ok(Action::Check(config))) => {
                self.busy = true;
                self.error = None;
                self.login_status = Some(t().session.progress_connecting_server);
                let sender = self.sender.clone();
                let ctx = self.ctx.clone();
                self.runtime.spawn(async move {
                    let check = compat::check(&config).await;
                    let _ = sender.send(super::Event::ServerChecked(config, check));
                    ctx.request_repaint();
                });
            }
            Some(Ok(Action::Login(credentials))) => self.account(Some(credentials)),
            Some(Err(error)) => self.show_error(error),
            None => {}
        }
    }

    pub(super) fn server_checked(&mut self, config: ServerConfig, check: Result<ServerCheck, CheckError>) {
        self.busy = false;
        self.login_status = None;
        match compat::admit(&check) {
            Ok(warning) => {
                if let Err(error) = config.save() {
                    self.show_error(error);
                    return;
                }
                self.updates.recheck_source(&self.ctx);
                self.sign_in.server = config.origin().to_owned();
                self.sign_in.warning = warning;
                self.sign_in.step = Step::Account;
            }
            Err(problem) => {
                self.error = Some(problem);
                self.sign_in.newer_client = check.ok().and_then(|check| check.newer_client)
                    .and_then(|release| {
                        let version = release.version.strip_prefix('v').unwrap_or(&release.version);
                        let version = version.parse::<semver::Version>().ok()?;
                        let url = url::Url::parse(&release.url).ok()?;
                        (url.scheme() == "https").then(|| (version, url))
                    });
            }
        }
    }
}

enum Action {
    Check(ServerConfig),
    Login(Credentials),
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Server,
    Account,
}

pub(super) struct LoginScreen {
    step: Step,
    server: String,
    fingerprint: String,
    username: String,
    password: String,
    warning: Option<String>,
    newer_client: Option<(semver::Version, url::Url)>,
}

impl LoginScreen {
    pub(super) fn new(server: String, fingerprint: String) -> Self {
        Self {
            step: if server.is_empty() {
                Step::Server
            } else {
                Step::Account
            },
            server,
            fingerprint,
            username: String::new(),
            password: String::new(),
            warning: None,
            newer_client: None,
        }
    }

    pub(super) fn server(&self) -> &str {
        &self.server
    }

    pub(super) fn edit_server(&mut self) {
        self.step = Step::Server;
        self.password.clear();
        self.warning = None;
        self.newer_client = None;
    }

    fn show(
        &mut self,
        root: &mut egui::Ui,
        progress: Option<&str>,
        error: &mut Option<String>,
    ) -> Option<Result<Action>> {
        let busy = progress.is_some();
        let step = self.step;
        let height = match step {
            Step::Server => 350.0,
            Step::Account => 390.0,
        };
        let mut attempt = None;
        login::card(root, height, |ui| {
            attempt = match self.step {
                Step::Server => self.server_step(ui, progress),
                Step::Account => self.account_step(ui, progress),
            };
            if self.step != step {
                *error = None;
            }
            if let Some(error) = error.as_deref().filter(|_| !busy) {
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(error).color(theme::AMBER)).wrap());
                if let Some((version, url)) = &self.newer_client {
                    ui.hyperlink_to(format!("{} v{version}", t().settings.download), url.as_str());
                }
            }
        });
        attempt
    }

    fn server_step(&mut self, ui: &mut egui::Ui, progress: Option<&str>) -> Option<Result<Action>> {
        let busy = progress.is_some();
        let text = t();
        let size = [ui.available_width(), theme::CONTROL_HEIGHT];
        step_title(ui, text.center.connect_server);
        let enter = ui
            .add_enabled_ui(!busy, |ui| {
                ui.label(RichText::new(text.center.server_address).color(theme::MUTED));
                let address = ui.add_sized(
                    size,
                    controls::singleline(&mut self.server, size[1])
                        .id_salt("server-address")
                        .hint_text(text.center.server_address_hint)
                        .char_limit(256),
                );
                ui.add_space(6.0);
                ui.label(RichText::new(text.center.fingerprint_optional).color(theme::MUTED));
                let fingerprint = ui.add_sized(
                    size,
                    controls::singleline(&mut self.fingerprint, size[1])
                        .id_salt("server-fingerprint")
                        .hint_text("SHA-256")
                        .char_limit(128),
                );
                if address.changed() || fingerprint.changed() {
                    self.password.clear();
                    self.newer_client = None;
                }
                address.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))
            })
            .inner;
        ui.add_space(10.0);
        let ready = !busy && !self.server.trim().is_empty();
        if (primary_action(ui, ready, progress.unwrap_or(text.common.next)) || enter) && ready {
            self.newer_client = None;
            return Some(ServerConfig::new(&self.server, Some(&self.fingerprint), None).map(Action::Check));
        }
        None
    }

    fn account_step(
        &mut self,
        ui: &mut egui::Ui,
        progress: Option<&str>,
    ) -> Option<Result<Action>> {
        let busy = progress.is_some();
        let text = t();
        let size = [ui.available_width(), theme::CONTROL_HEIGHT];
        step_title(ui, text.center.sign_in_title);
        let change = ui
            .allocate_ui_with_layout(
                egui::vec2(size[0], ui.spacing().interact_size.y),
                Layout::right_to_left(Align::Center),
                |ui| {
                    let change = ui
                        .add_enabled(
                            !busy && !ServerConfig::overridden(),
                            egui::Link::new(text.center.change),
                        )
                        .clicked();
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.label(RichText::new(text.center.server).color(theme::MUTED));
                        ui.add(
                            egui::Label::new(RichText::new(&self.server).color(theme::TEXT))
                                .truncate(),
                        )
                        .on_hover_text(&self.server);
                    });
                    change
                },
            )
            .inner;
        if let Some(warning) = &self.warning {
            ui.colored_label(theme::AMBER, warning);
        }
        ui.add_space(8.0);
        let enter = ui
            .add_enabled_ui(!busy, |ui| {
                ui.label(RichText::new(text.center.username).color(theme::MUTED));
                ui.add_sized(
                    size,
                    controls::singleline(&mut self.username, size[1])
                        .id_salt("account-username")
                        .char_limit(128),
                );
                ui.add_space(6.0);
                ui.label(RichText::new(text.center.password).color(theme::MUTED));
                let password = ui.add_sized(
                    size,
                    controls::singleline(&mut self.password, size[1])
                        .id_salt("account-password")
                        .password(true)
                        .char_limit(1024),
                );
                password.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))
            })
            .inner;
        ui.add_space(14.0);
        let ready = !busy && !self.username.trim().is_empty() && !self.password.is_empty();
        let submit = primary_action(ui, ready, progress.unwrap_or(text.common.sign_in));
        if change {
            self.edit_server();
            ui.ctx().request_repaint();
            None
        } else if ready && (submit || enter) {
            Some(Credentials::new(&self.username, std::mem::take(&mut self.password)).map(Action::Login))
        } else {
            None
        }
    }
}

fn step_title(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).size(theme::DIALOG_TITLE).strong());
    ui.add_space(12.0);
}

fn primary_action(ui: &mut egui::Ui, enabled: bool, label: &str) -> bool {
    let size = [ui.available_width(), theme::CONTROL_HEIGHT];
    ui.add_enabled_ui(enabled, |ui| {
        ui.add_sized(size, controls::centered_primary(label))
    })
    .inner
    .clicked()
}
