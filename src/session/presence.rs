//! Logged-in device presence and account push ownership, shared by GUI and CLI.
//! Network retry policy is independent of account/device revocation.
//!
//! A viewer uses the account's presence without running a local host.

#[cfg(feature = "host")]
mod hosting;
#[cfg(feature = "host")]
pub(crate) mod resident;
#[cfg(feature = "host")]
use super::host_client::HostClient;
use crate::account::api::RealtimeTicket;
use crate::account::client::AuthenticatedClient;
use crate::account::device_change::{ChangeKind, DeviceChange};
use crate::transport::signal::{
    SignalPushHandler, SignalRole, SignalSession, SocketState,
};
use anyhow::Result;
use farwing_protocol::realtime::types;
use std::{
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    time::Duration,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(crate) use farwing_client_core::session::presence::{
    PresenceEvent, PresenceState, note_device_push,
};
#[cfg(feature = "host")]
pub(super) use farwing_client_core::session::presence::refuse_incoming;
use farwing_client_core::session::presence::{Disconnect, PresenceRetry, run_account};

/// How long closing waits before the presence is stopped where it is.
const CLOSE_WAIT: Duration = Duration::from_secs(6);

pub(crate) struct ActivePresence {
    cancel: CancellationToken,
    pub(crate) task: JoinHandle<Result<()>>,
    pub(crate) events: Receiver<PresenceEvent>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresenceMode {
    InProcess,
    #[cfg(feature = "host")]
    Resident,
}

impl PresenceMode {
    pub(crate) fn current() -> Self {
        #[cfg(feature = "host")]
        if crate::platform::presence::managed() {
            return Self::Resident;
        }
        Self::InProcess
    }
}

enum Owner {
    Account(Arc<AuthenticatedClient>),
    #[cfg(feature = "host")]
    Host(HostClient),
}

impl Owner {
    fn account(&self) -> Option<Arc<AuthenticatedClient>> {
        match self {
            Self::Account(account) => Some(Arc::clone(account)),
            #[cfg(feature = "host")]
            Self::Host(client) => client.account(),
        }
    }

    #[cfg(feature = "host")]
    fn host(&self) -> Option<&HostClient> {
        match self {
            Self::Account(_) => None,
            Self::Host(client) => Some(client),
        }
    }

    fn ended(&self) -> CancellationToken {
        match self {
            Self::Account(account) => account.ended(),
            #[cfg(feature = "host")]
            Self::Host(client) => client.ended(),
        }
    }

    async fn ticket(&self) -> Result<RealtimeTicket> {
        match self {
            Self::Account(account) => {
                account.request_waiting(|api| async move { api.presence_ticket().await }).await
            }
            #[cfg(feature = "host")]
            Self::Host(client) => client.presence_ticket().await,
        }
    }
}

impl ActivePresence {
    pub(crate) fn start_account(account: Arc<AuthenticatedClient>, mode: PresenceMode) -> Self {
        Self::start(Owner::Account(account), mode)
    }

    #[cfg(feature = "host")]
    pub(crate) fn start_host(client: HostClient, mode: PresenceMode) -> Self {
        Self::start(Owner::Host(client), mode)
    }

    fn start(client: Owner, mode: PresenceMode) -> Self {
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let (events, receiver) = mpsc::channel();
        let task = tokio::spawn(async move {
            let ended = client.ended();
            let run = async {
                match mode {
                    #[cfg(feature = "host")]
                    PresenceMode::Resident => {
                        resident::observe(&client, events.clone(), task_cancel.clone()).await
                    }
                    PresenceMode::InProcess => run_presence(&client, events.clone(), task_cancel.clone()).await,
                }
            };
            tokio::pin!(run);
            let result = tokio::select! {
                biased;
                _ = ended.cancelled() => None,
                result = &mut run => Some(result),
            };
            // The last request in the presence task can itself retire the login.
            if ended.is_cancelled() {
                task_cancel.cancel();
                let cleared = match &client {
                    Owner::Account(account) => account.clear_saved_generation(),
                    #[cfg(feature = "host")]
                    Owner::Host(host) => host.clear_saved_generation(),
                };
                if let Err(error) = cleared {
                    let _ = events.send(PresenceEvent::Warning(
                        (crate::i18n::t().session.warning_clear_credentials_failed)(&format!("{error:#}")),
                    ));
                }
                let _ = events.send(PresenceEvent::AccountEnded);
            }
            match result {
                Some(result) => result,
                None => run.await,
            }
        });
        Self {
            cancel,
            task,
            events: receiver,
        }
    }

    pub(crate) async fn close(mut self) {
        self.cancel.cancel();
        // Exit, pause and sign-out wait here. A handler still waiting on an
        // unreachable server must not keep them waiting for good.
        match tokio::time::timeout(CLOSE_WAIT, &mut self.task).await {
            Ok(Err(error)) => tracing::warn!(%error, "device presence task ended unexpectedly"),
            Ok(Ok(_)) => (),
            Err(_) => {
                tracing::warn!(
                    seconds = CLOSE_WAIT.as_secs(),
                    "device presence did not close in time; stopping it"
                );
                self.task.abort();
                let _ = (&mut self.task).await;
            }
        }
    }
}

async fn run_presence(
    owner: &Owner,
    events: Sender<PresenceEvent>,
    task_cancel: CancellationToken,
) -> Result<()> {
    let key = match owner {
        Owner::Account(account) => account.presence_key(),
        #[cfg(feature = "host")]
        Owner::Host(client) => client.presence_key(),
    };
    // Reservation lifetime (not mutex thread ownership) spans the whole room.
    // During installation the new background waits for the portable room's
    // normal close; two account owners must never kick each other off the server.
    let Some(_reservation) = crate::platform::presence::reserve(&key, &task_cancel).await? else {
        return Ok(());
    };
    #[cfg(feature = "host")]
    if let Some(client) = owner.host() {
        return hosting::run(owner, client, events, task_cancel).await;
    }
    if crate::transport::nat::settings::current().serverless {
        let _ = events.send(PresenceEvent::State(PresenceState::Offline));
        task_cancel.cancelled().await;
        return Ok(());
    }
    let online = Online {
        owner,
        direct: false,
        #[cfg(feature = "host")]
        host: None,
    };
    serve_presence(online, &events, &task_cancel).await
}

struct Online<'a> {
    owner: &'a Owner,
    direct: bool,
    #[cfg(feature = "host")]
    host: Option<&'a mut hosting::LocalHost>,
}

impl Online<'_> {
    /// Keep serving direct participants during ticket requests, connection and backoff.
    async fn while_connecting<F: std::future::Future>(&mut self, until: F) -> Result<F::Output> {
        #[cfg(feature = "host")]
        if let Some(host) = &mut self.host {
            return host.session.run(&mut host.local, until).await;
        }
        Ok(until.await)
    }

    async fn connected(
        &mut self,
        mut session: SignalSession,
        events: &Sender<PresenceEvent>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        #[cfg(feature = "host")]
        if let Some(host) = &mut self.host {
            session.attach_router(Arc::clone(&host.router));
            host.session.server_connected();
        }
        #[cfg(feature = "controller")]
        let _carrier = self.owner.account().and_then(|account| {
            session.carry_controller_sessions(&account.device_id(), account.user_id())
        });
        #[cfg(feature = "host")]
        if let Some(client) = self.owner.host() {
            if self.direct && client.account_user_id().is_some() {
                hosting::refresh_access(client);
            }
            client.host.wol.online(true);
        }
        let _ = events.send(PresenceEvent::State(PresenceState::Online));
        let watch = watch_connection(session.socket_state(), events, cancel, self.owner);
        let result = async {
            #[cfg(feature = "host")]
            if let Some(host) = &mut self.host {
                let result = host.session.run(&mut session, watch).await;
                if !cancel.is_cancelled() {
                    host.session.retain_direct(&mut host.local).await;
                }
                return result;
            }
            run_account(&mut session, watch).await
        }
        .await;
        tracing::debug!("device presence: closing the server connection");
        let closed = session.close().await;
        result.and(closed)
    }
}

async fn serve_presence(
    mut online: Online<'_>,
    events: &Sender<PresenceEvent>,
    task_cancel: &CancellationToken,
) -> Result<()> {
    let owner = online.owner;
    let mut policy = PresenceRetry::default();
    loop {
        if task_cancel.is_cancelled() {
            return Ok(());
        }
        #[cfg(feature = "host")]
        if let Some(client) = owner.host().filter(|client| client.is_guest()) {
            let mut desired = client.host.subscribe();
            while !client.host.requested() {
                tokio::select! { _ = task_cancel.cancelled() => return Ok(()), result = desired.changed() => { result?; } }
            }
        }
        let _ = events.send(PresenceEvent::State(policy.state()));
        let request = online.while_connecting(async {
            tokio::select! {
                _ = task_cancel.cancelled() => None,
                result = owner.ticket() => Some(result),
            }
        })
        .await?;
        let Some(request) = request else {
            return Ok(());
        };
        let room = match request {
            Ok(room) => {
                policy.room_response(&room);
                room
            }
            Err(error) => {
                let Some(delay) = policy.ticket_failed(&error, online.direct) else {
                    return Err(error);
                };
                let _ = events.send(PresenceEvent::Warning((crate::i18n::t().session.warning_presence_request_failed)(&format!("{error:#}"))));
                let cancelled = online.while_connecting(async {
                    tokio::select! { _ = task_cancel.cancelled() => true, _ = super::reconnect::wait(delay) => false }
                })
                .await?;
                if cancelled {
                    return Ok(());
                }
                continue;
            }
        };
        let room_cancel = task_cancel.child_token();
        let observer = push_handler(owner, events.clone(), room_cancel.clone());
        let session = online.while_connecting(
            SignalSession::connect_observed(room, SignalRole::Presence, &room_cancel, Some(observer)),
        )
        .await?;
        let result = match session {
            Ok(session) => online.connected(session, events, task_cancel).await,
            Err(error) => Err(error),
        };
        room_cancel.cancel();
        #[cfg(feature = "host")]
        if let Some(client) = owner.host() {
            client.host.wol.online(false);
        }
        if task_cancel.is_cancelled() {
            return Ok(());
        }
        let delay = match policy.disconnected(&result) {
            Disconnect::CheckAccount => {
                if let Some(account) = owner.account() {
                    let _ = account.account_info().await;
                }
                return Err(Disconnect::session_ended());
            }
            Disconnect::Stop => return result,
            Disconnect::Retry(delay) => delay,
        };
        if let Err(error) = result {
            let _ = events.send(PresenceEvent::Warning((crate::i18n::t().session.warning_presence_lost)(&format!("{error:#}"))));
        }
        let _ = events.send(PresenceEvent::State(PresenceState::Reconnecting));
        let cancelled = online.while_connecting(async {
            tokio::select! { _ = task_cancel.cancelled() => true, _ = super::reconnect::wait(delay) => false }
        })
        .await?;
        if cancelled {
            return Ok(());
        }
    }
}

fn push_handler(
    owner: &Owner,
    events: Sender<PresenceEvent>,
    cancel: CancellationToken,
) -> SignalPushHandler {
    let ended = owner.ended();
    #[cfg(feature = "host")]
    let host = owner.host().cloned();
    let account = owner.account();
    Arc::new(move |push| {
        if cancel.is_cancelled() || ended.is_cancelled() {
            return;
        }
        if crate::account::server_changed::push(push) {
            return;
        }
        #[cfg(feature = "host")]
        if let Some(client) = &host
            && account.is_some()
            && matches!(push.kind.as_str(), types::FRIEND_CHANGED | types::DEVICE_CHANGED)
        {
            hosting::refresh_access(client);
        }
        if matches!(push.kind.as_str(), types::NOTICE | types::FRIEND_CHANGED) {
            crate::account::notices::pushed();
            return;
        }
        #[cfg(feature = "host")]
        if let Some(client) = &host {
            if client.host.assistance.push(push) || client.is_guest() {
                return;
            }
            if push.kind == types::WOL_WAKE {
                if client.host.wol_permitted() {
                    client.host.wol.push(push, &cancel);
                }
                return;
            }
            if client.host.power.push(push) {
                return;
            }
        }
        let Some(account) = &account else { return };
        let change = match DeviceChange::parse(push) {
            Ok(Some(change)) => change,
            Ok(None) => return,
            Err(_) => {
                tracing::warn!("discarded malformed device push");
                return;
            }
        };
        if change.kind == ChangeKind::Removed && change.id == account.device_id() {
            // Credential I/O runs in the owner task, never on the socket worker.
            tracing::info!("current device was removed from the account; retiring account generation");
            account.retire();
        } else {
            note_device_push();
            let _ = events.send(PresenceEvent::DeviceChanged(change));
        }
    })
}

async fn watch_connection(
    mut state: tokio::sync::watch::Receiver<SocketState>,
    events: &Sender<PresenceEvent>,
    cancel: &CancellationToken,
    _owner: &Owner,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            changed = state.changed() => {
                if changed.is_err() {
                    // Let the message reader report the worker's terminal error.
                    cancel.cancelled().await;
                    break;
                }
                let socket = *state.borrow_and_update();
                #[cfg(feature = "host")]
                if let Some(client) = _owner.host() {
                    client.host.wol.online(socket == SocketState::Connected);
                }
                let presence = match socket {
                    SocketState::Connected => PresenceState::Online,
                    SocketState::Connecting | SocketState::Reconnecting => PresenceState::Reconnecting,
                    SocketState::Closed => PresenceState::Offline,
                };
                let _ = events.send(PresenceEvent::State(presence));
            }
        }
    }
}
