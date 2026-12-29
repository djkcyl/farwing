//! Display and capture requests on the host (SESSION `Capture`, `Display`)
//! and its display list. The screen and display owners do the native work;
//! a refusal carries a [`display_reason`] the controller words.
use super::{Access, Backend, ScreenInfo, Screens, Target};
use crate::features::host::input::Access as _;
use crate::features::stream_control::publisher::{Received, valid};
use crate::features::stream_control::wire::{
    self, CaptureControl, DisplayOp, DisplayRequest, SessionBody, display_reason, stream_reason,
};
use anyhow::Result;
use farwing_protocol::peer::error_code;
use std::collections::BTreeMap;

/// The displays as one participant sees them: its video track of each and
/// its active display.
pub fn display_list<T: Target>(
    screens: &[ScreenInfo<T>],
    tracks: &BTreeMap<i32, usize>,
    active: i32,
    revision: u64,
) -> wire::Displays {
    let size = |(width, height): (u32, u32)| wire::Size { width, height };
    let displays = screens
        .iter()
        .map(|info| {
            let screen = &info.screen;
            let mut modes: Vec<_> = info
                .target
                .as_ref()
                .map(|t| t.modes().collect())
                .unwrap_or_default();
            modes.push((screen.width, screen.height));
            modes.sort_unstable();
            modes.dedup();
            let dpi = info.target.as_ref().and_then(|t| t.scale());
            wire::Display {
                id: screen.id,
                kind: info.kind as i32,
                name: info
                    .target
                    .as_ref()
                    .and_then(|target| crate::media::capture::monitor_name(target.name()))
                    .or_else(|| crate::media::capture::monitor_name(&screen.display_name))
                    .unwrap_or_default()
                    .to_owned(),
                primary: screen.primary,
                width: screen.width,
                height: screen.height,
                refresh_hz: screen.fps,
                hdr: screen.hdr,
                hdr_available: screen.hdr
                    || info.target.as_ref().is_some_and(|t| t.hdr_supported()),
                modes: modes.into_iter().map(size).collect(),
                preferred: info
                    .target
                    .as_ref()
                    .and_then(|t| t.preferred_mode())
                    .map(size),
                initial: info
                    .initial
                    .filter(|initial| *initial != (screen.width, screen.height))
                    .map(size),
                scale: dpi.as_ref().map_or(0, |d| d.current),
                recommended_scale: dpi.as_ref().map_or(0, |d| d.recommended),
                scales: dpi.map(|d| d.supported.to_vec()).unwrap_or_default(),
                track: tracks.get(&screen.id).map_or(-1, |i| *i as i32),
                mirror: false,
                quarter_turns: 0,
            }
        })
        .collect();
    wire::Displays {
        revision,
        displays,
        active,
    }
}

pub use crate::features::host::displays::refuse;
use crate::features::host::displays::{self as policy, Capture, Refused};

/// Tell the other participants that this one changed the displays.
fn display_changed<B: Backend>(session: &Screens<B>) {
    let lease = session.authorization();
    crate::features::host::participants::display_changed(lease.participant(), &lease.nickname());
}

/// The answer to a `Capture` or `Display` request: the display list it
/// left, or why it was refused.
fn answer<B: Backend>(session: &Screens<B>, id: u32, result: &Result<()>) -> Vec<u8> {
    match result {
        Ok(()) => wire::response(id, SessionBody::Displays(session.display_list())),
        Err(error) => {
            let Refused(code, reason) = error
                .downcast_ref::<Refused>()
                .copied()
                .unwrap_or(Refused(error_code::INTERNAL, display_reason::FAILED));
            tracing::warn!(error = %format!("{error:#}"), "host display request refused or failed");
            wire::error_response(id, code, reason)
        }
    }
}

/// Display and capture messages of the session channel (`SESSION`).
pub async fn receive_session<B: Backend>(
    session: &mut Screens<B>,
    bytes: &[u8],
) -> Result<Received> {
    anyhow::ensure!(
        session.authorization().requested(),
        "{}",
        crate::i18n::t().features.peer_lease_expired
    );
    let Some(received) = wire::decode(bytes)? else {
        return Ok(Received::default());
    };
    if received.response {
        return Ok(Received::default());
    }
    let id = received.request_id;
    let Some(body) = received.body else {
        return Ok(Received::default());
    };
    tracing::debug!(message = body.name(), id, "host session message");
    let push = matches!(body, SessionBody::ReceiverStats(_));
    anyhow::ensure!(push || id != 0, "会话请求缺少标识");
    match body {
        SessionBody::Capture(capture) => {
            tracing::debug!(
                start = capture.start,
                screen_id = capture.screen_id,
                "host capture request"
            );
            let result = capture_request(session, &capture).await;
            Ok(Received {
                messages: vec![answer(session, id, &result)],
                refresh_state: true,
                media_active: (capture.start && result.is_ok()).then_some(true),
                ..Default::default()
            })
        }
        SessionBody::Display(request) => {
            tracing::info!(?request, "host display request");
            let result = display_request(session, request).await;
            if result.is_ok() {
                display_changed(session);
            }
            Ok(vec![answer(session, id, &result)].into())
        }
        SessionBody::StreamRequest(request) => {
            tracing::info!(?request, "host stream request");
            Ok(vec![stream_request(session, id, request)].into())
        }
        SessionBody::CameraRequest(request) => {
            tracing::info!(?request, "host camera request");
            let result = match request.op {
                Some(op) => session.camera_request(op).await,
                None => Err(refuse(error_code::BAD_REQUEST, display_reason::INVALID)),
            };
            let message = match &result {
                Ok(()) => wire::response(id, SessionBody::Cameras(session.camera_list())),
                Err(error) => {
                    let Refused(code, reason) = error
                        .downcast_ref::<Refused>()
                        .copied()
                        .unwrap_or(Refused(error_code::INTERNAL, display_reason::FAILED));
                    tracing::warn!(error = %format!("{error:#}"), "host camera request refused or failed");
                    wire::error_response(id, code, reason)
                }
            };
            Ok(Received {
                messages: vec![message],
                refresh_state: true,
                ..Default::default()
            })
        }
        SessionBody::Listen(listen) => {
            tracing::info!(start = listen.start, "host listen request");
            let result = session.set_listening(listen.start).await;
            let message = match &result {
                Ok(()) => wire::response(id, SessionBody::Listen(listen)),
                Err(error) => {
                    let Refused(code, reason) = error
                        .downcast_ref::<Refused>()
                        .copied()
                        .unwrap_or(Refused(error_code::INTERNAL, display_reason::FAILED));
                    tracing::warn!(error = %format!("{error:#}"), "host listen request refused or failed");
                    wire::error_response(id, code, reason)
                }
            };
            Ok(vec![message].into())
        }
        SessionBody::MicrophonePolicy(_) => Ok(Received::default()),
        SessionBody::ReceiverStats(stats) => {
            session.receiver_stats(&stats);
            Ok(Received::default())
        }
        other => {
            tracing::debug!(message = other.name(), "unsupported session request");
            Ok(vec![wire::error_response(id, error_code::UNSUPPORTED, "")].into())
        }
    }
}

async fn capture_request<B: Backend>(
    session: &mut Screens<B>,
    capture: &CaptureControl,
) -> Result<()> {
    let action =
        policy::capture_request(capture, crate::features::host::cameras::is_camera, || {
            session
                .authorization()
                .granted(farwing_protocol::caps::VIEW)
        })?;
    match action {
        Capture::Stop(id) => session.stop(id).await,
        Capture::Resume => session.resume_capture().await,
        Capture::Start {
            id,
            track: Some(track),
        } => session.start_on(id, Some(track)).await,
        Capture::Start { id, track: None } => session.start(id).await,
    }
}

async fn display_request<B: Backend>(
    session: &mut Screens<B>,
    request: DisplayRequest,
) -> Result<()> {
    let lease = session.authorization();
    let op = policy::display_request(
        request,
        || lease.display_allowed(),
        || lease.display_expansion_allowed(),
        || lease.updating(),
    )?;
    match op {
        DisplayOp::SetMode(mode) => {
            session.refresh()?;
            let info = session.info(mode.id)?;
            session.set_mode(info, mode.width, mode.height).await
        }
        DisplayOp::SetScale(scale) => {
            session.refresh()?;
            let info = session.info(scale.id)?;
            session.set_scale(info, scale.scale).await
        }
        DisplayOp::AddVirtual(add) => session.add_virtual(add.width, add.height, add.scale).await,
        DisplayOp::Remove(remove) => session.remove_virtual(remove.id).await,
        DisplayOp::EnterExclusive(enter) => session
            .enter_super(enter.width, enter.height, enter.scale)
            .await
            .map(drop),
        DisplayOp::ExitExclusive(_) => session.quit_super().await,
    }
}

/// A change of this participant's stream: the state it leads to, or why
/// it was refused.
fn stream_request<B: Backend>(
    session: &mut Screens<B>,
    id: u32,
    request: wire::StreamRequest,
) -> Vec<u8> {
    if session.authorization().updating() {
        // An update snapshots under this same screen owner lock. Do not
        // acknowledge settings that cannot survive it.
        return wire::error_response(id, error_code::BUSY, stream_reason::UPDATING);
    }
    let settings = request.apply(session.stream().into()).into();
    if !valid(&settings) {
        return wire::error_response(id, error_code::BAD_REQUEST, stream_reason::INVALID);
    }
    session.set_stream(settings);
    wire::response(id, SessionBody::Stream(session.stream_state()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::host::displays::fallback::Role;
    use crate::features::stream_control::wire::DisplayKind;

    #[derive(Clone, PartialEq, Eq)]
    struct Output(Role);
    impl Target for Output {
        fn source(&self) -> &str {
            "DISPLAY0"
        }
        fn identity(&self) -> &str {
            "monitor"
        }
        fn name(&self) -> &str {
            "Primary"
        }
        fn available(&self) -> bool {
            true
        }
        fn fallback_role(&self) -> Role {
            self.0
        }
        fn modes(&self) -> impl Iterator<Item = (u32, u32)> {
            [(1280, 720), (2560, 1440)].into_iter()
        }
        fn preferred_mode(&self) -> Option<(u32, u32)> {
            Some((1280, 720))
        }
        fn scale(&self) -> Option<super::super::Scale<'_>> {
            Some(super::super::Scale {
                current: 125,
                recommended: 100,
                supported: &[100, 125],
            })
        }
        fn hdr_supported(&self) -> bool {
            true
        }
    }
    fn screen(id: i32, width: u32, height: u32) -> crate::media::capture::Screen {
        crate::media::capture::Screen {
            id,
            device_name: String::new(),
            display_name: format!("DISPLAY{id}"),
            width,
            height,
            left: 0,
            top: 0,
            primary: id == 0,
            fps: 60,
            dpi_scale: None,
            hdr: false,
            adapter: 0,
            render_adapter: None,
            identity: None,
        }
    }

    #[test]
    fn only_a_borrowed_desktop_without_a_panel_needs_a_handoff() {
        let mut shared = ScreenInfo {
            screen: screen(2, 1280, 720),
            initial: None,
            target: Some(Output(Role::SharedVirtual)),
            kind: DisplayKind::Foreign,
        };
        shared.screen.identity = Some("shared".into());
        let mut panel = ScreenInfo {
            screen: screen(1, 1920, 1080),
            initial: None,
            target: Some(Output(Role::Physical)),
            kind: DisplayKind::Physical,
        };
        panel.screen.identity = Some("monitor".into());
        let mut state = super::super::headless::State::default();
        state.watch_shared(0, &shared.screen, &[shared.clone(), panel]);
        assert!(!state.owns_slot(0));
        let mut other = shared.clone();
        other.target = Some(Output(Role::Foreign));
        state.watch_shared(0, &shared.screen, &[other]);
        assert!(!state.owns_slot(0));
        state.watch_shared(0, &shared.screen, std::slice::from_ref(&shared));
        assert!(state.owns_slot(0) && state.knows_screen(2));
    }

    #[test]
    fn detached_fallback_waits_for_a_stable_physical_picture() {
        use crate::features::host::{displays::fallback::Maintenance, screens::Fallback};
        use std::time::{Duration, Instant};
        let mut watch = Maintenance::default();
        let start = Instant::now();
        let mut panel = screen(1, 1920, 1080);
        panel.identity = Some("monitor".into());
        let mut item = ScreenInfo {
            screen: panel,
            initial: None,
            target: Some(Output(Role::Physical)),
            kind: DisplayKind::Physical,
        };
        let mut candidate = |state: Fallback, item: &ScreenInfo<Output>, ready, ms| {
            state
                .unused_replacement(
                    &mut watch,
                    std::slice::from_ref(item),
                    |_| ready,
                    start + Duration::from_millis(ms),
                )
                .map(str::to_owned)
        };
        assert_eq!(candidate(Fallback::Detached, &item, false, 0), None);
        assert_eq!(candidate(Fallback::Detached, &item, true, 1000), None);
        assert_eq!(candidate(Fallback::Detached, &item, true, 2999), None);
        assert_eq!(
            candidate(Fallback::Detached, &item, true, 3000).as_deref(),
            Some("monitor")
        );
        assert_eq!(candidate(Fallback::Absent, &item, true, 4000), None);
        assert_eq!(
            candidate(Fallback::Active(screen(2, 1280, 720)), &item, true, 5000),
            None
        );
        item.kind = DisplayKind::Foreign;
        assert_eq!(candidate(Fallback::Detached, &item, true, 7000), None);
        item.kind = DisplayKind::Virtual;
        assert_eq!(candidate(Fallback::Detached, &item, true, 9000), None);
    }

    #[test]
    fn a_target_supplies_scale_hdr_and_deduplicated_modes() {
        let screens = [ScreenInfo {
            screen: screen(0, 2560, 1440),
            initial: None,
            target: Some(Output(Role::Physical)),
            kind: DisplayKind::Physical,
        }];
        let displays = display_list(&screens, &BTreeMap::new(), 0, 5);
        let current = &displays.displays[0];
        assert_eq!(current.name, "Primary");
        assert!(current.hdr_available && !current.hdr);
        assert_eq!(current.scale, 125);
        assert_eq!(current.recommended_scale, 100);
        assert_eq!(current.scales, [100, 125]);
        assert_eq!(current.modes.len(), 2);
        assert_eq!(
            current.preferred,
            Some(wire::Size {
                width: 1280,
                height: 720
            })
        );
    }

    #[test]
    fn the_list_shows_kinds_tracks_and_only_changed_initial_modes() {
        let screens: [ScreenInfo<Output>; 2] = [
            ScreenInfo {
                screen: screen(0, 2560, 1440),
                initial: Some((3840, 2160)),
                target: None,
                kind: DisplayKind::Physical,
            },
            ScreenInfo {
                screen: screen(7, 1920, 1080),
                initial: Some((1920, 1080)),
                target: None,
                kind: DisplayKind::Virtual,
            },
        ];
        let list = display_list(&screens, &BTreeMap::from([(7, 2)]), 7, 42);
        assert_eq!((list.revision, list.active), (42, 7));
        let [first, second] = &list.displays[..] else {
            panic!("two displays");
        };
        assert_eq!(first.kind(), DisplayKind::Physical);
        assert_eq!(
            first.initial,
            Some(wire::Size {
                width: 3840,
                height: 2160
            })
        );
        assert_eq!(first.track, -1);
        assert_eq!(first.name, "", "a numbered source is no name");
        assert_eq!(second.kind(), DisplayKind::Virtual);
        assert_eq!(second.initial, None, "unchanged");
        assert_eq!(second.track, 2);
        assert_eq!(
            second.modes,
            vec![wire::Size {
                width: 1920,
                height: 1080
            }]
        );
    }

    #[test]
    fn refusals_answer_with_their_reason() {
        let error = refuse(error_code::BUSY, display_reason::NO_FREE_TRACK).context("starting");
        let Refused(code, reason) = *error.downcast_ref::<Refused>().unwrap();
        assert_eq!(
            (code, reason),
            (error_code::BUSY, display_reason::NO_FREE_TRACK)
        );
    }
}
