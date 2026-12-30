use super::*;
use farwing_protocol::caps::CONTROL;

fn handle(managed: fn() -> bool) -> Handle<()> {
    let records =
        crate::transport::direct::store::Store::new(|| anyhow::bail!("test profile has no files"));
    Handle::new(
        "test".into(),
        false,
        assist::Handle::new(records, || Some(false)),
        Hooks {
            managed,
            has_trusted: || false,
            set_forwarding_mode: |_| {},
        },
    )
}

fn allowed() -> (Handle<()>, Lease<()>) {
    let host = handle(|| false);
    host.set_allowed(true);
    let request = host.subscribe().borrow().unwrap();
    let lease = host
        .lease(&request)
        .with_grants(vec!["view".into(), CONTROL.into()]);
    (host, lease)
}

#[test]
fn pictures_need_owner_consent_and_the_participants_annotation_grant() -> anyhow::Result<()> {
    let (host, viewer) = allowed();
    let painter = viewer.with_grants(vec![
        "view".into(),
        farwing_protocol::caps::ANNOTATION.into(),
    ]);
    assert!(!host.annotation_images_allowed());
    assert!(!painter.annotation_images_allowed());
    host.set_annotation_images_allowed(true)?;
    assert!(painter.annotation_images_allowed());
    assert!(!viewer.annotation_images_allowed());
    let saved = serde_json::to_vec(&host.host_settings())?;
    let resident = handle(|| true);
    resident.set_host_settings(serde_json::from_slice(&saved)?)?;
    assert!(resident.annotation_images_allowed());
    let restored = handle(|| false);
    restored.restore(Ok((resident.host_settings(), Default::default())));
    assert!(restored.annotation_images_allowed());
    host.set_annotation_images_allowed(false)?;
    assert!(!painter.annotation_images_allowed());
    Ok(())
}

#[test]
fn all_audio_owners_follow_the_saved_application_across_restarts() -> anyhow::Result<()> {
    let (host, lease) = allowed();
    let mut participant = lease.audio_selection_changes();
    let mut uplink = host.audio_selection_changes();
    let selected = audio::Selection {
        device: None,
        apps: audio::AudioApps {
            mode: audio::AudioMode::Only,
            included: ["game.exe".into(), "music.exe".into()].into(),
            excluded: ["voice.exe".into()].into(),
        },
    };
    host.set_audio_selection(selected.clone())?;
    for receiver in [&mut participant, &mut uplink] {
        assert!(receiver.has_changed()?);
        assert_eq!(*receiver.borrow_and_update(), selected);
    }
    let stored = serde_json::to_vec(&host.host_settings())?;
    let settings = serde_json::from_slice::<settings::HostSettings>(&stored)?.restored()?;
    let resident = handle(|| true);
    resident.set_host_settings(settings)?;
    assert_eq!(resident.audio_selection(), selected);
    let restored = handle(|| false);
    restored.restore(Ok((resident.host_settings(), Default::default())));
    assert_eq!(restored.audio_selection(), selected);
    host.set_audio_selection(selected)?;
    assert!(!participant.has_changed()?);
    host.set_audio_selection(audio::Selection::default())?;
    assert_eq!(participant.borrow().apps.mode, audio::AudioMode::System);
    assert_eq!(uplink.borrow().apps.mode, audio::AudioMode::System);
    Ok(())
}

#[test]
fn blocking_control_masks_the_capability_for_one_participant() {
    let (handle, lease) = allowed();
    let first = lease.peer_lease().unwrap();
    first.bind_session("first");
    let second = lease
        .with_grants(vec![CONTROL.into()])
        .peer_lease()
        .unwrap();
    second.bind_session("second");
    assert!(first.granted(CONTROL));
    assert!(handle.block_control("first", true));
    assert!(!first.granted(CONTROL));
    assert!(!first.grants().iter().any(|cap| cap == CONTROL));
    assert!(first.grants().iter().any(|cap| cap == "view"));
    assert!(second.granted(CONTROL));
    let blocked = |session: &str| {
        handle
            .status()
            .connections
            .iter()
            .find(|c| c.session_id == session)
            .map(|c| c.control_blocked)
    };
    assert_eq!(blocked("first"), Some(true));
    assert_eq!(blocked("second"), Some(false));
    assert!(handle.block_control("first", false));
    assert!(first.granted(CONTROL));
    assert!(!handle.block_control("missing", true));
}

#[test]
fn participant_limit_follows_the_setting() {
    let (handle, lease) = allowed();
    assert_eq!(
        handle.device_policy().max_participants,
        farwing_protocol::limits::DEFAULT_MAX_PARTICIPANTS
    );
    handle.set_max_participants(1).unwrap();
    assert_eq!(handle.device_policy().max_participants, 1);
    let _first = lease.peer_lease().unwrap();
    assert!(lease.peer_lease().is_err());
    handle.set_max_participants(99).unwrap();
    assert_eq!(
        handle.max_participants(),
        farwing_protocol::limits::MAX_PARTICIPANTS
    );
    assert!(lease.peer_lease().is_ok());
}

#[test]
fn control_allowed_for_the_session_stays_within_the_server_limit() {
    let (handle, lease) = allowed();
    let limit = ["view".to_owned(), "audio".to_owned()];
    for (limit, controls) in [(None, true), (Some(&limit[..]), false)] {
        let peer = lease
            .with_grants(vec!["view".into()])
            .with_limit(limit)
            .peer_lease()
            .unwrap();
        let key = peer.participant().unwrap();
        lock(&handle.ownership)
            .participants
            .get_mut(&key)
            .unwrap()
            .control
            .temporary = true;
        assert_eq!(peer.granted(CONTROL), controls);
        assert_eq!(peer.grants().iter().any(|cap| cap == CONTROL), controls);
    }
}

#[test]
fn ending_one_session_releases_only_its_own_callbacks() -> anyhow::Result<()> {
    let (handle, lease) = allowed();
    handle.set_max_participants(2)?;
    let first = lease.peer_lease()?;
    first.bind_session("one");
    first.update(true, true, "");
    let second = lease.peer_lease()?;
    second.bind_session("two");
    second.update(true, true, "");
    let left = first.begin_stream(1)?;
    let remaining = second.begin_stream(1)?;
    assert!(handle.disconnect_session("one"));
    assert!(!left.requested() && remaining.requested());
    drop(first);
    let status = handle.status();
    assert!(status.connected && status.session_active);
    assert_eq!(status.disconnect_target(), Some("two"));
    assert_eq!(
        status.ended_connection.unwrap().connection.session_id,
        "one"
    );
    drop(second);
    assert!(!remaining.requested());
    assert!(!handle.status().session_active);
    Ok(())
}

#[tokio::test]
async fn a_new_settings_revision_supersedes_the_earlier_save() -> anyhow::Result<()> {
    let host = handle(|| false);
    let mut settings = host.host_settings();
    settings.exclude_calls = false;
    settings.file_transfer = false;
    host.set_host_settings(settings)?;
    assert!(host.exclude_calls());
    assert!(host.status().saving);
    let writes = Mutex::new(Vec::new());
    host.persist_settings(|settings, _| {
        let mut writes = lock(&writes);
        writes.push((settings.file_transfer, settings.exclude_calls));
        let result = if writes.len() == 1 {
            host.set_exclude_calls(false).unwrap();
            Err(anyhow::anyhow!("older revision"))
        } else {
            Ok(())
        };
        std::future::ready(result)
    })
    .await;
    assert_eq!(*lock(&writes), [(false, true), (false, false)]);
    assert!(!host.status().saving);
    assert!(host.status().settings_error.is_none());
    host.persist_settings(|_, _| async { unreachable!() }).await;
    Ok(())
}

#[test]
fn unsaved_settings_keep_live_remote_status_and_queue_distinct_session_actions()
-> anyhow::Result<()> {
    let host = handle(|| true);
    host.set_port_mapping_allowed(true)?;
    let connection = |id: &str| ConnectionInfo {
        session_id: id.into(),
        elapsed_seconds: Some(5),
        ..Default::default()
    };
    let remote = Status {
        connected: true,
        session_active: true,
        connection: Some(connection("one")),
        connections: vec![connection("one"), connection("two")],
        ..Default::default()
    };
    host.apply_remote(
        remote,
        settings::HostSettings::default(),
        Default::default(),
    );
    assert!(host.device_policy().ports);
    assert!(host.status().saving && host.status().connected);
    assert!(host.block_control("two", false));
    assert!(host.block_control("two", true));
    assert!(host.disconnect_session("one"));
    assert!(host.disconnect_session("one"));
    assert!(host.disconnect_session("two"));
    assert!(matches!(host.take_remote_action(), Some(RemoteAction::Disconnect(id)) if id == "one"));
    assert!(matches!(host.take_remote_action(), Some(RemoteAction::Disconnect(id)) if id == "two"));
    assert!(
        matches!(host.take_remote_action(), Some(RemoteAction::BlockControl(id, true)) if id == "two")
    );
    assert!(host.take_remote_action().is_none());
    host.remote_failed("offline".into());
    let lost = host.status();
    assert!(lost.connection.unwrap().observation_lost);
    assert!(lost.ended_connection.is_none());
    assert!(!host.disconnect_session("one"));
    Ok(())
}
