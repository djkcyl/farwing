use super::model::{FileInfo, entry};
use super::*;
use crate::i18n::t;
use crate::account::client::AuthenticatedClient;
use crate::session::controller::ControllerConnection;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::PathBuf};
use storage::Store;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Direction {
    Upload,
    Download,
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum TaskState {
    Queued,
    Running,
    Paused,
    Failed,
    Done,
    Cancelled,
    Skipped,
}
impl TaskState {
    pub fn label(self) -> &'static str {
        let text = &t().features;
        match self {
            Self::Queued => text.transfer_state_queued,
            Self::Running => text.transfer_state_running,
            Self::Paused => text.transfer_state_paused,
            Self::Failed => text.transfer_state_failed,
            Self::Done => text.transfer_state_done,
            Self::Cancelled => text.transfer_cancelled,
            Self::Skipped => text.transfer_state_skipped,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PartialFile {
    pub info: FileInfo,
    pub target: String,
    pub done: bool,
    pub skipped: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Record {
    pub key: String,
    pub direction: Direction,
    pub source: String,
    pub destination: String,
    pub policy: i32,
    pub state: TaskState,
    pub error: Option<String>,
    pub total: u64,
    pub confirmed: u64,
    pub folder: String,
    pub files: Vec<FileInfo>,
    pub partial: Vec<PartialFile>,
    pub local_root: Option<PathBuf>,
    pub initialized: bool,
    pub started: bool,
}
impl Record {
    pub fn new(direction: Direction, source: String, destination: String, policy: i32) -> Self {
        Self {
            key: uuid::Uuid::new_v4().to_string(),
            direction,
            source,
            destination,
            policy,
            state: TaskState::Queued,
            error: None,
            total: 0,
            confirmed: 0,
            folder: String::new(),
            files: vec![],
            partial: vec![],
            local_root: None,
            initialized: false,
            started: false,
        }
    }
    pub(super) fn completed_bytes(&self) -> u64 {
        if self.state == TaskState::Done {
            self.total
        } else {
            self.partial
                .iter()
                .filter(|p| p.done || p.skipped)
                .map(|p| p.info.size)
                .sum()
        }
    }
}
#[derive(Clone, Default)]
pub(crate) struct Progress {
    pub bytes: u64,
    pub speed: f64,
    sample: Option<(std::time::Instant, u64)>,
}
#[derive(Clone, Default)]
pub(crate) struct Listing {
    pub path: String,
    pub entries: Arc<Vec<FileEntry>>,
    pub busy: bool,
    pub error: Option<String>,
    pub revision: u64,
}
#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    pub mutation: u64,
    pub connected: bool,
    pub connection_generation: u64,
    pub connecting: bool,
    pub error: Option<String>,
    pub local: Listing,
    pub remote: Listing,
    pub records: Vec<Arc<Record>>,
    pub progress: HashMap<String, Progress>,
    pub operation_busy: bool,
}
pub(crate) enum Command {
    Connect,
    Browse(bool, String),
    Add(Vec<Record>),
    Pause(String),
    Resume(String),
    Cancel(String),
    Remove(String),
    PauseAll,
    ResumeAll,
    ClearCompleted,
    Create(bool, String, String),
    Rename(bool, String, String),
    Delete(bool, String, bool),
}
struct Service {
    state: Arc<Mutex<Snapshot>>,
    commands: mpsc::Sender<Command>,
    stop: CancellationToken,
    windows: tokio::sync::watch::Sender<usize>,
}

// Clones share one attachment; reopening creates a new attachment. An old
// window finishing destruction cannot detach a newly opened window.
#[derive(Clone)]
pub(crate) struct Handle {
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
        let mut view = lock(&self.view);
        let completed = record.state == TaskState::Done
            && !view
                .records
                .iter()
                .any(|r| r.key == record.key && r.state == TaskState::Done);
        if let Some(item) = view.records.iter_mut().find(|r| r.key == record.key) {
            *item = Arc::new(record.clone());
        } else {
            view.records.push(Arc::new(record.clone()));
        }
        if completed {
            view.mutation = view.mutation.wrapping_add(1);
        }
        Ok(())
    }
    pub fn report(&self, error: String) {
        lock(&self.view).error = Some(error);
    }
    pub fn transferred(&self, key: &str) -> u64 {
        lock(&self.view).progress.get(key).map_or(0, |p| p.bytes)
    }
    pub fn progress(&self, key: &str, bytes: u64, finished: bool) {
        let mut s = lock(&self.view);
        let p = s.progress.entry(key.into()).or_default();
        let now = std::time::Instant::now();
        if let Some((old, n)) = p.sample {
            let dt = now.duration_since(old).as_secs_f64();
            if dt >= 0.5 {
                p.speed = bytes.saturating_sub(n) as f64 / dt;
                p.sample = Some((now, bytes));
            }
        } else {
            p.sample = Some((now, bytes));
        }
        p.bytes = bytes;
        if finished {
            p.speed = 0.;
            p.sample = None;
        }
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
pub(crate) fn is_transferring(controller: &str, target: &str) -> bool {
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

pub(crate) async fn shutdown_all() {
    let tasks = std::mem::take(&mut *lock(jobs()));
    for (stop, _) in &tasks {
        stop.cancel();
    }
    lock(services()).clear();
    for (_, done) in tasks {
        done.cancelled().await;
    }
}
pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Handle {
    let mut services = lock(services());
    services.retain(|_, s| !s.stop.is_cancelled() && !s.commands.is_closed());
    let key = format!("{}:{}", client.device_id(), device.device_id);
    if let Some(service) = services.get(&key) {
        return Handle::attach(service.clone());
    }
    let state = Arc::new(Mutex::new(Snapshot::default()));
    let (stop, done) = (client.ended().child_token(), CancellationToken::new());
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
        if let Err(e) = run(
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

async fn connect(
    client: &AuthenticatedClient,
    device: &crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    stop: &CancellationToken,
) -> Result<ControllerConnection> {
    let list = tokio::select! {biased;_=stop.cancelled()=>anyhow::bail!("{}", t().features.transfer_cancelled),v=client.list_devices()=>v?};
    let d = list.with_capability(&device.device_id, farwing_protocol::caps::FILES)?;
    ensure!(
        d.platform.is_desktop()
            && d.device_id != client.device_id()
            && d.is_connected()
            && d.controllable
            && d.controlled_support,
        "{}", t().features.transfer_device_not_available
    );
    let policy = client.feature_catalog().policy_for(d);
    let connection = ControllerConnection::connect_files(client, d, policy, options, stop).await?;
    let ready = tokio::select! {
        biased;
        _ = stop.cancelled() => Err(anyhow::anyhow!("{}", t().features.transfer_cancelled)),
        result = connection.wait_port_mapping_ready() => result,
    };
    if let Err(error) = ready {
        let _ = connection.close().await;
        return Err(error);
    }
    if !connection.stream_control_handle().file_transfer().supported() {
        let _ = connection.close().await;
        anyhow::bail!("{}", t().features.transfer_host_unsupported);
    }
    Ok(connection)
}
async fn run(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    state: Arc<Mutex<Snapshot>>,
    mut commands: mpsc::Receiver<Command>,
    mut windows: tokio::sync::watch::Receiver<usize>,
    stop: CancellationToken,
) -> Result<()> {
    let gate = service_gate(format!("{}:{}", client.device_id(), device.device_id));
    let _owner = tokio::select! {biased;_=stop.cancelled()=>return Ok(()),g=gate.lock()=>g};
    let store = client.file_transfer_store(&device.device_id)?;
    let mut records = store.load()?;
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
    #[cfg(target_os = "linux")]
    let mut attempt: Option<(
        CancellationToken,
        tokio::task::JoinHandle<Result<ControllerConnection>>,
    )> = None;
    let mut had_window = false;
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut queries = tokio::task::JoinSet::new();
    let mut remote_query = stop.child_token();
    let mut local_query = stop.child_token();
    loop {
        let visible = *windows.borrow_and_update() > 0;
        if visible && !had_window && wire.is_none() {
            connecting = true;
        }
        if !visible && had_window {
            remote_query.cancel();
            local_query.cancel();
            let mut s = lock(&state);
            s.local.busy = false;
            s.remote.busy = false;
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
        #[cfg(windows)]
        let completed_attempt = if connecting && !stop.is_cancelled() {
            {
                let mut s = lock(&state);
                s.connecting = true;
                s.error = None;
            }
            let attempt_stop = stop.child_token();
            let attempt_future = connect(&client, &device, options, &attempt_stop);
            tokio::pin!(attempt_future);
            let result = loop {
                tokio::select! {
                    result = &mut attempt_future => break result,
                    changed = windows.changed() => {
                        if changed.is_err() || *windows.borrow() == 0 {
                            attempt_stop.cancel();
                        }
                    }
                }
            };
            Some((result, attempt_stop.is_cancelled()))
        } else {
            None
        };
        // Linux keeps dispatching local browse commands while connecting.
        #[cfg(target_os = "linux")]
        let completed_attempt = {
            if !visible && let Some((cancel, _)) = &attempt {
                cancel.cancel();
            }
            if attempt.as_ref().is_some_and(|(_, job)| job.is_finished()) {
                let (cancel, job) = attempt.take().unwrap();
                let result = job.await.map_err(anyhow::Error::from).and_then(|result| result);
                Some((result, cancel.is_cancelled()))
            } else {
                None
            }
        };
        if let Some((result, cancelled)) = completed_attempt {
            match result {
                #[cfg(target_os = "linux")]
                Ok(connection) if cancelled => {
                    let _ = connection.close().await;
                }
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
            #[cfg(windows)]
            {
                connecting = cancelled && *windows.borrow() > 0 && !stop.is_cancelled();
            }
            #[cfg(target_os = "linux")]
            {
                connecting |= cancelled && visible && !stop.is_cancelled();
            }
        }
        #[cfg(target_os = "linux")]
        if connecting && attempt.is_none() && !stop.is_cancelled() {
            connecting = false;
            let mut s = lock(&state);
            s.connecting = true;
            s.error = None;
            let (client, device) = (client.clone(), device.clone());
            let cancel = stop.child_token();
            let token = cancel.clone();
            attempt = Some((
                cancel,
                tokio::spawn(async move { connect(&client, &device, options, &token).await }),
            ));
        }
        #[cfg(windows)]
        let attempt_pending = false;
        #[cfg(target_os = "linux")]
        let attempt_pending = attempt.is_some();
        if wire.as_ref().is_some_and(|w| !w.allowed()) {
            for (c, _) in running.values() {
                c.cancel();
            }
            remote_query.cancel();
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
            remote_query.cancel();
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
                    let message = (crate::i18n::t().features.transfer_worker_stopped)(&e.to_string());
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
                .map(|r| r.destination.to_lowercase())
                .collect::<HashSet<_>>();
            let pending = lock(&repo.records)
                .iter()
                .filter(|r| r.state == TaskState::Queued && !running.contains_key(&r.key))
                .filter(|r| {
                    r.direction != Direction::Download
                        || destinations.insert(r.destination.to_lowercase())
                })
                .take(4usize.saturating_sub(running.len()))
                .cloned()
                .collect::<Vec<_>>();
            for r in pending {
                let token = stop.child_token();
                let t = tokio::spawn(tasks::run(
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
        if !attached && running.is_empty() && !queued && queries.is_empty()
            && commands.is_empty() && !attempt_pending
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
            || !queries.is_empty()
            || connecting
            || attempt_pending;
        let command = tokio::select! {
            biased;
            _=stop.cancelled()=>continue,
            _=windows.changed()=>continue,
            _=tick.tick(),if ticking=>continue,
            Some(result)=queries.join_next(),if !queries.is_empty()=>{if let Err(e)=result{repo.report(e.to_string());}continue;},
            v=commands.recv()=>match v{Some(c)=>c,None=>break}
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
                    ensure!(wire.is_some(), "{}", t().features.transfer_device_not_connected);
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
                    if wire.is_none() && !attempt_pending {
                        connecting = true;
                    }
                }
                Command::Browse(remote, path) => {
                    ensure!(!path.contains('\0') && path.len() < 65536, "{}", t().features.transfer_directory_path_invalid);
                    let token = if remote {
                        remote_query.cancel();
                        remote_query = stop.child_token();
                        remote_query.clone()
                    } else {
                        local_query.cancel();
                        local_query = stop.child_token();
                        local_query.clone()
                    };
                    let rev = {
                        let mut s = lock(&state);
                        let l = if remote { &mut s.remote } else { &mut s.local };
                        l.revision += 1;
                        l.path = path.clone();
                        l.entries = Arc::default();
                        l.busy = true;
                        l.error = None;
                        l.revision
                    };
                    let state = state.clone();
                    let w = wire.clone();
                    queries.spawn(async move {
                        let result = if remote {
                            match w {
                                Some(w) => tasks::directory(w, path, token.clone()).await,
                                None => Err(anyhow::anyhow!("{}", t().features.transfer_connection_not_ready)),
                            }
                        } else {
                            tokio::task::spawn_blocking(move || local_list(&path))
                                .await
                                .unwrap_or_else(|e| Err(e.into()))
                        };
                        if token.is_cancelled() {
                            return;
                        }
                        let mut s = lock(&state);
                        let l = if remote { &mut s.remote } else { &mut s.local };
                        if l.revision != rev {
                            return;
                        }
                        l.busy = false;
                        match result {
                            Ok(v) => {
                                l.entries = Arc::new(v);
                                l.error = None
                            }
                            Err(e) => {
                                l.entries = Arc::default();
                                l.error = Some(e.to_string())
                            }
                        }
                    });
                }
                Command::Add(records) => {
                    ensure!(wire.is_some(), "{}", t().features.transfer_device_not_connected);
                    ensure!(
                        lock(&repo.records).len() + records.len() <= 256,
                        "{}", t().features.transfer_records_full
                    );
                    for r in records {
                        ensure!(
                            matches!(r.policy, 1..=3)
                                && !r.source.is_empty()
                                && !r.destination.is_empty(),
                            "{}", t().features.transfer_parameters_invalid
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
                            "{}", t().features.transfer_duplicate_task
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
                    ensure!(wire.is_some(), "{}", t().features.transfer_device_not_connected);
                    ensure!(!running.contains_key(&key), "{}", t().features.transfer_task_stopping);
                    let mut r = repo.get(&key).context(t().features.transfer_task_missing)?;
                    ensure!(
                        matches!(r.state, TaskState::Paused | TaskState::Failed),
                        "{}", t().features.transfer_task_not_resumable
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
                                if let Some(root) = &r.local_root {
                                    #[cfg(windows)]
                                    storage::cleanup(root, &r.key, &r.partial)?;
                                    #[cfg(target_os = "linux")]
                                    {
                                        if let Some(root) = storage::linux::resume_target(
                                            std::path::Path::new(&r.destination), root,
                                        )? {
                                            storage::cleanup(&root, &r.key, &r.partial)?;
                                        }
                                    }
                                }
                            } else if r.started {
                                let w = wire.as_ref().context(t().features.transfer_device_not_connected)?;
                                tasks::discard(w.clone(), r.key.clone(), stop.child_token())
                                    .await?;
                            }
                            Ok(())
                        }
                        .await;
                        r.state = TaskState::Cancelled;
                        r.error = cleanup
                            .err()
                            .map(|e| (t().features.transfer_cancelled_cleanup_failed)(&format!("{e:#}")));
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
                    ensure!(!lock(&state).operation_busy, "{}", t().features.transfer_operation_busy);
                    lock(&state).operation_busy = true;
                    let repo = repo.clone();
                    let w = wire.clone();
                    let token = stop.child_token();
                    queries.spawn(async move {
                        let result = manage(c, w, token).await;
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
    #[cfg(target_os = "linux")]
    if let Some((cancel, job)) = attempt {
        cancel.cancel();
        if let Ok(Ok(connection)) = job.await {
            let _ = connection.close().await;
        }
    }
    remote_query.cancel();
    local_query.cancel();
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
    while queries.join_next().await.is_some() {}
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

pub(super) fn local_list(path: &str) -> Result<Vec<FileEntry>> {
    #[cfg(target_os = "linux")]
    if path == ":/" {
        let mut entries = vec![FileEntry {
            entry_type: entry::DRIVE,
            name: "/".into(),
            full_path: "/".into(),
            icon_type: "disk".into(),
            ..Default::default()
        }];
        if let Some(home) = storage::linux::home_directory().filter(|p| p.as_path() != std::path::Path::new("/")) {
            let full_path = home.to_str().expect("home directory validated");
            entries.push(FileEntry {
                entry_type: entry::DIRECTORY,
                name: home.file_name().and_then(|n| n.to_str()).unwrap_or(full_path).to_owned(),
                full_path: full_path.to_owned(),
                icon_type: String::new(),
                ..Default::default()
            });
        }
        return Ok(entries);
    }
    #[cfg(windows)]
    if path == ":/" {
        let mut entries: Vec<_> = ('A'..='Z')
            .filter_map(|c| {
                let path = format!("{c}:\\");
                PathBuf::from(&path).is_dir().then(|| FileEntry {
                    entry_type: entry::DRIVE,
                    name: format!("({c}:)"),
                    full_path: path,
                    icon_type: "disk".into(),
                    ..Default::default()
                })
            })
            .collect();
        entries.extend(
            crate::platform::windows::file_locations::known_folders()
                .into_iter()
                .map(|(path, name, icon)| FileEntry {
                    entry_type: entry::DIRECTORY,
                    name: name.into(),
                    full_path: path.to_string_lossy().into_owned(),
                    icon_type: icon.into(),
                    ..Default::default()
                }),
        );
        return Ok(entries);
    }
    #[cfg(windows)]
    let entries_on_disk = std::fs::read_dir(storage::canonical_dir(std::path::Path::new(path))?)?;
    #[cfg(target_os = "linux")]
    let root = storage::ReceiveRoot::open(&storage::local_path(path)?)?;
    #[cfg(target_os = "linux")]
    let entries_on_disk = root.entries()?;
    let mut entries = vec![];
    for e in entries_on_disk {
        let e = e?;
        let file_name = e.file_name();
        #[cfg(windows)]
        let (entry_path, m, name, link, hidden) = {
            use std::os::windows::fs::MetadataExt;
            let path = e.path();
            let m = std::fs::symlink_metadata(&path)?;
            let flags = m.file_attributes();
            (path, m, file_name.to_string_lossy().into_owned(), flags & 0x400 != 0, flags & 0x2 != 0)
        };
        #[cfg(target_os = "linux")]
        let (entry_path, m, name, link, hidden) = {
            // This browser's String paths cannot address invalid UTF-8 names
            // without risking operations on a different, similarly named file.
            let Some(name) = file_name.to_str() else { continue };
            let m = root.local_metadata(&file_name)?;
            let link = m.is_symlink();
            (root.path().join(&file_name), m, name.to_owned(), link, name.starts_with('.'))
        };
        entries.push(FileEntry {
            entry_type: match (m.is_dir(), link) {
                (true, true) => entry::DIRECTORY_LINK,
                (true, false) => entry::DIRECTORY,
                (false, true) => entry::FILE_LINK,
                (false, false) => entry::FILE,
            },
            name,
            size: m.len(),
            modified_ns: storage::modified_ns(&m),
            full_path: entry_path.to_string_lossy().into_owned(),
            // Files carry their extension (with the dot) as the icon; the
            // root locations above use named icons instead.
            icon_type: if m.is_dir() {
                String::new()
            } else {
                entry_path.extension()
                    .filter(|v| !v.is_empty())
                    .map(|v| format!(".{}", v.to_string_lossy()))
                    .unwrap_or_default()
            },
            hidden,
        });
        ensure!(entries.len() <= storage::MAX_FILES, "{}", t().features.transfer_too_many_entries);
    }
    entries.sort_by(|a, b| {
        (a.entry_type >= entry::FILE, a.name.to_lowercase())
            .cmp(&(b.entry_type >= entry::FILE, b.name.to_lowercase()))
    });
    Ok(entries)
}
async fn manage(c: Command, wire: Option<Arc<Transport>>, stop: CancellationToken) -> Result<()> {
    let (remote, path, name, kind) = match c {
        Command::Create(r, p, n) => (r, p, n, 0),
        Command::Rename(r, p, n) => (r, p, n, 1),
        Command::Delete(r, p, d) => (r, p, String::new(), if d { 3 } else { 2 }),
        _ => unreachable!(),
    };
    if kind < 2 && (remote || cfg!(windows)) {
        let n = storage::safe_relative(&name)?;
        ensure!(n.components().count() == 1, "{}", t().features.transfer_name_has_path);
    }
    if kind != 0 && (remote || cfg!(windows)) {
        ensure!(
            !path.trim_end_matches(['\\', '/']).is_empty()
                && path.trim_end_matches(['\\', '/']) != ":"
                && !path.trim_end_matches(['\\', '/']).ends_with(':'),
            "{}", t().features.transfer_cannot_change_drive_root
        );
    }
    if remote {
        let wire = wire.context(t().features.transfer_connection_not_ready)?;
        return match kind {
            0 => tasks::make_dir(wire, path, name, stop).await.map(drop),
            1 => tasks::rename(wire, path, name, stop).await.map(drop),
            _ => tasks::remove(wire, path, kind == 3, stop).await,
        };
    }
    #[cfg(target_os = "linux")]
    let result = tokio::task::spawn_blocking(move || storage::linux::manage(&path, &name, kind, &stop)).await?;
    #[cfg(windows)]
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let p = PathBuf::from(path);
        let parent = storage::canonical_dir(if kind == 0 {
            &p
        } else {
            p.parent().context(t().features.transfer_cannot_use_drive_root)?
        })?;
        let relative = if kind == 0 {
            storage::safe_relative(&name)?
        } else {
            storage::safe_relative(
                p.file_name()
                    .and_then(|n| n.to_str())
                    .context(t().features.transfer_file_name_invalid)?,
            )?
        };
        let _locks = storage::parents(&parent, &relative, false)?;
        let target = parent.join(&relative);
        match kind {
            0 => std::fs::create_dir(target)?,
            1 => {
                ensure!(!parent.join(&name).exists(), "{}", t().features.transfer_name_exists);
                std::fs::rename(target, parent.join(name))?;
            }
            2 => std::fs::remove_file(target)?,
            _ => {
                let _ = storage::scan(&target, &stop)?;
                ensure!(!stop.is_cancelled(), "{}", t().features.transfer_cancelled);
                std::fs::remove_dir_all(target)?;
            }
        }
        Ok(())
    })
    .await?;
    result
}
pub(crate) fn join_remote(parent: &str, name: &str) -> String {
    let separator = if parent.contains('\\') || parent.as_bytes().get(1) == Some(&b':') {
        '\\'
    } else {
        '/'
    };
    format!(
        "{}{separator}{}",
        parent.trim_end_matches(['\\', '/']),
        name
    )
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn local_browser_manages_posix_names_without_following_a_link() {
        use std::{fs, os::unix::fs::symlink};

        let roots = local_list(":/").unwrap();
        assert!(roots.iter().any(|e| e.entry_type == entry::DRIVE && e.full_path == "/"));
        local_list("/").unwrap();

        let base = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("farwing-local-browser-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&base).unwrap();
        let directory = base.join("dir");
        let outside = base.join("outside");
        fs::create_dir(&directory).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"keep").unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let command = |c| runtime.block_on(manage(c, None, CancellationToken::new()));
        let name = ". path\\with:spaces. ";
        let directory_text = directory.to_str().unwrap().to_owned();
        command(Command::Create(false, directory_text.clone(), name.into())).unwrap();
        let listing = local_list(&directory_text).unwrap();
        let shown = listing.iter().find(|e| e.name == name).unwrap();
        assert_eq!(shown.full_path, directory.join(name).to_str().unwrap());
        assert!(shown.hidden);
        let renamed = "renamed\\child: ";
        command(Command::Rename(false, shown.full_path.clone(), renamed.into())).unwrap();
        let moved = directory.join(renamed);
        symlink(&outside, moved.join("escape")).unwrap();
        command(Command::Delete(false, moved.to_str().unwrap().into(), true)).unwrap();
        assert!(!moved.exists());
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
        fs::remove_dir_all(base).unwrap();
    }
}
