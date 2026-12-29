//! One capture worker per active track. Paused screens keep their previous slot.
use super::*;
impl<B: Backend> Screens<B> {
    pub fn active_slot(&self, id: i32) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.display_id() == Some(id))
    }
    /// A track that shows nothing: preferably one not keeping a stopped
    /// display either.
    pub fn available_slot(&self) -> Option<usize> {
        let free = |index: &usize| self.slots[*index].source.is_none();
        (0..self.slots.len())
            .filter(free)
            .find(|&index| self.slots[index].suspended.is_none())
            .or_else(|| (0..self.slots.len()).find(free))
    }
    pub async fn start(&mut self, id: i32) -> Result<()> {
        self.start_on(id, None).await
    }
    /// Capture display `id` on `track`, in place of what it shows; `None`:
    /// its own track, or a free one.
    pub async fn start_on(&mut self, id: i32, track: Option<usize>) -> Result<()> {
        ensure!(
            self.lease.requested() && !self.cancel.is_cancelled(),
            "{}",
            t().features.peer_lease_expired
        );
        if crate::features::host::cameras::is_camera(id) {
            self.prepare_video().await?;
            return self.start_camera(id, track).await;
        }
        let id = self.prepare_video().await?.unwrap_or(id);
        self.refresh()?;
        let screen = self.info(id)?.screen;
        self.headless.choose(id);
        if let Some(index) = self.active_slot(id) {
            if self.slots[index]
                .worker
                .as_ref()
                .is_some_and(|w| !w.ended())
            {
                let mut config = lock(&self.slots[index].config);
                config.capturing = true;
                config.sending = true;
                drop(config);
                self.reports.current.store(id, Ordering::Release);
                self.reports.notify();
                return Ok(());
            }
            let config = *lock(&self.slots[index].config);
            return self.start_at(index, screen, config).await;
        }
        let index = track
            .or_else(|| {
                self.slots
                    .iter()
                    .position(|s| s.suspended.as_ref().is_some_and(|s| s.id == id))
            })
            .or_else(|| self.available_slot())
            .ok_or_else(|| {
                crate::features::host::displays::refuse(
                    farwing_protocol::peer::error_code::BUSY,
                    crate::features::stream_control::wire::display_reason::NO_FREE_TRACK,
                )
            })?;
        let config = if self.slots[index]
            .suspended
            .as_ref()
            .is_some_and(|s| s.id == id)
        {
            *lock(&self.slots[index].config)
        } else {
            self.base
        };
        self.start_at(index, screen, config).await
    }
    pub(super) async fn start_at(
        &mut self,
        index: usize,
        screen: capture::Screen,
        config: VideoConfig,
    ) -> Result<()> {
        self.show_at(index, capture::Source::Screen(screen), config)
            .await
    }
    /// Show `source` on track `index`, in place of what it shows.
    pub(super) async fn show_at(
        &mut self,
        index: usize,
        source: capture::Source,
        mut config: VideoConfig,
    ) -> Result<()> {
        ensure!(
            self.lease.requested() && !self.cancel.is_cancelled(),
            "{}",
            t().features.peer_lease_expired
        );
        self.slots[index]
            .negotiated
            .source_gpu(source.render_adapter());
        self.slots[index].negotiated.apply_requested(
            &mut config,
            if self.stream.chroma444 { 3 } else { 1 },
            self.stream.hdr,
            source.size(),
        )?;
        self.stop_at(index).await;
        ensure!(
            self.lease.requested() && !self.cancel.is_cancelled(),
            "{}",
            t().features.peer_lease_expired
        );
        let slot = &mut self.slots[index];
        slot.suspended = None;
        slot.awaiting_source = false;
        config.capturing = true;
        config.sending = true;
        *lock(&slot.config) = config;
        self.source_generation = self.source_generation.wrapping_add(1);
        let (tx, mut rx) = watch::channel(Published {
            automatic: config.quality == crate::media::publish::parameters::Quality::Auto,
            hdr: config.color.is_hdr(),
            source: source.clone(),
            // The slot already owns this source. Native preparation is not a
            // stopped stream: publishing track=-1/CaptureChange=99 here races
            // the controller's initial setting restoration.
            capturing: true,
            visible: false,
            target: crate::media::publish::parameters::Target::Tier(config.auto_tier),
            fps: config.fps,
            format: config.format,
            budget_size: source.size(),
            encoder: None,
            capture: String::new(),
        });
        let lease = self.lease.begin_stream(index)?;
        let cancel = self.cancel.child_token();
        let worker = media::Worker::spawn(
            index,
            self.source_generation,
            slot.clock.clone(),
            self.connection
                .upgrade()
                .context(t().features.peer_media_connection_closed)?,
            slot.track.clone(),
            slot.sender.clone(),
            source.clone(),
            lease.clone(),
            cancel.clone(),
            self.connected.clone(),
            self.reports.media_ready.clone(),
            slot.config.clone(),
            slot.negotiated.clone(),
            slot.transport.clone(),
            tx,
            self.reports.pointers[index].clone(),
            self.reports.recovery.clone(),
            self.reports.forwarded.clone(),
        )?;
        *lock(&self.reports.publications[index]) = Some(rx.clone());
        let reports = self.reports.clone();
        slot.observer = Some(tokio::spawn(async move {
            loop {
                tokio::select! { _=cancel.cancelled()=>break, result=rx.changed()=>{ if result.is_err() { break; } } }
                reports.notify();
            }
            reports.notify();
        }));
        slot.lease = Some(lease);
        slot.worker = Some(worker);
        if let Some(screen) = source.screen() {
            if self
                .initial
                .as_ref()
                .is_some_and(|s| headless::same_source(s, screen))
            {
                self.headless
                    .watch_shared(index, screen, &lock(&self.reports.catalog));
            }
            self.reports.current.store(screen.id, Ordering::Release);
        }
        slot.source = Some(source);
        self.reports.notify();
        Ok(())
    }
    pub(super) async fn stop_at(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if let Some(lease) = slot.lease.take() {
            lease.clear_stream();
        }
        if let Some(worker) = slot.worker.take() {
            worker.close().await;
        }
        if let Some(observer) = slot.observer.take() {
            let _ = observer.await;
        }
        slot.transport.pause();
        slot.source = None;
        slot.camera = None;
        *lock(&self.reports.publications[index]) = None;
        *lock(&self.reports.pointers[index]) = None;
        self.reports.notify();
    }
    /// The controller stops capturing `screen` (-1: everything; it then
    /// only listens).
    pub async fn stop(&mut self, screen: i32) -> Result<()> {
        ensure!(
            self.lease.requested(),
            "{}",
            t().features.peer_lease_expired
        );
        if screen == -1 {
            self.watching(false);
        }
        self.halt(screen).await
    }
    /// Stop capturing `screen` (-1: every screen); the slots keep it.
    pub(super) async fn halt(&mut self, screen: i32) -> Result<()> {
        self.headless.stop(screen);
        self.stop_media(screen).await
    }
    pub(super) async fn stop_media(&mut self, screen: i32) -> Result<()> {
        if screen == -1 {
            for slot in &mut self.slots {
                slot.awaiting_source = false;
            }
            for index in 0..self.slots.len() {
                if self.slots[index].screen().is_some() {
                    self.slots[index].suspended = self.slots[index].screen().cloned();
                }
                self.stop_at(index).await;
            }
        } else if let Some(index) = self.active_slot(screen) {
            self.slots[index].awaiting_source = false;
            self.slots[index].suspended = self.slots[index].screen().cloned();
            self.stop_at(index).await;
        } else if crate::features::host::cameras::is_camera(screen) {
            // A camera not shown: nothing to stop.
        } else {
            let mut known = self.headless.knows_screen(screen);
            for slot in &mut self.slots {
                if slot.suspended.as_ref().is_some_and(|s| s.id == screen) {
                    known = true;
                    slot.awaiting_source = false;
                }
            }
            if !known {
                self.info(screen)?;
            }
        }
        Ok(())
    }
    pub async fn maintain(&mut self, inventory: Option<&Inventory<B::Target>>) -> Result<()> {
        // A user-requested layout operation may have read the displays
        // after this inventory: its newer catalog wins.
        if let Some(inventory) = inventory
            && inventory.read_at >= self.inventory_read
        {
            self.apply_inventory(inventory)?;
        }
        let selected = self.reports.current.load(Ordering::Acquire);
        // Cameras the owner stopped, or no longer allows, end.
        let camera_ended = !self.lease.camera_access()
            || self
                .lease
                .participant()
                .is_some_and(|participant| B::cameras().stopped(participant));
        if camera_ended {
            for index in 0..self.slots.len() {
                if self.slots[index].camera.is_some() {
                    self.stop_at(index).await;
                }
            }
        }
        let stopped = self
            .lease
            .participant()
            .is_some_and(|participant| B::cameras().stopped(participant));
        if self.listening() && (stopped || self.lease.listen_access().is_none()) {
            self.set_listening(false).await?;
        }
        let mut fatal = false;
        for index in 0..self.slots.len() {
            let disappeared = self.slots[index].screen().is_some_and(|screen| {
                !lock(&self.reports.catalog).iter().any(|info| {
                    info.screen.id == screen.id
                        && (screen.identity.is_none() || info.screen.identity == screen.identity)
                })
            });
            if disappeared {
                self.slots[index].awaiting_source = true;
                self.slots[index].suspended = self.slots[index].screen().cloned();
                self.stop_at(index).await;
            }
            if self.slots[index]
                .worker
                .as_ref()
                .is_some_and(|worker| worker.ended())
            {
                if self.slots[index]
                    .worker
                    .as_ref()
                    .is_some_and(|w| w.source_missing())
                {
                    self.slots[index].awaiting_source = true;
                    self.slots[index].suspended = self.slots[index].screen().cloned();
                } else {
                    fatal |= !self.headless.owns_slot(index);
                }
                self.stop_at(index).await;
            }
            self.reattach(index).await?;
        }
        if self.active_slot(selected).is_some() {
            self.reports.current.store(selected, Ordering::Release);
        }
        if let Err(error) = self.maintain_headless().await {
            tracing::warn!(error=%format!("{error:#}"), "headless display recovery failed");
            self.lease
                .fail_stream((t().features.screen_recovery_failed)(&format!("{error:#}")));
        }
        if fatal
            && self.headless.recovery.is_none()
            && self
                .slots
                .iter()
                .all(|s| s.worker.is_none() && !s.awaiting_source)
        {
            self.cancel.cancel();
        }
        Ok(())
    }
    /// A track waiting for its display resumes once that display is back.
    pub(super) async fn reattach(&mut self, index: usize) -> Result<()> {
        if !self.slots[index].awaiting_source || self.headless.owns_slot(index) {
            return Ok(());
        }
        if let Some(old) = self.slots[index].suspended.clone()
            && let Ok(info) = self.info(old.id)
            // A returning target must have the same monitor identity; never
            // attach an unrelated monitor which inherited DISPLAYn.
            && info.screen.identity == old.identity
            && old.identity.is_some()
        {
            let config = *lock(&self.slots[index].config);
            self.start_at(index, info.screen, config).await?;
        }
        Ok(())
    }
    pub async fn close(&mut self) {
        // Peer teardown can also resume from Drop. Each viewer owns exactly one layout reference.
        if self.layout_released {
            return;
        }
        if let Some(listen) = self.listen.as_mut() {
            let _ = B::set_listening(listen, false, None, None).await;
        }
        self.headless.close().await;
        for index in 0..self.slots.len() {
            self.stop_at(index).await;
        }
        self.layout_released = true;
        if let Err(error) = self.displays.close().await {
            self.lease
                .recovery_failed((t().features.screen_restore_incomplete)(&format!(
                    "{error:#}"
                )));
            tracing::error!(%error,"display cleanup failed");
        }
    }
}
impl<B: Backend> Drop for Screens<B> {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            if let Some(lease) = slot.lease.take() {
                lease.clear_stream();
            }
            slot.worker.take();
            if let Some(observer) = slot.observer.take() {
                observer.abort();
            }
            slot.transport.pause();
        }
    }
}
