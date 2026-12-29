//! Select a local or resident connection owner for this Windows profile.
#[cfg(feature = "host")]
mod hosting;
#[cfg(feature = "host")]
pub(crate) mod resident;
#[cfg(feature = "host")]
use super::host_client::HostClient;
use crate::account::client::AuthenticatedClient;
use anyhow::Result;
use std::sync::{Arc, mpsc::Sender};
use tokio_util::sync::CancellationToken;

pub(crate) use farwing_client_core::session::presence::{
    ActivePresence, PresenceEvent, PresenceState,
};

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
    #[cfg(feature = "controller")]
    Account(Arc<AuthenticatedClient>),
    #[cfg(feature = "host")]
    Host(HostClient),
}

impl Owner {
    fn account(&self) -> Option<Arc<AuthenticatedClient>> {
        match self {
            #[cfg(feature = "controller")]
            Self::Account(account) => Some(Arc::clone(account)),
            #[cfg(feature = "host")]
            Self::Host(client) => client.account(),
        }
    }

    #[cfg(feature = "host")]
    fn host(&self) -> Option<&HostClient> {
        match self {
            #[cfg(feature = "controller")]
            Self::Account(_) => None,
            Self::Host(client) => Some(client),
        }
    }

    fn ended(&self) -> CancellationToken {
        match self {
            #[cfg(feature = "controller")]
            Self::Account(account) => account.ended(),
            #[cfg(feature = "host")]
            Self::Host(client) => client.ended(),
        }
    }
}

#[cfg(feature = "controller")]
pub(crate) fn start_account(
    account: Arc<AuthenticatedClient>,
    mode: PresenceMode,
) -> ActivePresence {
    start(Owner::Account(account), mode)
}

#[cfg(feature = "host")]
pub(crate) fn start_host(client: HostClient, mode: PresenceMode) -> ActivePresence {
    start(Owner::Host(client), mode)
}

fn start(owner: Owner, mode: PresenceMode) -> ActivePresence {
    let account = owner.account();
    ActivePresence::spawn(
        owner.ended(),
        move || account.map_or(Ok(()), |client| client.clear_saved_generation()),
        move |events, cancel| async move {
            match mode {
                #[cfg(feature = "host")]
                PresenceMode::Resident => resident::observe(&owner, events, cancel).await,
                PresenceMode::InProcess => run_presence(owner, events, cancel).await,
            }
        },
    )
}

async fn run_presence(
    owner: Owner,
    events: Sender<PresenceEvent>,
    task_cancel: CancellationToken,
) -> Result<()> {
    let key = match &owner {
        #[cfg(feature = "controller")]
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
    match owner {
        #[cfg(feature = "host")]
        Owner::Host(client) => hosting::run(&client, events, task_cancel).await,
        #[cfg(feature = "controller")]
        Owner::Account(account) => {
            if crate::transport::nat::settings::current().serverless {
                let _ = events.send(PresenceEvent::State(PresenceState::Offline));
                task_cancel.cancelled().await;
                return Ok(());
            }
            crate::transport::signal::PROFILE
                .serve_account(account, &events, &task_cancel)
                .await
        }
    }
}
