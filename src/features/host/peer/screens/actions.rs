//! Screen mutations keep media owners separate from the native topology owner.
use super::*;

pub(super) struct Running {
    streams: Vec<(usize, i32, VideoConfig)>,
    selected: i32,
}

impl Screens {
    fn running(&self) -> Running {
        let streams = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                slot.screen
                    .as_ref()
                    .map(|s| (index, s.id, *lock(&slot.config)))
            })
            .collect();
        Running {
            streams,
            selected: self.reports.current.load(Ordering::Acquire),
        }
    }
    async fn resume(&mut self, running: Running) -> Result<()> {
        for (index, id, config) in running.streams {
            if let Ok(info) = self.info(id) {
                self.start_at(index, info.screen, config).await?;
            }
        }
        if self.active_slot(running.selected).is_some() {
            self.reports
                .current
                .store(running.selected, Ordering::Release);
            self.reports.notify();
        }
        Ok(())
    }
    async fn fallback(&mut self) -> Result<()> {
        if self.slots.iter().any(|s| s.screen.is_some()) {
            if self
                .active_slot(self.reports.current.load(Ordering::Acquire))
                .is_none()
            {
                if let Some(screen) = self
                    .slots
                    .iter()
                    .filter_map(|s| s.screen.as_ref())
                    .min_by_key(|s| !s.primary)
                {
                    self.reports.current.store(screen.id, Ordering::Release);
                    self.reports.notify();
                }
            }
            return Ok(());
        }
        let id = {
            let catalog = lock(&self.reports.catalog);
            catalog
                .iter()
                .find(|s| s.screen.primary)
                .or(catalog.first())
                .map(|s| s.screen.id)
                .context("没有可用的显示器")?
        };
        let id = self.prepare_video().await?.unwrap_or(id);
        self.start_from_catalog(id).await
    }
    pub(crate) async fn create_virtual_batch(
        &mut self,
        count: usize,
        resolutions: Vec<(u32, u32)>,
    ) -> Result<()> {
        ensure!((1..=3).contains(&count), "虚拟屏创建数量无效");
        let free_slots = self
            .registered
            .iter()
            .filter(|&&index| {
                self.slots
                    .get(index)
                    .is_some_and(|slot| slot.worker.is_none())
            })
            .count();
        ensure!(
            free_slots >= count || (count == 1 && self.registered.len() == 1),
            "没有足够的空闲已登记视频轨道"
        );
        let before = self.running();
        let mut created: Vec<(i32, Option<String>)> = Vec::new();
        for _ in 0..count {
            match self.displays.create(resolutions.clone()).await {
                Ok(screen) => {
                    let identity = screen.identity.clone();
                    if let Err(error) = self.start(screen.id).await {
                        if let Some(id) = identity {
                            if let Err(cleanup) = self.displays.remove(id).await {
                                tracing::error!(%cleanup, "new screen rollback failed");
                            }
                        }
                        for (screen_id, id) in created.into_iter().rev() {
                            let _ = self.stop(screen_id).await;
                            if let Some(id) = id {
                                if let Err(cleanup) = self.displays.remove(id).await {
                                    tracing::error!(%cleanup, "new screen rollback failed");
                                }
                            }
                        }
                        self.refresh()?;
                        self.resume(before).await?;
                        return Err(error);
                    }
                    created.push((screen.id, identity));
                }
                Err(error) => {
                    for (screen_id, id) in created.into_iter().rev() {
                        let _ = self.stop(screen_id).await;
                        if let Some(id) = id {
                            if let Err(cleanup) = self.displays.remove(id).await {
                                tracing::error!(%cleanup, "partial virtual display rollback failed");
                            }
                        }
                    }
                    self.refresh()?;
                    self.resume(before).await?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    pub(crate) async fn remove_virtual_batch(&mut self, ids: Vec<i32>) -> Result<()> {
        ensure!(!ids.is_empty(), "缺少待删除屏幕");
        let mut unique_ids = Vec::with_capacity(ids.len());
        for id in ids {
            if !unique_ids.contains(&id) {
                unique_ids.push(id);
            }
        }
        let mut targets = Vec::with_capacity(unique_ids.len());
        for &id in &unique_ids {
            let info = self.info(id)?;
            ensure!(info.kind == 1, "目标不是扩展虚拟屏");
            let identity = info.screen.identity.context("缺少显示目标身份")?;
            // A virtual-screen wire type is not a lease on another driver's screen.
            // Reject unsupported removal before interrupting active capture.
            ensure!(
                self.displays.owns(&identity),
                "此虚拟屏由其他会话或驱动管理，请通过创建它的程序删除"
            );
            targets.push((id, identity));
        }
        let before = self.running();
        for &(id, _) in &targets {
            self.stop(id).await?;
        }
        let mut removed_any = false;
        let mut first_error = None;
        for (id, identity) in targets {
            match self.displays.remove(identity).await {
                Ok(()) => {
                    removed_any = true;
                    for slot in &mut self.slots {
                        if slot.suspended.as_ref().is_some_and(|s| s.id == id) {
                            slot.suspended = None;
                        }
                    }
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        self.refresh()?;
        if let Some(error) = first_error {
            if !removed_any {
                self.resume(before).await?;
            } else {
                let _ = self.fallback().await;
            }
            return Err(error);
        }
        self.fallback().await
    }
    pub(crate) async fn enter_super(
        &mut self,
        width: u32,
        height: u32,
        dpi: u32,
        saved: bool,
    ) -> Result<i32> {
        ensure!(!self.registered.is_empty(), "没有已登记视频轨道");
        let before = self.running();
        self.stop(-1).await?;
        let result = self.displays.enter_super(width, height, dpi, saved).await;
        let screen = match result {
            Ok(screen) => screen,
            Err(error) => {
                self.refresh()?;
                self.resume(before).await?;
                return Err(error);
            }
        };
        let had_before_super = self.before_super.is_some();
        let start_result = async {
            self.refresh()?;
            self.start(screen.id).await
        }
        .await;
        if let Err(error) = start_result {
            if let Err(rollback_error) = self.displays.quit_super().await {
                tracing::error!(
                    %rollback_error,
                    "failed to roll back super screen after capture start failure"
                );
            } else {
                let restore = if had_before_super {
                    self.before_super.take().unwrap_or(before)
                } else {
                    before
                };
                let _ = self.refresh();
                let _ = self.resume(restore).await;
                let _ = self.fallback().await;
            }
            return Err(error);
        }
        if !had_before_super {
            self.before_super = Some(before);
        }
        Ok(screen.id)
    }
    pub(crate) async fn quit_super(&mut self) -> Result<()> {
        let before = self.running();
        let started = std::time::Instant::now();
        self.stop(-1).await?;
        let stop_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        if let Err(error) = self.displays.quit_super().await {
            self.refresh()?;
            self.resume(before).await?;
            return Err(error);
        }
        let restore_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        let inventory = Inventory::collect(&self.cancel, ModeList::Defer)
            .await?
            .context("恢复显示器清单已取消")?;
        if inventory.screens.is_empty() {
            self.refresh()?;
        } else {
            self.apply_inventory(inventory)?;
        }
        let inventory_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        for slot in &mut self.slots {
            slot.suspended = None;
        }
        if self.displays.is_enhanced_privacy_active() {
            if let Some(saved) = self.before_super.take()
                && self.before_privacy.is_none()
            {
                self.before_privacy = Some(saved);
            }
            self.resume(before).await?;
        } else if let Some(saved) = self.before_super.take() {
            self.resume(saved).await?;
        }
        self.fallback().await?;
        tracing::debug!(
            stop_ms,
            restore_ms,
            inventory_ms,
            restart_ms = started.elapsed().as_millis(),
            "host super screen capture restored"
        );
        Ok(())
    }
    pub(crate) async fn enter_enhanced_privacy(
        &mut self,
        bitmaps: crate::platform::windows::privacy_screen::ScreensaverBitmaps,
    ) -> Result<()> {
        let before = self.running();
        let had_active_streams = !before.streams.is_empty();
        self.stop(-1).await?;
        if let Err(error) = self.displays.enter_enhanced_privacy(bitmaps).await {
            let _ = self.refresh();
            let _ = self.resume(before).await;
            return Err(error);
        }
        let inventory = match Inventory::collect(&self.cancel, ModeList::Defer).await {
            Ok(Some(inventory)) => Some(inventory),
            Ok(None) => {
                let _ = self.displays.exit_enhanced_privacy().await;
                let _ = self.refresh();
                let _ = self.resume(before).await;
                anyhow::bail!("关闭显示屏刷新显示器清单已取消");
            }
            Err(_) => None,
        };
        let refresh_res = match inventory {
            Some(inventory) if !inventory.screens.is_empty() => self.apply_inventory(inventory),
            _ => self.refresh(),
        };
        if let Err(error) = refresh_res {
            let _ = self.displays.exit_enhanced_privacy().await;
            let _ = self.refresh();
            let _ = self.resume(before).await;
            return Err(error);
        }
        for slot in &mut self.slots {
            slot.suspended = None;
        }
        // Resume surviving virtual streams (with their original slot configs) before falling back.
        let resume_before = Running {
            selected: before.selected,
            streams: before.streams.clone(),
        };
        if let Err(error) = self.resume(resume_before).await {
            tracing::debug!(%error, "resuming surviving streams during enhanced privacy entry deferred to fallback");
        }
        if had_active_streams && self.slots.iter().all(|s| s.screen.is_none()) {
            if let Err(error) = self.fallback().await {
                let _ = self.displays.exit_enhanced_privacy().await;
                let _ = self.refresh();
                let _ = self.resume(before).await;
                return Err(error);
            }
        }
        if self.before_privacy.is_none() && !self.displays.is_super_active() {
            self.before_privacy = Some(before);
        }
        Ok(())
    }
    pub(crate) async fn exit_enhanced_privacy(&mut self, resume_capture: bool) -> Result<()> {
        let before = self.running();
        let had_before_streams = !before.streams.is_empty();
        // Do NOT gate on `self.lease.requested()` here: disconnect / Peer::close / Peer::drop /
        // disable_and_lock must always stop capture and restore physical monitors even after
        // the lease or cancellation token has ended.
        self.headless.stop(-1);
        let _ = self.stop_media(-1).await;
        let exit_res = self.displays.exit_enhanced_privacy().await;
        if !resume_capture {
            if exit_res.is_ok() {
                self.before_privacy = None;
            }
            return exit_res;
        }
        if let Ok(Some(inventory)) = Inventory::collect(&self.cancel, ModeList::Defer).await {
            if inventory.screens.is_empty() {
                let _ = self.refresh();
            } else {
                let _ = self.apply_inventory(inventory);
            }
        } else {
            let _ = self.refresh();
        }
        for slot in &mut self.slots {
            slot.suspended = None;
        }
        let mut had_saved_streams = false;
        if exit_res.is_ok() {
            if self.displays.is_super_active() {
                if let Some(saved) = self.before_privacy.take()
                    && self.before_super.is_none()
                {
                    self.before_super = Some(saved);
                }
                let _ = self.resume(before).await;
            } else if let Some(saved) = self.before_privacy.take() {
                had_saved_streams = !saved.streams.is_empty();
                let _ = self.resume(saved).await;
            }
        } else {
            let _ = self.resume(before).await;
        }
        if (had_before_streams || had_saved_streams)
            && self.slots.iter().all(|s| s.screen.is_none())
        {
            let _ = self.fallback().await;
        }
        exit_res
    }
    pub(crate) async fn set_resolution(
        &mut self,
        info: ScreenInfo,
        width: u32,
        height: u32,
    ) -> Result<i32> {
        let target = info.target.context("缺少真实显示目标")?;
        if !self.displays.owns(&target.identity) {
            self.displays.set_resolution(target, width, height).await?;
            self.refresh()?;
            return Ok(info.screen.id);
        }
        let mut running = self.running();
        running.streams.retain(|(_, id, _)| *id == info.screen.id);
        // Resizing the current temporary screen is not a new screen selection.
        self.stop_media(info.screen.id).await?;
        let result = self.displays.set_resolution(target, width, height).await;
        self.refresh()?;
        if let Ok(ref resized) = result {
            for (_, id, _) in &mut running.streams {
                if *id == info.screen.id {
                    *id = resized.id;
                }
            }
            if running.selected == info.screen.id {
                running.selected = resized.id;
            }
            for saved in [self.before_privacy.as_mut(), self.before_super.as_mut()]
                .into_iter()
                .flatten()
            {
                for (_, id, _) in &mut saved.streams {
                    if *id == info.screen.id {
                        *id = resized.id;
                    }
                }
                if saved.selected == info.screen.id {
                    saved.selected = resized.id;
                }
            }
        }
        self.resume(running).await?;
        Ok(result?.id)
    }

    pub(crate) async fn quit_capture(&mut self) -> Result<()> {
        self.stop(-1).await?;
        self.before_super = None;
        self.before_privacy = None;
        if let Err(error) = self.displays.rollback_preparation().await {
            tracing::warn!(%error, "host display restore on quit_capture failed");
        }
        let _ = self.refresh();
        Ok(())
    }
}
