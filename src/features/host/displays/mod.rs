//! Session-owned display mutations. Native work is serialized and keeps its
//! recovery intent alive even if the awaiting RPC or connection is cancelled.
use crate::i18n::t;
pub(crate) mod fallback;
mod initial;
pub(crate) mod recovery;
mod store;
pub(crate) fn transfer_preferences(to_service: bool) -> anyhow::Result<()> {
    store::transfer_preferences(to_service)
}
use super::{Lease, capture, lock};
use crate::platform::display::{
    self,
    topology::{SavedTopology, Target, Topology},
    virtual_driver::Driver,
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use farwing_client_core::features::host::displays::{
    self as policy, Cleanup, Journal, LayoutUsers, Preference, Virtual, validate_modes,
};
use crate::features::stream_control::wire::DisplayKind;

struct Heartbeat {
    driver: Arc<Mutex<Driver>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Heartbeat {
    fn open() -> Result<Self> {
        let driver = Arc::new(Mutex::new(Driver::open()?));
        let timeout = lock(&driver).watchdog()?.timeout;
        tracing::debug!(timeout, "virtual display watchdog started");
        let stop = Arc::new(AtomicBool::new(false));
        let worker = if timeout > 0 {
            let driver = driver.clone();
            let stop = stop.clone();
            Some(
                std::thread::Builder::new()
                    .name("display-watchdog".into())
                    .spawn(move || {
                        let interval =
                            Duration::from_millis((u64::from(timeout) * 1000 / 3).clamp(100, 1000));
                        while !stop.load(Ordering::Acquire) {
                            if let Err(error) = lock(&driver).ping() {
                                tracing::warn!(%error,"virtual display watchdog failed");
                                break;
                            }
                            std::thread::park_timeout(interval);
                        }
                    })?,
            )
        } else {
            None
        };
        Ok(Self {
            driver,
            stop,
            worker,
        })
    }
}
impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

struct State {
    journal: Journal,
    path: PathBuf,
    preferences: Preference,
    preference_path: Option<PathBuf>,
    driver: Option<Heartbeat>,
    fallback_pin: Option<Driver>,
    render_adapter: Option<u64>,
    dirty: bool,
    restoring: bool,
}
/// The host's display layout while participants are connected. One session
/// is shared by every participant: the first one's preparation may change
/// the layout; later participants select from it. The layout is restored when
/// the last participant leaves.
pub(crate) struct Session {
    lease: Lease,
    state: Arc<Mutex<State>>,
    users: Arc<LayoutUsers>,
    /// The screen the first preparation selected.
    prepared: Mutex<Option<capture::Screen>>,
}
impl Session {
    pub(crate) fn new(lease: Lease, remote: &str) -> Result<Arc<Self>> {
        ensure!(
            !lease.display_scope().is_empty() && lease.requested(),
            "{}",
            t().features.screen_lease_unavailable
        );
        ensure!(
            remote.len() <= 256,
            "{}",
            t().features.screen_controller_id_invalid
        );
        let root = store::root()?;
        let token = uuid::Uuid::new_v4().to_string();
        let preference_path = (!lease.is_assistance() && !remote.is_empty()).then(|| {
            root.join("preferences")
                .join(lease.display_scope())
                .join(format!("{:x}.json", Sha256::digest(remote)))
        });
        let preferences = preference_path
            .as_deref()
            .map(store::read::<Preference>)
            .transpose()?
            .flatten();
        let preferences = preferences.unwrap_or_default();
        fallback::start_background();
        Ok(Arc::new(Self {
            lease,
            users: Arc::new(LayoutUsers::default()),
            prepared: Mutex::new(None),
            state: Arc::new(Mutex::new(State {
                path: root.join("recovery").join(format!("{token}.json")),
                journal: Journal::new(token, std::process::id(), display::recovery::current_birth()?),
                preferences,
                preference_path,
                driver: None,
                fallback_pin: None,
                render_adapter: None,
                dirty: false,
                restoring: false,
            })),
        }))
    }
    async fn run<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut State, &Lease) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        ensure!(
            !self.users.closed() && self.lease.requested(),
            "{}",
            t().features.screen_operation_cancelled
        );
        let state = self.state.clone();
        let lease = self.lease.clone();
        let users = self.users.clone();
        let activity = crate::platform::windows::host_service::activity::Work::new();
        tokio::task::spawn_blocking(move || {
            let _activity = activity;
            let _serial = display::recovery::Serial::acquire()?;
            let mut state = lock(&state);
            ensure!(
                lease.requested() && !users.closed(),
                "{}",
                t().features.screen_operation_cancelled
            );
            let result = action(&mut state, &lease);
            if !lease.requested() || users.closed() {
                if let Err(error) = state.cleanup() {
                    tracing::error!(%error,"cancelled display operation recovery failed");
                }
            }
            result
        })
        .await
        .context(t().features.screen_worker_interrupted)?
    }
    /// What `screen` is; a display this session added gets its stable ID
    /// and the modes it was made with.
    pub(crate) fn annotate(
        &self,
        screen: &mut capture::Screen,
        target: &mut Option<Target>,
    ) -> Result<DisplayKind> {
        let state = lock(&self.state);
        let Some(owned) = state.journal.owned_screen(screen) else {
            return Ok(match target.as_ref().and_then(|t| t.virtual_provider.as_ref()) {
                None => DisplayKind::Physical,
                Some(display::topology::VirtualProvider::Foreign | display::topology::VirtualProvider::OpenUuyc) => DisplayKind::Foreign,
                Some(display::topology::VirtualProvider::Farwing) => DisplayKind::Fallback,
            });
        };
        screen.id = display::source_id(&owned.source_key())?;
        screen.render_adapter = state.render_adapter;
        if let Some(target) = target {
            for &(width, height) in &owned.modes {
                if !target
                    .modes
                    .iter()
                    .any(|m| m.width == width && m.height == height)
                {
                    target.modes.push(display::topology::Mode {
                        width,
                        height,
                        hz: owned.hz,
                    });
                }
            }
        }
        Ok(owned.kind())
    }
    pub(crate) fn owns(&self, identity: &str) -> bool {
        lock(&self.state).journal.owns(identity)
    }
    pub(crate) fn observe_layout(&self, current: &SavedTopology) -> Result<()> {
        let mut state = lock(&self.state);
        if state.journal.observe_layout(current) && state.dirty {
            tracing::info!("external display mode change released session restoration ownership");
            state.save()?;
        }
        Ok(())
    }
    /// A virtual screen of `size` and `scale` (0: the primary's) for
    /// participant `caller`. The layout is shared, but adding to it is the
    /// caller's own `display` grant: this session's lease carries the first
    /// participant's grants.
    pub(crate) async fn create(
        &self,
        caller: &Lease,
        size: (u32, u32),
        scale: u32,
    ) -> Result<capture::Screen> {
        use crate::features::stream_control::{publisher::refuse, wire::display_reason};
        use farwing_protocol::peer::error_code;
        if !caller.display_expansion_allowed() {
            return Err(refuse(error_code::FORBIDDEN, display_reason::NOT_ALLOWED));
        }
        validate_modes(&[size])?;
        self.run(move |state, lease| {
            if state.journal.super_baseline.is_some() {
                return Err(refuse(error_code::BUSY, display_reason::EXCLUSIVE));
            }
            let screens = capture::screens()?;
            let spec = state.journal.manual_screen(&screens, size, scale)?;
            state.create(spec, lease, false)
        })
        .await
    }
    pub(crate) async fn remove(&self, identity: String) -> Result<()> {
        self.run(move |state, lease| {
            let index = state.journal.removable_index(&identity)?;
            ensure!(
                lease.requested(),
                "{}",
                t().features.screen_operation_cancelled
            );
            state.save()?;
            let current = Topology::query(true)?.snapshot()?;
            if state.journal.restore_before_removal(&current, &identity) {
                state.restore_layout(&state.journal.baseline, &state.journal.dpi, false)?;
            }
            let guid = uuid::Uuid::parse_str(&state.journal.owned[index].guid)?;
            lock(&state.driver()?.driver).remove(guid)?;
            state.journal.owned.remove(index);
            // Retain the completed removal even if Windows is still publishing
            // the old active path while monitor departure is being processed.
            state.save()?;
            state.update_preferences()?;
            state.applied()
        })
        .await
    }
    /// The singleton fallback is owned by the machine, never journal.owned.
    pub(crate) async fn ensure_fallback(
        &self,
        previous: capture::Screen,
    ) -> Result<Option<capture::Screen>> {
        self.run(move |state, lease| {
            if !state.journal.can_change_fallback() {
                return Ok(None);
            }
            ensure!(
                lease.requested(),
                "{}",
                t().features.screen_operation_cancelled
            );
            fallback::ensure(
                state.fallback_driver()?,
                previous.width,
                previous.height,
                &[],
                true,
            )
        })
        .await
    }
    pub(crate) fn fallback_screen(&self) -> Result<farwing_client_core::features::host::screens::Fallback> {
        use farwing_client_core::features::host::screens::Fallback;
        let mut state = lock(&self.state);
        if state
            .fallback_pin
            .as_ref()
            .is_some_and(|d| d.fallback_state().is_err())
        {
            // A driver/device restart invalidates old handles. Re-open and pin
            // the new generation before resuming its machine-owned monitor.
            state.fallback_pin.take();
            state.fallback_pin = fallback::pin()?;
        }
        let Some(driver) = state.fallback_pin.as_ref() else {
            return Ok(Fallback::Absent);
        };
        let Some(output) = driver.fallback()? else {
            return Ok(Fallback::Absent);
        };
        Ok(match fallback::screen_for(output)? {
            Some(screen) => Fallback::Active(screen),
            None => Fallback::Detached,
        })
    }
    pub(crate) fn allows_fallback_retirement(&self) -> bool {
        let state = lock(&self.state);
        state.journal.can_retire_fallback()
            && state.fallback_pin.as_ref().is_some_and(|driver| {
                driver
                    .fallback_state()
                    .is_ok_and(|(_, users)| users <= u32::from(driver.owns_fallback_pin()))
            })
    }
    pub(crate) async fn retire_fallback(&self, replacement: String) -> Result<bool> {
        self.run(move |state, _| {
            if !state.journal.can_retire_fallback() {
                return Ok(false);
            }
            let retiring = fallback::identity(state.fallback_driver()?)?;
            let removed = fallback::retire(state.fallback_driver()?, Some(&replacement))?;
            if removed {
                let available = Topology::query(false)?.metadata()?;
                state.journal.fallback_retired(retiring.as_deref(), |identity| {
                    available.iter().any(|t| t.available && t.identity == identity)
                });
                if state.dirty {
                    state.save()?;
                }
            }
            Ok(removed)
        })
        .await
    }
    pub(crate) async fn enter_super(
        &self,
        width: u32,
        height: u32,
        dpi: u32,
    ) -> Result<capture::Screen> {
        self.run(move |state, lease| state.enter_super(width, height, dpi, lease))
            .await
    }
    pub(crate) async fn quit_super(&self) -> Result<()> {
        self.run(|state, _| state.quit_super()).await
    }
    pub(crate) async fn set_resolution(
        &self,
        target: Target,
        width: u32,
        height: u32,
    ) -> Result<capture::Screen> {
        self.run(move |state, lease| {
            if let Ok(current) = find_screen(&target.identity) {
                if (current.width, current.height) == (width, height) {
                    return Ok(current);
                }
            }
            state.begin()?;
            if state.journal.owns(&target.identity) {
                return state.resize_virtual(target.identity, width, height, 0, lease);
            }
            let previous = state.journal.mode_changes.clone();
            state.intend_mode(&target.identity, width, height)?;
            if let Err(error) = target.set_resolution(width, height, || lease.requested()) {
                if error
                    .downcast_ref::<display::topology::ModeTestRejected>()
                    .is_some()
                {
                    state.journal.mode_changes = previous;
                    state.journal.desired = None;
                    state.save()?;
                }
                return Err(error);
            }
            state.applied()?;
            find_screen(&target.identity)
        })
        .await
    }
    pub(crate) async fn set_dpi(&self, target: Target, dpi: u32) -> Result<()> {
        self.run(move |state, lease| {
            state.begin()?;
            state.intend_dpi(&target.identity, dpi)?;
            target.set_dpi(dpi, || lease.requested())?;
            if let Some(owned) = state
                .journal
                .owned
                .iter_mut()
                .find(|o| o.identity.as_deref() == Some(target.identity.as_str()))
            {
                owned.dpi = dpi;
            }
            state.applied()?;
            state.update_preferences()
        })
        .await
    }
    /// Another participant starts using this layout.
    pub(crate) fn attach(self: &Arc<Self>) -> Option<Arc<Self>> {
        self.users.attach().then(|| self.clone())
    }
    /// Whether the session still serves participants.
    pub(crate) fn is_open(&self) -> bool {
        !self.users.closed() && self.lease.requested()
    }
    /// One participant is done with the layout; the last one restores it.
    pub(crate) async fn close(&self) -> Result<()> {
        let restore = self.users.release();
        tracing::info!(restore, "host display layout released");
        if !restore {
            return Ok(());
        }
        let state = self.state.clone();
        let activity = crate::platform::windows::host_service::activity::Work::new();
        tokio::task::spawn_blocking(move || {
            let _activity = activity;
            let _serial = display::recovery::Serial::acquire()?;
            let mut state = lock(&state);
            if state.dirty {
                state.journal.retired = true;
                state.save()?;
            }
            state.cleanup()?;
            state.fallback_pin.take();
            Ok(())
        })
        .await?
    }
    pub(crate) async fn rollback_preparation(&self) -> Result<()> {
        // Other participants keep using a shared layout.
        if self.users.shared() {
            return Ok(());
        }
        self.run(|state, _| state.cleanup()).await
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if self.users.closed() {
            return;
        }
        let state = self.state.clone();
        let _ = std::thread::Builder::new()
            .name("display-cleanup".into())
            .spawn(move || -> Result<()> {
                let _serial = display::recovery::Serial::acquire()?;
                let mut state = lock(&state);
                if state.dirty {
                    state.journal.retired = true;
                    state.save()?;
                }
                if let Err(error) = state.cleanup() {
                    tracing::error!(%error,"display recovery remains pending");
                }
                state.fallback_pin.take();
                Ok(())
            });
    }
}

fn remove_owned(driver: &Driver, guid: &str) -> Result<()> {
    match driver.remove(uuid::Uuid::parse_str(guid)?) {
        Ok(()) => Ok(()),
        Err(error)
            if error
                .downcast_ref::<windows::core::Error>()
                .is_some_and(|e| e.code() == windows::core::HRESULT::from_win32(1168)) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}
fn current_dpi() -> Result<Vec<(String, u32)>> {
    Ok(Topology::query(true)?
        .metadata()?
        .into_iter()
        .filter_map(|t| t.dpi.map(|d| (t.identity, d.current)))
        .collect())
}
fn find_screen(identity: &str) -> Result<capture::Screen> {
    capture::screens()?
        .into_iter()
        .find(|s| s.identity.as_deref() == Some(identity))
        .context(t().features.screen_target_not_on_desktop)
}
fn restore_dpi(values: &[(String, u32)]) -> Result<()> {
    let targets = Topology::query(true)?.metadata()?;
    for (identity, dpi) in values {
        if let Some(target) = targets.iter().find(|t| &t.identity == identity) {
            target.set_dpi(*dpi, || true)?;
        }
    }
    Ok(())
}

impl State {
    fn fallback_driver(&mut self) -> Result<&Driver> {
        if self
            .fallback_pin
            .as_ref()
            .is_some_and(|d| d.fallback_state().is_err())
        {
            self.fallback_pin.take();
        }
        if self.fallback_pin.is_none() {
            self.fallback_pin = fallback::pin()?;
        }
        self.fallback_pin
            .as_ref()
            .context(t().features.screen_persistent_needs_driver)
    }
    fn enter_super(
        &mut self,
        width: u32,
        height: u32,
        dpi: u32,
        lease: &Lease,
    ) -> Result<capture::Screen> {
        let size = (width, height);
        validate_modes(&[size])?;
        if let Some(identity) = self.journal.exclusive_target()? {
            return self.resize_virtual(identity, size.0, size.1, dpi, lease);
        }
        self.begin()?;
        self.journal.super_baseline = Some(Topology::query(true)?.snapshot()?);
        self.journal.super_dpi = current_dpi()?;
        self.save()?;
        let spec = Virtual::exclusive(size, dpi);
        let screen = match self.create(spec, lease, true) {
            Ok(screen) => screen,
            Err(error) => {
                if self.journal.exclusive_outputs().next().is_none() {
                    self.journal.finish_exclusive();
                    if let Err(save) = self.save() {
                        tracing::error!(%save,"failed to update display rollback record");
                    }
                }
                return Err(error);
            }
        };
        Ok(screen)
    }
    fn begin(&mut self) -> Result<()> {
        if !self.dirty {
            self.journal.baseline = Topology::query(true)?.snapshot()?;
            self.journal.dpi = current_dpi()?;
            self.journal.applied = Some(self.journal.baseline.clone());
            self.journal.applied_dpi = self.journal.dpi.clone();
            self.save()?;
            if let Err(error) = if crate::platform::windows::host_service::resident::is_owner() {
                // The service supervises this persistent owner and its next
                // incarnation replays the durable recovery journal.
                Ok(())
            } else {
                display::recovery::start_guard(&self.journal.token)
            } {
                let _ = std::fs::remove_file(&self.path);
                return Err(error);
            }
            self.dirty = true;
        }
        self.save()
    }
    fn save(&self) -> Result<()> {
        store::write(&self.path, &self.journal)
    }
    fn save_preferences(&self) -> Result<()> {
        if let Some(path) = &self.preference_path {
            store::write(path, &self.preferences)?;
        }
        Ok(())
    }
    fn update_preferences(&mut self) -> Result<()> {
        if self.restoring {
            return Ok(());
        }
        self.preferences = self.journal.preferences();
        self.save_preferences()
    }
    fn applied(&mut self) -> Result<()> {
        // Only poll idempotent observations. A successful IOCTL/display request
        // is never replayed just because Windows has not converged yet.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let (snapshot, dpi) = loop {
            let observed =
                (|| -> Result<_> { Ok((Topology::query(true)?.snapshot()?, current_dpi()?)) })();
            match observed {
                Ok(state) => break state,
                Err(error) if std::time::Instant::now() >= deadline => return Err(error),
                Err(_) => std::thread::sleep(Duration::from_millis(25)),
            }
        };
        self.journal.applied(snapshot, &dpi);
        self.save()
    }
    fn driver(&mut self) -> Result<&Heartbeat> {
        if self.driver.is_none() {
            let instance = Driver::device_instance()?;
            let targets = Topology::query(false)?.targets()?;
            for target in targets.iter().filter(|t| t.available) {
                ensure!(
                    !target.adapter_path.is_empty(),
                    "{}",
                    t().features.screen_driver_owner_unverified
                );
                let path = target
                    .adapter_path
                    .trim_start_matches(r"\\?\")
                    .trim_start_matches(r"\??\");
                let owner = path.split("#{").next().unwrap_or(path).replace('#', r"\");
                ensure!(
                    owner != instance
                        || self
                            .fallback_pin
                            .as_ref()
                            .map(|d| d.fallback())
                            .transpose()?
                            .flatten()
                            .and_then(|o| {
                                Topology::query(false)
                                    .ok()?
                                    .identity_of(o.adapter, o.target)
                            })
                            .is_some_and(|identity| identity == target.identity)
                        || self.journal.owns(&target.identity),
                    "{}",
                    t().features.screen_driver_in_use
                );
            }
            self.driver = Some(Heartbeat::open()?);
            if let Some(adapter) = crate::platform::graphics::encoding_adapters()?.first() {
                // Reasserting the render adapter can disturb a live fallback.
                // All displays on our adapter already share its selected GPU.
                if !targets.iter().any(|t| {
                    t.available
                        && t.virtual_provider == Some(display::topology::VirtualProvider::Farwing)
                }) {
                    lock(&self.driver.as_ref().unwrap().driver).render_adapter(adapter.luid)?;
                }
                self.render_adapter = Some(adapter.luid);
            }
        }
        Ok(self.driver.as_ref().unwrap())
    }
    fn create(
        &mut self,
        spec: Virtual,
        lease: &Lease,
        super_screen: bool,
    ) -> Result<capture::Screen> {
        // Windows refuses layout changes on a lock or sign-in screen to this
        // process; the background host has its service make them there.
        // Elsewhere the monitor would be added but never arranged (a black
        // screen beside the lock screen), so nothing is added.
        ensure!(
            crate::platform::desktop_state::desktop_available()
                || crate::platform::windows::host_service::resident::is_owner(),
            "{}",
            t().system.display_desktop_unavailable
        );
        let before = Topology::query(true)?.snapshot()?;
        let dpi = current_dpi()?;
        let preferences = self.preferences.clone();
        let guid = spec.guid.clone();
        let result = self.create_inner(spec, lease, super_screen);
        if result.is_err() && self.journal.owned.iter().any(|o| o.guid == guid) {
            // The added monitor goes even when the old layout can't come back
            // (Windows rearranges what is left); the first failure is kept.
            let layout = if before.targets.is_empty() {
                Ok(())
            } else {
                Topology::apply(&before).and_then(|_| restore_dpi(&dpi))
            };
            let removal = (|| -> Result<()> {
                let driver = self.driver()?.driver.clone();
                remove_owned(&lock(&driver), &guid)?;
                self.journal.owned.retain(|o| o.guid != guid);
                self.preferences = preferences;
                self.save_preferences()?;
                self.applied()
            })();
            if let Err(error) = removal.and(layout) {
                tracing::error!(%error,"virtual display creation rollback remains pending");
            }
        }
        result
    }
    fn create_inner(
        &mut self,
        spec: Virtual,
        lease: &Lease,
        super_screen: bool,
    ) -> Result<capture::Screen> {
        let driver = self.driver()?.driver.clone();
        self.begin()?;
        let index = self.journal.owned.len();
        self.journal.owned.push(spec.clone());
        self.save()?;
        ensure!(
            lease.requested(),
            "{}",
            t().features.screen_operation_cancelled
        );
        let output = lock(&driver).add(
            uuid::Uuid::parse_str(&spec.guid)?,
            spec.width,
            spec.height,
            spec.hz,
        )?;
        // Monitor arrival and activation are separate from the IOCTL result.
        // The monitor is found by identity: Windows may also present it
        // through the render adapter, under another adapter and target ID.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let target = loop {
            ensure!(
                lease.requested(),
                "{}",
                t().features.screen_operation_cancelled
            );
            let topology = Topology::query(false)?;
            if let Some(identity) = topology.identity_of(output.adapter, output.target)
                && let Some(target) = topology
                    .targets()?
                    .into_iter()
                    .find(|t| t.identity == identity)
            {
                break target;
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "{}",
                t().features.screen_virtual_not_appeared
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        self.journal.owned[index].identity = Some(target.identity.clone());
        self.save()?;
        // A physical monitor may return while the IDD monitor is arriving.
        // Preserve its current layout instead of applying the earlier empty one.
        let mut desired = Topology::query(true)?.snapshot()?;
        desired.place_virtual(&target.identity, &spec)?;
        ensure!(
            lease.requested(),
            "{}",
            t().features.screen_operation_cancelled
        );
        self.intend_layout(&desired)?;
        // Windows attaches a new monitor by itself as well (for example as a
        // clone of the primary), which leaves its own path unavailable for a
        // moment. Applying the layout undoes that; the next attempt places it.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            ensure!(
                lease.requested(),
                "{}",
                t().features.screen_operation_cancelled
            );
            let missing = Topology::apply(&desired)?;
            if !missing.contains(&target.identity) {
                break;
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "{}",
                t().features.screen_virtual_not_in_layout
            );
            tracing::debug!("new virtual display not yet available to the layout; retrying");
            std::thread::sleep(Duration::from_millis(200));
        }
        // Windows activates the new path shortly after the layout returns.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            ensure!(
                lease.requested(),
                "{}",
                t().features.screen_operation_cancelled
            );
            match target.revalidate() {
                Ok(current) if current.active => break,
                current => ensure!(
                    std::time::Instant::now() < deadline,
                    "{}",
                    (t().features.screen_virtual_not_enabled)(&current.map_or_else(
                        |e| format!("{e:#}"),
                        |_| t().features.screen_not_active.into()
                    ))
                ),
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        tracing::info!(identity = %target.identity, "virtual display active");
        if spec.dpi > 0 {
            self.intend_dpi(&target.identity, spec.dpi)?;
            target.set_dpi(spec.dpi, || lease.requested())?;
        }
        if super_screen {
            let layout = desired.into_exclusive()?;
            ensure!(
                lease.requested(),
                "{}",
                t().features.screen_operation_cancelled
            );
            self.intend_layout(&layout)?;
            Topology::apply(&layout)?;
        }
        self.applied()?;
        let mut screen = find_screen(&target.identity)?;
        screen.id = display::source_id(&spec.source_key())?;
        screen.render_adapter = self.render_adapter;
        if spec.kind == Virtual::MANUAL {
            self.update_preferences()?;
        }
        Ok(screen)
    }
    fn resize_virtual(
        &mut self,
        identity: String,
        width: u32,
        height: u32,
        dpi: u32,
        lease: &Lease,
    ) -> Result<capture::Screen> {
        validate_modes(&[(width, height)])?;
        let index = self.journal.owned_index(&identity)?;
        let original = self.journal.owned[index].clone();
        let before = Topology::query(true)?.snapshot()?;
        let before_dpi = current_dpi()?;
        let target = Topology::query(false)?
            .targets()?
            .into_iter()
            .find(|t| t.identity == identity)
            .context(t().features.screen_virtual_disconnected)?;
        if target
            .modes
            .iter()
            .any(|m| m.width == width && m.height == height)
        {
            self.intend_mode(&identity, width, height)?;
            target.set_resolution(width, height, || lease.requested())?;
            if dpi > 0 {
                self.intend_dpi(&identity, dpi)?;
                target.set_dpi(dpi, || lease.requested())?;
            }
            self.applied()?;
            self.update_preferences()?;
            let mut screen = find_screen(&identity)?;
            screen.id = display::source_id(&original.source_key())?;
            screen.render_adapter = self.render_adapter;
            return Ok(screen);
        }
        let result = (|| -> Result<capture::Screen> {
            ensure!(
                lease.requested(),
                "{}",
                t().features.screen_operation_cancelled
            );
            self.save()?;
            remove_owned(&lock(&self.driver()?.driver), &original.guid)?;
            self.journal.owned.remove(index);
            let spec = original.recreated(width, height, dpi);
            let screen = self.create(spec, lease, false)?;
            self.restore_recreated_layout(&before, &identity, &screen, width, height)?;
            self.applied()?;
            self.update_preferences()?;
            Ok(screen)
        })();
        if result.is_err() && lease.requested() {
            let rollback = (|| -> Result<()> {
                remove_owned(&lock(&self.driver()?.driver), &original.guid)?;
                self.journal.owned.retain(|o| o.guid != original.guid);
                let mut spec = original.clone();
                spec.identity = None;
                let screen = self.create(spec, lease, false)?;
                self.restore_recreated_layout(
                    &before,
                    &identity,
                    &screen,
                    original.width,
                    original.height,
                )?;
                let dpi: Vec<_> = before_dpi
                    .into_iter()
                    .map(|(id, dpi)| {
                        if id == identity {
                            (screen.identity.clone().unwrap_or(id), dpi)
                        } else {
                            (id, dpi)
                        }
                    })
                    .collect();
                restore_dpi(&dpi)?;
                self.applied()?;
                self.update_preferences()
            })();
            if let Err(error) = rollback {
                tracing::error!(%error,"virtual display resize rollback remains pending");
            }
        }
        result
    }
    fn restore_recreated_layout(
        &mut self,
        before: &SavedTopology,
        identity: &str,
        screen: &capture::Screen,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let next = screen
            .identity
            .as_ref()
            .context(t().features.screen_new_target_identity_missing)?;
        let layout = self.journal.recreated_layout(before, identity, next, width, height);
        self.intend_layout(&layout)?;
        Topology::apply(&layout)?;
        Ok(())
    }
    fn quit_super(&mut self) -> Result<()> {
        if let Some(layout) = self.journal.super_baseline.clone() {
            if !layout.targets.is_empty() {
                let restored = self.restore_layout(&layout, &self.journal.super_dpi, true)?;
                self.journal.restored_exclusive(&layout, &restored);
            }
            let guids: Vec<_> = self
                .journal
                .exclusive_outputs()
                .map(|o| o.guid.clone())
                .collect();
            for guid in &guids {
                lock(&self.driver()?.driver).remove(uuid::Uuid::parse_str(guid)?)?;
            }
            self.journal.finish_exclusive();
            self.applied()?;
        }
        Ok(())
    }
    fn cleanup(&mut self) -> Result<()> {
        if !self.dirty {
            self.driver.take();
            return Ok(());
        }
        let layout = self.restore_layout(&self.journal.baseline, &self.journal.dpi, false);
        match self.journal.cleanup_plan(
            layout.is_ok(),
            crate::platform::desktop_state::desktop_available,
            self.fallback_pin.is_some(),
        ) {
            Cleanup::Retry => return layout.map(drop),
            Cleanup::DetachAndRetry => {
                // Windows can remove the virtual outputs at the lock screen
                // even when it cannot yet restore the saved layout.
                let driver = self.driver()?.driver.clone();
                for owned in &self.journal.owned {
                    if let Err(error) = remove_owned(&lock(&driver), &owned.guid) {
                        tracing::warn!(%error, "virtual screen not removed on the lock screen");
                    }
                }
                self.journal.owned.clear();
                self.journal.super_baseline = None;
                self.save()?;
                return layout.map(drop);
            }
            Cleanup::EnsureFallback(leaving) => {
                fallback::ensure(self.fallback_driver()?, 1920, 1080, &leaving, false)?;
            }
            Cleanup::Finish => {}
        }
        if !self.journal.owned.is_empty() {
            let driver = self.driver()?.driver.clone();
            for owned in &self.journal.owned {
                remove_owned(&lock(&driver), &owned.guid)?;
            }
        }
        self.journal.owned.clear();
        self.journal.super_baseline = None;
        self.driver.take();
        self.dirty = false;
        self.journal.mode_changes = Vec::new();
        self.journal.desired = None;
        self.journal.desired_dpi.clear();
        match std::fs::remove_file(&self.path) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}
