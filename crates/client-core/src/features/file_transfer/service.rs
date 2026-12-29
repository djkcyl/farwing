//! Per-device file manager and the lifetime of its independent connection lease.
pub use super::state::{Command, Direction, Listing, Record, Snapshot, TaskState, join_remote};
use super::{
    controller::Transport,
    lock,
    model::FileEntry,
    storage::{Change, LocalFiles, Store},
    tasks,
};
use crate::i18n::t;
use crate::session::controller::connection::{ConnectionPeer, ControllerConnection, ServiceClient};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Service {
    state: Arc<Mutex<Snapshot>>,
    commands: mpsc::Sender<Command>,
    stop: CancellationToken,
    windows: tokio::sync::watch::Sender<usize>,
}

// Clones share one attachment; reopening creates a new attachment. An old
// window finishing destruction cannot detach a newly opened window.
#[derive(Clone)]
pub struct Handle {
    service: Arc<Service>,
    _window: Arc<WindowAttachment>,
}
struct WindowAttachment(tokio::sync::watch::Sender<usize>);
impl Drop for WindowAttachment {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}
impl Handle {
    fn attach(service: Arc<Service>) -> Self {
        service.windows.send_modify(|count| *count += 1);
        Self {
            _window: Arc::new(WindowAttachment(service.windows.clone())),
            service,
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        lock(&self.service.state).clone()
    }
    pub fn send(&self, c: Command) -> Result<()> {
        self.service
            .commands
            .try_send(c)
            .map_err(|_| anyhow::anyhow!("{}", t().features.transfer_command_queue_full))
    }
}
pub(super) struct Repository {
    store: Store,
    records: Mutex<Vec<Record>>,
    view: Arc<Mutex<Snapshot>>,
}
impl Repository {
    pub fn save(&self, record: &Record) -> Result<()> {
        let mut records = lock(&self.records);
        let mut next = records.clone();
        if let Some(v) = next.iter_mut().find(|v| v.key == record.key) {
            *v = record.clone()
        } else {
            next.push(record.clone())
        }
        self.store.save(&next)?;
        *records = next;
        lock(&self.view).saved(record);
        Ok(())
    }
    pub fn report(&self, error: String) {
        lock(&self.view).error = Some(error);
    }
    pub fn transferred(&self, key: &str) -> u64 {
        lock(&self.view).progress.get(key).map_or(0, |p| p.bytes)
    }
    pub fn progress(&self, key: &str, bytes: u64, finished: bool) {
        lock(&self.view).update_progress(key, bytes, finished);
    }
    fn get(&self, key: &str) -> Option<Record> {
        lock(&self.records).iter().find(|r| r.key == key).cloned()
    }
}
fn jobs() -> &'static Mutex<Vec<(CancellationToken, CancellationToken)>> {
    static V: std::sync::OnceLock<Mutex<Vec<(CancellationToken, CancellationToken)>>> =
        std::sync::OnceLock::new();
    V.get_or_init(Mutex::default)
}
fn service_gate(key: String) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: std::sync::OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
        std::sync::OnceLock::new();
    let mut gates = lock(GATES.get_or_init(Mutex::default));
    gates.retain(|_, v| v.strong_count() > 0);
    if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    gates.insert(key, Arc::downgrade(&gate));
    gate
}
fn services() -> &'static Mutex<HashMap<String, Arc<Service>>> {
    static SERVICES: std::sync::OnceLock<Mutex<HashMap<String, Arc<Service>>>> =
        std::sync::OnceLock::new();
    SERVICES.get_or_init(Mutex::default)
}
pub fn is_transferring(controller: &str, target: &str) -> bool {
    let service = lock(services())
        .get(&format!("{controller}:{target}"))
        .cloned();
    let Some(service) = service else {
        return false;
    };
    if service.stop.is_cancelled() || service.commands.is_closed() {
        return false;
    }
    lock(&service.state)
        .records
        .iter()
        .any(|record| matches!(record.state, TaskState::Queued | TaskState::Running))
}

pub async fn shutdown_all() {
    let tasks = std::mem::take(&mut *lock(jobs()));
    for (stop, _) in &tasks {
        stop.cancel();
    }
    lock(services()).clear();
    for (_, done) in tasks {
        done.cancelled().await;
    }
}
pub fn start<C: ServiceClient, F: LocalFiles>(
    client: Arc<C>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Handle {
    let mut services = lock(services());
    services.retain(|_, s| !s.stop.is_cancelled() && !s.commands.is_closed());
    let key = format!("{}:{}", client.account().device_id(), device.device_id);
    if let Some(service) = services.get(&key) {
        return Handle::attach(service.clone());
    }
    let state = Arc::new(Mutex::new(Snapshot::default()));
    let (stop, done) = (
        client.account().ended().child_token(),
        CancellationToken::new(),
    );
    let (commands, rx) = mpsc::channel(64);
    let (windows, window_rx) = tokio::sync::watch::channel(0);
    let service = Arc::new(Service {
        state: state.clone(),
        commands,
        stop: stop.clone(),
        windows,
    });
    let handle = Handle::attach(service.clone());
    services.insert(key.clone(), service.clone());
    lock(jobs()).retain(|(_, d)| !d.is_cancelled());
    lock(jobs()).push((stop.clone(), done.clone()));
    tokio::spawn(async move {
        let _done = done.drop_guard();
        if let Err(e) = run::<C, F>(
            client,
            device,
            options,
            state.clone(),
            rx,
            window_rx,
            stop.clone(),
        )
        .await
        {
            lock(&state).error = Some(format!("{e:#}"));
        }
        {
            let mut s = lock(&state);
            s.connected = false;
            s.connecting = false;
            s.operation_busy = false;
        }
        stop.cancel();
        let mut entries = lock(self::services());
        if entries
            .get(&key)
            .is_some_and(|entry| Arc::ptr_eq(entry, &service))
        {
            entries.remove(&key);
        }
    });
    handle
}

async fn connect<C: ServiceClient>(
    client: &C,
    device: &crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    stop: &CancellationToken,
) -> Result<ControllerConnection<C::Peer>> {
    let list = tokio::select! {biased;_=stop.cancelled()=>anyhow::bail!("{}", t().features.transfer_cancelled),v=client.account().list_devices()=>v?};
    let d = list.with_capability(&device.device_id, farwing_protocol::caps::FILES)?;
    ensure!(
        d.platform.is_desktop()
            && d.device_id != client.account().device_id()
            && d.is_connected()
            && d.controllable
            && d.controlled_support,
        "{}",
        t().features.transfer_device_not_available
    );
    let policy = client.account().feature_catalog().policy_for(d);
    ControllerConnection::<C::Peer>::connect_files(client.account(), d, policy, options, stop).await
}

struct Queries {
    state: Arc<Mutex<Snapshot>>,
    stop: CancellationToken,
    list: fn(&str) -> Result<Vec<FileEntry>>,
    local: CancellationToken,
    remote: CancellationToken,
    jobs: tokio::task::JoinSet<()>,
}

impl Queries {
    fn new(
        state: Arc<Mutex<Snapshot>>,
        stop: CancellationToken,
        list: fn(&str) -> Result<Vec<FileEntry>>,
    ) -> Self {
        Self {
            state,
            local: stop.child_token(),
            remote: stop.child_token(),
            stop,
            list,
            jobs: tokio::task::JoinSet::new(),
        }
    }

    fn cancel_browsing(&self) {
        self.local.cancel();
        self.remote.cancel();
        let mut s = lock(&self.state);
        s.local.busy = false;
        s.remote.busy = false;
    }

    fn browse(&mut self, remote: bool, path: String, wire: Option<&Arc<Transport>>) -> Result<()> {
        ensure!(
            !path.contains('\0') && path.len() < 65536,
            "{}",
            t().features.transfer_directory_path_invalid
        );
        let query = if remote {
            &mut self.remote
        } else {
            &mut self.local
        };
        query.cancel();
        *query = self.stop.child_token();
        let token = query.clone();
        let revision = {
            let mut s = lock(&self.state);
            let l = if remote { &mut s.remote } else { &mut s.local };
            l.revision += 1;
            l.path = path.clone();
            l.entries = Arc::default();
            l.busy = true;
            l.error = None;
            l.revision
        };
        let state = self.state.clone();
        let list = self.list;
        let wire = wire.cloned();
        self.jobs.spawn(async move {
            let result = if remote {
                match wire {
                    Some(wire) => tasks::directory(wire, path, token.clone()).await,
                    None => Err(anyhow::anyhow!(
                        "{}",
                        t().features.transfer_connection_not_ready
                    )),
                }
            } else {
                tokio::task::spawn_blocking(move || list(&path))
                    .await
                    .unwrap_or_else(|e| Err(e.into()))
            };
            let mut s = lock(&state);
            let l = if remote { &mut s.remote } else { &mut s.local };
            if token.is_cancelled() || l.revision != revision {
                return;
            }
            l.busy = false;
            match result {
                Ok(entries) => l.entries = Arc::new(entries),
                Err(e) => l.error = Some(e.to_string()),
            }
        });
        Ok(())
    }

    // A local listing does not need a connection. Preserve command order by
    // leaving the first other command for the dispatcher after the handshake.
    async fn while_connecting<T>(
        &mut self,
        attempt: impl Future<Output = T>,
        attempt_stop: &CancellationToken,
        windows: &mut tokio::sync::watch::Receiver<usize>,
        commands: &mut mpsc::Receiver<Command>,
    ) -> (T, Option<Command>) {
        tokio::pin!(attempt);
        let mut deferred = None;
        loop {
            tokio::select! {
                result = &mut attempt => return (result, deferred),
                changed = windows.changed() => {
                    if changed.is_err() || *windows.borrow() == 0 {
                        self.cancel_browsing();
                        attempt_stop.cancel();
                    }
                }
                Some(result) = self.jobs.join_next() => {
                    if let Err(e) = result {
                        lock(&self.state).error = Some(e.to_string());
                    }
                }
                Some(command) = commands.recv(), if deferred.is_none() && !attempt_stop.is_cancelled() => {
                    match command {
                        Command::Browse(false, path) => {
                            if *windows.borrow() > 0 && let Err(e) = self.browse(false, path, None) {
                                lock(&self.state).error = Some(format!("{e:#}"));
                            }
                        }
                        other => deferred = Some(other),
                    }
                }
            }
        }
    }
}

async fn run<C: ServiceClient, F: LocalFiles>(
    client: Arc<C>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    state: Arc<Mutex<Snapshot>>,
    mut commands: mpsc::Receiver<Command>,
    mut windows: tokio::sync::watch::Receiver<usize>,
    stop: CancellationToken,
) -> Result<()> {
    let gate = service_gate(format!(
        "{}:{}",
        client.account().device_id(),
        device.device_id
    ));
    let _owner = tokio::select! {biased;_=stop.cancelled()=>return Ok(()),g=gate.lock()=>g};
    let dir = C::Peer::network()
        .data_dir()
        .context(t().features.transfer_config_dir_unavailable)?;
    let store = Store::new(&dir, client.account().user_id(), &device.device_id)?;
    let mut records = store.load::<F>()?;
    for r in &mut records {
        if matches!(r.state, TaskState::Running | TaskState::Queued) {
            r.state = TaskState::Paused;
        }
    }
    lock(&state).records = records.iter().cloned().map(Arc::new).collect();
    let repo = Arc::new(Repository {
        store,
        records: Mutex::new(records),
        view: state.clone(),
    });
    let mut wire: Option<Arc<Transport>> = None;
    let mut alive: Option<tokio::task::JoinHandle<Result<()>>> = None;
    let mut end: Option<tokio::sync::oneshot::Sender<()>> = None;
    let mut running = HashMap::<String, (CancellationToken, tokio::task::JoinHandle<()>)>::new();
    let mut connecting = false;
    let mut had_window = false;
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut queries = Queries::new(state.clone(), stop.clone(), F::list);
    loop {
        let visible = *windows.borrow_and_update() > 0;
        if visible && !had_window && wire.is_none() {
            connecting = true;
        }
        if !visible && had_window {
            queries.cancel_browsing();
        }
        had_window = visible;
        if !visible
            && running.is_empty()
            && !lock(&repo.records)
                .iter()
                .any(|r| r.state == TaskState::Queued)
        {
            connecting = false;
        }
        let mut deferred = None;
        if connecting && !stop.is_cancelled() {
            {
                let mut s = lock(&state);
                s.connecting = true;
                s.error = None;
            }
            let attempt_stop = stop.child_token();
            let attempt_future = async {
                let c = connect(client.as_ref(), &device, options, &attempt_stop).await?;
                let ready = tokio::select! {biased;_=attempt_stop.cancelled()=>Err(anyhow::anyhow!("{}", t().features.transfer_cancelled)),v=c.wait_file_transfer_ready()=>v};
                if let Err(e) = ready {
                    let _ = c.close().await;
                    return Err(e);
                }
                if !c.stream_control_handle().file_transfer().supported() {
                    let _ = c.close().await;
                    anyhow::bail!("{}", t().features.transfer_host_unsupported);
                }
                Ok(c)
            };
            let (attempt, command) = queries
                .while_connecting(attempt_future, &attempt_stop, &mut windows, &mut commands)
                .await;
            deferred = command;
            let cancelled = attempt_stop.is_cancelled();
            match attempt {
                Ok(c) => {
                    let w = c.stream_control_handle().file_transfer().clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    end = Some(tx);
                    alive = Some(tokio::spawn(c.keep_alive(rx)));
                    wire = Some(w);
                    let mut s = lock(&state);
                    s.connected = true;
                    s.connection_generation = s.connection_generation.wrapping_add(1);
                    s.error = None;
                }
                Err(e) if !cancelled => {
                    lock(&state).error = Some(format!("{e:#}"));
                }
                Err(_) => {}
            }
            lock(&state).connecting = false;
            connecting = cancelled && *windows.borrow() > 0 && !stop.is_cancelled();
        }
        if wire.as_ref().is_some_and(|w| !w.allowed()) {
            for (c, _) in running.values() {
                c.cancel();
            }
            queries.remote.cancel();
            if let Err(error) = pause_queued(&repo) {
                repo.report(error.to_string());
            }
            if let Some(tx) = end.take() {
                let _ = tx.send(());
            }
            if let Some(task) = alive.take() {
                let _ = task.await;
            }
            wire = None;
            let mut s = lock(&state);
            s.connected = false;
            s.error = Some(t().features.transfer_permission_off_paused.into());
        }
        if alive.as_ref().is_some_and(|a| a.is_finished()) {
            let result = alive.take().unwrap().await;
            wire = None;
            end = None;
            for (c, _) in running.values() {
                c.cancel();
            }
            if let Err(error) = pause_queued(&repo) {
                repo.report(error.to_string());
            }
            queries.remote.cancel();
            let mut s = lock(&state);
            s.connected = false;
            s.remote.busy = false;
            s.error = Some(match result {
                Ok(Err(e)) => (t().features.transfer_connection_ended_with)(&e.to_string()),
                _ => t().features.transfer_connection_ended_paused.into(),
            });
        }
        let finished = running
            .iter()
            .filter(|(_, (_, t))| t.is_finished())
            .map(|(k, _)| k.clone())
            .collect::<Vec<_>>();
        for key in finished {
            if let Some((_, t)) = running.remove(&key) {
                if let Err(e) = t.await {
                    let message =
                        (crate::i18n::t().features.transfer_worker_stopped)(&e.to_string());
                    if let Some(mut record) = repo.get(&key) {
                        record.state = TaskState::Failed;
                        record.error = Some(message.clone());
                        if let Err(error) = repo.save(&record) {
                            repo.report(error.to_string());
                        }
                    }
                    repo.report(message);
                }
            }
        }
        if stop.is_cancelled() {
            break;
        }
        if let Some(w) = &wire {
            // Files sharing a destination must choose duplicate names serially.
            // Separate destinations and uploads can still run concurrently.
            let mut destinations = lock(&repo.records)
                .iter()
                .filter(|r| r.direction == Direction::Download && running.contains_key(&r.key))
                .map(|r| F::destination_key(&r.destination))
                .collect::<HashSet<_>>();
            let pending = lock(&repo.records)
                .iter()
                .filter(|r| r.state == TaskState::Queued && !running.contains_key(&r.key))
                .filter(|r| {
                    r.direction != Direction::Download
                        || destinations.insert(F::destination_key(&r.destination))
                })
                .take(4usize.saturating_sub(running.len()))
                .cloned()
                .collect::<Vec<_>>();
            for r in pending {
                let token = stop.child_token();
                let t = tokio::spawn(tasks::run::<F>(
                    w.clone(),
                    r.clone(),
                    repo.clone(),
                    token.clone(),
                ));
                running.insert(r.key, (token, t));
            }
        }
        let attached = *windows.borrow() > 0;
        let queued = lock(&repo.records)
            .iter()
            .any(|r| r.state == TaskState::Queued);
        if !attached
            && running.is_empty()
            && !queued
            && queries.jobs.is_empty()
            && deferred.is_none()
            && commands.is_empty()
        {
            // Release only the file-transfer connection lease; viewing and port
            // forwarding keep their own leases on the shared device session.
            if let Some(tx) = end.take() {
                let _ = tx.send(());
            }
            if let Some(task) = alive.take() {
                let _ = task.await;
            }
            wire = None;
            let mut s = lock(&state);
            s.connected = false;
            s.connecting = false;
        }
        let ticking = attached
            || wire.is_some()
            || !running.is_empty()
            || !queries.jobs.is_empty()
            || connecting;
        let command = if let Some(command) = deferred {
            command
        } else {
            tokio::select! {
                biased;
                _=stop.cancelled()=>continue,
                _=windows.changed()=>continue,
                _=tick.tick(),if ticking=>continue,
                Some(result)=queries.jobs.join_next(),if !queries.jobs.is_empty()=>{if let Err(e)=result{repo.report(e.to_string());}continue;},
                v=commands.recv()=>match v{Some(c)=>c,None=>break}
            }
        };
        if *windows.borrow() == 0 && matches!(command, Command::Browse(..) | Command::Connect) {
            continue;
        }

        let result: Result<()> = async {
            match command {
                Command::PauseAll => {
                    for (c, _) in running.values() {
                        c.cancel();
                    }
                    for (_, (_, task)) in running.drain() {
                        task.await?;
                    }
                    let mut records = lock(&repo.records);
                    let mut next = records.clone();
                    for r in &mut next {
                        if r.state == TaskState::Queued {
                            r.state = TaskState::Paused;
                        }
                    }
                    repo.store.save(&next)?;
                    *records = next;
                    lock(&state).records = records.iter().cloned().map(Arc::new).collect();
                }
                Command::ResumeAll => {
                    ensure!(
                        wire.is_some(),
                        "{}",
                        t().features.transfer_device_not_connected
                    );
                    let mut records = lock(&repo.records);
                    let mut next = records.clone();
                    for r in &mut next {
                        if matches!(r.state, TaskState::Paused | TaskState::Failed)
                            && !running.contains_key(&r.key)
                        {
                            r.state = TaskState::Queued;
                            r.error = None;
                        }
                    }
                    repo.store.save(&next)?;
                    *records = next;
                    lock(&state).records = records.iter().cloned().map(Arc::new).collect();
                }
                Command::ClearCompleted => {
                    let mut records = lock(&repo.records);
                    let next = records
                        .iter()
                        .filter(|r| {
                            !matches!(
                                r.state,
                                TaskState::Done | TaskState::Cancelled | TaskState::Skipped
                            )
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    repo.store.save(&next)?;
                    *records = next;
                    let mut s = lock(&state);
                    s.records = records.iter().cloned().map(Arc::new).collect();
                    s.progress
                        .retain(|key, _| records.iter().any(|r| r.key == *key));
                }
                Command::Connect => {
                    if wire.is_none() {
                        connecting = true;
                    }
                }
                Command::Browse(remote, path) => queries.browse(remote, path, wire.as_ref())?,
                Command::Add(records) => {
                    ensure!(
                        wire.is_some(),
                        "{}",
                        t().features.transfer_device_not_connected
                    );
                    ensure!(
                        lock(&repo.records).len() + records.len() <= 256,
                        "{}",
                        t().features.transfer_records_full
                    );
                    for r in records {
                        ensure!(
                            matches!(r.policy, 1..=3)
                                && !r.source.is_empty()
                                && !r.destination.is_empty(),
                            "{}",
                            t().features.transfer_parameters_invalid
                        );
                        ensure!(
                            !lock(&repo.records)
                                .iter()
                                .any(|old| old.direction == r.direction
                                    && old.source == r.source
                                    && old.destination == r.destination
                                    && matches!(
                                        old.state,
                                        TaskState::Queued | TaskState::Running | TaskState::Paused
                                    )),
                            "{}",
                            t().features.transfer_duplicate_task
                        );
                        repo.save(&r)?;
                    }
                }
                Command::Pause(key) => {
                    if let Some((c, t)) = running.remove(&key) {
                        c.cancel();
                        t.await?;
                    } else if let Some(mut r) = repo.get(&key) {
                        if r.state == TaskState::Queued {
                            r.state = TaskState::Paused;
                            repo.save(&r)?;
                        }
                    }
                }
                Command::Resume(key) => {
                    ensure!(
                        wire.is_some(),
                        "{}",
                        t().features.transfer_device_not_connected
                    );
                    ensure!(
                        !running.contains_key(&key),
                        "{}",
                        t().features.transfer_task_stopping
                    );
                    let mut r = repo.get(&key).context(t().features.transfer_task_missing)?;
                    ensure!(
                        matches!(r.state, TaskState::Paused | TaskState::Failed),
                        "{}",
                        t().features.transfer_task_not_resumable
                    );
                    r.state = TaskState::Queued;
                    r.error = None;
                    repo.save(&r)?;
                }
                Command::Cancel(key) | Command::Remove(key) => {
                    if let Some((c, t)) = running.remove(&key) {
                        c.cancel();
                        t.await?;
                    }
                    let mut r = repo.get(&key).context(t().features.transfer_task_missing)?;
                    if !matches!(
                        r.state,
                        TaskState::Done | TaskState::Cancelled | TaskState::Skipped
                    ) {
                        let cleanup: Result<()> = async {
                            if r.direction == Direction::Download {
                                if let Some(selected) = &r.local_root
                                    && let Some(root) =
                                        F::resume_root(r.destination.as_ref(), selected)?
                                {
                                    F::cleanup(&root, &r.key, &r.partial)?;
                                }
                            } else if r.started {
                                let w = wire
                                    .as_ref()
                                    .context(t().features.transfer_device_not_connected)?;
                                tasks::discard(w.clone(), r.key.clone(), stop.child_token())
                                    .await?;
                            }
                            Ok(())
                        }
                        .await;
                        r.state = TaskState::Cancelled;
                        r.error = cleanup.err().map(|e| {
                            (t().features.transfer_cancelled_cleanup_failed)(&format!("{e:#}"))
                        });
                        repo.save(&r)?;
                    } else {
                        let mut records = lock(&repo.records);
                        let next = records
                            .iter()
                            .filter(|v| v.key != key)
                            .cloned()
                            .collect::<Vec<_>>();
                        repo.store.save(&next)?;
                        *records = next;
                        lock(&state).records.retain(|r| r.key != key);
                    }
                }
                c @ (Command::Create(..) | Command::Rename(..) | Command::Delete(..)) => {
                    ensure!(
                        !lock(&state).operation_busy,
                        "{}",
                        t().features.transfer_operation_busy
                    );
                    lock(&state).operation_busy = true;
                    let repo = repo.clone();
                    let w = wire.clone();
                    let token = stop.child_token();
                    queries.jobs.spawn(async move {
                        let result = manage::<F>(c, w, token).await;
                        let mut s = lock(&repo.view);
                        s.operation_busy = false;
                        s.mutation = s.mutation.wrapping_add(1);
                        if let Err(e) = result {
                            s.error = Some(format!("{e:#}"));
                        } else {
                            s.error = None;
                            s.remote.revision += 1;
                            s.local.revision += 1;
                        }
                    });
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            repo.report(format!("{e:#}"));
        }
    }
    queries.cancel_browsing();
    if let Err(error) = pause_queued(&repo) {
        repo.report(error.to_string());
    }
    for (c, _) in running.values() {
        c.cancel();
    }
    // Release this lease before joining workers. The final owner terminates
    // SCTP and wakes admissions; other viewing/forwarding owners stay alive.
    if let Some(tx) = end {
        let _ = tx.send(());
    }
    for (_, (_, t)) in running {
        let _ = t.await;
    }
    while queries.jobs.join_next().await.is_some() {}
    if let Some(t) = alive {
        let _ = t.await;
    }
    Ok(())
}
fn pause_queued(repo: &Repository) -> Result<()> {
    let queued = lock(&repo.records)
        .iter()
        .filter(|r| r.state == TaskState::Queued)
        .cloned()
        .collect::<Vec<_>>();
    for mut record in queued {
        record.state = TaskState::Paused;
        repo.save(&record)?;
    }
    Ok(())
}

async fn manage<F: LocalFiles>(
    c: Command,
    wire: Option<Arc<Transport>>,
    stop: CancellationToken,
) -> Result<()> {
    let (remote, path, action) = match c {
        Command::Create(r, p, name) => (r, p, Change::Create(name)),
        Command::Rename(r, p, name) => (r, p, Change::Rename(name)),
        Command::Delete(r, p, recursive) => (r, p, Change::Delete { recursive }),
        _ => unreachable!(),
    };
    if remote || F::LOCAL_NAMES_USE_WIRE_RULES {
        if let Change::Create(name) | Change::Rename(name) = &action {
            ensure!(
                F::safe_relative(name)?.components().count() == 1,
                "{}",
                t().features.transfer_name_has_path
            );
        }
        if !matches!(action, Change::Create(_)) {
            let target = path.trim_end_matches(['\\', '/']);
            ensure!(
                !target.is_empty() && !target.ends_with(':'),
                "{}",
                t().features.transfer_cannot_change_drive_root
            );
        }
    }
    if remote {
        let wire = wire.context(t().features.transfer_connection_not_ready)?;
        return match action {
            Change::Create(name) => tasks::make_dir(wire, path, name, stop).await.map(drop),
            Change::Rename(name) => tasks::rename(wire, path, name, stop).await.map(drop),
            Change::Delete { recursive } => tasks::remove(wire, path, recursive, stop).await,
        };
    }
    tokio::task::spawn_blocking(move || F::change(&path, action, &stop)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_listing_is_visible_before_the_connection_is_ready() {
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let stop = CancellationToken::new();
        let mut queries = Queries::new(state.clone(), stop.clone(), |path| {
            assert_eq!(path, ":/");
            Ok(vec![FileEntry {
                name: "Home".into(),
                ..Default::default()
            }])
        });
        let (_window, mut windows) = tokio::sync::watch::channel(1);
        let (tx, mut commands) = mpsc::channel(1);
        let (ready, handshake) = tokio::sync::oneshot::channel();
        let attempt = queries.while_connecting(handshake, &stop, &mut windows, &mut commands);
        let browse = async {
            tx.send(Command::Browse(false, ":/".into())).await.unwrap();
            tx.send(Command::Browse(true, "D:\\".into())).await.unwrap();
            let _slot = tx.reserve().await.unwrap();
            while lock(&state).local.busy {
                tokio::task::yield_now().await;
            }
            let snapshot = lock(&state);
            assert_eq!(snapshot.local.entries[0].name, "Home");
            assert!(snapshot.remote.path.is_empty());
            ready.send(()).unwrap();
        };
        let ((result, deferred), ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(attempt, browse)
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(matches!(deferred, Some(Command::Browse(true, path)) if path == "D:\\"));
    }
}
