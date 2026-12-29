//! Login page state: the Farwing Server address, its certificate trust and the
//! account credentials.
use crate::account::server::ProfileServer as _;
use super::*;
use crate::account::compat::{CheckError, ServerCheck};
use crate::account::server::{CertificateProbe, ServerConfig};
use crate::i18n::t;
use std::sync::mpsc::{Receiver, TryRecvError};

/// The two steps of signing in: the server first, then the account. The
/// server step stands alone because the program also works without an
/// account (LAN and direct connections, guest assistance).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum LoginStep {
    #[default]
    Server,
    Account,
}

/// How an account login was made (the password form is the only one).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum LoginMethod {
    #[default]
    Password,
}

/// Fingerprints compare by their hex digits only.
fn same_fingerprint(a: &str, b: &str) -> bool {
    let digits = |s: &str| {
        s.chars()
            .filter(char::is_ascii_hexdigit)
            .map(|c| c.to_ascii_uppercase())
            .collect::<String>()
    };
    let a = digits(a);
    !a.is_empty() && a == digits(b)
}

pub(super) struct LoginForm {
    pub step: LoginStep,
    /// The server being saved; the account step follows.
    pub saving_server: bool,
    /// Continue to the account step once the certificate check finishes.
    pub advance: bool,
    /// Attempt counter of the current submission.
    pub generation: u64,
    pub submitting: bool,
    pub status: String,
    pub error: Option<String>,
    pub server: String,
    /// SHA-256 certificate fingerprint the user chose to trust (optional).
    pub pin: String,
    pub username: String,
    pub password: String,
    pub probe: Option<std::result::Result<CertificateProbe, String>>,
    probe_rx: Option<Receiver<std::result::Result<CertificateProbe, String>>>,
    /// What the chosen server does not offer, said on the account step.
    pub server_warning: Option<String>,
    /// The newer client (version, link) of a server this one is too old for.
    pub newer_client: Option<(String, String)>,
    check_rx: Option<Receiver<ServerChecked>>,
}

/// A server and what it answered when asked what it speaks.
type ServerChecked = (ServerConfig, std::result::Result<ServerCheck, CheckError>);

impl Default for LoginForm {
    fn default() -> Self {
        let saved = ServerConfig::load().ok().flatten();
        Self {
            step: if saved.is_some() {
                LoginStep::Account
            } else {
                LoginStep::Server
            },
            saving_server: false,
            advance: false,
            generation: 0,
            submitting: false,
            status: String::new(),
            error: None,
            server: saved
                .as_ref()
                .map(|server| server.origin().to_owned())
                .unwrap_or_default(),
            pin: saved
                .as_ref()
                .and_then(ServerConfig::pinned_fingerprint)
                .unwrap_or_default(),
            username: String::new(),
            password: String::new(),
            probe: None,
            probe_rx: None,
            server_warning: None,
            newer_client: None,
            check_rx: None,
        }
    }
}

impl LoginForm {
    pub fn probing(&self) -> bool {
        self.probe_rx.is_some()
    }

    pub fn server_config(&self) -> Result<ServerConfig> {
        ServerConfig::new(&self.server, Some(self.pin.as_str()), None)
    }

    pub fn can_submit(&self) -> bool {
        !self.submitting
            && self.server_config().is_ok()
            && crate::account::login::Credentials::new(&self.username, self.password.clone())
                .is_ok()
    }

    /// Inspect the server certificate in the background.
    pub fn start_probe(&mut self, ctx: &egui::Context) {
        if self.probing() {
            return;
        }
        let address = self.server.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let started = std::thread::Builder::new()
            .name("server-probe".into())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|runtime| {
                        runtime.block_on(crate::account::server::probe_certificate(&address))
                    })
                    .map_err(|error| format!("{error:#}"));
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        match started {
            Ok(_) => {
                self.probe = None;
                self.probe_rx = Some(rx);
            }
            Err(error) => {
                self.probe = Some(Err((t().app.cant_check_server)(&error.to_string())))
            }
        }
    }

    /// The checked certificate is trusted: by Windows, or by the typed
    /// fingerprint.
    pub fn certificate_trusted(&self) -> bool {
        matches!(&self.probe, Some(Ok(probe))
            if probe.trusted_by_system || same_fingerprint(&self.pin, &probe.sha256))
    }

    /// The server this form was saved with, if any.
    pub fn saved_origin() -> Option<String> {
        ServerConfig::load()
            .ok()
            .flatten()
            .map(|server| server.origin().to_owned())
    }

    pub fn poll_probe(&mut self) {
        let Some(rx) = &self.probe_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.probe = Some(result);
                self.probe_rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.probe = Some(Err(t().app.server_check_incomplete.into()));
                self.probe_rx = None;
            }
        }
    }

    /// Ask the server, in the background, what it speaks and offers.
    fn start_check(&mut self, server: ServerConfig, ctx: &egui::Context) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let started = std::thread::Builder::new()
            .name("server-check".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let check = runtime.block_on(crate::account::compat::check(&server));
                let _ = tx.send((server, check));
                ctx.request_repaint();
            });
        self.check_rx = started.is_ok().then_some(rx);
        started.is_ok()
    }

    /// The answer of the server being saved, once.
    pub fn poll_check(&mut self) -> Option<ServerChecked> {
        match self.check_rx.as_ref()?.try_recv() {
            Ok(checked) => {
                self.check_rx = None;
                Some(checked)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.check_rx = None;
                self.saving_server = false;
                self.error = Some(t().app.server_check_incomplete.into());
                None
            }
        }
    }

    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.submitting = false;
        self.status.clear();
        self.error = None;
    }

    pub fn clear_private(&mut self) {
        self.cancel();
        self.password.clear();
    }
}

impl DeviceCenterApp {
    pub(super) fn submit_login(&mut self) {
        if self.login_form.submitting
            || self.login_restoring
            || self.logout_pending
            || self.has_viewers()
            || self.mutation_pending
        {
            return;
        }
        let server = match self.login_form.server_config() {
            Ok(server) => server,
            Err(error) => {
                self.login_form.error = Some(format!("{error:#}"));
                self.login_form.status = format!("{error:#}");
                return;
            }
        };
        let credentials = match crate::account::login::Credentials::new(
            &self.login_form.username,
            std::mem::take(&mut self.login_form.password),
        ) {
            Ok(credentials) => credentials,
            Err(error) => {
                self.login_form.error = Some(format!("{error:#}"));
                self.login_form.status = format!("{error:#}");
                return;
            }
        };
        self.clear_catalog();
        self.devices = None;
        self.selected_device_id = None;
        self.login_form.generation = self.login_form.generation.wrapping_add(1);
        self.login_form.submitting = true;
        self.login_form.error = None;
        self.login_form.status = t().app.signing_in.into();
        self.login_error = None;
        self.login_status = t().app.signing_in.into();
        self.sync_login_running();
        if self
            .worker
            .commands
            .send(GuiCommand::Login {
                generation: self.login_generation,
                attempt: self.login_form.generation,
                server,
                credentials,
            })
            .is_err()
        {
            self.login_form.submitting = false;
            self.sync_login_running();
            self.login_form.status = (t().app.sign_in_failed)(t().app.sign_in_send_failed);
            self.login_form.error = Some(t().app.sign_in_send_failed.into());
        }
    }

    /// Take the server of the first step: it is asked what it speaks, and
    /// saved when this build can use it.
    pub(super) fn use_server(&mut self, ctx: &egui::Context) {
        let form = &mut self.login_form;
        form.advance = false;
        let server = match form.server_config() {
            Ok(server) => server,
            Err(error) => {
                form.error = Some(format!("{error:#}"));
                form.status = format!("{error:#}");
                return;
            }
        };
        form.error = None;
        form.server_warning = None;
        form.newer_client = None;
        form.saving_server = form.start_check(server, ctx);
        if !form.saving_server {
            form.error = Some(t().app.server_check_incomplete.into());
        }
    }

    /// The server answered, or did not. One this build cannot use is not
    /// saved; one that did not answer is, as before, with that said. Saving
    /// closes a guest presence on the previous server; the account step
    /// follows.
    pub(super) fn server_checked(&mut self, (server, check): ServerChecked) {
        let form = &mut self.login_form;
        match crate::account::compat::admit(&check) {
            Ok(warning) => form.server_warning = warning,
            Err(refusal) => {
                form.saving_server = false;
                form.error = Some(refusal);
                // A version, and only an absolute HTTPS link may be opened.
                form.newer_client = check.ok().and_then(|check| check.newer_client).and_then(|release| {
                    let version = release.version.strip_prefix('v').unwrap_or(&release.version);
                    let version = semver::Version::parse(version).ok()?;
                    let url = url::Url::parse(&release.url).ok()?;
                    (url.scheme() == "https").then(|| (version.to_string(), url.into()))
                });
                return;
            }
        }
        if self
            .worker
            .commands
            .send(GuiCommand::UseServer { server })
            .is_err()
        {
            self.login_form.saving_server = false;
            self.login_form.error = Some(t().app.save_server_failed.into());
        }
    }

    pub(super) fn finish_server(&mut self, result: std::result::Result<(), String>) {
        self.login_form.saving_server = false;
        match result {
            Ok(()) => {
                self.login_form.step = LoginStep::Account;
                self.login_form.error = None;
                self.login_form.status.clear();
            }
            Err(error) => {
                self.login_form.status = (t().app.save_server_failed_with)(&error);
                self.login_form.error = Some(error);
            }
        }
    }

    pub(super) fn cancel_password_login(&mut self) {
        self.login_form.cancel();
        self.sync_login_running();
        let _ = self
            .worker
            .commands
            .send(GuiCommand::CancelAttempt(self.login_generation));
    }
}
