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

pub const REQUEST_MEMORY: &str = "request_memory";

/// How long `request_memory` waits for the kubelet to answer a resize.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);
/// How long a moved pod may wait for a node with room before the move is given up.
const GIVE_UP_AFTER: chrono::Duration = chrono::Duration::minutes(5);

pub fn tool() -> Value {
    json!({
        "name": REQUEST_MEMORY,
        "description": format!("Grow this session's pod's memory now, before heavy work you know is coming (e.g. `4Gi` before a clean release build): it also grows by itself as use climbs, but a fast build can outrun that. Answers with what came of it. If the pod's node can't fit it, the pod moves to a node with room at your first quiet moment, once nothing of yours runs in the background and your turn has ended, and you carry on there. {MOVE_COSTS} Also how you take up a move you're offered."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "size": {"type": "string", "description": "e.g. \"4Gi\"; at most the most a session can have, which a refusal names"},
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
    let deadline = tokio::time::Instant::now() + ANSWER_WITHIN;
    while never.is_none() {
        let now = state.pods.session_pod(id).map(|pod| pod.memory);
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
            " The kubelet keeps trying, and you're told if it goes through."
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
    /// Nothing yet: the session isn't quiet, or the moved pod is on its way.
    Wait,
    /// The pod has the memory, in place, or the session's pod ended otherwise: nothing to move.
    Moot,
    /// Replace the pod at the move's size, once the session is quiet.
    Move,
    /// The moved pod is on a node: write the floor back for the pod after it.
    Placed,
    /// The moved pod found no room: put the earlier size back.
    GiveUp,
}

fn next(
    wanted: &memory_moves::Move,
    pod: Option<&crate::pods::SessionPod>,
    now: chrono::DateTime<chrono::Utc>,
) -> Next {
    let size = wanted.size as u64;
    let Some(moved) = wanted.moved_at else {
        return match pod {
            Some(pod)
                if pod
                    .memory
                    .allocated
                    .is_some_and(|allocated| allocated >= size) =>
            {
                Next::Moot
            }
            Some(_) => Next::Move,
            // No pod to move: it ended, and the next one starts as any other does.
            None => Next::Moot,
        };
    };
    match pod {
        // The pod being replaced, still on its way out.
        Some(pod) if pod.made.is_some_and(|made| made < moved) => Next::Wait,
        Some(pod) if pod.node.is_some() => Next::Placed,
        _ if now - moved >= GIVE_UP_AFTER => Next::GiveUp,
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

async fn carry_on(state: &AppState, wanted: &memory_moves::Move) -> anyhow::Result<()> {
    let id = wanted.session_id;
    let (size, from) = (wanted.size as u64, wanted.from_size as u64);
    let session = db::get_session(&state.db, id).await?;
    let Some(session) = session.filter(|s| {
        s.deleted_at.is_none()
            && s.archived_at.is_none()
            && s.phase() != sloppod_protocol::api::Phase::Parked
    }) else {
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
            let sid = id.to_string();
            let moved = state
                .hub
                .move_pod(id, || async {
                    crate::lifecycle::place_at(state, &session, "memory", Some(size)).await?;
                    state.placement.replace_pod(&sid).await?;
                    Ok(())
                })
                .await?;
            if moved {
                memory_moves::moved(&state.db, id).await?;
                tracing::info!(session = %id, from, to = size, "moved a quiet session's pod for memory");
                state
                    .events
                    .emit(id, crate::events::restarted("pod", "memory"));
            }
        }
        Next::Placed => {
            // Only the template: the running pod keeps its size, since the Sandbox's controller doesn't touch a
            // running pod's resources.
            crate::lifecycle::place(state, &session, "memory").await?;
            memory_moves::forget(&state.db, id).await?;
            state.events.emit(
                id,
                crate::events::memory_resized("move", "done", from, size),
            );
            state
                .hub
                .notify_info(
                    id,
                    format!(
                        "sloppod: this session's pod moved to a node with room and has {} of memory. Commands you \
                         ran before the move have ended.",
                        gib(size)
                    ),
                )
                .await;
        }
        Next::GiveUp => {
            crate::lifecycle::place_at(state, &session, "memory", Some(from)).await?;
            state.placement.replace_pod(&id.to_string()).await?;
            memory_moves::forget(&state.db, id).await?;
            tracing::info!(session = %id, from, to = size, "gave up moving a session's pod: no node had room");
            state.events.emit(
                id,
                crate::events::memory_resized("move", "given_up", from, size),
            );
            state
                .hub
                .notify_info(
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
    use uuid::Uuid;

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
        };
        let pod = |allocated: u64, made, node: Option<&str>| SessionPod {
            made: Some(made),
            node: node.map(str::to_owned),
            memory: PodMemory {
                desired: Some(allocated),
                allocated: Some(allocated),
                resize: None,
            },
            ..SessionPod::default()
        };
        let old = now - chrono::Duration::hours(1);
        assert_eq!(
            next(&asked, Some(&pod(GI, old, Some("a"))), now),
            Next::Move
        );
        assert_eq!(
            next(&asked, Some(&pod(4 * GI, old, Some("a"))), now),
            Next::Moot
        );
        assert_eq!(next(&asked, None, now), Next::Moot);
        let moved = memory_moves::Move {
            moved_at: Some(now),
            ..asked
        };
        // The old pod on its way out, then the new one waiting for a node, then on one.
        assert_eq!(
            next(&moved, Some(&pod(GI, old, Some("a"))), now),
            Next::Wait
        );
        let later = now + chrono::Duration::seconds(5);
        assert_eq!(
            next(&moved, Some(&pod(4 * GI, later, None)), later),
            Next::Wait
        );
        assert_eq!(next(&moved, None, later), Next::Wait);
        assert_eq!(
            next(&moved, Some(&pod(4 * GI, later, Some("b"))), later),
            Next::Placed
        );
        let late = now + GIVE_UP_AFTER;
        assert_eq!(
            next(&moved, Some(&pod(4 * GI, later, None)), late),
            Next::GiveUp
        );
    }
}
