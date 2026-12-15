//! Account login against the configured Farwing Server.
//!
//! Accounts are created by the server administrator. A login registers (or
//! refreshes) this installation as a device on the server, then exchanges the
//! username and password for an account token bound to that device.

use anyhow::{Context, Error, Result, bail};

use crate::account::api::{ApiFailure, ErrorCode, ServerApi};
use crate::account::auth::{LoginSession, SessionStore};
use crate::account::client::AccountDevice;
use crate::account::server::ServerConfig;
use crate::account::session_restore::{self, RestoreTrigger};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoginOutcome {
    Restored,
    New,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LoginProgress {
    ValidatingSavedSession,
    RegisteringDevice,
    DeviceRegistered,
    SubmittingCredentials,
}

/// Username and password for one login attempt. Never logged or persisted.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    password: String,
}

impl Credentials {
    pub fn new(username: &str, password: String) -> Result<Self> {
        let username = username.trim();
        if username.is_empty() || username.chars().any(char::is_control) || username.len() > 128 {
            bail!("{}", crate::i18n::t().session.username_invalid);
        }
        if password.is_empty() || password.len() > 1024 {
            bail!("{}", crate::i18n::t().session.password_required);
        }
        Ok(Self {
            username: username.to_owned(),
            password,
        })
    }
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"***")
            .finish()
    }
}

/// A network result that only the current login owner may commit.
pub struct PreparedLogin<S> {
    pending: Option<PendingLogin<S>>,
}

struct PendingLogin<S> {
    store: S,
    session: LoginSession,
    expected: Option<LoginSession>,
    permit: tokio::sync::OwnedMutexGuard<bool>,
}

/// Only credential exchange/commit is serialized, so two near-simultaneous
/// logins cannot replace one another.
#[derive(Clone, Default)]
pub struct LoginCommitGate(std::sync::Arc<tokio::sync::Mutex<bool>>);

impl LoginCommitGate {
    async fn enter(&self) -> Result<tokio::sync::OwnedMutexGuard<bool>> {
        let permit = self.0.clone().lock_owned().await;
        if *permit {
            bail!("{}", crate::i18n::t().session.login_already_done);
        }
        Ok(permit)
    }
}

impl<S: SessionStore> PreparedLogin<S> {
    pub fn commit(self) -> Result<LoginOutcome> {
        let Some(mut pending) = self.pending else {
            return Ok(LoginOutcome::Restored);
        };
        if !pending
            .store
            .save_if_matches(pending.expected.as_ref(), &pending.session)?
        {
            bail!("{}", crate::i18n::t().session.login_changed_elsewhere);
        }
        *pending.permit = true;
        Ok(LoginOutcome::New)
    }
}

pub async fn prepare_login_with_gate<D: AccountDevice, F>(
    server: &ServerConfig,
    device: &D,
    gate: LoginCommitGate,
    credentials: Credentials,
    mut report: F,
) -> Result<PreparedLogin<D::Store>>
where
    F: FnMut(LoginProgress),
{
    let session_store = device.sessions()?;
    report(LoginProgress::RegisteringDevice);
    let identity = device.ensure(true).await?;
    let mut api = ServerApi::for_identity(server, identity.client_identity()?)?;
    report(LoginProgress::DeviceRegistered);

    if let Some(session) = session_store.load()?
        && session.server() == server.key()
        && session.username() == credentials.username
    {
        report(LoginProgress::ValidatingSavedSession);
        let mut saved = api.clone();
        saved.set_access_token(Some(session.token()))?;
        match session_restore::restore_user(&saved, RestoreTrigger::ExplicitLogin).await {
            Ok(_) => return Ok(PreparedLogin { pending: None }),
            Err(failure) if failure.invalid_saved_credentials() => {
                session_store.clear_if_matches(&session)?;
            }
            Err(error) => {
                return Err(Error::new(error))
                    .context(crate::i18n::t().session.saved_login_unverified);
            }
        }
    }

    let permit = gate.enter().await?;
    // Registration may have rotated after a server-side device removal.
    api.set_identity(device.ensure(false).await?.client_identity()?);
    let expected = session_store.load()?;
    report(LoginProgress::SubmittingCredentials);
    let login = api
        .login(&credentials.username, &credentials.password)
        .await
        .map_err(login_error)?;
    let session = LoginSession::new(
        server.key(),
        login.access_token,
        login.user_id,
        if login.username.is_empty() {
            credentials.username.clone()
        } else {
            login.username
        },
        login.nickname,
    )?;
    Ok(PreparedLogin {
        pending: Some(PendingLogin {
            store: session_store,
            session,
            expected,
            permit,
        }),
    })
}

fn login_error(error: Error) -> Error {
    match error
        .downcast_ref::<ApiFailure>()
        .map(|failure| failure.code)
    {
        Some(ErrorCode::Unauthorized) => {
            anyhow::anyhow!("{}", crate::i18n::t().session.login_invalid)
        }
        Some(ErrorCode::RateLimited) => {
            anyhow::anyhow!("{}", crate::i18n::t().session.login_too_frequent)
        }
        Some(ErrorCode::Network) => error.context(crate::i18n::t().session.cannot_reach_server),
        _ => error,
    }
}

/// User-facing message for a failed login (no credentials echoed).
pub fn error_message(error: &Error) -> String {
    if let Some(failure) = error.downcast_ref::<ApiFailure>() {
        return format!("{failure}");
    }
    let text = format!("{error:#}");
    text.chars().filter(|c| !c.is_control()).take(240).collect()
}
