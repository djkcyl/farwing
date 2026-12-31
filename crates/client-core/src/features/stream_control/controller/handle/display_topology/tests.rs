use super::*;
use crate::account::feature_ability::FeaturePolicy;
use crate::features::viewing_settings::DevicePreferences;
use crate::media::ConnectionMediaOptions;
use crate::protocol::{host_event, peer};
use farwing_protocol::caps;
use DisplayKind::{Exclusive, Physical};
use DisplayTopologyAction::{Enter, Exit};

const VIRTUAL: &[&str] = &[peer::feature::DISPLAY_VIRTUAL];
const GRANTS: &[&str] = &[caps::VIEW, caps::CONTROL, caps::DISPLAY];

fn controller(remembered_super_screen: Option<bool>) -> Result<(
    StreamControlHandle, mpsc::UnboundedReceiver<OutgoingControlMessage>, ConnectionMediaProfile,
)> {
    let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
    let (control, outgoing, _) = StreamControlHandle::new(
        profile, PerformanceMonitor::new(""), ControlEndpoints::watching(), peer::hello(&[]),
    );
    control.set_feature_policy(FeaturePolicy::direct());
    control.restore_device_preferences(DevicePreferences {
        remembered_super_screen, ..Default::default()
    });
    control.set_transport_connected(true);
    control.set_data_channel_open(peer::channel::CONTROL, true);
    Ok((control, outgoing, profile))
}

fn connect(control: &StreamControlHandle, features: &[&str], grants: &[&str]) -> Result<()> {
    control.set_data_channel_open(peer::channel::SESSION, true);
    control.handle_protocol_message(&peer::hello_response(&peer::hello(features), 1))?;
    let grants = grants.iter().copied().map(String::from).collect();
    control.handle_protocol_message(&host_event::encode_permissions(grants))
}

fn screen(revision: u64, kind: DisplayKind) -> SessionBody {
    SessionBody::Displays(wire::Displays {
        revision, active: 7,
        displays: vec![wire::Display {
            id: 7, kind: kind as i32, width: 1280, height: 720, ..Default::default()
        }],
    })
}

fn refused(id: u32) -> Vec<u8> {
    wire::error_response(id, "refused", wire::display_reason::NOT_ALLOWED)
}

#[test]
fn only_confirmed_topology_choices_change_the_remembered_state() -> Result<()> {
    let (control, mut outgoing, profile) = controller(None)?;
    connect(&control, VIRTUAL, GRANTS)?;
    let report = |rev, kind| control.handle_protocol_message(&wire::push(screen(rev, kind)));
    report(1, Physical)?;
    control.begin_video(profile);
    control.restore_super_screen(7, 2560, 1440, 125)?;
    assert!(outgoing.is_empty());

    let updates = control.device_preference_updates();
    let remembered = || updates.borrow().unwrap().remembered_super_screen;
    let mut apply = |action| -> Result<u32> {
        control.apply_display_topology(7, action)?;
        Ok(wire::decode(&outgoing.try_recv()?.payload)?.unwrap().request_id)
    };
    control.set_remember_super_screen(true);
    assert_eq!(remembered(), Some(false));
    let enter = Enter { width: 1920, height: 1080, dpi: 100 };
    let old = apply(enter)?;
    control.dismiss_display_topology();
    let id = apply(enter)?;
    control.handle_protocol_message(&refused(old))?;
    assert!(control.snapshot().topology.pending);
    control.handle_protocol_message(&wire::answer(id, Ok(())))?;
    assert_eq!(remembered(), Some(false));
    report(2, Exclusive)?;
    assert_eq!(remembered(), Some(true));
    control.topology_frame_presented(7, Instant::now());

    let id = apply(Exit)?;
    control.handle_protocol_message(&refused(id))?;
    assert_eq!(remembered(), Some(true));
    control.dismiss_display_topology();
    let id = apply(Exit)?;
    report(3, Physical)?;
    assert_eq!(remembered(), Some(true));
    control.handle_protocol_message(&wire::answer(id, Ok(())))?;
    assert_eq!(remembered(), Some(false));
    control.topology_frame_presented(7, Instant::now());
    control.begin_video(profile);
    control.restore_super_screen(7, 2560, 1440, 125)?;
    assert!(outgoing.is_empty());
    report(4, Exclusive)?;
    assert_eq!(remembered(), Some(false));
    control.set_remember_super_screen(false);
    assert_eq!(remembered(), None);
    control.set_remember_super_screen(true);
    assert_eq!(remembered(), Some(true));
    Ok(())
}

#[test]
fn reconnect_waits_for_fresh_displays_and_restores_once_at_current_size() -> Result<()> {
    let (control, mut outgoing, profile) = controller(Some(true))?;
    control.begin_video(profile);
    for (width, accepted) in [(2560, false), (3840, true)] {
        let restore = || control.restore_super_screen(7, width, 1440, 150);
        connect(&control, VIRTUAL, GRANTS)?;
        restore()?;
        assert!(outgoing.is_empty());
        control.handle_protocol_message(&wire::push(screen(1, Physical)))?;
        restore()?;
        let request = wire::decode(&outgoing.try_recv()?.payload)?.unwrap();
        let expected = wire::AddVirtual { width, height: 1440, scale: 150 };
        assert_eq!(request.body, Some(SessionBody::Display(DisplayRequest {
            op: Some(DisplayOp::EnterExclusive(expected)),
        })));
        if accepted {
            control.handle_protocol_message(&wire::response(request.request_id, screen(2, Exclusive)))?;
            assert!(control.snapshot().topology.reported);
            control.topology_frame_presented(7, Instant::now());
            control.handle_protocol_message(&wire::push(screen(3, Physical)))?;
        } else {
            control.handle_protocol_message(&refused(request.request_id))?;
            control.dismiss_display_topology();
        }
        restore()?;
        assert!(outgoing.is_empty());
        assert_eq!(control.preferences().device.unwrap().remembered_super_screen, Some(true));
        control.set_data_channel_open(peer::channel::SESSION, false);
    }
    Ok(())
}

#[test]
fn only_authorized_desktop_views_restore() -> Result<()> {
    let (control, outgoing, profile) = controller(Some(true))?;
    let audio = ConnectionMediaProfile { audio_only: true, ..profile };
    let camera = ConnectionMediaProfile { camera_only: true, ..profile };
    let headless = ConnectionMediaProfile { headless: true, ..profile };
    for (video, features, grants) in [
        (None, VIRTUAL, GRANTS),
        (Some(audio), VIRTUAL, GRANTS),
        (Some(camera), VIRTUAL, GRANTS),
        (Some(headless), VIRTUAL, GRANTS),
        (Some(profile), &[], GRANTS),
        (Some(profile), VIRTUAL, &[caps::VIEW, caps::CONTROL]),
        (Some(profile), VIRTUAL, &[caps::VIEW, caps::DISPLAY]),
        (Some(profile), VIRTUAL, &[caps::CONTROL, caps::DISPLAY]),
    ] {
        connect(&control, features, grants)?;
        control.handle_protocol_message(&wire::push(screen(1, Physical)))?;
        control.set_viewing_enabled(video.is_some());
        if let Some(mode) = video {
            control.begin_video(mode);
        }
        control.restore_super_screen(7, 1920, 1080, 100)?;
        assert!(outgoing.is_empty());
        assert_eq!(control.device_preferences().remembered_super_screen, Some(true));
        control.set_data_channel_open(peer::channel::SESSION, false);
    }
    Ok(())
}
