//! Room in the cluster for session pods (#454). Every session pod has the same priority, so Kubernetes never preempts
//! one for another: a pod it can't place, or a growth its node can't fit now (ADR 39), waits until something makes room.
//! This says why a session's pod waits, keeps image rolls from taking room while one does, and parks quiet sessions to
//! make room when lack of it is why, counting the memory each frees.
//!
//! The same priority holds because the runtime gives every session pod one PriorityClass (the chart's
//! `session.priorityClassName`) or none. Per-session priorities would let Kubernetes preempt one session for another,
//! so room-making here would have to be rethought before adding them. A pod keeps the class it was placed with, so
//! while that setting changes, pods placed before and after differ until each is placed again (`docs/deploy.md`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sloppod_contracts::Unschedulable;
use uuid::Uuid;

use crate::pods::{Footprint, Resize};
use crate::{AppState, db, lifecycle};

/// How long a pod has to have been unschedulable before its session says why; a pod waits briefly while it's placed.
const SAY_AFTER: Duration = Duration::from_secs(20);
/// How long a pod has to have been unschedulable for lack of room before quiet sessions are parked to make it.
const MAKE_ROOM_AFTER: Duration = Duration::from_secs(90);
/// How long a session has to have been quiet to be parked to make room.
const QUIET_FOR: chrono::Duration = chrono::Duration::minutes(5);
/// How long a parked session's pod still going holds off more parks: longer than a pod takes to end in its termination
/// grace.
const RELEASING_HOLDS_FOR: chrono::Duration = chrono::Duration::minutes(5);

/// Why a session's pod can't be placed, in words.
pub fn reason(pending: &Unschedulable) -> String {
    if pending.short_of.is_empty() {
        pending.message.clone()
    } else {
        format!(
            "waiting for room (insufficient {})",
            pending.short_of.join(" and ")
        )
    }
}

/// Whether any session pod can't be placed for lack of room: then no pod is replaced for a new image, which would
/// take room the waiting one needs, or end up waiting itself.
pub fn short_of_room(pending: &[Unschedulable]) -> bool {
    pending.iter().any(|p| !p.short_of.is_empty())
}

/// A session that could be parked to make room: up, idle, and quiet since `active_at`.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: Uuid,
    /// A review session with nothing to review: kept for a later proposal, or waiting on its author.
    pub kept_reviewer: bool,
    pub active_at: DateTime<Utc>,
    /// Nothing open for the user (a question, a permission request) and no turn, queue or command of its agent.
    pub quiet: bool,
    /// The node its pod is on, and the memory parking it frees there.
    pub node: Option<String>,
    pub memory: u64,
}

/// Room a session's pod needs, in bytes of memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub session: Uuid,
    /// The node it's needed on: a growth there that's Deferred. None for a pod the scheduler can't place, which any
    /// node with room will do for.
    pub node: Option<String>,
    pub memory: u64,
}

/// What room the session pods need, from the cluster as the pod watch shows it: a pod that has waited
/// [`MAKE_ROOM_AFTER`] short of memory needs what it asks for anywhere, and a growth the node has Deferred needs what
/// it adds on that node. An Infeasible growth needs nothing: no node it's on can ever fit it. A pod waiting for another
/// reason (a taint, a volume, a quota) needs nothing either.
pub fn needs(pending: &[Unschedulable], pods: &[Footprint]) -> Vec<Need> {
    let mut needs: Vec<Need> = pending
        .iter()
        .filter(|p| !p.short_of.is_empty() && p.pending_for >= MAKE_ROOM_AFTER)
        .filter_map(|p| {
            let session: Uuid = p.session_id.parse().ok()?;
            // A pod short of something else (`cpu`), or whose size the watch doesn't show, makes one session park at a
            // time: memory doesn't say how much of it parking frees.
            let memory = if p.short_of.iter().any(|r| r == "memory") {
                pods.iter()
                    .find(|f| f.session == session && f.live && f.node.is_none())
                    .map_or(0, Footprint::holds)
                    .max(1)
            } else {
                1
            };
            Some(Need {
                session,
                node: None,
                memory,
            })
        })
        .collect();
    needs.extend(pods.iter().filter(|f| f.live).filter_map(|f| {
        let (desired, allocated) = (f.memory.desired?, f.memory.allocated?);
        let node = f.node.clone()?;
        (matches!(f.memory.resize, Some(Resize::Deferred(_))) && desired > allocated).then_some(
            Need {
                session: f.session,
                node: Some(node),
                memory: desired - allocated,
            },
        )
    }));
    needs
}

/// Which sessions to park to make room, in order: enough to free the memory `needs` adds up to, kept reviewers first,
/// then the longest quiet. A growth Deferred on a node counts only the sessions on that node, and what they free beyond
/// it counts for pods that can't be placed, which count any session left. Neither counts a session that needs room
/// itself. `releasing` has the nodes of parked sessions' pods still going: while one is on a node with a Deferred
/// growth, nothing more parks for that growth, and while any is, nothing more parks for pods that can't be placed. The
/// room a batch frees is on its way, and the next check counts again once it has come.
///
/// Memory freed on several nodes is counted together for a pod that can go anywhere, though it needs it on one: the
/// scheduler doesn't say how much each node is short of. A pod that still waits once they're gone makes more park.
pub fn to_park(
    needs: &[Need],
    candidates: &[Candidate],
    releasing: &[Option<String>],
    now: DateTime<Utc>,
) -> Vec<Uuid> {
    let mut parkable: Vec<&Candidate> = parkable(needs, candidates, now).collect();
    parkable.sort_by_key(|c| (!c.kept_reviewer, c.active_at));
    let mut parked = Vec::new();
    // Parks the first that fit, until they free `short`; says how much they free.
    let mut take = |on: Option<&str>, short: u64, parkable: &mut Vec<&Candidate>| {
        let mut freed = 0;
        parkable.retain(|c| {
            if freed >= short || on.is_some_and(|node| c.node.as_deref() != Some(node)) {
                return true;
            }
            freed += c.memory;
            parked.push(c.id);
            false
        });
        freed
    };
    let mut nodes: Vec<&str> = needs.iter().filter_map(|n| n.node.as_deref()).collect();
    nodes.sort_unstable();
    nodes.dedup();
    let mut spare = 0;
    for node in nodes {
        if releasing.iter().any(|r| r.as_deref() == Some(node)) {
            continue;
        }
        let need: u64 = needs
            .iter()
            .filter(|n| n.node.as_deref() == Some(node))
            .map(|n| n.memory)
            .sum();
        spare += take(Some(node), need, &mut parkable).saturating_sub(need);
    }
    if !releasing.is_empty() {
        return parked;
    }
    let anywhere: u64 = needs
        .iter()
        .filter(|n| n.node.is_none())
        .map(|n| n.memory)
        .sum();
    take(None, anywhere.saturating_sub(spare), &mut parkable);
    parked
}

/// The candidates parking could make room with: quiet for [`QUIET_FOR`], with a pod holding memory, and not needing
/// room themselves.
fn parkable<'a>(
    needs: &'a [Need],
    candidates: &'a [Candidate],
    now: DateTime<Utc>,
) -> impl Iterator<Item = &'a Candidate> {
    candidates
        .iter()
        .filter(move |c| c.quiet && now - c.active_at >= QUIET_FOR && c.memory > 0)
        .filter(move |c| !needs.iter().any(|n| n.session == c.id))
}

/// Why each session pod the cluster can't place waits, for the UIs of its session here. Every replica says so from its
/// own watch of the pods, so the UIs following a session at its owner see it whichever replica holds the room job.
pub async fn say_why(state: &AppState) {
    state
        .hub
        .set_unschedulable(reasons(&state.placement.unschedulable()))
        .await;
}

fn reasons(pending: &[Unschedulable]) -> HashMap<Uuid, String> {
    pending
        .iter()
        .filter(|p| p.pending_for >= SAY_AFTER)
        .filter_map(|p| Some((p.session_id.parse().ok()?, reason(p))))
        .collect()
}

/// The sessions whose waiting pod the room job has recorded an event for, so each wait is recorded once by whichever
/// replica holds the job.
#[derive(Clone, Default)]
pub struct Told(Arc<Mutex<HashSet<Uuid>>>);

impl Told {
    /// Those of `now` not told of before; forgets the ones that no longer wait.
    fn news(&self, now: &HashMap<Uuid, String>) -> Vec<Uuid> {
        let mut told = self.0.lock().expect("told lock");
        told.retain(|id| now.contains_key(id));
        now.keys().filter(|id| told.insert(**id)).copied().collect()
    }
}

/// Whether a session's stored live fields (ADR 38) say it's quiet: no question or permission request waits on the user,
/// nothing is queued, and its supervisor says no command runs. Its owner checks again as it parks it.
fn quiet(live: &db::LiveFields) -> bool {
    live.questions + live.permissions == 0 && live.queued == 0 && live.commands == Some(0)
}

/// Looks at the session pods the cluster can't place: records an event for each that starts waiting, and parks quiet
/// sessions when lack of room is why, or when a pod's node has Deferred its growth (ADR 39). Each park is a quiet one at the session's owner, so one that got busy meanwhile
/// is left; the next check looks again. It runs on the replica that holds its job (ADR 38), so the sessions to park
/// are counted once, from the live fields their owners stored. Says whether it got through, so a check that failed is
/// tried again soon.
pub async fn check(state: &AppState, lease: &sloppod_db::jobs::Lease, told: &Told) -> bool {
    let pending = state.placement.unschedulable();
    for id in told.news(&reasons(&pending)) {
        if let Some(pod) = pending.iter().find(|p| p.session_id == id.to_string()) {
            state
                .events
                .emit(id, crate::events::unschedulable(&pod.short_of, reason(pod)));
        }
    }
    let pods = state.pods.footprints();
    let needs = needs(&pending, &pods);
    if needs.is_empty() {
        return true;
    }
    let now = Utc::now();
    let (mut candidates, releasing) = match counted(state, &pods, now).await {
        Ok(counted) => counted,
        Err(e) => {
            tracing::warn!(error = %e, "listing sessions to make room with");
            return false;
        }
    };
    // A session the owner won't park (it got busy, or a background task of its agent's holds it) is left out and the
    // rest planned again, so the next in line parks in its place; those parked already stay in the plan, counted.
    let mut tried = HashSet::new();
    loop {
        let mut refused = None;
        for id in to_park(&needs, &candidates, &releasing, now) {
            if !tried.insert(id) {
                continue;
            }
            // Each park is made under the job's fence, so no other replica takes the job over until it's done and
            // counts the sessions after it; a replica that no longer holds the job parks nothing more of what it
            // counted.
            let mut fenced = match state.db.begin().await {
                Ok(tx) => tx,
                Err(e) => {
                    tracing::warn!(error = %e, "making room");
                    return false;
                }
            };
            match lease.fence(&mut fenced).await {
                Ok(true) => {}
                Ok(false) => return true,
                Err(e) => {
                    tracing::warn!(error = %e, "checking the room-making job's lease");
                    return false;
                }
            }
            let parked = match db::get_session(&state.db, id).await {
                Ok(Some(row)) => match lifecycle::park_quiet(state, &row, "make_room").await {
                    Ok(parked) => parked,
                    Err(e) => {
                        tracing::warn!(session = %id, error = %e, "parking a session to make room");
                        false
                    }
                },
                _ => false,
            };
            if let Err(e) = fenced.commit().await {
                tracing::warn!(error = %e, "making room");
            }
            if parked {
                tracing::info!(session = %id, "parked a quiet session to make room for another");
            } else {
                refused = Some(id);
                break;
            }
        }
        match refused {
            Some(id) => candidates.retain(|c| c.id != id),
            None => return true,
        }
    }
}

/// The sessions parking could make room with, each with its pod's node and memory, and the nodes of parks still under
/// way: their pods may take a while (up to their termination grace) to go.
async fn counted(
    state: &AppState,
    pods: &[Footprint],
    now: DateTime<Utc>,
) -> anyhow::Result<(Vec<Candidate>, Vec<Option<String>>)> {
    let live = |id: Uuid| pods.iter().find(|f| f.session == id && f.live);
    let candidates = db::room_candidates(&state.db, now - QUIET_FOR)
        .await?
        .into_iter()
        .map(|(row, kept_reviewer)| {
            let pod = live(row.id);
            Candidate {
                id: row.id,
                kept_reviewer,
                active_at: row.active_at,
                quiet: quiet(&row.live()),
                node: pod.and_then(|f| f.node.clone()),
                memory: pod.map_or(0, Footprint::holds),
            }
        })
        .collect();
    let parked: HashSet<Uuid> = db::parked_sessions(&state.db)
        .await?
        .iter()
        .map(|row| row.id)
        .collect();
    Ok((candidates, releasing(pods, &parked, now)))
}

/// The nodes of parked sessions' pods still going. One stuck going (its node lost) stops holding off parks
/// [`RELEASING_HOLDS_FOR`] after its deletion was asked for.
fn releasing(
    pods: &[Footprint],
    parked: &HashSet<Uuid>,
    now: DateTime<Utc>,
) -> Vec<Option<String>> {
    pods.iter()
        .filter(|f| parked.contains(&f.session))
        .filter(|f| {
            f.deleting_since
                .is_none_or(|since| now - since < RELEASING_HOLDS_FOR)
        })
        .map(|f| f.node.clone())
        .collect()
}

/// Whether making room for the session's pod has anything left to do: a park still under way, or a quiet session
/// parking could free memory with. A move whose pod waits for room is given up only once there's nothing (ADR 39).
pub async fn left_to_park(state: &AppState, session: Uuid) -> anyhow::Result<bool> {
    // Parking does nothing for a pod waiting for anything but room, nor for one not made yet.
    let pending = state.placement.unschedulable();
    let short_of_room = pending
        .iter()
        .any(|p| p.session_id == session.to_string() && !p.short_of.is_empty());
    if !short_of_room {
        return Ok(false);
    }
    let pods = state.pods.footprints();
    let now = Utc::now();
    let (candidates, releasing) = counted(state, &pods, now).await?;
    // The sessions the room check leaves out for needing room themselves, with this one, which may not have waited
    // long enough to count there yet.
    let mut needs = needs(&pending, &pods);
    needs.push(Need {
        session,
        node: None,
        memory: 1,
    });
    Ok(!releasing.is_empty() || parkable(&needs, &candidates, now).next().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pods::PodMemory;

    const GI: u64 = 1 << 30;

    fn pending(session: Uuid, message: &str, short_of: &[&str], secs: u64) -> Unschedulable {
        Unschedulable {
            session_id: session.to_string(),
            message: message.into(),
            short_of: short_of.iter().map(|s| s.to_string()).collect(),
            pending_for: Duration::from_secs(secs),
        }
    }

    fn short_of_memory(session: Uuid, secs: u64) -> Unschedulable {
        pending(
            session,
            "0/4 nodes are available: 4 Insufficient memory.",
            &["memory"],
            secs,
        )
    }

    fn candidate(
        minutes_quiet: i64,
        kept_reviewer: bool,
        quiet: bool,
        now: DateTime<Utc>,
    ) -> Candidate {
        Candidate {
            id: Uuid::new_v4(),
            kept_reviewer,
            active_at: now - chrono::Duration::minutes(minutes_quiet),
            quiet,
            node: Some("a".into()),
            memory: GI,
        }
    }

    fn on(node: &str, memory: u64, c: Candidate) -> Candidate {
        Candidate {
            node: Some(node.into()),
            memory,
            ..c
        }
    }

    fn anywhere(memory: u64) -> Need {
        Need {
            session: Uuid::new_v4(),
            node: None,
            memory,
        }
    }

    fn footprint(
        session: Uuid,
        node: Option<&str>,
        desired: u64,
        allocated: Option<u64>,
        resize: Option<Resize>,
    ) -> Footprint {
        Footprint {
            session,
            node: node.map(str::to_owned),
            memory: PodMemory {
                desired: Some(desired),
                allocated,
                resize,
            },
            live: true,
            deleting_since: None,
        }
    }

    #[test]
    fn a_pod_short_of_memory_makes_the_longest_quiet_session_park() {
        let now = Utc::now();
        let waiting = Uuid::new_v4();
        let need = needs(&[short_of_memory(waiting, 120)], &[]);
        let (recent, longest, busy) = (
            candidate(10, false, true, now),
            candidate(60, false, true, now),
            candidate(300, false, false, now),
        );
        let candidates = [recent.clone(), longest.clone(), busy];
        assert_eq!(to_park(&need, &candidates, &[], now), [longest.id]);

        // A kept reviewer goes first, however recently it was busy.
        let reviewer = candidate(6, true, true, now);
        let candidates = [recent.clone(), longest.clone(), reviewer.clone()];
        assert_eq!(to_park(&need, &candidates, &[], now), [reviewer.id]);

        // Not before it has waited a while, nor a session just active, nor the waiting session itself.
        assert!(needs(&[short_of_memory(waiting, 30)], &[]).is_empty());
        assert!(to_park(&need, &[candidate(2, false, true, now)], &[], now).is_empty());
        let mut itself = longest.clone();
        itself.id = waiting;
        assert!(to_park(&need, &[itself], &[], now).is_empty());
    }

    #[test]
    fn as_many_park_as_free_the_memory_a_waiting_pod_asks_for() {
        let now = Utc::now();
        let waiting = Uuid::new_v4();
        let need = needs(
            &[short_of_memory(waiting, 120)],
            &[footprint(waiting, None, 3 * GI, None, None)],
        );
        assert_eq!(
            need,
            [Need {
                session: waiting,
                node: None,
                memory: 3 * GI
            }]
        );
        let (first, second, third, fourth) = (
            on("a", GI, candidate(60, false, true, now)),
            on("b", GI, candidate(50, false, true, now)),
            on("a", 2 * GI, candidate(40, false, true, now)),
            on("b", 4 * GI, candidate(30, false, true, now)),
        );
        let candidates = [fourth.clone(), third.clone(), second.clone(), first.clone()];
        assert_eq!(
            to_park(&need, &candidates, &[], now),
            [first.id, second.id, third.id]
        );
        // A session whose pod holds no memory the watch shows frees none.
        let unknown = on("a", 0, candidate(90, false, true, now));
        assert_eq!(
            to_park(&need, &[unknown, fourth.clone()], &[], now),
            [fourth.id]
        );
        // Two waiting pods need what they ask for together.
        let both = [anywhere(GI), anywhere(GI)];
        assert_eq!(to_park(&both, &candidates, &[], now), [first.id, second.id]);
    }

    #[test]
    fn a_batch_still_releasing_its_room_holds_off_more_parks() {
        let now = Utc::now();
        let need = [anywhere(2 * GI)];
        let (first, second) = (
            candidate(60, false, true, now),
            candidate(30, false, true, now),
        );
        // The first check parks both.
        assert_eq!(
            to_park(&need, &[first.clone(), second.clone()], &[], now),
            [first.id, second.id]
        );
        let third = candidate(20, false, true, now);
        // Their pods are still terminating at the next checks, and the same pod still waits: nothing more parks, even
        // once one has gone.
        let releasing = [Some("a".to_owned()), Some("b".to_owned())];
        assert!(to_park(&need, std::slice::from_ref(&third), &releasing, now).is_empty());
        assert!(to_park(&need, std::slice::from_ref(&third), &releasing[..1], now).is_empty());
        // Both gone and the pod still waiting: one more.
        assert_eq!(
            to_park(&need, std::slice::from_ref(&third), &[], now),
            [third.id]
        );
    }

    #[test]
    fn a_parked_pod_stuck_going_stops_holding_off_parks_after_a_while() {
        let now = Utc::now();
        let going = |node: &str, since: Option<DateTime<Utc>>| Footprint {
            deleting_since: since,
            live: since.is_none(),
            ..footprint(Uuid::new_v4(), Some(node), GI, Some(GI), None)
        };
        let (asked, recent, stuck, at_cutoff) = (
            going("a", None),
            going("b", Some(now - chrono::Duration::minutes(1))),
            going("c", Some(now - chrono::Duration::minutes(30))),
            going("d", Some(now - RELEASING_HOLDS_FOR)),
        );
        let awake = going("e", None);
        let pods = [
            asked.clone(),
            recent.clone(),
            stuck.clone(),
            at_cutoff.clone(),
            awake,
        ];
        let parked = HashSet::from([
            asked.session,
            recent.session,
            stuck.session,
            at_cutoff.session,
        ]);
        assert_eq!(
            releasing(&pods, &parked, now),
            [Some("a".to_owned()), Some("b".to_owned())]
        );
    }

    #[test]
    fn a_session_that_refuses_its_park_makes_way_for_the_next_in_line() {
        let now = Utc::now();
        let growing = Need {
            session: Uuid::new_v4(),
            node: Some("a".into()),
            memory: 2 * GI,
        };
        let (refuses, parks, next) = (
            on("a", GI, candidate(60, false, true, now)),
            on("a", GI, candidate(50, false, true, now)),
            on("a", GI, candidate(40, false, true, now)),
        );
        let mut candidates = vec![refuses.clone(), parks.clone(), next.clone()];
        let need = std::slice::from_ref(&growing);
        assert_eq!(to_park(need, &candidates, &[], now), [refuses.id, parks.id]);
        // Planned again without the one that refused, the one parked already still counts, and the next joins it.
        candidates.retain(|c| c.id != refuses.id);
        assert_eq!(to_park(need, &candidates, &[], now), [parks.id, next.id]);
    }

    #[test]
    fn a_pod_short_of_cpu_alone_parks_one_at_a_time() {
        let now = Utc::now();
        let waiting = Uuid::new_v4();
        let cpu = pending(
            waiting,
            "0/4 nodes are available: 4 Insufficient cpu.",
            &["cpu"],
            120,
        );
        let need = needs(&[cpu], &[footprint(waiting, None, 8 * GI, None, None)]);
        let (first, second) = (
            candidate(60, false, true, now),
            candidate(30, false, true, now),
        );
        assert_eq!(
            to_park(&need, &[first.clone(), second], &[], now),
            [first.id]
        );
    }

    #[test]
    fn a_deferred_growth_parks_quiet_sessions_on_its_node_only() {
        let now = Utc::now();
        let growing = Uuid::new_v4();
        let pods = [
            footprint(
                growing,
                Some("a"),
                4 * GI,
                Some(2 * GI),
                Some(Resize::Deferred("Node didn't have enough capacity".into())),
            ),
            // A growth the kubelet is applying, and one no node fits, need nothing.
            footprint(
                Uuid::new_v4(),
                Some("b"),
                2 * GI,
                Some(GI),
                Some(Resize::InProgress),
            ),
            footprint(
                Uuid::new_v4(),
                Some("b"),
                9 * GI,
                Some(GI),
                Some(Resize::Infeasible("never".into())),
            ),
        ];
        let need = needs(&[], &pods);
        assert_eq!(
            need,
            [Need {
                session: growing,
                node: Some("a".into()),
                memory: 2 * GI
            }]
        );
        let (elsewhere, here, also_here, later) = (
            on("b", 4 * GI, candidate(90, false, true, now)),
            on("a", GI, candidate(60, false, true, now)),
            on("a", GI, candidate(40, false, true, now)),
            on("a", GI, candidate(20, false, true, now)),
        );
        let candidates = [
            elsewhere.clone(),
            here.clone(),
            also_here.clone(),
            later.clone(),
        ];
        assert_eq!(
            to_park(&need, &candidates, &[], now),
            [here.id, also_here.id]
        );
        // Nothing on its node to park: none elsewhere park for it.
        assert!(to_park(&need, std::slice::from_ref(&elsewhere), &[], now).is_empty());
        // A park releasing on its node holds off more there; one on another node doesn't.
        let releasing = |node: &str| [Some(node.to_owned())];
        assert!(to_park(&need, &candidates, &releasing("a"), now).is_empty());
        assert_eq!(
            to_park(&need, &candidates, &releasing("b"), now),
            [here.id, also_here.id]
        );
        // With a pod waiting to be placed as well, that one takes what's left anywhere, after the node's own, once
        // nothing is releasing.
        let both = [need[0].clone(), anywhere(GI)];
        assert_eq!(
            to_park(&both, &candidates, &releasing("b"), now),
            [here.id, also_here.id]
        );
        assert_eq!(
            to_park(&both, &candidates, &[], now),
            [here.id, also_here.id, elsewhere.id]
        );
        // What a park for the growth frees beyond it counts for the pod that can go anywhere, as it does once it's
        // releasing.
        let big = on("a", 3 * GI, candidate(70, false, true, now));
        let candidates = [elsewhere.clone(), big.clone(), here.clone()];
        assert_eq!(to_park(&both, &candidates, &[], now), [big.id]);
        let left = [elsewhere.clone(), here.clone()];
        assert!(to_park(&both, &left, &releasing("a"), now).is_empty());
    }

    #[test]
    fn a_pod_waiting_for_anything_but_room_parks_nothing() {
        let now = Utc::now();
        let volume = pending(
            Uuid::new_v4(),
            "0/4 nodes are available: 4 node(s) had volume node affinity conflict.",
            &[],
            600,
        );
        let need = needs(std::slice::from_ref(&volume), &[]);
        assert!(need.is_empty());
        assert!(to_park(&need, &[candidate(60, true, true, now)], &[], now).is_empty());
        assert!(!short_of_room(std::slice::from_ref(&volume)));
        assert_eq!(reason(&volume), volume.message);
    }

    #[test]
    fn rolls_wait_while_a_pod_is_short_of_room_and_its_session_says_so() {
        let memory = pending(
            Uuid::new_v4(),
            "0/4 nodes are available: 2 Insufficient cpu, 4 Insufficient memory.",
            &["cpu", "memory"],
            5,
        );
        assert!(short_of_room(std::slice::from_ref(&memory)));
        assert_eq!(
            reason(&memory),
            "waiting for room (insufficient cpu and memory)"
        );
        assert!(!short_of_room(&[]));
    }
}
