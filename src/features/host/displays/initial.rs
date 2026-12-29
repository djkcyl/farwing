//! Initial layout policy, before capabilities are probed or media tracks start.
use super::*;
use crate::features::stream_control::publisher::ConnectOptions;
use crate::i18n::t;

impl Session {
    pub(crate) async fn prepare(&self, options: ConnectOptions) -> Result<capture::Screen> {
        ensure!(
            options.kind == 1,
            "{}",
            t().features.screen_connection_type_unsupported
        );
        // Only the first preparation may change the layout; later
        // participants view the screens as they are.
        let previous = lock(&self.prepared).clone();
        if let Some(previous) = previous {
            return self.select(&previous).await;
        }
        tokio::task::spawn_blocking(recovery::recover_abandoned).await??;
        let screen = self
            .run(move |state, lease| state.prepare(options, lease))
            .await?;
        *lock(&self.prepared) = Some(screen.clone());
        Ok(screen)
    }

    /// A screen of the current layout for a later participant: the first
    /// participant's, else the primary.
    async fn select(&self, previous: &capture::Screen) -> Result<capture::Screen> {
        let screens = tokio::task::spawn_blocking(capture::screens)
            .await
            .context(t().features.screen_read_interrupted)??;
        policy::select_existing(&screens, previous).cloned()
    }
    /// The mode of `screen` before this session first changed the layout;
    /// `None` while it has not.
    pub(crate) fn initial_size(&self, screen: &capture::Screen) -> Option<(u32, u32)> {
        let state = lock(&self.state);
        state.journal.baseline.target(screen.identity.as_deref()?).map(|t| (t.width, t.height))
    }
}

impl State {
    fn prepare(&mut self, options: ConnectOptions, lease: &Lease) -> Result<capture::Screen> {
        if self.fallback_pin.is_none() {
            self.fallback_pin = fallback::pin().unwrap_or_else(|error| {
                tracing::warn!(error=%format!("{error:#}"), "optional display driver unavailable");
                None
            });
        }
        let mut screens = capture::screens()?;
        tracing::info!(screens = screens.len(), "host initial display selection");
        // The fallback screen the host creates takes the controller's
        // display size.
        let virtual_size = policy::fallback_size(options.display.map(|d| (d.width, d.height)));
        let mut automatic = None;
        let targets = Topology::query(true)?.metadata()?;
        let outputs = fallback::outputs(&targets);
        if policy::fallback::needed(outputs.clone().filter(|o| o.role != policy::fallback::Role::SharedVirtual)) {
            if let Some(shared) = policy::fallback::shared_screen(&screens, outputs) {
                match fallback::probe(shared, Duration::from_secs(2), || lease.requested()) {
                    Ok(screen) if screen.identity == shared.identity => {
                        tracing::info!("using an existing shared virtual desktop");
                        automatic = Some(screen);
                    }
                    Ok(_) => tracing::debug!("shared virtual display changed during probe"),
                    Err(error) => tracing::debug!(%error, "shared virtual display unavailable"),
                }
            }
            if automatic.is_none() {
                ensure!(lease.requested(), "{}", t().features.screen_operation_cancelled);
                automatic = fallback::ensure(
                    self.fallback_driver()?,
                    virtual_size.0,
                    virtual_size.1,
                    &[],
                    true,
                )?;
                screens = capture::screens()?;
            }
        }
        let saved = self.preferences.reopen(screens.len(), || {
            crate::platform::desktop_state::desktop_available()
                || crate::platform::windows::host_service::resident::is_owner()
        })?;
        self.restoring = true;
        let restore = (|| -> Result<()> {
            for spec in saved {
                validate_modes(&[(spec.width, spec.height)])?;
                self.create(spec, lease, false)?;
            }
            Ok(())
        })();
        self.restoring = false;
        restore?;
        let mut screens = capture::screens()?;
        for screen in &mut screens {
            if let Some(owned) = self.journal.owned_screen(screen) {
                screen.id = display::source_id(&owned.source_key())?;
                screen.render_adapter = self.render_adapter;
            }
        }
        policy::select_initial(&screens, automatic.as_ref()).cloned()
    }
}
