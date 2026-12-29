//! Capture handoff for the machine-owned headless display. The connection may
//! retire it only after a replacement produces frames; disconnect leaves it alive.
use super::*;
use crate::features::host::displays::fallback::{self, Role};
use crate::features::stream_control::wire::DisplayKind;
use crate::i18n::t;
use std::time::{Duration, Instant};

pub(super) fn same_source(a: &capture::Screen, b: &capture::Screen) -> bool {
    a.id == b.id && a.identity.is_some() && a.identity == b.identity
}

/// After a failed fallback, the next try (the topology may settle).
const RETRY: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct State {
    empty_since: Option<Instant>,
    /// When the fallback was last tried in this spell without a usable
    /// screen.
    attempted: Option<Instant>,
    unused: fallback::Maintenance,
    pub(super) recovery: Option<Recovery>,
}
pub(super) struct Recovery {
    slot: usize,
    original: capture::Screen,
    fallback: i32,
    borrowed: bool,
    automatic: bool,
    returning: Option<Instant>,
    retry_at: Instant,
    probe: Option<Probe>,
    replacement_since: Option<(String, Instant)>,
}
impl Recovery {
    fn new(slot: usize, original: capture::Screen, fallback: i32) -> Self {
        Self {
            slot,
            original,
            fallback,
            borrowed: false,
            automatic: true,
            returning: None,
            retry_at: Instant::now(),
            probe: None,
            replacement_since: None,
        }
    }
}

struct Probe {
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<Result<capture::Screen>>>,
}
impl Probe {
    fn start<B: Backend>(
        screen: capture::Screen,
        lease: B::Lease,
        cancel: CancellationToken,
    ) -> Self {
        let task_cancel = cancel.clone();
        let task = tokio::task::spawn_blocking(move || {
            ensure!(
                lease.requested() && !task_cancel.is_cancelled(),
                "{}",
                t().features.screen_recovery_cancelled
            );
            let restored = B::probe(&screen, || lease.requested() && !task_cancel.is_cancelled())?;
            ensure!(
                same_source(&restored, &screen),
                "{}",
                t().features.screen_recovery_identity_changed
            );
            Ok(restored)
        });
        Self {
            cancel,
            task: Some(task),
        }
    }
    async fn close(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.cancel.cancel();
        // The closure owns its capture resources and checks cancellation. During
        // normal close we join it; abnormal drop still arranges owned cleanup.
        if let Some(task) = self.task.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = task.await;
                });
            }
        }
    }
}
impl State {
    /// The other driver can withdraw its monitor as soon as a physical
    /// display appears. Remember the track before the next inventory update.
    pub(super) fn watch_shared<T: Target>(
        &mut self,
        index: usize,
        screen: &capture::Screen,
        catalog: &[ScreenInfo<T>],
    ) {
        if self.recovery.is_none()
            && !catalog.iter().any(physical)
            && catalog.iter().any(|item| {
                same_source(&item.screen, screen)
                    && item
                        .target
                        .as_ref()
                        .is_some_and(|t| t.available() && t.fallback_role() == Role::SharedVirtual)
            })
        {
            self.recovery = Some(Recovery {
                borrowed: true,
                ..Recovery::new(index, screen.clone(), screen.id)
            });
        }
    }

    pub(super) fn knows_screen(&self, id: i32) -> bool {
        self.recovery
            .as_ref()
            .is_some_and(|r| id == r.original.id || id == r.fallback)
    }
    pub(super) fn owns_slot(&self, slot: usize) -> bool {
        self.recovery.as_ref().is_some_and(|r| r.slot == slot)
    }
    pub(super) fn choose(&mut self, id: i32) {
        if let Some(r) = &mut self.recovery {
            // Controllers can echo our newly published fallback selection.
            if id != r.fallback && !(r.returning.is_some() && id == r.original.id) {
                r.automatic = false;
                r.returning = None;
                if let Some(probe) = &r.probe {
                    probe.cancel.cancel();
                }
            }
        }
    }
    pub(super) fn stop(&mut self, id: i32) {
        if let Some(r) = &mut self.recovery {
            if id == -1 || id == r.fallback || (r.returning.is_some() && id == r.original.id) {
                r.automatic = false;
                r.returning = None;
                if let Some(probe) = &r.probe {
                    probe.cancel.cancel();
                }
            }
        }
    }
    /// `empty`: no usable desktop output remains.
    fn should_create(&mut self, empty: bool, now: Instant) -> bool {
        if !empty {
            self.empty_since = None;
            self.attempted = None;
            return false;
        }
        let since = *self.empty_since.get_or_insert(now);
        if self
            .attempted
            .is_some_and(|at| now.saturating_duration_since(at) < RETRY)
            || now.saturating_duration_since(since) < Duration::from_millis(200)
        {
            return false;
        }
        self.attempted = Some(now);
        true
    }
    pub(super) async fn close(&mut self) {
        if let Some(mut recovery) = self.recovery.take() {
            if let Some(probe) = &mut recovery.probe {
                probe.close().await;
            }
        }
    }
}

fn physical<T: Target>(item: &ScreenInfo<T>) -> bool {
    item.kind == DisplayKind::Physical
        && item.screen.identity.is_some()
        && item
            .target
            .as_ref()
            .is_some_and(|t| t.available() && t.fallback_role() == Role::Physical)
}

impl Fallback {
    /// A monitor still in the driver may have lost its capture source.
    /// Wait for the same physical output even in that detached state.
    pub(super) fn unused_replacement<'a, T: Target>(
        &self,
        watch: &mut fallback::Maintenance,
        catalog: &'a [ScreenInfo<T>],
        ready: impl Fn(&capture::Screen) -> bool,
        now: Instant,
    ) -> Option<&'a str> {
        let id = match self {
            Self::Absent => {
                *watch = fallback::Maintenance::default();
                return None;
            }
            Self::Detached => None,
            Self::Active(screen) => Some(screen.id),
        };
        let candidates = catalog
            .iter()
            .filter(|item| Some(item.screen.id) != id && physical(item) && ready(&item.screen))
            .filter_map(|item| item.screen.identity.as_deref());
        watch.ready(candidates, now)
    }
}

fn showing<L>(slots: &[Slot<L>], screen: &capture::Screen) -> bool {
    slots.iter().any(|slot| {
        slot.screen().is_some_and(|s| same_source(s, screen))
            && slot.worker.as_ref().is_some_and(media::Worker::has_frame)
    })
}

impl<B: Backend> Screens<B> {
    fn unseen(&self) -> bool {
        lock(&self.reports.catalog).iter().all(|i| {
            i.target.as_ref().is_some_and(|t| {
                t.fallback_role() == Role::Foreign
                    || (t.fallback_role() == Role::SharedVirtual && !t.available())
            })
        })
    }
    /// A screen waiting for its lost monitor while only the
    /// fallback `fallback` (or nothing anyone sees) is there.
    fn waiting_for(&self, fallback: i32) -> Option<usize> {
        let alone = lock(&self.reports.catalog).iter().all(|i| {
            i.screen.id == fallback
                || i.target.as_ref().is_some_and(|t| {
                    matches!(t.fallback_role(), Role::Foreign | Role::SharedVirtual)
                })
        });
        if !alone {
            return None;
        }
        let current = self.reports.current.load(Ordering::Acquire);
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| {
                slot.awaiting_source && slot.worker.is_none() && slot.suspended.is_some()
            })
            .min_by_key(|(_, slot)| slot.suspended.as_ref().is_none_or(|s| s.id != current))
            .map(|(index, _)| index)
    }
    fn delivered(&self, index: usize) -> bool {
        self.slots
            .get(index)
            .and_then(|s| s.worker.as_ref())
            .is_some_and(media::Worker::has_frame)
    }
    fn idle(&self) -> bool {
        self.slots
            .iter()
            .all(|s| s.worker.is_none() && !s.awaiting_source)
    }

    async fn retire_unused(&mut self, state: &Fallback) -> Result<()> {
        let idle = self.idle();
        let replacement = state
            .unused_replacement(
                &mut self.headless.unused,
                &lock(&self.reports.catalog),
                |screen| idle || showing(&self.slots, screen),
                Instant::now(),
            )
            .map(str::to_owned);
        if let Some(identity) = replacement
            && self.displays.retire_fallback(identity).await?
        {
            self.headless.unused = fallback::Maintenance::default();
            self.refresh()?;
        }
        Ok(())
    }

    pub(super) async fn maintain_headless(&mut self) -> Result<()> {
        if self.headless.recovery.is_none() {
            let state = self.displays.fallback_screen()?;
            if let Fallback::Active(ref fallback) = state {
                if let Some(slot) = self.active_slot(fallback.id) {
                    self.headless.recovery =
                        Some(Recovery::new(slot, fallback.clone(), fallback.id));
                } else if let Some(index) = self.waiting_for(fallback.id) {
                    // The fallback stayed (an earlier connection, a start that
                    // failed): a screen that lost its monitor takes it while
                    // nothing else is seen.
                    let original = self.slots[index]
                        .suspended
                        .clone()
                        .unwrap_or_else(|| fallback.clone());
                    self.headless.recovery = Some(Recovery::new(index, original, fallback.id));
                    let config = *lock(&self.slots[index].config);
                    self.start_at(index, fallback.clone(), config).await?;
                    return Ok(());
                }
            }
            // A pinned fallback may still exist in the driver after Windows
            // removes it from DXGI. The background maintainer defers to us.
            if self.headless.recovery.is_none()
                && (matches!(state, Fallback::Absent) || self.displays.allows_fallback_retirement())
            {
                self.retire_unused(&state).await?;
            } else {
                self.headless.unused = fallback::Maintenance::default();
            }
        }
        if self.headless.recovery.is_none() {
            if self.unseen() && self.headless.attempted.is_none() {
                self.headless.empty_since.get_or_insert_with(Instant::now);
                // Confirm the empty topology before publishing ScreenSources.
                // Otherwise a controller could close its last tab in the gap.
                tokio::select! { _ = self.cancel.cancelled() => return Ok(()), _ = tokio::time::sleep(Duration::from_millis(200)) => {} }
                self.refresh()?;
            }
            let empty = self.unseen();
            if !self.headless.should_create(empty, Instant::now()) {
                return Ok(());
            }
            let current = self.reports.current.load(Ordering::Acquire);
            let candidate = self
                .slots
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| {
                    slot.suspended
                        .clone()
                        .or_else(|| slot.screen().cloned())
                        .map(|s| (index, s))
                })
                .min_by_key(|(_, s)| s.id != current);
            let Some((index, original)) = candidate else {
                return Ok(());
            };
            self.lease.preparing_fallback();
            let Some(fallback) = self
                .displays
                .ensure_fallback(original.clone())
                .await
                .context(t().features.screen_persistent_failed)?
            else {
                return Ok(());
            };
            // Record ownership before starting media: failure must still retain
            // a cleanup owner and must never create another monitor next tick.
            self.headless.recovery = Some(Recovery::new(index, original, fallback.id));
            self.refresh()?;
            let config = *lock(&self.slots[index].config);
            self.start_at(index, fallback, config).await?;
            return Ok(());
        }

        // Temporarily take the state so transitions may borrow the screen pool.
        // Always put it back on error; the driver keeps the fallback alive.
        let mut recovery = self.headless.recovery.take().unwrap();
        let result = self.advance_headless(&mut recovery, Instant::now()).await;
        match result {
            Ok(true) => {
                if let Some(probe) = &mut recovery.probe {
                    probe.close().await;
                }
                self.headless.empty_since = None;
                self.headless.attempted = None;
                Ok(())
            }
            result => {
                self.headless.recovery = Some(recovery);
                result.map(|_| ())
            }
        }
    }
    async fn advance_headless(&mut self, r: &mut Recovery, now: Instant) -> Result<bool> {
        if r.borrowed && !r.automatic {
            return Ok(true);
        }
        if !r.borrowed && !self.displays.allows_fallback_retirement() {
            if let Some(probe) = &mut r.probe {
                probe.close().await;
            }
            r.probe = None;
            r.returning = None;
            return Ok(false);
        }
        let fallback = self.info(r.fallback).ok().map(|i| i.screen);
        let original = lock(&self.reports.catalog)
            .iter()
            .filter(|i| i.screen.id != r.fallback && physical(i))
            .min_by_key(|i| {
                (
                    !showing(&self.slots, &i.screen),
                    i.screen.identity != r.original.identity,
                    !i.screen.primary,
                    i.screen.id,
                )
            })
            .map(|i| i.screen.clone());
        if let Some(original) = &original {
            let identity = original
                .identity
                .clone()
                .context(t().features.screen_replacement_identity_missing)?;
            if r.replacement_since
                .as_ref()
                .is_none_or(|(id, _)| id != &identity)
            {
                r.replacement_since = Some((identity, now));
                r.retry_at = now + Duration::from_secs(2);
            }
        } else {
            r.replacement_since = None;
        }
        if r.returning.is_none() && r.probe.is_none() {
            if let Some(original) = &original {
                r.original = original.clone();
            }
        }
        if let Some(physical) = &original
            && now >= r.retry_at
            && (self.idle() || (r.returning.is_none() && showing(&self.slots, physical)))
        {
            // A second track may already carry the physical screen.
            return self.finish_handoff(r, physical).await;
        }
        if !r.automatic {
            if let Some(probe) = &mut r.probe {
                probe.close().await;
            }
            r.probe = None;
            return Ok(false);
        }
        if fallback.is_none() && original.is_none() && r.returning.is_none() && now >= r.retry_at {
            r.retry_at = now + Duration::from_secs(10);
            if let Some(screen) = self.displays.ensure_fallback(r.original.clone()).await? {
                r.fallback = screen.id;
                r.borrowed = false;
                self.refresh()?;
                let config = *lock(&self.slots[r.slot].config);
                self.start_at(r.slot, screen, config).await?;
            }
            return Ok(false);
        }
        if let Some(started) = r.returning {
            if !self.connected.load(Ordering::Acquire) {
                r.returning = Some(now);
                return Ok(false);
            }
            if original
                .as_ref()
                .is_some_and(|s| same_source(s, &r.original))
                && self.slots[r.slot]
                    .screen()
                    .is_some_and(|s| same_source(s, &r.original))
                && self.delivered(r.slot)
            {
                if self.finish_handoff(r, &r.original).await? {
                    tracing::info!(
                        borrowed = r.borrowed,
                        "physical display resumed after headless capture"
                    );
                    return Ok(true);
                }
                return Ok(false);
            }
            let ended = self.slots[r.slot]
                .worker
                .as_ref()
                .is_none_or(media::Worker::ended);
            if original.is_none()
                || ended
                || (self.connected.load(Ordering::Acquire)
                    && now.duration_since(started) >= Duration::from_secs(8))
            {
                r.returning = None;
                r.retry_at = now + Duration::from_secs(10);
                if let Some(fallback) = fallback {
                    let config = *lock(&self.slots[r.slot].config);
                    self.start_at(r.slot, fallback, config).await?;
                }
            }
            return Ok(false);
        }
        if let Some(probe) = &mut r.probe {
            if original.is_none() {
                probe.cancel.cancel();
            }
            if probe.task.as_ref().is_some_and(|t| t.is_finished()) {
                let outcome = probe.task.take().unwrap().await;
                r.probe = None;
                r.retry_at = now + Duration::from_secs(10);
                let outcome = outcome.context(t().features.screen_recovery_check_interrupted)?;
                if let Ok(screen) = outcome {
                    if original.as_ref().is_some_and(|s| same_source(s, &screen)) {
                        r.returning = Some(now);
                        let config = *lock(&self.slots[r.slot].config);
                        self.start_at(r.slot, screen, config).await?;
                    }
                }
            }
            return Ok(false);
        }
        if !self.connected.load(Ordering::Acquire) {
            return Ok(false);
        }
        // Keep fallback playback healthy while a returning physical display is
        // still failing its preflight. A present-but-unusable original must not
        // starve recovery of the usable fallback capture.
        if self.slots[r.slot].worker.is_none() && now >= r.retry_at {
            if let Some(fallback) = fallback {
                r.retry_at = now + Duration::from_secs(10);
                let config = *lock(&self.slots[r.slot].config);
                self.start_at(r.slot, fallback, config).await?;
                return Ok(false);
            }
        }
        if let Some(original) = original {
            if now >= r.retry_at {
                r.probe = Some(Probe::start::<B>(
                    original,
                    self.lease.clone(),
                    self.cancel.child_token(),
                ));
            }
        }
        Ok(false)
    }
    async fn finish_handoff(
        &mut self,
        recovery: &Recovery,
        replacement: &capture::Screen,
    ) -> Result<bool> {
        if !recovery.borrowed {
            let identity = replacement
                .identity
                .clone()
                .context(t().features.screen_replacement_identity_missing)?;
            if !self.displays.retire_fallback(identity).await? {
                return Ok(false);
            }
        }
        let id = recovery.fallback;
        if let Some(index) = self.active_slot(id) {
            self.stop_at(index).await;
        }
        if self.reports.current.load(Ordering::Acquire) == id {
            self.reports
                .current
                .store(replacement.id, Ordering::Release);
        }
        for slot in &mut self.slots {
            if slot.suspended.as_ref().is_some_and(|s| s.id == id) {
                slot.suspended = None;
                slot.awaiting_source = false;
            }
        }
        self.refresh()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manual_switch_stops_the_probe_but_echoing_the_fallback_does_not() {
        let original = capture::Screen {
            id: 2,
            device_name: "DISPLAY2".into(),
            display_name: "Monitor".into(),
            width: 1280,
            height: 720,
            left: 0,
            top: 0,
            primary: true,
            fps: 60,
            dpi_scale: None,
            hdr: false,
            adapter: 1,
            render_adapter: None,
            identity: Some("monitor-a".into()),
        };
        assert!(same_source(&original, &original));
        let mut other = original.clone();
        other.identity = Some("monitor-b".into());
        assert!(!same_source(&original, &other));
        other.identity = None;
        assert!(!same_source(&other, &other));

        let cancel = CancellationToken::new();
        let mut state = State {
            recovery: Some(Recovery {
                slot: 0,
                original,
                fallback: 8,
                borrowed: false,
                automatic: true,
                returning: None,
                retry_at: Instant::now(),
                probe: Some(Probe {
                    cancel: cancel.clone(),
                    task: None,
                }),
                replacement_since: None,
            }),
            ..Default::default()
        };
        state.choose(8);
        assert!(!cancel.is_cancelled());
        state.choose(3);
        assert!(cancel.is_cancelled());
        assert!(!state.recovery.unwrap().automatic);
    }

    #[test]
    fn the_fallback_is_tried_again_while_nothing_is_seen() {
        let mut state = State::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!state.should_create(true, at(0)));
        assert!(state.should_create(true, at(200)));
        assert!(!state.should_create(true, at(5_000)));
        assert!(state.should_create(true, at(10_200)));
        // A screen someone sees ends the spell.
        assert!(!state.should_create(false, at(10_300)));
        assert!(!state.should_create(true, at(10_400)));
        assert!(state.should_create(true, at(10_600)));
    }
}
