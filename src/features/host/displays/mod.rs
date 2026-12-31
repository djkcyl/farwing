//! Session-owned display mutations. Native work is serialized and keeps its
//! recovery intent alive even if the awaiting RPC or connection is cancelled.
pub(crate) mod fallback;
mod initial;
pub(crate) mod recovery;
mod store;
pub(crate) fn transfer_preferences(to_service: bool) -> anyhow::Result<()> {
    store::transfer_preferences(to_service)
}
use super::{Lease, capture, lock};
use crate::platform::{
    display::{
        self,
        direct_display::{DirectContent, DirectDisplaySession, PhysicalTarget, TakeoverTier},
        topology::{SavedTarget, SavedTopology, Target, Topology},
        virtual_driver::Driver,
    },
    privacy_screen::ScreensaverBitmaps,
};
// 合成器那条路和 `topology::identity` / `output_name` 一样只在 Linux 上有：
// Windows 的输出是驱动管的，不需要（也没有）这层。
#[cfg(not(windows))]
use crate::platform::display::{compositor, topology};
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
use store::{Journal, Preference, Virtual};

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

/// 虚拟屏在 Linux 上不是「驱动里的一块显示器」，而是「一路 VKMS 连接器 + 合成器
/// 认下它」，所以刷新率由我们自己定；和 Windows 那条路（写死 144）保持一致，好让
/// 主控协商出来的码率在两边含义相同。
#[cfg(not(windows))]
const VIRTUAL_HZ: u32 = 144;

struct State {
    journal: Journal,
    path: PathBuf,
    preferences: Preference,
    has_saved_preferences: bool,
    preference_path: Option<PathBuf>,
    driver: Option<Heartbeat>,
    fallback_pin: Option<Driver>,
    render_adapter: Option<u64>,
    direct_display: Option<DirectDisplaySession>,
    privacy_bitmaps: ScreensaverBitmaps,
    dirty: bool,
    restoring: bool,
    /// Linux 上的虚拟屏：一条到 root 辅助程序的连接，连接在，租约就在。
    #[cfg(not(windows))]
    virtual_display: Option<crate::platform::virtual_display::Session>,
}
pub(crate) struct Session {
    lease: Lease,
    state: Arc<Mutex<State>>,
    closed: Arc<AtomicBool>,
}
impl Session {
    pub(crate) fn new(lease: Lease, remote: &str) -> Result<Arc<Self>> {
        ensure!(
            !lease.display_scope().is_empty() && lease.requested(),
            "被控显示许可不可用"
        );
        ensure!(remote.len() <= 256, "控制端标识无效");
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
        let has_saved_preferences = preferences.is_some();
        let mut preferences = preferences.unwrap_or_default();
        preferences.physical.clear();
        fallback::start_background();
        Ok(Arc::new(Self {
            lease,
            closed: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(State {
                path: root.join("recovery").join(format!("{token}.json")),
                journal: Journal {
                    recovery: Default::default(),
                    mode_changes: Some(Vec::new()),
                    owner_pid: std::process::id(),
                    owner_birth: display::recovery::current_birth()?,
                    retired: false,
                    token,
                    baseline: SavedTopology::default(),
                    dpi: Vec::new(),
                    owned: Vec::new(),
                    super_baseline: None,
                    super_dpi: Vec::new(),
                    enhanced_privacy_active: false,
                    privacy_baseline: None,
                    privacy_dpi: Vec::new(),
                    specialized_targets: Vec::new(),
                    applied: None,
                    desired: None,
                    applied_dpi: Vec::new(),
                    desired_dpi: Vec::new(),
                },
                preferences,
                has_saved_preferences,
                preference_path,
                driver: None,
                fallback_pin: None,
                render_adapter: None,
                direct_display: None,
                privacy_bitmaps: ScreensaverBitmaps::default(),
                dirty: false,
                restoring: false,
                #[cfg(not(windows))]
                virtual_display: None,
            })),
        }))
    }
    async fn run<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut State, &Lease) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        ensure!(
            !self.closed.load(Ordering::Acquire) && self.lease.requested(),
            "显示操作已取消"
        );
        let state = self.state.clone();
        let lease = self.lease.clone();
        let closed = self.closed.clone();
        let activity = crate::platform::host_service::activity::Work::new();
        crate::spawn_blocking_erased(move || {
            let _activity = activity;
            let _serial = display::recovery::Serial::acquire()?;
            let mut state = lock(&state);
            ensure!(
                lease.requested() && !closed.load(Ordering::Acquire),
                "显示操作已取消"
            );
            let result = action(&mut state, &lease);
            if !lease.requested() || closed.load(Ordering::Acquire) {
                if let Err(error) = state.cleanup() {
                    tracing::error!(%error,"cancelled display operation recovery failed");
                }
            }
            result
        })
        .await
        .context("显示工作线程中断")?
    }
    pub(crate) fn annotate(
        &self,
        screen: &mut capture::Screen,
        target: &mut Option<Target>,
    ) -> Result<(i32, i32)> {
        let state = lock(&self.state);
        // Linux 的拓扑分不出虚拟屏，兜底屏要靠进程里记着的 identity 认：认出来
        // 之后按 Windows 那套语义报成虚拟屏（kind 1），共享逻辑才走得到同一条路。
        #[cfg(not(windows))]
        if let Some(fallback) = fallback::identity()
            && screen.identity.as_deref() == Some(fallback.as_str())
            && let Some(target) = target.as_mut()
        {
            target.virtual_provider = Some(display::topology::VirtualProvider::OpenUuyc);
        }
        let Some(owned) = state
            .journal
            .owned
            .iter()
            .find(|o| o.identity.as_ref() == screen.identity.as_ref() && o.identity.is_some())
        else {
            return Ok((
                i32::from(
                    target
                        .as_ref()
                        .is_some_and(|t| t.virtual_provider.is_some()),
                ),
                state
                    .preferences
                    .physical
                    .iter()
                    .find(|p| screen.identity.as_deref() == Some(p.identity.as_str()))
                    .map_or(1, |p| p.resolution_type),
            ));
        };
        screen.id = display::source_id(&format!("openuuyc-virtual/{}", owned.guid))?;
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
        Ok((if owned.kind == 2 { 2 } else { 1 }, owned.resolution_type))
    }
    pub(crate) fn owns(&self, identity: &str) -> bool {
        lock(&self.state)
            .journal
            .owned
            .iter()
            .any(|o| o.identity.as_deref() == Some(identity))
    }
    pub(crate) fn observe_layout(&self, current: &SavedTopology) -> Result<()> {
        let mut state = lock(&self.state);
        let Some(changes) = state.journal.mode_changes.as_mut() else {
            return Ok(());
        };
        let before = changes.len();
        changes.retain(|c| {
            c.pending
                || recovery::same_target(
                    current.targets.iter().find(|t| t.identity == c.identity),
                    c.after.as_ref(),
                )
        });
        if changes.len() != before && state.dirty {
            tracing::info!("external display mode change released session restoration ownership");
            state.save()?;
        }
        Ok(())
    }
    /// Linux：虚拟屏由 root 辅助程序接一路 VKMS 连接器出来，分辨率交给合成器定。
    /// Windows 那套 RandR/驱动模型在这里没有对应的东西，所以整条路分开写，而不是
    /// 在中间塞条件分支。
    #[cfg(not(windows))]
    pub(crate) async fn create(&self, resolutions: Vec<(u32, u32)>) -> Result<capture::Screen> {
        ensure!(
            self.lease.display_expansion_allowed(),
            "本次会话不允许添加虚拟屏"
        );
        self.run(move |state, lease| {
            // 零输出时枚举会报错，而加虚拟屏正是为了这种机器，按空清单继续；但只
            // 在拓扑里确实一块启用的输出都没有时才这样，别的错误（比如连不上 X）
            // 照常报出来。
            let screens = match capture::screens() {
                Ok(screens) => screens,
                Err(error) => {
                    ensure!(
                        Topology::query(true)?.metadata()?.iter().all(|t| !t.active),
                        "{error:#}"
                    );
                    Vec::new()
                }
            };
            // 主控报的是它自己那块屏的尺寸；它没报就退回本机第一块屏的尺寸。
            let (width, height) = resolutions
                .first()
                .copied()
                .or_else(|| screens.first().map(|s| (s.width, s.height)))
                .unwrap_or((1920, 1080));
            let mut modes = resolutions;
            if modes.is_empty() {
                modes.push((width, height));
            }
            state.create_compositor(
                Virtual {
                    guid: uuid::Uuid::new_v4().to_string(),
                    identity: None,
                    width,
                    height,
                    hz: VIRTUAL_HZ,
                    dpi: 0,
                    kind: 1,
                    resolution_type: 1,
                    modes,
                    layout: None,
                },
                lease,
            )
        })
        .await
    }

    #[cfg(windows)]
    pub(crate) async fn create(&self, resolutions: Vec<(u32, u32)>) -> Result<capture::Screen> {
        ensure!(
            self.lease.display_expansion_allowed(),
            "本次会话不允许添加虚拟屏"
        );
        self.run(move |state, lease| {
            ensure!(
                state.journal.super_baseline.is_none(),
                "超级屏内不能添加扩展屏"
            );
            ensure!(
                !state.journal.enhanced_privacy_active,
                "关闭显示屏模式下不能添加扩展屏"
            );
            let screens = capture::screens()?;
            ensure!(
                screens.len() < 5
                    && state
                        .journal
                        .owned
                        .iter()
                        .filter(|o| matches!(o.kind, 1 | 3))
                        .count()
                        < 3,
                "显示器数量已达上限"
            );
            let primary = screens.iter().find(|s| s.primary).or(screens.first());
            let size = resolutions
                .first()
                .copied()
                .filter(|&(w, h)| (2..=16384).contains(&w) && (2..=16384).contains(&h))
                .unwrap_or_else(|| primary.map_or((1920, 1080), |s| (s.width, s.height)));
            let dpi = primary.and_then(|s| s.dpi_scale).unwrap_or(100);
            let mut modes = resolutions;
            modes.push(size);
            modes.sort_unstable();
            modes.dedup();
            validate_modes(&modes)?;
            let spec = Virtual {
                guid: uuid::Uuid::new_v4().to_string(),
                identity: None,
                width: size.0,
                height: size.1,
                hz: 144,
                dpi,
                kind: 1,
                resolution_type: 1,
                modes,
                layout: None,
            };
            state.create(spec, lease, false)
        })
        .await
    }
    /// Linux：撤一块虚拟屏就是让辅助程序断开那一路连接器，合成器会把它当成拔线。
    #[cfg(not(windows))]
    pub(crate) async fn remove(&self, identity: String) -> Result<()> {
        self.run(move |state, lease| {
            let index = state.owned_index(&identity)?;
            ensure!(
                matches!(state.journal.owned[index].kind, 1 | 3),
                "不能用删除扩展屏操作退出超级屏"
            );
            ensure!(lease.requested(), "显示操作已取消");
            // 辅助程序认的是连接器名，identity 只是我们这边的说法。
            state
                .virtual_display
                .as_mut()
                .context("虚拟显示器辅助程序不可用")?
                .remove(topology::output_name(&identity))?;
            // 和 Windows 一样：删掉自动建的那块屏就等于关掉「连接时自动建屏」，
            // 否则用户删完下次连接它又回来了。
            if state.journal.owned[index].kind == 3 {
                state.preferences.default_virtual = false;
            }
            state.journal.owned.remove(index);
            state.update_preferences()
        })
        .await
    }

    #[cfg(windows)]
    pub(crate) async fn remove(&self, identity: String) -> Result<()> {
        self.run(move |state, lease| {
            let index = state.owned_index(&identity)?;
            ensure!(
                matches!(state.journal.owned[index].kind, 1 | 3),
                "不能用删除扩展屏操作退出超级屏"
            );
            ensure!(lease.requested(), "显示操作已取消");
            state.save()?;
            let current = Topology::query(true)?.snapshot()?;
            if current.targets.len() == 1 && current.targets[0].identity == identity {
                ensure!(
                    !state.journal.enhanced_privacy_active,
                    "关闭显示屏模式下不能删除唯一活动虚拟屏"
                );
                if !state.journal.baseline.targets.is_empty() {
                    state.restore_initial_layout()?;
                }
            }
            let driver = state.driver()?.driver.clone();
            remove_owned(&lock(&driver), &state.journal.owned[index].guid)?;
            if state.journal.owned[index].kind == 3 {
                state.preferences.default_virtual = false;
            }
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
    #[cfg(windows)]
    pub(crate) async fn ensure_fallback(
        &self,
        previous: capture::Screen,
    ) -> Result<Option<capture::Screen>> {
        self.run(move |state, lease| {
            if state.journal.super_baseline.is_some() || !state.journal.owned.is_empty() {
                return Ok(None);
            }
            ensure!(lease.requested(), "显示操作已取消");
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
    /// Linux 的兜底屏不归驱动，归辅助程序那条连接：进程里留一块，连接断掉只是
    /// 放弃使用权。
    #[cfg(not(windows))]
    pub(crate) async fn ensure_fallback(
        &self,
        previous: capture::Screen,
    ) -> Result<Option<capture::Screen>> {
        self.run(move |state, lease| {
            if state.journal.super_baseline.is_some() || !state.journal.owned.is_empty() {
                return Ok(None);
            }
            ensure!(lease.requested(), "显示操作已取消");
            fallback::ensure(&state.journal.token, previous.width, previous.height, true)
        })
        .await
    }
    #[cfg(windows)]
    pub(crate) fn fallback_screen(&self) -> Result<Option<capture::Screen>> {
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
        match &state.fallback_pin {
            Some(driver) => fallback::screen(driver),
            None => Ok(None),
        }
    }
    #[cfg(not(windows))]
    pub(crate) fn fallback_screen(&self) -> Result<Option<capture::Screen>> {
        let screen = fallback::screen()?;
        if screen.is_some() {
            // 重连时兜底屏已经在了，不会再走 `ensure`，这里补上使用权。
            let token = lock(&self.state).journal.token.clone();
            fallback::claim(&token);
        }
        Ok(screen)
    }
    #[cfg(windows)]
    pub(crate) fn allows_fallback_retirement(&self) -> bool {
        let state = lock(&self.state);
        state.journal.owned.is_empty()
            && state.journal.super_baseline.is_none()
            && !state.journal.enhanced_privacy_active
            && state.fallback_pin.as_ref().is_some_and(|driver| {
                driver
                    .fallback_state()
                    .is_ok_and(|(_, users)| users <= u32::from(driver.owns_fallback_pin()))
            })
    }
    #[cfg(not(windows))]
    pub(crate) fn allows_fallback_retirement(&self) -> bool {
        let state = lock(&self.state);
        state.journal.owned.is_empty()
            && state.journal.super_baseline.is_none()
            && fallback::allows_retirement()
    }
    #[cfg(windows)]
    pub(crate) async fn retire_fallback(&self, replacement: String) -> Result<bool> {
        self.run(move |state, _| {
            if !state.journal.owned.is_empty()
                || state.journal.super_baseline.is_some()
                || state.journal.enhanced_privacy_active
            {
                return Ok(false);
            }
            let retiring = fallback::screen(state.fallback_driver()?)?.and_then(|s| s.identity);
            let removed = fallback::retire(state.fallback_driver()?, Some(&replacement))?;
            if removed {
                // A session that changed modes must not later restore the
                // fallback baseline after it has been deliberately retired.
                let available = Topology::query(false)?.metadata()?;
                state.journal.baseline.targets.retain(|old| {
                    retiring.as_deref() != Some(old.identity.as_str())
                        && available
                            .iter()
                            .any(|t| t.available && t.identity == old.identity)
                });
                if state.dirty {
                    state.save()?;
                }
            }
            Ok(removed)
        })
        .await
    }
    #[cfg(not(windows))]
    pub(crate) async fn retire_fallback(&self, replacement: String) -> Result<bool> {
        self.run(move |state, _| {
            if !state.journal.owned.is_empty() || state.journal.super_baseline.is_some() {
                return Ok(false);
            }
            let retiring = fallback::screen()?.and_then(|s| s.identity);
            let removed = fallback::retire(&replacement)?;
            if removed {
                // 回收之后不能再把兜底屏的旧布局当成要恢复的基线。
                let available = Topology::query(false)?.metadata()?;
                state.journal.baseline.targets.retain(|old| {
                    retiring.as_deref() != Some(old.identity.as_str())
                        && available
                            .iter()
                            .any(|t| t.available && t.identity == old.identity)
                });
                if state.dirty {
                    state.save()?;
                }
            }
            Ok(removed)
        })
        .await
    }
    /// Linux 还没有超级屏：它要先把本机的物理显示器让出来、再把一块虚拟屏铺满整个
    /// 桌面，而 Wayland 下「让出来」和「铺满」都要靠合成器，这两步都还没做。主控那
    /// 边因为 `capture_setting` 是一个整档、没法只开虚拟屏，所以会把这个按钮画出来，
    /// 点了就在这里带着原因失败。
    #[cfg(not(windows))]
    pub(crate) async fn enter_super(
        &self,
        _width: u32,
        _height: u32,
        _dpi: u32,
        _use_saved: bool,
    ) -> Result<capture::Screen> {
        anyhow::bail!("Linux 被控端暂不支持超级屏，请用扩展模式添加虚拟屏")
    }

    #[cfg(not(windows))]
    pub(crate) async fn quit_super(&self) -> Result<()> {
        anyhow::bail!("Linux 被控端暂不支持超级屏，请用扩展模式添加虚拟屏")
    }

    #[cfg(windows)]
    pub(crate) async fn enter_super(
        &self,
        width: u32,
        height: u32,
        dpi: u32,
        use_saved: bool,
    ) -> Result<capture::Screen> {
        self.run(move |state, lease| state.enter_super(width, height, dpi, use_saved, lease))
            .await
    }

    #[cfg(windows)]
    pub(crate) async fn quit_super(&self) -> Result<()> {
        let res = self.run(|state, _| state.quit_super(true)).await;
        if res.is_ok() && !self.is_enhanced_privacy_active() {
            self.lease.direct_display_status(Default::default());
        }
        res
    }
    pub(crate) fn is_enhanced_privacy_active(&self) -> bool {
        lock(&self.state).journal.enhanced_privacy_active
    }
    pub(crate) fn is_super_active(&self) -> bool {
        lock(&self.state).journal.super_baseline.is_some()
    }
    pub(crate) async fn enter_enhanced_privacy(&self, bitmaps: ScreensaverBitmaps) -> Result<()> {
        self.run(move |state, lease| state.enter_enhanced_privacy(lease, bitmaps))
            .await
    }
    pub(crate) fn update_privacy_bitmaps(&self, bitmaps: ScreensaverBitmaps) {
        let mut state = lock(&self.state);
        state.privacy_bitmaps = bitmaps.clone();
        if state.journal.enhanced_privacy_active
            && let Some(dd) = state.direct_display.as_ref()
        {
            dd.update_content(DirectContent::enhanced_privacy(bitmaps));
        }
    }
    pub(crate) async fn exit_enhanced_privacy(&self) -> Result<()> {
        let state = self.state.clone();
        let activity = crate::platform::host_service::activity::Work::new();
        let res = crate::spawn_blocking_erased(move || {
            let _activity = activity;
            let _serial = display::recovery::Serial::acquire()?;
            let mut state = lock(&state);
            state.exit_enhanced_privacy()
        })
        .await
        .context("关闭显示屏退出工作线程中断")?;
        if res.is_ok() && !self.is_super_active() {
            self.lease.direct_display_status(Default::default());
        }
        res
    }
    pub(crate) async fn resolution_choice(&self, identity: String, kind: i32) -> Result<()> {
        ensure!((2..=4).contains(&kind), "无效分辨率选择");
        self.run(move |state, _| {
            if let Some(owned) = state
                .journal
                .owned
                .iter_mut()
                .find(|o| o.identity.as_deref() == Some(identity.as_str()))
            {
                owned.resolution_type = kind;
                state.save()?;
                state.update_preferences()
            } else {
                state.remember_physical(&identity, Some(kind))
            }
        })
        .await
    }
    /// Linux：改分辨率分两种屏。
    ///
    /// 我们自己造的虚拟屏要让合成器现造一个模式（VKMS 的模式表里没有这个分辨率）；
    /// 物理显示器走共享的 RandR + journal 那条路，和 X11、Windows 一样——旧模式记进
    /// journal，会话结束时恢复。
    #[cfg(not(windows))]
    pub(crate) async fn set_resolution(
        &self,
        target: Target,
        width: u32,
        height: u32,
    ) -> Result<capture::Screen> {
        self.run(move |state, lease| {
            if let Ok(current) = find_screen(&target.identity)
                && (current.width, current.height) == (width, height)
            {
                return Ok(current);
            }
            ensure!(lease.requested(), "显示操作已取消");
            validate_modes(&[(width, height)])?;
            if state
                .journal
                .owned
                .iter()
                .any(|o| o.identity.as_deref() == Some(target.identity.as_str()))
            {
                return state.resize_virtual_compositor(&target.identity, width, height, lease);
            }
            // 兜底屏同样不在 VKMS 的模式表里，改尺寸要走合成器。
            if fallback::identity().as_deref() == Some(target.identity.as_str()) {
                ensure!(lease.requested(), "显示操作已取消");
                return fallback::resize(&target.identity, width, height);
            }
            state.begin()?;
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
            state.remember_physical(&target.identity, None)?;
            find_screen(&target.identity)
        })
        .await
    }

    #[cfg(windows)]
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
            if state
                .journal
                .owned
                .iter()
                .any(|o| o.identity.as_deref() == Some(target.identity.as_str()))
            {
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
            state.remember_physical(&target.identity, None)?;
            find_screen(&target.identity)
        })
        .await
    }
    /// Linux 上不报 DPI，主控也就不会给出这个选项；真收到了就直说做不到。
    #[cfg(not(windows))]
    pub(crate) async fn set_dpi(&self, _target: Target, _dpi: u32) -> Result<()> {
        anyhow::bail!("Linux 被控端不能改显示器的 DPI")
    }

    #[cfg(windows)]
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
            state.remember_physical(&target.identity, None)?;
            state.update_preferences()
        })
        .await
    }
    pub(crate) async fn close(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let state = self.state.clone();
        let activity = crate::platform::host_service::activity::Work::new();
        crate::spawn_blocking_erased(move || {
            let _activity = activity;
            recovery::close_owned(&state)
        })
        .await?
    }
    pub(crate) async fn rollback_preparation(&self) -> Result<()> {
        self.run(|state, _| state.cleanup()).await
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let state = self.state.clone();
        let activity = crate::platform::host_service::activity::Work::new();
        let _ = std::thread::Builder::new()
            .name("display-cleanup".into())
            .spawn(move || -> Result<()> {
                let _activity = activity;
                if let Err(error) = recovery::close_owned(&state) {
                    tracing::error!(%error,"display recovery remains pending");
                }
                Ok(())
            });
    }
}

/// 在屏幕清单里找刚接上的那块虚拟输出。
///
/// 先按 identity 找；有的合成器会给 X11 的输出另起名字（GNOME 那边是 XWAYLAND*），
/// 那时按「创建之前没有、现在多了」认——这一刻清单里只可能多出刚接的这块。
#[cfg(not(windows))]
fn virtual_screen<'a>(
    screens: &'a [capture::Screen],
    identity: &str,
    before: &[String],
) -> Option<&'a capture::Screen> {
    screens
        .iter()
        .find(|s| s.identity.as_deref() == Some(identity))
        .or_else(|| {
            screens
                .iter()
                .find(|s| s.identity.as_ref().is_some_and(|id| !before.contains(id)))
        })
}

/// 等采集那边看见这块新屏。
///
/// 采集枚举的是合成器报出来的输出，而合成器要处理完热插拔才有它；中间这一小段空档里
/// 创建还不算成功，所以宁可在这里等，也不要先把一块还看不见的屏报给主控。
///
/// 辅助程序给的是连接器名，而屏幕清单里是平台自己的 identity（X11 下是
/// `x11/<输出名>`），两者不是一回事：拿连接器名去比 identity 会一直等不到，于是
/// 明明建出来了也报「没有出现在桌面里」。
#[cfg(not(windows))]
fn wait_for_screen(connector: &str, before: &[String], lease: &Lease) -> Result<capture::Screen> {
    let identity = topology::identity(connector);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        ensure!(lease.requested(), "显示操作已取消");
        // 合成器刚接上新输出时枚举本身也可能短暂失败，所以失败不算数，只看期限。
        if let Ok(screens) = capture::screens()
            && let Some(screen) = virtual_screen(&screens, &identity, before)
        {
            return Ok(screen.clone());
        }
        ensure!(
            std::time::Instant::now() < deadline,
            "虚拟显示器创建后没有出现在桌面里"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn validate_modes(modes: &[(u32, u32)]) -> Result<()> {
    ensure!(
        !modes.is_empty()
            && modes.len() <= 64
            && modes
                .iter()
                .all(|(w, h)| (2..=16384).contains(w) && (2..=16384).contains(h)),
        "无效虚拟显示模式"
    );
    Ok(())
}
fn remove_owned(driver: &Driver, guid: &str) -> Result<()> {
    match driver.remove(uuid::Uuid::parse_str(guid)?) {
        Ok(()) => Ok(()),
        Err(error) if display::virtual_driver::already_removed(&error) => Ok(()),
        Err(error) => Err(error),
    }
}
fn current_dpi() -> Result<Vec<(String, u32)>> {
    Ok(Topology::query_active_or_empty()?
        .metadata()?
        .into_iter()
        .filter_map(|t| t.dpi.map(|d| (t.identity, d.current)))
        .collect())
}
fn find_screen(identity: &str) -> Result<capture::Screen> {
    capture::screens()?
        .into_iter()
        .find(|s| s.identity.as_deref() == Some(identity))
        .context("显示目标尚未进入桌面")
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
    #[cfg(windows)]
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
            .context("常驻无屏显示需要安装或更新虚拟显示驱动")
    }
    fn enter_super(
        &mut self,
        width: u32,
        height: u32,
        dpi: u32,
        use_saved: bool,
        lease: &Lease,
    ) -> Result<capture::Screen> {
        let size = if use_saved {
            self.preferences.super_size.unwrap_or((width, height))
        } else {
            (width, height)
        };
        validate_modes(&[size])?;
        let dpi = if use_saved && self.preferences.super_dpi > 0 {
            self.preferences.super_dpi
        } else {
            dpi
        };
        if let Some(owned) = self.journal.owned.iter().find(|o| o.kind == 2).cloned() {
            return self.resize_virtual(
                owned.identity.context("超级屏尚未就绪")?,
                size.0,
                size.1,
                dpi,
                lease,
            );
        }
        self.begin()?;
        let super_topology = Topology::query_active_or_empty()?;
        let super_before = super_topology.snapshot()?;
        let super_before_meta = super_topology.metadata()?;
        self.journal.super_baseline = Some(super_before.clone());
        self.journal.super_dpi = current_dpi()?;
        self.save()?;
        let spec = Virtual {
            guid: uuid::Uuid::new_v4().to_string(),
            identity: None,
            width: size.0,
            height: size.1,
            hz: 144,
            dpi,
            kind: 2,
            resolution_type: if use_saved
                && (2..=4).contains(&self.preferences.super_resolution_type)
            {
                self.preferences.super_resolution_type
            } else {
                4
            },
            modes: vec![size],
            layout: None,
        };
        let screen = match self.create(spec, lease, true) {
            Ok(screen) => screen,
            Err(error) => {
                if !self.journal.owned.iter().any(|o| o.kind == 2) {
                    self.journal.super_baseline = None;
                    self.journal.super_dpi.clear();
                    if let Err(save) = self.save() {
                        tracing::error!(%save,"failed to update display rollback record");
                    }
                }
                return Err(error);
            }
        };
        if self.journal.enhanced_privacy_active {
            // V2 (kind=2) now owns the virtual-only topology; clean up any earlier
            // kind=4 privacy virtual displays so a later quit_super never orphans them.
            let stale_privacy: Vec<_> = self
                .journal
                .owned
                .iter()
                .filter(|o| o.kind == 4)
                .cloned()
                .collect();
            if !stale_privacy.is_empty()
                && let Ok(hb) = self.driver()
            {
                let driver = hb.driver.clone();
                for owned in &stale_privacy {
                    if remove_owned(&lock(&driver), &owned.guid).is_ok() {
                        self.journal.owned.retain(|o| o.guid != owned.guid);
                    }
                }
                let _ = self.save();
            }
        }
        let dd_content = if self.journal.enhanced_privacy_active {
            DirectContent::enhanced_privacy(self.privacy_bitmaps.clone())
        } else {
            DirectContent::SuperScreen
        };
        self.start_or_update_direct_display(
            &super_before,
            &super_before_meta,
            dd_content,
            Some(lease),
        );
        self.preferences.super_enabled = true;
        self.preferences.super_size = Some(size);
        self.preferences.super_dpi = screen.dpi_scale.unwrap_or(dpi);
        self.save_preferences()?;
        Ok(screen)
    }
    fn begin(&mut self) -> Result<()> {
        if !self.dirty {
            self.journal.baseline = Topology::query_active_or_empty()?.snapshot()?;
            self.journal.dpi = current_dpi()?;
            self.journal.applied = Some(self.journal.baseline.clone());
            self.journal.applied_dpi = self.journal.dpi.clone();
            self.save()?;
            if let Err(error) = if crate::platform::host_service::resident::is_owner() {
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
            let mut saved = self.preferences.clone();
            saved.physical.clear();
            store::write(path, &saved)?;
        }
        Ok(())
    }
    fn update_preferences(&mut self) -> Result<()> {
        if self.restoring {
            return Ok(());
        }
        self.preferences.manual = self
            .journal
            .owned
            .iter()
            .filter(|o| o.kind == 1)
            .cloned()
            .collect();
        if let Some(super_screen) = self.journal.owned.iter().find(|o| o.kind == 2) {
            self.preferences.super_size = Some((super_screen.width, super_screen.height));
            self.preferences.super_dpi = super_screen.dpi;
            self.preferences.super_resolution_type = super_screen.resolution_type;
        }
        self.save_preferences()
    }
    fn remember_physical(&mut self, identity: &str, choice: Option<i32>) -> Result<()> {
        if self.restoring
            || self
                .journal
                .owned
                .iter()
                .any(|o| o.identity.as_deref() == Some(identity))
        {
            return Ok(());
        }
        let resolution_type = choice.unwrap_or_else(|| {
            self.preferences
                .physical
                .iter()
                .find(|p| p.identity == identity)
                .map_or(1, |p| p.resolution_type)
        });
        self.preferences.physical.retain(|p| p.identity != identity);
        self.preferences.physical.push(store::Physical {
            identity: identity.into(),
            resolution_type,
        });
        Ok(())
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
        for owned in &mut self.journal.owned {
            if let Some(target) = snapshot
                .targets
                .iter()
                .find(|t| owned.identity.as_deref() == Some(t.identity.as_str()))
            {
                owned.layout = Some(target.clone());
                owned.width = target.width;
                owned.height = target.height;
                if let Some((_, value)) = dpi
                    .iter()
                    .find(|(id, _)| owned.identity.as_deref() == Some(id.as_str()))
                {
                    owned.dpi = *value;
                }
            }
        }
        if let Some(changes) = self.journal.mode_changes.as_mut() {
            for change in changes.iter_mut().filter(|c| c.pending) {
                let observed = snapshot
                    .targets
                    .iter()
                    .find(|t| t.identity == change.identity);
                if let (Some(expected), Some(observed)) = (&change.after, observed) {
                    if (
                        expected.width,
                        expected.height,
                        expected.left,
                        expected.top,
                        expected.rotation,
                    ) == (
                        observed.width,
                        observed.height,
                        observed.left,
                        observed.top,
                        observed.rotation,
                    ) {
                        change.after = Some(observed.clone());
                    }
                }
                change.pending = false;
            }
            let preserve_owned_disabled =
                self.journal.super_baseline.is_some() || self.journal.enhanced_privacy_active;
            let owned_ids: Vec<&str> = self
                .journal
                .owned
                .iter()
                .filter_map(|o| o.identity.as_deref())
                .collect();
            changes.retain(|c| {
                !recovery::same_target(c.before.as_ref(), c.after.as_ref())
                    || (preserve_owned_disabled
                        && c.before.is_none()
                        && c.after.is_none()
                        && owned_ids.contains(&c.identity.as_str()))
            });
        }
        // Observation is not ownership: unrelated game/local changes must not
        // become our expected modes merely because another operation completed.
        if self.journal.desired.is_some() {
            self.journal.applied = Some(snapshot);
        }
        for (id, expected) in &self.journal.desired_dpi {
            if let Some(value) = dpi
                .iter()
                .find(|(key, value)| key == id && value == expected)
            {
                self.journal.applied_dpi.retain(|(key, _)| key != id);
                self.journal.applied_dpi.push(value.clone());
            }
        }
        self.journal.desired = None;
        self.journal.desired_dpi.clear();
        self.save()
    }
    fn driver(&mut self) -> Result<&Heartbeat> {
        if self.driver.is_none() {
            let instance = Driver::device_instance()?;
            #[cfg(windows)]
            let fallback_output = self
                .fallback_driver()
                .ok()
                .and_then(|d| d.fallback().ok().flatten());
            #[cfg(not(windows))]
            let fallback_output: Option<crate::platform::display::topology::Target> = None;
            let targets = Topology::query(false)?.metadata()?;
            for target in targets.iter().filter(|t| t.available) {
                ensure!(!target.adapter_path.is_empty(), "无法核实显示器的驱动归属");
                let path = target
                    .adapter_path
                    .trim_start_matches(r"\\?\")
                    .trim_start_matches(r"\??\");
                let owner = path.split("#{").next().unwrap_or(path).replace('#', r"\");
                ensure!(
                    owner != instance
                        || fallback_output.as_ref().is_some_and(
                            |o| o.adapter == target.adapter && o.target == target.target
                        )
                        || self
                            .journal
                            .owned
                            .iter()
                            .any(|o| o.identity.as_deref() == Some(target.identity.as_str())),
                    "虚拟显示驱动已有其他程序创建的显示器"
                );
            }
            self.driver = Some(Heartbeat::open()?);
            if let Some(adapter) = capture::encoding_adapters()?.first() {
                // Reasserting the render adapter can disturb a live fallback.
                // All displays on our adapter already share its selected GPU.
                if !targets.iter().any(|t| {
                    t.available
                        && t.virtual_provider == Some(display::topology::VirtualProvider::OpenUuyc)
                }) {
                    lock(&self.driver.as_ref().unwrap().driver).render_adapter(adapter.luid)?;
                }
                self.render_adapter = Some(adapter.luid);
            }
        }
        Ok(self.driver.as_ref().unwrap())
    }
    fn owned_index(&self, identity: &str) -> Result<usize> {
        self.journal
            .owned
            .iter()
            .position(|o| o.identity.as_deref() == Some(identity))
            .context("不是本次会话创建的虚拟显示器")
    }
    /// 到辅助程序的连接按需建立：没人加虚拟屏就不该去惊动一个 root 服务。
    #[cfg(not(windows))]
    fn virtual_display(&mut self) -> Result<&mut crate::platform::virtual_display::Session> {
        if self.virtual_display.is_none() {
            self.virtual_display = Some(crate::platform::virtual_display::Session::open()?);
        }
        Ok(self
            .virtual_display
            .as_mut()
            .context("虚拟显示器辅助程序不可用")?)
    }

    /// 重建上次连接时保存下来的虚拟屏。
    ///
    /// Linux 上重建失败只是少一块屏。这块屏可能依赖辅助程序、内核模块或者当时那个
    /// 合成器，任何一个变了都会建不出来——在 niri 里加过屏、下次从 GNOME 登录，或者
    /// 辅助程序的服务被停了，都会走到这里。为它把整次连接废掉的话，这台机器就再也
    /// 连不上了，直到用户自己去删偏好文件。所以记一条警告、跳过，退回物理屏继续连。
    #[cfg(not(windows))]
    fn restore_virtual(&mut self, spec: Virtual, lease: &Lease) -> Result<()> {
        let guid = spec.guid.clone();
        let result = validate_modes(&[(spec.width, spec.height)])
            .and_then(|()| self.create(spec, lease, false))
            .map(|_| ());
        if let Err(error) = result {
            tracing::warn!(
                error = %format!("{error:#}"),
                guid,
                "重建保存的虚拟屏失败，跳过它继续连接"
            );
        }
        Ok(())
    }

    /// Windows 上虚拟屏驱动是装好的，建不出来说明环境真的坏了，照旧报错。
    #[cfg(windows)]
    fn restore_virtual(&mut self, spec: Virtual, lease: &Lease) -> Result<()> {
        validate_modes(&[(spec.width, spec.height)])?;
        self.create(spec, lease, false)?;
        Ok(())
    }

    /// 走合成器的那条虚拟屏创建路径。
    ///
    /// 和 [`Self::create`] 的区别不只是实现：这里没有基线拓扑要记、没有布局要算，
    /// 因为合成器会自己把新输出摆在空位上，而 Wayland 下那些 RandR 写入本来就是
    /// 空动作。真正要做的只有三件——租一路连接器、等采集那边看见它、把它记进
    /// `journal.owned`（`annotate` 靠它把这块屏报成虚拟屏并挂上 `openuuyc-virtual`
    /// 这个身份）。
    #[cfg(not(windows))]
    fn create_compositor(&mut self, spec: Virtual, lease: &Lease) -> Result<capture::Screen> {
        ensure!(
            self.journal.super_baseline.is_none(),
            "超级屏内不能添加扩展屏"
        );
        // 合成器接不住就别去惊动内核：接上连接器会让它收到一次热插拔、本机屏幕布局
        // 跳一下，发现接管不了再拔掉又跳一下。
        compositor::ensure_available()?;
        // 辅助程序重启过的话，旧连接上的屏已经没了；先把它们从记账里去掉，不然它们
        // 占着下面「最多 3 块」的名额。
        self.forget_lost_virtual()?;
        let (width, height) = (spec.width, spec.height);
        validate_modes(&[(width, height)])?;
        let screens = match capture::screens() {
            Ok(screens) => screens,
            Err(error) => {
                // 零输出时枚举会报错（「一块屏都没有」），而那正是可以加虚拟屏的
                // 状态；真的连不上 X11 时这个 query 会给出原因。
                ensure!(
                    Topology::query(true)?.metadata()?.iter().all(|t| !t.active),
                    "{error:#}"
                );
                Vec::new()
            }
        };
        let before: Vec<String> = screens.iter().filter_map(|s| s.identity.clone()).collect();
        ensure!(
            screens.len() < 5
                && self
                    .journal
                    .owned
                    .iter()
                    .filter(|o| matches!(o.kind, 1 | 3))
                    .count()
                    < 3,
            "显示器数量已达上限"
        );
        ensure!(lease.requested(), "显示操作已取消");

        // 先接连接器、再记账、最后等采集看见它：记账放中间，是因为连接器一接上合成器
        // 那边就多了一块屏，采集随时可能把它报上去，那时候它得已经是「我们造的」。
        let connector = self.virtual_display()?.create(width, height, spec.hz)?;
        let guid = spec.guid.clone();
        // 日志里记的是平台的 identity 而不是连接器名：owns、恢复、首屏选择比的都是
        // identity，只有跟辅助程序打交道时才换回连接器名（`topology::output_name`）。
        let identity = topology::identity(&connector);
        self.journal.owned.push(Virtual {
            guid: guid.clone(),
            identity: Some(identity.clone()),
            width,
            height,
            hz: spec.hz,
            dpi: spec.dpi,
            kind: spec.kind,
            // 主控给的那几项都原样留着：重建保存下来的屏时，报回去的得和上次一样，
            // 尤其是 guid——屏幕 id 是从它算出来的，每次换一个主控那边就对不上了。
            resolution_type: spec.resolution_type,
            modes: if spec.modes.is_empty() {
                vec![(width, height)]
            } else {
                spec.modes.clone()
            },
            layout: None,
        });
        let mut screen = match wait_for_screen(&connector, &before, lease) {
            Ok(screen) => screen,
            Err(error) => {
                self.journal
                    .owned
                    .retain(|o| o.identity.as_deref() != Some(identity.as_str()));
                if let Err(rollback) = self.virtual_display().and_then(|s| s.remove(&connector)) {
                    tracing::error!(%rollback, connector, "虚拟屏回滚失败");
                }
                return Err(error);
            }
        };
        self.update_preferences()?;
        tracing::info!(connector, width, height, "虚拟屏已加入");
        screen.id = display::source_id(&format!("openuuyc-virtual/{guid}"))?;
        screen.render_adapter = self.render_adapter;
        Ok(screen)
    }

    /// 辅助程序已经收回的虚拟屏（它重启过，旧连接上的租约就都没了），不再记在本次
    /// 会话名下。
    #[cfg(not(windows))]
    fn forget_lost_virtual(&mut self) -> Result<()> {
        let Some(session) = self.virtual_display.as_mut() else {
            return Ok(());
        };
        let lost: Vec<String> = session
            .sync()?
            .iter()
            .map(|connector| topology::identity(connector))
            .collect();
        if lost.is_empty() {
            return Ok(());
        }
        tracing::warn!(?lost, "这些虚拟屏已被辅助程序收回，不再记在本次会话名下");
        self.journal
            .owned
            .retain(|o| !o.identity.as_ref().is_some_and(|id| lost.contains(id)));
        Ok(())
    }

    /// 把一块我们自己造的虚拟屏切到另一个分辨率。
    ///
    /// 不能走物理屏那条 RandR 路：VKMS 的模式表里没有这个分辨率，只能让合成器现造。
    #[cfg(not(windows))]
    fn resize_virtual_compositor(
        &mut self,
        identity: &str,
        width: u32,
        height: u32,
        lease: &Lease,
    ) -> Result<capture::Screen> {
        let index = self.owned_index(identity)?;
        let hz = self.journal.owned[index].hz;
        // 合成器认的是输出名（连接器名），不是屏幕清单里的 identity。
        compositor::set_mode(topology::output_name(identity), width, height, Some(hz))?;
        // 合成器说成功不等于显示器真的换了模式，所以只认观察到的尺寸。等不到就是
        // 失败——这比让主控以为切成功了要好。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            ensure!(lease.requested(), "显示操作已取消");
            if let Ok(screen) = find_screen(identity)
                && (screen.width, screen.height) == (width, height)
            {
                let record = &mut self.journal.owned[index];
                record.width = width;
                record.height = height;
                if !record.modes.contains(&(width, height)) {
                    record.modes.push((width, height));
                }
                // 和 Windows 一样把新尺寸留下来：下次连接重建这块屏时用的就是它。
                self.update_preferences()?;
                return Ok(screen);
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "显示器没有切到请求的分辨率"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn create(
        &mut self,
        spec: Virtual,
        lease: &Lease,
        super_screen: bool,
    ) -> Result<capture::Screen> {
        // 虚拟屏在 Linux 上走的不是驱动模型（见 create_compositor）。这里也要管住，
        // 因为「连接时就带一块虚拟屏」是从 initial.rs 直接调到这里来的，那一路的
        // kind 是 3（1 是会话里手动加的，3 是连接时自动加的）。
        #[cfg(not(windows))]
        if matches!(spec.kind, 1 | 3) {
            // 「只用虚拟屏启动」在 Linux 上还没有可写的路径：它要求合成器把物理输出
            // 全部关掉，那是每个合成器一套接口。主控这次明确要的话，`prepare` 已经带着
            // 原因失败了；走到这里的只剩本机存下来的偏好，那就如实说一声、把原来的
            // 显示器留着——至少别让人以为桌面被换掉了。
            if super_screen {
                tracing::warn!("Linux 被控端不支持「只用虚拟屏启动」，物理显示器会保留");
            }
            return self.create_compositor(spec, lease);
        }
        let before = Topology::query_active_or_empty()?.snapshot()?;
        let dpi = current_dpi()?;
        let preferences = self.preferences.clone();
        let guid = spec.guid.clone();
        let result = self.create_inner(spec, lease, super_screen);
        if result.is_err() && self.journal.owned.iter().any(|o| o.guid == guid) {
            let recovery = (|| -> Result<()> {
                if !before.targets.is_empty() {
                    before.apply()?;
                    restore_dpi(&dpi)?;
                }
                let driver = self.driver()?.driver.clone();
                remove_owned(&lock(&driver), &guid)?;
                self.journal.owned.retain(|o| o.guid != guid);
                self.preferences = preferences;
                self.save_preferences()?;
                self.applied()
            })();
            if let Err(error) = recovery {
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
        ensure!(lease.requested(), "显示操作已取消");
        let output = lock(&driver).add(
            uuid::Uuid::parse_str(&spec.guid)?,
            spec.width,
            spec.height,
            spec.hz,
        )?;
        // Monitor arrival and activation are separate from the IOCTL result.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let target = loop {
            ensure!(lease.requested(), "显示操作已取消");
            match Topology::query(false).and_then(|t| t.metadata()) {
                Ok(targets) => {
                    if let Some(target) = targets
                        .into_iter()
                        .find(|t| t.adapter == output.adapter && t.target == output.target)
                    {
                        break target;
                    }
                }
                Err(error) if display::topology::is_gen_failure(&error) => {}
                Err(error) => return Err(error),
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "虚拟显示器创建后未出现"
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        self.journal.owned[index].identity = Some(target.identity.clone());
        self.save()?;
        // A physical monitor may return while the IDD monitor is arriving.
        // Preserve its current layout instead of applying the earlier empty one.
        let mut before = Topology::query_active_or_empty()?.snapshot()?;
        before.targets.retain(|t| t.identity != target.identity);
        let default_left = before
            .targets
            .iter()
            .map(|t| i64::from(t.left) + i64::from(t.width))
            .max()
            .unwrap_or(0);
        let (left, top) = spec
            .layout
            .as_ref()
            .filter(|layout| {
                !before.targets.iter().any(|old| {
                    i64::from(layout.left) < i64::from(old.left) + i64::from(old.width)
                        && i64::from(old.left) < i64::from(layout.left) + i64::from(spec.width)
                        && i64::from(layout.top) < i64::from(old.top) + i64::from(old.height)
                        && i64::from(old.top) < i64::from(layout.top) + i64::from(spec.height)
                })
            })
            .map_or((default_left, 0), |layout| {
                (i64::from(layout.left), layout.top)
            });
        let mut desired = before;
        desired.targets.push(SavedTarget {
            identity: target.identity.clone(),
            source_group: format!("virtual/{}", spec.guid),
            left: i32::try_from(left)?,
            top,
            width: spec.width,
            height: spec.height,
            rotation: 1,
            refresh_numerator: spec.hz,
            refresh_denominator: 1,
            scan_line_ordering: 1,
        });
        ensure!(lease.requested(), "显示操作已取消");
        self.intend_layout(&desired)?;
        desired.apply()?;
        if spec.dpi > 0 {
            self.intend_dpi(&target.identity, spec.dpi)?;
            target.set_dpi(spec.dpi, || lease.requested())?;
        }
        if super_screen {
            let mut only = desired.targets.last().cloned().context("缺少超级屏布局")?;
            only.left = 0;
            only.top = 0;
            ensure!(lease.requested(), "显示操作已取消");
            let layout = SavedTopology {
                targets: vec![only],
            };
            self.intend_layout(&layout)?;
            layout.apply()?;
        }
        self.applied()?;
        let mut screen = find_screen(&target.identity)?;
        screen.id = display::source_id(&format!("openuuyc-virtual/{}", spec.guid))?;
        screen.render_adapter = self.render_adapter;
        if spec.kind == 1 {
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
        let index = self.owned_index(&identity)?;
        let original = self.journal.owned[index].clone();
        let before = Topology::query(true)?.snapshot()?;
        let before_dpi = current_dpi()?;
        let target = Topology::query(false)?
            .targets()?
            .into_iter()
            .find(|t| t.identity == identity)
            .context("虚拟屏已断开")?;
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
            screen.id = display::source_id(&format!("openuuyc-virtual/{}", original.guid))?;
            screen.render_adapter = self.render_adapter;
            return Ok(screen);
        }
        let prev_super_baseline = self.journal.super_baseline.clone();
        let prev_privacy_baseline = self.journal.privacy_baseline.clone();
        let keep_alive = self.journal.enhanced_privacy_active
            || self.journal.super_baseline.is_some()
            || before.targets.len() <= 1;
        let new_guid = if keep_alive {
            uuid::Uuid::new_v4().to_string()
        } else {
            original.guid.clone()
        };
        let mut old_removed = false;
        let result = (|| -> Result<capture::Screen> {
            ensure!(lease.requested(), "显示操作已取消");
            self.save()?;
            if !keep_alive {
                remove_owned(&lock(&self.driver()?.driver), &original.guid)?;
                self.journal.owned.remove(index);
                old_removed = true;
            }
            let mut spec = original.clone();
            spec.guid = new_guid.clone();
            spec.identity = None;
            spec.width = width;
            spec.height = height;
            // A newly recreated monitor has a new recommended DPI range. No
            // explicit DPI request means let Windows choose its valid scale.
            spec.dpi = dpi;
            if !spec.modes.contains(&(width, height)) {
                spec.modes.push((width, height));
            }
            let screen = self.create(spec, lease, false)?;
            self.restore_recreated_layout(&before, &identity, &screen, width, height)?;
            self.applied()?;
            if keep_alive {
                // Only remove the old virtual monitor AFTER the new one is active and committed
                // so a failure in restore_recreated_layout/applied never leaves 0 virtual monitors.
                let drv = self.driver()?.driver.clone();
                if remove_owned(&lock(&drv), &original.guid).is_ok() {
                    self.journal.owned.retain(|o| o.guid != original.guid);
                    old_removed = true;
                    let _ = self.save();
                }
            }
            self.update_preferences()?;
            Ok(screen)
        })();
        if result.is_err() && lease.requested() {
            let rollback = (|| -> Result<()> {
                if keep_alive {
                    if old_removed {
                        // Old monitor was already removed after new_guid became active; keep new_guid alive!
                        let _ = self.save();
                        return Ok(());
                    }
                    // Restore original topology BEFORE removing new_guid so active displays never drop to 0.
                    self.journal.super_baseline = prev_super_baseline;
                    self.journal.privacy_baseline = prev_privacy_baseline;
                    let _ = apply_topology_with_retry(&before);
                    let _ = restore_dpi(&before_dpi);
                    if let Ok(hb) = self.driver() {
                        let drv = hb.driver.clone();
                        if self.journal.owned.iter().any(|o| o.guid == new_guid)
                            && remove_owned(&lock(&drv), &new_guid).is_ok()
                        {
                            self.journal.owned.retain(|o| o.guid != new_guid);
                        }
                    }
                    self.applied()?;
                    return Ok(());
                }
                self.journal.super_baseline = prev_super_baseline;
                self.journal.privacy_baseline = prev_privacy_baseline;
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
        let next = screen.identity.as_ref().context("缺少新目标身份")?;
        let mut layout = before.clone();
        if let Some(target) = layout.targets.iter_mut().find(|t| t.identity == identity) {
            target.identity = next.clone();
            target.width = width;
            target.height = height;
        }
        if let Some(saved) = self.journal.super_baseline.as_mut() {
            for target in &mut saved.targets {
                if target.identity == identity {
                    target.identity = next.clone();
                }
            }
        }
        if let Some(saved) = self.journal.privacy_baseline.as_mut() {
            for target in &mut saved.targets {
                if target.identity == identity {
                    target.identity = next.clone();
                }
            }
        }
        self.intend_layout(&layout)?;
        layout.apply()?;
        Ok(())
    }
    /// 只有 Windows 走得到：Linux 的 `Session::quit_super` 在更外层就带着原因拒绝了。
    #[cfg(windows)]
    fn quit_super(&mut self, explicit: bool) -> Result<()> {
        if let Some(layout) = self.journal.super_baseline.clone() {
            if self.journal.enhanced_privacy_active {
                // Enhanced privacy is still active: keep physical monitors disabled
                // by transferring super_baseline to privacy_baseline and converting
                // the virtual super monitor (kind 2) to a privacy monitor (kind 4).
                if self.journal.privacy_baseline.is_none() {
                    self.journal.privacy_baseline = Some(layout);
                    self.journal.privacy_dpi = self.journal.super_dpi.clone();
                }
                for owned in &mut self.journal.owned {
                    if owned.kind == 2 {
                        owned.kind = 4;
                    }
                }
                self.journal.super_baseline = None;
                self.journal.super_dpi.clear();
                self.save()?;
                if explicit {
                    self.preferences.super_enabled = false;
                    self.save_preferences()?;
                }
                return Ok(());
            }
            if let Err(error) = self.release_direct_display() {
                tracing::warn!(%error, "releasing direct display takeover before quitting super screen failed");
            }
            if !layout.targets.is_empty() {
                let dpi = self.journal.super_dpi.clone();
                let restored = self.restore_layout(&layout, &dpi, true)?;
                if let Some(changes) = self.journal.mode_changes.as_mut() {
                    for change in changes
                        .iter_mut()
                        .filter(|c| restored.contains(&c.identity))
                    {
                        change.after = layout
                            .targets
                            .iter()
                            .find(|t| t.identity == change.identity)
                            .cloned();
                        change.pending = false;
                    }
                    let preserve_owned_disabled = self.journal.super_baseline.is_some()
                        || self.journal.enhanced_privacy_active;
                    let owned_ids: Vec<&str> = self
                        .journal
                        .owned
                        .iter()
                        .filter_map(|o| o.identity.as_deref())
                        .collect();
                    changes.retain(|c| {
                        !recovery::same_target(c.before.as_ref(), c.after.as_ref())
                            || (preserve_owned_disabled
                                && c.before.is_none()
                                && c.after.is_none()
                                && owned_ids.contains(&c.identity.as_str()))
                    });
                }
            }
            let super_owned: Vec<_> = self
                .journal
                .owned
                .iter()
                .filter(|o| o.kind == 2)
                .cloned()
                .collect();
            let leaving: Vec<_> = super_owned
                .iter()
                .filter_map(|o| o.identity.clone())
                .collect();
            let needs_fallback = Topology::query(true)
                .and_then(|t| t.metadata())
                .map(|targets| {
                    !targets.iter().any(|t| {
                        t.available
                            && t.virtual_provider != Some(display::topology::VirtualProvider::Uu)
                            && !leaving.contains(&t.identity)
                    })
                })
                .unwrap_or(layout.targets.is_empty());
            if needs_fallback {
                let (w, h) = super_owned
                    .first()
                    .map_or((1920, 1080), |o| (o.width, o.height));
                if let Ok(driver) = self.fallback_driver() {
                    fallback::ensure(driver, w, h, &leaving, false)?;
                }
            }
            if !super_owned.is_empty() {
                let driver = self.driver()?.driver.clone();
                for owned in &super_owned {
                    remove_owned(&lock(&driver), &owned.guid)?;
                }
            }
            self.journal.owned.retain(|o| o.kind != 2);
            self.journal.super_baseline = None;
            self.journal.super_dpi.clear();
            self.applied()?;
        }
        if explicit {
            self.preferences.super_enabled = false;
            self.save_preferences()?;
        }
        Ok(())
    }
    fn start_or_update_direct_display(
        &mut self,
        baseline: &SavedTopology,
        baseline_meta: &[Target],
        content: DirectContent,
        lease: Option<&Lease>,
    ) {
        if let Some(dd) = self.direct_display.as_ref() {
            dd.update_content(content);
            return;
        }
        let physical_targets: Vec<PhysicalTarget> = baseline
            .targets
            .iter()
            .filter_map(|saved| {
                baseline_meta
                    .iter()
                    .find(|m| m.identity == saved.identity && m.virtual_provider.is_none())
                    .map(|m| PhysicalTarget {
                        identity: m.identity.clone(),
                        adapter: m.adapter,
                        target: m.target,
                    })
            })
            .collect();
        if physical_targets.is_empty() {
            return;
        }
        let path = self.path.clone();
        let journal = &mut self.journal;
        let outcome = DirectDisplaySession::try_acquire(&physical_targets, content, |spec| {
            journal.specialized_targets = spec.to_vec();
            store::write(&path, journal)
        });
        if let Some(session) = outcome.session {
            let tier = session.tier();
            let count = session.active_target_count();
            if tier != TakeoverTier::None {
                tracing::info!(
                    ?tier,
                    targets = count,
                    "physical display direct takeover engaged"
                );
                if let Some(lease) = lease {
                    let tier_num = match tier {
                        TakeoverTier::Tier1Specialization => 1,
                        TakeoverTier::None => 0,
                    };
                    lease.direct_display_status(super::access::DirectDisplayStatus {
                        tier: tier_num,
                        target_count: count as u32,
                        note: None,
                    });
                }
                self.direct_display = Some(session);
            }
        } else if let Some(lease) = lease {
            lease.direct_display_status(super::access::DirectDisplayStatus {
                tier: 0,
                target_count: 0,
                note: outcome.fallback_reason,
            });
        }
    }

    fn release_direct_display(&mut self) -> Result<()> {
        if let Some(mut dd) = self.direct_display.take() {
            match dd.release() {
                Ok(()) => {
                    self.journal.specialized_targets.clear();
                    if self.dirty {
                        let _ = self.save();
                    }
                    return Ok(());
                }
                Err(error) => {
                    return Err(recovery::incomplete(error));
                }
            }
        }
        if !self.journal.specialized_targets.is_empty() {
            display::direct_display::recover_persisted(&self.journal.specialized_targets)
                .map_err(recovery::incomplete)?;
            self.journal.specialized_targets.clear();
            if self.dirty {
                let _ = self.save();
            }
        }
        Ok(())
    }

    fn enter_enhanced_privacy(&mut self, lease: &Lease, bitmaps: ScreensaverBitmaps) -> Result<()> {
        #[cfg(not(windows))]
        {
            let _ = (lease, bitmaps);
            anyhow::bail!("Linux 被控端不支持「关闭显示屏」隐私模式：物理显示器无法独立下线并隔离");
        }
        #[cfg(windows)]
        {
            self.privacy_bitmaps = bitmaps.clone();
            if self.journal.enhanced_privacy_active {
                if let Some(dd) = self.direct_display.as_ref() {
                    dd.update_content(DirectContent::enhanced_privacy(bitmaps));
                }
                return Ok(());
            }
            if self.journal.super_baseline.is_some() {
                // Super screen already disabled all physical monitors and runs on a virtual display.
                self.journal.enhanced_privacy_active = true;
                self.save()?;
                if let Some(dd) = self.direct_display.as_ref() {
                    dd.update_content(DirectContent::enhanced_privacy(bitmaps));
                } else if let Some(baseline) = self.journal.super_baseline.clone()
                    && let Ok(meta) = Topology::query(false).and_then(|t| t.metadata())
                {
                    self.start_or_update_direct_display(
                        &baseline,
                        &meta,
                        DirectContent::enhanced_privacy(bitmaps),
                        Some(lease),
                    );
                }
                return Ok(());
            }
            let current = Topology::query(true)?.snapshot()?;
            ensure!(!current.targets.is_empty(), "当前没有可用的活动显示器");
            let meta = Topology::query(true)?.metadata()?;
            let is_openuuyc_virtual = |id: &str| {
                meta.iter().find(|m| m.identity == id).is_some_and(|m| {
                    m.virtual_provider == Some(display::topology::VirtualProvider::OpenUuyc)
                })
            };
            let has_non_openuuyc_display = current
                .targets
                .iter()
                .any(|t| !is_openuuyc_virtual(&t.identity));
            if !has_non_openuuyc_display {
                // Already running exclusively on OpenUUYC virtual display(s); nothing physical to disable.
                self.journal.enhanced_privacy_active = true;
                if self.dirty {
                    self.save()?;
                }
                return Ok(());
            }

            let before_dpi = current_dpi()?;
            self.begin()?;

            // Only reuse OpenUUYC-owned virtual displays (never unowned Official UU virtual displays).
            let mut virtual_targets: Vec<SavedTarget> = current
                .targets
                .iter()
                .filter(|t| is_openuuyc_virtual(&t.identity))
                .cloned()
                .collect();

            let mut created_privacy_guid: Option<String> = None;
            if virtual_targets.is_empty() {
                let screens = capture::screens()?;
                let primary = screens.iter().find(|s| s.primary).or(screens.first());
                let size = primary.map_or((1920, 1080), |s| (s.width, s.height));
                let dpi = primary.and_then(|s| s.dpi_scale).unwrap_or(100);
                let guid = uuid::Uuid::new_v4().to_string();
                let spec = Virtual {
                    guid: guid.clone(),
                    identity: None,
                    width: size.0,
                    height: size.1,
                    hz: 144,
                    dpi,
                    kind: 4,
                    resolution_type: 1,
                    modes: vec![size],
                    layout: None,
                };
                let screen = self.create(spec, lease, false)?;
                created_privacy_guid = Some(guid);
                let target_result = (|| -> Result<SavedTarget> {
                    let created_id = screen.identity.context("隐私虚拟屏缺少显示目标标识")?;
                    let after_create = Topology::query(true)?.snapshot()?;
                    let mut target = after_create
                        .targets
                        .into_iter()
                        .find(|t| t.identity == created_id)
                        .context("隐私虚拟屏尚未激活")?;
                    target.left = 0;
                    target.top = 0;
                    Ok(target)
                })();
                match target_result {
                    Ok(target) => virtual_targets.push(target),
                    Err(error) => {
                        if let Some(guid) = created_privacy_guid.as_deref()
                            && let Ok(hb) = self.driver()
                        {
                            let drv = hb.driver.clone();
                            if remove_owned(&lock(&drv), guid).is_ok() {
                                self.journal.owned.retain(|o| o.guid != guid);
                            }
                        }
                        let _ = self.applied();
                        return Err(error);
                    }
                }
            } else {
                // Pin persistent fallback driver if we are reusing the persistent fallback display
                // so `fallback::Maintainer::tick()` cannot retire it if a physical monitor hotplugs.
                if virtual_targets.iter().any(|vt| {
                    !self
                        .journal
                        .owned
                        .iter()
                        .any(|o| o.identity.as_deref() == Some(vt.identity.as_str()))
                }) {
                    let _ = self.fallback_driver();
                }
                // Re-anchor virtual targets so the first virtual display starts at (0, 0).
                let dx = virtual_targets[0].left;
                let dy = virtual_targets[0].top;
                for target in &mut virtual_targets {
                    target.left -= dx;
                    target.top -= dy;
                }
            }

            let virtual_only = SavedTopology {
                targets: virtual_targets,
            };
            let prev_mode_changes = self.journal.mode_changes.clone();
            let prev_desired = self.journal.desired.clone();

            let switch_result = (|| -> Result<()> {
                self.intend_layout(&virtual_only)?;
                self.journal.privacy_baseline = Some(current.clone());
                self.journal.privacy_dpi = before_dpi.clone();
                self.journal.enhanced_privacy_active = true;
                self.save()?;
                apply_topology_with_retry(&virtual_only)
            })();

            if let Err(error) = switch_result {
                tracing::warn!(%error, "enhanced privacy CCD switch failed; rolling back");
                let _ = apply_topology_with_retry(&current);
                let _ = restore_dpi(&before_dpi);
                if let Some(guid) = created_privacy_guid
                    && let Ok(hb) = self.driver()
                {
                    let drv = hb.driver.clone();
                    if remove_owned(&lock(&drv), &guid).is_ok() {
                        self.journal.owned.retain(|o| o.guid != guid);
                    }
                }
                self.journal.mode_changes = prev_mode_changes;
                self.journal.desired = prev_desired;
                self.journal.privacy_baseline = None;
                self.journal.privacy_dpi.clear();
                self.journal.enhanced_privacy_active = false;
                let _ = self.save();
                return Err(error);
            }
            self.applied()?;
            self.start_or_update_direct_display(
                &current,
                &meta,
                DirectContent::enhanced_privacy(bitmaps),
                Some(lease),
            );
            tracing::info!("host enhanced privacy screen enabled (physical monitors isolated)");
            Ok(())
        }
    }

    fn exit_enhanced_privacy(&mut self) -> Result<()> {
        if !self.journal.enhanced_privacy_active {
            return Ok(());
        }
        if self.journal.super_baseline.is_some() {
            // Super screen still owns the virtual-only topology; transfer privacy_baseline
            // (which holds the original physical monitors) into super_baseline if present,
            // and clean up any orphaned kind == 4 privacy virtual display.
            if let Some(privacy_base) = self.journal.privacy_baseline.take() {
                self.journal.super_baseline = Some(privacy_base);
                self.journal.super_dpi = std::mem::take(&mut self.journal.privacy_dpi);
            }
            let privacy_owned: Vec<_> = self
                .journal
                .owned
                .iter()
                .filter(|o| o.kind == 4)
                .cloned()
                .collect();
            if !privacy_owned.is_empty()
                && let Ok(hb) = self.driver()
            {
                let driver = hb.driver.clone();
                for owned in &privacy_owned {
                    if remove_owned(&lock(&driver), &owned.guid).is_ok() {
                        self.journal.owned.retain(|o| o.guid != owned.guid);
                    }
                }
            }
            self.journal.enhanced_privacy_active = false;
            let _ = self.save();
            if let Some(dd) = self.direct_display.as_ref() {
                dd.update_content(DirectContent::SuperScreen);
            }
            return Ok(());
        }

        if let Err(error) = self.release_direct_display() {
            tracing::warn!(%error, "releasing direct display takeover before exiting enhanced privacy failed");
        }

        let privacy_owned: Vec<_> = self
            .journal
            .owned
            .iter()
            .filter(|o| o.kind == 4)
            .cloned()
            .collect();
        let leaving: Vec<_> = privacy_owned
            .iter()
            .filter_map(|o| o.identity.clone())
            .collect();

        let mut restored_ok = true;
        let mut restore_err = None;
        if let Some(layout) = self.journal.privacy_baseline.clone() {
            let dpi = self.journal.privacy_dpi.clone();
            if let Err(error) = self.release_direct_display() {
                tracing::warn!(%error, "releasing direct display takeover before quitting super screen failed");
            }
            if !layout.targets.is_empty() {
                let mut last_err = None;
                for (attempt, delay_ms) in [0u64, 600, 1200].into_iter().enumerate() {
                    if delay_ms > 0 {
                        std::thread::sleep(Duration::from_millis(delay_ms));
                    }
                    match self.restore_layout(&layout, &dpi, true) {
                        Ok(restored) => {
                            if let Some(changes) = self.journal.mode_changes.as_mut() {
                                for change in changes
                                    .iter_mut()
                                    .filter(|c| restored.contains(&c.identity))
                                {
                                    change.after = layout
                                        .targets
                                        .iter()
                                        .find(|t| t.identity == change.identity)
                                        .cloned();
                                    change.pending = false;
                                }
                                changes.retain(|c| {
                                    !recovery::same_target(c.before.as_ref(), c.after.as_ref())
                                });
                            }
                            last_err = None;
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(attempt, %error, "enhanced privacy baseline restore retry");
                            last_err = Some(error);
                        }
                    }
                }
                if let Some(error) = last_err {
                    tracing::error!(%error, "enhanced privacy baseline restore failed; invoking physical monitor fallback");
                    if enable_all_physical_monitors_fallback(&leaving) {
                        // Verified at least one non-leaving physical/other display became active.
                        restored_ok = true;
                        restore_err = None;
                    } else {
                        restored_ok = false;
                        restore_err = Some(error);
                    }
                }
            }
        }

        if !restored_ok {
            // Physical monitors could NOT be re-enabled (e.g., transient Winlogon desktop or driver error).
            // Preserve enhanced_privacy_active, privacy_baseline, and kind == 4 virtual monitor for retry/cleanup!
            let _ = self.save();
            return Err(restore_err.unwrap_or_else(|| anyhow::anyhow!("无法恢复物理显示器")));
        }

        let has_replacement = Topology::query_active_or_empty()
            .and_then(|t| t.metadata())
            .map(|targets| {
                targets.iter().any(|t| {
                    t.available
                        && t.virtual_provider != Some(display::topology::VirtualProvider::Uu)
                        && !leaving.contains(&t.identity)
                })
            })
            .context("退出关闭显示屏前校验活动显示器失败")?;
        #[cfg(windows)]
        if !has_replacement {
            let (w, h) = privacy_owned
                .first()
                .map_or((1920, 1080), |o| (o.width, o.height));
            let driver = self.fallback_driver()?;
            fallback::ensure(driver, w, h, &leaving, false)?;
        }
        #[cfg(not(windows))]
        let _ = has_replacement;
        if !privacy_owned.is_empty()
            && let Ok(hb) = self.driver()
        {
            let driver = hb.driver.clone();
            for owned in &privacy_owned {
                if remove_owned(&lock(&driver), &owned.guid).is_ok() {
                    self.journal.owned.retain(|o| o.guid != owned.guid);
                } else {
                    tracing::warn!(guid = %owned.guid, "failed to remove privacy virtual display; retaining in journal");
                }
            }
        }
        self.journal.enhanced_privacy_active = false;
        self.journal.privacy_baseline = None;
        self.journal.privacy_dpi.clear();
        if self.dirty {
            let _ = self.applied();
        }
        tracing::info!("host enhanced privacy screen disabled (physical monitors restored)");
        Ok(())
    }

    fn cleanup(&mut self) -> Result<()> {
        // 虚拟屏和 X11 的布局恢复没关系，所以放在最前面：`dirty` 为假时下面会直接
        // 返回，而那些连接器还是得还回去。
        #[cfg(not(windows))]
        {
            // 先确认机器上还有别的屏，再把本次会话的虚拟屏还回去：它可能是拔掉物理
            // 屏之后唯一一块屏。查不到拓扑时不做兜底，也不拦着收尾。
            let no_other_display = !self.journal.owned.is_empty()
                && Topology::query(true)
                    .and_then(|topology| topology.metadata())
                    .is_ok_and(|targets| {
                        targets.iter().all(|t| {
                            !t.available
                                || !t.active
                                || t.virtual_provider
                                    == Some(display::topology::VirtualProvider::Uu)
                                || self
                                    .journal
                                    .owned
                                    .iter()
                                    .any(|o| o.identity.as_deref() == Some(t.identity.as_str()))
                        })
                    });
            if let Some(mut session) = self.virtual_display.take() {
                session.release_all();
            }
            // 退出时兜底屏随进程一起被收回，建了也白建，还会拖慢退出。
            if no_other_display
                && !fallback::is_exiting()
                && let Err(error) = fallback::ensure(&self.journal.token, 1920, 1080, false)
            {
                tracing::warn!(%error, "无屏兜底未能在归还虚拟屏之前建立");
            }
            // 兜底屏是机器所有的：连接结束只是放弃使用权，屏留着；没人连着时由后台
            // 维护在别的屏回来后收掉。
            fallback::release(&self.journal.token);
        }
        let dd_release_err = self.release_direct_display().err();
        if let Some(error) = &dd_release_err {
            tracing::error!(%error, "direct display recovery during cleanup failed");
        }
        if !self.dirty {
            self.journal.enhanced_privacy_active = false;
            self.journal.privacy_baseline = None;
            self.journal.privacy_dpi.clear();
            self.driver.take();
            if let Some(error) = dd_release_err {
                return Err(error);
            }
            return Ok(());
        }
        let disabled_physical =
            self.journal.enhanced_privacy_active || self.journal.super_baseline.is_some();
        let leaving: Vec<_> = self
            .journal
            .owned
            .iter()
            .filter_map(|o| o.identity.clone())
            .collect();
        let restore_error = self.restore_initial_layout().err();
        let fallback_ok = if restore_error.is_some() && disabled_physical {
            tracing::error!(
                "initial layout restore failed while physical monitors were disabled; forcing physical monitor recovery"
            );
            enable_all_physical_monitors_fallback(&leaving)
        } else {
            true
        };
        if disabled_physical && restore_error.is_some() && !fallback_ok {
            // Do NOT write permanent fallback.json or delete the sole active virtual display
            // while physical monitors remain disabled (e.g. Winlogon desktop); keep journal intact for recovery.
            let _ = self.save();
            return Err(restore_error.unwrap_or_else(|| anyhow::anyhow!("无法恢复物理显示器")));
        }
        #[cfg(windows)]
        if !self.journal.owned.is_empty() {
            let has_replacement = Topology::query(true)
                .and_then(|t| t.metadata())
                .map(|targets| {
                    targets.iter().any(|t| {
                        t.available
                            && t.virtual_provider != Some(display::topology::VirtualProvider::Uu)
                            && !leaving.contains(&t.identity)
                    })
                })
                .unwrap_or(false);
            if !has_replacement {
                // A manual/super screen may be the last output after the physical
                // monitor was unplugged. Establish the persistent replacement first;
                // if that fails, do NOT delete the sole active virtual display.
                let ensured = match self.fallback_driver() {
                    Ok(driver) => fallback::ensure(driver, 1920, 1080, &leaving, false),
                    Err(error) => Err(error),
                };
                if let Err(error) = ensured {
                    tracing::warn!(%error, "headless fallback ensure during cleanup failed; retaining virtual display");
                    let _ = self.save();
                    return Err(recovery::incomplete(format!(
                        "无其他可用显示器且无法建立兜底虚拟屏，暂不删除当前虚拟屏：{error:#}"
                    )));
                }
            }
            let driver = match self.driver() {
                Ok(hb) => hb.driver.clone(),
                Err(error) => {
                    let _ = self.save();
                    return Err(recovery::incomplete(format!(
                        "清理自有虚拟屏时无法打开驱动：{error:#}"
                    )));
                }
            };
            let mut remaining = Vec::new();
            let mut remove_error = None;
            for owned in std::mem::take(&mut self.journal.owned) {
                if remove_error.is_some() {
                    remaining.push(owned);
                    continue;
                }
                if let Err(error) = remove_owned(&lock(&driver), &owned.guid) {
                    remove_error = Some(error);
                    remaining.push(owned);
                }
            }
            self.journal.owned = remaining;
            if let Some(error) = remove_error {
                self.driver.take();
                let _ = self.save();
                return Err(recovery::incomplete(format!(
                    "清理自有虚拟屏未完成：{error:#}"
                )));
            }
        }
        self.journal.owned.clear();
        self.journal.super_baseline = None;
        self.journal.super_dpi.clear();
        self.preferences.physical.clear();
        self.driver.take();
        if let Some(error) = restore_error.or(dd_release_err) {
            if fallback_ok && self.journal.specialized_targets.is_empty() {
                self.journal.enhanced_privacy_active = false;
                self.journal.privacy_baseline = None;
                self.journal.privacy_dpi.clear();
            }
            let _ = self.save();
            return Err(error);
        }
        self.journal.enhanced_privacy_active = false;
        self.journal.privacy_baseline = None;
        self.journal.privacy_dpi.clear();
        self.dirty = false;
        self.journal.mode_changes = Some(Vec::new());
        self.journal.desired = None;
        self.journal.desired_dpi.clear();
        match std::fs::remove_file(&self.path) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        if let Some(parent) = self.path.parent() {
            let next_token = uuid::Uuid::new_v4().to_string();
            self.path = parent.join(format!("{next_token}.json"));
            self.journal.token = next_token;
        }
        Ok(())
    }
}

/// Applies a CCD topology with official-style backoff retries (0ms, 600ms, 1200ms)
/// to survive transient `ERROR_BAD_CONFIGURATION` / driver re-enumeration races.
fn apply_topology_with_retry(layout: &SavedTopology) -> Result<()> {
    let mut last_err = None;
    for delay_ms in [0u64, 600, 1200] {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        match layout.apply() {
            Ok(_) => return Ok(()),
            Err(error) => {
                tracing::warn!(delay_ms, %error, "SetDisplayConfig retry");
                last_err = Some(error);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("显示拓扑切换失败")))
}

/// Last-resort safety net matching official `enableAllPhysicalMonitors` (4 attempts):
/// re-enables extended/external/clone/internal displays via `SetDisplayConfig` and verifies via
/// `Topology::query(true)` that at least one non-leaving display actually became active.
#[cfg(windows)]
fn enable_all_physical_monitors_fallback(leaving: &[String]) -> bool {
    use windows::Win32::Devices::Display::{
        SDC_APPLY, SDC_TOPOLOGY_CLONE, SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_EXTERNAL,
        SDC_TOPOLOGY_INTERNAL, SetDisplayConfig,
    };
    let flags_list = [
        SDC_TOPOLOGY_EXTEND | SDC_APPLY,
        SDC_TOPOLOGY_EXTERNAL | SDC_APPLY,
        SDC_TOPOLOGY_CLONE | SDC_APPLY,
        SDC_TOPOLOGY_INTERNAL | SDC_APPLY,
    ];
    for (attempt, flags) in flags_list.into_iter().enumerate() {
        let code = unsafe { SetDisplayConfig(None, None, flags) };
        if code == 0 {
            let verified = Topology::query(true)
                .and_then(|t| t.metadata())
                .map(|targets| {
                    targets.iter().any(|t| {
                        t.available
                            && !matches!(
                                t.virtual_provider,
                                Some(
                                    display::topology::VirtualProvider::Uu
                                        | display::topology::VirtualProvider::OpenUuyc
                                )
                            )
                            && !leaving.contains(&t.identity)
                    })
                })
                .unwrap_or(false);
            if verified {
                tracing::info!(
                    attempt,
                    "emergency physical monitor fallback succeeded and verified"
                );
                return true;
            }
            tracing::warn!(
                attempt,
                "emergency physical monitor fallback returned 0 but no non-leaving display became active"
            );
        } else {
            tracing::warn!(
                attempt,
                code,
                "emergency physical monitor fallback attempt failed"
            );
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    false
}

#[cfg(not(windows))]
fn enable_all_physical_monitors_fallback(_leaving: &[String]) -> bool {
    false
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    fn screen(identity: &str) -> capture::Screen {
        capture::Screen {
            id: 0,
            device_name: identity.rsplit('/').next().unwrap_or(identity).to_owned(),
            display_name: identity.to_owned(),
            width: 1920,
            height: 1080,
            left: 0,
            top: 0,
            primary: false,
            fps: 60,
            dpi_scale: None,
            hdr: false,
            adapter: 0,
            render_adapter: None,
            identity: Some(identity.to_owned()),
        }
    }

    /// 虚拟屏在日志里记的是平台的 identity（`x11/Virtual-1`），而辅助程序给的是连接器名
    /// （`Virtual-1`）。拿连接器名直接去比 identity 的那版代码永远等不到，于是建出来了
    /// 也报「没有出现在桌面里」，主控收到 -1。
    #[test]
    fn the_new_virtual_output_is_found_by_identity_not_by_connector_name() {
        let disks = [screen("x11/DP-3"), screen("x11/Virtual-1")];
        let before = ["x11/DP-3".to_owned()];
        let found = virtual_screen(&disks, &topology::identity("Virtual-1"), &before).unwrap();
        assert_eq!(found.identity.as_deref(), Some("x11/Virtual-1"));
        // 名字对不上时（GNOME 给 X11 的输出起 XWAYLAND*）退回「比创建之前多出来的那块」。
        let disks = [screen("x11/DP-3"), screen("x11/XWAYLAND0")];
        let found = virtual_screen(&disks, &topology::identity("Virtual-1"), &before).unwrap();
        assert_eq!(found.identity.as_deref(), Some("x11/XWAYLAND0"));
        // 没有多出任何屏就是没找到，别把别的屏认成自己刚建的那块。
        let disks = [screen("x11/DP-3"), screen("x11/DP-1")];
        let before = ["x11/DP-3".to_owned(), "x11/DP-1".to_owned()];
        assert!(virtual_screen(&disks, &topology::identity("Virtual-1"), &before).is_none());
    }
}
