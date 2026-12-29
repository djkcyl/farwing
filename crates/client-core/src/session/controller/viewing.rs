//! Viewing sessions, playback transitions, reconnection and cancellation.
use super::connection::{ControllerConnection, PlaybackSummary, ServiceClient, VideoInput};
use super::progress::{ConnectionProgress, ConnectionProgressReporter, report_progress};
use super::resolve::{resolve_assist, resolve_connection_with_client};
use super::target::UPDATE_PROBE_INTERVAL;
use super::{
    RECOVERY_LIMIT, Recovery, await_media_startup, cancellable, recovery_for,
    retry_session_failure, room_released, wait_before_rebuild,
};
use crate::account::client::AccountClient;
use crate::features::stream_control::controller::handle::take_dev_audio_switch;
use crate::i18n::t;
use crate::media::{ConnectionMediaOptions, VideoCodec};
use crate::transport::direct::LocalDevice;
use anyhow::{Context as _, Result};
use farwing_net::rtc::VideoFrameSink;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// The application owns the credentials, local device and standalone presence.
pub trait ViewerClient: ServiceClient + Sized {
    fn from_saved_session() -> Result<Self>;
    fn guest_with_runtime() -> Result<Self>;
    fn local_device() -> Result<LocalDevice>;
    fn close(&self) -> impl Future<Output = ()> + Send;
    fn run_presence(
        self: Arc<Self>,
        stop: CancellationToken,
        cancel: CancellationToken,
    ) -> impl Future<Output = ()> + Send;
}

pub type ViewerPeer<P> = <<P as Presentation>::Client as ServiceClient>::Peer;
type ViewingConnection<P> = ControllerConnection<ViewerPeer<P>>;

#[derive(Clone)]
pub struct ViewerTarget {
    pub device_id: String,
    pub alias: String,
}

pub struct SwitchRequest {
    pub from: String,
    pub target: ViewerTarget,
}

/// The presentation backend owns display resources and any active player.
/// A replacement completes only after the old display has released its input.
pub trait Presentation: Send + Sync {
    type Client: ViewerClient;
    type Display: Send;
    type Video: VideoPlayer;

    fn enable_switching(
        &mut self,
        client: Arc<Self::Client>,
        current: String,
        requests: mpsc::Sender<SwitchRequest>,
        cancel: CancellationToken,
    );
    fn switch_failed(&self, message: String);

    /// A multi-window frontend can hand the switch to a second viewer owner.
    /// That owner resolves the target and starts playback while this one stays live.
    /// Return false to replace this room in place instead.
    fn open_switch_window(&self, _target: &ViewerTarget) -> bool {
        false
    }

    fn replace_room(
        &self,
        alias: &str,
        switching_device: bool,
        progress: ConnectionProgress,
        target: Option<(&str, &str)>,
        reporter: &mut ConnectionProgressReporter,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<Self::Display>> + Send;

    fn listening(
        &mut self,
        peer: &Arc<ViewerPeer<Self>>,
        alias: &str,
        error: Option<String>,
    ) -> Result<()>;
    fn launch_video(
        &self,
        peer: &Arc<ViewerPeer<Self>>,
        input: VideoInput,
        alias: &str,
        display: Self::Display,
    ) -> impl Future<Output = Result<Self::Video>> + Send;
    fn playing(&mut self, video: Self::Video) -> Result<()>;
    fn close_video(&mut self);
}

/// The decoder accepts encoded frames before its first frame is ready.
pub trait VideoPlayer: Send {
    fn video_sink(&self) -> VideoFrameSink;
    fn ensure_running(&self) -> Result<()>;
    fn startup(&mut self) -> impl Future<Output = Result<()>> + Send;
}

pub struct ViewingRequest<P: Presentation> {
    pub client: Option<Arc<P::Client>>,
    pub output: P,
    pub display: oneshot::Receiver<P::Display>,
    pub owns_presence: bool,
    pub monitor:
        tokio::sync::watch::Sender<Option<crate::diagnostics::performance::PerformanceMonitor>>,
    pub target: tokio::sync::watch::Sender<Option<ViewerTarget>>,
    pub target_id: Option<String>,
    pub assist: Option<crate::account::assist::AssistRequest>,
    pub direct: Option<super::direct::DirectRequest>,
}

pub async fn run_viewer_connection_owner<P: Presentation>(
    alias: String,
    options: ConnectionMediaOptions,
    request: ViewingRequest<P>,
    cancel: &CancellationToken,
    reporter: &mut ConnectionProgressReporter,
) -> Result<()> {
    let ViewingRequest {
        mut output,
        display: display_receiver,
        owns_presence,
        monitor,
        target,
        target_id,
        assist,
        direct,
        client: hosted_client,
    } = request;
    if let Some(request) = direct {
        // No account and no server: the direct endpoint is the session owner.
        return super::direct::run_owner(
            alias,
            options,
            request,
            output,
            display_receiver,
            monitor,
            target,
            cancel,
            reporter,
        )
        .await;
    }
    let presence_stop = CancellationToken::new();
    let mut presence_task = None;
    let mut account_owner = None;
    let mut record = super::record::VisitRecord::<P::Client>::start(monitor.subscribe());
    let result = async {
        let client = match hosted_client.clone() {
            Some(client) => client,
            None => match P::Client::from_saved_session() {
                Ok(client) => Arc::new(client),
                // Without an account this device can still ask a host to
                // admit it (trusted device or visitor).
                Err(error)
                    if assist.is_some()
                        && error
                            .downcast_ref::<crate::account::client::NoSavedSession>()
                            .is_some() =>
                {
                    Arc::new(P::Client::guest_with_runtime()?)
                }
                Err(error) => return Err(error),
            },
        };
        account_owner = Some(Arc::clone(&client));
        let mut resolved = if let Some(request) = assist {
            cancellable(cancel, resolve_assist(client, &alias, options, request, Some(reporter))).await?
        } else {
            cancellable(cancel, resolve_connection_with_client(client, &alias, options, Some(reporter), target_id.as_deref())).await?
        };
        // A standalone viewer owns account presence only. Revocation still
        // closes the viewer even when it has an independent signal connection.
        if owns_presence && !resolved.client.account().is_guest() {
            let client = Arc::clone(&resolved.client);
            let stop = presence_stop.clone();
            let cancel = cancel.clone();
            presence_task = Some(tokio::spawn(client.run_presence(stop, cancel)));
        }
        let mut display = cancellable(cancel, async { display_receiver.await.context("player display was not created") }).await?;
        let (switch_sender, mut switch_receiver) = mpsc::channel::<SwitchRequest>(1);
        let mut retries = 0;
        let mut update_started = None;
        // Set while a lost session is being recovered.
        let mut recovering = None::<Instant>;
        loop {
            monitor.send_replace(None);
            target.send_replace(Some(ViewerTarget {
                device_id: resolved.target_device_id.clone(), alias: resolved.summary.alias.clone(),
            }));
            let update_attempt = resolved.refresh_after_upgrade;
            let mut controller = match resolved.connect(Some(reporter), cancel, &mut retries).await {
                Ok(controller) => controller,
                // A session lost earlier keeps recovering: rebuild with
                // backoff, or wait for the device, for up to five minutes.
                Err(error) if !cancel.is_cancelled()
                    && !update_attempt
                    && recovering.is_some_and(|since: Instant| since.elapsed() < RECOVERY_LIMIT)
                    && recovery_for(&error, resolved.assist.is_some()) != Recovery::Fatal =>
                {
                    retries += 1;
                    let since = recovering.expect("checked above");
                    wait_before_rebuild(
                        resolved.client.account(), &resolved.target_device_id, resolved.assist.is_some(),
                        &error, retries, since, reporter, cancel,
                    ).await?;
                    continue;
                }
                Err(error) if !cancel.is_cancelled() && retry_session_failure(&error) && retries < 5 => {
                    retries += 1;
                    resolved.refresh_after_upgrade |= update_attempt;
                    reporter(ConnectionProgress::working(4, t().session.progress_reconnecting, (t().session.progress_retry_count)(&format!("{error:#}"), retries)));
                    if update_attempt {
                        cancellable(cancel,async {tokio::time::sleep(UPDATE_PROBE_INTERVAL).await;Ok(())}).await?;
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            // Reset the full-session retry budget on peer connected.
            monitor.send_replace(Some(controller.performance_monitor()));
            // During an update, a connected peer is not enough: retain the
            // retry budget until media startup succeeds, otherwise repeated
            // disconnects before the first frame could reset it indefinitely.
            if !update_attempt { retries = 0; }
            output.enable_switching(
                Arc::clone(&resolved.client),
                resolved.target_device_id.clone(),
                switch_sender.clone(),
                cancel.clone(),
            );
            let session_control = controller.stream_control_handle();
            record.connected(&session_control);
            if let Some((on, off)) = take_dev_audio_switch() {
                let control = session_control.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(on)).await;
                    tracing::info!("dev: audio only");
                    control.request_audio_only(true);
                    tokio::time::sleep(Duration::from_secs(off - on)).await;
                    tracing::info!("dev: the picture again");
                    control.request_audio_only(false);
                });
            }
            record.bind(
                Some(Arc::clone(&resolved.client)),
                &resolved.visit,
                &resolved.target_device_id,
                &resolved.controller_device_id,
                None,
            );
            // Marked host input is valid when controlling another device from
            // this desktop. Keep it out of an actual local loopback session.
            session_control.mouse().set_host_input_allowed(
                resolved.target_device_id != resolved.client.account().device_id());
            session_control.request_audio_only(resolved.profile.audio_only);
            let mut modes = session_control.audio_mode_requests();
            let mut playback = Playback {
                alias: &resolved.summary.alias,
                output: &mut output,
                cancel,
            };
            if let Err(error) = playback.start(&mut controller, display, reporter).await {
                let error = controller.close_after_startup_error(error).await;
                if update_attempt && !cancel.is_cancelled() && retry_session_failure(&error) && retries < 5 {
                    retries += 1;
                    resolved.refresh_after_upgrade = true;
                    let started = update_started.context(t().session.error_update_state_lost)?;
                    display = output.replace_room(&resolved.summary.alias, false, ConnectionProgress::updating(started), resolved.target_image(), reporter, cancel).await?;
                    cancellable(cancel, async {
                        tokio::time::sleep(UPDATE_PROBE_INTERVAL).await;
                        Ok(())
                    }).await?;
                    continue;
                }
                return Err(error);
            }
            if update_attempt {tracing::info!("media resumed after controlled update");update_started=None;}
            if let Some(since) = recovering.take() {
                tracing::info!(elapsed_ms = since.elapsed().as_millis(), "session recovered");
            }
            retries=0;
            if !cancel.is_cancelled() && let Some(assist) = &mut resolved.assist
                && let Err(error) = assist.remember_success(resolved.client.account()).await {
                tracing::warn!(%error, "connected assistance code was not saved");
                reporter(ConnectionProgress::ready((t().session.connected_code_not_saved)(&error.to_string())));
            }
            // Retain this viewer's observation while the old room closes.
            let upgrade = session_control.remote_upgrade();
            let upgrade_deadline = async {
                if let Some(upgrade) = &upgrade {
                    upgrade.wait_for_disconnect_grace().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::pin!(upgrade_deadline);
            let alive = controller.forwarder.session.end_waiter();
            tokio::pin!(alive);
            let mut next_connection = None;
            let result = loop {
                tokio::select! {
                    result = &mut alive => break result,
                    _ = &mut upgrade_deadline => {
                        break Ok(());
                    }
                    _ = cancel.cancelled() => {
                        break Ok(());
                    }
                    changed = modes.changed() => {
                        if changed.is_err() { continue; }
                        let wanted = *modes.borrow_and_update();
                        if wanted == controller.profile.audio_only { continue; }
                        if let Err(error) = playback.switch(&mut controller, reporter, wanted).await {
                            break Err(error);
                        }
                        resolved.profile.audio_only = controller.profile.audio_only;
                    }
                    Some(request) = switch_receiver.recv() => {
                        if request.from != resolved.target_device_id || request.target.device_id == resolved.target_device_id { continue; }
                        if playback.output.open_switch_window(&request.target) {
                            continue;
                        }
                        // Revalidate the real ID while the old room continues playing.
                        let next = cancellable(cancel, resolve_connection_with_client(
                            Arc::clone(&resolved.client), &request.target.alias, options, None,
                            Some(&request.target.device_id))).await;
                        let next = match next {
                            Ok(next) => next,
                            Err(error) => {
                                playback.output.switch_failed((t().session.error_switch_failed)(&error.to_string()));
                                continue;
                            }
                        };
                        // The UI releases input and joins every old screen/decoder,
                        // retaining the window in which the user selected the device.
                        let progress = ConnectionProgress::working(
                            1,
                            t().session.progress_switching_device,
                            (t().session.progress_connecting_to)(&next.summary.alias),
                        );
                        let new_display = playback.output.replace_room(
                            &next.summary.alias, true, progress,
                            next.target_image(), reporter, cancel,
                        ).await?;
                        next_connection = Some((next, new_display));
                        break Ok(());
                    }
                }
            };
            let result = result.and(controller.close().await);
            if cancel.is_cancelled() {
                output.close_video();
                // Closing the viewer can race the observed server leave. Keep
                // that reason for the main window instead of losing it here.
                return match result {
                    Err(error) if room_released(&error) => Err(error),
                    _ => Ok(()),
                };
            }
            if let Some(upgrade) = &upgrade { upgrade.retire(); }
            if let Some((next, new_display)) = next_connection {
                display = new_display;
                // Another device: another record.
                std::mem::replace(&mut record, super::record::VisitRecord::start(monitor.subscribe()))
                    .finish()
                    .await;
                resolved = next;
                retries = 0;
                continue;
            }
            if let Some(started) = upgrade.as_ref().and_then(|upgrade| upgrade.started_at()) {
                update_started = Some(started);
                // A preceding update-start notice makes loss of the OLD room
                // expected. Once it ends, immediately check readiness instead of
                // waiting out a UI countdown. Ordinary room leave remains final.
                tracing::info!("old update session ended; checking target readiness immediately");
                resolved.preferences = Some(session_control.preferences());
                resolved.audio_preferences = Some(session_control.playback().settings());
                resolved.refresh_after_upgrade = true;
                retries = 0;
                display = output.replace_room(&resolved.summary.alias, false, ConnectionProgress::updating(started), resolved.target_image(), reporter, cancel).await?;
                continue;
            }
            match result {
                Err(error) if recovery_for(&error, resolved.assist.is_some()) != Recovery::Fatal => {
                    resolved.preferences = Some(session_control.preferences());
                    resolved.audio_preferences = Some(session_control.playback().settings());
                    retries += 1;
                    if recovering.is_none() {
                        record.reconnecting();
                    }
                    recovering.get_or_insert_with(Instant::now);
                    let progress = ConnectionProgress::working(4, t().session.progress_reconnecting, format!("{error:#}"));
                    display = output.replace_room(&resolved.summary.alias, false, progress, resolved.target_image(), reporter, cancel).await?;
                }
                result => {
                    output.close_video();
                    return result;
                }
            }
        }
    }.await;
    record.finish().await;
    monitor.send_replace(None);
    presence_stop.cancel();
    if let Some(task) = presence_task {
        let _ = task.await;
    }
    if hosted_client.is_none()
        && let Some(client) = account_owner
    {
        client.close().await;
    }
    if cancel.is_cancelled() && !result.as_ref().is_err_and(|error| room_released(error)) {
        Ok(())
    } else {
        result
    }
}

/// Account and direct views share the same player startup and mode changes.
pub(super) struct Playback<'a, P> {
    pub alias: &'a str,
    pub output: &'a mut P,
    pub cancel: &'a CancellationToken,
}

impl<P: Presentation> Playback<'_, P> {
    pub async fn start(
        &mut self,
        controller: &mut ViewingConnection<P>,
        display: P::Display,
        reporter: &ConnectionProgressReporter,
    ) -> Result<()> {
        if controller.profile.audio_only {
            cancellable(
                self.cancel,
                await_media_startup(
                    controller.forwarder.session.end_waiter(),
                    controller.start_listening(),
                ),
            )
            .await?;
            reporter(ConnectionProgress::ready(t().session.connected_audio_only));
            self.output.listening(&controller.peer, self.alias, None)
        } else {
            present_video(
                controller,
                self.alias,
                display,
                reporter,
                self.cancel,
                self.output,
            )
            .await
        }
    }

    pub async fn switch(
        &mut self,
        controller: &mut ViewingConnection<P>,
        reporter: &mut ConnectionProgressReporter,
        audio_only: bool,
    ) -> Result<()> {
        let control = controller.stream_control_handle();
        control.mouse().disable();
        let progress = ConnectionProgress::working(
            1,
            if audio_only {
                t().session.progress_switching_to_audio
            } else {
                t().session.progress_restoring_picture
            },
            t().session.progress_switching_media,
        );
        let display = self
            .output
            .replace_room(self.alias, false, progress, None, reporter, self.cancel)
            .await?;
        controller.profile.audio_only = audio_only;
        let switched = async {
            if !audio_only {
                if controller.profile.camera_only {
                    // Resuming all screens requires VIEW. Camera startup requests its own ID.
                    control.set_viewing_enabled(true);
                } else {
                    cancellable(self.cancel, control.set_video_enabled(true)).await?;
                }
            }
            self.start(controller, display, reporter).await
        }
        .await;
        match switched {
            Ok(()) => Ok(()),
            Err(error) if self.cancel.is_cancelled() => Err(error),
            Err(error) => {
                let _ = control.set_video_enabled(false).await;
                controller.profile.audio_only = true;
                control.request_audio_only(true);
                self.output.listening(
                    &controller.peer,
                    self.alias,
                    Some((t().session.error_media_switch_failed)(&format!(
                        "{error:#}"
                    ))),
                )
            }
        }
    }
}

async fn present_video<P: Presentation>(
    controller: &mut ViewingConnection<P>,
    alias: &str,
    display: P::Display,
    reporter: &ConnectionProgressReporter,
    cancel: &CancellationToken,
    output: &mut P,
) -> Result<()> {
    let session = Arc::clone(&controller.forwarder.session);
    let (mut viewer, playback) = cancellable(
        cancel,
        await_media_startup(
            session.ended(),
            start_player(controller, alias, reporter, display, output),
        ),
    )
    .await?;
    cancellable(
        cancel,
        await_media_startup(session.ended(), async {
            tokio::time::timeout(Duration::from_secs(30), viewer.startup())
                .await
                .context(t().session.error_picture_timeout)?
        }),
    )
    .await?;
    let route = controller
        .session_peer()
        .selected_route_details()
        .await
        .unwrap_or_else(|| t().session.connected.into());
    reporter(ConnectionProgress::ready(format!(
        "{route} · {} · {}",
        playback.codec,
        controller.performance_monitor().snapshot().decoder
    )));
    tracing::info!(device=alias,codec=playback.codec,track=%playback.track_id,"viewer entered playback");
    output.playing(viewer)
}

async fn start_player<P: Presentation>(
    controller: &mut ViewingConnection<P>,
    alias: &str,
    reporter: &ConnectionProgressReporter,
    display: P::Display,
    output: &P,
) -> Result<(P::Video, PlaybackSummary)> {
    report_progress(
        Some(reporter),
        9,
        t().session.progress_preparing_picture,
        "",
    );
    let input = controller.prepare_video().await?;
    let (format, codec) = match input.codec {
        VideoCodec::H264 => ("H.264/AVC", "H.264"),
        VideoCodec::H265 => ("H.265/HEVC", "H.265"),
        VideoCodec::Av1 => ("AV1", "AV1"),
    };
    report_progress(
        Some(reporter),
        10,
        t().session.progress_format_chosen,
        format,
    );
    let mode = if input.profile.decoder.mode.hardware() {
        t().session.hardware_decoding_preferred
    } else {
        t().session.software_decoding
    };
    report_progress(
        Some(reporter),
        11,
        t().session.progress_preparing_decoder,
        format!("{codec} · {mode}"),
    );
    let ssrc = input.track.ssrc;
    let track_id = input.track.id.clone();
    let performance = input.performance.clone();
    let viewer = output
        .launch_video(&controller.peer, input, alias, display)
        .await?;
    report_progress(
        Some(reporter),
        11,
        t().session.progress_decoder_ready,
        performance.snapshot().decoder.clone(),
    );
    viewer.ensure_running()?;
    let generation = controller
        .start_video(ssrc, viewer.video_sink(), Some(reporter))
        .await?;
    let ready = controller
        .forwarder
        .wait_for_video_keyframe_after(generation, Duration::from_secs(2))
        .await;
    viewer.ensure_running()?;
    if !ready {
        tracing::warn!("PLI 后 2 秒内未识别到完整参数集和关键帧，已继续等待后续关键帧");
        report_progress(
            Some(reporter),
            12,
            t().session.progress_still_waiting_picture,
            "",
        );
    } else {
        report_progress(
            Some(reporter),
            12,
            t().session.progress_picture_received,
            "",
        );
    }
    Ok((viewer, PlaybackSummary { track_id, codec }))
}
