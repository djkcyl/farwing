use super::*;
use crate::account::feature_ability::FeaturePolicy;
use crate::features::viewing_settings::DevicePreferences;
use crate::media::ConnectionMediaOptions;
use crate::protocol::{host_event, peer};
use farwing_protocol::caps;

const GRANTS: &[&str] = &[caps::VIEW, caps::CONTROL, caps::DISPLAY];

fn controller() -> Result<(
    StreamControlHandle,
    mpsc::UnboundedReceiver<OutgoingControlMessage>,
    ConnectionMediaProfile,
)> {
    let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
    let (control, outgoing, _) = StreamControlHandle::new(
        profile,
        PerformanceMonitor::new(""),
        ControlEndpoints::watching(),
        peer::hello(&[]),
    );
    control.set_feature_policy(FeaturePolicy::direct());
    control.set_transport_connected(true);
    Ok((control, outgoing, profile))
}

fn handshake(control: &StreamControlHandle, features: &[&str], grants: &[&str]) -> Result<()> {
    control.set_data_channel_open(peer::channel::CONTROL, true);
    control.set_data_channel_open(peer::channel::SESSION, true);
    control.handle_protocol_message(&peer::hello_response(&peer::hello(features), 1))?;
    control.handle_protocol_message(&host_event::encode_permissions(
        grants.iter().map(|cap| (*cap).to_owned()).collect(),
    ))
}

fn screen(revision: u64, kind: DisplayKind) -> SessionBody {
    SessionBody::Displays(wire::Displays {
        revision,
        active: 7,
        displays: vec![wire::Display {
            id: 7,
            kind: kind as i32,
            width: 1280,
            height: 720,
            ..Default::default()
        }],
    })
}

#[test]
fn only_confirmed_topology_choices_change_the_remembered_state() -> Result<()> {
    let (control, mut outgoing, profile) = controller()?;
    handshake(&control, &[peer::feature::DISPLAY_VIRTUAL], GRANTS)?;
    control.handle_protocol_message(&wire::push(screen(1, DisplayKind::Physical)))?;
    control.begin_video(profile);
    control.restore_super_screen(7, 2560, 1440, 125)?;
    assert!(outgoing.is_empty());
    let updates = control.device_preference_updates();
    let remembered = || updates.borrow().unwrap().remembered_super_screen;
    control.set_remember_super_screen(true);
    assert_eq!(remembered(), Some(false));
    let enter = DisplayTopologyAction::Enter {
        width: 1920,
        height: 1080,
        dpi: 100,
    };
    control.apply_display_topology(7, enter)?;
    let dismissed = wire::decode(&outgoing.try_recv()?.payload)?.unwrap();
    control.dismiss_display_topology();
    control.apply_display_topology(7, enter)?;
    let request = wire::decode(&outgoing.try_recv()?.payload)?.unwrap();
    control.handle_protocol_message(&wire::answer(
        dismissed.request_id,
        Err(("refused", wire::display_reason::NOT_ALLOWED)),
    ))?;
    assert!(control.snapshot().topology.pending);
    control.handle_protocol_message(&wire::answer(request.request_id, Ok(())))?;
    assert_eq!(remembered(), Some(false));
    control.handle_protocol_message(&wire::push(screen(2, DisplayKind::Exclusive)))?;
    assert_eq!(remembered(), Some(true));
    control.topology_frame_presented(7, Instant::now());
    control.apply_display_topology(7, DisplayTopologyAction::Exit)?;
    let request = wire::decode(&outgoing.try_recv()?.payload)?.unwrap();
    control.handle_protocol_message(&wire::answer(
        request.request_id,
        Err(("refused", wire::display_reason::NOT_ALLOWED)),
    ))?;
    assert_eq!(remembered(), Some(true));
    control.dismiss_display_topology();
    control.apply_display_topology(7, DisplayTopologyAction::Exit)?;
    let request = wire::decode(&outgoing.try_recv()?.payload)?.unwrap();
    control.handle_protocol_message(&wire::push(screen(3, DisplayKind::Physical)))?;
    assert_eq!(remembered(), Some(true));
    control.handle_protocol_message(&wire::answer(request.request_id, Ok(())))?;
    assert_eq!(remembered(), Some(false));
    control.topology_frame_presented(7, Instant::now());
    control.begin_video(profile);
    control.restore_super_screen(7, 2560, 1440, 125)?;
    assert!(outgoing.is_empty());
    control.handle_protocol_message(&wire::push(screen(4, DisplayKind::Exclusive)))?;
    assert_eq!(remembered(), Some(false));
    control.set_remember_super_screen(false);
    assert_eq!(remembered(), None);
    control.set_remember_super_screen(true);
    assert_eq!(remembered(), Some(true));
    Ok(())
}

#[test]
fn reconnect_waits_for_fresh_displays_and_restores_once_at_current_size() -> Result<()> {
    let (control, mut outgoing, profile) = controller()?;
    control.restore_device_preferences(DevicePreferences {
        remembered_super_screen: Some(true),
        ..Default::default()
    });
    control.begin_video(profile);
    for width in [2560, 3840] {
        handshake(&control, &[peer::feature::DISPLAY_VIRTUAL], GRANTS)?;
        control.restore_super_screen(7, width, 1440, 150)?;
        assert!(outgoing.is_empty());
        control.handle_protocol_message(&wire::push(screen(1, DisplayKind::Physical)))?;
        control.restore_super_screen(7, width, 1440, 150)?;
        let request = wire::decode(&outgoing.try_recv()?.payload)?.unwrap();
        assert_eq!(
            request.body,
            Some(SessionBody::Display(DisplayRequest {
                op: Some(DisplayOp::EnterExclusive(wire::AddVirtual {
                    width,
                    height: 1440,
                    scale: 150
                }))
            }))
        );
        if width == 2560 {
            control.handle_protocol_message(&wire::answer(
                request.request_id,
                Err(("refused", wire::display_reason::NOT_ALLOWED)),
            ))?;
            control.dismiss_display_topology();
        } else {
            control.handle_protocol_message(&wire::response(
                request.request_id,
                screen(2, DisplayKind::Exclusive),
            ))?;
            assert!(control.snapshot().topology.reported);
            control.topology_frame_presented(7, Instant::now());
            control.handle_protocol_message(&wire::push(screen(3, DisplayKind::Physical)))?;
        }
        control.restore_super_screen(7, width, 1440, 150)?;
        assert!(outgoing.is_empty());
        assert_eq!(
            control
                .preferences()
                .device
                .unwrap()
                .remembered_super_screen,
            Some(true)
        );
        control.set_data_channel_open(peer::channel::SESSION, false);
    }
    Ok(())
}

#[test]
fn data_audio_camera_and_unavailable_displays_do_not_restore() -> Result<()> {
    let (control, outgoing, profile) = controller()?;
    control.restore_device_preferences(DevicePreferences {
        remembered_super_screen: Some(true),
        ..Default::default()
    });
    let restore = || control.restore_super_screen(7, 1920, 1080, 100);
    handshake(&control, &[peer::feature::DISPLAY_VIRTUAL], GRANTS)?;
    control.handle_protocol_message(&wire::push(screen(1, DisplayKind::Physical)))?;
    control.set_viewing_enabled(false);
    restore()?;
    control.set_viewing_enabled(true);
    control.begin_video(ConnectionMediaProfile {
        audio_only: true,
        ..profile
    });
    restore()?;
    control.begin_video(ConnectionMediaProfile {
        camera_only: true,
        ..profile
    });
    restore()?;
    for other in [caps::CONTROL, caps::DISPLAY] {
        control.begin_video(profile);
        control.handle_protocol_message(&host_event::encode_permissions(vec![
            caps::VIEW.to_owned(),
            other.to_owned(),
        ]))?;
        restore()?;
    }
    control.set_data_channel_open(peer::channel::SESSION, false);
    handshake(&control, &[], GRANTS)?;
    control.handle_protocol_message(&wire::push(screen(1, DisplayKind::Physical)))?;
    restore()?;
    assert!(outgoing.is_empty());
    assert_eq!(
        control.device_preferences().remembered_super_screen,
        Some(true)
    );
    Ok(())
}
