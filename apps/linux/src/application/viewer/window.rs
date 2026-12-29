//! Local GUI tasks; all HWNDs belong to the main window event loop.
use super::{
    AudioView, ConnectionProgress, NativeViewerSession, ViewerCloseHandle, ViewerDisplayHandle,
    ViewerLaunchConfig, ViewerWindowEvent, device_switch::DeviceSwitcher, run_connecting_viewer_window,
};
use crate::account::client::AuthenticatedClient;
#[cfg(test)]
use crate::features::stream_control::StreamControlHandle;
use crate::i18n::t;
use crate::media::ConnectionMediaOptions;
use crate::session::controller::{
    ConnectionProgressReporter, ControllerConnection, DirectRequest, VideoInput, cancellable,
    room_released, room_replaced,
    viewing::{
        Presentation, SwitchRequest, VideoPlayer, ViewerTarget, ViewingRequest,
        run_viewer_connection_owner,
    },
};
use crate::transport::rtc::{NativePeer, VideoFrameSink};
use anyhow::{Context, Result, anyhow};
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

#[cfg(feature = "desktop")]
mod managed;
#[cfg(feature = "desktop")]
pub(crate) use managed::{ViewerEnd, ViewerHandle, shutdown, start, start_direct};

struct WindowContext {
    /// `None` for a host reached directly without an account.
    pub client: Option<Arc<AuthenticatedClient>>,
    pub cancel: CancellationToken,
    pub monitor: watch::Sender<Option<crate::diagnostics::performance::PerformanceMonitor>>,
    pub target: watch::Sender<Option<ViewerTarget>>,
    pub key: String,
    pub background: Option<crate::application::wallpaper::Source>,
}

/// Standalone viewer for a host reached directly (`connect --direct`).
pub async fn run_direct_viewer_window(
    request: DirectRequest,
    options: ConnectionMediaOptions,
) -> Result<()> {
    run_viewer_window_with(request.label(), options, None, None, Some(request), None).await
}

pub async fn run_saved_viewer_window(
    alias: String,
    options: ConnectionMediaOptions,
    target_id: Option<String>,
) -> Result<()> {
    run_viewer_window_with(alias, options, target_id, None, None, None).await
}

/// Standalone viewer for a remote-assistance target (`assist` command).
pub async fn run_assist_viewer_window(
    alias: String,
    options: ConnectionMediaOptions,
    request: crate::account::assist::AssistRequest,
) -> Result<()> {
    run_viewer_window_with(alias, options, None, Some(request), None, None).await
}

async fn run_viewer_window_with(
    alias: String,
    options: ConnectionMediaOptions,
    target_id: Option<String>,
    assist: Option<crate::account::assist::AssistRequest>,
    direct: Option<DirectRequest>,
    hosted: Option<WindowContext>,
) -> Result<()> {
    let owns_presence = hosted.is_none() && direct.is_none();
    let background = hosted.as_ref().and_then(|h| h.background.clone());
    let window_key = hosted.as_ref().map(|h| h.key.clone());
    let (progress_sender, progress_receiver) = std::sync::mpsc::channel();
    let (viewer_sender, viewer_receiver) = std::sync::mpsc::channel();
    let reporter: ConnectionProgressReporter = Arc::new(move |progress| {
        let _ = progress_sender.send(progress);
    });
    if let Some(background) =
        background.filter(|s| target_id.as_deref() == Some(s.device_id.as_str()))
    {
        reporter(ConnectionProgress::background(background));
    }
    let task_alias = alias.clone();
    let (display_sender, display_receiver) = oneshot::channel();
    let cancel = hosted
        .as_ref()
        .map(|h| h.cancel.clone())
        .unwrap_or_default();
    let owner_cancel = cancel.clone();
    let close_sender = viewer_sender.clone();
    let (monitor_sender, _monitor_receiver) = hosted
        .as_ref()
        .map(|h| (h.monitor.clone(), h.monitor.subscribe()))
        .unwrap_or_else(|| tokio::sync::watch::channel(None));
    let (target_sender, _target_receiver) = hosted
        .as_ref()
        .map(|h| (h.target.clone(), h.target.subscribe()))
        .unwrap_or_else(|| tokio::sync::watch::channel(None));
    let owner_task = tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = owner_cancel.cancelled() => {let _=close_sender.send(ViewerWindowEvent::Close);},
            _ = async {
                if let Err(error) = tokio::signal::ctrl_c().await {
                    tracing::warn!(%error, "Ctrl+C listener unavailable");
                    std::future::pending::<()>().await;
                }
            } => {
                owner_cancel.cancel();
                let _ = close_sender.send(ViewerWindowEvent::Close);
            },
        }
    });
    let task_cancel = cancel.clone();
    let terminal_sender = viewer_sender.clone();
    let terminal_alias = alias.clone();
    let connection_task = tokio::spawn(async move {
        let mut reporter = reporter;
        let result = run_viewer_connection_owner(
            task_alias,
            options,
            ViewingRequest {
                output: ViewerOutput::new(viewer_sender),
                display: display_receiver,
                owns_presence,
                monitor: monitor_sender,
                target: target_sender,
                target_id,
                assist,
                direct,
                client: hosted.and_then(|h| h.client),
            },
            &task_cancel,
            &mut reporter,
        )
        .await;
        if !task_cancel.is_cancelled()
            && let Err(error) = &result
        {
            if room_replaced(error) {
                // The same device reconnected in another window: this one
                // closes without an error.
                let _ = terminal_sender.send(ViewerWindowEvent::Close);
            } else if room_released(error) {
                // Ended by the other side (kicked, access revoked, ...): say
                // why in this window instead of letting it vanish.
                tracing::info!(reason = %error, "viewer session ended by the other side");
                let (progress_tx, progress_rx) = std::sync::mpsc::channel();
                let (display_tx, display_rx) = oneshot::channel();
                if terminal_sender
                    .send(ViewerWindowEvent::Reconnect {
                        alias: terminal_alias,
                        window: None,
                        progress: progress_rx,
                        display: display_tx,
                    })
                    .is_ok()
                {
                    let _ = progress_tx.send(ConnectionProgress::ended(format!("{error}")));
                    // The window fails a reconnect nobody acknowledges; take
                    // its display (and drop it) so the notice stays up.
                    tokio::spawn(async move {
                        let _ = display_rx.await;
                    });
                }
            } else {
                tracing::warn!(error = %format!("{error:#}"), "viewer connection failed");
                reporter(ConnectionProgress::from_error(error));
            }
        }
        result
    });

    let window_result = match window_key {
        #[cfg(feature = "desktop")]
        Some(key) => crate::ui::window_manager::viewer(
            key,
            crate::application::viewer::windows_presenter::ConnectingWindowsRunConfig {
                alias,
                progress: progress_receiver,
                session: viewer_receiver,
                display_sender,
            },
        )
        .await,
        _ => tokio::task::block_in_place(|| {
            run_connecting_viewer_window(alias, progress_receiver, viewer_receiver, display_sender)
        }),
    };
    cancel.cancel();
    let _ = owner_task.await;
    // The owner observes cancellation in every network wait and joins cleanup;
    // aborting this task would discard an in-flight room/peer owner.
    let connection_result = connection_task
        .await
        .context("controller connection task stopped unexpectedly")?;
    if let Err(error) = &connection_result {
        tracing::debug!(%error, "connection owner finished");
    }
    window_result.and(connection_result)
}

struct ViewerOutput {
    events: std::sync::mpsc::Sender<ViewerWindowEvent>,
    switcher: Option<DeviceSwitcher>,
    video: Option<ViewerCloseHandle>,
}

impl ViewerOutput {
    fn new(events: std::sync::mpsc::Sender<ViewerWindowEvent>) -> Self {
        Self { events, switcher: None, video: None }
    }
}

impl Presentation for ViewerOutput {
    type Client = AuthenticatedClient;
    type Display = ViewerDisplayHandle;
    type Video = NativeViewerSession;

    fn enable_switching(
        &mut self,
        client: Arc<AuthenticatedClient>,
        current: String,
        requests: tokio::sync::mpsc::Sender<SwitchRequest>,
        cancel: CancellationToken,
    ) {
        self.switcher = Some(DeviceSwitcher::new(client, current, requests, cancel));
    }

    fn switch_failed(&self, message: String) {
        if let Some(switcher) = &self.switcher {
            switcher.failed(message);
        }
    }

    /// The screen where the user picked a device becomes the new main window.
    async fn replace_room(
        &self,
        alias: &str,
        switching_device: bool,
        progress: ConnectionProgress,
        target: Option<(&str, &str)>,
        reporter: &mut ConnectionProgressReporter,
        cancel: &CancellationToken,
    ) -> Result<ViewerDisplayHandle> {
        let (progress_tx, progress_rx) = std::sync::mpsc::channel();
        let (display_tx, display_rx) = oneshot::channel();
        *reporter = Arc::new(move |progress| {
            let _ = progress_tx.send(progress);
        });
        reporter(progress);
        if let Some((id, url)) = target {
            reporter(ConnectionProgress::target(id, url));
        }
        self.events
            .send(ViewerWindowEvent::Reconnect {
                alias: alias.to_owned(),
                window: if switching_device {
                    self.switcher.as_ref().and_then(DeviceSwitcher::switching_window)
                } else {
                    None
                },
                progress: progress_rx,
                display: display_tx,
            })
            .map_err(|_| anyhow!("{}", t().session.error_media_window_closed))?;
        cancellable(cancel, async {
            display_rx.await.context(t().session.error_media_window_closed)
        })
        .await
    }

    fn listening(
        &mut self,
        peer: &Arc<NativePeer>,
        alias: &str,
        error: Option<String>,
    ) -> Result<()> {
        self.video = None;
        let closed = if error.is_some() {
            t().session.error_media_window_closed
        } else {
            t().session.error_audio_window_closed
        };
        self.events
            .send(ViewerWindowEvent::Listening(AudioView::new(peer.stream_control_handle(), error), alias.to_owned()))
            .map_err(|_| anyhow!("{closed}"))
    }

    fn playing(&mut self, mut viewer: NativeViewerSession) -> Result<()> {
        // Measurement aid (with FARWING_DEV_MIC_TONE): the microphone starts with
        // the picture instead of from the window's menu.
        if std::env::var_os("FARWING_DEV_MIC_ON").is_some()
            && let Err(error) = viewer.stream_control.set_microphone_enabled(true)
        {
            tracing::warn!(%error, "development microphone start failed");
        }
        if let Some(switcher) = &self.switcher {
            viewer.set_device_switch(switcher.clone());
        }
        let close = viewer.close_handle();
        let wake = viewer.window_wake();
        self.events
            .send(ViewerWindowEvent::Playing(Box::new(viewer)))
            .map_err(|_| anyhow!("{}", t().session.error_video_window_closed))?;
        // The window can take the session before its next UI update (up to 33 ms).
        if let Some(wake) = wake {
            wake();
        }
        self.video = Some(close);
        Ok(())
    }

    fn close_video(&mut self) {
        if let Some(handle) = self.video.take() {
            handle.close();
        }
    }

    async fn launch_video(
        &self,
        peer: &Arc<NativePeer>,
        input: VideoInput,
        alias: &str,
        display: ViewerDisplayHandle,
    ) -> Result<NativeViewerSession> {
        let profile = input.profile;
        let mut viewer = NativeViewerSession::launch(ViewerLaunchConfig {
            codec: input.codec,
            decoder: profile.decoder,
            title: format!("{}{alias}", crate::VIEWER_TITLE_PREFIX),
            initial_width: profile.local_display.width,
            initial_height: profile.local_display.height,
            frame_rate: profile.stream_fps,
            performance: input.performance,
            stream_control: peer.stream_control_handle(),
            display,
        })
        .await?;
        viewer.attach_screen_playback(peer, profile, alias, input.index);
        Ok(viewer)
    }
}

impl VideoPlayer for NativeViewerSession {
    fn video_sink(&self) -> VideoFrameSink {
        NativeViewerSession::video_sink(self)
    }

    fn ensure_running(&self) -> Result<()> {
        NativeViewerSession::ensure_running(self)
    }

    async fn startup(&mut self) -> Result<()> {
        NativeViewerSession::startup(self).await
    }
}

pub async fn run_native_viewer_session(
    connection: ControllerConnection,
    viewer: NativeViewerSession,
) -> Result<()> {
    let close_handle = viewer.close_handle();
    let close_on_session_end = close_handle.clone();
    let close_on_interrupt = close_handle;
    let (shutdown, shutdown_rx) = oneshot::channel();
    let keep_alive = tokio::spawn(async move {
        let result = connection.keep_alive(shutdown_rx).await;
        close_on_session_end.close();
        result
    });
    let interrupt = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            close_on_interrupt.close();
        }
    });
    let viewer_result = viewer.run();
    interrupt.abort();
    let _ = shutdown.send(());
    keep_alive
        .await
        .context("controller shutdown task failed")??;
    viewer_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn output_can_stop_a_player_owned_by_the_window() -> Result<()> {
        use crate::diagnostics::performance::PerformanceMonitor;
        use crate::features::stream_control::NativeEndpoints;
        use crate::media::{LocalDisplayInfo, VideoCodec, selection::DecoderPreference};

        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let performance = PerformanceMonitor::new("");
        let (control, _, _) = StreamControlHandle::new(
            profile,
            performance.clone(),
            NativeEndpoints::native(),
            crate::protocol::peer::hello(&[]),
        );
        let player = NativeViewerSession::launch(ViewerLaunchConfig {
            codec: VideoCodec::H264,
            decoder: DecoderPreference::from_hardware(false),
            title: "test".into(),
            initial_width: 640,
            initial_height: 480,
            frame_rate: 30,
            performance,
            stream_control: control,
            display: ViewerDisplayHandle::default(),
        })
        .await?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut output = ViewerOutput::new(sender);
        output.playing(player)?;
        let ViewerWindowEvent::Playing(mut player) = receiver.try_recv()? else {
            panic!("expected a video player");
        };
        VideoPlayer::ensure_running(&*player)?;
        output.close_video();
        // The player is still held by the window, so Drop cannot stop the worker.
        let startup = VideoPlayer::startup(&mut *player);
        assert!(tokio::time::timeout(Duration::from_secs(2), startup).await?.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn replacing_the_display_redirects_progress_without_cancelling_the_viewer() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let output = ViewerOutput::new(sender);
        let cancel = CancellationToken::new();
        let mut reporter: ConnectionProgressReporter = Arc::new(drop);
        let application = tokio::task::spawn_blocking(move || {
            let ViewerWindowEvent::Reconnect { alias, window, progress, display } =
                receiver.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected a replacement display");
            };
            assert_eq!(alias, "desktop");
            assert!(window.is_none());
            assert!(display.send(ViewerDisplayHandle::default()).is_ok());
            progress
        });
        output
            .replace_room(
                "desktop",
                false,
                ConnectionProgress::working(4, "reconnecting", ""),
                Some(("device", "image")),
                &mut reporter,
                &cancel,
            )
            .await
            .unwrap();
        reporter(ConnectionProgress::ready("connected"));
        let progress = application.await.unwrap();
        assert_eq!(progress.try_recv().unwrap().step, 4);
        let image = progress.try_recv().unwrap().background.unwrap();
        assert_eq!((image.device_id.as_str(), image.url.as_str()), ("device", "image"));
        assert_eq!(progress.try_recv().unwrap().detail, "connected");
        assert!(!cancel.is_cancelled());
    }
}
