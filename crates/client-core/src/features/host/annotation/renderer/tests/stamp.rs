//! Feed real controller requests into the existing host renderer and return
//! its wire responses, with no changes to the host's feature set.
use super::*;
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::{
    controller::handle::{
        ControlEndpoints, OutgoingControlMessage, StreamControlHandle,
        annotation::{MAX_POINTS, Point, StampLine, StampSpeed, Style},
    },
    wire,
};
use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
use crate::protocol::{annotation as ann, host_event, peer};
use tokio::sync::mpsc::UnboundedReceiver;

struct Session {
    control: StreamControlHandle,
    requests: UnboundedReceiver<OutgoingControlMessage>,
    host: Renderer<Surface>,
    context: Context,
}

impl Session {
    fn open() -> Result<Self> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let hello = peer::hello(&[peer::feature::ANNOTATION]);
        let (control, requests, _) = StreamControlHandle::new(
            profile,
            PerformanceMonitor::new(""),
            ControlEndpoints::watching(),
            hello.clone(),
        );
        control.set_viewing_enabled(false);
        control.set_data_channel_open(peer::channel::CONTROL, true);
        control.set_data_channel_open(peer::channel::SESSION, true);
        control.set_transport_connected(true);
        let req = peer::decode_hello(&control.hello_request(None).unwrap())?.unwrap();
        control.handle_protocol_message(&peer::hello_response(&hello, req.request_id))?;
        control.handle_protocol_message(&host_event::encode_permissions(vec![
            farwing_protocol::caps::ANNOTATION.into(),
        ]))?;
        control.handle_protocol_message(&wire::push(wire::SessionBody::Displays(
            wire::Displays {
                revision: 1,
                active: 2,
                displays: vec![wire::Display {
                    id: 2,
                    width: 1280,
                    height: 720,
                    ..Default::default()
                }],
            },
        )))?;
        control.annotation_register(1);
        control.annotation_toggle(true)?;
        let mut session = Self {
            control,
            requests,
            host: Renderer::default(),
            context: context(),
        };
        assert!(matches!(session.exchange()?, Op::Show(true)));
        Ok(session)
    }

    fn exchange(&mut self) -> Result<Op> {
        let frame = self.requests.try_recv()?;
        let request = ann::decode(&frame.payload)?.unwrap();
        let op = request.body.unwrap().op.unwrap();
        let result = self
            .host
            .exchange(self.context.clone(), &[&op], &CancellationToken::new())?[0];
        assert_eq!(result, Ok(()));
        self.control
            .handle_annotation(&ann::response(request.request_id, Ok(())))?;
        Ok(op)
    }

    fn image_policy(&mut self, allowed: bool) -> Result<()> {
        self.context.images_allowed = allowed;
        self.host
            .exchange(self.context.clone(), &[], &CancellationToken::new())?;
        self.control
            .handle_protocol_message(&host_event::encode_access(&host_event::Permissions {
                grants: vec![farwing_protocol::caps::ANNOTATION.into()],
                annotation_images: allowed,
            }))
    }

    fn place(&self) -> Result<()> {
        let image = image::RgbaImage::from_pixel(3, 2, image::Rgba([255, 0, 0, 128]));
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png)?;
        self.control.annotation_picture(
            1,
            2,
            [Point { x: 0.1, y: 0.1 }, Point { x: 0.9, y: 0.9 }],
            png.into_inner().into(),
            50,
        )
    }

    fn play(&self, lines: Vec<Vec<Point>>) -> Result<()> {
        self.control.annotation_stamp(
            1,
            2,
            lines
                .into_iter()
                .map(|points| StampLine {
                    points,
                    style: Style::default(),
                })
                .collect(),
            StampSpeed::Normal,
        )
    }

    fn ink(&self) -> &Model {
        &self.host.local.as_ref().unwrap().model
    }
}

fn line(n: usize) -> Vec<Point> {
    (0..n)
        .map(|i| Point {
            x: i as f32 / n as f32,
            y: 0.6,
        })
        .collect()
}

#[tokio::test]
async fn grouped_undo_preserves_existing_ink_and_whiteboard() -> Result<()> {
    let mut session = Session::open()?;
    let c = session.control.clone();
    c.annotation_board(1, 2, Some([255; 3]))?;
    session.exchange()?;
    c.annotation_begin(1, 2, line(2), Style::default())?;
    c.annotation_finish(1);
    session.exchange()?;
    let original = session.ink().strokes.clone();
    let mut lines = vec![line(31)];
    lines.extend((0..20).map(|_| line(2)));
    session.play(lines.clone())?;
    assert!(session.requests.is_empty());
    c.annotation_tick();
    let Op::Draw(first) = session.exchange()? else {
        panic!()
    };
    assert!(first.points.len() < lines[0].len());
    assert!(!c.annotation_snapshot().can_undo);
    assert!(c.annotation_begin(1, 2, line(2), Style::default()).is_err());
    for _ in 0..100 {
        if c.annotation_snapshot().stamp.is_none() {
            break;
        }
        c.annotation_tick();
        assert!(matches!(session.exchange()?, Op::Draw(_)));
    }
    let finished = session.ink().strokes.clone();
    assert_eq!(finished.len(), lines.len() + 1);
    let strokes = c.annotation_strokes(2);
    for (actual, expected) in strokes.iter().skip(1).zip(&lines) {
        assert_eq!(&actual.points, expected);
        assert_eq!(finished[&(2, actual.id)].points.len(), expected.len());
    }
    c.annotation_undo()?;
    for _ in 0..lines.len() {
        c.annotation_tick();
        assert!(matches!(session.exchange()?, Op::Erase(_)));
    }
    assert_eq!(session.ink().strokes, original);
    assert_eq!(session.ink().boards.len(), 1);
    assert!(c.annotation_snapshot().can_redo);
    c.annotation_redo()?;
    assert!(matches!(session.exchange()?, Op::Restore(_)));
    assert_eq!(session.ink().strokes, finished);
    Ok(())
}

#[tokio::test]
async fn playback_is_bounded_and_stop_commits_only_the_sent_prefix() -> Result<()> {
    let mut session = Session::open()?;
    let c = session.control.clone();
    c.annotation_board(1, 2, Some([255; 3]))?;
    session.exchange()?;
    session.play(vec![line(1000), line(2)])?;
    for _ in 0..150 {
        c.annotation_tick();
    }
    let pending = session.requests.len();
    assert!((2..100).contains(&pending));
    let progress = c.annotation_snapshot().stamp.unwrap();
    c.annotation_stop_stamp(99);
    assert!(!c.annotation_snapshot().stamp.unwrap().stopping);
    c.annotation_stop_stamp(1);
    for _ in 0..pending {
        c.annotation_tick();
        session.exchange()?;
    }
    assert!(session.requests.is_empty());
    assert!(c.annotation_snapshot().stamp.is_none());
    assert_eq!(session.ink().strokes.len(), 1);
    assert_eq!(
        c.annotation_strokes(2)[0].points,
        line(1000)[..progress.sent]
    );
    c.annotation_undo()?;
    assert!(matches!(session.exchange()?, Op::Clear(false)));
    assert!(session.ink().strokes.is_empty());
    assert_eq!(session.ink().boards.len(), 1);
    Ok(())
}

#[tokio::test]
async fn invalid_stamp_never_starts_and_revocation_discards_queued_ink() -> Result<()> {
    let session = Session::open()?;
    let c = &session.control;
    assert!(session.play(vec![line(2), line(MAX_POINTS)]).is_err());
    assert!(session.play(vec![line(2), vec![]]).is_err());
    assert!(
        session
            .play(vec![vec![Point {
                x: f32::NAN,
                y: 0.1
            }]])
            .is_err()
    );
    assert!(session.requests.is_empty());
    session.play(vec![line(100)])?;
    c.annotation_tick();
    let mut requests = session.requests;
    let pending = requests.try_recv()?;
    c.handle_protocol_message(&host_event::encode_permissions(vec![]))?;
    assert!(
        !c.annotation_message_current(pending.sequence, pending.annotation_generation.unwrap())
    );
    c.annotation_tick();
    assert!(requests.is_empty());
    assert!(c.annotation_snapshot().stamp.is_none());
    assert!(!c.annotation_snapshot().enabled);
    Ok(())
}

#[tokio::test]
async fn a_closed_or_switched_viewer_cannot_resume_stamping() -> Result<()> {
    let mut session = Session::open()?;
    let c = session.control.clone();
    c.annotation_register(2);
    session.play(vec![line(25)])?;
    c.annotation_leave(1);
    c.annotation_tick();
    assert!(session.requests.is_empty());
    assert!(!c.annotation_snapshot().can_undo);
    assert!(session.play(vec![line(4)]).is_err());

    c.annotation_stamp(
        2,
        2,
        vec![StampLine {
            points: line(80),
            style: Style::default(),
        }],
        StampSpeed::Fast,
    )?;
    c.annotation_tick();
    let frame = session.requests.try_recv()?;
    c.handle_protocol_message(&wire::push(wire::SessionBody::Displays(wire::Displays {
        revision: 2,
        active: 7,
        displays: vec![wire::Display {
            id: 7,
            width: 1280,
            height: 720,
            ..Default::default()
        }],
    })))?;
    c.annotation_tick();
    assert!(!c.annotation_message_current(frame.sequence, frame.annotation_generation.unwrap()));
    assert!(c.annotation_snapshot().stamp.is_none());
    assert!(session.requests.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_host_reset_discards_even_a_late_success_response() -> Result<()> {
    let mut session = Session::open()?;
    session.play(vec![line(40)])?;
    session.control.annotation_tick();
    let request = ann::decode(&session.requests.try_recv()?.payload)?.unwrap();
    session.control.handle_annotation(&ann::reset())?;
    session
        .control
        .handle_annotation(&ann::response(request.request_id, Ok(())))?;
    session.control.annotation_tick();
    let state = session.control.annotation_snapshot();
    assert!(!state.enabled && !state.busy && !state.can_undo);
    assert!(session.control.annotation_strokes(2).is_empty());
    assert!(session.requests.is_empty());
    Ok(())
}

#[tokio::test]
async fn color_stamps_keep_each_pens_color_and_width_on_legacy_hosts() -> Result<()> {
    let mut s = Session::open()?;
    let c = s.control.clone();
    let lines: Vec<_> = (0..28)
        .map(|i| StampLine {
            style: Style {
                argb: 0x90ff0088 + (i << 8),
                width: 1. + i as f32,
            },
            points: line(3),
        })
        .collect();
    let expected: Vec<_> = lines
        .iter()
        .map(|l| (l.style.argb, l.style.width))
        .collect();
    c.annotation_stamp(1, 2, lines, StampSpeed::Normal)?;
    for _ in 0..expected.len() {
        c.annotation_tick();
        assert!(matches!(s.exchange()?, Op::Draw(_)));
    }
    let colors = || {
        s.ink()
            .strokes
            .values()
            .map(|p| (p.color, p.width))
            .collect::<Vec<_>>()
    };
    assert_eq!(colors(), expected);
    c.annotation_undo()?;
    assert_eq!(s.exchange()?, Op::Clear(false));
    c.annotation_redo()?;
    s.exchange()?;
    assert_eq!(
        s.ink()
            .strokes
            .values()
            .map(|v| (v.color, v.width))
            .collect::<Vec<_>>(),
        expected
    );
    Ok(())
}

#[tokio::test]
async fn pictures_need_hello_and_live_permission_and_do_not_replace_ink() -> Result<()> {
    use crate::features::stream_control::controller::handle::annotation::PictureSupport::*;
    let mut s = Session::open()?;
    let c = s.control.clone();
    s.image_policy(true)?;
    assert_eq!(c.annotation_snapshot().pictures, Unsupported);
    assert!(s.place().is_err());
    assert!(s.requests.is_empty());
    s.image_policy(false)?;
    let hello = peer::hello(&[peer::feature::ANNOTATION, peer::feature::ANNOTATION_IMAGE]);
    c.handle_protocol_message(&peer::hello_response(&hello, 7))?;
    assert_eq!(c.annotation_snapshot().pictures, Disabled);
    assert!(s.place().is_err());
    assert!(s.requests.is_empty());
    s.image_policy(true)?;
    assert_eq!(c.annotation_snapshot().pictures, Enabled);
    s.place()?;
    assert!(matches!(s.exchange()?, Op::Picture(_)));
    let bitmap = s.ink().pictures.values().next().unwrap();
    assert_eq!((bitmap.width, bitmap.height), (3, 2));
    assert_eq!(&bitmap.pixels[..4], &[0, 0, 64, 64]);
    s.play(vec![line(2)])?;
    c.annotation_tick();
    s.exchange()?;
    c.annotation_undo()?;
    assert!(matches!(s.exchange()?, Op::Erase(_)));
    assert_eq!(s.ink().pictures.len(), 1);
    c.annotation_redo()?;
    s.exchange()?;
    c.annotation_clear()?;
    s.exchange()?;
    assert!(s.ink().pictures.is_empty() && s.ink().strokes.is_empty());
    c.annotation_undo()?;
    assert!(matches!(s.exchange()?, Op::Restore(_)));
    assert!(matches!(s.exchange()?, Op::Picture(_)));
    c.annotation_erase_picture(2, Point { x: 0.5, y: 0.5 })?;
    assert!(matches!(s.exchange()?, Op::Erase(_)));
    assert!(s.ink().pictures.is_empty());
    c.annotation_undo()?;
    s.exchange()?;
    assert_eq!(s.ink().pictures.len(), 1);
    s.image_policy(false)?;
    assert!(s.ink().pictures.is_empty());
    assert_eq!(s.ink().strokes.len(), 1);
    assert_eq!(c.annotation_snapshot().pictures, Disabled);
    c.annotation_undo()?;
    assert_eq!(s.exchange()?, Op::Clear(false));
    assert!(!c.annotation_snapshot().can_undo);
    s.image_policy(true)?;
    s.place()?;
    let f = s.requests.try_recv()?;
    s.image_policy(false)?;
    assert!(!c.annotation_message_current(f.sequence, f.annotation_generation.unwrap()));
    assert!(!c.annotation_snapshot().busy);
    Ok(())
}

#[tokio::test]
async fn a_host_checks_consent_before_decoding_and_limits_pictures() -> Result<()> {
    let mut s = Session::open()?;
    let hello = peer::hello(&[peer::feature::ANNOTATION, peer::feature::ANNOTATION_IMAGE]);
    s.control
        .handle_protocol_message(&peer::hello_response(&hello, 8))?;
    s.image_policy(true)?;
    for _ in 0..ann::MAX_PICTURES {
        s.place()?;
        s.exchange()?;
    }
    assert!(s.place().is_err());
    let mut p = ann::Picture {
        id: 123,
        screen: 2,
        left: 0.,
        top: 0.,
        right: 0.75,
        bottom: 0.5,
        data: bytes::Bytes::from_static(b"invalid png"),
        opacity: 100,
    };
    assert!(p.valid());
    let mut ctx = s.context.clone();
    let mut host = Model::default();
    host.apply(&ctx, &Op::Show(true), Ok(())).unwrap();
    ctx.images_allowed = false;
    assert_eq!(
        host.apply(&ctx, &Op::Picture(p.clone()), Ok(())),
        Err(Refusal::NotAllowed)
    );
    ctx.images_allowed = true;
    assert_eq!(
        host.apply(&ctx, &Op::Picture(p.clone()), Ok(())),
        Err(Refusal::Invalid)
    );
    assert!(host.pictures.is_empty());
    let too_wide = image::RgbaImage::new(ann::MAX_PICTURE_SIDE + 1, 8);
    let mut png = std::io::Cursor::new(Vec::new());
    too_wide.write_to(&mut png, image::ImageFormat::Png)?;
    p.data = png.into_inner().into();
    assert_eq!(
        host.apply(&ctx, &Op::Picture(p.clone()), Ok(())),
        Err(Refusal::Invalid)
    );
    assert!(host.pictures.is_empty());
    p.left = f32::NAN;
    assert!(!p.valid());
    p.left = 0.;
    p.data = vec![0u8; ann::MAX_PICTURE_BYTES + 1].into();
    assert!(!p.valid());
    Ok(())
}

#[tokio::test]
async fn revoking_images_during_restore_still_commits_the_confirmed_ink() -> Result<()> {
    let mut s = Session::open()?;
    let c = s.control.clone();
    let hello = peer::hello(&[peer::feature::ANNOTATION, peer::feature::ANNOTATION_IMAGE]);
    c.handle_protocol_message(&peer::hello_response(&hello, 8))?;
    s.image_policy(true)?;
    s.play(vec![line(2)])?;
    c.annotation_tick();
    s.exchange()?;
    s.place()?;
    s.exchange()?;
    c.annotation_clear()?;
    s.exchange()?;
    c.annotation_undo()?;
    s.image_policy(false)?;
    assert!(c.annotation_snapshot().busy);
    assert!(matches!(s.exchange()?, Op::Restore(_)));
    let stale = s.requests.try_recv()?;
    assert!(!c.annotation_message_current(stale.sequence, stale.annotation_generation.unwrap()));
    assert_eq!(s.ink().strokes.len(), 1);
    assert!(s.ink().pictures.is_empty());
    assert!(c.annotation_snapshot().can_undo);
    s.image_policy(true)?;
    s.place()?;
    let frame = ann::decode(&s.requests.try_recv()?.payload)?.unwrap();
    c.handle_annotation(&ann::response(
        frame.request_id,
        Err(ann::reason::NOT_ALLOWED),
    ))?;
    let state = c.annotation_snapshot();
    assert!(!state.uncertain && !state.busy && state.can_undo);
    assert_eq!(
        state.pictures,
        crate::features::stream_control::controller::handle::annotation::PictureSupport::Disabled
    );
    Ok(())
}
