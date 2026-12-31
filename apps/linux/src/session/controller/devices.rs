//! One background owner for the signed-in profile, independent of window visibility.
use crate::account::client::AuthenticatedClient;
use crate::i18n::t;
use crate::transport::{NETWORK, signal::PROFILE};
use farwing_client_core::account::{device_change::DeviceChange, device_sync};
use farwing_client_core::session::presence::{ActivePresence, PresenceEvent, PresenceState};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

pub(crate) enum Command {
    Refresh,
    Detail(String),
    Change(DeviceChange),
    RefreshStatus,
}

pub(crate) enum Update {
    Sync(device_sync::Event),
    Presence(PresenceState),
    Warning(String),
    CheckNotices,
    ListFailed(String),
    Ended(String),
}

pub(crate) struct Devices {
    commands: mpsc::UnboundedSender<Command>,
    task: tokio::task::JoinHandle<()>,
}

impl Devices {
    pub(crate) fn start(
        client: Arc<AuthenticatedClient>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Self {
        let (commands, mut receiver) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let emit = |event| notify(Update::Sync(event));
            let mut sync = device_sync::DeviceSync::default();
            let mut presence = None::<ActivePresence>;
            let mut serverless = None;
            let mut online = false;
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let ended = client.ended();
            let mut notice_pushes = 0;
            let mut check_notices = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    biased;
                    _ = ended.cancelled() => {
                        notify(Update::Ended(t().app.account_session_ended.into()));
                        break;
                    }
                    command = receiver.recv() => match command {
                        None => break,
                        Some(Command::Refresh) => sync.refresh(false),
                        Some(Command::Detail(id)) => sync.detail(id),
                        Some(Command::Change(change)) => sync.change(change, emit),
                        Some(Command::RefreshStatus) => sync.refresh_status(),
                    },
                    _ = tick.tick() => (),
                }
                let pushes = farwing_client_core::account::notices::pushes();
                let now = tokio::time::Instant::now();
                if pushes != notice_pushes || now >= check_notices {
                    notify(Update::CheckNotices);
                    notice_pushes = pushes;
                    check_notices = now + Duration::from_secs(60);
                }
                let direct_only = NETWORK.current().serverless;
                if serverless != Some(direct_only) {
                    serverless = Some(direct_only);
                    online = false;
                    if let Some(active) = presence.take() {
                        active.close().await;
                    }
                    if direct_only {
                        notify(Update::Presence(PresenceState::Offline));
                    } else {
                        presence = Some(ActivePresence::start_account(client.clone(), PROFILE));
                    }
                }
                if let Some(active) = &presence {
                    for event in active.events.try_iter() {
                        match event {
                            PresenceEvent::State(state) => {
                                let connected = matches!(state, PresenceState::Online);
                                if connected && !online {
                                    sync.resynchronize();
                                }
                                online = connected;
                                notify(Update::Presence(state));
                            }
                            PresenceEvent::DeviceChanged(change) => sync.change(change, emit),
                            PresenceEvent::DevicesResync => sync.resynchronize(),
                            PresenceEvent::Warning(message) => notify(Update::Warning(message)),
                            // The account token also covers retirement in direct-only mode.
                            PresenceEvent::AccountEnded => break,
                        }
                    }
                }
                if presence.as_ref().is_some_and(|p| p.task.is_finished()) {
                    let active = presence.take().expect("finished presence");
                    if let Err(error) = active.task.await.unwrap_or_else(|e| Err(e.into())) {
                        notify(Update::Warning((t().app.presence_stopped)(&format!(
                            "{error:#}"
                        ))));
                    }
                    notify(Update::Presence(PresenceState::Offline));
                }
                if let Some(error) = sync.poll(&client, emit).await {
                    if client.restoration_failed().await {
                        notify(Update::Ended((t().app.restore_failed)(&format!(
                            "{error:#}"
                        ))));
                        break;
                    }
                    notify(Update::ListFailed((t().app.device_sync_failed)(&format!(
                        "{error:#}"
                    ))));
                }
            }
            sync.reset().await;
            if let Some(active) = presence {
                active.close().await;
            } else if ended.is_cancelled()
                && let Err(error) = client.clear_saved_generation()
            {
                tracing::warn!(%error, "revoked login could not be cleared");
            }
            if ended.is_cancelled() {
                crate::transport::direct::store::clear_own_devices();
                crate::features::chat::cache::clear();
            }
        });
        Self { commands, task }
    }

    pub(crate) fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub(crate) async fn close(self) {
        drop(self.commands);
        if let Err(error) = self.task.await {
            tracing::warn!(%error, "device synchronization stopped unexpectedly");
        }
    }
}
