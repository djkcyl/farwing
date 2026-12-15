//! Controller view of the other participants (`docs/protocol/v2-design.md`
//! §4.2–4.3): the list and control turn the host reports in `PARTICIPANTS`,
//! their pointers forwarded in `CURSOR`, and this participant's own pointer
//! sent to the host as `POINTER`. While its pointer is shown to the host and
//! the others, this participant sees its own name tag and click rings too:
//! they tell it that it is being shown.

use crate::protocol::participants::{
    self as wire, Click, Participant, ParticipantPointer, Participants,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// A pointer disappears after this long without moving.
pub const IDLE_FADE: Duration = Duration::from_secs(5);
const FADE_OUT: Duration = Duration::from_millis(800);
/// How long a click ring stays visible.
pub const CLICK_RING: Duration = Duration::from_millis(600);
/// Moves are sent at most this often; clicks and visibility changes at once.
const MOVE_INTERVAL: Duration = Duration::from_millis(16);
/// Click rings kept at once.
const MAX_RINGS: usize = 32;

#[derive(Clone, Default)]
pub struct ParticipantsState(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    list: Option<Participants>,
    pointers: HashMap<u64, Remote>,
    clicks: Vec<Ring>,
    outgoing: Outgoing,
    /// Woken when the list or the other pointers change.
    listeners: Vec<Weak<dyn Fn() + Send + Sync>>,
}

impl State {
    /// Start a click ring; only the latest ones are kept.
    fn ring(&mut self, ring: Ring) {
        if self.clicks.len() >= MAX_RINGS {
            self.clicks.remove(0);
        }
        self.clicks.push(ring);
    }
}

struct Remote {
    pointer: ParticipantPointer,
    /// When the pointer last moved, from the host's `idle_ms`.
    moved: Instant,
}

struct Ring {
    screen_id: i32,
    x: f32,
    y: f32,
    button: i32,
    at: Instant,
}

#[derive(Default)]
struct Outgoing {
    seq: u32,
    last: Option<(Instant, i32, f32, f32, bool)>,
    /// A move was held back by the rate limit and is still owed.
    held: bool,
    /// Where this participant's pointer is now, whether sent yet or not.
    own: Option<Own>,
}

#[derive(Clone, Copy)]
struct Own {
    screen_id: i32,
    x: f32,
    y: f32,
    /// When it last moved or clicked.
    moved: Instant,
}

/// This participant in the host's list.
fn me(list: Option<&Participants>) -> Option<&Participant> {
    list?.participants.iter().find(|p| p.you)
}

/// Whether participant `id` holds the control token.
fn holds(list: Option<&Participants>, id: u64) -> bool {
    list.is_some_and(|list| list.controlling != 0 && list.controlling == id)
}

/// How visible a pointer is after resting for `idle`: full until
/// [`IDLE_FADE`], then fading out.
fn opacity(idle: Duration) -> f32 {
    match idle.checked_sub(IDLE_FADE) {
        None => 1.0,
        Some(over) => (1.0 - over.as_secs_f32() / FADE_OUT.as_secs_f32()).max(0.0),
    }
}

/// When a pointer resting for `idle` needs its next frame: when its fade
/// begins, at once while it fades, and not at all once it is gone.
fn fade_frame(idle: Duration) -> Option<Duration> {
    (idle < IDLE_FADE + FADE_OUT).then(|| IDLE_FADE.saturating_sub(idle))
}

/// One participant in the panel.
#[derive(Clone, Debug)]
pub struct Member {
    pub id: u64,
    pub nickname: String,
    pub device_name: String,
    /// `own`, `friend` or `assist`.
    pub relation: String,
    /// 0xRRGGBB.
    pub color: u32,
    /// Holds the `control` capability.
    pub control: bool,
    /// Holds the control token: its keyboard and mouse reach the host.
    pub controlling: bool,
    pub you: bool,
}

/// A participant's pointer to draw over the picture.
#[derive(Clone, Debug)]
pub struct PointerView {
    pub id: u64,
    pub nickname: String,
    pub color: u32,
    pub screen_id: i32,
    /// Normalized position within the screen.
    pub x: f32,
    pub y: f32,
    /// 0..=1, fading out after [`IDLE_FADE`].
    pub opacity: f32,
    /// This participant holds the control turn.
    pub controlling: bool,
    /// This participant's own pointer, where its local cursor already is.
    pub you: bool,
}

/// A click feedback ring: blue for the left button, orange for the right.
#[derive(Clone, Debug)]
pub struct ClickView {
    pub screen_id: i32,
    pub x: f32,
    pub y: f32,
    /// One of `protocol::participants::button`.
    pub button: i32,
    /// 0 when the click happened, 1 when the ring is gone.
    pub progress: f32,
}

impl ParticipantsState {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Everyone in the session including this participant, in join order.
    pub fn members(&self) -> Vec<Member> {
        let state = self.lock();
        let Some(list) = &state.list else {
            return Vec::new();
        };
        list.participants
            .iter()
            .map(|p| Member {
                id: p.id,
                nickname: p.nickname.clone(),
                device_name: p.device_name.clone(),
                relation: p.relation.clone(),
                color: p.color,
                control: p.control,
                controlling: list.controlling != 0 && list.controlling == p.id,
                you: p.you,
            })
            .collect()
    }

    /// The participant holding the control token, if it is not this one.
    pub fn controlled_by_other(&self) -> Option<Member> {
        self.members()
            .into_iter()
            .find(|member| member.controlling && !member.you)
    }

    /// Other participants are connected too.
    pub fn others_present(&self) -> bool {
        self.lock()
            .list
            .as_ref()
            .is_some_and(|list| list.participants.len() > 1)
    }

    /// This participant holds the control token.
    pub fn holds_control(&self) -> bool {
        let state = self.lock();
        let list = state.list.as_ref();
        me(list).is_some_and(|me| holds(list, me.id))
    }

    /// This participant watches the shared viewer stream (1080p, 60 fps,
    /// cinema): several participants are connected and another one, or
    /// nobody, holds the control token. The host applies the same rule.
    pub fn shared_view(&self) -> bool {
        let state = self.lock();
        state.list.as_ref().is_some_and(|list| {
            list.participants.iter().filter(|p| !p.listening).count() > 1
                && !list
                    .participants
                    .iter()
                    .any(|p| p.you && p.id == list.controlling)
        })
    }

    /// The visible pointers to draw: the other participants', and this
    /// participant's own while it is shown to them (pointing or holding the
    /// control token). By id, so that overlapping pointers keep their
    /// stacking from frame to frame.
    pub fn pointers(&self) -> Vec<PointerView> {
        let state = self.lock();
        let now = Instant::now();
        let list = state.list.as_ref();
        let members = list.map_or(&[][..], |list| &list.participants[..]);
        let mut views = state
            .pointers
            .values()
            .filter(|remote| remote.pointer.visible)
            .filter_map(|remote| {
                let pointer = &remote.pointer;
                let member = members.iter().find(|m| m.id == pointer.id && !m.you)?;
                Some((member, pointer.screen_id, pointer.x, pointer.y, remote.moved))
            })
            .chain(
                me(list)
                    .zip(state.outgoing.own)
                    .map(|(me, own)| (me, own.screen_id, own.x, own.y, own.moved)),
            )
            .filter_map(|(member, screen_id, x, y, moved)| {
                let opacity = opacity(now.saturating_duration_since(moved));
                (opacity > 0.0).then(|| PointerView {
                    id: member.id,
                    nickname: member.nickname.clone(),
                    color: member.color,
                    screen_id,
                    x,
                    y,
                    opacity,
                    controlling: holds(list, member.id),
                    you: member.you,
                })
            })
            .collect::<Vec<_>>();
        views.sort_by_key(|view| view.id);
        views
    }

    /// Click rings still animating: the other participants', and this
    /// participant's own that were shown to them.
    pub fn clicks(&self) -> Vec<ClickView> {
        let mut state = self.lock();
        let now = Instant::now();
        state
            .clicks
            .retain(|ring| now.saturating_duration_since(ring.at) < CLICK_RING);
        state
            .clicks
            .iter()
            .map(|ring| ClickView {
                screen_id: ring.screen_id,
                x: ring.x,
                y: ring.y,
                button: ring.button,
                progress: now.saturating_duration_since(ring.at).as_secs_f32()
                    / CLICK_RING.as_secs_f32(),
            })
            .collect()
    }

    /// When the overlay needs its next frame: at once while a click ring
    /// expands or a pointer fades out, when the fade starts while pointers
    /// rest, and `None` once nothing is left to animate. New pointers and
    /// list changes call the [`subscribe`](Self::subscribe) callbacks instead.
    pub fn next_frame(&self) -> Option<Duration> {
        let state = self.lock();
        let now = Instant::now();
        if state
            .clicks
            .iter()
            .any(|ring| now.saturating_duration_since(ring.at) < CLICK_RING)
        {
            return Some(Duration::ZERO);
        }
        let own = me(state.list.as_ref())
            .and(state.outgoing.own)
            .map(|own| own.moved);
        state
            .pointers
            .values()
            .filter(|remote| remote.pointer.visible)
            .map(|remote| remote.moved)
            .chain(own)
            .filter_map(|moved| fade_frame(now.saturating_duration_since(moved)))
            .min()
    }

    /// Call `callback` whenever the list or the other pointers change.
    /// It stays registered while the returned handle is alive.
    pub fn subscribe(
        &self,
        callback: impl Fn() + Send + Sync + 'static,
    ) -> Arc<dyn Fn() + Send + Sync> {
        let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(callback);
        let mut state = self.lock();
        state
            .listeners
            .retain(|listener| listener.strong_count() != 0);
        state.listeners.push(Arc::downgrade(&callback));
        callback
    }

    fn notify(&self) {
        let callbacks: Vec<_> = self
            .lock()
            .listeners
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for callback in callbacks {
            callback();
        }
    }

    pub fn clear(&self) {
        {
            let mut state = self.lock();
            state.list = None;
            state.pointers.clear();
            state.clicks.clear();
            state.outgoing = Outgoing::default();
        }
        self.notify();
    }

    /// `PARTICIPANTS` from the host.
    pub fn receive_list(&self, list: Participants) {
        {
            let mut state = self.lock();
            state
                .pointers
                .retain(|id, _| list.participants.iter().any(|p| p.id == *id));
            state.list = Some(list);
        }
        self.notify();
    }

    /// The other participants' pointers, forwarded in `CURSOR`.
    pub fn receive_pointers(&self, pointers: Vec<ParticipantPointer>) {
        self.store_pointers(pointers);
        self.notify();
    }

    fn store_pointers(&self, pointers: Vec<ParticipantPointer>) {
        let mut state = self.lock();
        let now = Instant::now();
        let mut seen = HashMap::with_capacity(pointers.len());
        for pointer in pointers.into_iter().take(wire::MAX_PARTICIPANTS) {
            if !(pointer.x.is_finite()
                && pointer.y.is_finite()
                && (0.0..=1.0).contains(&pointer.x)
                && (0.0..=1.0).contains(&pointer.y))
            {
                continue;
            }
            let previous = state.pointers.get(&pointer.id);
            let new_click = pointer.click.filter(|click| {
                click.phase == wire::phase::DOWN
                    && previous.is_none_or(|p| p.pointer.click_seq != pointer.click_seq)
            });
            if let Some(click) = new_click {
                state.ring(Ring {
                    screen_id: pointer.screen_id,
                    x: pointer.x,
                    y: pointer.y,
                    button: click.button,
                    at: now,
                });
            }
            let moved = now
                .checked_sub(Duration::from_millis(u64::from(pointer.idle_ms)))
                .unwrap_or(now);
            seen.insert(pointer.id, Remote { pointer, moved });
        }
        state.pointers = seen;
    }

    /// Encode this participant's pointer for the host, or `None` when it
    /// should not be sent yet (unchanged, or a move within the rate limit).
    /// `position` is the normalized position within `screen_id`; `None`
    /// once the pointer left the picture.
    pub fn pointer_frame(
        &self,
        screen_id: i32,
        position: Option<[f32; 2]>,
        click: Option<Click>,
    ) -> Option<Vec<u8>> {
        let mut state = self.lock();
        let now = Instant::now();
        let visible = position.is_some();
        let [x, y] = position.unwrap_or_default().map(|v| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        });
        // What this participant sees of itself follows every call, not the
        // rate limit of what is sent.
        let rested = state.outgoing.own.filter(|own| {
            click.is_none() && (own.screen_id, own.x, own.y) == (screen_id, x, y)
        });
        state.outgoing.own = visible.then(|| Own {
            screen_id,
            x,
            y,
            moved: rested.map_or(now, |own| own.moved),
        });
        if visible
            && let Some(click) = click.filter(|click| click.phase == wire::phase::DOWN)
            && me(state.list.as_ref()).is_some()
        {
            state.ring(Ring {
                screen_id,
                x,
                y,
                button: click.button,
                at: now,
            });
        }
        if click.is_none()
            && let Some((at, last_screen, last_x, last_y, last_visible)) = state.outgoing.last
        {
            let unchanged = last_visible == visible
                && (!visible || (last_screen, last_x, last_y) == (screen_id, x, y));
            if unchanged {
                state.outgoing.held = false;
                return None;
            }
            if visible && last_visible && now.duration_since(at) < MOVE_INTERVAL {
                state.outgoing.held = true;
                return None;
            }
        }
        if click.is_none() && state.outgoing.last.is_none() && !visible {
            return None;
        }
        state.outgoing.seq = state.outgoing.seq.wrapping_add(1);
        state.outgoing.last = Some((now, screen_id, x, y, visible));
        state.outgoing.held = false;
        Some(wire::encode_pointer(&wire::Pointer {
            seq: state.outgoing.seq,
            screen_id,
            x,
            y,
            visible,
            click,
        }))
    }

    /// When a move held back by the rate limit may be sent. The caller runs
    /// another frame then, so the final position of a movement is not lost
    /// when the local pointer stops right after it.
    pub fn pointer_retry(&self) -> Option<Duration> {
        let state = self.lock();
        let (at, ..) = state.outgoing.last.filter(|_| state.outgoing.held)?;
        Some(MOVE_INTERVAL.saturating_sub(at.elapsed()))
    }

    /// The screen this participant's pointer was last reported visible on.
    /// With one window per screen, only the window that reported it hides it.
    pub fn pointer_screen(&self) -> Option<i32> {
        self.lock()
            .outgoing
            .last
            .and_then(|(_, screen, _, _, visible)| visible.then_some(screen))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::participants::{Participant, button, phase};

    fn list() -> Participants {
        Participants {
            participants: vec![
                Participant {
                    id: 1,
                    nickname: "me".into(),
                    you: true,
                    ..Default::default()
                },
                Participant {
                    id: 2,
                    nickname: "bob".into(),
                    color: 0xF97316,
                    ..Default::default()
                },
            ],
            controlling: 2,
        }
    }

    #[test]
    fn pointers_skip_self_and_report_clicks_once() {
        let state = ParticipantsState::default();
        state.receive_list(list());
        let click = Some(Click {
            button: button::LEFT,
            phase: phase::DOWN,
        });
        let pointers = vec![
            ParticipantPointer {
                id: 1,
                visible: true,
                ..Default::default()
            },
            ParticipantPointer {
                id: 2,
                x: 0.5,
                y: 0.5,
                visible: true,
                click,
                click_seq: 1,
                ..Default::default()
            },
        ];
        state.receive_pointers(pointers.clone());
        state.receive_pointers(pointers);
        let views = state.pointers();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].nickname, "bob");
        assert!(views[0].controlling);
        assert_eq!(state.clicks().len(), 1);
        assert_eq!(state.controlled_by_other().map(|m| m.id), Some(2));
    }

    #[test]
    fn a_shown_pointer_is_shown_to_its_owner_too() {
        let state = ParticipantsState::default();
        let press = |phase| {
            Some(Click {
                button: button::LEFT,
                phase,
            })
        };
        // Before the host's list says who this participant is: nothing.
        state.pointer_frame(3, Some([0.125, 0.5]), press(phase::DOWN));
        assert!(state.pointers().is_empty() && state.clicks().is_empty());
        let mut alone = Participants {
            participants: vec![Participant {
                id: 1,
                nickname: "me".into(),
                color: 0x22C55E,
                you: true,
                ..Default::default()
            }],
            controlling: 0,
        };
        state.receive_list(alone.clone());
        // Pointing, alone in the session: its name tag and its clicks.
        state.pointer_frame(3, Some([0.25, 0.75]), press(phase::DOWN));
        let views = state.pointers();
        assert_eq!(views.len(), 1);
        assert!(views[0].you && !views[0].controlling && views[0].nickname == "me");
        assert_eq!(
            (views[0].screen_id, views[0].x, views[0].y, views[0].color),
            (3, 0.25, 0.75, 0x22C55E)
        );
        // One ring per press, where it happened.
        state.pointer_frame(3, Some([0.25, 0.75]), press(phase::UP));
        let clicks = state.clicks();
        assert_eq!(clicks.len(), 1);
        assert_eq!((clicks[0].x, clicks[0].button), (0.25, button::LEFT));
        assert_eq!(state.next_frame(), Some(Duration::ZERO));
        // Holding the token: the same tag, beside the cursor it now moves.
        alone.controlling = 1;
        state.receive_list(alone);
        let views = state.pointers();
        assert!(views.len() == 1 && views[0].you && views[0].controlling);
        // The tag follows a move the rate limit holds back.
        state.pointer_frame(3, Some([0.5, 0.5]), press(phase::DOWN));
        assert!(state.pointer_frame(3, Some([0.625, 0.5]), None).is_none());
        assert_eq!(state.pointers()[0].x, 0.625);
        assert_eq!(state.clicks().len(), 2);
        // Off the picture, or no longer shown to the others: no tag.
        state.pointer_frame(3, None, None);
        assert!(state.pointers().is_empty());
    }

    #[test]
    fn outgoing_moves_are_rate_limited_but_clicks_are_not() {
        let state = ParticipantsState::default();
        assert!(state.pointer_frame(0, None, None).is_none());
        assert!(state.pointer_frame(0, Some([0.1, 0.1]), None).is_some());
        assert!(state.pointer_frame(0, Some([0.2, 0.2]), None).is_none());
        let click = Some(Click {
            button: button::RIGHT,
            phase: phase::DOWN,
        });
        assert!(state.pointer_frame(0, Some([0.2, 0.2]), click).is_some());
        assert!(state.pointer_frame(0, None, None).is_some());
        assert!(state.pointer_frame(0, None, None).is_none());
    }

    #[test]
    fn held_moves_ask_for_a_retry_and_the_shown_screen_is_tracked() {
        let state = ParticipantsState::default();
        assert_eq!(state.pointer_screen(), None);
        assert!(state.pointer_frame(2, Some([0.1, 0.1]), None).is_some());
        assert_eq!(state.pointer_screen(), Some(2));
        assert!(state.pointer_retry().is_none());
        assert!(state.pointer_frame(2, Some([0.3, 0.3]), None).is_none());
        assert!(state.pointer_retry().is_some_and(|d| d <= MOVE_INTERVAL));
        // Returning to the sent position settles the owed move.
        assert!(state.pointer_frame(2, Some([0.1, 0.1]), None).is_none());
        assert!(state.pointer_retry().is_none());
        assert!(state.pointer_frame(2, None, None).is_some());
        assert_eq!(state.pointer_screen(), None);
    }

    #[test]
    fn listeners_wake_on_changes_and_frames_follow_animation() {
        let state = ParticipantsState::default();
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&woken);
        let handle = state.subscribe(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        state.receive_list(list());
        assert_eq!(state.next_frame(), None);
        state.receive_pointers(vec![ParticipantPointer {
            id: 2,
            x: 0.5,
            y: 0.5,
            visible: true,
            idle_ms: 1000,
            ..Default::default()
        }]);
        assert_eq!(woken.load(std::sync::atomic::Ordering::Relaxed), 2);
        // Resting: the next frame is due when the fade begins.
        assert!(
            state
                .next_frame()
                .is_some_and(|d| d > Duration::ZERO && d <= IDLE_FADE)
        );
        state.receive_pointers(vec![ParticipantPointer {
            id: 2,
            visible: true,
            click: Some(Click {
                button: button::LEFT,
                phase: phase::DOWN,
            }),
            click_seq: 1,
            ..Default::default()
        }]);
        assert_eq!(state.next_frame(), Some(Duration::ZERO));
        drop(handle);
        state.clear();
        assert_eq!(woken.load(std::sync::atomic::Ordering::Relaxed), 3);
        assert_eq!(state.next_frame(), None);
    }
}
