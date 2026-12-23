//! Memory a session's agent asks for ahead of heavy work, and moving a pod whose node can't fit it (ADR 39). The agent
//! asks with `request_memory`, which resizes its pod in place as the loop in [`crate::resize`] does. When the node has
//! no room for that, now or ever, the pod is replaced at the larger size, through the path image rolls take, once the
//! session is quiet and none of the agent's commands run: the scheduler places the new pod where there's room, and
//! the agent carries on its conversation there. Once it's placed, the floor is written back into the session's
//! Sandbox, so its next pod starts small again.

use std::time::Duration;

use serde_json::{Value, json};
use sloppod_contracts::ResizeAsked;
use sloppod_db::memory_moves;

use crate::pods::{PodMemory, Resize};
use crate::resize::{MOVE_COSTS, Sizes};
use crate::{AppState, db};
use uuid::Uuid;

pub const REQUEST_MEMORY: &str = "request_memory";

/// How long `request_memory` waits for the kubelet to answer a resize.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);
/// How long after asking `request_memory` looks for a smaller size asked over its own.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(3);
/// How long a moved pod may wait for a node with room before the move is given up, once parking has nothing left to
/// free (`room::left_to_park`).
const GIVE_UP_AFTER: chrono::Duration = chrono::Duration::minutes(5);
/// How long a moved pod may wait for room at most, whatever is left to park: a session that looks quiet may still refuse
/// a park (a background task of its agent's holds it), and its owner is another replica.
const GIVE_UP_BY: chrono::Duration = chrono::Duration::minutes(15);

pub fn tool() -> Value {
    json!({
        "name": REQUEST_MEMORY,
        "description": format!("Grow this session's pod's memory before heavy work you know is coming (e.g. `4Gi` before a clean release build); it also grows by itself, but a fast build can outrun that. If its node can't fit it, the pod moves to a node with room once your turn ends with nothing running in the background. {MOVE_COSTS} Also takes up a move you're offered."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "size": {"type": "string", "description": "e.g. \"4Gi\""},
            },
            "required": ["size"],
        },
    })
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The size `asked` comes to: the next of the sizes a pod moves between (the floor, then a step at a time), at most
/// the cap.
fn on_the_ladder(sizes: &Sizes, asked: u64) -> u64 {
    let mut size = sizes.floor;
    while size < asked && size < sizes.cap {
        size = (size + sizes.step).min(sizes.cap);
    }
    size
}

/// How a growth to `size` stands on the pod as the cluster shows it: done, the node unable to fit it (never, or not
/// now), or neither yet.
fn answer(pod: &PodMemory, size: u64) -> Option<Option<bool>> {
    if pod.allocated.is_some_and(|allocated| allocated >= size) {
        return Some(None);
    }
    if pod.desired.is_some_and(|desired| desired >= size) {
        return match &pod.resize {
            Some(Resize::Infeasible(_)) => Some(Some(true)),
            Some(Resize::Deferred(_)) => Some(Some(false)),
            _ => None,
        };
    }
    None
}

/// `request_memory`: grows the session's pod to the size asked, and offers a move where its node can't fit that.
pub async fn request(
    state: &AppState,
    row: &db::SessionRow,
    arguments: &Value,
) -> Result<String, String> {
    let Some(sizes) = crate::resize::resized(&state.config, row.kind) else {
        return Err(
            "this deployment doesn't resize session pods: yours has the memory it was placed with"
                .into(),
        );
    };
    let asked = arguments["size"]
        .as_str()
        .and_then(sloppod_contracts::storage_bytes)
        .ok_or("give the `size` as a Kubernetes quantity, e.g. \"4Gi\"")?;
    if asked > sizes.cap {
        return Err(format!(
            "a session can have at most {} of memory",
            sloppod_contracts::quantity(sizes.cap)
        ));
    }
    let size = on_the_ladder(&sizes, asked);
    let id = row.id;
    let pod = state
        .pods
        .session_pod(id)
        .ok_or("this session has no live pod to resize")?;
    let Some(from) = pod.memory.allocated else {
        return Err("the cluster doesn't say yet how much memory this session's pod has; try again in a moment".into());
    };
    if from >= size {
        return Ok(format!(
            "This session's pod has {} of memory already.",
            gib(from)
        ));
    }
    let mut never = None;
    if !pod.memory.desired.is_some_and(|desired| desired >= size) {
        match state.placement.resize_memory(&id.to_string(), size).await {
            Ok(ResizeAsked::Asked) => {
                tracing::info!(session = %id, from, to = size, "resizing the session's pod, as its agent asked");
                state.events.emit(
                    id,
                    crate::events::memory_resized("grow", "asked", from, size),
                );
            }
            Ok(ResizeAsked::TooBig(message)) => {
                tracing::info!(session = %id, from, to = size, %message, "the session's node can never fit what its agent asked for");
                state.events.emit(
                    id,
                    crate::events::memory_resized("grow", "infeasible", from, size),
                );
                never = Some(true);
            }
            Err(e) => {
                tracing::warn!(session = %id, to = size, error = %e, "resizing the session's pod, as its agent asked");
                state.events.emit(
                    id,
                    crate::events::memory_resized("grow", "refused", from, size),
                );
                return Err(format!(
                    "the cluster refused to resize this session's pod: {e}"
                ));
            }
        }
    }
    // The kubelet answers in the pod's status, which the runtime's watch shows a moment later.
    let started = tokio::time::Instant::now();
    let deadline = started + ANSWER_WITHIN;
    let mut asked_again = false;
    while never.is_none() {
        let now = state.pods.session_pod(id).map(|pod| pod.memory);
        // The resize loop may have asked for less from a reading taken before this asked: asked once more, after
        // the watch has had time to show this ask.
        if !asked_again
            && tokio::time::Instant::now() >= started + ASK_AGAIN_AFTER
            && now.as_ref().is_some_and(|pod| {
                pod.desired.is_some_and(|desired| desired < size) && pod.allocated < Some(size)
            })
        {
            asked_again = true;
            if let Ok(ResizeAsked::TooBig(_)) =
                state.placement.resize_memory(&id.to_string(), size).await
            {
                never = Some(true);
                continue;
            }
        }
        match now.as_ref().and_then(|pod| answer(pod, size)) {
            Some(None) => {
                return Ok(format!(
                    "This session's pod has grown to {} of memory.",
                    gib(size)
                ));
            }
            Some(cannot) => never = cannot,
            None if tokio::time::Instant::now() >= deadline => {
                return Ok(format!(
                    "Asked for {} of memory; the kubelet is still applying it. You're told if the node can't fit it.",
                    gib(size)
                ));
            }
            None => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    let never = never.unwrap_or_default();
    let why = if never {
        "its node can never fit that"
    } else {
        "its node has no room for that now"
    };
    let follows = state
        .placement
        .volume_follows(&id.to_string())
        .await
        .map_err(|e| format!("reading whether this session's workspace can move: {e}"))?;
    if !follows {
        let after = if never {
            ""
        } else {
            " The kubelet keeps trying while you work, and you're told if it goes through; once the session has been idle \
             for a minute it's given up, so it doesn't hold room on the node, and you can ask again before the work."
        };
        return Ok(format!(
            "This session's pod has {} of memory, and {why}. Its workspace volume is tied to its node, so it can't \
             move to another.{after} Until it grows, heavy work may run out of memory and be killed: carry on with \
             less where you can (e.g. `cargo build -j2`, which saves about 0.7 GiB on a clean build).",
            gib(from),
        ));
    }
    let under_way = memory_moves::want(&state.db, id, size, from)
        .await
        .map_err(|e| format!("recording the move: {e}"))?;
    if under_way {
        return Ok("This session's pod is moving to a node with more memory already.".into());
    }
    state.events.emit(
        id,
        crate::events::memory_resized("move", "asked", from, size),
    );
    let first = if never {
        ""
    } else {
        " If the node finds room before then, it grows in place and doesn't move."
    };
    Ok(format!(
        "This session's pod has {} of memory, and {why}. It moves to a node with room for {} at your first quiet \
         moment: once nothing of yours runs in the background and your turn has ended, and you carry on this \
         conversation there.{first} {MOVE_COSTS} Until then, heavy work may run out of memory and be killed: carry \
         on with less, or end your turn to move now.",
        gib(from),
        gib(size),
    ))
}

/// What to do about a move, from the session and its pod as the cluster shows them.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// Nothing yet: the old pod is on its way out, or the moved pod on its way to a node.
    Wait,
    /// The pod has the memory, in place, or the session's pod ended otherwise: nothing to move.
    Moot,
    /// Replace the pod at the move's size, once the session is quiet: not begun yet, or begun and the old pod still
    /// there well after, as when the replica that began it ended before deleting it.
    Move,
    /// The moved pod is on a node with the move's size: write the floor back for the pod after it.
    Placed,
    /// The pod after the old one is on a node with less than the move's size: something placed it at another size.
    Short,
    /// The moved pod has waited [`GIVE_UP_AFTER`] for room: put the earlier size back, unless parking has more to free.
    GiveUp,
}

/// How long the old pod may still show after a move began before it's taken as not deleted: longer than the pod
/// watch takes to show a delete.
const DELETE_SHOWS_WITHIN: chrono::Duration = chrono::Duration::seconds(30);

fn next(
    wanted: &memory_moves::Move,
    pod: Option<&crate::pods::SessionPod>,
    now: chrono::DateTime<chrono::Utc>,
) -> Next {
    let size = wanted.size as u64;
    let begun = wanted.moved_at.zip(wanted.from_pod.as_deref());
    let old = |pod: &crate::pods::SessionPod| {
        begun.is_some_and(|(_, from)| pod.uid.as_deref() == Some(from))
    };
    match (pod, begun) {
        (Some(pod), _) if begun.is_none() || old(pod) => {
            if pod
                .memory
                .allocated
                .is_some_and(|allocated| allocated >= size)
            {
                Next::Moot
            } else if begun.is_some_and(|(moved, _)| now - moved < DELETE_SHOWS_WITHIN) {
                Next::Wait
            } else {
                Next::Move
            }
        }
        // No pod to move: it ended, and the next one starts as any other does.
        (None, None) => Next::Moot,
        (Some(pod), _) if pod.node.is_some() => {
            if pod.memory.desired.is_some_and(|desired| desired >= size) {
                Next::Placed
            } else {
                Next::Short
            }
        }
        (_, Some((moved, _))) if now - moved >= GIVE_UP_AFTER => Next::GiveUp,
        _ => Next::Wait,
    }
}

/// Carries on the moves of the sessions this replica owns (ADR 38): replaces a pod at the size its agent asked for
/// once the session is quiet and settled, writes the floor back once the moved pod is on a node, and gives a move up
/// when the moved pod waits too long for room.
pub async fn sweep(state: &AppState) {
    let moves = match memory_moves::all(&state.db).await {
        Ok(moves) if moves.is_empty() => return,
        Ok(moves) => moves,
        Err(e) => {
            tracing::warn!(error = %e, "listing the sessions' pods moving for memory");
            return;
        }
    };
    for wanted in state.hub.owned(moves, |m| m.session_id).await {
        if let Err(e) = carry_on(state, &wanted).await {
            tracing::warn!(session = %wanted.session_id, error = %e, "moving a session's pod for memory");
        }
    }
}

/// The session, while it can still have a pod: not parked, archived or deleted.
async fn acting(state: &AppState, id: Uuid) -> anyhow::Result<Option<db::SessionRow>> {
    Ok(db::get_session(&state.db, id).await?.filter(|s| {
        s.deleted_at.is_none()
            && s.archived_at.is_none()
            && s.phase() != sloppod_protocol::api::Phase::Parked
    }))
}

async fn carry_on(state: &AppState, wanted: &memory_moves::Move) -> anyhow::Result<()> {
    let id = wanted.session_id;
    let (size, from) = (wanted.size as u64, wanted.from_size as u64);
    let Some(session) = acting(state, id).await? else {
        // Parked or gone: its next pod, if any, starts at the floor.
        memory_moves::forget(&state.db, id).await?;
        return Ok(());
    };
    let pod = state.pods.session_pod(id);
    match next(wanted, pod.as_ref(), chrono::Utc::now()) {
        Next::Wait => {}
        Next::Moot => {
            memory_moves::forget(&state.db, id).await?;
            state.events.emit(
                id,
                crate::events::memory_resized("move", "moot", from, size),
            );
        }
        Next::Move => {
            // A moved pod waiting for room holds off other moves and image rolls, as a pod short of room does.
            if crate::room::short_of_room(&state.placement.unschedulable()) {
                return Ok(());
            }
            let Some((name, uid)) = pod.and_then(|pod| Some((pod.name, pod.uid?))) else {
                return Ok(());
            };
            let moved = state
                .hub
                .move_pod(id, || async {
                    // Recorded first, so a replica that takes the session over knows the pod after this one is the
                    // moved one, and keeps the move's size when it places the session.
                    let Some(size) = memory_moves::moving(&state.db, id, &uid).await? else {
                        anyhow::bail!("the move was forgotten before it began");
                    };
                    let replaced = async {
                        crate::lifecycle::place_at(state, &session, "memory", Some(size)).await?;
                        if !state.placement.delete_pod(&name, &uid, None).await? {
                            anyhow::bail!(
                                "the session's pod was gone or replaced before it could be moved"
                            );
                        }
                        Ok(())
                    }
                    .await;
                    if replaced.is_err() {
                        memory_moves::unmoving(&state.db, id).await?;
                    }
                    replaced
                })
                .await?;
            if moved {
                tracing::info!(session = %id, from, to = size, "moved a quiet session's pod for memory");
                state
                    .events
                    .emit(id, crate::events::restarted("pod", "memory"));
            }
        }
        Next::Placed | Next::Short => {
            let has = pod.and_then(|pod| pod.memory.desired).unwrap_or_default();
            // The floor written back for the pod after this one, named rather than left to placing, which keeps a move's
            // size while it's recorded; forgotten only once that's done, so a failure is tried again. The running pod
            // keeps its size: the Sandbox's controller doesn't touch a running pod's resources.
            let floor = crate::resize::placed_with(&state.config, session.kind)
                .as_deref()
                .and_then(sloppod_contracts::storage_bytes);
            crate::lifecycle::place_at(state, &session, "memory", floor).await?;
            memory_moves::forget(&state.db, id).await?;
            let (outcome, text) = if has >= size {
                (
                    "done",
                    format!(
                        "sloppod: this session's pod moved to a node with room and has {} of memory. Commands you \
                         ran before the move have ended.",
                        gib(has)
                    ),
                )
            } else {
                (
                    "short",
                    format!(
                        "sloppod: this session's pod was replaced, but with {} of memory rather than {}: ask with \
                         `{REQUEST_MEMORY}` again if you need it. Commands you ran before the move have ended.",
                        gib(has),
                        gib(size)
                    ),
                )
            };
            state.events.emit(
                id,
                crate::events::memory_resized("move", outcome, from, size),
            );
            // News to act on, not information: the agent ended its turn to move and carries on from this notice. It
            // comes once the pod is on a node, before its agent is up, which an information-only notice wouldn't
            // start a turn for, and the quiet session would be parked.
            state.hub.notify(id, text).await;
        }
        Next::GiveUp => {
            // Parking quiet sessions may still make room for it: given up once there's nothing left to park, or
            // it has waited [`GIVE_UP_BY`].
            let waited = wanted
                .moved_at
                .is_some_and(|moved| chrono::Utc::now() - moved >= GIVE_UP_BY);
            if !waited && crate::room::left_to_park(state, id).await? {
                return Ok(());
            }
            // Read again just before: a park since the sweep began must not be undone by placing the session.
            if acting(state, id).await?.is_none() {
                return Ok(());
            }
            crate::lifecycle::place_at(state, &session, "memory", Some(from)).await?;
            // Only the pod that waited, and only while it's as the watch last showed it: one bound to a node since is
            // left to run, and the next sweep finds it placed.
            if let Some(waiting) = &pod
                && let Some(uid) = &waiting.uid
                && !state
                    .placement
                    .delete_pod(&waiting.name, uid, waiting.resource_version.as_deref())
                    .await?
            {
                return Ok(());
            }
            memory_moves::forget(&state.db, id).await?;
            tracing::info!(session = %id, from, to = size, "gave up moving a session's pod: no node had room");
            state.events.emit(
                id,
                crate::events::memory_resized("move", "given_up", from, size),
            );
            state
                .hub
                .notify(
                    id,
                    format!(
                        "sloppod: no node had room for this session's pod at {}, so it's back at {}: carry on with \
                         less where you can (e.g. `cargo build -j2`).",
                        gib(size),
                        gib(from)
                    ),
                )
                .await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pods::SessionPod;

    const GI: u64 = 1 << 30;

    fn sizes() -> Sizes {
        Sizes {
            floor: GI,
            step: GI,
            cap: 4 * GI,
            grow_at: 0.7,
        }
    }

    #[test]
    fn a_size_asked_for_comes_to_the_next_on_the_ladder() {
        let s = sizes();
        assert_eq!(on_the_ladder(&s, GI / 2), GI);
        assert_eq!(on_the_ladder(&s, 3 * GI), 3 * GI);
        assert_eq!(on_the_ladder(&s, 3 * GI + 1), 4 * GI);
        let odd = Sizes {
            floor: GI,
            step: 2 * GI,
            cap: 4 * GI,
            grow_at: 0.7,
        };
        assert_eq!(on_the_ladder(&odd, 3 * GI + 1), 4 * GI);
    }

    #[test]
    fn the_kubelets_answer_to_a_growth() {
        let at = |desired, allocated, resize| PodMemory {
            desired: Some(desired),
            allocated: Some(allocated),
            resize,
        };
        assert_eq!(answer(&at(4 * GI, 4 * GI, None), 4 * GI), Some(None));
        assert_eq!(answer(&at(4 * GI, GI, None), 4 * GI), None);
        assert_eq!(
            answer(
                &at(4 * GI, GI, Some(Resize::Deferred("no room".into()))),
                4 * GI
            ),
            Some(Some(false))
        );
        assert_eq!(
            answer(
                &at(4 * GI, GI, Some(Resize::Infeasible("never".into()))),
                4 * GI
            ),
            Some(Some(true))
        );
        // A pending resize to less than asked isn't this one's answer.
        assert_eq!(
            answer(
                &at(2 * GI, GI, Some(Resize::Deferred("no room".into()))),
                4 * GI
            ),
            None
        );
    }

    #[test]
    fn a_move_goes_from_asked_to_placed_or_given_up() {
        let now = chrono::Utc::now();
        let asked = memory_moves::Move {
            session_id: Uuid::nil(),
            size: (4 * GI) as i64,
            from_size: GI as i64,
            asked_at: now,
            moved_at: None,
            from_pod: None,
        };
        let pod = |uid: &str, memory: u64, node: Option<&str>| SessionPod {
            uid: Some(uid.to_owned()),
            node: node.map(str::to_owned),
            memory: PodMemory {
                desired: Some(memory),
                allocated: Some(memory),
                resize: None,
            },
            ..SessionPod::default()
        };
        assert_eq!(
            next(&asked, Some(&pod("old", GI, Some("a"))), now),
            Next::Move
        );
        assert_eq!(
            next(&asked, Some(&pod("old", 4 * GI, Some("a"))), now),
            Next::Moot
        );
        assert_eq!(next(&asked, None, now), Next::Moot);
        let begun = memory_moves::Move {
            moved_at: Some(now),
            from_pod: Some("old".into()),
            ..asked
        };
        // The old pod while the watch catches up with its delete; then the new one, made in the same second, waiting
        // for a node, then on one.
        assert_eq!(
            next(&begun, Some(&pod("old", GI, Some("a"))), now),
            Next::Wait
        );
        assert_eq!(next(&begun, None, now), Next::Wait);
        assert_eq!(
            next(&begun, Some(&pod("new", 4 * GI, None)), now),
            Next::Wait
        );
        assert_eq!(
            next(&begun, Some(&pod("new", 4 * GI, Some("b"))), now),
            Next::Placed
        );
        // Placed at the floor by something that didn't keep the move's size.
        assert_eq!(
            next(&begun, Some(&pod("new", GI, Some("b"))), now),
            Next::Short
        );
        let late = now + GIVE_UP_AFTER;
        assert_eq!(
            next(&begun, Some(&pod("new", 4 * GI, None)), late),
            Next::GiveUp
        );
        assert_eq!(next(&begun, None, late), Next::GiveUp);
        // The replica that began it ended before the old pod was deleted: it's moved again, at a quiet moment.
        let after = now + DELETE_SHOWS_WITHIN;
        assert_eq!(
            next(&begun, Some(&pod("old", GI, Some("a"))), after),
            Next::Move
        );
        assert_eq!(
            next(&begun, Some(&pod("old", 4 * GI, Some("a"))), after),
            Next::Moot
        );
    }
}
