//! Entry points for server-assisted and direct connections from the Linux client.
use crate::account::{
    api::{DeviceInfo, device_id_text, parse_device_id},
    assist::{AssistRequest, is_short_number, normalize_connect_id},
    client::AuthenticatedClient,
    server::{ProfileServer as _, ServerConfig},
};
use crate::i18n::t;
use crate::media::ConnectionMediaOptions;
use crate::transport::direct::Target;
use anyhow::{Context, Result, ensure};
use farwing_client_core::session::controller::{
    direct::DirectRequest,
    progress::ConnectionProgressReporter,
    viewing::{Presentation, ViewerTarget, ViewingRequest, run_viewer_connection_owner},
};
use std::sync::Arc;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

#[path = "joins/ui.rs"]
mod ui;
pub(super) use ui::JoinUi;

pub(super) enum JoinAction {
    Account(DeviceInfo),
    Join(JoinRequest),
}

enum ConnectTarget {
    ShortNumber(String),
    DeviceId(String),
    Address(Target),
}

impl ConnectTarget {
    fn parse(text: &str) -> Result<Self> {
        ensure!(!text.trim().is_empty(), "{}", t().center.enter_target);
        if let Ok(number) = normalize_connect_id(text) {
            return Ok(Self::ShortNumber(number));
        }
        if let Some(id) = parse_device_id(text) {
            return Ok(Self::DeviceId(id));
        }
        Target::parse(text)
            .map(Self::Address)
            .map_err(|_| anyhow::anyhow!("{}", t().center.unrecognized_target))
    }
}

#[derive(Clone)]
pub(super) struct JoinRequest(Destination);

#[derive(Clone)]
enum Destination {
    Account { id: String, alias: String },
    Assist(AssistRequest, AssistAccount),
    Direct(DirectRequest),
}

#[derive(Clone)]
enum AssistAccount {
    /// The device center already owns a signed-in account.
    SignedIn,
    /// For the CLI: use the saved account if present, otherwise a guest token.
    SavedOrGuest,
    /// Never touch the saved login. Configure the first server only if provided.
    Guest(Option<ServerConfig>),
}

impl JoinRequest {
    pub(super) fn account(device: DeviceInfo) -> Self {
        Self(Destination::Account {
            id: device.device_id,
            alias: device.alias,
        })
    }

    pub(super) fn uses_saved_account(&self) -> bool {
        matches!(self.0, Destination::Assist(_, AssistAccount::SavedOrGuest))
    }

    pub(super) fn account_target(&self) -> Option<&str> {
        match &self.0 {
            Destination::Account { id, .. } => Some(id),
            _ => None,
        }
    }

    fn assist(
        target: &str,
        code: String,
        account: AssistAccount,
        publisher_id: Option<&str>,
    ) -> Result<Self> {
        let mut request = AssistRequest::new(target, code)?;
        request.expected_publisher_id = publisher_id.map(str::to_owned);
        Ok(Self(Destination::Assist(request, account)))
    }

    fn direct(
        address: &str,
        code: Option<String>,
        ask: bool,
        expected_id: Option<&str>,
        name: Option<&str>,
    ) -> Result<Self> {
        let mut request = DirectRequest::parse(address, code, ask)?;
        if let Some(expected_id) = expected_id {
            request = request.expecting(&device_id(expected_id)?);
        }
        if let Some(name) = name {
            request = request.named(name);
        }
        Ok(Self(Destination::Direct(request)))
    }

    pub(super) fn title(&self) -> String {
        match &self.0 {
            Destination::Account { alias, .. } => alias.clone(),
            Destination::Assist(request, _) if is_short_number(&request.target) => {
                (t().session.target_short_number)(&request.target)
            }
            Destination::Assist(request, _) => {
                (t().session.target_device)(&device_id_text(&request.target))
            }
            Destination::Direct(request) => request.title(),
        }
    }

    pub(super) async fn run(
        self,
        client: Option<Arc<AuthenticatedClient>>,
        options: ConnectionMediaOptions,
        output: impl Presentation<Client = AuthenticatedClient, Display = ()>,
        target: watch::Sender<Option<ViewerTarget>>,
        reporter: &mut ConnectionProgressReporter,
        cancel: &CancellationToken,
    ) -> Result<()> {
        ensure!(!cancel.is_cancelled(), "{}", t().viewer.cancel_connection);
        let alias = self.title();
        let (ready, display) = oneshot::channel();
        let _ = ready.send(());
        let mut request = ViewingRequest {
            output,
            display,
            client: None,
            owns_presence: false,
            monitor: watch::channel(None).0,
            target,
            target_id: None,
            direct: None,
            assist: None,
        };
        let mut guest = None;
        match self.0 {
            Destination::Direct(direct) => request.direct = Some(direct),
            Destination::Account { id, .. } => {
                request.target_id = Some(id);
                request.client = Some(client.context(t().session.account_session_ended)?);
            }
            Destination::Assist(assist, account) => {
                request.assist = Some(assist);
                match account {
                    AssistAccount::SignedIn => {
                        request.client = Some(client.context(t().session.account_session_ended)?);
                    }
                    AssistAccount::SavedOrGuest => {
                        request.client = client;
                        request.owns_presence = request.client.is_none();
                    }
                    AssistAccount::Guest(server) => {
                        if let Some(server) = server {
                            configure_guest_server(server, cancel).await?;
                        }
                        let client = Arc::new(AuthenticatedClient::guest_with_runtime()?);
                        request.client = Some(Arc::clone(&client));
                        guest = Some(client);
                    }
                }
            }
        }
        let result = run_viewer_connection_owner(alias, options, request, cancel, reporter).await;
        if let Some(client) = guest {
            client.close().await;
        }
        result
    }
}

async fn configure_guest_server(server: ServerConfig, cancel: &CancellationToken) -> Result<()> {
    // Guest registration must not replace an existing profile's trust settings.
    let mut configured = ServerConfig::load()?;
    if configured.is_none() {
        let check = cancel
            .run_until_cancelled(crate::account::compat::check(&server))
            .await
            .context(t().viewer.cancel_connection)?;
        if let Some(warning) = crate::account::compat::admit(&check).map_err(anyhow::Error::msg)? {
            tracing::warn!("{warning}");
        }
        // Another viewer may have saved its server during the check.
        configured = ServerConfig::load()?;
    }
    match configured {
        None => server.save(),
        Some(configured) if configured == server => Ok(()),
        Some(_) => anyhow::bail!("{}", t().center.change_server_title),
    }
}

fn device_id(text: &str) -> Result<String> {
    parse_device_id(text).ok_or_else(|| anyhow::anyhow!("{}", t().center.unrecognized_target))
}

#[derive(clap::Subcommand)]
pub(super) enum Command {
    /// Open a viewing window using a short number or device ID through the configured server.
    Assist {
        target: String,
        /// The host's access code; omit if trusted or the host only requires approval.
        #[arg(long)]
        code: Option<String>,
        /// Use a guest token, even if a login is saved.
        #[arg(long)]
        guest: bool,
    },
    /// Open a viewing window directly, without using a Farwing server.
    Connect {
        /// Hostname or IP address, optionally with port. Bracket IPv6 with a port.
        #[arg(long)]
        direct: String,
        /// The host's access code.
        #[arg(long, conflicts_with = "ask")]
        code: Option<String>,
        /// Ask the host user to confirm instead of using an access code.
        #[arg(long)]
        ask: bool,
        /// Connect only if the host proves it owns this device ID.
        #[arg(long)]
        device_id: Option<String>,
    },
}

impl Command {
    pub(super) fn into_request(self) -> Result<JoinRequest> {
        match self {
            Self::Assist {
                target,
                code,
                guest,
            } => {
                let account = if guest {
                    AssistAccount::Guest(None)
                } else {
                    AssistAccount::SavedOrGuest
                };
                JoinRequest::assist(&target, code.unwrap_or_default(), account, None)
            }
            Self::Connect {
                direct,
                code,
                ask,
                device_id,
            } => JoinRequest::direct(&direct, code, ask, device_id.as_deref(), None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }

    #[test]
    fn unified_target_prefers_server_identifiers_over_hostnames() {
        // Both unformatted identifiers would also parse as direct hostnames.
        assert!(matches!(
            ConnectTarget::parse("123456789").unwrap(),
            ConnectTarget::ShortNumber(number) if number == "123456789"
        ));
        assert!(matches!(
            ConnectTarget::parse("ABCD-EFGH-IJKL-MNOP").unwrap(),
            ConnectTarget::DeviceId(id) if id == "abcdefghijklmnop"
        ));
        assert!(matches!(
            ConnectTarget::parse("[::1]:9000").unwrap(),
            ConnectTarget::Address(address) if address.to_string() == "[::1]:9000"
        ));
        assert!(ConnectTarget::parse("https://example.org").is_err());
    }

    #[test]
    fn direct_cli_keeps_approval_and_the_pinned_target() {
        let cli = Cli::try_parse_from([
            "farwing",
            "connect",
            "--direct",
            "[::1]:9000",
            "--ask",
            "--device-id",
            "ABCD-EFGH-IJKL-MNOP",
        ])
        .unwrap();
        assert!(matches!(
            &cli.command,
            Command::Connect { ask: true, code: None, device_id: Some(id), .. }
                if device_id(id).unwrap() == "abcdefghijklmnop"
        ));
        let JoinRequest(Destination::Direct(request)) = cli.command.into_request().unwrap() else {
            panic!("direct connection was routed through the server");
        };
        assert_eq!(request.label(), "[::1]:9000");
        assert!(
            Cli::try_parse_from([
                "farwing",
                "connect",
                "--direct",
                "localhost",
                "--ask",
                "--code",
                "123456",
            ])
            .is_err()
        );
    }

    #[test]
    fn guest_cli_does_not_use_the_saved_account() {
        let cli = Cli::try_parse_from([
            "farwing",
            "assist",
            "123-456-789",
            "--guest",
            "--code",
            "123456",
        ])
        .unwrap();
        let JoinRequest(Destination::Assist(request, AssistAccount::Guest(None))) =
            cli.command.into_request().unwrap()
        else {
            panic!("explicit guest request required a saved account");
        };
        assert_eq!(request.target, "123456789");
        assert_eq!(request.connect_code, "123456");
    }
}
