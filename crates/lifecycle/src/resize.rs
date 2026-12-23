//! A session pod's memory, resized in place (ADR 39). Pods start at a floor; on its supervisor's readings, the replica
//! its link is on (the session's owner, ADR 38) grows the pod a step at a time ahead of need, up to a cap, and shrinks
//! it again once the session has been idle for a while. Request and limit move together, so the pod stays one its node
//! neither OOM-kills nor evicts for others' use.
//!
//! The kubelet answers a resize in the pod's status: done, or pending (`Deferred`: no room on the node now;
//! `Infeasible`: never), or failing. Each outcome is recorded as an event, and a growth the node can't fit is told to
//! the agent, which can carry on with less until it fits.

use std::time::{Duration, Instant};

use sloppod_contracts::ResizeAsked;
use sloppod_observe::events::Event;
use sloppod_protocol::link::{Memory, MemoryThresholds};
use uuid::Uuid;

use crate::config::Config;
use crate::events;
use crate::pods::{PodMemory, Resize};
use sloppod_state::AppState;

/// Memory pressure (`memory.pressure`'s `some avg10`, in percent) that grows a pod by a step whatever its use: it's
/// stalling on reclaim, its page cache too small for its work.
pub const PRESSURE: f64 = 10.0;
/// How long a session is idle before its pod shrinks.
pub const SHRINK_AFTER: Duration = Duration::from_secs(10 * 60);
/// The fraction of a size use has to be under for a pod to shrink to it.
pub const SHRINK_TO: f64 = 0.5;
/// How far under the size it shrinks to all of a pod's memory has to be, page cache included: the kubelet refuses a
/// decrease below what the container uses, and leaves it pending until use drops.
pub const SHRINK_MARGIN: u64 = 256 << 20;
/// How long a session is idle before a growth its node couldn't fit is given up.
pub const WITHDRAW_AFTER: Duration = Duration::from_secs(60);
/// How long the pod watch may take to show a resize the runtime asked for before it's taken as gone.
const CATCH_UP: Duration = Duration::from_secs(15);
/// How long nothing more is asked after the cluster refused a resize.
const HOLD_AFTER_REFUSAL: Duration = Duration::from_secs(5 * 60);

/// The sizes a session pod's memory moves between, in bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sizes {
    pub floor: u64,
    pub step: u64,
    pub cap: u64,
    /// The fraction of its limit use grows a pod at.
    pub grow_at: f64,
}

impl Sizes {
    /// From the runtime's settings; none when pods aren't resized: no cap, or a floor at or above it.
    pub fn settings(config: &Config) -> Option<Self> {
        let cap = sloppod_contracts::storage_bytes(config.session_memory.as_deref()?)?;
        let floor = config.session_memory_floor.min(cap);
        (floor < cap).then_some(Self {
            floor,
            step: config.session_memory_step.min(cap),
            cap,
            grow_at: config.session_memory_grow_at,
        })
    }

    /// When a supervisor that reports its memory is to report it at once.
    pub fn thresholds(&self) -> MemoryThresholds {
        MemoryThresholds {
            grow_at: self.grow_at,
            pressure: PRESSURE,
        }
    }
}

/// The memory a new pod of a session of `kind` is placed with, as a Kubernetes quantity: the floor, when pods are
/// resized (ADR 39); `session.memory` when they aren't; a utility session's own size for one.
pub fn placed_with(config: &Config, kind: sloppod_protocol::api::SessionKind) -> Option<String> {
    if kind == sloppod_protocol::api::SessionKind::Utility {
        return config.utility_memory.clone();
    }
    match Sizes::settings(config) {
        Some(sizes) => Some(sloppod_contracts::quantity(sizes.floor)),
        None => config.session_memory.clone(),
    }
}

/// Whether a session's pod is resized: pods are, and it isn't a utility session, which keeps its fixed size.
pub fn resized(config: &Config, kind: sloppod_protocol::api::SessionKind) -> Option<Sizes> {
    (kind != sloppod_protocol::api::SessionKind::Utility)
        .then(|| Sizes::settings(config))
        .flatten()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Grow,
    Shrink,
    /// A growth the node couldn't fit, given up as the session went idle: its need ended with the work, and a pending
    /// resize holds room on the node meanwhile.
    Withdraw,
}

impl Direction {
    fn name(self) -> &'static str {
        match self {
            Direction::Grow => "grow",
            Direction::Shrink => "shrink",
            Direction::Withdraw => "withdraw",
        }
    }
}

/// What size, if any, to ask for a pod, from its supervisor's reading and its pod as the cluster has it. `idle_for` is
/// how long the session has been idle, none while it isn't.
pub fn decide(
    sizes: &Sizes,
    reading: &Memory,
    pod: &PodMemory,
    idle_for: Option<Duration>,
) -> Option<(Direction, u64)> {
    let limit = pod.allocated.or(reading.limit)?;
    let used = reading.used() as f64;
    if pod.resizing() {
        // Nothing more is asked while one is outstanding, but a growth that can't fit is given up once the work it
        // was for is over.
        let cannot_fit = matches!(
            pod.resize,
            Some(Resize::Deferred(_) | Resize::Infeasible(_))
        );
        let growing = pod.desired.is_some_and(|desired| desired > limit);
        let idle = idle_for.is_some_and(|idle| idle >= WITHDRAW_AFTER);
        return (cannot_fit && growing && idle).then_some((Direction::Withdraw, limit));
    }
    let pressed = reading.pressure_some.is_some_and(|some| some > PRESSURE);
    if limit < sizes.cap && (used >= sizes.grow_at * limit as f64 || pressed) {
        let mut to = (limit + sizes.step).min(sizes.cap);
        while to < sizes.cap && used >= sizes.grow_at * to as f64 {
            to = (to + sizes.step).min(sizes.cap);
        }
        return Some((Direction::Grow, to));
    }
    if idle_for.is_some_and(|idle| idle >= SHRINK_AFTER) {
        // The sizes from the floor up to the limit, or the cap for a pod placed above it.
        let ceiling = limit.min(sizes.cap);
        let mut to = sizes.floor;
        while used >= SHRINK_TO * to as f64 {
            if to >= ceiling {
                return None;
            }
            to = (to + sizes.step).min(ceiling);
        }
        if to < limit && reading.current + SHRINK_MARGIN <= to {
            return Some((Direction::Shrink, to));
        }
    }
    None
}

/// How a resize the kubelet hasn't finished stands, as far as it's recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stands {
    InProgress,
    Error,
    Deferred,
    Infeasible,
}

impl Stands {
    fn of(resize: &Resize) -> Self {
        match resize {
            Resize::InProgress => Stands::InProgress,
            Resize::Error(_) => Stands::Error,
            Resize::Deferred(_) => Stands::Deferred,
            Resize::Infeasible(_) => Stands::Infeasible,
        }
    }
}

/// A resize this replica asked for and is following.
#[derive(Debug)]
struct Asked {
    direction: Direction,
    from: u64,
    to: u64,
    at: Instant,
    stands: Option<Stands>,
    /// The agent was told its node can't fit it.
    told: bool,
}

/// What a session's link knows of resizing its pod: how long it has been idle, and the resize it asked for. One per
/// link, so only the replica the session's link is on, its owner, resizes it; one that takes the link over starts
/// afresh, from what the cluster shows.
#[derive(Debug, Default)]
pub struct Tracker {
    idle_since: Option<Instant>,
    asked: Option<Asked>,
    /// Nothing is asked before then: the cluster refused the last ask.
    held_until: Option<Instant>,
}

/// A growth the pod's node can't fit, to tell the agent of (ADR 39), in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CannotFit {
    pub used: u64,
    pub from: u64,
    pub to: u64,
    /// The node can never fit it, rather than not now.
    pub never: bool,
}

/// What to do about a reading: events to record, what to tell the agent, and the size to ask for.
#[derive(Debug, Default)]
pub struct Step {
    pub events: Vec<Event>,
    pub notices: Vec<String>,
    /// A growth the node can't fit, which the agent hasn't been told of.
    pub cannot_fit: Option<CannotFit>,
    pub ask: Option<(Direction, u64)>,
    /// The size the pod has, which an ask is from.
    pub from: u64,
}

impl Tracker {
    /// Follows the resize asked for, and decides what to ask next. `idle` is whether the session is idle now, and
    /// `since_turn` how long ago its last turn ended, which catches a turn between two readings.
    pub fn step(
        &mut self,
        sizes: &Sizes,
        reading: &Memory,
        pod: &PodMemory,
        idle: bool,
        since_turn: Option<Duration>,
        now: Instant,
    ) -> Step {
        self.idle_since = if idle {
            let turn_ended = since_turn.and_then(|since| now.checked_sub(since));
            let since = self.idle_since.unwrap_or(now);
            Some(turn_ended.map_or(since, |ended| since.max(ended)))
        } else {
            None
        };
        let mut step = Step {
            from: pod.allocated.or(reading.limit).unwrap_or_default(),
            ..Step::default()
        };
        // A growth outstanding that this link didn't ask for: another replica, or an earlier link, asked for it before
        // the session's link came here (ADR 38), or the agent with `request_memory`. It's followed from how it stands
        // now, recording no event for what already stands; the agent is told if it can't fit, since which link told it,
        // if any, isn't known, and a notice again after a handover costs less than none.
        if self.asked.is_none()
            && let (Some(desired), Some(allocated)) = (pod.desired, pod.allocated)
            && desired > allocated
        {
            let stands = pod.resize.as_ref().map(Stands::of);
            self.asked = Some(Asked {
                direction: Direction::Grow,
                from: allocated,
                to: desired,
                at: now,
                stands,
                told: false,
            });
        }
        if let Some(asked) = &mut self.asked {
            if pod.allocated == Some(asked.to) && pod.resize.is_none() {
                step.events.push(events::memory_resized(
                    asked.direction.name(),
                    "done",
                    asked.from,
                    asked.to,
                ));
                if asked.told {
                    step.notices.push(grown_notice(asked.to));
                }
                self.asked = None;
            } else if pod.desired != Some(asked.to) {
                // The watch hasn't caught up with the ask yet; or the pod is no longer the one asked of, or was asked
                // for something else.
                if pod.desired == Some(asked.from) && now.duration_since(asked.at) < CATCH_UP {
                    return step;
                }
                self.asked = None;
            } else {
                let stands = pod.resize.as_ref().map(Stands::of);
                if stands != asked.stands {
                    asked.stands = stands;
                    let outcome = match stands {
                        Some(Stands::Deferred) => Some("deferred"),
                        Some(Stands::Infeasible) => Some("infeasible"),
                        Some(Stands::Error) => Some("error"),
                        Some(Stands::InProgress) | None => None,
                    };
                    if let Some(outcome) = outcome {
                        step.events.push(events::memory_resized(
                            asked.direction.name(),
                            outcome,
                            asked.from,
                            asked.to,
                        ));
                    }
                }
                // Outside the change above, so a growth taken up while it already stands is told too: one the agent
                // asked for with `request_memory` that the kubelet answered after the tool stopped waiting.
                if asked.direction == Direction::Grow
                    && matches!(asked.stands, Some(Stands::Deferred | Stands::Infeasible))
                    && !asked.told
                {
                    asked.told = true;
                    step.cannot_fit = Some(CannotFit {
                        used: reading.used(),
                        from: asked.from,
                        to: asked.to,
                        never: asked.stands == Some(Stands::Infeasible),
                    });
                }
            }
        }
        if self.held_until.is_some_and(|until| now < until) {
            return step;
        }
        let idle_for = self.idle_since.map(|since| now.duration_since(since));
        step.ask = decide(sizes, reading, pod, idle_for);
        step
    }

    /// Records what came of asking for `to` from `from`: the events to record and what to tell the agent.
    pub fn asked(
        &mut self,
        direction: Direction,
        from: u64,
        to: u64,
        result: &sloppod_contracts::Result<ResizeAsked>,
        used: u64,
        now: Instant,
    ) -> (Vec<Event>, Option<CannotFit>) {
        let name = direction.name();
        match result {
            Ok(ResizeAsked::Asked) => {
                // A withdrawal puts the pod back at what it has: nothing more to follow.
                if direction != Direction::Withdraw {
                    self.asked = Some(Asked {
                        direction,
                        from,
                        to,
                        at: now,
                        stands: None,
                        told: false,
                    });
                } else {
                    self.asked = None;
                }
                (vec![events::memory_resized(name, "asked", from, to)], None)
            }
            Ok(ResizeAsked::TooBig(_)) => {
                self.held_until = Some(now + HOLD_AFTER_REFUSAL);
                let cannot_fit = (direction == Direction::Grow).then_some(CannotFit {
                    used,
                    from,
                    to,
                    never: true,
                });
                (
                    vec![events::memory_resized(name, "infeasible", from, to)],
                    cannot_fit,
                )
            }
            Err(_) => {
                self.held_until = Some(now + HOLD_AFTER_REFUSAL);
                (
                    vec![events::memory_resized(name, "refused", from, to)],
                    None,
                )
            }
        }
    }
}

/// Acts on a reading of the session's pod's memory: follows the resize asked for, and asks for the next. Holds the
/// link's tracker throughout, so a session's readings are dealt with one at a time.
pub async fn on_reading(
    state: AppState,
    session_id: Uuid,
    sizes: Sizes,
    mut tracker: tokio::sync::OwnedMutexGuard<Tracker>,
    reading: Memory,
) {
    let Some(pod) = state.pods.session_pod(session_id) else {
        return;
    };
    let idle = state.hub.busy(session_id).await == Some(false)
        && state.hub.background_tasks(session_id).await == 0;
    let since_turn = state.hub.since_last_turn(session_id).await;
    let mut step = tracker.step(
        &sizes,
        &reading,
        &pod.memory,
        idle,
        since_turn,
        Instant::now(),
    );
    for event in step.events {
        state.events.emit(session_id, event);
    }
    // Only that a growth the agent was told couldn't fit went through: one that ended its turn to move for it carries on
    // from this notice.
    for notice in step.notices {
        state.hub.notify(session_id, notice).await;
    }
    tell_cannot_fit(&state, session_id, step.cannot_fit).await;
    // A growth the agent is moving for isn't given up: the move takes it at the session's first quiet moment.
    if matches!(step.ask, Some((Direction::Withdraw, _))) && move_wanted(&state, session_id).await {
        step.ask = None;
    }
    let Some((direction, to)) = step.ask else {
        return;
    };
    // `request_memory` may have asked for more since the reading began: a growth to less would undo it.
    if direction == Direction::Grow
        && state
            .pods
            .session_pod(session_id)
            .and_then(|pod| pod.memory.desired)
            .is_some_and(|desired| desired >= to)
    {
        return;
    }
    let result = state
        .placement
        .resize_memory(&session_id.to_string(), to)
        .await;
    match &result {
        Ok(ResizeAsked::Asked) => {
            tracing::info!(session = %session_id, direction = direction.name(), from = step.from, to, "resizing the session's pod");
        }
        Ok(ResizeAsked::TooBig(message)) => {
            tracing::info!(session = %session_id, from = step.from, to, %message, "the session's node can never fit its pod's growth");
        }
        Err(e) => {
            tracing::warn!(session = %session_id, direction = direction.name(), to, error = %e, "resizing the session's pod");
        }
    }
    let (events, cannot_fit) = tracker.asked(
        direction,
        step.from,
        to,
        &result,
        reading.used(),
        Instant::now(),
    );
    for event in events {
        state.events.emit(session_id, event);
    }
    tell_cannot_fit(&state, session_id, cannot_fit).await;
}

/// Whether the session's agent asked for its pod to move for memory, and it hasn't yet.
async fn move_wanted(state: &AppState, session_id: Uuid) -> bool {
    match sloppod_db::memory_moves::get(&state.db, session_id).await {
        Ok(wanted) => wanted.is_some(),
        Err(e) => {
            tracing::warn!(session = %session_id, error = %e, "reading whether a session's pod is to move");
            // Kept rather than given up: the move, if there is one, gives it up itself if it can't be made.
            true
        }
    }
}

/// Tells the agent its node can't fit a growth, offering a move where its workspace can follow it to another node.
/// Not when it has asked for a move already: what `request_memory` answered told it.
async fn tell_cannot_fit(state: &AppState, session_id: Uuid, cannot_fit: Option<CannotFit>) {
    let Some(cannot_fit) = cannot_fit else {
        return;
    };
    if move_wanted(state, session_id).await {
        return;
    }
    let movable = state
        .placement
        .volume_follows(&session_id.to_string())
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(session = %session_id, error = %e, "reading whether a session's volume can follow its pod");
            false
        });
    state
        .hub
        .notify_info(session_id, cannot_fit_notice(&cannot_fit, movable))
        .await;
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// What a move costs, as the agent is told when one is offered or taken up.
pub const MOVE_COSTS: &str = "A move ends whatever you run in the background, and the new pod starts with no page \
    cache, so the next build reads its files from disk again.";

/// What the agent is told when its pod needs more memory than its node can give it (ADR 39), offering a move to a
/// node with room when `movable`.
fn cannot_fit_notice(cannot_fit: &CannotFit, movable: bool) -> String {
    let why = if cannot_fit.never {
        "its node can never fit that"
    } else {
        "its node has no room for that now; the cluster keeps trying, and you're told if it goes through"
    };
    let mut text = format!(
        "sloppod: this session's pod uses {} of its {} memory and was to grow to {}, but {why}. Until it grows, heavy \
         work may run out of memory and be killed: carry on with less where you can (e.g. `cargo build -j2`, which \
         saves about 0.7 GiB on a clean build).",
        gib(cannot_fit.used),
        gib(cannot_fit.from),
        gib(cannot_fit.to),
    );
    if movable {
        text.push_str(&format!(
            " If you need it, call `{}` with `{}`: your pod then moves to a node with room at your first quiet moment, \
             once nothing of yours runs in the background and your turn has ended, and you carry on this conversation \
             there. {MOVE_COSTS} Without that, the growth is given up once the session goes idle.",
            crate::moves::REQUEST_MEMORY,
            sloppod_contracts::quantity(cannot_fit.to),
        ));
    }
    text
}

/// What the agent is told when a growth it was told couldn't fit went through after all.
fn grown_notice(to: u64) -> String {
    format!(
        "sloppod: this session's pod has grown to {} of memory after all.",
        gib(to)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GI: u64 = 1 << 30;
    const MI: u64 = 1 << 20;

    fn sizes() -> Sizes {
        Sizes {
            floor: GI,
            step: GI,
            cap: 4 * GI,
            grow_at: 0.7,
        }
    }

    fn reading(limit: u64, used: u64, current: u64) -> Memory {
        Memory {
            limit: Some(limit),
            current,
            anon: used,
            file: current.saturating_sub(used),
            ..Default::default()
        }
    }

    fn at(size: u64) -> PodMemory {
        PodMemory {
            desired: Some(size),
            allocated: Some(size),
            resize: None,
        }
    }

    const IDLE_LONG: Option<Duration> = Some(SHRINK_AFTER);

    #[test]
    fn grows_ahead_of_need_to_the_size_that_puts_use_back_under_the_threshold() {
        let s = sizes();
        assert_eq!(decide(&s, &reading(GI, 600 * MI, GI), &at(GI), None), None);
        assert_eq!(
            decide(&s, &reading(GI, 750 * MI, GI), &at(GI), None),
            Some((Direction::Grow, 2 * GI))
        );
        // 1.5 GiB is above 70% of 2Gi too: straight to 3Gi.
        assert_eq!(
            decide(&s, &reading(GI, 1536 * MI, 1536 * MI), &at(GI), None),
            Some((Direction::Grow, 3 * GI))
        );
        assert_eq!(
            decide(&s, &reading(3 * GI, 3 * GI, 3 * GI), &at(3 * GI), None),
            Some((Direction::Grow, 4 * GI))
        );
        // At the cap, nothing more.
        assert_eq!(
            decide(&s, &reading(4 * GI, 4 * GI, 4 * GI), &at(4 * GI), None),
            None
        );
    }

    #[test]
    fn page_cache_does_not_grow_a_pod_but_pressure_does() {
        let s = sizes();
        // All of it page cache: the kernel reclaims that.
        assert_eq!(decide(&s, &reading(GI, 200 * MI, GI), &at(GI), None), None);
        let mut pressed = reading(GI, 200 * MI, GI);
        pressed.pressure_some = Some(PRESSURE + 1.0);
        assert_eq!(
            decide(&s, &pressed, &at(GI), None),
            Some((Direction::Grow, 2 * GI))
        );
    }

    #[test]
    fn nothing_more_is_asked_while_a_resize_is_outstanding() {
        let s = sizes();
        let busy = reading(GI, 900 * MI, GI);
        let asked = PodMemory {
            desired: Some(2 * GI),
            allocated: Some(GI),
            resize: None,
        };
        assert_eq!(decide(&s, &busy, &asked, None), None);
        let in_progress = PodMemory {
            resize: Some(Resize::InProgress),
            ..at(2 * GI)
        };
        assert_eq!(decide(&s, &busy, &in_progress, None), None);
    }

    #[test]
    fn a_growth_that_cannot_fit_is_withdrawn_once_the_session_is_idle() {
        let s = sizes();
        let r = reading(GI, 300 * MI, GI);
        for resize in [
            Resize::Deferred("no room".into()),
            Resize::Infeasible("never".into()),
        ] {
            let pending = PodMemory {
                desired: Some(2 * GI),
                allocated: Some(GI),
                resize: Some(resize),
            };
            assert_eq!(decide(&s, &r, &pending, None), None);
            assert_eq!(decide(&s, &r, &pending, Some(WITHDRAW_AFTER / 2)), None);
            assert_eq!(
                decide(&s, &r, &pending, Some(WITHDRAW_AFTER)),
                Some((Direction::Withdraw, GI))
            );
        }
    }

    #[test]
    fn shrinks_only_long_idle_and_with_room_under_the_new_size() {
        let s = sizes();
        // 300 MiB used and little page cache: back to the floor.
        let small = reading(4 * GI, 300 * MI, 400 * MI);
        assert_eq!(decide(&s, &small, &at(4 * GI), None), None);
        assert_eq!(
            decide(&s, &small, &at(4 * GI), Some(SHRINK_AFTER / 2)),
            None
        );
        assert_eq!(
            decide(&s, &small, &at(4 * GI), IDLE_LONG),
            Some((Direction::Shrink, GI))
        );
        // 800 MiB used: under half of 2Gi, not of 1Gi.
        assert_eq!(
            decide(
                &s,
                &reading(4 * GI, 800 * MI, 900 * MI),
                &at(4 * GI),
                IDLE_LONG
            ),
            Some((Direction::Shrink, 2 * GI))
        );
        // Page cache keeps all of it near the limit: the kubelet would refuse it.
        assert_eq!(
            decide(
                &s,
                &reading(4 * GI, 300 * MI, 4 * GI),
                &at(4 * GI),
                IDLE_LONG
            ),
            None
        );
        // Not within the margin under the target.
        assert_eq!(
            decide(
                &s,
                &reading(2 * GI, 300 * MI, 900 * MI),
                &at(2 * GI),
                IDLE_LONG
            ),
            None
        );
        // At the floor already.
        assert_eq!(
            decide(&s, &reading(GI, 100 * MI, 100 * MI), &at(GI), IDLE_LONG),
            None
        );
    }

    #[test]
    fn a_pod_at_or_above_the_cap_is_not_grown() {
        let s = sizes();
        let r = reading(8 * GI, 7 * GI, 7 * GI);
        assert_eq!(decide(&s, &r, &at(8 * GI), None), None);
    }

    #[test]
    fn follows_a_growth_through_deferred_to_done_telling_the_agent_once() {
        let s = sizes();
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let busy = reading(GI, 800 * MI, GI);
        let step = tracker.step(&s, &busy, &at(GI), false, None, now);
        assert_eq!(step.ask, Some((Direction::Grow, 2 * GI)));
        let (events, cannot_fit) = tracker.asked(
            Direction::Grow,
            GI,
            2 * GI,
            &Ok(ResizeAsked::Asked),
            busy.used(),
            now,
        );
        assert_eq!(events.len(), 1);
        assert!(cannot_fit.is_none());
        // The watch hasn't caught up: nothing is asked again.
        let step = tracker.step(
            &s,
            &busy,
            &at(GI),
            false,
            None,
            now + Duration::from_secs(1),
        );
        assert_eq!(step.ask, None);
        assert!(step.events.is_empty());
        let deferred = PodMemory {
            desired: Some(2 * GI),
            allocated: Some(GI),
            resize: Some(Resize::Deferred("Node didn't have enough capacity".into())),
        };
        let step = tracker.step(
            &s,
            &busy,
            &deferred,
            false,
            None,
            now + Duration::from_secs(2),
        );
        assert_eq!(step.events.len(), 1);
        assert!(step.notices.is_empty());
        assert_eq!(step.cannot_fit.map(|c| c.never), Some(false));
        assert_eq!(step.ask, None);
        // Still deferred: nothing new.
        let step = tracker.step(
            &s,
            &busy,
            &deferred,
            false,
            None,
            now + Duration::from_secs(3),
        );
        assert!(step.events.is_empty() && step.notices.is_empty() && step.cannot_fit.is_none());
        // Done: recorded, and the agent hears it got it.
        let step = tracker.step(
            &s,
            &busy,
            &at(2 * GI),
            false,
            None,
            now + Duration::from_secs(4),
        );
        assert_eq!(step.events.len(), 1);
        assert_eq!(step.notices.len(), 1);
        assert!(step.notices[0].contains("2.0 GiB"));
        assert!(tracker.asked.is_none());
    }

    #[test]
    fn a_resize_done_without_trouble_tells_the_agent_nothing() {
        let s = sizes();
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let busy = reading(GI, 800 * MI, GI);
        tracker.asked(
            Direction::Grow,
            GI,
            2 * GI,
            &Ok(ResizeAsked::Asked),
            busy.used(),
            now,
        );
        let step = tracker.step(&s, &busy, &at(2 * GI), false, None, now);
        assert_eq!(step.events.len(), 1);
        assert!(step.notices.is_empty());
    }

    #[test]
    fn a_refused_resize_holds_further_asks_for_a_while() {
        let s = sizes();
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let busy = reading(GI, 800 * MI, GI);
        let (events, cannot_fit) = tracker.asked(
            Direction::Grow,
            GI,
            2 * GI,
            &Ok(ResizeAsked::TooBig(
                "node didn't have enough allocatable resources".into(),
            )),
            busy.used(),
            now,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(cannot_fit.map(|c| c.never), Some(true));
        assert_eq!(tracker.step(&s, &busy, &at(GI), false, None, now).ask, None);
        assert_eq!(
            tracker
                .step(&s, &busy, &at(GI), false, None, now + HOLD_AFTER_REFUSAL)
                .ask,
            Some((Direction::Grow, 2 * GI))
        );
    }

    #[test]
    fn idleness_counts_from_the_first_idle_reading_and_resets_when_busy() {
        let s = sizes();
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let small = reading(4 * GI, 300 * MI, 400 * MI);
        assert_eq!(
            tracker.step(&s, &small, &at(4 * GI), true, None, now).ask,
            None
        );
        assert_eq!(
            tracker
                .step(&s, &small, &at(4 * GI), false, None, now + SHRINK_AFTER)
                .ask,
            None
        );
        assert_eq!(
            tracker
                .step(&s, &small, &at(4 * GI), true, None, now + SHRINK_AFTER)
                .ask,
            None
        );
        assert_eq!(
            tracker
                .step(&s, &small, &at(4 * GI), true, None, now + SHRINK_AFTER * 2)
                .ask,
            Some((Direction::Shrink, GI))
        );
    }

    #[test]
    fn a_replaced_pod_ends_the_resize_followed() {
        let s = sizes();
        let mut tracker = Tracker::default();
        let now = Instant::now();
        tracker.asked(Direction::Grow, GI, 2 * GI, &Ok(ResizeAsked::Asked), 0, now);
        tracker.step(&s, &reading(GI, 0, 0), &at(GI), false, None, now + CATCH_UP);
        assert!(tracker.asked.is_none());
    }

    #[test]
    fn a_pod_above_the_cap_shrinks_no_further_than_use_allows() {
        let s = sizes();
        // 2.5 GiB in use: no size up to the cap has it under half, so nothing.
        assert_eq!(
            decide(
                &s,
                &reading(8 * GI, 2560 * MI, 2560 * MI),
                &at(8 * GI),
                IDLE_LONG
            ),
            None
        );
        // 1.5 GiB: the cap has it under half.
        assert_eq!(
            decide(
                &s,
                &reading(8 * GI, 1536 * MI, 1536 * MI),
                &at(8 * GI),
                IDLE_LONG
            ),
            Some((Direction::Shrink, 4 * GI))
        );
    }

    #[test]
    fn a_turn_between_readings_counts_as_activity() {
        let s = sizes();
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let small = reading(4 * GI, 300 * MI, 400 * MI);
        tracker.step(&s, &small, &at(4 * GI), true, None, now);
        // Idle at both readings, but a turn ended a minute ago: idle only since then.
        let later = now + SHRINK_AFTER;
        let step = tracker.step(
            &s,
            &small,
            &at(4 * GI),
            true,
            Some(Duration::from_secs(60)),
            later,
        );
        assert_eq!(step.ask, None);
        let step = tracker.step(
            &s,
            &small,
            &at(4 * GI),
            true,
            Some(SHRINK_AFTER),
            later + SHRINK_AFTER - Duration::from_secs(60),
        );
        assert_eq!(step.ask, Some((Direction::Shrink, GI)));
    }

    #[test]
    fn a_growth_asked_before_the_link_came_here_is_followed() {
        let s = sizes();
        let now = Instant::now();
        let busy = reading(GI, 800 * MI, GI);
        let asked = PodMemory {
            desired: Some(2 * GI),
            allocated: Some(GI),
            resize: None,
        };
        let deferred = PodMemory {
            resize: Some(Resize::Deferred("no room".into())),
            ..asked.clone()
        };
        // Pending without a word yet: its being deferred is told here.
        let mut tracker = Tracker::default();
        assert!(
            tracker
                .step(&s, &busy, &asked, false, None, now)
                .notices
                .is_empty()
        );
        let step = tracker.step(&s, &busy, &deferred, false, None, now);
        assert!(step.cannot_fit.is_some());
        // Deferred already, e.g. a growth `request_memory` asked for that the kubelet answered after the tool stopped
        // waiting: told, though its outcome isn't recorded again, and then its going through.
        let mut tracker = Tracker::default();
        let step = tracker.step(&s, &busy, &deferred, false, None, now);
        assert!(step.notices.is_empty() && step.events.is_empty());
        assert_eq!(step.cannot_fit.map(|c| c.never), Some(false));
        let step = tracker.step(&s, &busy, &deferred, false, None, now);
        assert!(step.cannot_fit.is_none());
        let step = tracker.step(&s, &busy, &at(2 * GI), false, None, now);
        assert_eq!(step.notices.len(), 1);
        assert!(step.notices[0].contains("grown"));
    }
}
