//! The native overlay and system events follow the host's participant hub.
mod overlay;

pub(crate) use farwing_client_core::features::host::participants::{
    MemberView, Membership, PointerView, Profile, Refusal, broadcast_host_event, display_changed,
    host_event_after, members, release_control, set_watching, snapshot, subscribe, take_control, touch,
    validate_holder, holds_control,
};

pub(crate) fn join(
    key: u64,
    profile: Profile,
    control: impl Fn() -> bool + Send + Sync + 'static,
    watching: bool,
) -> Membership {
    let membership =
        farwing_client_core::features::host::participants::join(key, profile, control, watching);
    overlay::start();
    crate::platform::windows::host_lifecycle::start(lifecycle);
    membership
}

/// Tell participants about a suspend or session switch before it cuts them
/// off; they wait for the host instead of failing (§10).
fn lifecycle(event: crate::platform::windows::host_lifecycle::Event) {
    use crate::platform::windows::host_lifecycle::Event;
    use crate::protocol::host_event::kind;
    if members() == 0 {
        return;
    }
    match event {
        Event::Suspending => broadcast_host_event(kind::SLEEPING),
        Event::SessionSwitched => broadcast_host_event(kind::SESSION_SWITCH),
        Event::Resumed => {}
    }
}
