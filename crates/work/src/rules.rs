//! The work graph's rules (ADR 30): which edges may be added, what state an item's links and children put it in,
//! which moves by hand are allowed, and what's ready. Pure, over a snapshot of one graph, so every caller (the owner's
//! API, and later agents' tools and the watchers that move links) applies the same ones.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Open,
    Active,
    Done,
    Dropped,
}

impl State {
    /// Done or dropped: what releases the items it blocks, and lets its parent finish.
    pub fn settled(self) -> bool {
        matches!(self, State::Done | State::Dropped)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            State::Open => "open",
            State::Active => "active",
            State::Done => "done",
            State::Dropped => "dropped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "open" => State::Open,
            "active" => State::Active,
            "done" => State::Done,
            "dropped" => State::Dropped,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    Issue,
    PullRequest,
    Session,
    Proposal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Finishing it finishes the item.
    Completes,
    Related,
}

/// Where what a link points at stands: `open` while it's under way (a pull request or issue open, a session working,
/// a proposal waiting), `finished` once it's done what it's for (merged, closed as completed, reported done, carried
/// out), `abandoned` if it ended without that (closed unmerged or as not planned, rejected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkStatus {
    Open,
    Finished,
    Abandoned,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub id: Uuid,
    pub parent: Option<Uuid>,
    pub state: State,
    pub rank: f64,
    /// Whether the rules set its state, rather than someone by hand.
    pub automatic: bool,
    /// When it was done or dropped, which a delayed edge counts from.
    pub settled_at: Option<DateTime<Utc>>,
    /// The date it waits for, if it's blocked until one.
    pub until: Option<DateTime<Utc>>,
    /// Its state, or one of its links, is one this release doesn't know: a newer release wrote it before a rollback.
    /// Its state is read as open then, and the rules leave it as it is ([`Graph::known`]).
    pub unknown: bool,
}

#[derive(Debug, Clone)]
pub struct Link {
    pub item: Uuid,
    pub kind: LinkKind,
    pub role: Role,
    pub status: LinkStatus,
}

/// One graph's items, `blocks` edges (blocker, blocked) and links, as of `now`, which time blockers are judged by.
#[derive(Debug, Clone)]
pub struct Graph {
    pub items: HashMap<Uuid, Item>,
    pub blocks: Vec<(Uuid, Uuid)>,
    /// How long after its blocker is done a delayed edge keeps holding the blocked item.
    pub delays: HashMap<(Uuid, Uuid), Duration>,
    pub links: Vec<Link>,
    pub now: DateTime<Utc>,
}

impl Graph {
    pub fn new(items: Vec<Item>, blocks: Vec<(Uuid, Uuid)>, links: Vec<Link>) -> Self {
        Graph {
            items: items.into_iter().map(|item| (item.id, item)).collect(),
            blocks,
            delays: HashMap::new(),
            links,
            now: Utc::now(),
        }
    }

    pub fn children(&self, id: Uuid) -> impl Iterator<Item = &Item> {
        self.items
            .values()
            .filter(move |item| item.parent == Some(id))
    }

    /// The item's parent, its parent's parent, and so on.
    pub fn ancestors(&self, id: Uuid) -> Vec<Uuid> {
        let mut chain = Vec::new();
        let mut at = self.items.get(&id).and_then(|item| item.parent);
        while let Some(parent) = at {
            if chain.contains(&parent) {
                break;
            }
            chain.push(parent);
            at = self.items.get(&parent).and_then(|item| item.parent);
        }
        chain
    }

    /// What has to finish before an item can start or finish: what blocks it or any item it's part of (blockers are
    /// inherited), and its children.
    fn waits_on(&self, id: Uuid) -> Vec<Uuid> {
        let waiting: Vec<Uuid> = std::iter::once(id).chain(self.ancestors(id)).collect();
        self.blocks
            .iter()
            .filter(|(_, blocked)| waiting.contains(blocked))
            .map(|(blocker, _)| *blocker)
            .chain(self.children(id).map(|child| child.id))
            .collect()
    }

    /// Whether some item ends up waiting on itself, so it and what waits on it could never start or finish.
    fn deadlocked(&self) -> bool {
        // Depth-first, colouring each item: on the stack (`false`) or finished (`true`).
        let mut colour: HashMap<Uuid, bool> = HashMap::new();
        for &start in self.items.keys() {
            if colour.contains_key(&start) {
                continue;
            }
            let mut stack = vec![(start, self.waits_on(start))];
            colour.insert(start, false);
            while let Some((at, pending)) = stack.last_mut() {
                let (at, next) = (*at, pending.pop());
                match next {
                    Some(next) => match colour.get(&next) {
                        Some(false) => return true,
                        Some(true) => {}
                        None => {
                            colour.insert(next, false);
                            let waits = self.waits_on(next);
                            stack.push((next, waits));
                        }
                    },
                    None => {
                        colour.insert(at, true);
                        stack.pop();
                    }
                }
            }
        }
        false
    }

    /// Why `blocker` can't be made to block `blocked`, if it can't: something would end up waiting on itself,
    /// counting what blocks an item as blocking its parts too.
    pub fn refuse_block(&self, blocker: Uuid, blocked: Uuid) -> Option<String> {
        if blocker == blocked {
            return Some("an item can't block itself".into());
        }
        let mut after = self.clone();
        after.blocks.push((blocker, blocked));
        after.deadlocked().then(|| {
            "that would close a cycle: the blocker already waits on the item it would block, or on what blocks it"
                .into()
        })
    }

    /// Why `item` can't be made part of `parent`, if it can't: it would be part of itself, or something would end up
    /// waiting on itself.
    pub fn refuse_parent(&self, item: Uuid, parent: Uuid) -> Option<String> {
        if item == parent || self.ancestors(parent).contains(&item) {
            return Some("an item can't be part of itself or of one of its parts".into());
        }
        let mut after = self.clone();
        if let Some(moved) = after.items.get_mut(&item) {
            moved.parent = Some(parent);
        }
        after.deadlocked().then(|| {
            "that would close a cycle: the item already waits on the one it would be part of, or on what blocks it"
                .into()
        })
    }

    fn children_settled(&self, id: Uuid) -> bool {
        self.children(id).all(|child| child.state.settled())
    }

    fn has_children(&self, id: Uuid) -> bool {
        self.children(id).next().is_some()
    }

    /// Whether this release knows what the rules settle the item by: its state, its links and its parts' states. One it
    /// doesn't, a newer release wrote, and settling it could undo what that release set.
    pub fn known(&self, id: Uuid) -> bool {
        self.items.get(&id).is_some_and(|item| !item.unknown)
            && self.children(id).all(|child| !child.unknown)
    }

    /// The item's completing links that still count: a completing link that was abandoned doesn't finish the item.
    fn completing(&self, id: Uuid) -> impl Iterator<Item = &Link> {
        self.links.iter().filter(move |link| {
            link.item == id && link.role == Role::Completes && link.status != LinkStatus::Abandoned
        })
    }

    /// Whether what's linked finishes the item: every child is done or dropped, and every completing link is
    /// finished; an item without completing links finishes by its children, if it has any.
    fn finished(&self, id: Uuid) -> bool {
        if !self.children_settled(id) {
            return false;
        }
        let mut completing = self.completing(id).peekable();
        if completing.peek().is_none() {
            return self.has_children(id);
        }
        completing.all(|link| link.status == LinkStatus::Finished)
    }

    /// Whether all that's left of the item is closing issues: it has parts, all done or dropped, nothing works on it,
    /// and its unfinished completing links are all issues. Its parts' pull requests rightly didn't close the issue
    /// each was a step of, so whoever finished the last one is told to.
    pub fn waits_only_on_issues(&self, id: Uuid) -> bool {
        let unsettled = self
            .items
            .get(&id)
            .is_some_and(|item| !item.state.settled());
        let mut unfinished = self
            .completing(id)
            .filter(|link| link.status != LinkStatus::Finished)
            .peekable();
        unsettled
            && self.has_children(id)
            && self.children_settled(id)
            && !self.worked_on(id)
            && unfinished.peek().is_some()
            && unfinished.all(|link| link.kind == LinkKind::Issue)
    }

    /// Whether something linked is working on the item: a session, or a completing pull request or proposal that's
    /// open.
    fn worked_on(&self, id: Uuid) -> bool {
        self.links.iter().any(|link| {
            link.item == id
                && link.status == LinkStatus::Open
                && (link.kind == LinkKind::Session
                    || (link.role == Role::Completes
                        && matches!(link.kind, LinkKind::PullRequest | LinkKind::Proposal)))
        })
    }

    /// The state an item's links and children put it in. A dropped item stays dropped; one they finish is done; one
    /// something works on is active. One the rules made done or active, and that no longer is, goes back to open,
    /// as does one done by hand that gains an unfinished part or a completing link. Otherwise it keeps the state it was
    /// given by hand.
    pub fn settle(&self, id: Uuid) -> State {
        let Some(item) = self.items.get(&id) else {
            return State::Open;
        };
        if !self.known(id) {
            return item.state;
        }
        if item.state == State::Dropped {
            return State::Dropped;
        }
        if self.finished(id) {
            return State::Done;
        }
        if self.worked_on(id) {
            return State::Active;
        }
        let follows_links = self.completing(id).next().is_some() || self.has_children(id);
        match item.state {
            State::Done | State::Active if item.automatic => State::Open,
            State::Done if follows_links => State::Open,
            state => state,
        }
    }

    /// Moves `from` and the items it's part of to the states [`Graph::settle`] gives them, in this snapshot only.
    pub fn resettle(&mut self, from: Uuid) {
        for id in std::iter::once(from).chain(self.ancestors(from)) {
            let now = self.settle(id);
            if let Some(item) = self.items.get_mut(&id)
                && item.state != now
            {
                (item.state, item.automatic) = (now, true);
            }
        }
    }

    /// Whether the item's state is the rules' doing: what's linked to it finishes it, or works on it.
    pub fn derived(&self, id: Uuid) -> bool {
        self.items
            .get(&id)
            .is_some_and(|item| item.state != State::Dropped)
            && self.known(id)
            && (self.finished(id) || self.worked_on(id))
    }

    /// Why an item can't be moved to `to` by hand, if it can't.
    pub fn refuse_move(&self, id: Uuid, to: State) -> Option<String> {
        let item = self.items.get(&id)?;
        if item.state == to || to == State::Dropped || item.state == State::Dropped {
            return None;
        }
        let unfinished = self
            .children(id)
            .filter(|child| !child.state.settled())
            .count();
        match to {
            State::Done if unfinished > 0 => Some(format!(
                "{unfinished} of its parts aren't done or dropped yet"
            )),
            State::Done if self.completing(id).next().is_some() => Some(
                "it's done when its completing links are finished; change those, or the link's role".into(),
            ),
            State::Open | State::Active if self.finished(id) => Some(
                "what's linked to it is finished, so it's done; reopen a link or add a part instead".into(),
            ),
            State::Open if self.worked_on(id) => {
                Some("a session or an open pull request is working on it".into())
            }
            _ => None,
        }
    }

    /// Whether something unfinished blocks the item, or one of the items it's part of, or a time blocker still holds
    /// it.
    fn blocked(&self, id: Uuid) -> bool {
        self.waits_until(id).is_some() || self.blocked_by_work(id)
    }

    /// Whether something unfinished blocks the item, or one of the items it's part of.
    fn blocked_by_work(&self, id: Uuid) -> bool {
        std::iter::once(id).chain(self.ancestors(id)).any(|at| {
            self.blocks.iter().any(|(blocker, blocked)| {
                *blocked == at && self.items.get(blocker).is_some_and(|b| !b.state.settled())
            })
        })
    }

    /// When the item's time blockers let it go, if they hold it now and nothing else does: no unfinished blocker
    /// (its own or inherited) and no unfinished part. Only then does the clock alone make it ready.
    pub fn waits_only_until(&self, id: Uuid) -> Option<DateTime<Utc>> {
        self.waits_until(id)
            .filter(|_| self.children_settled(id) && !self.blocked_by_work(id))
    }

    /// When the item's own time blockers let it go: its date, and the time each delayed blocker that's done was done
    /// plus the delay, whichever is latest. A delay counts only once its blocker is done: before that the blocker is
    /// work, not time, and a dropped one releases at once, since nothing landed to wait after.
    pub fn time_blocked_until(&self, id: Uuid) -> Option<DateTime<Utc>> {
        let delayed = self
            .delays
            .iter()
            .filter_map(|((blocker, blocked), delay)| {
                let blocker = self.items.get(blocker).filter(|_| *blocked == id)?;
                (blocker.state == State::Done)
                    .then_some(blocker.settled_at)
                    .flatten()
                    .map(|done| done + *delay)
            });
        self.items
            .get(&id)
            .and_then(|item| item.until)
            .into_iter()
            .chain(delayed)
            .max()
    }

    /// When the time blockers still holding the item (its own, or those of an item it's part of) let it go, if any
    /// hold it now. What waits only for time is a leaf nothing can start: no work moves it.
    pub fn waits_until(&self, id: Uuid) -> Option<DateTime<Utc>> {
        std::iter::once(id)
            .chain(self.ancestors(id))
            .filter_map(|at| self.time_blocked_until(at))
            .max()
            .filter(|until| *until > self.now)
    }

    /// The ranks from the item's outermost ancestor down to it, which order items across the graph.
    fn rank_path(&self, id: Uuid) -> Vec<f64> {
        let mut path: Vec<f64> = self
            .ancestors(id)
            .iter()
            .rev()
            .filter_map(|a| self.items.get(a).map(|item| item.rank))
            .collect();
        path.extend(self.items.get(&id).map(|item| item.rank));
        path
    }

    /// What's ready to start, in order: open items that nothing unfinished blocks (nor any item they're part of),
    /// whose parts are all done or dropped, and that no done or dropped item contains. Ranks order siblings, and
    /// across the graph an item comes where its ancestors do.
    pub fn frontier(&self) -> Vec<Uuid> {
        let ready = self
            .items
            .values()
            .filter(|item| item.state == State::Open)
            .filter(|item| self.children_settled(item.id))
            .filter(|item| {
                self.ancestors(item.id)
                    .iter()
                    .all(|a| self.items.get(a).is_some_and(|a| !a.state.settled()))
            })
            .filter(|item| !self.blocked(item.id))
            .map(|item| item.id);
        self.by_rank(ready)
    }

    /// What has to be done before `target` is: the target itself, and over and over what each of those waits on (what
    /// blocks it or an item it's part of, and its parts), settled or not, in the frontier's order. What an autopilot
    /// run aimed at `target` may start (ADR 32).
    pub fn needs(&self, target: Uuid) -> Vec<Uuid> {
        if !self.items.contains_key(&target) {
            return Vec::new();
        }
        let mut seen = HashSet::from([target]);
        let mut pending = vec![target];
        while let Some(at) = pending.pop() {
            for next in self.waits_on(at) {
                if seen.insert(next) {
                    pending.push(next);
                }
            }
        }
        self.by_rank(seen)
    }

    /// `ids`, in the order they can be finished: each after what it waits on among them (what blocks it or an item it's
    /// part of, and its parts), and otherwise in the order given.
    pub fn prerequisites_first(&self, ids: &[Uuid]) -> Vec<Uuid> {
        let mut left: Vec<Uuid> = ids.to_vec();
        let mut ordered = Vec::with_capacity(left.len());
        while !left.is_empty() {
            let waiting = |id: &Uuid| self.waits_on(*id).iter().any(|w| left.contains(w));
            // The graph has no cycles (`deadlocked`), so one is always free; the first stands in should that change.
            let at = left.iter().position(|id| !waiting(id)).unwrap_or(0);
            ordered.push(left.remove(at));
        }
        ordered
    }

    /// Items in the frontier's order: siblings by rank, and across the graph an item where its ancestors are.
    fn by_rank(&self, ids: impl IntoIterator<Item = Uuid>) -> Vec<Uuid> {
        let mut ranked: Vec<(Vec<f64>, Uuid)> =
            ids.into_iter().map(|id| (self.rank_path(id), id)).collect();
        ranked.sort_by(|(a, x), (b, y)| {
            a.partial_cmp(b)
                .unwrap_or(Ordering::Equal)
                .then_with(|| x.cmp(y))
        });
        ranked.into_iter().map(|(_, id)| id).collect()
    }
}

/// A rank between two neighbours, either of which may be missing (the start or end of the siblings), or `None` when
/// there's no room left between them and the siblings need spreading out.
pub fn rank_between(before: Option<f64>, after: Option<f64>) -> Option<f64> {
    let rank = match (before, after) {
        (None, None) => 1.0,
        (Some(b), None) => b.floor() + 1.0,
        (None, Some(a)) => a.ceil() - 1.0,
        (Some(b), Some(a)) => b + (a - b) / 2.0,
    };
    let fits = before.is_none_or(|b| rank > b) && after.is_none_or(|a| rank < a);
    fits.then_some(rank)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn item(n: u128, parent: Option<u128>, state: State, rank: f64) -> Item {
        Item {
            id: id(n),
            parent: parent.map(id),
            state,
            rank,
            automatic: false,
            settled_at: None,
            until: None,
            unknown: false,
        }
    }

    fn link(n: u128, kind: LinkKind, role: Role, status: LinkStatus) -> Link {
        Link {
            item: id(n),
            kind,
            role,
            status,
        }
    }

    use LinkKind::*;
    use LinkStatus::{Abandoned, Finished};
    use Role::*;
    use State::*;

    #[test]
    fn edges_never_close_a_cycle() {
        // 1 blocks 2, 2 blocks 3; 4 is part of 5.
        let graph = Graph::new(
            vec![
                item(1, None, Open, 1.0),
                item(2, None, Open, 2.0),
                item(3, None, Open, 3.0),
                item(4, Some(5), Open, 1.0),
                item(5, None, Open, 4.0),
            ],
            vec![(id(1), id(2)), (id(2), id(3))],
            vec![],
        );
        assert!(graph.refuse_block(id(3), id(1)).is_some());
        assert!(graph.refuse_block(id(1), id(1)).is_some());
        assert!(graph.refuse_block(id(1), id(3)).is_none());
        // A parent blocking its own part would never finish, nor would a part blocking its parent, since a part
        // waits on what blocks its parent.
        assert!(graph.refuse_block(id(5), id(4)).is_some());
        assert!(graph.refuse_block(id(4), id(5)).is_some());
        // 1 blocks 5, so 4 waits on 1 too: 4 can't block 1, nor can anything 4 blocks.
        let mut inherited = graph.clone();
        inherited.blocks.push((id(1), id(5)));
        assert!(inherited.refuse_block(id(4), id(1)).is_some());
        inherited.blocks.push((id(4), id(3)));
        assert!(inherited.refuse_block(id(3), id(1)).is_some());
        assert!(inherited.refuse_block(id(3), id(4)).is_some());
        // Making 1 part of 5 means it waits on itself, through 5's blocker.
        assert!(inherited.refuse_parent(id(1), id(5)).is_some());
        assert!(inherited.refuse_parent(id(2), id(5)).is_none());
        // Making 5 part of 4, its own part; 3 part of 1, which 3 waits on; or 1 part of 3, when 1 would then wait on
        // 3's blocker 2, which waits on 1.
        assert!(graph.refuse_parent(id(5), id(4)).is_some());
        assert!(graph.refuse_parent(id(3), id(1)).is_some());
        assert!(graph.refuse_parent(id(1), id(3)).is_some());
        assert!(graph.refuse_parent(id(3), id(5)).is_none());
        assert!(graph.refuse_parent(id(5), id(5)).is_some());
    }

    #[test]
    fn links_and_parts_finish_an_item() {
        let pr = |status| link(1, PullRequest, Completes, status);
        let graph = |links, children: Vec<Item>| {
            let mut items = vec![item(1, None, Open, 1.0)];
            items.extend(children);
            Graph::new(items, vec![], links)
        };
        // A completing pull request: active while open, done once merged; closed unmerged, it stops counting.
        assert_eq!(
            graph(vec![pr(LinkStatus::Open)], vec![]).settle(id(1)),
            Active
        );
        assert_eq!(graph(vec![pr(Finished)], vec![]).settle(id(1)), Done);
        assert_eq!(graph(vec![pr(Abandoned)], vec![]).settle(id(1)), Open);
        // Every completing link has to finish.
        let issue = link(1, Issue, Completes, LinkStatus::Open);
        assert_eq!(graph(vec![pr(Finished), issue], vec![]).settle(id(1)), Open);
        // A related link finishes nothing; a related session still makes it active.
        let related = link(1, PullRequest, Related, Finished);
        assert_eq!(graph(vec![related], vec![]).settle(id(1)), Open);
        let session = link(1, Session, Related, LinkStatus::Open);
        assert_eq!(graph(vec![session], vec![]).settle(id(1)), Active);
        // Parts: done once each is done or dropped, and with them its own completing links.
        let parts = |a, b| vec![item(2, Some(1), a, 1.0), item(3, Some(1), b, 2.0)];
        assert_eq!(graph(vec![], parts(Done, Open)).settle(id(1)), Open);
        assert_eq!(graph(vec![], parts(Done, Dropped)).settle(id(1)), Done);
        assert_eq!(
            graph(vec![pr(LinkStatus::Open)], parts(Done, Done)).settle(id(1)),
            Active
        );
        assert_eq!(
            graph(vec![pr(Finished)], parts(Done, Done)).settle(id(1)),
            Done
        );
        // A done parent that gains an unfinished part opens again.
        let mut reopened = graph(vec![], parts(Done, Open));
        reopened.items.get_mut(&id(1)).unwrap().state = Done;
        assert_eq!(reopened.settle(id(1)), Open);
        // One with nothing linked stays as it was set by hand; a dropped one stays dropped.
        let mut by_hand = graph(vec![], vec![]);
        by_hand.items.get_mut(&id(1)).unwrap().state = Done;
        assert_eq!(by_hand.settle(id(1)), Done);
        by_hand.items.get_mut(&id(1)).unwrap().state = Dropped;
        by_hand.links.push(pr(Finished));
        assert_eq!(by_hand.settle(id(1)), Dropped);
        // One the rules made done or active goes back to open once nothing makes it so: its completing link removed
        // or abandoned, or its last part moved away.
        let mut was_finished = graph(vec![], vec![]);
        let item = was_finished.items.get_mut(&id(1)).unwrap();
        (item.state, item.automatic) = (Done, true);
        assert_eq!(was_finished.settle(id(1)), Open);
        was_finished.links.push(pr(Abandoned));
        assert_eq!(was_finished.settle(id(1)), Open);
        was_finished.items.get_mut(&id(1)).unwrap().state = Active;
        assert_eq!(was_finished.settle(id(1)), Open);
    }

    #[test]
    fn the_rules_leave_alone_an_item_a_newer_release_wrote() {
        let pr = link(1, PullRequest, Completes, Finished);
        // Its own state or a link unknown: read as open, but not settled from there.
        let mut own = Graph::new(vec![item(1, None, Open, 1.0)], vec![], vec![pr.clone()]);
        own.items.get_mut(&id(1)).unwrap().unknown = true;
        assert_eq!(own.settle(id(1)), Open);
        assert!(!own.derived(id(1)));
        own.resettle(id(1));
        assert_eq!(own.items[&id(1)].state, Open);
        // A part's state unknown: the parent, done by hand, isn't opened again by it.
        let mut parent = item(1, None, Done, 1.0);
        parent.automatic = true;
        let mut part = item(2, Some(1), Open, 1.0);
        part.unknown = true;
        let graph = Graph::new(vec![parent, part], vec![], vec![]);
        assert_eq!(graph.settle(id(1)), Done);
        // Known, the same graph opens it.
        let mut known = graph.clone();
        known.items.get_mut(&id(2)).unwrap().unknown = false;
        assert_eq!(known.settle(id(1)), Open);
    }

    #[test]
    fn an_item_whose_parts_are_done_can_wait_only_on_its_issue() {
        let issue = |status| link(1, Issue, Completes, status);
        let graph = |links, b| {
            Graph::new(
                vec![
                    item(1, None, Open, 1.0),
                    item(2, Some(1), Done, 1.0),
                    item(3, Some(1), b, 2.0),
                ],
                vec![],
                links,
            )
        };
        assert!(graph(vec![issue(LinkStatus::Open)], Dropped).waits_only_on_issues(id(1)));
        // A part still open, the issue closed, or something else left to finish or working on it: not yet, or not
        // only.
        assert!(!graph(vec![issue(LinkStatus::Open)], Open).waits_only_on_issues(id(1)));
        assert!(!graph(vec![issue(Finished)], Done).waits_only_on_issues(id(1)));
        let pr = link(1, PullRequest, Completes, LinkStatus::Open);
        assert!(!graph(vec![issue(LinkStatus::Open), pr], Done).waits_only_on_issues(id(1)));
        let session = link(1, Session, Related, LinkStatus::Open);
        assert!(!graph(vec![issue(LinkStatus::Open), session], Done).waits_only_on_issues(id(1)));
        // Nor is an item without parts: its own work closes its issue.
        let alone = Graph::new(
            vec![item(1, None, Open, 1.0)],
            vec![],
            vec![issue(LinkStatus::Open)],
        );
        assert!(!alone.waits_only_on_issues(id(1)));
    }

    #[test]
    fn moves_by_hand_keep_to_the_rules() {
        let graph = Graph::new(
            vec![
                item(1, None, Open, 1.0),
                item(2, Some(1), Open, 1.0),
                item(3, None, Open, 2.0),
                item(4, None, Done, 3.0),
                item(5, Some(4), Done, 1.0),
                item(6, None, Active, 4.0),
            ],
            vec![],
            vec![
                link(3, PullRequest, Completes, LinkStatus::Open),
                link(6, Session, Related, LinkStatus::Open),
            ],
        );
        // Not done while a part is unfinished, or while completing links decide it.
        assert!(graph.refuse_move(id(1), Done).is_some());
        assert!(graph.refuse_move(id(3), Done).is_some());
        assert!(graph.refuse_move(id(2), Done).is_none());
        // Not reopened while what's linked finishes it.
        assert!(graph.refuse_move(id(4), Open).is_some());
        // Not back to open while something works on it; active is fine.
        assert!(graph.refuse_move(id(6), Open).is_some());
        assert!(graph.refuse_move(id(1), Active).is_none());
        // Dropping, and taking back a drop, are always allowed.
        assert!(graph.refuse_move(id(1), Dropped).is_none());
    }

    #[test]
    fn the_frontier_is_what_nothing_unfinished_blocks_by_rank() {
        // 1 blocks 2. 3 contains 4 and 5, ranked 5 first; 6 blocks 3, so its parts wait too until it's dropped.
        let mut graph = Graph::new(
            vec![
                item(1, None, Open, 2.0),
                item(2, None, Open, 1.0),
                item(3, None, Open, 3.0),
                item(4, Some(3), Open, 2.0),
                item(5, Some(3), Open, 1.0),
                item(6, None, Active, 4.0),
                item(7, None, Done, 0.5),
                item(8, Some(7), Open, 1.0),
            ],
            vec![(id(1), id(2)), (id(6), id(3))],
            vec![],
        );
        // 2 is blocked; 3's parts wait on 6; 3 has unfinished parts; 6 is under way; 8 is in a done item.
        assert_eq!(graph.frontier(), [id(1)]);
        graph.items.get_mut(&id(6)).unwrap().state = Dropped;
        assert_eq!(graph.frontier(), [id(1), id(5), id(4)]);
        graph.items.get_mut(&id(1)).unwrap().state = Done;
        // 2 ranks first among the top level.
        assert_eq!(graph.frontier(), [id(2), id(5), id(4)]);
    }

    #[test]
    fn a_time_blocker_holds_an_item_until_its_time() {
        // 1 blocks 2 with a week's delay; 3 waits for a date, and holds its part 4 with it.
        let now = Utc::now();
        let week = Duration::days(7);
        let mut graph = Graph::new(
            vec![
                item(1, None, Open, 1.0),
                item(2, None, Open, 2.0),
                item(3, None, Open, 3.0),
                item(4, Some(3), Open, 1.0),
            ],
            vec![(id(1), id(2))],
            vec![],
        );
        graph.now = now;
        graph.delays.insert((id(1), id(2)), week);
        graph.items.get_mut(&id(3)).unwrap().until = Some(now + Duration::days(2));
        // Before its blocker is done, the delay is no wait of its own: the blocker is work.
        assert_eq!(graph.frontier(), [id(1)]);
        assert_eq!(graph.waits_until(id(2)), None);
        assert_eq!(graph.waits_until(id(4)), Some(now + Duration::days(2)));
        // Done a day ago, 1 holds 2 for six days more.
        let blocker = graph.items.get_mut(&id(1)).unwrap();
        (blocker.state, blocker.settled_at) = (Done, Some(now - Duration::days(1)));
        assert_eq!(graph.waits_until(id(2)), Some(now + Duration::days(6)));
        assert!(graph.frontier().is_empty());
        // Once the times pass, both are ready.
        graph.now = now + Duration::days(6) + Duration::seconds(1);
        assert_eq!(graph.frontier(), [id(2), id(4)]);
        assert_eq!(graph.waits_until(id(2)), None);
        // A dropped blocker releases at once: nothing landed to wait after.
        graph.now = now;
        graph.items.get_mut(&id(1)).unwrap().state = Dropped;
        assert_eq!(graph.waits_until(id(2)), None);
        // Time blockers are no work: what an item needs is unchanged by them.
        assert_eq!(graph.needs(id(2)), [id(1), id(2)]);
    }

    #[test]
    fn an_item_needs_its_blockers_its_parts_and_what_blocks_its_parents() {
        // 3 contains 4 and 5; 1 blocks 3, and 2 blocks 1; 6 contains 7, and blocks 4; 8 blocks 6, the parent of 9's
        // blocker. 10 has nothing to do with 4.
        let graph = Graph::new(
            vec![
                item(1, None, Done, 1.0),
                item(2, None, Open, 2.0),
                item(3, None, Open, 3.0),
                item(4, Some(3), Open, 2.0),
                item(5, Some(3), Open, 1.0),
                item(6, None, Open, 4.0),
                item(7, Some(6), Open, 1.0),
                item(8, None, Open, 5.0),
                item(9, None, Open, 6.0),
                item(10, None, Open, 0.5),
            ],
            vec![
                (id(1), id(3)),
                (id(2), id(1)),
                (id(6), id(4)),
                (id(8), id(6)),
                (id(7), id(9)),
            ],
            vec![],
        );
        // 4 waits on what blocks 3, its parent, and on 6, whose part 7 and blocker 8 come with it; settled 1 too.
        assert_eq!(
            graph.needs(id(4)),
            [id(1), id(2), id(4), id(6), id(7), id(8)]
        );
        assert_eq!(
            graph.needs(id(3)),
            [id(1), id(2), id(3), id(5), id(4), id(6), id(7), id(8)]
        );
        assert_eq!(graph.needs(id(10)), [id(10)]);
        assert!(graph.needs(id(11)).is_empty());

        // In the order they can be finished: 1 after its blocker 2; 7 after 8, which blocks its parent 6; 6 after its
        // part; 4 after 6 and what blocks 3; 3 after its parts.
        assert_eq!(
            graph.prerequisites_first(&graph.needs(id(3))),
            [id(2), id(1), id(5), id(8), id(7), id(6), id(4), id(3)]
        );
    }

    #[test]
    fn ranks_fit_between_neighbours() {
        assert_eq!(rank_between(None, None), Some(1.0));
        assert_eq!(rank_between(Some(2.5), None), Some(3.0));
        assert_eq!(rank_between(None, Some(1.0)), Some(0.0));
        assert_eq!(rank_between(Some(1.0), Some(2.0)), Some(1.5));
        let tight = 1.0 + f64::EPSILON;
        assert_eq!(rank_between(Some(1.0), Some(tight)), None);
    }
}
