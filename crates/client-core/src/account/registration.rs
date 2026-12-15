//! A profile's registration belongs to the device, independently of its login.
//! The runtime serializes commands while an attempt is in flight. A reply
//! commits against the latest local settings, then resubmits if they changed.

use crate::account::DeviceProfile;
use crate::account::api::{ApiFailure, DeviceInitRequest, DevicePolicy, ErrorCode, ServerApi};
use crate::account::auth::NativeIdentity;
use crate::account::server::ServerConfig;
use anyhow::{Result, bail, ensure};
use std::time::Duration;
use tokio::sync::watch;

pub trait IdentityStore {
    fn load_or_create(&self) -> Result<NativeIdentity>;
    /// Compare and replace under the same lock as writes from other processes.
    fn replace_if_matches(&self, expected: &NativeIdentity, next: &NativeIdentity) -> Result<bool>;
}

pub struct Registration<S> {
    identity: NativeIdentity,
    published: watch::Sender<NativeIdentity>,
    identities: S,
    initialized: bool,
    date: Option<chrono::NaiveDate>,
    errors: u8,
    startup_retries: u32,
}

pub struct Request {
    api: ServerApi,
    identity: NativeIdentity,
    server_key: String,
}

pub struct Reply {
    device_id: String,
    sent: NativeIdentity,
    server_key: String,
}

impl Request {
    pub async fn send(
        self,
        profile: DeviceProfile,
        supports_host: bool,
        report: impl FnOnce(&DeviceInitRequest),
    ) -> Result<Reply> {
        let body = self.identity.device_init_request(profile, supports_host)?;
        report(&body);
        let response = self.api.init_device(body).await?;
        Ok(Reply {
            device_id: response.device_id,
            sent: self.identity,
            server_key: self.server_key,
        })
    }
}

impl<S: IdentityStore> Registration<S> {
    pub fn open(identities: S) -> Result<(Self, watch::Receiver<NativeIdentity>)> {
        let identity = identities.load_or_create()?;
        let (published, receiver) = watch::channel(identity.clone());
        let registration = Self {
            identity,
            published,
            identities,
            initialized: false,
            date: None,
            errors: 0,
            startup_retries: 0,
        };
        Ok((registration, receiver))
    }

    /// This counter belongs to the device session. Successful registration
    /// does not reset it.
    pub fn startup_retry_delay(&mut self) -> Duration {
        let seconds = if self.startup_retries < 60 { 3 } else { 30 };
        self.startup_retries = self.startup_retries.saturating_add(1);
        Duration::from_secs(seconds)
    }

    /// The owning process has already committed this identity.
    pub fn publish(&mut self, identity: NativeIdentity) {
        self.published.send_replace(identity.clone());
        self.identity = identity;
    }

    pub fn reload(&mut self) -> Result<()> {
        let identity = self.identities.load_or_create()?;
        if identity != self.identity {
            self.publish(identity);
            self.initialized = false;
        }
        Ok(())
    }

    fn commit(&mut self, next: NativeIdentity) -> Result<()> {
        if !self.identities.replace_if_matches(&self.identity, &next)? {
            bail!(
                "device identity changed in another process; this initializer is no longer its owner"
            );
        }
        self.publish(next);
        Ok(())
    }

    pub fn set_policy(&mut self, value: DevicePolicy) -> Result<()> {
        self.reload()?;
        if self.identity.policy() == value {
            return Ok(());
        }
        let mut next = self.identity.clone();
        next.set_policy(value);
        self.commit(next)
    }

    pub fn set_name(&mut self, expected_id: &str, value: String) -> Result<()> {
        self.reload()?;
        if self.identity.client_identity()?.device_id != expected_id {
            bail!("{}", crate::i18n::t().session.error_local_identity_changed);
        }
        let mut next = self.identity.clone();
        next.set_device_name(value);
        self.commit(next)
    }

    /// Checked once per new command, never for immediate retries.
    pub fn cached_identity(&mut self, force: bool) -> Option<NativeIdentity> {
        if !force && self.initialized && self.date == Some(chrono::Local::now().date_naive()) {
            return Some(self.identity.clone());
        }
        self.errors = 0;
        None
    }

    pub fn request(
        &mut self,
        load_server: impl FnOnce() -> Result<ServerConfig>,
    ) -> Result<Request> {
        self.date = Some(chrono::Local::now().date_naive());
        let server = load_server()?;
        // Changing servers keeps the installation ID but registers a new device.
        if !self.identity.server().is_empty() && !self.identity.registered_for(&server.key()) {
            let mut next = self.identity.clone();
            next.clear_registration();
            self.commit(next)?;
            self.initialized = false;
        }
        // Registration proves possession of the key without an account token.
        let api = ServerApi::for_identity(&server, self.identity.client_identity()?)?;
        tracing::debug!(
            attempt = self.errors + 1,
            "device initialization request submitted"
        );
        Ok(Request {
            api,
            identity: self.identity.clone(),
            server_key: server.key(),
        })
    }

    /// Report each attempt, including those that require an immediate retry
    /// (`Ok(None)`). Only a committed registration completes the command.
    pub fn received(
        &mut self,
        response: Result<Reply>,
        report: impl FnOnce(Result<&str, &anyhow::Error>),
    ) -> Result<Option<NativeIdentity>> {
        match response {
            Ok(reply) => {
                let result = self.accept(&reply);
                report(result.as_ref().map(|_| reply.device_id.as_str()));
                result?;
                Ok(self
                    .identity
                    .same_registration_settings(&reply.sent)
                    .then(|| self.identity.clone()))
            }
            Err(error) => {
                report(Err(&error));
                self.retry(error)?;
                Ok(None)
            }
        }
    }

    fn accept(&mut self, reply: &Reply) -> Result<()> {
        let mut next = self.identity.clone();
        let current = next.client_identity()?;
        ensure!(
            current.client_id == reply.sent.client_identity()?.client_id,
            "{}",
            crate::i18n::t().session.error_registration_identity_changed
        );
        if !current.device_id.is_empty() && current.device_id != reply.device_id {
            tracing::warn!("server assigned a new device ID to this device key");
        }
        next.complete_registration(&reply.server_key, reply.device_id.clone())?;
        self.commit(next)?;
        self.initialized = true;
        self.errors = 0;
        Ok(())
    }

    fn retry(&mut self, error: anyhow::Error) -> Result<()> {
        let error = match error.downcast::<ApiFailure>() {
            Ok(error) => error,
            Err(error) => {
                self.initialized = false;
                return Err(error);
            }
        };
        let code = error.code;
        tracing::warn!(code = %code, attempt = self.errors + 1, %error, "device initialization failed");
        if code == ErrorCode::DeviceUnauthorized && self.errors == 0 {
            // Re-register this installation once with the same key.
            let mut next = self.identity.clone();
            next.clear_registration();
            if let Err(error) = self.commit(next) {
                self.initialized = false;
                return Err(error);
            }
        } else if !matches!(
            code,
            ErrorCode::Network | ErrorCode::Internal | ErrorCode::Unavailable
        ) || self.errors >= 2
        {
            self.initialized = false;
            self.errors = 0;
            return Err(error.into());
        }
        self.errors += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    impl IdentityStore for RefCell<NativeIdentity> {
        fn load_or_create(&self) -> Result<NativeIdentity> {
            Ok(self.borrow().clone())
        }

        fn replace_if_matches(
            &self,
            expected: &NativeIdentity,
            next: &NativeIdentity,
        ) -> Result<bool> {
            let mut current = self.borrow_mut();
            if *current != *expected {
                return Ok(false);
            }
            *current = next.clone();
            Ok(true)
        }
    }

    #[test]
    fn a_rename_during_registration_is_published_before_completion() -> Result<()> {
        let sent = NativeIdentity::generate()?;
        let (mut registration, current) = Registration::open(RefCell::new(sent.clone()))?;
        let reply = |sent| Reply {
            sent,
            server_key: "https://example.test".into(),
            device_id: "abcdefghijklmnop".into(),
        };

        registration.set_name("", "Office".into())?;
        let done = registration.received(Ok(reply(sent)), |result| {
            assert_eq!(result.unwrap(), "abcdefghijklmnop");
        })?;
        assert!(done.is_none());
        let updated = current.borrow().clone();
        assert_eq!(updated.device_name(), Some("Office"));
        assert!(updated.registered_for("https://example.test"));
        let done = registration.received(Ok(reply(updated.clone())), |result| {
            result.unwrap();
        })?;
        assert_eq!(done, Some(updated));
        Ok(())
    }

    #[test]
    fn registration_retries_keep_the_key_and_stop_after_repeated_failures() -> Result<()> {
        let mut identity = NativeIdentity::generate()?;
        identity.complete_registration("https://example.test", "abcdefghijklmnop")?;
        let key = identity.client_identity()?.public_key();
        let (mut registration, current) = Registration::open(RefCell::new(identity))?;
        let failed = |code| Err(ApiFailure::new(code, "registration failed").into());

        let retry = registration.received(failed(ErrorCode::DeviceUnauthorized), |r| {
            assert!(r.is_err());
        })?;
        assert!(retry.is_none());
        assert!(current.borrow().client_identity()?.device_id.is_empty());
        assert_eq!(current.borrow().client_identity()?.public_key(), key);
        let rejected = registration
            .received(failed(ErrorCode::DeviceUnauthorized), |_| {})
            .unwrap_err();
        assert_eq!(
            rejected.downcast_ref::<ApiFailure>().unwrap().code,
            ErrorCode::DeviceUnauthorized,
        );

        for _ in 0..2 {
            assert!(
                registration
                    .received(failed(ErrorCode::Network), |_| {})?
                    .is_none()
            );
        }
        let exhausted = registration
            .received(failed(ErrorCode::Network), |_| {})
            .unwrap_err();
        assert_eq!(
            exhausted.downcast_ref::<ApiFailure>().unwrap().code,
            ErrorCode::Network
        );
        Ok(())
    }
}
