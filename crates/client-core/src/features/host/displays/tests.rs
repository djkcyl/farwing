use super::*;
use crate::features::stream_control::wire::{
    AddVirtual, CaptureControl, DisplayKind, DisplayOp, DisplayRequest, RemoveDisplay,
    display_reason,
};
use farwing_protocol::peer::error_code;

fn screen(id: i32, primary: bool) -> Screen {
    Screen {
        id,
        device_name: String::new(),
        display_name: String::new(),
        identity: Some(format!("target-{id}")),
        width: 1920,
        height: 1080,
        left: 0,
        top: 0,
        primary,
        fps: 60,
        dpi_scale: Some(125),
        hdr: false,
        adapter: 0,
        render_adapter: None,
    }
}

fn target(identity: &str, left: i32) -> SavedTarget {
    SavedTarget {
        identity: identity.into(),
        source_group: identity.into(),
        width: 1920,
        height: 1080,
        left,
        top: 0,
        rotation: 1,
        refresh_numerator: 60,
        refresh_denominator: 1,
        scan_line_ordering: 1,
    }
}

fn journal() -> Journal {
    Journal::new("token".into(), 7, 8)
}

#[test]
fn exclusive_exit_preserves_manual_preferences_but_not_transient_identities() -> Result<()> {
    let mut j = journal();
    let mut manual = j.manual_screen(&[screen(0, true)], (1280, 720), 125)?;
    manual.identity = Some("manual".into());
    let key = manual.source_key();
    j.owned.push(manual);
    j.super_baseline = Some(SavedTopology {
        targets: vec![target("manual", 0)],
    });
    j.super_dpi.push(("manual".into(), 125));
    assert!(j.exclusive_target()?.is_none());
    j.owned.push(Virtual::exclusive((2560, 1440), 150));
    assert!(j.exclusive_target().is_err(), "arrival is still pending");
    j.owned.last_mut().unwrap().identity = Some("exclusive".into());
    assert_eq!(j.exclusive_target()?.as_deref(), Some("exclusive"));
    let preferences = j.preferences();
    assert_eq!(preferences.manual.len(), 1);
    assert!(preferences.reopen(1, || false)?.is_empty());
    assert!(preferences.reopen(5, || false).is_err());
    let reopened = preferences.reopen(1, || true)?;
    assert_eq!(reopened[0].source_key(), key);
    assert!(reopened[0].identity.is_none());
    j.finish_exclusive();
    assert!(j.owns("manual") && !j.owns("exclusive"));
    assert!(j.super_baseline.is_none() && j.super_dpi.is_empty());
    Ok(())
}

#[test]
fn cleanup_protects_the_last_screen_and_keeps_failed_restoration_pending() -> Result<()> {
    let mut j = journal();
    let last = SavedTopology {
        targets: vec![target("manual", 0)],
    };
    assert!(!j.restore_before_removal(&last, "manual"));
    j.baseline.targets = vec![
        target("desktop", 0),
        target("gone", 1920),
        target("fallback", 3840),
    ];
    assert!(j.restore_before_removal(&last, "manual"));
    assert!(!j.restore_before_removal(&last, "other"));
    j.fallback_retired(Some("fallback"), |id| id != "gone");
    assert_eq!(j.baseline.targets, [target("desktop", 0)]);
    assert_eq!(j.cleanup_plan(false, || false, true), Cleanup::Retry);
    let mut manual = j.manual_screen(&[], (1280, 720), 100)?;
    manual.identity = Some("manual".into());
    j.owned.push(manual);
    j.owned.push(Virtual::exclusive((2560, 1440), 125));
    assert_eq!(j.cleanup_plan(false, || true, true), Cleanup::Retry);
    assert_eq!(
        j.cleanup_plan(false, || false, true),
        Cleanup::DetachAndRetry
    );
    assert_eq!(
        j.cleanup_plan(true, || unreachable!(), false),
        Cleanup::Finish
    );
    assert_eq!(
        j.cleanup_plan(true, || unreachable!(), true),
        Cleanup::EnsureFallback(vec!["manual".into()])
    );
    Ok(())
}

#[test]
fn fallback_preserves_the_saved_mode_and_existing_outputs() -> Result<()> {
    use fallback::Mode;
    let mode: Mode = serde_json::from_str(r#"{"width":1600,"height":900,"hz":60}"#)?;
    assert_eq!(Mode::resolve(Some(mode), 900, 500)?, mode);
    assert!(Mode::resolve(Some(Mode { hz: 145, ..mode }), 1920, 1080).is_err());
    assert_eq!(
        Mode::resolve(None, 1, 50_000)?,
        Mode {
            width: 2,
            height: 16384,
            hz: 144
        }
    );
    let mut layout = SavedTopology {
        targets: vec![target("primary", 0)],
    };
    assert!(mode.place(&mut layout, "fallback", "fallback/group".into())?);
    let output = layout.target("fallback").unwrap();
    assert_eq!(
        (
            output.left,
            output.width,
            output.height,
            output.refresh_numerator
        ),
        (1920, 1600, 900, 60)
    );
    let before = layout.clone();
    assert!(!mode.place(&mut layout, "fallback", "other".into())?);
    assert_eq!(layout, before);
    Ok(())
}

#[test]
fn only_a_stable_active_replacement_retires_the_persistent_output() {
    use fallback::{Action, Maintenance, Output, Role, needed, replacement};
    use std::time::{Duration, Instant};
    let own = Output {
        identity: "fallback",
        active: true,
        available: true,
        role: Role::LocalVirtual,
    };
    let foreign = Output {
        identity: "foreign",
        role: Role::Foreign,
        ..own
    };
    let inactive = Output {
        identity: "inactive",
        active: false,
        role: Role::Physical,
        ..own
    };
    let a = Output {
        identity: "a",
        role: Role::Physical,
        ..own
    };
    let b = Output {
        identity: "b",
        role: Role::Physical,
        ..own
    };
    assert!(needed([foreign].into_iter()));
    assert!(!needed([inactive].into_iter()));
    let id = Some(own.identity);
    let outputs = [own, foreign, inactive, a, b];
    assert_eq!(
        replacement(outputs.into_iter(), id, &["a".into()], None),
        Some("b")
    );
    assert_eq!(
        replacement(outputs.into_iter(), id, &[], Some("inactive")),
        None
    );
    let mut state = Maintenance::default();
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    assert_eq!(
        state.observe(id, [foreign, inactive].into_iter(), at(0)),
        Action::Ensure
    );
    assert_eq!(
        state.observe(id, [own, foreign, inactive].into_iter(), at(0)),
        Action::Keep
    );
    assert_eq!(state.observe(id, [own, a].into_iter(), at(0)), Action::Keep);
    assert_eq!(
        state.observe(id, [own, b].into_iter(), at(1999)),
        Action::Keep
    );
    assert_eq!(
        state.observe(id, [own, b].into_iter(), at(3998)),
        Action::Keep
    );
    assert_eq!(
        state.observe(id, [own, b].into_iter(), at(3999)),
        Action::Retire("b")
    );
    assert_eq!(state.observe(id, [own].into_iter(), at(5000)), Action::Keep);
    assert_eq!(
        state.observe(id, [own, b].into_iter(), at(6000)),
        Action::Keep
    );
}

#[test]
fn a_visible_shared_screen_can_be_borrowed_but_cannot_retire_our_fallback() {
    use fallback::{Action, Maintenance, Output, Role, needed, replacement, shared_screen};
    use std::time::{Duration, Instant};
    let own = Output {
        identity: "target-1",
        active: true,
        available: true,
        role: Role::LocalVirtual,
    };
    let shared = Output {
        identity: "target-2",
        role: Role::SharedVirtual,
        ..own
    };
    let unrelated = Output {
        identity: "target-3",
        role: Role::Foreign,
        ..own
    };
    let desktop = [screen(3, true), screen(2, false)];
    assert_eq!(
        shared_screen(&desktop, [unrelated, shared].into_iter()),
        Some(&desktop[1])
    );
    assert!(shared_screen(&desktop[..1], [shared].into_iter()).is_none());
    for unavailable in [
        Output {
            active: false,
            ..shared
        },
        Output {
            available: false,
            ..shared
        },
        unrelated,
    ] {
        assert!(needed([unavailable].into_iter()));
        assert!(shared_screen(&desktop, [unavailable].into_iter()).is_none());
    }
    let mut state = Maintenance::default();
    let start = Instant::now();
    assert_eq!(
        state.observe(None, [shared].into_iter(), start),
        Action::Keep
    );
    let id = Some(own.identity);
    let manual = Output {
        identity: "manual",
        ..own
    };
    for sec in [0, 2, 6] {
        let outputs = [shared, own, unrelated, manual];
        assert_eq!(
            state.observe(id, outputs.into_iter(), start + Duration::from_secs(sec)),
            Action::Keep
        );
        assert_eq!(
            replacement(outputs.into_iter(), id, &[], Some(shared.identity)),
            None
        );
    }
    assert_eq!(
        state.observe(id, [unrelated].into_iter(), start + Duration::from_secs(7)),
        Action::Ensure
    );
}

#[test]
fn physical_reconnection_survives_reordered_outputs_and_waits_after_unplug() {
    use fallback::{Action, Maintenance, Output, Role};
    use std::time::{Duration, Instant};
    let mut state = Maintenance::default();
    let own = Output {
        identity: "fallback",
        active: true,
        available: true,
        role: Role::LocalVirtual,
    };
    let a = Output {
        identity: "a",
        role: Role::Physical,
        ..own
    };
    let b = Output { identity: "b", ..a };
    let id = Some(own.identity);
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    assert_eq!(state.observe(id, [own, a].into_iter(), at(0)), Action::Keep);
    assert_eq!(state.observe(id, [own].into_iter(), at(1900)), Action::Keep);
    assert_eq!(
        state.observe(id, [own, a, b].into_iter(), at(2000)),
        Action::Keep
    );
    assert_eq!(
        state.observe(id, [b, a, own].into_iter(), at(3999)),
        Action::Keep
    );
    assert_eq!(
        state.observe(id, [b, a, own].into_iter(), at(4000)),
        Action::Retire("a")
    );
}

#[test]
fn select_by_identity_and_only_restore_after_the_last_participant() -> Result<()> {
    let users = LayoutUsers::default();
    let screens = [screen(1, false), screen(2, true)];
    assert_eq!(select_initial(&screens, None)?.id, 2);
    assert_eq!(select_initial(&screens, Some(&screens[0]))?.id, 1);
    assert!(users.attach() && users.shared());
    let mut original = screens[0].clone();
    original.id = 5;
    assert_eq!(select_existing(&screens, &original)?.id, 1);
    assert_eq!(select_existing(&screens, &screen(3, false))?.id, 2);
    assert!(select_initial(&screens, Some(&screen(3, false))).is_err());
    assert_eq!(fallback_size(Some((800, 0))), (1920, 1080));
    assert!(!users.release());
    assert!(!users.closed());
    assert!(users.release());
    assert!(!users.attach());
    Ok(())
}

#[test]
fn only_manual_outputs_are_removable_and_placement_avoids_overlap() -> Result<()> {
    let mut j = journal();
    let mut layout = SavedTopology {
        targets: vec![target("desk", 0)],
    };
    let mut manual = j.manual_screen(&[screen(1, true)], (1280, 720), 0)?;
    assert_eq!(manual.dpi, 125);
    manual.layout = Some(target("last", 10));
    manual.identity = Some("new".into());
    layout.place_virtual("new", &manual)?;
    assert_eq!(layout.target("new").unwrap().left, 1920);
    manual.layout = Some(target("last", -1280));
    layout.place_virtual("new", &manual)?;
    assert_eq!(layout.targets.len(), 2);
    assert_eq!(layout.target("new").unwrap().left, -1280);
    let new = manual.recreated(800, 600, 0);
    assert_eq!(manual.source_key(), new.source_key());
    assert!(new.identity.is_none() && new.modes.contains(&(800, 600)));
    j.owned.push(manual.clone());
    assert!(j.can_retire_fallback());
    let mut exclusive = Virtual::exclusive((1920, 1080), 100);
    exclusive.identity = Some("super".into());
    assert_eq!(exclusive.kind(), DisplayKind::Exclusive);
    j.owned.push(exclusive);
    assert_eq!(j.removable_index("new")?, 0);
    assert!(j.removable_index("super").is_err());
    assert!(j.removable_index("desk").is_err());
    assert!(!j.can_change_fallback());
    assert!(!j.can_retire_fallback());
    j.owned.extend([manual.clone(), manual]);
    let err = j.manual_screen(&[], (800, 600), 100).unwrap_err();
    let reason = err.downcast_ref::<Refused>().unwrap();
    assert_eq!(
        (reason.0, reason.1),
        (error_code::BUSY, display_reason::LIMIT)
    );
    Ok(())
}

#[test]
fn pending_modes_adopt_timings_and_external_changes_release_ownership() -> Result<()> {
    let mut j = journal();
    let mut current = SavedTopology {
        targets: vec![target("one", 0), target("two", 1920)],
    };
    j.baseline.targets.push(current.targets[0].clone());
    j.intend_mode(&current, "two", 1280, 720)?;
    assert!(!j.observe_layout(&current));
    current.targets[1].width = 1280;
    current.targets[1].height = 720;
    current.targets[1].refresh_numerator = 75;
    j.applied(current.clone(), &[]);
    current.targets[0].width = 1680;
    current.targets.push(target("hotplug", -1920));
    let (plan, restored) = j.plan_restore(&j.baseline, &current, false);
    let plan = plan.unwrap();
    assert_eq!(restored, ["two"]);
    assert_eq!(plan.target("two").unwrap().width, 1920);
    assert_eq!(plan.target("one").unwrap().width, 1680);
    assert!(plan.target("hotplug").is_some());
    current.targets[1].refresh_numerator = 120;
    assert!(j.observe_layout(&current));
    assert!(j.plan_restore(&j.baseline, &current, false).0.is_none());
    Ok(())
}

#[test]
fn exclusive_exit_keeps_the_original_session_mode_for_final_recovery() -> Result<()> {
    let mut j = journal();
    let mut desk = SavedTopology {
        targets: vec![target("desk", 0)],
    };
    j.baseline = desk.clone();
    j.intend_mode(&desk, "desk", 1280, 720)?;
    desk.targets[0].width = 1280;
    desk.targets[0].height = 720;
    j.applied(desk.clone(), &[]);
    let mut spec = Virtual::exclusive((2560, 1440), 100);
    let mut both = desk.clone();
    both.place_virtual("virtual", &spec)?;
    spec.identity = Some("virtual".into());
    j.owned.push(spec);
    let exclusive = both.into_exclusive()?;
    assert_eq!(exclusive.targets[0].left, 0);
    j.intend_layout(&desk, &exclusive);
    j.applied(exclusive.clone(), &[]);
    let (plan, restored) = j.plan_restore(&desk, &exclusive, true);
    assert_eq!(plan, Some(desk.clone()));
    j.restored_exclusive(&desk, &restored);
    assert_eq!(
        j.plan_restore(&j.baseline, &desk, false).0,
        Some(j.baseline.clone())
    );
    Ok(())
}

#[test]
fn external_dpi_is_preserved_and_the_next_request_gets_a_new_baseline() {
    let mut j = journal();
    j.intend_dpi("one", 125, Some(100));
    assert!(j.restore_dpi("one", 100, 125));
    j.applied(SavedTopology::default(), &[("one".into(), 125)]);
    assert!(!j.restore_dpi("one", 100, 150));
    j.intend_dpi("one", 175, Some(150));
    assert_eq!(j.dpi, vec![("one".into(), 150)]);
    assert!(!j.restore_dpi("one", 150, 125));
    assert!(j.restore_dpi("one", 150, 175));
}

#[test]
fn requests_use_the_callers_grant_before_update_and_dimension_checks() {
    let add = DisplayRequest {
        op: Some(DisplayOp::AddVirtual(AddVirtual {
            width: 1,
            height: 1080,
            scale: 100,
        })),
    };
    for (allowed, updating, code, reason) in [
        (
            false,
            true,
            error_code::FORBIDDEN,
            display_reason::NOT_ALLOWED,
        ),
        (true, true, error_code::BUSY, display_reason::UPDATING),
        (
            true,
            false,
            error_code::BAD_REQUEST,
            display_reason::INVALID,
        ),
    ] {
        let err = display_request(add.clone(), || panic!(), || allowed, || updating).unwrap_err();
        let refused = err.downcast_ref::<Refused>().unwrap();
        assert_eq!((refused.0, refused.1), (code, reason));
    }
    let remove = DisplayRequest {
        op: Some(DisplayOp::Remove(RemoveDisplay { id: 3 })),
    };
    assert!(display_request(remove, || true, || panic!(), || false).is_ok());

    let mut capture = CaptureControl {
        screen_id: 1,
        start: true,
        track: Some(0),
    };
    assert!(capture_request(&capture, |_| false, || false).is_err());
    assert_eq!(
        capture_request(&capture, |_| true, || panic!()).unwrap(),
        Capture::Start {
            id: 1,
            track: Some(0)
        }
    );
    capture.track = Some(-1);
    assert!(capture_request(&capture, |_| false, || true).is_err());
    capture.screen_id = -1;
    assert_eq!(
        capture_request(&capture, |_| false, || true).unwrap(),
        Capture::Resume
    );
    capture.start = false;
    assert_eq!(
        capture_request(&capture, |_| panic!(), || panic!()).unwrap(),
        Capture::Stop(-1)
    );
}

#[test]
fn stored_layout_keeps_the_existing_journal_and_preference_shape() -> Result<()> {
    let disk = serde_json::json!({
        "mode_changes": [],
        "owner_pid": 1000,
        "owner_birth": 456,
        "retired": false,
        "token": "room",
        "baseline": {"targets":[]},
        "dpi": [["desk",100]],
        "owned": [{
            "guid":"manual",
            "identity":"external",
            "width":1280,
            "height":720,
            "hz":144,
            "dpi":125,
            "kind":1,
            "modes":[[1280,720]],
            "layout": {
                "identity":"external",
                "source_group":"virtual/manual",
                "left":-1280,
                "top":0,
                "width":1280,
                "height":720,
                "rotation":1,
                "refresh_numerator":144,
                "refresh_denominator":1,
                "scan_line_ordering":1
            }
        }],
        "super_baseline":null,
        "super_dpi":[],
        "applied":null,
        "desired":null,
        "applied_dpi":[],
        "desired_dpi":[]
    });
    let record: Journal = serde_json::from_value(disk.clone())?;
    assert_eq!(serde_json::to_value(&record)?, disk);
    let saved = serde_json::json!({"manual":disk["owned"]});
    let preference: Preference = serde_json::from_value(saved.clone())?;
    assert_eq!(serde_json::to_value(&preference)?, saved);
    assert!(preference.check_capacity(4).is_ok());
    assert!(preference.check_capacity(5).is_err());
    assert_eq!(record.owned[0].source_key(), "farwing-virtual/manual");
    Ok(())
}
