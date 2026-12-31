//! One freedesktop notification subscription for the current login. Neither the
//! D-Bus connection nor the desktop's replies are awaited on the UI thread.
use anyhow::{Context, Result};
use futures_lite::StreamExt;
use std::{collections::HashMap, time::Duration};
use tokio::{
    runtime::Handle,
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, timeout},
};
use zbus::{Connection, Proxy, proxy::SignalStream, zvariant::Value};

const INTERFACE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const LIFETIME: Duration = Duration::from_secs(12);
const REPLY_LIMIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Target {
    Chat(i64),
    Account(i64),
}

struct Card {
    target: Target,
    title: String,
    body: String,
    expires: Instant,
}

pub(crate) struct Notifications {
    sender: mpsc::Sender<Card>,
    worker: JoinHandle<()>,
}

impl Notifications {
    pub(crate) fn start(runtime: &Handle, open: impl Fn(Target) + Send + 'static) -> Self {
        let (sender, mut cards) = mpsc::channel::<Card>(32);
        let worker = runtime.spawn(async move {
            while let Some(first) = cards.recv().await {
                if first.expires <= Instant::now() {
                    continue;
                }
                let Ok(Ok(mut desktop)) = timeout(REPLY_LIMIT, Desktop::connect()).await else {
                    tracing::debug!("desktop notifications unavailable");
                    continue;
                };
                let mut expires = first.expires;
                let mut next = Some(first);
                loop {
                    if let Some(card) = next.take()
                        && !matches!(timeout(REPLY_LIMIT, desktop.show(card)).await, Ok(Ok(())))
                    {
                        tracing::debug!("could not show desktop notification");
                        break;
                    }
                    tokio::select! {
                        request = cards.recv() => {
                            let Some(card) = request else { return };
                            expires = card.expires;
                            next = Some(card);
                        }
                        signal = desktop.signals.next() => {
                            let Some(signal) = signal else { break };
                            if let Some(target) = desktop.action(signal) {
                                open(target);
                            }
                        }
                        _ = tokio::time::sleep_until(expires) => break,
                    }
                }
            }
        });
        Self { sender, worker }
    }

    pub(crate) fn show(&self, target: Target, title: &str, body: &str) {
        let clean = |s: &str| {
            s.chars()
                .filter(|c| {
                    !c.is_control()
                        && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
                .take(100)
                .collect()
        };
        let card = Card {
            target,
            title: clean(title),
            body: clean(body),
            expires: Instant::now() + LIFETIME,
        };
        if self.sender.try_send(card).is_err() {
            tracing::debug!("desktop notification queue unavailable");
        }
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

struct Desktop {
    proxy: Proxy<'static>,
    signals: SignalStream<'static>,
    actions: bool,
    markup: bool,
    active: HashMap<u32, (Target, Instant)>,
}

impl Desktop {
    async fn connect() -> Result<Self> {
        let connection = Connection::session().await?;
        let reply = connection
            .call_method(
                Some(INTERFACE),
                PATH,
                Some(INTERFACE),
                "GetCapabilities",
                &(),
            )
            .await?;
        let capabilities: Vec<String> = reply.body().deserialize()?;
        // IDs belong to this daemon instance, not its replacement after a restart.
        let owner = reply
            .header()
            .sender()
            .context("no notification service owner")?
            .to_owned();
        let proxy = Proxy::new_owned(connection, owner, PATH, INTERFACE).await?;
        let signals = proxy.receive_all_signals().await?;
        Ok(Self {
            proxy,
            signals,
            actions: capabilities.iter().any(|c| c == "actions"),
            markup: capabilities.iter().any(|c| c == "body-markup"),
            active: HashMap::new(),
        })
    }

    async fn show(&mut self, card: Card) -> Result<()> {
        let now = Instant::now();
        if card.expires <= now {
            return Ok(());
        }
        self.active.retain(|_, (_, until)| *until > now);
        let replaces = self
            .active
            .iter()
            .find_map(|(&id, &(target, _))| (target == card.target).then_some(id))
            .unwrap_or(0);
        let actions: &[&str] = if self.actions { &["default", ""] } else { &[] };
        let hints = HashMap::from([("transient", Value::from(true))]);
        let body = if self.markup {
            card.body
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        } else {
            card.body
        };
        let expire_ms = (card.expires - now).as_millis().max(1) as i32;
        let id: u32 = self
            .proxy
            .call(
                "Notify",
                &(
                    crate::product::PRODUCT_NAME,
                    replaces,
                    "farwing",
                    card.title,
                    body,
                    actions,
                    hints,
                    expire_ms,
                ),
            )
            .await?;
        self.active.remove(&replaces);
        self.active.insert(id, (card.target, card.expires));
        Ok(())
    }

    fn action(&mut self, signal: zbus::Message) -> Option<Target> {
        match signal.header().member()?.as_str() {
            "NotificationClosed" => {
                let (id, _): (u32, u32) = signal.body().deserialize().ok()?;
                self.active.remove(&id);
                None
            }
            "ActionInvoked" if self.actions => {
                let (id, action): (u32, String) = signal.body().deserialize().ok()?;
                if action != "default" {
                    return None;
                }
                let (target, until) = self.active.remove(&id)?;
                (Instant::now() < until).then_some(target)
            }
            _ => None,
        }
    }
}
