//! Share one connection across consumers. A viewer holds the sole media
//! receiver while file and port operations keep the signalling session alive.
use super::cancellable;
use crate::session::signal::SignalFailure;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct End {
    message: String,
    signal: Option<SignalFailure>,
}

pub struct Session<P, F> {
    pub peer: Arc<P>,
    forwarder: Mutex<Option<F>>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    ended: watch::Receiver<Option<Option<End>>>,
    viewing: AtomicBool,
    owner: Mutex<Option<CancellationToken>>,
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn key(controller: &str, target: &str) -> String {
    format!("{controller}:{target}")
}

pub struct Pool<P, F> {
    live: Mutex<HashMap<String, Weak<Session<P, F>>>>,
    gates: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    jobs: Mutex<Vec<(Weak<Session<P, F>>, CancellationToken)>>,
}

impl<P, F> Default for Pool<P, F> {
    fn default() -> Self {
        Self {
            live: Mutex::default(),
            gates: Mutex::default(),
            jobs: Mutex::default(),
        }
    }
}

impl<P, F> Pool<P, F> {
    pub fn get(&self, key: &str) -> Option<Arc<Session<P, F>>> {
        let mut pool = lock(&self.live);
        pool.retain(|_, s| s.strong_count() > 0);
        pool.get(key).and_then(Weak::upgrade).filter(|s| {
            s.ended.borrow().is_none()
                && lock(&s.owner)
                    .as_ref()
                    .is_none_or(|owner| !owner.is_cancelled())
        })
    }
    pub fn register(&self, key: String, session: &Arc<Session<P, F>>, owner: CancellationToken) {
        *lock(&session.owner) = Some(owner);
        lock(&self.live).insert(key, Arc::downgrade(session));
    }
    pub fn connection_gate(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = lock(&self.gates);
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(key).and_then(Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        gates.insert(key.into(), Arc::downgrade(&gate));
        gate
    }
    pub async fn acquire_connection(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        cancellable(cancel, async {
            Ok(self.connection_gate(key).lock_owned().await)
        })
        .await
    }

    pub async fn shutdown_all(&self) {
        let jobs = std::mem::take(&mut *lock(&self.jobs));
        for (session, _) in &jobs {
            if let Some(session) = session.upgrade() {
                session.request_close();
            }
        }
        for (_, done) in jobs {
            done.cancelled().await;
        }
    }

    pub fn start(
        &self,
        peer: Arc<P>,
        forwarder: F,
        shutdown: oneshot::Sender<()>,
        task: tokio::task::JoinHandle<Result<()>>,
    ) -> Arc<Session<P, F>> {
        let (tx, ended) = watch::channel(None);
        let done = CancellationToken::new();
        let finish = done.clone();
        tokio::spawn(async move {
            let _finish = finish.drop_guard();
            let result = task
                .await
                .context("controller signaling task failed")
                .and_then(|result| result);
            tx.send_replace(Some(result.err().map(|e| End {
                signal: e.downcast_ref::<SignalFailure>().cloned(),
                message: format!("{e:#}"),
            })));
        });
        let session = Arc::new(Session {
            peer,
            forwarder: Mutex::new(Some(forwarder)),
            shutdown: Mutex::new(Some(shutdown)),
            ended,
            viewing: AtomicBool::new(false),
            owner: Mutex::new(None),
        });
        {
            let mut jobs = lock(&self.jobs);
            jobs.retain(|(_, done)| !done.is_cancelled());
            jobs.push((Arc::downgrade(&session), done));
        }
        session
    }
}

impl<P, F> Session<P, F> {
    pub fn is_viewing(&self) -> bool {
        self.viewing.load(Ordering::Acquire)
    }

    pub fn lease(self: &Arc<Self>, viewing: bool) -> Result<ForwarderLease<P, F>> {
        let forwarder = if viewing {
            anyhow::ensure!(
                self.viewing
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok(),
                "{}",
                crate::i18n::t().session.error_viewer_already_open
            );
            lock(&self.forwarder).take()
        } else {
            None
        };
        Ok(ForwarderLease {
            session: Arc::clone(self),
            forwarder,
            viewing,
        })
    }
    pub async fn ended(&self) -> Result<()> {
        self.end_waiter().await
    }
    pub fn end_waiter(
        &self,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static + use<P, F> {
        let mut rx = self.ended.clone();
        async move {
            loop {
                if let Some(end) = rx.borrow_and_update().clone() {
                    return match end {
                        None => Ok(()),
                        Some(e) => Err(e
                            .signal
                            .map(anyhow::Error::new)
                            .unwrap_or_else(|| anyhow!(e.message))),
                    };
                }
                if rx.changed().await.is_err() {
                    bail!("{}", crate::i18n::t().session.error_connection_ended);
                }
            }
        }
    }
    pub fn request_close(&self) {
        if let Some(tx) = lock(&self.shutdown).take() {
            let _ = tx.send(());
        }
    }
}
impl<P, F> Drop for Session<P, F> {
    fn drop(&mut self) {
        self.request_close();
    }
}
pub struct ForwarderLease<P, F> {
    pub session: Arc<Session<P, F>>,
    forwarder: Option<F>,
    pub viewing: bool,
}
impl<P, F> std::ops::Deref for ForwarderLease<P, F> {
    type Target = F;
    fn deref(&self) -> &Self::Target {
        self.forwarder
            .as_ref()
            .expect("viewing lease owns media receiver")
    }
}
impl<P, F> std::ops::DerefMut for ForwarderLease<P, F> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.forwarder
            .as_mut()
            .expect("viewing lease owns media receiver")
    }
}
impl<P, F> Drop for ForwarderLease<P, F> {
    fn drop(&mut self) {
        if self.viewing {
            *lock(&self.session.forwarder) = self.forwarder.take();
            self.session.viewing.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closing_viewing_leaves_the_data_session_alive() {
        let pool = Pool::default();
        let (shutdown, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            stopped.await?;
            Ok(())
        });
        let session = pool.start(Arc::new(()), vec![1], shutdown, task);
        let id = key("local", "peer");
        let owner = CancellationToken::new();
        pool.register(id.clone(), &session, owner.clone());
        let transfer = session.lease(false).unwrap();
        let mut first = session.lease(true).unwrap();
        assert!(session.lease(true).is_err());
        first.push(2);
        drop(first);
        let second = pool.get(&id).unwrap().lease(true).unwrap();
        assert_eq!(&*second, &[1, 2]);
        drop(second);
        owner.cancel();
        assert!(pool.get(&id).is_none());
        assert!(!transfer.session.is_viewing());
        pool.shutdown_all().await;
        transfer.session.ended().await.unwrap();
    }
}
