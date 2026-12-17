//! Serialize registration commands for this profile. Native sampling and
//! forwarding to a resident owner stay in the application.
use anyhow::{Context, Result};
use farwing_client_core::account::registration::{Registration, Reply, Request};
use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::account::api::{ApiFailure, DevicePolicy};
use crate::account::auth::{CredentialStores, KeyringIdentityStore, NativeIdentity};
use crate::account::reporting;
use crate::account::server::{ProfileServer, ServerConfig};
#[cfg(all(windows, feature = "host"))]
use crate::platform::presence;

#[derive(Clone)]
pub(crate) struct DeviceHandle {
    pub(crate) stores: CredentialStores,
    commands: mpsc::UnboundedSender<Command>,
    identity: watch::Receiver<NativeIdentity>,
}

pub(crate) struct DeviceRuntime {
    handle: DeviceHandle,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

enum Command {
    Ensure { force: bool, result: Completion },
    StartupRetry(tokio::sync::oneshot::Sender<std::time::Duration>),
    Policy(DevicePolicy, tokio::sync::oneshot::Sender<Result<()>>),
    Name(String, String, tokio::sync::oneshot::Sender<Result<()>>),
}

type Completion = tokio::sync::oneshot::Sender<Result<NativeIdentity>>;

type Pending = FuturesUnordered<BoxFuture<'static, (Completion, Result<Reply>)>>;

struct Initializer {
    registration: Registration<KeyringIdentityStore>,
    waiters: Vec<Completion>,
    pending: Pending,
}

impl DeviceRuntime {
    pub(crate) fn start(stores: CredentialStores) -> Result<Self> {
        let (registration, receiver) = Registration::open(stores.identities()?)?;
        let (commands, incoming) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let state = Initializer {
            registration,
            waiters: Vec::new(),
            pending: Pending::new(),
        };
        let task = tokio::spawn(state.run(incoming, cancel.clone()));
        Ok(Self {
            handle: DeviceHandle {
                stores,
                commands,
                identity: receiver,
            },
            cancel,
            task: Some(task),
        })
    }

    pub(crate) fn handle(&self) -> DeviceHandle {
        self.handle.clone()
    }

    pub(crate) async fn close(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take()
            && let Err(error) = task.await
        {
            tracing::warn!(%error, "device initializer task failed");
        }
    }
}

impl Drop for DeviceRuntime {
    fn drop(&mut self) {
        self.cancel.cancel();
        // Error/cancellation exits may drop the owner before normal close.
        // No HTTP completion may outlive it and write a new identity afterward.
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl DeviceHandle {
    pub(crate) fn publishes_locally(&self) -> bool {
        #[cfg(all(windows, feature = "host"))]
        if presence::managed() {
            return false;
        }
        true
    }

    pub(crate) fn identity(&self) -> NativeIdentity {
        self.identity.borrow().clone()
    }

    pub(crate) async fn ensure(&self, force: bool) -> Result<NativeIdentity> {
        let (result, response) = tokio::sync::oneshot::channel();
        self.commands
            .send(Command::Ensure { force, result })
            .context("device initializer has stopped")?;
        response
            .await
            .context("device initializer stopped before completing the request")?
    }
    /// Save the policy that device registration reports.
    pub(crate) async fn set_policy(&self, value: DevicePolicy) -> Result<()> {
        let (result, response) = tokio::sync::oneshot::channel();
        self.commands
            .send(Command::Policy(value, result))
            .context("device initializer has stopped")?;
        response
            .await
            .context("device initializer stopped before saving local permission")?
    }

    pub(crate) async fn set_name(&self, expected_id: String, value: String) -> Result<()> {
        let (result, response) = tokio::sync::oneshot::channel();
        self.commands
            .send(Command::Name(expected_id, value, result))
            .context("device initializer has stopped")?;
        response
            .await
            .context("device initializer stopped before saving name")?
    }

    pub(crate) async fn startup_retry_delay(&self) -> Result<std::time::Duration> {
        let (result, response) = tokio::sync::oneshot::channel();
        self.commands
            .send(Command::StartupRetry(result))
            .context("device initializer has stopped")?;
        response
            .await
            .context("device initializer stopped before scheduling retry")
    }
}

impl Initializer {
    async fn run(
        mut self,
        mut incoming: mpsc::UnboundedReceiver<Command>,
        cancel: CancellationToken,
    ) {
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                command = incoming.recv() => match command {
                    None => break,
                    Some(Command::StartupRetry(reply)) => {
                        let _ = reply.send(self.registration.startup_retry_delay());
                    }
                    Some(Command::Policy(value, reply)) => {
                        #[cfg(all(windows, feature = "host"))]
                        if presence::managed() {
                            let result = presence::set_policy(value).await;
                            let _ = self.registration.reload();
                            let _ = reply.send(result);
                            continue;
                        }
                        let _ = reply.send(self.registration.set_policy(value));
                    }
                    Some(Command::Name(expected_id, value, reply)) => {
                        #[cfg(all(windows, feature = "host"))]
                        if presence::managed() {
                            let result = presence::set_device_name(expected_id, value).await;
                            let _ = self.registration.reload();
                            let _ = reply.send(result);
                            continue;
                        }
                        let _ = reply.send(self.registration.set_name(&expected_id, value));
                    }
                    Some(Command::Ensure { force, result }) => {
                        #[cfg(all(windows, feature = "host"))]
                        if presence::managed() {
                            let value = presence::initialize(force).await;
                            if let Ok(identity) = &value {
                                self.registration.publish(identity.clone());
                            }
                            self.finish(result, value);
                            continue;
                        }
                        if let Err(error) = self.registration.reload() {
                            self.finish(result, Err(error));
                        } else if !self.pending.is_empty() {
                            self.waiters.push(result);
                        } else if let Some(identity) = self.registration.cached_identity(force) {
                            self.finish(result, Ok(identity));
                        } else {
                            self.start_request(result);
                        }
                    }
                },
                Some((completion, result)) = self.pending.next(), if !self.pending.is_empty() => {
                    match self.registration.received(result, report_registration) {
                        Ok(Some(identity)) => self.finish(completion, Ok(identity)),
                        Ok(None) => self.start_request(completion),
                        Err(error) => self.finish(completion, Err(error)),
                    }
                }
            }
        }
        // The HTTP futures live in this owner, not detached retry tasks.
        self.pending.clear();
        tracing::debug!("device initializer HTTP requests and callbacks released");
    }

    fn start_request(&mut self, completion: Completion) {
        match self.registration.request(ServerConfig::require) {
            Ok(request) => self.pending.push(
                async move { (completion, register(request).await) }.boxed(),
            ),
            Err(error) => self.finish(completion, Err(error)),
        }
    }

    fn finish(&mut self, completion: Completion, result: Result<NativeIdentity>) {
        self.waiters.push(completion);
        for completion in self.waiters.drain(..) {
            let value = match &result {
                Ok(identity) => Ok(identity.clone()),
                Err(error) => Err(if let Some(api) = error.downcast_ref::<ApiFailure>() {
                    api.clone().into()
                } else {
                    anyhow::anyhow!("{error:#}")
                }),
            };
            let _ = completion.send(value);
        }
    }
}

async fn register(request: Request) -> Result<Reply> {
    reporting::update(|s| s.registration = "正在读取本机信息".into());
    let hardware = tokio::task::spawn_blocking(crate::platform::device_profile::Hardware::read).await??;
    request
        .send(hardware.profile(), crate::product::SUPPORTS_HOST, |body| {
            reporting::update(|s| {
                s.hardware = Some(hardware);
                s.reported_name = body.name.clone();
                s.client_id = body.installation_id.clone();
                s.reported_controllable = body.policy.control;
                s.registration = "正在上报设备信息".into();
            });
        })
        .await
}

fn report_registration(result: Result<&str, &anyhow::Error>) {
    reporting::update(|s| match result {
        Ok(device_id) => {
            s.device_id = device_id.to_owned();
            s.registration = "上报成功".into();
            s.registered_at = Some(chrono::Utc::now().timestamp());
        }
        Err(error) => s.registration = format!("上报失败：{error:#}"),
    });
}
