//! Live session state between the agent (over the supervisor link) and any number of UIs (over `/acp`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sloppod_contracts::blob::{BlobKey, BlobStore};
use sloppod_contracts::{EgressSpec, Enforcer};
use sloppod_protocol::api::{DoingKind, Phase, Proposal};
use sloppod_protocol::link::{COMMANDS_EVERY, RunningAgent};
use tokio::sync::{Mutex, Notify, broadcast, oneshot};
use uuid::Uuid;

use crate::agent::{AgentConn, RpcError, UploadFailed};
use crate::background::Background;
use crate::db::SessionRow;
use crate::limits;
use crate::store::SessionStore;
use sloppod_base::api_error::ErrorKind;
use sloppod_db::fanout::{Outbox, Signal};
use sloppod_db::notices::{Receipt, Saved};
use sloppod_db::owners::{Fence, Fenced};
use sloppod_db::uploads;

/// When this process last started a turn, in milliseconds since the epoch, or 0. A turn that fails within seconds, as
/// every turn does while the egress authorizer can't be reached, still leaves its time, where a gauge of sessions in a
/// turn could miss it.
static LAST_TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn turn_started() {
    let now = Utc::now().timestamp_millis().max(0) as u64;
    LAST_TURN.fetch_max(now, std::sync::atomic::Ordering::Relaxed);
}

/// When this process last started a turn, in milliseconds since the epoch, or 0 if it hasn't.
pub fn last_turn_started() -> u64 {
    LAST_TURN.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum UiEvent {
    /// A notification to forward as-is; `seq` is the event-log position for recorded updates.
    Notification { seq: Option<i64>, message: Value },
    /// A permission request or a question from the agent, for the UIs to answer.
    PermissionRequest {
        id: u64,
        method: String,
        params: Value,
    },
    PermissionResolved {
        id: u64,
        tool_call_id: Option<String>,
    },
}

/// A prompt waiting for the agent to be up or for the running turn to end; it runs with the rest of the queue
/// as the next turn.
pub struct Queued {
    /// Messages queued behind a running turn have an id, so UIs can show them and steer them in; they're
    /// recorded when they run.
    pub id: Option<Uuid>,
    pub blocks: Vec<Value>,
    pub notice: bool,
    /// A note that rides along with the next turn instead of asking for one: the agent hearing which of its
    /// highlights the user has seen (#462), or news that's information only while its agent isn't up (#539). It
    /// waits with the rest of the queue and survives a restart with it, but it starts no turn and wakes no session by
    /// itself.
    pub ride_along: bool,
    /// News about the session's own work: a pull request it opened, or its proposal decided. It wakes a session held
    /// after its autopilot run, where other news waits (ADR 32's note of 2026-12-10).
    pub own_work: bool,
    pub reply: Option<oneshot::Sender<Result<Value, RpcError>>>,
    /// The user's message this one replaces, when it's an edit of it (#47): recorded as such, and led by a line telling
    /// the agent so.
    pub edits: Option<Uuid>,
    /// Where it joined the queue, counted per session; kept while it's held, so one that goes back after a failed
    /// steer takes its old place. Kept with the queue, and numbered afresh when a restart restores it; 0 for what's
    /// put at the front.
    pub seq: u64,
    /// The span that sent it, as a traceparent: a user's request, or their UI's connection. The turn that takes it links
    /// to it.
    pub trace: Option<String>,
}

/// Whether the queue holds anything that asks for the agent: a note riding along with the next turn doesn't (#462),
/// so a queue of nothing but those is not a reason to start a turn or to wake a session.
pub fn asks_for_agent(queue: &[Queued]) -> bool {
    queue.iter().any(|q| !q.ride_along)
}

/// What news queued for the agent, that it has to act on, wakes the session for, if there is any.
fn news_waiting(queue: &[Queued]) -> Option<WakeFor> {
    let mut news = queue
        .iter()
        .filter(|q| q.notice && !q.ride_along)
        .peekable();
    news.peek()?;
    Some(if news.any(|q| q.own_work) {
        WakeFor::OwnWork
    } else {
        WakeFor::News
    })
}

/// How long a wake for news that failed waits before it's tried again, doubling up to [`NEWS_RETRY_MOST`].
const NEWS_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(15);
const NEWS_RETRY_MOST: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// How long wakes for news may keep failing the same way before the hub stops trying: long enough to ride out an outage
/// of the cluster's API, while one that fails alike for an hour, such as a placement the cluster refuses, isn't retried
/// for good. The failed wake shows on the session meanwhile, and news that arrives later, or a restart, tries again.
pub(crate) const NEWS_RETRY_SAME_FOR: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// How many messages wait behind the running turn, as `_sloppod/queue` lists them.
fn waiting_behind(queue: &[Queued]) -> usize {
    queue.iter().filter(|q| q.id.is_some()).count()
}

/// Whether the message `id` waits in the queue, or is held on its way to the agent.
fn has_queued(state: &LiveState, id: Uuid) -> bool {
    let stored = id.to_string();
    state.queue.iter().any(|q| q.id == Some(id))
        || state
            .in_flight
            .iter()
            .any(|h| h.stored.iter().any(|q| q["id"] == stored.as_str()))
}

/// How a queued prompt is kept in the store.
fn stored(q: &Queued) -> Value {
    json!({"id": q.id, "blocks": q.blocks, "notice": q.notice, "rideAlong": q.ride_along, "ownWork": q.own_work, "edits": q.edits, "seq": q.seq, "trace": q.trace})
}

/// A queued prompt from how it's kept in the store.
fn unstored(q: &Value) -> Queued {
    Queued {
        id: q["id"].as_str().and_then(|s| s.parse().ok()),
        blocks: q["blocks"].as_array().cloned().unwrap_or_default(),
        notice: q["notice"] == true,
        ride_along: q["rideAlong"] == true,
        own_work: q["ownWork"] == true,
        reply: None,
        edits: q["edits"].as_str().and_then(|s| s.parse().ok()),
        trace: q["trace"].as_str().map(str::to_owned),
        seq: q["seq"].as_u64().unwrap_or_default(),
    }
}

/// The line leading an edited message (#47), for the agent only: the message it replaces stays in the agent's context,
/// as does what the agent did about it.
pub const EDITED_LINE: &str = "[sloppod: the user edited their previous message into this one: answer this version. \
What you did for the earlier one (files, commits, proposals) is still there]";

/// A queued prompt's blocks as the agent gets them: an edit led by [`EDITED_LINE`].
fn agent_blocks(q: &Queued) -> Vec<Value> {
    q.edits
        .map(|_| json!({"type": "text", "text": EDITED_LINE}))
        .into_iter()
        .chain(q.blocks.iter().cloned())
        .collect()
}

/// What an agent started afresh is told when the last one's link went in its turn, which nobody stopped: it carries on.
pub const CUT_OFF_NOTICE: &str = "sloppod: your agent was started again while you worked (its pod or its link went), \
ending your turn: the running tool call, your background tasks and any question you awaited are gone; your files in \
/workspace are intact. Check what finished, then carry on.";

/// How far back in a session's log [`Hub::close_open_tools`] looks for tool calls left running.
const OPEN_TOOLS_LOOKBACK: i64 = 2000;

/// The tool calls `updates`, a stretch of a session's log, leaves running, by id, in the order they started.
pub(crate) fn open_tools<'a>(updates: impl IntoIterator<Item = &'a Value>) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    for update in updates {
        let (Some(kind), Some(tool)) = (
            update["sessionUpdate"].as_str(),
            update["toolCallId"].as_str(),
        ) else {
            continue;
        };
        // A call opens with no status; an update with an active one stands for a call that started before the stretch.
        let status = match (kind, update["status"].as_str()) {
            ("tool_call", status) => status.unwrap_or("pending"),
            ("tool_call_update", Some(status)) => status,
            _ => continue,
        };
        if matches!(status, "completed" | "failed") {
            open.retain(|t| t != tool);
        } else if !open.iter().any(|t| t == tool) {
            open.push(tool.to_owned());
        }
    }
    open
}

/// A notice, as a prompt of its own.
fn notice_queued(text: &str) -> Queued {
    Queued {
        id: None,
        blocks: vec![json!({"type": "text", "text": text})],
        notice: true,
        ride_along: false,
        own_work: false,
        reply: None,
        edits: None,
        trace: None,
        seq: 0,
    }
}

/// How much of a highlight a note about it carries: its first line, cut here, since the agent has the id to look it
/// up by and the note is a line among others in a prompt.
const NOTE_LINE: usize = 120;

/// The first line of `text`, cut to `NOTE_LINE` characters.
fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    match line.char_indices().nth(NOTE_LINE) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_owned(),
    }
}

/// How long the agent has to have been quiet before a prompt tells it the time.
const TIME_AFTER: chrono::Duration = chrono::Duration::minutes(30);

/// The line telling the agent the time (#105), in its owner's timezone (#253): its agent only knows the date it
/// started on. Sent after a gap, or once the owner's date has changed, since the agent was last heard from
/// (`heard_at`), and with every notice.
fn time_line(
    now: DateTime<Utc>,
    heard_at: Option<DateTime<Utc>>,
    notice: bool,
    zone: chrono_tz::Tz,
) -> Option<String> {
    let date = |at: DateTime<Utc>| at.with_timezone(&zone).date_naive();
    let gap = heard_at
        .filter(|h| now - *h >= TIME_AFTER || date(*h) != date(now))
        .map(|h| now - h);
    if gap.is_none() && !notice {
        return None;
    }
    let time = now.with_timezone(&zone).format("%Y-%m-%d %H:%M %Z");
    Some(match gap {
        Some(gap) => format!(
            "[sloppod: it's {time}, {} since the last message]",
            how_long(gap)
        ),
        None => format!("[sloppod: it's {time}]"),
    })
}

/// A gap in the largest whole unit that fits it.
fn how_long(gap: chrono::Duration) -> String {
    let (n, unit) = if gap.num_hours() >= 48 {
        (gap.num_days(), "day")
    } else if gap.num_minutes() >= 60 {
        (gap.num_hours(), "hour")
    } else if gap.num_minutes() >= 1 {
        (gap.num_minutes(), "minute")
    } else {
        return "under a minute".to_owned();
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}
/// How a turn the hub sent ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    Ended,
    /// Someone stopped it (`stopReason: cancelled`). It counts as ended, except that nothing reads into what the
    /// agent said last: it was cut off, by someone who knows.
    Cancelled,
    /// It failed, with this error.
    Failed(String),
    /// It failed on the account's usage limit; the session carries on once that resets, at this time if the error
    /// said.
    Limited(Option<DateTime<Utc>>),
}

impl TurnEnd {
    fn of(result: &Result<Value, RpcError>) -> Self {
        match result {
            Ok(result) if result["stopReason"] == "cancelled" => TurnEnd::Cancelled,
            Ok(_) => TurnEnd::Ended,
            Err(e) if limits::is_usage_limit(e) => TurnEnd::Limited(limits::reset_of(e)),
            Err(e) => TurnEnd::Failed(e.message.clone()),
        }
    }
}

/// What a session that waited for its usage limit is told when it carries on.
pub const LIMIT_RESET_NOTICE: &str = "sloppod: your last turn stopped at the account's usage limit, which has likely reset. Carry on.";

/// What leads the next thing that reaches the agent once its `finish_session` was taken back, so it knows to call it
/// again: the tool's description says so too, but nothing else tells it when.
pub const FINISH_TAKEN_BACK: &str =
    "sloppod: this took back your `finish_session`; call it again once you've dealt with it.";

/// The session's queue as it's kept: what's held on its way to the agent, then what waits.
fn stored_queue(state: &LiveState) -> Vec<Value> {
    state
        .in_flight
        .iter()
        .flat_map(|held| {
            held.stored.iter().map(|q| {
                let mut q = q.clone();
                q["held"] =
                    json!({"batch": held.key, "request": held.request, "steer": held.steer});
                q
            })
        })
        .chain(state.queue.iter().map(stored))
        .collect()
}

/// Holds `batch` on its way to the agent, under a new key; keeping the queue is the caller's.
fn push_held(state: &mut LiveState, batch: &[Queued]) -> Uuid {
    let key = Uuid::new_v4();
    state.in_flight.push(Held {
        key,
        request: None,
        restored: false,
        turn: false,
        steer: false,
        stored: batch.iter().map(stored).collect(),
    });
    key
}

/// Keeps the riding notes a turn is sent with (#462) in its held batch, ahead of what it carries: a link that drops
/// before the agent gets the turn sends them again with it, and one the agent got lets them go with it. They can't be
/// taken again, as the finish they may tell of is taken back already. Keeping the queue is the caller's.
fn hold_riding(state: &mut LiveState, key: Option<Uuid>, riding: &[Value]) {
    if riding.is_empty() {
        return;
    }
    let Some(held) = key.and_then(|key| state.in_flight.iter_mut().find(|h| h.key == key)) else {
        return;
    };
    let notes = Queued {
        id: None,
        blocks: riding.to_vec(),
        notice: false,
        ride_along: true,
        own_work: false,
        reply: None,
        edits: None,
        trace: None,
        seq: 0,
    };
    held.stored.insert(0, stored(&notes));
}

/// A batch of prompts on its way to the agent.
struct Held {
    key: Uuid,
    /// The request carrying it, once sent. After a restart, a held batch whose request the supervisor still has open
    /// reached the agent; any other is sent again.
    request: Option<i64>,
    /// Left by the runtime before a restart, or by a link that went before the agent answered, waiting to learn
    /// whether it reached the agent.
    restored: bool,
    /// Sent as a turn, rather than a steer, whose answer its observer waits for.
    turn: bool,
    /// A steer of the user's: logged only once the agent takes it, so until then UIs are shown it in
    /// `_sloppod/queue` as steered in and waiting for the agent, rather than not at all.
    steer: bool,
    stored: Vec<Value>,
}

/// Why a waiting message is taken out of the queue.
enum Take {
    /// The user took it back, e.g. to edit it.
    Remove,
    /// To steer it into the running turn.
    Steer,
}

/// How a notice asks for the agent: information only, news to act on, or news to act on about the session's own work,
/// which wakes it even held after its autopilot run (ADR 32's note of 2026-12-10).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tell {
    Info,
    Act,
    OwnWork,
}

impl From<Tell> for crate::handle::TellKind {
    fn from(tell: Tell) -> Self {
        match tell {
            Tell::Info => Self::Info,
            Tell::Act => Self::Act,
            Tell::OwnWork => Self::OwnWork,
        }
    }
}

impl From<crate::handle::TellKind> for Tell {
    fn from(tell: crate::handle::TellKind) -> Self {
        match tell {
            crate::handle::TellKind::Info => Self::Info,
            crate::handle::TellKind::Act => Self::Act,
            crate::handle::TellKind::OwnWork => Self::OwnWork,
        }
    }
}

/// How a notice gets to the agent.
enum Delivery {
    /// Queued for the agent to be up; what to wake the session for, if anything.
    Queued(Option<WakeFor>),
    Turn(Option<Arc<AgentConn>>, Queued, Option<Uuid>),
    Steer(Option<Uuid>),
}

struct Permission {
    method: String,
    params: Value,
    asker: Asker,
    /// Whether the server finishing its own elicitation may settle this request (#481). The agent's
    /// `elicitation/complete` names only the server's `elicitationId` and says nothing about which server that is, so
    /// a request with no such id (an `ask_user` question), or one whose id another of the session's open questions
    /// shares (two servers are free to choose the same), is the user's to answer rather than a guess.
    completable: bool,
}

/// Who waits on a permission request or question.
enum Asker {
    /// The agent, blocked on its request until it's answered.
    Agent {
        request_id: Value,
        agent: Arc<AgentConn>,
    },
    /// The agent's `ask_user` tool, which returned at once: the answer goes to the agent as a notice. Kept in the
    /// store under `key` until then.
    Tool { key: Uuid, questions: Value },
}

/// The hub's cancel of a silent turn (#633): the prompt it went to, by connection and request id (a new connection
/// numbers its requests afresh), and when the silence began.
struct Settling {
    agent: Arc<AgentConn>,
    request: i64,
    since: tokio::time::Instant,
    /// Whether the cancel went on `agent`: one sent on a link that went is sent again on the next only once that
    /// link shows the prompt still silent with nothing in flight.
    sent: bool,
}

impl Settling {
    fn of(&self, agent: &Arc<AgentConn>, request: i64) -> bool {
        Arc::ptr_eq(&self.agent, agent) && self.request == request
    }
}

/// Work under way that the drain waits for ([`Hub::hold_off_drain`]), until it's dropped.
pub struct DrainHold(tokio::sync::watch::Sender<(bool, usize)>);

impl Drop for DrainHold {
    fn drop(&mut self) {
        self.0.send_modify(|(_, under_way)| *under_way -= 1);
    }
}

/// What came of a draining replica handing off its sessions ([`Hub::hand_off_all`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HandOffs {
    /// Sessions with a link, whose lease moved to another replica, and whose supervisor was sent there.
    pub handed: usize,
    /// Sessions without one, whose lease was released.
    pub released: usize,
    /// Sessions kept, with no other replica to take them, or after an error: their leases go as this replica
    /// deregisters.
    pub kept: usize,
}

/// A turn running on entry `Live`'s agent ([`Live::turning`]), until it's dropped.
struct Turning(Arc<Live>);

impl Turning {
    fn new(live: Arc<Live>) -> Self {
        live.turning
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(live)
    }
}

impl Drop for Turning {
    fn drop(&mut self) {
        self.0
            .turning
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Live {
    /// Holds the entry's state until the sender it gives is used or dropped, as a slow operation on it would.
    #[cfg(test)]
    pub(crate) async fn hold_state(self: &Arc<Self>) -> tokio::sync::oneshot::Sender<()> {
        let (locked_tx, locked) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let live = self.clone();
        tokio::spawn(async move {
            let _state = live.state.lock().await;
            let _ = locked_tx.send(());
            let _ = released.await;
        });
        let _ = locked.await;
        release
    }
}

/// Whether a claim takes a session over from another live replica that holds it ([`Hub::claim_lease`]).
#[derive(Clone, Copy)]
enum Taking {
    No,
    Any,
    /// Only from one that gave no address to redirect to and isn't draining.
    Unaddressed,
}

/// How far past the deadline a step of a hand-off under way may run ([`Hub::hand_off_all`]).
const HAND_OFF_STEP: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a call that needs the session's agent waits out a hand-off of it this replica is making, for the lease to
/// move ([`Hub::wait_out_hand_off`]): longer than the hand-off's own steps take.
const HAND_OFF_WAIT_OUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long a Stop made while no agent is ready here holds for a link that takes the agent over mid-turn.
const STOP_KEPT: std::time::Duration = std::time::Duration::from_secs(15);

/// A supervisor's link taking over the agent it found running ([`Hub::adopting`]).
pub struct Adopting {
    hub: Arc<Hub>,
    id: Uuid,
}

impl Drop for Adopting {
    fn drop(&mut self) {
        let mut adopting = self.hub.adopting.lock().expect("hub lock");
        if let Some(count) = adopting.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                adopting.remove(&self.id);
            }
        }
    }
}

/// What came of handing one session off.
enum HandOff {
    Handed,
    Released,
    Kept,
    /// This replica's entry held no lease of it, or no longer did.
    Unheld,
}

/// This replica's lease on a session (ADR 38), as the hub's entry for it holds it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Lease {
    /// Not claimed yet: the entry's first write of the session's state claims it.
    #[default]
    Unclaimed,
    /// Claimed at this epoch, which the entry's writes of the session's state carry.
    Held(i64),
    /// This replica stepped down ([`Hub::step_down`]) holding the lease at this epoch: the entry writes nothing until it
    /// recovers and claims the session again from that epoch ([`Hub::reclaim`]), which fails if another replica claimed
    /// it meanwhile, so the entry is dropped rather than writing over what that replica kept.
    Suspended(i64),
    /// Another replica claimed the session since, or the entry was dropped: the entry writes nothing more.
    Lost,
}

tokio::task_local! {
    /// The session whose stored state the current task is loading into its entry ([`Hub::claim`]): its writes go
    /// through, while others' are refused until the load ends.
    static LOADING: Uuid;
}

/// An entry's lease, shared by the entry and its state, so writes made under the state lock find it too.
type LeaseCell = Arc<Mutex<Lease>>;

/// Why a write of a session's state wasn't made under its lease.
enum Unfenced {
    Lost,
    Failed(sqlx::Error),
}

#[derive(Default)]
struct LiveState {
    /// The entry's lease on the session, the same as [`Live::lease`].
    lease: LeaseCell,
    agent: Option<Arc<AgentConn>>,
    agent_session_id: Option<String>,
    agent_state: Value,
    /// The agent is replaying history for `session/load`; that replay isn't new.
    loading: bool,
    turn_running: bool,
    /// The agent is compacting its context; steers wait for it to end. A turn's end ends it too, in case the
    /// compaction's own end never came.
    compacting: bool,
    /// The agent's tool calls that have started and not yet completed or failed, by id; notices wait for them. A
    /// turn's end ends them too. The value is the MCP server the call went to, when it is one: an elicitation that
    /// arrives while it runs is one of that server's questions (#481).
    tools: HashMap<String, Option<String>>,
    /// The agent's background tasks, which may run on after its turns (see [`Background`]).
    background: Background,
    /// When the running turn's last model cycle ended, if the agent has sent nothing since that says work goes on: a
    /// turn that stays silent from then is settled by the hub (#633).
    silent_since: Option<tokio::time::Instant>,
    /// When the agent was last seen busy in a way its updates don't show: commands running by its supervisor's count,
    /// or a permission request or question opening or closing. Silence counts from no earlier than this.
    busy_at: Option<tokio::time::Instant>,
    /// The hub cancelled this prompt for its silence: the `cancelled` it ends with isn't someone's Stop.
    force_settled: Option<Settling>,
    /// Someone stopped this prompt, connection and request id: it ends stopped, whatever the hub does about its
    /// silence.
    stopped_prompt: Option<(Arc<AgentConn>, i64)>,
    /// The request id of the running turn's `session/prompt`, sent or adopted.
    prompt_request: Option<i64>,
    /// When someone stopped the turn while no agent was ready here: a link that comes within [`STOP_KEPT`] with the
    /// agent still in a turn cancels it as it takes it over, as when this replica takes a session handed to it (ADR 38).
    stop_unlinked: Option<Instant>,
    /// A cancel that came while the running turn was reserved but not yet sent: the key of the batch held for it, which
    /// then isn't sent, and ends stopped (#47).
    cancel_unsent: Option<Uuid>,
    /// A cancel that came while the first message's turn was reserved with no batch of its own held, e.g. while its
    /// files were written: the first message then isn't sent, and the turn ends stopped.
    cancel_first: bool,
    /// A prompt's silence, kept when its link went, for the next link to go on with if it still has that prompt open.
    silent_before_link_lost: Option<(i64, tokio::time::Instant)>,
    /// How many turns the hub sent have ended, and how the last one did. A watcher compares the count with the one it
    /// saw, so no turn's end is missed between its looks.
    turns_ended: u64,
    last_turn: Option<TurnEnd>,
    /// When the last of them ended.
    last_turn_at: Option<DateTime<Utc>>,
    /// When the one before it ended: the last turn began after then, as nothing of the agent's runs between turns.
    turn_before_at: Option<DateTime<Utc>>,
    /// The session hit its usage limit: nothing starts a turn by itself until then, when it carries on (#251).
    limited_until: Option<DateTime<Utc>>,
    /// A turn of the agent's own stopped at the usage limit, and what follows (waiting, or another account) is being
    /// worked out: nothing starts a turn meanwhile, as while it waits. `limited_until`, and its timer, stay as they are.
    /// It holds the link whose agent said it, which settles it.
    limit_pending: Option<Arc<AgentConn>>,
    /// The last thing the agent said in the running turn the hub sent was claude-agent-acp's usage-limit text: a turn
    /// Claude Code started inside it, taking in the end of a background subagent the adapter held the prompt open
    /// for, stopped at the limit, and the prompt then ends well all the same.
    limit_said: bool,
    /// What the session is told when its wait ends, if not [`LIMIT_RESET_NOTICE`]: that it carries on with another
    /// account (#252).
    limit_notice: Option<String>,
    permissions: HashMap<u64, Permission>,
    next_permission: u64,
    queue: Vec<Queued>,
    /// Prompts taken from the queue, and notices, on their way to the agent: kept in the stored queue until the
    /// request carrying them is answered, so a restart before then doesn't lose them (#237).
    in_flight: Vec<Held>,
    /// For an agent a runtime restart cut off, or its owner restarted in its turn, if it has to be launched again
    /// rather than attached to.
    restart_notice: Option<String>,
    /// The notice is the owner's restart, which the supervisor refuses if a command of the agent runs by then
    /// (`RestartRefused`).
    restart_asked: bool,
    /// The agent's link went in a turn sent on it, and no link has taken the agent over since: `Some((request, stopped))`, where
    /// `stopped` says someone stopped the turn. An agent started afresh ends that turn, and carries on with it unless
    /// it was stopped ([`Hub::agent_ready`]).
    cut_off: Option<(i64, bool)>,
    /// The session was stopped: nothing queued for it runs any more.
    stopped: bool,
    /// The last `seq` given to a queued prompt.
    queued_seq: u64,
}

impl LiveState {
    /// Adds `queued` to the end of the queue.
    fn enqueue(&mut self, mut queued: Queued) {
        self.queued_seq += 1;
        queued.seq = self.queued_seq;
        self.queue.push(queued);
    }

    /// Numbers what's queued afresh, in its order, behind what a restart left held (taken earlier, so older): a
    /// restart forgets the count, so what it restores couldn't otherwise be told apart.
    fn renumber(&mut self) {
        let mut seq = 0;
        let held = self.in_flight.iter_mut().flat_map(|h| h.stored.iter_mut());
        for q in held {
            seq += 1;
            q["seq"] = json!(seq);
        }
        for q in &mut self.queue {
            seq += 1;
            q.seq = seq;
        }
        self.queued_seq = seq;
    }
}

impl LiveState {
    /// Whether `agent` is the session's current agent connection; what an older one says is stale.
    fn runs_on(&self, agent: &Arc<AgentConn>) -> bool {
        self.agent.as_ref().is_some_and(|a| Arc::ptr_eq(a, agent))
    }

    /// Whether a turn's end on `agent` is the session's: the current link, and not closed, as one is just before
    /// the hub hears it's gone. A closed link's turns didn't end; their answers were dropped.
    fn ends_on(&self, agent: &Arc<AgentConn>) -> bool {
        self.runs_on(agent) && !agent.is_closed()
    }

    /// Whether a turn is sent on `agent`: one it ends on, and not redirected, which sends nothing more. A turn not sent
    /// goes back to the queue, for the session's next owner (ADR 38).
    fn sends_on(&self, agent: &Arc<AgentConn>) -> bool {
        self.ends_on(agent) && !agent.redirected()
    }

    /// Whether nothing starts a turn by itself: the session waits for its usage limit, or one is being worked out.
    fn held_for_limit(&self) -> bool {
        self.limited_until.is_some() || self.limit_pending.is_some()
    }

    /// The agent's link went: the turns sent on it wait, held, for the next link to say whether the agent has them,
    /// as after a restart, and a turn sent on it is noted as cut off, for a new agent to end ([`Hub::agent_ready`]), unless
    /// the next link finds the agent still running. (A steer's sender puts it back itself when its answer is dropped.)
    fn link_lost(&mut self, agent: &Arc<AgentConn>) {
        // The owner's restart in the turn tells the next agent itself.
        if let Some(request) = self.prompt_request
            && self.restart_notice.is_none()
        {
            let stopped = self
                .stopped_prompt
                .as_ref()
                .is_some_and(|(a, r)| Arc::ptr_eq(a, agent) && *r == request);
            self.cut_off = Some((request, stopped));
        }
        // A silent prompt's silence goes on under the next link (#633), unless background tasks of the agent's own
        // run: the next link can't tell when they end, as their tracking starts afresh with it.
        let quiet = self.background.in_process(Instant::now()) == 0;
        self.silent_before_link_lost = self.prompt_request.zip(self.silent_since).filter(|_| quiet);
        for held in self
            .in_flight
            .iter_mut()
            .filter(|h| h.turn && h.request.is_some())
        {
            held.restored = true;
        }
    }
}

impl Live {
    /// Records how many questions and permission requests `state` has open, for [`Hub::session_api`], after one opened
    /// or closed.
    fn sync_asks(&self, state: &mut LiveState) {
        let questions = state
            .permissions
            .values()
            .filter(|p| p.method == "elicitation/create")
            .count();
        let now = (questions, state.permissions.len() - questions);
        let mut asks = self.asks.lock().expect("hub lock");
        // One opening or closing is work a silent turn may have waited on (#633).
        if *asks != now {
            state.busy_at = Some(tokio::time::Instant::now());
        }
        *asks = now;
    }

    /// How many of the agent's commands are running, if its supervisor says.
    fn running_commands(&self) -> Option<usize> {
        self.commands
            .lock()
            .expect("hub lock")
            .as_ref()
            .map(|c| c.running)
    }

    /// Whether any of the agent's work is in flight that a silent turn may be waiting on (#633): a tool call or a
    /// compaction under way, a permission request or question open, a background task in its own process, or a
    /// command running by its supervisor's count (or no count yet).
    fn in_flight(&self, state: &mut LiveState) -> bool {
        !state.tools.is_empty()
            || !state.permissions.is_empty()
            || state.compacting
            || state.background.in_process(Instant::now()) > 0
            || self.running_commands() != Some(0)
    }

    /// Nothing of the agent's work is under way any more: its turn ended, or it was replaced, parked or stopped.
    fn end_work(&self, state: &mut LiveState) {
        state.compacting = false;
        state.tools.clear();
        state.background.turn_ended();
        state.silent_since = None;
        // `force_settled` stays: it names its prompt, whose answer may come on the next link.
        state.prompt_request = None;
        self.boundary.notify_waiters();
    }
}

/// How long after its pod's container ended an agent starting is told of it; one starting later was started for
/// another reason. The hub keeps a session's entry this long after the end it told, so the end is told once.
pub const CONTAINER_END_NEWS_FOR: chrono::TimeDelta = chrono::TimeDelta::minutes(10);

/// Whether nothing needs the session's entry, read under the lock of the hub's entries: with the map's the only
/// reference, nothing can take another until that's released, nor holds any of the entry's locks.
fn unneeded(live: &Arc<Live>) -> bool {
    if Arc::strong_count(live) > 1 {
        return false;
    }
    if live
        .container_end_told
        .lock()
        .expect("hub lock")
        .is_some_and(|at| Utc::now() - at <= CONTAINER_END_NEWS_FOR)
    {
        return false;
    }
    {
        let mut events = live.events.lock().expect("hub lock");
        if events.as_ref().is_some_and(|tx| tx.receiver_count() > 0) {
            return false;
        }
        // Its UIs have gone, so the channel's slots go too, whether or not the entry does.
        *events = None;
    }
    let Ok(state) = live.state.try_lock() else {
        return false;
    };
    state.agent.is_none()
        && !state.turn_running
        && state.queue.is_empty()
        && state.in_flight.is_empty()
        && state.permissions.is_empty()
        && state.limited_until.is_none()
        && state.restart_notice.is_none()
        && state.cut_off.is_none()
}

impl Live {
    /// Whether the entry may still write its session: its lease isn't suspended by a step-down or lost (ADR 38).
    async fn owned(&self) -> bool {
        !matches!(*self.lease.lock().await, Lease::Suspended(_) | Lease::Lost)
    }
}

impl Live {
    /// Notes that something uses the session now, such as a UI following it or its agent linking, which starts its
    /// quiet period over even if it's gone again by the next sweep.
    fn used(&self) {
        *self.quiet_since.lock().expect("hub lock") = None;
    }
}

pub struct Live {
    pub id: Uuid,
    /// This replica's lease on the session (ADR 38).
    lease: LeaseCell,
    /// Held while a claim loads what the session left in the store into the entry, so two claims load it once.
    loading: Mutex<()>,
    /// The session's updates to its UIs; made when the first subscribes, since a channel's slots are allocated up
    /// front (about 360 KB) and most sessions a runtime touches have none.
    events: StdMutex<Option<broadcast::Sender<UiEvent>>>,
    /// Since when nothing has needed the entry, as [`Hub::drop_quiet`] last found; `None` while something does.
    quiet_since: StdMutex<Option<tokio::time::Instant>>,
    state: Mutex<LiveState>,
    /// Held while the session is parked or woken, so the two never overlap.
    transition: Mutex<()>,
    /// Held while a model the user picked is recorded or applied (#461), so a pick and its application never overlap and
    /// one pick isn't applied twice.
    switching: Mutex<()>,
    /// Held while an update is stored and sent, so its UIs get updates in the order of their places in the log (#64);
    /// holds whether the last was a chunk of the agent's reply.
    recording: Mutex<bool>,
    /// The session's workspace-volume reports, one at a time and in the order they came in (#479).
    reports: Mutex<Reports>,
    /// Held while files a prompt links to are written to the pod, so two prompts linking one file write it once.
    delivering: Mutex<()>,
    /// How many turns and steers run on the session's agent here ([`Turning`]), from sending (or adopting) each until
    /// what its answer settles is stored: a hand-off waits for them before the lease moves.
    turning: std::sync::atomic::AtomicUsize,
    /// Notified when something a steer waits for ends: a compaction, a tool call, a permission request, the turn.
    boundary: Notify,
    /// When the agent was last heard from, for telling it the time after a gap; `None` until this runtime knows.
    heard_at: StdMutex<Option<DateTime<Utc>>>,
    /// `Session::heard_at` as its UIs were last given it: when the agent was last heard from, its commands last seen
    /// running or its turn last started or carried on, to [`HEARD_SHOWN_EVERY`].
    heard_shown: StdMutex<Option<DateTime<Utc>>>,
    /// The agent's running commands, as its supervisor last said; `None` until it says, and from supervisors that
    /// don't. Apart from `state`, so the session can be read while that's held (#413).
    commands: StdMutex<Option<RunningCommands>>,
    /// The command lines the agent was last asked about, idle with them running ([`Hub::ask_about_commands`]); `None`
    /// once none of its commands run.
    commands_asked: StdMutex<Option<Vec<String>>>,
    /// How many questions and permission requests are open, as `state.permissions` last said; kept apart for the
    /// same reason as `commands` (#368).
    asks: StdMutex<(usize, usize)>,
    /// What the agent did last (`Session::doing`), kept apart for the same reason.
    doing: StdMutex<Option<Doing>>,
    /// How many messages wait behind the running turn, as the queue last told its UIs.
    queued: StdMutex<usize>,
    /// A push of the session to its owner's UIs is due, gathering the changes to what it's doing until then.
    push_due: std::sync::atomic::AtomicBool,
    /// What of `asks`, `commands`, `doing` and `queued` was last stored for every replica's reads (ADR 38), and when;
    /// held while they're stored, so stores land in the order they were gathered.
    stored: Mutex<StoredLive>,
    /// When the pod's container last ended, as the agent was last told of it ([`Hub::first_told_of_container_end`]).
    container_end_told: StdMutex<Option<DateTime<Utc>>>,
    /// Whether a wake for news that failed is being tried again.
    news_retry: StdMutex<NewsRetry>,
}

/// A session's retrying of a wake for news that failed ([`Hub::wake_for_news`]).
#[derive(Default)]
struct NewsRetry {
    /// A wake is being tried again, so another that fails leaves it to that.
    running: bool,
    /// Another wake failed while it tried, so it looks at what's queued again before it stops.
    failed: bool,
}

/// A session's workspace-volume reports (#479): one at a time, in the order they came in. Two a session's supervisor
/// sends overlapping — a report on a reconnect while the one before it still waits on the cluster — would both find
/// the session untold and both tell it, and one that came in earlier but is dealt with later would decide over what
/// the newer report already decided.
#[derive(Default)]
struct Reports {
    /// When the last report that was dealt with came in; `None` until one is.
    newest: Option<Instant>,
}

/// How many of the agent's commands are running, and their command lines when its supervisor sends them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningCommands {
    pub running: usize,
    pub lines: Vec<String>,
}

/// What the agent did last, for `Session::doing`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Doing {
    kind: DoingKind,
    text: String,
    at: DateTime<Utc>,
    /// The tool call's id, whose later updates may retitle it.
    tool: Option<String>,
    /// The message's id, when the agent gives one: a chunk with another id starts another message.
    message: Option<String>,
    /// The message is over, as the transcript separates messages: the agent thought or the user wrote since, so the
    /// agent's next chunk starts another.
    ended: bool,
}

/// How much of the agent's message `Session::doing` keeps, in characters.
const DOING_MESSAGE_CHARS: usize = 200;

/// How long changes to what a session is doing gather before its owner's UIs are told, so a stream of message chunks
/// and tool calls is one push a second at most.
const DOING_PUSH_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// How far `Session::heard_at` may lag the agent: a UI tells a turn with no word from the agent in minutes, so it
/// needn't be pushed and stored with every update.
const HEARD_SHOWN_EVERY: chrono::TimeDelta = chrono::TimeDelta::seconds(30);

/// How often a session's live fields may be stored (ADR 38): no more often than its pushes gather them.
const LIVE_STORE_EVERY: std::time::Duration = DOING_PUSH_EVERY;

/// Numbers each store of a session's live fields in this process, so dropping a session's entry clears only what that
/// entry stored, not what a newer one has since (ADR 38).
static LIVE_VERSION: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

/// What of a session's live fields was last stored, when, and under which version.
#[derive(Default)]
struct StoredLive {
    fields: Option<crate::db::LiveFields>,
    at: Option<tokio::time::Instant>,
    version: Option<i64>,
}

/// What came of storing a session's live fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stored {
    /// They hadn't changed since they were last stored.
    Unchanged,
    /// They changed, and are stored now.
    Written,
    /// They changed, but were stored too recently to store again for this long, or storing them failed.
    Due(std::time::Duration),
}

impl Live {
    /// What only this hub knows of the session, as every replica's reads of it serve it (ADR 38).
    fn fields(&self) -> crate::db::LiveFields {
        // The queue is taken in many places, not all of which tell the UIs; read it here when it's free, and
        // otherwise go by what was last read.
        if let Ok(state) = self.state.try_lock() {
            *self.queued.lock().expect("hub lock") = waiting_behind(&state.queue);
        }
        let (questions, permissions) = *self.asks.lock().expect("hub lock");
        let commands = self.commands.lock().expect("hub lock").clone();
        crate::db::LiveFields {
            questions,
            permissions,
            commands: commands.as_ref().map(|c| c.running),
            command_lines: commands.map(|c| c.lines).unwrap_or_default(),
            doing: self
                .doing
                .lock()
                .expect("hub lock")
                .as_ref()
                .map(Doing::to_api),
            queued: *self.queued.lock().expect("hub lock"),
            heard_at: self.heard_shown.lock().expect("hub lock").map(event_time),
        }
    }

    /// Notes that the agent was heard from, or its turn started or carried on, at `now`, for `Session::heard_at`.
    /// Says whether that changes what its UIs were given, which it does at a turn's start (`turn`) and otherwise once
    /// that is [`HEARD_SHOWN_EVERY`] old.
    fn heard(&self, now: DateTime<Utc>, turn: bool) -> bool {
        let mut shown = self.heard_shown.lock().expect("hub lock");
        if !turn && shown.is_some_and(|at| now - at < HEARD_SHOWN_EVERY) {
            return false;
        }
        *shown = Some(now);
        true
    }

    /// Stores the session's live fields for every replica's reads (ADR 38) if they changed, at most once every
    /// [`LIVE_STORE_EVERY`].
    async fn store(&self, store: &dyn SessionStore, replica: Option<Uuid>) -> Stored {
        let mut stored = self.stored.lock().await;
        let fields = self.fields();
        if stored.fields.as_ref() == Some(&fields) {
            return Stored::Unchanged;
        }
        let now = tokio::time::Instant::now();
        if let Some(next) = stored.at.map(|at| at + LIVE_STORE_EVERY)
            && next > now
        {
            return Stored::Due(next - now);
        }
        let version = LIVE_VERSION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match store.set_live(self.id, replica, version, &fields).await {
            Ok(()) => {
                *stored = StoredLive {
                    fields: Some(fields),
                    at: Some(now),
                    version: Some(version),
                };
                Stored::Written
            }
            Err(e) => {
                tracing::warn!(session = %self.id, error = %e, "storing the session's live fields");
                Stored::Due(LIVE_STORE_EVERY)
            }
        }
    }
}

impl Doing {
    /// What the agent is doing after `update`, from what it was doing; `None` when the update changes nothing.
    fn after(was: Option<&Doing>, update: &Value, now: DateTime<Utc>) -> Option<Doing> {
        let title = update["title"].as_str().map(str::trim).unwrap_or_default();
        match update["sessionUpdate"].as_str()? {
            "tool_call" if !title.is_empty() => Some(Doing {
                kind: DoingKind::Tool,
                text: title.to_owned(),
                at: now,
                tool: update["toolCallId"].as_str().map(str::to_owned),
                message: None,
                ended: false,
            }),
            "tool_call_update"
                if !title.is_empty()
                    && was.is_some_and(|was| {
                        was.tool.is_some()
                            && was.tool.as_deref() == update["toolCallId"].as_str()
                            && was.text != title
                    }) =>
            {
                Some(Doing {
                    text: title.to_owned(),
                    at: now,
                    ..was?.clone()
                })
            }
            "agent_message_chunk" => {
                let chunk = update["content"]["text"].as_str().unwrap_or_default();
                let message = update["messageId"].as_str().map(str::to_owned);
                match was {
                    Some(was)
                        if was.kind == DoingKind::Message
                            && !was.ended
                            && was.message == message =>
                    {
                        if was.text.chars().count() >= DOING_MESSAGE_CHARS || chunk.is_empty() {
                            return None;
                        }
                        let text: String = was
                            .text
                            .chars()
                            .chain(chunk.chars())
                            .take(DOING_MESSAGE_CHARS)
                            .collect();
                        Some(Doing {
                            text,
                            at: now,
                            ..was.clone()
                        })
                    }
                    _ if chunk.trim().is_empty() => None,
                    _ => Some(Doing {
                        kind: DoingKind::Message,
                        text: chunk
                            .trim_start()
                            .chars()
                            .take(DOING_MESSAGE_CHARS)
                            .collect(),
                        at: now,
                        tool: None,
                        message,
                        ended: false,
                    }),
                }
            }
            _ => None,
        }
    }

    fn to_api(&self) -> sloppod_protocol::api::Doing {
        sloppod_protocol::api::Doing {
            kind: self.kind,
            text: self.text.trim_end().to_owned(),
            at: event_time(self.at),
        }
    }
}

/// How much of the plan's entry in progress the session keeps, in characters.
const PLAN_STEP_CHARS: usize = 200;

/// How far along the plan in an ACP `plan` update is (ADR 35); `None` for one with no entries, which clears it.
pub fn plan_progress(update: &Value) -> Option<sloppod_protocol::api::PlanProgress> {
    let entries = update["entries"].as_array().filter(|e| !e.is_empty())?;
    let with = |status: &'static str| entries.iter().filter(move |e| e["status"] == status);
    Some(sloppod_protocol::api::PlanProgress {
        done: with("completed").count(),
        total: entries.len(),
        current: with("in_progress")
            .find_map(|e| e["content"].as_str())
            .map(|c| c.trim().chars().take(PLAN_STEP_CHARS).collect()),
    })
}

/// What `run_queued` does with its batch.
enum Start {
    /// Runs it on the agent it was taken for, in this agent session.
    Run(String, Vec<Queued>),
    /// The session was stopped: its callers get an error.
    Stopped(Vec<Queued>),
    /// Back in the queue, and run on a newer agent that was up and idle.
    Requeued(Option<(Arc<AgentConn>, Vec<Queued>, Option<Uuid>)>),
    /// The first message couldn't be marked as taken, so running it could run it twice: nothing runs, its callers
    /// get an error, and the first message stays stored for the agent's next start.
    Failed(Vec<Queued>),
    /// Someone stopped the first message's turn before it was sent: it isn't sent, and ends stopped. What was
    /// queued behind it, taken to run next as after any turn.
    Cancelled(Vec<Queued>, Option<(Vec<Queued>, Option<Uuid>)>),
}

/// What a park checks first ([`Hub::park`], [`Hub::park_quiet`], [`Hub::park_idle`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quiet {
    /// Nothing: it parks between turns.
    No,
    /// That nothing is going on.
    Yes,
    /// That nothing is going on, but for an `ask_user` question open in a session that isn't a sub-session.
    PastQuestions,
}

/// Why a session couldn't be parked.
#[derive(Debug, thiserror::Error)]
pub enum ParkError {
    #[error("the session is in a turn; stop it or let it finish before parking")]
    InTurn,
    #[error("the session is stopped")]
    Stopped,
    /// It woke before what was to be done while it's parked was done, such as asking for its archive.
    #[error("the session woke before its archive was asked for; try again")]
    Woke,
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

/// What a parked session is woken for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeFor {
    /// A message queued for it, which runs once its agent is up.
    Message,
    /// News it has to act on (#539): it parks again once it has dealt with it, if it raised nothing for the user.
    News,
    /// News it has to act on about its own work (`Queued::own_work`): woken as for [`WakeFor::News`], and also when
    /// it's held after its autopilot run (ADR 32's note of 2026-12-10).
    OwnWork,
    /// Its wait for a usage limit ended: at the reset, at a timed probe of a limit with no known reset, or moved to now
    /// (a steer, a quota report). Woken as for a message, told apart only in what the wake is logged as.
    LimitReset,
}

/// Brings a parked session back; the runtime's is `lifecycle::wake`, or `lifecycle::wake_for_news` for news, which
/// leave other sessions alone.
pub type Waker = Arc<
    dyn Fn(Uuid, WakeFor) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync,
>;

/// Called when a turn the hub sent ends well, e.g. to check what it ended on (ADR 26).
pub type TurnEnded = Arc<dyn Fn(Uuid) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Called with the error of each turn the hub sent that failed, e.g. to keep that the model's provider refused the
/// account it was sent with.
pub type TurnFailed =
    Arc<dyn Fn(Uuid, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Called with each `usage_update` an agent sends, e.g. to keep the rate limits it reports (#140).
pub type UsageSeen =
    Arc<dyn Fn(Uuid, Value) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Called when a session's turn hits its usage limit, with the reset its error named, to keep what depends on it (a
/// review round's pause); says whether the session carries on with another account (#252) or waits, and until when,
/// if that's known (#140's quotas).
pub type LimitHit = Arc<
    dyn Fn(Uuid, Option<DateTime<Utc>>) -> Pin<Box<dyn Future<Output = limits::Next> + Send>>
        + Send
        + Sync,
>;

/// Called when the hub's cancel of a turn that went silent after its last model call (#633) is `answered`, the turn
/// having ended with it, or still `unanswered` after [`CANCEL_ANSWERED_WITHIN`]; with how long it was silent.
pub type ForceSettled = Arc<dyn Fn(Uuid, std::time::Duration, &'static str) + Send + Sync>;

/// How long the hub waits for an agent to answer the cancel of a silent turn before reporting it unanswered (#633).
pub const CANCEL_ANSWERED_WITHIN: std::time::Duration = std::time::Duration::from_secs(60);

/// What an agent's update says of its turn going silent after its last model call (#633).
#[derive(Debug, PartialEq, Eq)]
enum Silence {
    /// A model cycle ended: claude-agent-acp sends a `usage_update` with the cost for each of Claude Code's results.
    Starts,
    /// Work goes on.
    Ends,
    /// Bookkeeping that says nothing either way: usage without a cost (the context's size mid-stream, a rate limit),
    /// a new title.
    Neither,
}

impl Silence {
    fn of(update: &Value) -> Self {
        match update["sessionUpdate"].as_str() {
            Some("usage_update") if update.get("cost").is_some_and(|c| !c.is_null()) => {
                Silence::Starts
            }
            Some("usage_update" | "session_info_update") => Silence::Neither,
            _ => Silence::Ends,
        }
    }
}

/// Says on a turn's trace how it ended.
fn trace_end(
    trace: &mut crate::traces::Turn,
    result: &Result<Value, RpcError>,
    end: &TurnEnd,
    forced: bool,
) {
    match end {
        _ if matches!(result, Err(e) if e.is_disconnected()) => trace.end("disconnected", None),
        TurnEnd::Ended if forced => trace.end("force_settled", None),
        TurnEnd::Ended => trace.end("ended", None),
        TurnEnd::Cancelled => trace.end("cancelled", None),
        TurnEnd::Limited(_) => trace.end("limited", None),
        TurnEnd::Failed(error) => trace.end("failed", Some(error)),
    }
}

/// Whether an update shows the agent at work, rather than its bookkeeping (its commands, mode, title or usage).
fn works(update: &Value) -> bool {
    matches!(
        update["sessionUpdate"].as_str(),
        Some(
            "user_message_chunk"
                | "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
                | "plan"
                | "compaction_update"
        )
    )
}

/// What started the work a result ends, as Claude Code tells it (`_claude/origin`): e.g. `task-notification`, or
/// `task-notification/scheduled-trigger` for one that delivers a prompt.
fn origin(update: &Value) -> Option<String> {
    let origin = &update["_meta"]["_claude/origin"];
    let kind = origin["kind"].as_str()?;
    Some(match origin["subkind"].as_str() {
        Some(subkind) => format!("{kind}/{subkind}"),
        None => kind.to_owned(),
    })
}

/// Whether this replica acts as an owner of sessions (ADR 38): not while it has stepped down, until it writes its
/// heartbeat again.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Ownership {
    stepped_down: bool,
    /// How many times it stepped down: a claim that started before one installs nothing.
    generation: u64,
    /// It's draining (ADR 38, "Deploys"): it claims nothing more while it hands off what it owns.
    draining: bool,
}

pub struct Hub {
    pub(crate) store: Arc<dyn SessionStore>,
    /// Why the cluster can't place each session pod it can't place, in words (`room::check`).
    unschedulable: StdMutex<HashMap<Uuid, String>>,
    waker: StdMutex<Option<Waker>>,
    /// The proposal kinds, for the summary each proposal goes out with.
    proposal_kinds: StdMutex<Option<crate::proposal_kinds::ProposalKinds>>,
    turn_ended: StdMutex<Option<TurnEnded>>,
    turn_failed: StdMutex<Option<TurnFailed>>,
    usage_seen: StdMutex<Option<UsageSeen>>,
    /// How long a turn may stay silent after its last model call before the hub cancels it (#633); `None` never does.
    settle_silent_after: StdMutex<Option<std::time::Duration>>,
    force_settled: StdMutex<Option<ForceSettled>>,
    sessions: StdMutex<HashMap<Uuid, Arc<Live>>>,
    /// Sessions whose stored state their entry has yet to load (ADR 38): those whose entry this replica dropped as it
    /// lost their lease, and those whose entry a claim is making. Their entry writes nothing until it has loaded it
    /// ([`Hub::claim`]).
    unloaded: StdMutex<std::collections::HashSet<Uuid>>,
    /// Whether this replica stepped down, and how many times it has.
    ownership: StdMutex<Ownership>,
    agent_capabilities: StdMutex<Option<Value>>,
    /// The time the tests say it is, instead of the clock's.
    now: StdMutex<Option<DateTime<Utc>>>,
    limit_hit: StdMutex<Option<LimitHit>>,
    /// Where uploaded files wait until the session's supervisor has written them (ADR 34); none in some tests.
    pub(crate) blobs: StdMutex<Option<Arc<dyn BlobStore>>>,
    /// The runtime's traces (#487): each turn is one.
    traces: StdMutex<crate::traces::Traces>,
    /// Sessions whose `waiting`, phase or the like changed, for the owner's UIs: each connection reads the session
    /// and pushes it (#368). Only the id travels, so it can be sent from anywhere, sync or not.
    /// This process as one of the runtime's replicas (ADR 38), which the live fields it stores are good for as long
    /// as it lives; `None` (tests) stores them with no replica, good for as long as they're there.
    replica: StdMutex<Option<Uuid>>,
    /// How calls reach the replica that owns a session, when that's another (ADR 38); `None` runs every call here.
    pub(crate) peers: StdMutex<Option<crate::handle::Peers>>,
    /// Sessions whose supervisor linked here with its agent running, which the link is taking over ([`Hub::adopting`]),
    /// by how many links are.
    adopting: StdMutex<HashMap<Uuid, usize>>,
    /// What dropped entries stored of their sessions' live fields that's still to be cleared, by the version they last
    /// stored ([`Hub::drop_quiet`]).
    uncleared: Arc<StdMutex<HashMap<Uuid, i64>>>,
    touched: broadcast::Sender<Uuid>,
    /// Sessions whose lease a replica claimed, this one or another (ADR 38): a UI's subscription follows the owner.
    claims: broadcast::Sender<Uuid>,
    /// Each time this replica steps down ([`Hub::step_down`]): its UIs' connections close.
    step_downs: broadcast::Sender<()>,
    /// Whether this replica, draining, has closed its UIs' connections and takes no more ([`Hub::go_away`]).
    going_away: tokio::sync::watch::Sender<bool>,
    /// Work that may claim sessions, which the hub lets finish before it drains ([`Hub::hold_off_drain`]): whether it takes any
    /// more, and how much is under way.
    holds: tokio::sync::watch::Sender<(bool, usize)>,
    /// Where `touched` sessions go for the other replicas' UIs (ADR 38).
    fanout: StdMutex<Outbox>,
    /// Hold a turn just before it starts, and just before it's sent, until released; for tests of a link going
    /// meanwhile.
    #[cfg(test)]
    pub start_gate: Gate,
    #[cfg(test)]
    pub send_gate: Gate,
    /// Holds a turn the agent has answered before it stores how it ended; for tests of a hand-off meanwhile.
    #[cfg(test)]
    pub answer_gate: Gate,
}

/// See `Hub::start_gate` and `Hub::send_gate`.
#[cfg(test)]
#[derive(Default)]
pub struct Gate {
    pub on: std::sync::atomic::AtomicBool,
    pub reached: Notify,
    pub released: Notify,
}

#[cfg(test)]
impl Gate {
    async fn pass(&self) {
        if self.on.load(std::sync::atomic::Ordering::SeqCst) {
            self.reached.notify_one();
            self.released.notified().await;
        }
    }
}

/// What a write of a session's state comes back with once this replica no longer owns the session (ADR 38).
fn not_owner() -> sqlx::Error {
    sqlx::Error::Protocol("this runtime replica no longer owns the session".into())
}

/// What a claim comes back with while this replica has stepped down (ADR 38).
fn stepped_down() -> sqlx::Error {
    sqlx::Error::Protocol(
        "this runtime replica has stepped down until it can write its heartbeat".into(),
    )
}

/// What a prompt comes back with when this replica can't keep it: it stepped down, or no longer owns the session.
fn not_admitted() -> RpcError {
    RpcError::of(
        ErrorKind::Conflict,
        "this runtime replica can't keep the message now; send it again",
    )
}

fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// [`Hub::trace_question`]'s span, from `asked` to `closed`.
pub fn question_span(
    asked: DateTime<Utc>,
    closed: DateTime<Utc>,
    how: &str,
) -> crate::traces::Written {
    let end = match how {
        "accept" => "answered",
        "decline" => "declined",
        "cancel" => "cancelled",
        other => other,
    };
    crate::traces::Written::new("sloppod.question", asked, closed)
        .attribute("sloppod.question.end", end.to_owned())
}

/// When an event was recorded, as a UI is told (`_meta.sloppod.at`).
pub fn event_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// An update as the log has it: with its seq, in `_meta.sloppod.seq`, which is what a UI reports as how far it has read
/// (#48), and when it was recorded, in `_meta.sloppod.at`.
pub fn session_update_at(session: Uuid, seq: i64, at: DateTime<Utc>, update: &Value) -> Value {
    notification(
        "session/update",
        json!({"sessionId": session, "update": update, "_meta": {"sloppod": {"seq": seq, "at": event_time(at)}}}),
    )
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Replay {
    pub agent_state: Value,
    /// Open permission requests and questions: id, method, params.
    pub permissions: Vec<(u64, String, Value)>,
    /// The `_sloppod/queue` notification for messages waiting for the running turn to end.
    pub queue: Value,
}

impl Hub {
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self {
            store,
            unschedulable: StdMutex::default(),
            waker: StdMutex::default(),
            proposal_kinds: StdMutex::default(),
            turn_ended: StdMutex::default(),
            turn_failed: StdMutex::default(),
            usage_seen: StdMutex::default(),
            settle_silent_after: StdMutex::default(),
            force_settled: StdMutex::default(),
            sessions: StdMutex::default(),
            unloaded: StdMutex::default(),
            ownership: StdMutex::default(),
            agent_capabilities: StdMutex::default(),
            limit_hit: StdMutex::default(),
            blobs: StdMutex::default(),
            traces: StdMutex::default(),
            touched: broadcast::channel(256).0,
            claims: broadcast::channel(256).0,
            step_downs: broadcast::channel(1).0,
            going_away: tokio::sync::watch::channel(false).0,
            holds: tokio::sync::watch::channel((false, 0)).0,
            fanout: StdMutex::default(),
            replica: StdMutex::default(),
            peers: StdMutex::default(),
            adopting: StdMutex::default(),
            uncleared: Arc::default(),
            now: StdMutex::default(),
            #[cfg(test)]
            start_gate: Gate::default(),
            #[cfg(test)]
            send_gate: Gate::default(),
            #[cfg(test)]
            answer_gate: Gate::default(),
        }
    }

    /// Says which of the runtime's replicas this hub is (ADR 38), for the live fields it stores.
    pub fn set_replica(&self, replica: Uuid) {
        *self.replica.lock().expect("hub lock") = Some(replica);
    }

    /// What only this hub knows of the session now, before it's stored.
    #[cfg(test)]
    pub fn live_fields(&self, id: Uuid) -> crate::db::LiveFields {
        self.live(id).fields()
    }

    pub(crate) fn replica(&self) -> Option<Uuid> {
        *self.replica.lock().expect("hub lock")
    }

    /// Stores the session's live fields for every replica's reads (ADR 38), or, when they were stored too recently,
    /// has them stored and pushed in a moment.
    async fn store_live(&self, id: Uuid) -> Stored {
        // Only the owner knows them: another replica's entry, made by a read, would store empty fields over the owner's.
        if !self.owns(id).await {
            return Stored::Unchanged;
        }
        let live = self.live(id);
        let stored = live.store(&*self.store, self.replica()).await;
        if let Stored::Due(_) = stored {
            self.push_soon(id);
        }
        stored
    }

    fn now(&self) -> DateTime<Utc> {
        self.now.lock().expect("hub lock").unwrap_or_else(Utc::now)
    }

    #[cfg(test)]
    pub fn set_now(&self, now: DateTime<Utc>) {
        *self.now.lock().expect("hub lock") = Some(now);
    }

    fn heard_from_agent(&self, id: Uuid) {
        let live = self.live(id);
        let now = self.now();
        *live.heard_at.lock().expect("hub lock") = Some(now);
        if live.heard(now, false) {
            self.push_soon(id);
        }
    }

    /// Takes back the session's declaration that it's done (`finish_session`): whatever reaches the agent after it may
    /// be more work, so it settles only once the agent declares it done again. Gives the note telling the agent so, to
    /// lead what reaches it, when there was a declaration to take back.
    async fn unfinish(&self, id: Uuid) -> Option<Value> {
        match self.store.unfinish(id).await {
            Ok(true) => {
                self.broadcast_session(id).await;
                Some(json!({"type": "text", "text": FINISH_TAKEN_BACK}))
            }
            Ok(false) => None,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "taking back a session's finish");
                None
            }
        }
    }

    /// Tells the agent, with whatever reaches it next, that its `finish_session` was taken back by something other
    /// than a prompt or steer: the owner waking the session, which took it back itself.
    pub async fn note_finish_taken_back(self: &Arc<Self>, id: Uuid) {
        self.add_riding_line(id, FINISH_TAKEN_BACK).await;
    }

    /// `blocks` as the agent gets them: after a gap, and always for a notice, led by a line with the time; then the
    /// `riding` notes given, which lead this prompt and are told with it (#462).
    async fn with_time(
        &self,
        id: Uuid,
        blocks: Vec<Value>,
        notice: bool,
        riding: Vec<Value>,
    ) -> Vec<Value> {
        let heard_at = self.heard_at(id).await;
        let zone = match self.store.get_session(id).await {
            Ok(Some(row)) => self.store.owner_zone(&row.owner).await,
            Ok(None) => Ok(chrono_tz::UTC),
            Err(e) => Err(e),
        }
        .unwrap_or_else(|e| {
            tracing::warn!(session = %id, error = %e, "reading the owner's timezone");
            chrono_tz::UTC
        });
        time_line(self.now(), heard_at, notice, zone)
            .map(|line| json!({"type": "text", "text": line}))
            .into_iter()
            .chain(riding)
            .chain(blocks)
            .collect()
    }

    /// Takes the queue's riding notes (#462, #539) for the prompt about to be sent: they're told once, and what is
    /// being sent is where they go. Nothing if there are none.
    async fn take_riding_notes(&self, id: Uuid) -> Vec<Value> {
        let live = self.live(id);
        let mut state = live.state.lock().await;
        if !state.queue.iter().any(|q| q.ride_along) {
            return Vec::new();
        }
        let (notes, rest): (Vec<Queued>, Vec<Queued>) = std::mem::take(&mut state.queue)
            .into_iter()
            .partition(|q| q.ride_along);
        state.queue = rest;
        self.save_queue(id, &state).await;
        notes.into_iter().flat_map(|q| q.blocks).collect()
    }

    /// Puts riding notes back at the front of the queue: the prompt they were taken for wasn't sent after all, so they
    /// wait for the next one that is.
    async fn return_riding_notes(&self, id: Uuid, notes: Vec<Value>) {
        if notes.is_empty() {
            return;
        }
        let live = self.live(id);
        let mut state = live.state.lock().await;
        state.queue.insert(
            0,
            Queued {
                id: None,
                blocks: notes,
                notice: false,
                ride_along: true,
                own_work: false,
                reply: None,
                edits: None,
                trace: None,
                seq: 0,
            },
        );
        self.save_queue(id, &state).await;
    }

    pub fn set_proposal_kinds(&self, kinds: crate::proposal_kinds::ProposalKinds) {
        *self.proposal_kinds.lock().expect("hub lock") = Some(kinds);
    }

    pub fn set_waker(&self, waker: Waker) {
        *self.waker.lock().unwrap() = Some(waker);
    }

    pub fn set_turn_ended(&self, turn_ended: TurnEnded) {
        *self.turn_ended.lock().unwrap() = Some(turn_ended);
    }

    pub fn set_turn_failed(&self, turn_failed: TurnFailed) {
        *self.turn_failed.lock().unwrap() = Some(turn_failed);
    }

    pub fn set_usage_seen(&self, usage_seen: UsageSeen) {
        *self.usage_seen.lock().unwrap() = Some(usage_seen);
    }

    /// Settles a turn that stays silent for `after` once its last model call ended (#633), and calls `settled` when it
    /// does; `None` never does.
    pub fn set_settle_silent_after(
        &self,
        after: Option<std::time::Duration>,
        settled: Option<ForceSettled>,
    ) {
        *self.settle_silent_after.lock().unwrap() = after;
        *self.force_settled.lock().unwrap() = settled;
    }

    /// Tells the other replicas, through `outbox`, of the sessions that change here (ADR 38).
    pub fn set_fanout(&self, outbox: Outbox) {
        *self.fanout.lock().unwrap() = outbox;
    }

    /// Tells the UIs here and on the other replicas that the session changed.
    fn touch(&self, id: Uuid) {
        let _ = self.touched.send(id);
        self.fanout.lock().unwrap().send(Signal::Session { id });
    }

    /// Tells the UIs here that the session changed, as another replica said it did.
    pub fn touched_elsewhere(&self, id: Uuid) {
        let _ = self.touched.send(id);
    }

    /// Sessions whose lease a replica claims from now on, this one or another ([`Hub::claimed_elsewhere`]).
    pub fn claims(&self) -> broadcast::Receiver<Uuid> {
        self.claims.subscribe()
    }

    /// Another replica claimed session `id`'s lease, as its signal says (ADR 38).
    pub fn claimed_elsewhere(&self, id: Uuid) {
        let _ = self.claims.send(id);
    }

    /// Tells this replica's UIs and the other replicas' that this one claimed session `id` (ADR 38, "/acp").
    fn announce_claim(&self, id: Uuid) {
        let _ = self.claims.send(id);
        self.fanout
            .lock()
            .unwrap()
            .send(Signal::Claimed { session: id });
    }

    /// Each time this replica steps down from now on, whether or not it has recovered since.
    pub fn step_downs(&self) -> broadcast::Receiver<()> {
        self.step_downs.subscribe()
    }

    /// Whether this replica has stepped down from owning sessions ([`Hub::step_down`]).
    pub fn stepped_down(&self) -> bool {
        self.ownership.lock().expect("hub lock").stepped_down
    }

    pub fn set_traces(&self, traces: crate::traces::Traces) {
        *self.traces.lock().unwrap() = traces;
    }

    pub fn traces(&self) -> crate::traces::Traces {
        self.traces.lock().unwrap().clone()
    }

    pub fn set_blobs(&self, blobs: Arc<dyn BlobStore>) {
        *self.blobs.lock().expect("hub lock") = Some(blobs);
    }

    pub fn set_limit_hit(&self, limit_hit: LimitHit) {
        *self.limit_hit.lock().unwrap() = Some(limit_hit);
    }

    /// The session's agent, if it's up.
    /// Asks the session's supervisor for a fresh launch now, if its agent isn't up and preparing the pod waits to try
    /// again after it failed: e.g. as its grants changed, which the launch it has doesn't have.
    pub async fn retry_launch(&self, id: Uuid) {
        if let Some(agent) = &self.live(id).state.lock().await.agent {
            agent.retry_launch();
        }
    }

    pub async fn agent(&self, id: Uuid) -> Option<Arc<AgentConn>> {
        self.agent_for(id).await.ok().map(|(agent, _)| agent)
    }

    /// Wakes the session if it's parked, after any park in progress, so a message queued for an absent agent
    /// can't be left waiting on a parked session.
    async fn wake_for_message(&self, id: Uuid) -> Result<(), RpcError> {
        self.wake_queued_for(id, WakeFor::Message).await
    }

    async fn wake_queued_for(&self, id: Uuid, why: WakeFor) -> Result<(), RpcError> {
        let waker = self.waker.lock().unwrap().clone();
        match waker {
            Some(waker) => waker(id, why).await.map_err(|e| {
                tracing::error!(session = %id, error = ?e, "waking a session for a message");
                RpcError::of(
                    ErrorKind::Internal,
                    "couldn't wake the session; the message stays queued",
                )
            }),
            None => Ok(()),
        }
    }

    /// Wakes the session, in the background, if it's parked, for news queued for it (#539). A wake that fails, as
    /// placing its pod can for the moment, is tried again with backoff while news it has to act on waits for an absent
    /// agent; the waker asks each time whether the session may still wake (its hold, its archive). Retrying stops
    /// once tries have failed the same way for [`NEWS_RETRY_SAME_FOR`].
    fn wake_for_news(self: &Arc<Self>, id: Uuid, why: WakeFor) {
        let Some(waker) = self.waker.lock().unwrap().clone() else {
            return;
        };
        let hub = Arc::downgrade(self);
        tokio::spawn(async move {
            let Err(e) = waker(id, why).await else {
                return;
            };
            tracing::warn!(session = %id, error = %e, "waking a session for news; it stays queued, and is tried again");
            let live = || hub.upgrade().and_then(|hub| hub.existing(id));
            {
                let Some(entry) = live() else {
                    return;
                };
                let mut retry = entry.news_retry.lock().expect("hub lock");
                if retry.running {
                    retry.failed = true;
                    return;
                }
                retry.running = true;
            }
            let mut wait = NEWS_RETRY_FIRST;
            let mut pause = true;
            // The failure the last try ended in, and since when tries have failed that way.
            let mut failure = (format!("{e:#}"), tokio::time::Instant::now());
            loop {
                if pause {
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(NEWS_RETRY_MOST);
                }
                let Some(entry) = live() else {
                    return;
                };
                entry.news_retry.lock().expect("hub lock").failed = false;
                let why = {
                    let state = entry.state.lock().await;
                    let absent = !state.stopped && state.agent.is_none() && !state.held_for_limit();
                    absent.then(|| news_waiting(&state.queue)).flatten()
                };
                drop(entry);
                let woke = match why {
                    Some(why) => waker(id, why).await.inspect_err(|e| {
                        tracing::warn!(session = %id, error = %e, retry_in = ?wait, "waking a session for news again");
                    }),
                    None => Ok(()),
                };
                if let Err(e) = &woke {
                    let now = format!("{e:#}");
                    if failure.0 != now {
                        failure = (now, tokio::time::Instant::now());
                    }
                    if failure.1.elapsed() >= NEWS_RETRY_SAME_FOR {
                        let Some(entry) = live() else {
                            return;
                        };
                        let mut retry = entry.news_retry.lock().expect("hub lock");
                        // A newer wake failed meanwhile, maybe otherwise and for other news: that one is tried.
                        if std::mem::take(&mut retry.failed) {
                            failure.1 = tokio::time::Instant::now();
                            pause = false;
                            continue;
                        }
                        tracing::warn!(session = %id, error = %e, "giving up waking a session for news: it has failed the same way for an hour");
                        retry.running = false;
                        return;
                    }
                    pause = true;
                    continue;
                }
                let Some(entry) = live() else {
                    return;
                };
                let mut retry = entry.news_retry.lock().expect("hub lock");
                // Another wake failed meanwhile, for news this one may not have woken it for: look again now.
                if std::mem::take(&mut retry.failed) {
                    pause = false;
                    continue;
                }
                retry.running = false;
                return;
            }
        });
    }

    pub fn live(&self, id: Uuid) -> Arc<Live> {
        self.entry(id).0
    }

    /// The hub's entry for session `id`, if it has one.
    fn existing(&self, id: Uuid) -> Option<Arc<Live>> {
        self.sessions.lock().expect("hub lock").get(&id).cloned()
    }

    /// The hub's entry for session `id`, and whether it was made now.
    fn entry(&self, id: Uuid) -> (Arc<Live>, bool) {
        let mut sessions = self.sessions.lock().expect("hub lock");
        let mut new = false;
        let live = sessions
            .entry(id)
            .or_insert_with(|| {
                new = true;
                let lease = LeaseCell::default();
                Arc::new(Live {
                    id,
                    lease: lease.clone(),
                    loading: Mutex::default(),
                    events: StdMutex::default(),
                    quiet_since: StdMutex::default(),
                    state: Mutex::new(LiveState {
                        lease,
                        next_permission: first_permission(),
                        ..LiveState::default()
                    }),
                    transition: Mutex::default(),
                    switching: Mutex::default(),
                    recording: Mutex::default(),
                    reports: Mutex::default(),
                    delivering: Mutex::default(),
                    turning: Default::default(),
                    boundary: Notify::new(),
                    heard_at: StdMutex::default(),
                    heard_shown: StdMutex::default(),
                    commands: StdMutex::default(),
                    commands_asked: StdMutex::default(),
                    asks: StdMutex::default(),
                    doing: StdMutex::default(),
                    queued: StdMutex::default(),
                    push_due: Default::default(),
                    stored: Mutex::default(),
                    container_end_told: StdMutex::default(),
                    news_retry: Default::default(),
                })
            })
            .clone();
        (live, new)
    }

    /// The lease a write of session `id`'s state goes under (ADR 38), claiming it first if the entry whose `lease` it is
    /// hasn't yet; `None` for a hub that isn't one of the runtime's replicas (tests), whose writes aren't fenced. A
    /// session whose stored state its entry has yet to load ([`Hub::claim`]) is written only by the load. An entry that
    /// hasn't claimed the session doesn't take it over from another live replica that holds it, or it would write over
    /// what that one keeps: the write fails with [`OWNED_ELSEWHERE`](crate::handle::OWNED_ELSEWHERE). A call that means
    /// to change the session goes to its owner ([`Hub::handle`]); only a supervisor's link takes it over ([`Hub::claim`]).
    async fn fence(&self, id: Uuid, lease: &Mutex<Lease>) -> Result<Option<Fence>, Unfenced> {
        self.fence_taking(id, lease, Taking::No).await
    }

    /// [`Hub::fence`], taking the session over from another live replica that holds it as `take_over` allows, else
    /// failing with [`OWNED_ELSEWHERE`](crate::handle::OWNED_ELSEWHERE).
    async fn fence_taking(
        &self,
        id: Uuid,
        lease: &Mutex<Lease>,
        take_over: Taking,
    ) -> Result<Option<Fence>, Unfenced> {
        let Some(replica) = self.replica() else {
            return Ok(None);
        };
        let loading = LOADING.try_with(|loading| *loading == id).unwrap_or(false);
        if !loading && self.unloaded.lock().expect("hub lock").contains(&id) {
            return Err(Unfenced::Failed(sqlx::Error::Protocol(
                "the session's state is to be loaded again before it's written".into(),
            )));
        }
        let mut lease = lease.lock().await;
        match *lease {
            Lease::Held(epoch) => Ok(Some(Fence { replica, epoch })),
            Lease::Suspended(_) => {
                self.reclaim(id, &mut lease)
                    .await
                    .map_err(Unfenced::Failed)?;
                match *lease {
                    Lease::Held(epoch) => Ok(Some(Fence { replica, epoch })),
                    Lease::Lost => Err(Unfenced::Lost),
                    _ => Err(Unfenced::Failed(stepped_down())),
                }
            }
            Lease::Lost => Err(Unfenced::Lost),
            Lease::Unclaimed => {
                let before = self.owning().map_err(Unfenced::Failed)?;
                let epoch = self
                    .claim_lease(id, replica, take_over)
                    .await
                    .map_err(Unfenced::Failed)?;
                // Stepping down meanwhile suspended the entries' leases it could; this claim installs nothing, and the
                // lease it took lapses or is claimed again at a newer epoch.
                if self.owning().ok() != Some(before) {
                    // One that started to drain meanwhile lets it go at once, or nobody else could claim the session
                    // until it's gone: it hands off only the leases its entries hold.
                    if self.draining() {
                        let fence = Fence { replica, epoch };
                        if let Err(e) = self.store.release_session(id, fence).await {
                            tracing::warn!(session = %id, error = %e, "releasing a lease claimed as the replica started to drain");
                        }
                    }
                    return Err(Unfenced::Failed(stepped_down()));
                }
                *lease = Lease::Held(epoch);
                self.announce_claim(id);
                Ok(Some(Fence { replica, epoch }))
            }
        }
    }

    /// Claims session `id` again, as an entry whose lease `lease` was suspended by a step-down that's over (ADR 38): under
    /// a new epoch if nobody claimed it since (a lease dropped as this replica's heartbeat came back late is no other
    /// claim), else the lease is lost and the caller drops the entry. A lease that isn't suspended, or a replica still
    /// stepped down, is left as it is, as is one this replica stepped down again during.
    async fn reclaim(&self, id: Uuid, lease: &mut Lease) -> sqlx::Result<()> {
        let (Lease::Suspended(epoch), Some(replica)) = (*lease, self.replica()) else {
            return Ok(());
        };
        let before = self.owning()?;
        *lease = match self
            .store
            .reclaim_session(id, Fence { replica, epoch })
            .await?
        {
            Some(epoch) if self.owning().ok() == Some(before) => {
                // Edges that followed the session elsewhere meanwhile come back to it here.
                self.announce_claim(id);
                Lease::Held(epoch)
            }
            Some(epoch) => Lease::Suspended(epoch),
            None => Lease::Lost,
        };
        Ok(())
    }

    /// How many times this replica has stepped down, while it isn't stepped down now; an error while it is, or while it drains.
    fn owning(&self) -> sqlx::Result<u64> {
        let ownership = *self.ownership.lock().expect("hub lock");
        if ownership.stepped_down {
            return Err(stepped_down());
        }
        if ownership.draining {
            return Err(sqlx::Error::Protocol(
                "this runtime replica is draining, and takes no session on".into(),
            ));
        }
        Ok(ownership.generation)
    }

    /// Claims session `id`'s lease for `replica`. If another live replica holds it, a call that found no owner
    /// ([`Hub::handle`]) fails with [`OWNED_ELSEWHERE`](crate::handle::OWNED_ELSEWHERE), to be forwarded to it instead;
    /// otherwise (`take_over`) the session is taken over, as a supervisor that can't be redirected is owned where it
    /// links. The one it took the session from finds its lease stale at its next write, and drops the session.
    async fn claim_lease(&self, id: Uuid, replica: Uuid, take_over: Taking) -> sqlx::Result<i64> {
        if let Some(epoch) = self.store.claim_session(id, replica).await? {
            return Ok(epoch);
        }
        let taken = match take_over {
            Taking::No => None,
            Taking::Any => Some(self.store.take_over_session(id, replica).await?),
            Taking::Unaddressed => self
                .store
                .take_over_unaddressed_session(id, replica)
                .await?
                .map(Some),
        };
        let Some(taken) = taken else {
            return Err(sqlx::Error::Protocol(crate::handle::OWNED_ELSEWHERE.into()));
        };
        let epoch = taken
            .ok_or_else(|| sqlx::Error::Protocol("this runtime replica counts as dead".into()))?;
        tracing::warn!(session = %id, epoch, "took the session over from another live runtime replica");
        Ok(epoch)
    }

    /// Makes a write of session `id`'s state under the lease in `lease` (ADR 38). A lease lost before the write, or
    /// found stale by it, is marked lost and drops the entry whose lease it is ([`Hub::lose`]), and the write comes
    /// back `Stale`.
    async fn fenced<T, F, Fut>(
        &self,
        id: Uuid,
        lease: &LeaseCell,
        write: F,
    ) -> sqlx::Result<Fenced<T>>
    where
        F: FnOnce(Option<Fence>) -> Fut,
        Fut: Future<Output = sqlx::Result<Fenced<T>>>,
    {
        let written = match self.fence(id, lease).await {
            Ok(fence) => write(fence).await,
            Err(Unfenced::Lost) => Ok(Fenced::Stale),
            Err(Unfenced::Failed(e)) => Err(e),
        };
        if let Ok(Fenced::Stale) = written {
            *lease.lock().await = Lease::Lost;
            self.lose(id, lease);
        }
        written
    }

    /// The entry whose lease `lease` is lost it (ADR 38): another replica claimed session `id` since. It writes nothing
    /// more and goes, if it's still the hub's entry for the session; its link closes, so its supervisor connects again
    /// and is owned where it lands, and its UIs' streams end, so they load the session again. The session's next entry
    /// loads what it left in the store before writing it.
    fn lose(&self, id: Uuid, lease: &LeaseCell) {
        let live = {
            let mut sessions = self.sessions.lock().expect("hub lock");
            match sessions.get(&id) {
                Some(live) if Arc::ptr_eq(&live.lease, lease) => sessions.remove(&id),
                _ => None,
            }
        };
        let Some(live) = live else {
            return;
        };
        tracing::warn!(session = %id, "another runtime replica owns the session now; dropping it here");
        self.unloaded.lock().expect("hub lock").insert(id);
        Self::disconnect(live);
    }

    /// Closes the link and the UIs' streams of `live`, once its state is free: a write that found its lease stale may
    /// hold it.
    fn disconnect(live: Arc<Live>) {
        live.events.lock().expect("hub lock").take();
        tokio::spawn(async move {
            let agent = live.state.lock().await.agent.clone();
            if let Some(agent) = agent {
                agent.drop_link();
            }
        });
    }

    /// Claims session `id` for this replica (ADR 38), as its supervisor links, taking it over if another holds it. An
    /// entry made now, or one of a session this replica dropped, loads what the session left in the store, as a runtime
    /// does for every session at startup: its usage limit, its queue and its questions. So does one that has never held
    /// the session while another replica held it last: it was made by a read here, and the other replica may have kept
    /// state since. Two claims load it once, and nothing else writes the session meanwhile. On an error the load is
    /// left for the next claim.
    pub async fn claim(self: &Arc<Self>, id: Uuid) -> sqlx::Result<()> {
        self.claim_taking(id, Taking::Any).await
    }

    /// [`Hub::claim`] for a supervisor that follows redirects but whose session's owner gave no address to send it to:
    /// takes the session over only while that owner still has none and isn't draining (ADR 38), else fails as
    /// [`Hub::claim_unless_owned`] does.
    pub async fn claim_from_unaddressed(self: &Arc<Self>, id: Uuid) -> sqlx::Result<()> {
        self.claim_taking(id, Taking::Unaddressed).await
    }

    /// [`Hub::claim`] for a supervisor that follows redirects and found no other owner to be sent to: fails rather than
    /// taking the session over from a replica that claimed it, or still holds it as it drains, meanwhile (ADR 38), so
    /// its link is refused and it's routed again.
    pub async fn claim_unless_owned(self: &Arc<Self>, id: Uuid) -> sqlx::Result<()> {
        self.claim_taking(id, Taking::No).await
    }

    /// [`Hub::claim`] for a call that found no other owner ([`Hub::handle`]): fails with
    /// [`OWNED_ELSEWHERE`](crate::handle::OWNED_ELSEWHERE) rather than taking the session over from a replica that
    /// claimed it meanwhile.
    pub(crate) async fn claim_for_call(self: &Arc<Self>, id: Uuid) -> sqlx::Result<()> {
        self.claim_taking(id, Taking::No).await
    }

    /// Whether this replica holds session `id`'s lease, as far as its entry knows (its writes find out if it's stale),
    /// and its entry has loaded what the session left in the store: a call that comes while a claim is loading it
    /// claims it too ([`Hub::claim`]), which waits for the load. Calls the load makes itself, such as the wake for
    /// what it put back in the queue, run here.
    pub(crate) async fn holds(&self, id: Uuid) -> bool {
        if LOADING.try_with(|loading| *loading == id).unwrap_or(false) {
            return true;
        }
        let Some(live) = self.existing(id) else {
            return false;
        };
        matches!(*live.lease.lock().await, Lease::Held(_))
            && !self.unloaded.lock().expect("hub lock").contains(&id)
    }

    /// Whether this replica owns session `id` (ADR 38), for the jobs that decide from its live state ([`Hub::owned`]):
    /// it holds the session's lease and has loaded what the session left. A hub that isn't one of the runtime's
    /// replicas (tests) owns every session, as one replica does.
    pub async fn owns(&self, id: Uuid) -> bool {
        self.replica().is_none() || self.holds(id).await
    }

    /// Those of `items` whose session this replica owns ([`Hub::owns`]), by `session`: what a job that decides from
    /// sessions' live state goes over (ADR 38's class 1). Another replica's sessions are for that one to decide, and a
    /// session nobody owns has no live state to decide from until it's claimed.
    pub async fn owned<T>(&self, items: Vec<T>, session: impl Fn(&T) -> Uuid) -> Vec<T> {
        let mut owned = Vec::with_capacity(items.len());
        for item in items {
            if self.owns(session(&item)).await {
                owned.push(item);
            }
        }
        owned
    }

    /// Claims session `id` for this replica if nobody owns it (ADR 38): for the sweep that claims sessions with no
    /// owner (an active one whose link is down or whose pod is lost, or one with a queue, a question or a usage limit
    /// kept), loading what it left as any claim does. Says whether this replica owns it now; `false` when another live
    /// replica holds it. A hub that isn't one of the runtime's replicas owns every session already.
    pub async fn claim_unowned(self: &Arc<Self>, id: Uuid) -> sqlx::Result<bool> {
        if self.replica().is_none() || self.holds(id).await {
            return Ok(true);
        }
        match self.claim_for_call(id).await {
            Ok(()) => Ok(true),
            Err(sqlx::Error::Protocol(m)) if m == crate::handle::OWNED_ELSEWHERE => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn claim_taking(self: &Arc<Self>, id: Uuid, take_over: Taking) -> sqlx::Result<()> {
        let Some(me) = self.replica() else {
            return Ok(());
        };
        let (live, new) = {
            // Made and marked unloaded at once, so nothing writes the new entry before it has loaded.
            let sessions = self.sessions.lock().expect("hub lock");
            let new = !sessions.contains_key(&id);
            if new {
                self.unloaded.lock().expect("hub lock").insert(id);
            }
            drop(sessions);
            (self.live(id), new)
        };
        let _loading = live.loading.lock().await;
        let mut unloaded = self.unloaded.lock().expect("hub lock").contains(&id);
        // An entry that never held the session, of one another replica held last.
        let mut foreign = false;
        if !unloaded && *live.lease.lock().await == Lease::Unclaimed {
            // Any row of who holds it says a replica claimed it before, so the session may have left something to load:
            // one released, or one handed to this replica while a UI following it had made the entry (ADR 38).
            foreign = self.store.session_holder(id).await?.is_some();
            if foreign {
                self.unloaded.lock().expect("hub lock").insert(id);
                unloaded = true;
            }
        }
        let claimed = LOADING
            .scope(id, async {
                self.fence_taking(id, &live.lease, take_over)
                    .await
                    .map_err(|unfenced| match unfenced {
                        Unfenced::Lost => not_owner(),
                        Unfenced::Failed(e) => e,
                    })?;
                if unloaded {
                    self.restore(id).await?;
                    // Another replica claimed it while it loaded, and the entry went with what it loaded.
                    if !live.owned().await {
                        return Err(not_owner());
                    }
                }
                Ok(())
            })
            .await;
        // One marked only as it found another replica held it last is left as it was, unloaded only if it's claimed.
        if (claimed.is_ok() && unloaded) || (claimed.is_err() && foreign) {
            self.unloaded.lock().expect("hub lock").remove(&id);
        }
        if claimed.is_err() && new {
            let mut sessions = self.sessions.lock().expect("hub lock");
            if sessions.get(&id).is_some_and(|l| Arc::ptr_eq(l, &live)) {
                sessions.remove(&id);
                self.unloaded.lock().expect("hub lock").remove(&id);
            }
        }
        // A lease taken for a load that failed is let go, with the entry, so the next claim loads the session afresh:
        // the sweep's here or another replica's (ADR 38). One it can't release lapses with this replica.
        if claimed.is_err() && unloaded {
            let held = {
                let mut lease = live.lease.lock().await;
                match *lease {
                    Lease::Held(epoch) => {
                        *lease = Lease::Lost;
                        Some(epoch)
                    }
                    _ => None,
                }
            };
            if let Some(epoch) = held {
                if !new {
                    self.lose(id, &live.lease);
                }
                if let Err(e) = self
                    .store
                    .release_session(id, Fence { replica: me, epoch })
                    .await
                {
                    tracing::warn!(session = %id, error = %e, "releasing a session whose load failed");
                }
            }
        }
        claimed
    }

    /// Loads what session `id` left in the store into its entry: [`Hub::restore_limits`], [`Hub::restore_queues`] and
    /// [`Hub::restore_questions`] for one session, in that order. Reads everything before changing anything.
    async fn restore(self: &Arc<Self>, id: Uuid) -> sqlx::Result<()> {
        let until = self
            .store
            .get_session(id)
            .await?
            .and_then(|row| row.limited_until);
        let stored = self.store.queue_of(id).await?;
        let questions = self.store.questions_of(id).await?;
        let (restored, held) = self.unstored_queue(id, stored).await?;
        if let Some(until) = until {
            self.live(id).state.lock().await.limited_until = Some(until);
        }
        self.put_back_queue(id, restored, held).await;
        for (key, questions) in questions {
            self.restore_question(id, key, questions).await;
        }
        if let Some(until) = until {
            self.resume_at(id, until);
        }
        Ok(())
    }

    /// This replica stops acting as any session's owner (ADR 38), as it does once it hasn't written its heartbeat for
    /// long enough that the others may soon take it for dead. Its entries keep what they hold, but write nothing and
    /// claim nothing until it [`Hub::recover`]s; their links close, so their supervisors connect again, and their UIs'
    /// streams end, so they load them again. Says how many sessions it held.
    pub fn step_down(&self) -> usize {
        {
            let mut ownership = self.ownership.lock().expect("hub lock");
            ownership.stepped_down = true;
            ownership.generation += 1;
        }
        let _ = self.step_downs.send(());
        let entries: Vec<Arc<Live>> = self
            .sessions
            .lock()
            .expect("hub lock")
            .values()
            .cloned()
            .collect();
        let went = entries.len();
        for live in entries {
            // A lease being claimed now isn't installed: the claim sees the step-down.
            if let Ok(mut lease) = live.lease.try_lock()
                && let Lease::Held(epoch) = *lease
            {
                *lease = Lease::Suspended(epoch);
            }
            Self::disconnect(live);
        }
        went
    }

    /// This replica can write its heartbeat again after it stepped down (ADR 38): each entry claims its session again,
    /// keeping what it holds of it, if nobody claimed the session since it stepped down (its lease may have been dropped
    /// as its heartbeat came back late, which is no other claim). One another replica claimed meanwhile goes; the
    /// session's next entry loads what that replica kept. One whose claim fails stays suspended, and claims again before
    /// its next write or at the next recovery.
    pub async fn recover(self: &Arc<Self>) {
        self.ownership.lock().expect("hub lock").stepped_down = false;
        if self.replica().is_none() {
            return;
        }
        let entries: Vec<(Uuid, Arc<Live>)> = self
            .sessions
            .lock()
            .expect("hub lock")
            .iter()
            .map(|(id, live)| (*id, live.clone()))
            .collect();
        for (id, live) in entries {
            let mut lease = live.lease.lock().await;
            if !matches!(*lease, Lease::Suspended(_)) {
                continue;
            }
            match self.reclaim(id, &mut lease).await {
                Ok(()) if *lease == Lease::Lost => {
                    drop(lease);
                    self.lose(id, &live.lease);
                }
                Ok(()) if matches!(*lease, Lease::Held(_)) => {
                    drop(lease);
                    // A wait for its usage limit whose timer ran out while it was stepped down carries on now.
                    let until = live.state.lock().await.limited_until;
                    if let Some(until) = until {
                        self.resume_at(id, until);
                    }
                }
                Ok(()) => {}
                // Still suspended: its next write, or the next recovery, tries again.
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "claiming a session again after stepping down");
                }
            }
        }
    }

    /// This replica starts to drain (ADR 38, "Deploys"): it claims no session from now on, so it takes none on while it
    /// hands off those it owns ([`Hub::hand_off_all`]). Its entries' leases are kept until then.
    pub fn drain(&self) {
        self.ownership.lock().expect("hub lock").draining = true;
    }

    /// Whether this replica is draining ([`Hub::drain`]).
    pub fn draining(&self) -> bool {
        self.ownership.lock().expect("hub lock").draining
    }

    /// Holds off the drain while work that may need to claim a session runs, such as ending a wait and telling its
    /// session, which may be one no replica owns: the drain waits for it ([`Hub::holds_ended`]), so it can still claim
    /// the sessions it needs. `None` once the replica starts to stop, when the work is to start nothing.
    pub fn hold_off_drain(&self) -> Option<DrainHold> {
        let mut held = false;
        self.holds.send_if_modified(|(closed, under_way)| {
            if !*closed {
                *under_way += 1;
                held = true;
            }
            held
        });
        held.then(|| DrainHold(self.holds.clone()))
    }

    /// Whether the replica has started to stop ([`Hub::close_holds`]): draining, or about to.
    pub fn stopping(&self) -> bool {
        self.holds.borrow().0 || self.draining()
    }

    /// Takes no more [`DrainHold`]s: the replica starts to stop ([`Hub::stopping`]).
    pub fn close_holds(&self) {
        self.holds.send_modify(|(closed, _)| *closed = true);
    }

    /// Waits up to `within` for the [`DrainHold`]s under way to end; says whether they all did. The hub drains after
    /// this, so work under way finishes while it can still claim sessions.
    pub async fn holds_ended(&self, within: std::time::Duration) -> bool {
        let mut holds = self.holds.subscribe();
        tokio::time::timeout(within, holds.wait_for(|(_, under_way)| *under_way == 0))
            .await
            .is_ok()
    }

    /// This replica, draining, closes its UIs' connections with "going away" and takes no more: they reconnect to
    /// another replica and resume (ADR 38, "Deploys").
    pub fn go_away(&self) {
        self.going_away.send_replace(true);
    }

    /// Whether this replica has gone away ([`Hub::go_away`]), and when it does.
    pub fn going_away(&self) -> tokio::sync::watch::Receiver<bool> {
        self.going_away.subscribe()
    }

    /// Hands each session this replica owns to another as it drains (ADR 38, "Deploys"), quiet ones first; one mid-turn
    /// is handed off like the rest, since attaching takes a turn over. A session whose agent is up goes to the live
    /// replica that isn't draining and owns the fewest: its supervisor is sent there (`Redirect`, built from the
    /// replica's registered address by `address`), and once its link here has closed, with everything it sent before
    /// recorded, its lease moves there in one statement. Its agent keeps running, and the other replica attaches as its
    /// supervisor links there, waiting for the lease if it links first. A session with no link has no live state to
    /// carry over: its lease is released, and whichever replica needs it next claims it (the sweep of sessions nobody
    /// owns, or a call). With no other replica to take them, or once `until` has passed, sessions are kept, and their
    /// leases go as this replica deregisters; one already being handed off is finished, which takes at most a few
    /// seconds more.
    pub async fn hand_off_all(
        &self,
        address: impl Fn(&str) -> Option<String>,
        until: tokio::time::Instant,
    ) -> HandOffs {
        let mut done = HandOffs::default();
        let Some(me) = self.replica() else {
            return done;
        };
        let entries: Vec<(Uuid, Arc<Live>)> = self
            .sessions
            .lock()
            .expect("hub lock")
            .iter()
            .map(|(id, live)| (*id, live.clone()))
            .collect();
        // Ordered by what can be read at once; one whose state is busy goes last, read then, so it holds up no other.
        let mut ordered = Vec::with_capacity(entries.len());
        let mut busy = Vec::new();
        for (id, live) in entries {
            let read = live
                .state
                .try_lock()
                .map(|state| (state.agent.clone(), state.turn_running));
            match read {
                Ok((agent, running)) => ordered.push((running, id, live, Some(agent))),
                Err(_) => busy.push((true, id, live, None)),
            }
        }
        ordered.sort_by_key(|(running, ..)| *running);
        ordered.extend(busy);
        for (_, id, live, agent) in ordered {
            if tokio::time::Instant::now() >= until {
                done.kept += 1;
                continue;
            }
            let agent = match agent {
                Some(agent) => agent,
                // One whose state is held past the deadline is kept, as it would be once that has passed.
                None => match tokio::time::timeout_at(until, live.state.lock()).await {
                    Ok(state) => state.agent.clone(),
                    Err(_) => {
                        done.kept += 1;
                        continue;
                    }
                },
            };
            match self.hand_off(me, id, &live, agent, &address, until).await {
                Ok(HandOff::Handed) => done.handed += 1,
                Ok(HandOff::Released) => done.released += 1,
                Ok(HandOff::Kept) => done.kept += 1,
                Ok(HandOff::Unheld) => {}
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "handing the session off; its lease goes as this replica deregisters");
                    done.kept += 1;
                }
            }
        }
        done
    }

    async fn hand_off(
        &self,
        me: Uuid,
        id: Uuid,
        live: &Arc<Live>,
        agent: Option<Arc<AgentConn>>,
        address: &impl Fn(&str) -> Option<String>,
        until: tokio::time::Instant,
    ) -> sqlx::Result<HandOff> {
        let Ok(mut lease) = tokio::time::timeout_at(until, live.lease.lock()).await else {
            return Ok(HandOff::Kept);
        };
        let Lease::Held(epoch) = *lease else {
            return Ok(HandOff::Unheld);
        };
        let fence = Fence { replica: me, epoch };
        let Some(agent) = agent else {
            // Bounded, so a lock on its row held past the deadline holds up no other session's hand-off.
            let Ok(released) =
                tokio::time::timeout_at(until, self.store.release_session(id, fence)).await
            else {
                return Ok(HandOff::Kept);
            };
            let released = released?;
            *lease = Lease::Lost;
            drop(lease);
            if released {
                self.let_go(id, live);
                return Ok(HandOff::Released);
            }
            self.lose(id, &live.lease);
            return Ok(HandOff::Unheld);
        };
        // A supervisor still preparing the pod or its agent, or not yet sent `AgentReady` for it, would start the agent
        // over on its next link; one too old to follow redirects doesn't follow one at all. Either keeps its link here
        // until this replica exits, as with one replica.
        if !agent.attachable() || !agent.follows_redirects() {
            return Ok(HandOff::Kept);
        }
        let Ok(target) = tokio::time::timeout_at(until, self.store.fewest_owned(me)).await else {
            return Ok(HandOff::Kept);
        };
        let Some((to, at)) = target? else {
            return Ok(HandOff::Kept);
        };
        let Some(url) = address(&at) else {
            tracing::warn!(session = %id, replica = %to, address = at, "the replica to hand the session to has no address to send its supervisor to");
            return Ok(HandOff::Kept);
        };
        // Writes under the lease need it while the link ends.
        drop(lease);
        // What the supervisor sent before it read the redirect is recorded here, as its owner, before the lease moves: it
        // reads no more of the agent until it links to the next owner. One that doesn't close the link in time loses it,
        // as does one the redirect couldn't be sent on (its link was going already).
        let over = |within| {
            tokio::time::timeout(within, async {
                while !agent.link_over() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
        };
        let sent = agent.redirect(url.clone());
        if !sent || over(std::time::Duration::from_secs(5)).await.is_err() {
            if sent {
                tracing::warn!(session = %id, "the supervisor didn't end its link after it was redirected; dropping it");
                agent.drop_link();
            }
            // A message the link's handler is still handling may yet write: the lease stays until it's done, or until this
            // replica exits.
            if over(HAND_OFF_STEP).await.is_err() {
                tracing::warn!(session = %id, "the link's handler is still busy; keeping the session");
                return Ok(HandOff::Kept);
            }
        }
        // A turn whose answer came before the link closed stores how it ended (and lets go of what it carried) under
        // this lease; one still waiting fails with the link at once, and is the next owner's.
        let settled = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while live.turning.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        // One still storing it would be run again by the next owner, whose supervisor no longer has it open: the session
        // stays, and its lease goes as this replica deregisters.
        // From here each step is bounded by the deadline, or a few seconds past it, so a hand-off under way finishes
        // rather than stopping halfway, and the drain still fits in the pod's grace period.
        let step = || until.max(tokio::time::Instant::now() + HAND_OFF_STEP);
        if settled.is_err() {
            tracing::warn!(session = %id, "a turn was still storing what its answer settled; keeping the session");
            let _ = tokio::time::timeout_at(step(), self.detach(id, &agent)).await;
            return Ok(HandOff::Kept);
        }
        let Ok(mut lease) = tokio::time::timeout_at(step(), live.lease.lock()).await else {
            let _ = tokio::time::timeout_at(step(), self.detach(id, &agent)).await;
            return Ok(HandOff::Kept);
        };
        let moved = if *lease == Lease::Held(epoch) {
            match tokio::time::timeout_at(step(), self.store.hand_off_session(id, fence, to)).await
            {
                Ok(moved) => moved,
                // Whether it committed isn't known: this replica writes nothing more of the session either way. If the
                // lease stayed, it goes as this replica deregisters.
                Err(_) => {
                    tracing::warn!(session = %id, "moving the session's lease took too long; letting the session go");
                    *lease = Lease::Lost;
                    drop(lease);
                    self.lose(id, &live.lease);
                    return Ok(HandOff::Kept);
                }
            }
        } else {
            Ok(None)
        };
        let moved = match moved {
            Ok(moved) => moved,
            Err(e) => {
                drop(lease);
                let _ = tokio::time::timeout_at(step(), self.detach(id, &agent)).await;
                return Err(e);
            }
        };
        if moved.is_none() {
            // Another replica claimed it since, or the one picked stopped taking sessions meanwhile: the link is gone
            // either way, and its supervisor links again wherever it was sent.
            let kept = *lease == Lease::Held(epoch)
                && matches!(
                    tokio::time::timeout_at(step(), self.store.current_session(id, fence)).await,
                    Ok(Ok(true))
                );
            if kept {
                drop(lease);
                let _ = tokio::time::timeout_at(step(), self.detach(id, &agent)).await;
                return Ok(HandOff::Kept);
            }
            *lease = Lease::Lost;
            drop(lease);
            self.lose(id, &live.lease);
            return Ok(HandOff::Unheld);
        }
        *lease = Lease::Lost;
        drop(lease);
        self.let_go(id, live);
        tracing::info!(session = %id, replica = %to, "handed the session off");
        // The supervisor may have linked again since the sessions were ordered: the link it's on now is sent on too.
        let current = match tokio::time::timeout_at(step(), live.state.lock()).await {
            Ok(state) => state.agent.clone(),
            Err(_) => None,
        };
        if let Some(current) = current.filter(|c| !Arc::ptr_eq(c, &agent)) {
            current.redirect(url);
            current.drop_link();
        }
        Ok(HandOff::Handed)
    }

    /// Waits while this replica hands session `id` off ([`Hub::hand_off_all`]): its link here was redirected and still
    /// holds the lease. Something the redirected link refused then goes to the next owner. Says whether the hand-off
    /// ended (the lease moved, or the session was kept) within [`HAND_OFF_WAIT_OUT`].
    pub(crate) async fn wait_out_hand_off(&self, id: Uuid) -> bool {
        let until = tokio::time::Instant::now() + HAND_OFF_WAIT_OUT;
        loop {
            let Some(live) = self.existing(id) else {
                return true;
            };
            let redirected = live
                .state
                .lock()
                .await
                .agent
                .as_ref()
                .is_some_and(|a| a.redirected());
            if !redirected || !matches!(*live.lease.lock().await, Lease::Held(_)) {
                return true;
            }
            if tokio::time::Instant::now() >= until {
                tracing::warn!(session = %id, "the session's hand-off is taking too long; giving up on a call waiting for it");
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Marks session `id` as being taken over by a supervisor's link that found its agent running, until the guard is
    /// dropped once [`Hub::adopt_agent`] has: calls that need the agent hold for it ([`Hub::await_link`]).
    pub fn adopting(self: &Arc<Self>, id: Uuid) -> Adopting {
        *self
            .adopting
            .lock()
            .expect("hub lock")
            .entry(id)
            .or_default() += 1;
        Adopting {
            hub: self.clone(),
            id,
        }
    }

    pub(crate) fn is_adopting(&self, id: Uuid) -> bool {
        self.adopting.lock().expect("hub lock").contains_key(&id)
    }

    /// Drops entry `live` of session `id`, whose lease this replica let go of, as [`Hub::lose`] does: it writes nothing
    /// more, and its UIs' streams end, so they follow the session to its next owner. Its link is left to the caller.
    fn let_go(&self, id: Uuid, live: &Arc<Live>) {
        {
            let mut sessions = self.sessions.lock().expect("hub lock");
            if sessions.get(&id).is_some_and(|l| Arc::ptr_eq(l, live)) {
                sessions.remove(&id);
            }
        }
        self.unloaded.lock().expect("hub lock").insert(id);
        live.events.lock().expect("hub lock").take();
        // The agent's work from here is the next owner's to see.
        self.traces().agent_idle(id, "handed_off", None);
    }

    /// The sessions that changed, as they do, whoever owns them.
    pub fn changed_sessions(&self) -> broadcast::Receiver<Uuid> {
        self.touched.subscribe()
    }

    pub fn subscribe(&self, id: Uuid) -> broadcast::Receiver<UiEvent> {
        let live = self.live(id);
        live.used();
        live.events
            .lock()
            .expect("hub lock")
            .get_or_insert_with(|| broadcast::channel(4096).0)
            .subscribe()
    }

    /// How many sessions the hub holds an entry for.
    pub fn entries(&self) -> usize {
        self.sessions.lock().expect("hub lock").len()
    }

    /// Drops the entries of sessions nothing has needed for `quiet` (ADR 38): no link to their agent, no UI
    /// subscribed, nothing queued, held or asked, no usage limit or restart notice pending, no container end told
    /// within [`CONTAINER_END_NEWS_FOR`], and nothing holding the entry. What else they kept is what a runtime
    /// restart loses too (what the agent did last, the count of its turns), and the next call that needs the session
    /// makes its entry afresh. What it stored of their live fields goes with them, so reads don't serve it on, and
    /// their leases are released. Says how many went.
    pub fn drop_quiet(&self, quiet: std::time::Duration) -> usize {
        let now = tokio::time::Instant::now();
        let mut dropped = Vec::new();
        self.sessions.lock().expect("hub lock").retain(|id, live| {
            let unneeded = unneeded(live);
            let mut since = live.quiet_since.lock().expect("hub lock");
            if !unneeded {
                *since = None;
                return true;
            }
            if now.duration_since(*since.get_or_insert(now)) < quiet {
                return true;
            }
            // Nothing holds the entry, so nothing is storing its fields or claiming its lease.
            let Ok(stored) = live.stored.try_lock() else {
                return true;
            };
            let Ok(mut lease) = live.lease.try_lock() else {
                return true;
            };
            // A task still holding the entry writes nothing more under its lease.
            let held = match std::mem::replace(&mut *lease, Lease::Lost) {
                Lease::Held(epoch) => Some(epoch),
                _ => None,
            };
            dropped.push((*id, stored.version, held));
            false
        });
        let went = dropped.len();
        // Its lease is released, so the next replica that needs the session claims it at once (ADR 38); one this replica
        // failed to release lapses with it, and this replica claims it again whenever it needs it.
        if let Some(replica) = self.replica() {
            for (id, epoch) in dropped
                .iter()
                .filter_map(|(id, _, held)| Some((*id, (*held)?)))
            {
                let store = self.store.clone();
                tokio::spawn(async move {
                    if let Err(e) = store.release_session(id, Fence { replica, epoch }).await {
                        tracing::warn!(session = %id, error = %e, "releasing the session's lease");
                    }
                });
            }
        }
        let pending = {
            let mut uncleared = self.uncleared.lock().expect("hub lock");
            for (id, version, _) in dropped {
                if let Some(version) = version {
                    uncleared.insert(id, version);
                }
            }
            uncleared.clone()
        };
        // Each clear is kept until it's done, so one the database refused is tried again with the next sweep.
        let replica = self.replica();
        for (id, version) in pending {
            let store = self.store.clone();
            let uncleared = self.uncleared.clone();
            tokio::spawn(async move {
                match store.clear_live(id, replica, version).await {
                    Ok(()) => {
                        let mut uncleared = uncleared.lock().expect("hub lock");
                        if uncleared.get(&id) == Some(&version) {
                            uncleared.remove(&id);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(session = %id, error = %e, "clearing the session's live fields; trying again");
                    }
                }
            });
        }
        went
    }

    pub fn agent_capabilities(&self) -> Option<Value> {
        self.agent_capabilities.lock().expect("hub lock").clone()
    }

    pub fn set_agent_capabilities(&self, capabilities: Value) {
        *self.agent_capabilities.lock().expect("hub lock") = Some(capabilities);
    }

    fn broadcast(&self, id: Uuid, event: UiEvent) {
        if let Some(events) = self.live(id).events.lock().expect("hub lock").as_ref() {
            let _ = events.send(event);
        }
    }

    /// Saves the session's phase and tells its UIs; a failure is logged. Where what happens next depends on the phase
    /// being saved, e.g. a pod ending because the session is parked, use `save_phase`.
    pub async fn set_phase(&self, id: Uuid, phase: Phase) {
        if let Err(e) = self.save_phase(id, phase).await {
            tracing::error!(session = %id, error = %e, "setting phase");
        }
    }

    /// Saves the session's phase and tells its UIs, or says why it couldn't.
    pub async fn save_phase(&self, id: Uuid, phase: Phase) -> sqlx::Result<()> {
        // A turn that starts, or carries on after a question, starts its quiet afresh (`Session::heard_at`).
        self.save_phase_as(id, phase, phase == Phase::Working).await
    }

    /// [`Hub::save_phase`], starting the turn's quiet afresh if `fresh`; otherwise it's kept, or begins now if this
    /// runtime knows of none.
    async fn save_phase_as(&self, id: Uuid, phase: Phase, fresh: bool) -> sqlx::Result<()> {
        let live = self.live(id);
        if fresh
            || (phase == Phase::Working && live.heard_shown.lock().expect("hub lock").is_none())
        {
            live.heard(self.now(), true);
        }
        // A phase goes out at once; live fields that can't be stored yet follow within a second.
        self.store_live(id).await;
        let saved = self
            .fenced(id, &live.lease, |fence| {
                self.store.set_phase(id, phase, fence)
            })
            .await?;
        let Fenced::Written(row) = saved else {
            return Err(not_owner());
        };
        if let Some(row) = row {
            self.touch(id);
            self.broadcast(
                id,
                UiEvent::Notification {
                    seq: None,
                    message: notification(
                        "_sloppod/session",
                        json!({"session": self.session_api(&row).await}),
                    ),
                },
            );
        }
        Ok(())
    }

    /// Records why each session pod the cluster can't place can't be placed, replacing what was recorded, and tells
    /// the UIs of the sessions whose reason changed.
    pub async fn set_unschedulable(&self, now: HashMap<Uuid, String>) {
        let changed: Vec<Uuid> = {
            let mut known = self.unschedulable.lock().expect("hub lock");
            let changed = known
                .keys()
                .chain(now.keys())
                .filter(|id| known.get(id) != now.get(id))
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect();
            *known = now;
            changed
        };
        for id in changed {
            // Only the owner stores the session's live fields: another replica's entry has none to store.
            if self.owns(id).await {
                self.broadcast_session(id).await;
            } else {
                self.broadcast_row(id).await;
            }
        }
    }

    /// Tells the session's UIs and its owner's of it as it is now. When its live fields changed but can't be stored yet,
    /// that waits until they are, at most a second, so no push says less than what changed.
    pub async fn broadcast_session(&self, id: Uuid) {
        if let Stored::Due(_) = self.store_live(id).await {
            return;
        }
        self.broadcast_row(id).await;
    }

    /// [`Hub::broadcast_session`] without storing this hub's live fields of the session.
    async fn broadcast_row(&self, id: Uuid) {
        self.touch(id);
        if let Ok(Some(row)) = self.store.get_session(id).await {
            self.broadcast(
                id,
                UiEvent::Notification {
                    seq: None,
                    message: notification(
                        "_sloppod/session",
                        json!({"session": self.session_api(&row).await}),
                    ),
                },
            );
        }
    }

    /// Tells the UIs here and, through the other replicas, theirs that a proposal changed.
    pub fn broadcast_proposal(&self, proposal: &Proposal) {
        self.fanout
            .lock()
            .unwrap()
            .send(Signal::Proposal { id: proposal.id });
        // A proposal made, decided, withdrawn or carried out changes what the session waits on.
        self.touch(proposal.session_id);
        self.proposal_here(proposal);
    }

    /// Tells the UIs here that a proposal changed, as another replica said it did.
    pub fn proposal_elsewhere(&self, proposal: &Proposal) {
        self.proposal_here(proposal);
    }

    fn proposal_here(&self, proposal: &Proposal) {
        let proposal = match &*self.proposal_kinds.lock().expect("hub lock") {
            Some(kinds) => kinds.summarized(proposal.clone()),
            None => proposal.clone(),
        };
        self.broadcast(
            proposal.session_id,
            UiEvent::Notification {
                seq: None,
                message: notification("_sloppod/proposal", json!({"proposal": proposal})),
            },
        );
    }

    /// Tells the UIs that a highlight was made or marked seen (#439), and the owner's, that what the session waits on
    /// changed.
    pub fn broadcast_highlight(&self, highlight: &sloppod_protocol::api::Highlight) {
        self.fanout.lock().unwrap().send(Signal::Highlight {
            session: highlight.session_id,
            id: highlight.id,
        });
        self.touch(highlight.session_id);
        self.highlight_here(highlight);
    }

    /// Tells the UIs here that a highlight changed, as another replica said it did.
    pub fn highlight_elsewhere(&self, highlight: &sloppod_protocol::api::Highlight) {
        self.touched_elsewhere(highlight.session_id);
        self.highlight_here(highlight);
    }

    fn highlight_here(&self, highlight: &sloppod_protocol::api::Highlight) {
        self.broadcast(
            highlight.session_id,
            UiEvent::Notification {
                seq: None,
                message: notification("_sloppod/highlight", json!({"highlight": highlight})),
            },
        );
    }

    /// Tells the UIs that a secret request was made, sealed, declined, withdrawn or delivered (ADR 36), and the
    /// owner's, that what the session waits on changed.
    pub fn broadcast_secret_request(&self, request: &sloppod_protocol::api::SecretRequest) {
        self.fanout.lock().unwrap().send(Signal::SecretRequest {
            session: request.session_id,
            id: request.id,
        });
        self.touch(request.session_id);
        self.secret_request_here(request);
    }

    /// Tells the UIs here that a secret request changed, as another replica said it did.
    pub fn secret_request_elsewhere(&self, request: &sloppod_protocol::api::SecretRequest) {
        self.touched_elsewhere(request.session_id);
        self.secret_request_here(request);
    }

    fn secret_request_here(&self, request: &sloppod_protocol::api::SecretRequest) {
        self.broadcast(
            request.session_id,
            UiEvent::Notification {
                seq: None,
                message: notification(
                    "_sloppod/secret_request",
                    json!({"secret_request": request}),
                ),
            },
        );
    }

    /// When the agent was last heard from. Until this runtime has heard from it, that's the session's last activity,
    /// read before this runtime records or sends anything for the session.
    async fn heard_at(&self, id: Uuid) -> Option<DateTime<Utc>> {
        let live = self.live(id);
        let known = *live.heard_at.lock().expect("hub lock");
        if known.is_some() {
            return known;
        }
        let active_at = match self.store.get_session(id).await {
            Ok(row) => row?.active_at,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "reading the session's last activity");
                return None;
            }
        };
        Some(
            *live
                .heard_at
                .lock()
                .expect("hub lock")
                .get_or_insert(active_at),
        )
    }

    /// Keeps what the agent is doing after `update` (`Session::doing`), and has the owner's UIs told when it changed.
    fn note_doing(&self, id: Uuid, update: &Value) {
        let live = self.live(id);
        {
            let mut doing = live.doing.lock().expect("hub lock");
            if matches!(
                update["sessionUpdate"].as_str(),
                Some("user_message_chunk" | "agent_thought_chunk")
            ) {
                if let Some(doing) = doing.as_mut() {
                    doing.ended = true;
                }
                return;
            }
            match Doing::after(doing.as_ref(), update, self.now()) {
                Some(now) => *doing = Some(now),
                None => return,
            }
        }
        self.push_soon(id);
    }

    /// Has the session's live fields stored (ADR 38) and its owner's UIs told of it in a moment, once for whatever
    /// changes meanwhile.
    fn push_soon(&self, id: Uuid) {
        let live = self.live(id);
        if !live
            .push_due
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let touched = self.touched.clone();
            let fanout = self.fanout.lock().unwrap().clone();
            let store = self.store.clone();
            let replica = self.replica();
            tokio::spawn(async move {
                let mut wait = DOING_PUSH_EVERY;
                loop {
                    tokio::time::sleep(wait).await;
                    live.push_due
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    match live.store(&*store, replica).await {
                        Stored::Unchanged | Stored::Written => break,
                        // Still due: this task keeps it, unless a change since started another, which carries on.
                        Stored::Due(_)
                            if live
                                .push_due
                                .swap(true, std::sync::atomic::Ordering::SeqCst) =>
                        {
                            return;
                        }
                        Stored::Due(more) => wait = more,
                    }
                }
                let _ = touched.send(live.id);
                fanout.send(Signal::Session { id: live.id });
            });
        }
    }

    /// Appends an update to the event log and sends it to every UI.
    pub async fn record(&self, id: Uuid, update: Value) {
        self.heard_at(id).await;
        self.note_doing(id, &update);
        if update["sessionUpdate"] == "plan" {
            match self
                .store
                .set_plan(id, plan_progress(&update).as_ref())
                .await
            {
                Ok(true) => self.push_soon(id),
                Ok(false) => {}
                Err(e) => tracing::warn!(session = %id, error = %e, "keeping the session's plan"),
            }
        }
        let live = self.live(id);
        let mut replying = live.recording.lock().await;
        let appended = self
            .fenced(id, &live.lease, |fence| {
                self.store.append_event(id, &update, fence)
            })
            .await;
        match appended {
            Ok(Fenced::Stale) => {}
            Ok(Fenced::Written((seq, at))) => {
                // A reply that starts or ends moves the session's `reply_seq`, which the owner's lists go by for what's
                // unread.
                let reply = update["sessionUpdate"] == "agent_message_chunk";
                if reply != *replying {
                    self.push_soon(id);
                }
                *replying = reply;
                self.broadcast(
                    id,
                    UiEvent::Notification {
                        seq: Some(seq),
                        message: session_update_at(id, seq, at, &update),
                    },
                )
            }
            Err(e) => tracing::error!(session = %id, error = %e, "recording event"),
        }
    }

    pub async fn attach_agent(&self, id: Uuid, agent: Arc<AgentConn>) {
        let resolved = {
            let live = self.live(id);
            live.used();
            let mut state = live.state.lock().await;
            if let Some(old) = state.agent.replace(agent) {
                old.close();
                state.link_lost(&old);
            }
            state.agent_session_id = None;
            state.turn_running = false;
            *live.commands.lock().expect("hub lock") = None;
            live.end_work(&mut state);
            self.traces().agent_idle(id, "disconnected", None);
            // Tasks of an agent whose pod restarted never report their end.
            state.background = Background::default();
            // The new link reports the requests the agent still has open, and they're asked again under it.
            let resolved = take_agent_permissions(&mut state);
            live.sync_asks(&mut state);
            resolved
        };
        self.resolve_permissions(id, resolved);
        if self.store_live(id).await == Stored::Written {
            self.touch(id);
        }
    }

    /// Tells the UIs that these permission requests are no longer open.
    fn resolve_permissions(&self, id: Uuid, resolved: Vec<(u64, Option<String>)>) {
        for (pid, tool_call_id) in resolved {
            self.broadcast(
                id,
                UiEvent::PermissionResolved {
                    id: pid,
                    tool_call_id,
                },
            );
        }
    }

    /// What the supervisor of `agent`, the session's current one, says about the agent's running commands.
    /// When that changes what the session shows, its UIs are told.
    pub async fn set_commands(
        &self,
        id: Uuid,
        agent: &Arc<AgentConn>,
        running: usize,
        lines: Vec<String>,
    ) {
        let live = self.live(id);
        let changed = {
            let mut state = live.state.lock().await;
            if !state.runs_on(agent) {
                return;
            }
            if running == 0 {
                *live.commands_asked.lock().expect("hub lock") = None;
            }
            let now = Some(RunningCommands { running, lines });
            let mut commands = live.commands.lock().expect("hub lock");
            // Running now, or until now: a silent turn's silence counts from no earlier than this report.
            let busy = running > 0 || commands.as_ref().is_some_and(|c| c.running > 0);
            if busy {
                state.busy_at = Some(tokio::time::Instant::now());
            }
            let changed = *commands != now;
            *commands = now;
            // A command the agent waits on is word enough from it (`Session::heard_at`).
            (changed, busy && live.heard(self.now(), false))
        };
        match changed {
            (true, _) => self.broadcast_session(id).await,
            (false, true) => self.push_soon(id),
            (false, false) => {}
        }
    }

    /// The session as the API and its UIs see it: its row, with what its owner stored of what only it knows live
    /// (ADR 38), so any replica can serve it.
    pub async fn session_api(&self, row: &crate::db::SessionRow) -> sloppod_protocol::api::Session {
        self.sessions_api(std::slice::from_ref(row))
            .await
            .pop()
            .expect("one session for one row")
    }

    /// [`Hub::session_api`] of each of `rows`, in their order, reading what the rows don't hold in two queries per owner
    /// rather than several per session. Each query failing leaves only what it reads out.
    pub async fn sessions_api(
        &self,
        rows: &[crate::db::SessionRow],
    ) -> Vec<sloppod_protocol::api::Session> {
        let mut extras = HashMap::new();
        let mut work_items = HashMap::new();
        let mut owners: Vec<&str> = rows.iter().map(|r| r.owner.as_str()).collect();
        owners.sort_unstable();
        owners.dedup();
        for owner in owners {
            let ids: Vec<Uuid> = rows
                .iter()
                .filter(|r| r.owner == owner)
                .map(|r| r.id)
                .collect();
            match self.store.session_extras(&ids, owner).await {
                Ok(found) => extras.extend(found),
                Err(e) => {
                    tracing::warn!(owner, sessions = ids.len(), error = %e, "reading what sessions wait on")
                }
            }
            match self.store.session_work_items(&ids, owner).await {
                Ok(found) => work_items.extend(found),
                Err(e) => {
                    tracing::warn!(owner, sessions = ids.len(), error = %e, "reading sessions' work items")
                }
            }
        }
        let unschedulable: HashMap<Uuid, String> = {
            let reasons = self.unschedulable.lock().expect("hub lock");
            rows.iter()
                .filter_map(|r| Some((r.id, reasons.get(&r.id)?.clone())))
                .collect()
        };
        rows.iter()
            .map(|row| {
                let mut session = row.to_api();
                session.unschedulable = unschedulable.get(&row.id).cloned();
                let extra = extras.get(&row.id).cloned().unwrap_or_default();
                session.read_seq = extra.read_seq;
                session.waiting.highlights = extra.highlights;
                session.waiting.secrets = extra.secrets;
                session.waiting.proposals = extra.proposals;
                session.work_item = work_items.get(&row.id).cloned();
                session
            })
            .collect()
    }

    /// Whether anything is going on in the session: a turn, messages waiting, a permission request the agent is
    /// blocked on, or commands of the agent's still running. `None` when its supervisor doesn't say what's running,
    /// so only the rest is known. An open `ask_user` question isn't: the runtime keeps it, and its answer reaches the
    /// agent in whichever pod it runs by then.
    pub async fn busy(&self, id: Uuid) -> Option<bool> {
        let live = self.live(id);
        let state = live.state.lock().await;
        let busy = state.turn_running || asks_for_agent(&state.queue) || agent_blocked(&state);
        match live.running_commands() {
            _ if busy => Some(true),
            Some(running) => Some(running > 0),
            None => None,
        }
    }

    /// How long ago the session's last turn ended, if one has while this replica held it: what tells a session idle
    /// since a short turn from one idle all along, when both are only sampled now and then.
    pub async fn since_last_turn(&self, id: Uuid) -> Option<std::time::Duration> {
        let live = self.live(id);
        let at = live.state.lock().await.last_turn_at?;
        (self.now() - at).to_std().ok()
    }

    /// How many of the agent's commands are running, if its supervisor says.
    /// How many questions the agent asked with its `ask_user` tool wait for the user's answer.
    pub async fn open_questions(&self, id: Uuid) -> usize {
        let live = self.live(id);
        let state = live.state.lock().await;
        state
            .permissions
            .values()
            .filter(|p| matches!(p.asker, Asker::Tool { .. }))
            .count()
    }

    pub async fn commands(&self, id: Uuid) -> Option<usize> {
        self.live(id).running_commands()
    }

    /// How many of the agent's background tasks run inside its own process, which its commands don't show (a Workflow,
    /// a background Agent), as far as its updates tell.
    pub async fn background_tasks(&self, id: Uuid) -> usize {
        let live = self.live(id);
        let mut state = live.state.lock().await;
        state.background.in_process(Instant::now())
    }

    /// The supervisor refused the owner's restart (`RestartInTurn`), as these of the agent's commands run: the agent
    /// goes on, so the notice for the next one goes.
    pub async fn restart_refused(
        &self,
        id: Uuid,
        agent: &Arc<AgentConn>,
        running: usize,
        lines: Vec<String>,
    ) {
        {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            if std::mem::take(&mut state.restart_asked) {
                state.restart_notice = None;
            }
        }
        tracing::info!(session = %id, running, "the supervisor kept the agent its owner restarted: its commands run");
        self.set_commands(id, agent, running, lines).await;
    }

    pub async fn set_restart_notice(&self, id: Uuid, notice: String) {
        let live = self.live(id);
        let mut state = live.state.lock().await;
        state.restart_notice = Some(notice);
        state.restart_asked = false;
    }

    pub async fn take_restart_notice(&self, id: Uuid) -> Option<String> {
        let live = self.live(id);
        let mut state = live.state.lock().await;
        state.restart_asked = false;
        state.restart_notice.take()
    }

    /// Notes that the agent is told its pod's container ended `at`, and says whether that's news: a container end is
    /// told once, however many times the agent starts after it.
    pub fn first_told_of_container_end(&self, id: Uuid, at: DateTime<Utc>) -> bool {
        let live = self.live(id);
        let mut told = live.container_end_told.lock().expect("hub lock");
        if told.is_some_and(|told| told >= at) {
            return false;
        }
        *told = Some(at);
        true
    }

    /// Carries on with an agent that outlived the last link: its session, the turn it's running and the questions
    /// it's waiting on.
    pub async fn adopt_agent(
        self: &Arc<Self>,
        id: Uuid,
        agent: &Arc<AgentConn>,
        running: RunningAgent,
    ) {
        if self.agent_capabilities().is_none() {
            self.set_agent_capabilities(running.ready.capabilities);
        }
        // What a restart left on its way to the agent: a turn the agent has open has it, a steer it has open waits
        // for its answer, and the rest is sent again.
        let open: Vec<(i64, bool)> = running
            .open
            .iter()
            .filter_map(|r| Some((r["id"].as_i64()?, r["method"] == "_session/steering")))
            .collect();
        {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            // The agent outlived its link: it says itself how what it was doing went.
            state.cut_off = None;
            self.settle_restored(id, &mut state, &open).await;
        }
        self.broadcast_queue(id).await;
        let mut turn = None;
        for request in &running.open {
            if let Some(request_id) = request["id"].as_i64() {
                let reply = agent.adopt(request_id);
                if request["method"] == "session/prompt" {
                    let stopped = request["params"]["_meta"]["traceparent"].as_str();
                    turn = Some((request_id, reply, stopped.map(str::to_owned)));
                } else if request["method"] == "_session/steering" {
                    let hub = self.clone();
                    let turning = Turning::new(self.live(id));
                    tokio::spawn(async move {
                        let _turning = turning;
                        // Unanswered, the link closed: it stays held, and the next link says whether the agent has it.
                        let Ok(answer) = reply.await else {
                            return;
                        };
                        hub.steer_answered(id, request_id, answer).await;
                    });
                }
            }
        }
        let agent_state = match self.store.get_session(id).await {
            Ok(row) => row.and_then(|r| r.agent_state),
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "loading the agent's state");
                None
            }
        }
        .unwrap_or_else(|| json!({}));
        let mut stopped_before_link = false;
        match turn {
            // An agent that came up but never got its first message (the link dropped before it ran) gets it now.
            None => {
                let pending = match self.store.pending_prompt(id).await {
                    Ok(pending) => pending,
                    Err(e) => {
                        tracing::warn!(session = %id, error = %e, "reading the first message");
                        None
                    }
                };
                self.ready(
                    id,
                    agent,
                    running.ready.agent_session_id,
                    agent_state,
                    pending,
                    false,
                )
                .await
            }
            Some((request, turn, stopped)) => {
                {
                    let live = self.live(id);
                    let mut state = live.state.lock().await;
                    if !state.runs_on(agent) {
                        return;
                    }
                    state.agent_session_id = Some(running.ready.agent_session_id);
                    state.agent_state = agent_state;
                    state.loading = false;
                    state.turn_running = true;
                    state.prompt_request = Some(request);
                    // The hub's cancel of this prompt (#633), sent on the link that went, stays the hub's on this
                    // one, whose answer may be to it, whatever the agent said since. It may never have reached the
                    // agent, so the watcher sends it again if this link shows the prompt still silent with nothing
                    // in flight.
                    if let Some(settling) = state
                        .force_settled
                        .as_mut()
                        .filter(|s| s.request == request)
                    {
                        settling.agent = agent.clone();
                        settling.sent = false;
                    }
                    // Its silence goes on from where the last link left it. One the runtime didn't see begin (it
                    // restarted since), or that its work in flight can't be told across the link, waits for the
                    // agent's next model cycle to end.
                    if let Some((silent, since)) = state.silent_before_link_lost.take()
                        && silent == request
                    {
                        state.silent_since = Some(since);
                        if let Some(after) = *self.settle_silent_after.lock().unwrap() {
                            tokio::spawn(self.clone().settle_if_silent(id, since, after));
                        }
                    }
                    // Nor is a Stop lost with the link.
                    if state
                        .stopped_prompt
                        .as_ref()
                        .is_some_and(|(_, r)| *r == request)
                    {
                        state.stopped_prompt = Some((agent.clone(), request));
                    }
                    // Nor one made while no agent was ready here, as when the session was handed here (ADR 38).
                    if state
                        .stop_unlinked
                        .take()
                        .is_some_and(|at| at.elapsed() < STOP_KEPT)
                    {
                        tracing::info!(session = %id, "cancelling the turn it was stopped in before its link came");
                        agent.notify(
                            "session/cancel",
                            json!({"sessionId": state.agent_session_id}),
                        );
                        state.stopped_prompt = Some((agent.clone(), request));
                        stopped_before_link = true;
                    }
                    // The same turn goes on: the link coming back isn't word from the agent.
                    if let Err(e) = self.save_phase_as(id, Phase::Working, false).await {
                        tracing::error!(session = %id, error = %e, "setting phase");
                    }
                }
                // The turn's trace ended with the runtime or link that sent it; the rest of it is traced from here.
                let mut trace = self.traces().resumed_turn(id, stopped.as_deref());
                trace.send();
                let (hub, agent) = (self.clone(), agent.clone());
                let turning = Turning::new(self.live(id));
                tokio::spawn(async move {
                    let _turning = turning;
                    // Unanswered, the link closed: the turn goes on under the agent's next one, if any.
                    let Ok(result) = turn.await else {
                        trace.end("disconnected", None);
                        return;
                    };
                    if let Err(e) = &result {
                        tracing::warn!(session = %id, error = %e, "adopted turn failed");
                    }
                    let (end, forced) = hub.turn_end_of(id, &agent, request, &result).await;
                    trace_end(&mut trace, &result, &end, forced);
                    hub.turn_finished(id, &agent, end).await;
                    hub.end_turn(id, &agent).await;
                });
            }
        }
        for request in running.waiting {
            self.on_agent_request(id, agent, request).await;
        }
        // The Stop answers what the turn it cancelled waits on, as it would have at the replica it was made on.
        if stopped_before_link {
            self.answer_cancelled(id, "a Stop made before the link")
                .await;
        }
    }

    /// A newly started agent is up: what the last one left unfinished is ended, and anything sent while no agent was
    /// up runs now, as one turn.
    pub async fn agent_ready(
        self: &Arc<Self>,
        id: Uuid,
        agent: &Arc<AgentConn>,
        agent_session_id: String,
        agent_state: Value,
        pending: Option<Vec<Value>>,
    ) {
        if !self.live(id).state.lock().await.runs_on(agent) {
            return;
        }
        // Whatever the last agent had running went with it.
        self.close_open_tools(id).await;
        self.ready(id, agent, agent_session_id, agent_state, pending, true)
            .await
    }

    /// Fails the tool calls the session's log shows running: none runs any more, as the agent that ran them is gone.
    /// Only the log's last [`OPEN_TOOLS_LOOKBACK`] events are looked at.
    async fn close_open_tools(&self, id: Uuid) {
        let events = match self
            .store
            .events_before(id, i64::MAX, OPEN_TOOLS_LOOKBACK)
            .await
        {
            Ok(events) => events,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "reading the tool calls left running");
                return;
            }
        };
        for tool in open_tools(events.iter().map(|(_, _, update)| update)) {
            self.record(
                id,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": tool, "status": "failed"}),
            )
            .await;
        }
    }

    /// The agent is up; anything sent while it wasn't runs now, as one turn. `fresh`: it was started afresh, so a turn
    /// the last one's link went in ends here, decided under the lock that makes it ready, so a Stop before then holds.
    async fn ready(
        self: &Arc<Self>,
        id: Uuid,
        agent: &Arc<AgentConn>,
        agent_session_id: String,
        agent_state: Value,
        pending: Option<Vec<Value>>,
        fresh: bool,
    ) {
        let (queued, held, cut_off) = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            if !state.runs_on(agent) {
                return;
            }
            state.agent_session_id = Some(agent_session_id);
            state.agent_state = agent_state;
            state.loading = false;
            // A Stop made before this link has no turn to cancel: the agent isn't in one.
            state.stop_unlinked = None;
            let cut_off = if fresh { state.cut_off.take() } else { None };
            match cut_off {
                // It ends as its Stop would have ended it, had the agent answered that: what it carried isn't sent
                // again.
                Some((request, true)) => {
                    let before = state.in_flight.len();
                    state
                        .in_flight
                        .retain(|h| !(h.restored && h.request == Some(request)));
                    if state.in_flight.len() != before {
                        self.save_queue(id, &state).await;
                    }
                }
                Some((_, false)) => {
                    tracing::info!(session = %id, "a new agent carries on with the turn its link went in");
                    state.enqueue(notice_queued(CUT_OFF_NOTICE));
                    self.save_queue(id, &state).await;
                }
                None => {}
            }
            self.settle_restored(id, &mut state, &[]).await;
            if let Some(notice) = self.tools_arrived_with(id, agent).await {
                state.enqueue(notice_queued(&notice));
                self.save_queue(id, &state).await;
            }
            // A session waiting for its usage limit keeps its queue until then, and a queue of notes riding along
            // with the next turn waits for one rather than being it (#462).
            let queued = if asks_for_agent(&state.queue) && !state.held_for_limit() {
                std::mem::take(&mut state.queue)
            } else {
                Vec::new()
            };
            let held = self.hold(id, &mut state, &queued).await;
            if pending.is_some() || !queued.is_empty() {
                state.turn_running = true;
            } else {
                self.set_phase(id, Phase::Idle).await;
            }
            (queued, held, cut_off)
        };
        match cut_off {
            Some((_, true)) => self.turn_finished(id, agent, TurnEnd::Cancelled).await,
            Some((_, false)) => {
                let notice = json!({"type": "text", "text": CUT_OFF_NOTICE});
                self.record_notice(id, &notice, None, None).await;
            }
            None => {}
        }
        if pending.is_none() && queued.is_empty() {
            self.traces().start_ended(id, "ready");
            return;
        }
        if !queued.is_empty() {
            self.broadcast_queue(id).await;
        }
        tokio::spawn(
            self.clone()
                .run_queued(id, agent.clone(), pending, queued, held),
        );
    }

    /// Runs queued prompts (and a prompt the agent was holding, if any) as one turn, and answers each prompt
    /// with its outcome. Boxed because a turn ending starts the next queued one.
    pub fn run_queued(
        self: Arc<Self>,
        id: Uuid,
        taken_for: Arc<AgentConn>,
        pending: Option<Vec<Value>>,
        queued: Vec<Queued>,
        held: Option<Uuid>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            // Logged once: one sent again, after its link or the runtime went, may be logged already.
            for q in queued.iter() {
                let Some(qid) = q.id else { continue };
                if !self.store.has_message(id, qid).await.unwrap_or(false) {
                    self.record_message(id, &json!(q.blocks), false, q.id, q.edits)
                        .await;
                }
            }
            // A steer the agent wanted as a turn of its own is in the log now, so UIs stop showing it as steered in.
            let was_steer = {
                let live = self.live(id);
                let mut state = live.state.lock().await;
                let steer = state
                    .in_flight
                    .iter_mut()
                    .find(|h| held == Some(h.key) && h.steer);
                let was = steer
                    .map(|h| std::mem::replace(&mut h.steer, false))
                    .is_some();
                if was {
                    self.save_queue(id, &state).await;
                }
                was
            };
            if was_steer {
                self.broadcast_queue(id).await;
            }
            // Every file the turn links to is written while the first message is still stored, so a link that goes
            // meanwhile leaves it, and the rest of the batch, for the next agent rather than losing it.
            let (mut pending, mut queued) = (pending, queued);
            let originals: Vec<Vec<Value>> = queued.iter().map(|q| q.blocks.clone()).collect();
            // A turn waiting on its files is under way, which UIs offer to stop.
            if pending
                .iter()
                .flatten()
                .chain(queued.iter().flat_map(|q| q.blocks.iter()))
                .any(|b| uploads::linked(b).is_some())
            {
                // Under the lock a link's going takes, and only for the agent it was reserved on, so a link gone
                // meanwhile keeps the session shown disconnected.
                let live = self.live(id);
                let state = live.state.lock().await;
                if state
                    .agent
                    .as_ref()
                    .is_some_and(|a| Arc::ptr_eq(a, &taken_for))
                {
                    self.set_phase(id, Phase::Working).await;
                }
            }
            let pending_first = pending.is_some();
            let mut delivered = true;
            for blocks in pending
                .iter_mut()
                .chain(queued.iter_mut().map(|q| &mut q.blocks))
            {
                if self
                    .deliver_uploads(id, &taken_for, blocks, Some((pending_first, held)))
                    .await
                    .is_err()
                {
                    delivered = false;
                    break;
                }
            }
            // The notes about seen highlights come first, whatever order they joined the queue in (#462): a note leads
            // the user's message, which is what the prompt's guidance about them tells the agent to expect.
            let mut blocks: Vec<Value> = queued
                .iter()
                .filter(|q| q.ride_along)
                .flat_map(|q| q.blocks.iter().cloned())
                .collect();
            blocks.extend(pending.iter().flatten().cloned());
            blocks.extend(
                queued
                    .iter()
                    .filter(|q| !q.ride_along)
                    .flat_map(agent_blocks),
            );
            let notice = queued.iter().any(|q| q.notice);
            // One decision under the lock, so no other agent's readiness or turn can slip in between.
            let started = {
                let live = self.live(id);
                let mut state = live.state.lock().await;
                let current = state
                    .agent
                    .as_ref()
                    .is_some_and(|a| Arc::ptr_eq(a, &taken_for));
                let current = current && delivered;
                let cancel_first =
                    current && pending.is_some() && std::mem::take(&mut state.cancel_first);
                match (&state.agent_session_id, current) {
                    (Some(_), true) if cancel_first => {
                        // Stopped while its files were written: the first message isn't sent at all.
                        self.release(id, &mut state, held).await;
                        match self.store.clear_pending_prompt(id).await {
                            Ok(()) => {
                                live.end_work(&mut state);
                                let next = self.take_queue_to_run(id, &mut state).await;
                                Start::Cancelled(queued, next)
                            }
                            // Still stored, so it'd run on the next start: its callers hear the stop didn't hold,
                            // and nothing queued overtakes it.
                            Err(e) => {
                                tracing::error!(session = %id, error = %e, "clearing a stopped first message");
                                state.turn_running = false;
                                self.set_phase(id, Phase::Idle).await;
                                Start::Failed(queued)
                            }
                        }
                    }
                    (Some(agent_session_id), true) => {
                        let agent_session_id = agent_session_id.clone();
                        // The first message is kept until now, so an agent that went before it ran leaves it for
                        // the next; from here this turn has it.
                        let cleared = match pending {
                            Some(_) => self.store.clear_pending_prompt(id).await,
                            None => Ok(()),
                        };
                        match cleared {
                            Ok(()) => {
                                self.set_phase(id, Phase::Working).await;
                                turn_started();
                                Start::Run(agent_session_id, queued)
                            }
                            Err(e) => {
                                tracing::error!(session = %id, error = %e, "clearing the first message");
                                self.release(id, &mut state, held).await;
                                state.turn_running = false;
                                self.set_phase(id, Phase::Idle).await;
                                Start::Failed(queued)
                            }
                        }
                    }
                    _ if state.stopped => {
                        self.release(id, &mut state, held).await;
                        Start::Stopped(queued)
                    }
                    _ => {
                        // Taken for an agent that's gone: everything goes back, ahead of what's queued since,
                        // recorded already so not shown as waiting behind a turn. A newer agent that's up and idle
                        // runs it now. The first message isn't requeued: it's still stored, and the next agent to
                        // be ready reads it from there.
                        // As they came, so a file that failed or was refused this time is tried again with them.
                        let requeued =
                            queued.into_iter().zip(originals).map(|(q, blocks)| Queued {
                                id: None,
                                blocks,
                                ..q
                            });
                        let rest = std::mem::take(&mut state.queue);
                        state.queue = requeued.chain(rest).collect();
                        self.release(id, &mut state, held).await;
                        self.save_queue(id, &state).await;
                        let idle = state.agent_session_id.is_some()
                            && !state.turn_running
                            && !state.held_for_limit()
                            && asks_for_agent(&state.queue);
                        match (state.agent.clone(), idle) {
                            (Some(agent), true) => {
                                state.turn_running = true;
                                let taken = std::mem::take(&mut state.queue);
                                let held = self.hold(id, &mut state, &taken).await;
                                Start::Requeued(Some((agent, taken, held)))
                            }
                            _ => Start::Requeued(None),
                        }
                    }
                }
            };
            let (agent_session_id, queued) = match started {
                Start::Run(agent_session_id, queued) => (agent_session_id, queued),
                Start::Stopped(queued) => {
                    for reply in queued.into_iter().filter_map(|q| q.reply) {
                        let _ = reply.send(Err(RpcError::of(
                            ErrorKind::Conflict,
                            "the session was stopped",
                        )));
                    }
                    return;
                }
                Start::Cancelled(queued, next) => {
                    for reply in queued.into_iter().filter_map(|q| q.reply) {
                        let _ = reply.send(Ok(json!({"stopReason": "cancelled"})));
                    }
                    self.run_taken(id, &taken_for, next).await;
                    return;
                }
                Start::Failed(queued) => {
                    for reply in queued.into_iter().filter_map(|q| q.reply) {
                        let _ = reply.send(Err(RpcError::of(
                            ErrorKind::Internal,
                            "the session's store failed; try again",
                        )));
                    }
                    return;
                }
                Start::Requeued(next) => {
                    self.broadcast_queue(id).await;
                    if let Some((agent, queued, held)) = next {
                        tokio::spawn(self.clone().run_queued(id, agent, None, queued, held));
                    }
                    return;
                }
            };
            let agent = taken_for;
            let result = self
                .turn_on(id, &agent, &agent_session_id, blocks, notice, held, true)
                .await;
            if let Err(e) = &result {
                tracing::warn!(session = %id, error = %e, "queued prompt failed");
            }
            for reply in queued.into_iter().filter_map(|q| q.reply) {
                let _ = reply.send(result.clone());
            }
        })
    }

    /// Keeps the session's queue in the store as it is now, so a restart doesn't lose it (#39). Called under the
    /// session's state lock, right after the queue changes. Says whether it was kept.
    async fn save_queue(&self, id: Uuid, state: &LiveState) -> bool {
        let queue = stored_queue(state);
        let saved = self
            .fenced(id, &state.lease, |fence| {
                self.store.save_queue(id, &queue, fence)
            })
            .await;
        match saved {
            Ok(Fenced::Written(())) => true,
            Ok(Fenced::Stale) => false,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "keeping the session's queue");
                false
            }
        }
    }

    /// Keeps `batch` in the stored queue while it's on its way to the agent; under the state lock.
    async fn hold(&self, id: Uuid, state: &mut LiveState, batch: &[Queued]) -> Option<Uuid> {
        self.hold_kept(id, state, batch).await.0
    }

    /// Like `hold`, for a steer of the user's, which UIs are shown until the agent takes it.
    async fn hold_steer(&self, id: Uuid, state: &mut LiveState, steer: &Queued) -> Option<Uuid> {
        let key = self.hold(id, state, std::slice::from_ref(steer)).await?;
        if let Some(held) = state.in_flight.iter_mut().find(|h| h.key == key) {
            held.steer = true;
        }
        self.save_queue(id, state).await;
        Some(key)
    }

    /// Like `hold`, and says whether the stored queue was kept.
    async fn hold_kept(
        &self,
        id: Uuid,
        state: &mut LiveState,
        batch: &[Queued],
    ) -> (Option<Uuid>, bool) {
        if batch.is_empty() {
            return (None, true);
        }
        let key = push_held(state, batch);
        let kept = self.save_queue(id, state).await;
        (Some(key), kept)
    }

    /// A held batch was sent as `request`, a turn or a steer.
    async fn sent(&self, id: Uuid, key: Option<Uuid>, request: i64, turn: bool) {
        let live = self.live(id);
        let mut state = live.state.lock().await;
        self.note_sent(id, &mut state, key, request, turn).await;
    }

    /// `sent`, under the state lock.
    async fn note_sent(
        &self,
        id: Uuid,
        state: &mut LiveState,
        key: Option<Uuid>,
        request: i64,
        turn: bool,
    ) {
        let Some(key) = key else {
            return;
        };
        if let Some(held) = state.in_flight.iter_mut().find(|h| h.key == key) {
            held.request = Some(request);
            held.turn = turn;
            self.save_queue(id, state).await;
        }
    }

    /// Held batches a restart left, once the agent's open requests are known (`(id, whether it's a steer)`): a turn
    /// the agent has open has its batch; a steer it has open stays held until it's answered, as it may yet be
    /// refused; the rest go back to the front of the queue. Under the state lock.
    async fn settle_restored(&self, id: Uuid, state: &mut LiveState, open: &[(i64, bool)]) {
        if !state.in_flight.iter().any(|h| h.restored) {
            return;
        }
        let (restored, current): (Vec<Held>, Vec<Held>) = std::mem::take(&mut state.in_flight)
            .into_iter()
            .partition(|h| h.restored);
        state.in_flight = current;
        let open_as = |held: &Held| {
            held.request
                .and_then(|r| open.iter().find(|(o, _)| *o == r).map(|(_, steer)| *steer))
        };
        let (open_steers, rest): (Vec<Held>, Vec<Held>) =
            restored.into_iter().partition(|h| open_as(h) == Some(true));
        state
            .in_flight
            .extend(open_steers.into_iter().map(|h| Held {
                restored: false,
                ..h
            }));
        let resent = rest
            .into_iter()
            .filter(|h| open_as(h).is_none())
            .flat_map(|h| h.stored)
            .map(|q| unstored(&q));
        let since = std::mem::take(&mut state.queue);
        state.queue = resent.chain(since).collect();
        self.save_queue(id, state).await;
    }

    /// A held batch reached the agent, or went back to the queue; under the state lock.
    async fn release(&self, id: Uuid, state: &mut LiveState, key: Option<Uuid>) {
        let Some(key) = key else {
            return;
        };
        let before = state.in_flight.len();
        state.in_flight.retain(|h| h.key != key);
        if state.in_flight.len() != before {
            self.save_queue(id, state).await;
        }
    }

    /// What was held and couldn't be delivered goes back to the queue, `put` there with what the store kept of it,
    /// and runs now if the agent is idle, e.g. because the turn it was steered into ended meanwhile.
    async fn requeue_held(
        self: &Arc<Self>,
        id: Uuid,
        key: Uuid,
        put: impl FnOnce(&mut Vec<Queued>, Vec<Queued>),
    ) {
        let next = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let Some(held) = state.in_flight.iter().find(|h| h.key == key) else {
                return;
            };
            let back: Vec<Queued> = held.stored.iter().map(unstored).collect();
            put(&mut state.queue, back);
            self.release(id, &mut state, Some(key)).await;
            let idle = state.agent_session_id.is_some()
                && !state.turn_running
                && !state.stopped
                && !state.held_for_limit()
                && asks_for_agent(&state.queue);
            match (state.agent.clone(), idle) {
                (Some(agent), true) => {
                    state.turn_running = true;
                    let queued = std::mem::take(&mut state.queue);
                    let held = self.hold(id, &mut state, &queued).await;
                    Some((agent, queued, held))
                }
                _ => None,
            }
        };
        self.broadcast_queue(id).await;
        if let Some((agent, queued, held)) = next {
            tokio::spawn(self.clone().run_queued(id, agent, None, queued, held));
        }
    }

    /// The answer to a steer a restart left open: taken, it's let go, and the user's messages in it are logged as
    /// steered in; refused or failed, it goes back to the queue, as a live steer's would.
    async fn steer_answered(
        self: &Arc<Self>,
        id: Uuid,
        request: i64,
        answer: Result<Value, RpcError>,
    ) {
        let held = {
            let live = self.live(id);
            let state = live.state.lock().await;
            state
                .in_flight
                .iter()
                .find(|h| h.request == Some(request))
                .map(|h| (h.key, h.stored.iter().map(unstored).collect::<Vec<_>>()))
        };
        let Some((key, carried)) = held else {
            return;
        };
        match answer {
            Ok(result) if result["outcome"] != "promptRequired" => {
                for q in carried.iter().filter(|q| q.id.is_some()) {
                    self.record_user_message(id, &json!(q.blocks), true, q.id)
                        .await;
                }
                {
                    let live = self.live(id);
                    let mut state = live.state.lock().await;
                    self.release(id, &mut state, Some(key)).await;
                }
                self.broadcast_queue(id).await;
            }
            _ => {
                self.requeue_held(id, key, |queue, back| queue.extend(back))
                    .await
            }
        }
    }

    /// Puts back the queues a restart left in the store: ahead of anything queued since, and run once each session's
    /// agent is up, waking a parked session for them as a new message would. Their callers are gone, so nobody
    /// waits on the outcome; the transcript shows it. Reads everything it needs before changing anything, so on an
    /// error nothing is restored and the stored queues stay as they were, for the caller to try again.
    pub async fn restore_queues(self: &Arc<Self>) -> sqlx::Result<()> {
        let mut restoring = Vec::new();
        for (id, stored) in self.store.queues().await? {
            let (restored, held) = self.unstored_queue(id, stored).await?;
            restoring.push((id, restored, held));
        }
        for (id, restored, held) in restoring {
            self.put_back_queue(id, restored, held).await;
        }
        Ok(())
    }

    /// Session `id`'s queue as the store kept it: what was queued, less what the user took back, and the batches that
    /// were on their way to the agent.
    async fn unstored_queue(
        &self,
        id: Uuid,
        stored: Vec<Value>,
    ) -> sqlx::Result<(Vec<Queued>, Vec<Held>)> {
        // What was on its way to the agent waits, held, until its agent says what it has.
        let mut held: Vec<Held> = Vec::new();
        let mut restored: Vec<Queued> = Vec::new();
        for q in stored {
            if q["held"].is_object() {
                let key = q["held"]["batch"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_default();
                let mut entry = q.clone();
                if let Some(entry) = entry.as_object_mut() {
                    entry.remove("held");
                }
                match held.iter_mut().find(|h| h.key == key) {
                    Some(batch) => batch.stored.push(entry),
                    None => held.push(Held {
                        key,
                        request: q["held"]["request"].as_i64(),
                        restored: true,
                        turn: false,
                        steer: q["held"]["steer"] == true,
                        stored: vec![entry],
                    }),
                }
            } else {
                let queued = unstored(&q);
                // Taken back before a restart that came before its queue was saved without it.
                if let Some(qid) = queued.id
                    && self.store.message_removed(id, qid).await?
                {
                    continue;
                }
                restored.push(queued);
            }
        }
        Ok((restored, held))
    }

    /// Puts session `id`'s kept queue back ([`Hub::restore_queues`]).
    async fn put_back_queue(self: &Arc<Self>, id: Uuid, restored: Vec<Queued>, held: Vec<Held>) {
        let nothing = restored.is_empty() && held.is_empty();
        // Read before the queue is put back, which takes both.
        let asks = asks_for_agent(&restored);
        let on_its_way = !held.is_empty();
        let messages = restored.iter().any(|q| !q.notice && !q.ride_along);
        let news = if restored.iter().any(|q| q.own_work) {
            WakeFor::OwnWork
        } else {
            WakeFor::News
        };
        {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let since = std::mem::take(&mut state.queue);
            state.queue = restored.into_iter().chain(since).collect();
            state.in_flight.extend(held);
            state.renumber();
            self.save_queue(id, &state).await;
        }
        if nothing {
            return;
        }
        self.broadcast_queue(id).await;
        // One waiting for its usage limit is woken when that ends.
        if self.limited_until(id).await.is_some() {
            return;
        }
        // Notes riding along, about seen highlights (#462) or news that's information only (#539), wait for the
        // session's next turn rather than waking it; what was on its way to the agent does wake it, since the
        // agent has to say whether it ever got it. Woken for nothing but news, it's woken as for news.
        if !asks && !on_its_way {
            return;
        }
        if !messages && !on_its_way {
            self.wake_for_news(id, news);
            return;
        }
        if let Err(e) = self.wake_for_message(id).await {
            tracing::warn!(session = %id, error = %e.message, "waking a session for its queued messages");
        }
    }

    /// The `_sloppod/queue` notification for the messages waiting behind the running turn, and the user's steers
    /// the agent hasn't taken yet.
    fn queue_notification(id: Uuid, state: &LiveState) -> Value {
        let messages: Vec<Value> = state
            .queue
            .iter()
            .filter_map(|q| {
                q.id.map(|qid| match q.edits {
                    Some(edits) => json!({"id": qid, "prompt": q.blocks, "edits": edits}),
                    None => json!({"id": qid, "prompt": q.blocks}),
                })
            })
            .collect();
        let steering: Vec<Value> = state
            .in_flight
            .iter()
            .filter(|h| h.steer)
            .flat_map(|h| h.stored.iter())
            .filter(|q| q["id"].is_string())
            .map(|q| json!({"id": q["id"], "prompt": q["blocks"]}))
            .collect();
        notification(
            "_sloppod/queue",
            json!({"sessionId": id, "messages": messages, "steering": steering}),
        )
    }

    async fn broadcast_queue(&self, id: Uuid) {
        let (message, changed) = {
            let live = self.live(id);
            let state = live.state.lock().await;
            let message = Self::queue_notification(id, &state);
            let queued = waiting_behind(&state.queue);
            let changed =
                std::mem::replace(&mut *live.queued.lock().expect("hub lock"), queued) != queued;
            (message, changed)
        };
        self.broadcast(id, UiEvent::Notification { seq: None, message });
        // Once stored: when that has to wait, the push that stores it tells them.
        if changed && !matches!(self.store_live(id).await, Stored::Due(_)) {
            self.touch(id);
        }
    }

    pub async fn set_loading(&self, id: Uuid, loading: bool) {
        self.live(id).state.lock().await.loading = loading;
    }

    pub async fn detach_agent(&self, id: Uuid, agent: &Arc<AgentConn>) {
        // A link this hub redirected as it hands the session off ([`Hub::hand_off_all`]) is the next owner's to take
        // over, turn and requests and all: the hand-off detaches it only if it keeps the session.
        if agent.redirected() {
            return;
        }
        self.detach(id, agent).await;
    }

    async fn detach(&self, id: Uuid, agent: &Arc<AgentConn>) {
        let resolved: Vec<(u64, Option<String>)> = {
            // A link this hub dropped finds no entry, and makes none: the session's next entry loads its state afresh.
            let Some(live) = self.existing(id) else {
                return;
            };
            let mut state = live.state.lock().await;
            if !state.runs_on(agent) {
                return;
            }
            state.agent = None;
            state.link_lost(agent);
            state.agent_session_id = None;
            state.turn_running = false;
            *live.commands.lock().expect("hub lock") = None;
            live.end_work(&mut state);
            self.traces().agent_idle(id, "disconnected", None);
            let resolved = take_agent_permissions(&mut state);
            live.sync_asks(&mut state);
            // After its requests are taken, so the phase goes out, and is stored, with them closed.
            self.set_phase(id, Phase::Disconnected).await;
            resolved
        };
        self.resolve_permissions(id, resolved);
    }

    /// Handles a notification from the agent on `agent`. One from a link since replaced is stale, from an agent the
    /// session no longer runs on, and is dropped (#57).
    pub async fn on_agent_notification(
        self: &Arc<Self>,
        id: Uuid,
        agent: &Arc<AgentConn>,
        message: Value,
    ) {
        let live = self.live(id);
        // A URL elicitation the server has finished with, which the agent passes on as it heard (#481).
        if message["method"] == "elicitation/complete" {
            if !live.state.lock().await.runs_on(agent) {
                return;
            }
            self.completed_elicitation(id, &message["params"]).await;
            return;
        }
        if message["method"] != "session/update" {
            tracing::debug!(session = %id, method = %message["method"], "ignoring agent notification");
            return;
        }
        let update = message["params"]["update"].clone();
        let own_turn_limited = {
            let mut state = live.state.lock().await;
            if state.loading || !state.runs_on(agent) {
                return;
            }
            self.heard_from_agent(id);
            state.background.note(&update, Instant::now());
            if !state.turn_running {
                if works(&update) {
                    self.traces().agent_working(id);
                } else if Silence::of(&update) == Silence::Starts {
                    self.traces().agent_idle(id, "ended", origin(&update));
                }
            }
            match Silence::of(&update) {
                // A stopped turn ends stopped: the result its Stop brings starts no silence.
                Silence::Starts
                    if state.turn_running
                        && !state.stopped_prompt.as_ref().is_some_and(|(a, r)| {
                            Arc::ptr_eq(a, agent) && Some(*r) == state.prompt_request
                        }) =>
                {
                    let since = tokio::time::Instant::now();
                    state.silent_since = Some(since);
                    let after = *self.settle_silent_after.lock().unwrap();
                    if let Some(after) = after {
                        tokio::spawn(self.clone().settle_if_silent(id, since, after));
                    }
                }
                Silence::Neither => {}
                _ => state.silent_since = None,
            }
            if update["sessionUpdate"] == "usage_update"
                && let Some(usage_seen) = self.usage_seen.lock().unwrap().clone()
            {
                tokio::spawn(usage_seen(id, update.clone()));
            }
            if update["sessionUpdate"] == "current_mode_update"
                && let Some(mode) = update.get("currentModeId")
            {
                state.agent_state["modes"]["currentModeId"] = mode.clone();
            }
            if update["sessionUpdate"] == "compaction_update" {
                if update["status"] == "in_progress" {
                    state.compacting = true;
                } else {
                    state.compacting = false;
                    live.boundary.notify_waiters();
                }
            }
            if let Some(tool) = update["toolCallId"].as_str() {
                match update["status"].as_str() {
                    Some("completed" | "failed") => {
                        if state.tools.remove(tool).is_some() {
                            live.boundary.notify_waiters();
                        }
                    }
                    Some("pending" | "in_progress") => {
                        track_tool(&mut state.tools, tool, &update);
                    }
                    _ if update["sessionUpdate"] == "tool_call" => {
                        track_tool(&mut state.tools, tool, &update);
                    }
                    _ => {}
                }
            }
            // A turn the hub didn't send, which Claude Code started on its own, stopped at the usage limit: it has no
            // prompt to fail, so it waits for the reset as a sent one would. Until that's worked out, the session is
            // held as limited, so nothing starts a turn in between. One already waiting has nothing to learn from it,
            // and its wait's timer carries it on.
            let said_limit = update["sessionUpdate"] == "agent_message_chunk"
                && limits::says_limits_as_text(&state.agent_state)
                && update["content"]["text"]
                    .as_str()
                    .is_some_and(limits::is_limit_message);
            if state.turn_running && update["sessionUpdate"] == "agent_message_chunk" {
                state.limit_said = said_limit;
            }
            let limited = !state.turn_running && !state.held_for_limit() && said_limit;
            if limited {
                state.limit_pending = Some(agent.clone());
            }
            limited
        };
        if update["sessionUpdate"] == "session_info_update"
            && let Some(title) = update["title"].as_str()
        {
            match self.store.set_auto_title(id, title).await {
                Ok(true) => self.broadcast_session(id).await,
                Ok(false) => {}
                Err(e) => tracing::warn!(session = %id, error = %e, "setting title"),
            }
        }
        self.record(id, update).await;
        if own_turn_limited {
            self.turn_finished(id, agent, TurnEnd::Limited(None)).await;
        }
    }

    /// Handles a request from the agent: permission requests and questions, which the UIs answer.
    pub async fn on_agent_request(&self, id: Uuid, agent: &Arc<AgentConn>, message: Value) {
        let request_id = message["id"].clone();
        let method = message["method"].as_str().unwrap_or_default().to_owned();
        if !matches!(
            method.as_str(),
            "session/request_permission" | "elicitation/create"
        ) {
            agent.respond(
                request_id,
                Err(RpcError::new(
                    -32601,
                    format!("{} is not supported by sloppod", message["method"]),
                )),
            );
            return;
        }
        let mut params = message["params"].clone();
        params["sessionId"] = json!(id);
        let pid = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            if !state.runs_on(agent) {
                agent.respond(
                    request_id,
                    Err(RpcError::of(
                        ErrorKind::Conflict,
                        "this agent connection was replaced",
                    )),
                );
                return;
            }
            // What the UIs are told about a request of the agent's own, alongside the agent's `_meta` (#481): which
            // MCP server asked, as far as that can be told, and an id of the request's own — the agent's
            // `elicitationId` is the server's to choose, and two servers can choose the same one, so it isn't one a
            // UI can tell a request sent again (after a reconnect) from a new one by. Kept with the request itself,
            // so it's the same every time it's sent.
            if method == "elicitation/create" {
                let mut meta = params["_meta"].clone();
                if !meta.is_object() {
                    meta = json!({});
                }
                if !meta["sloppod"].is_object() {
                    meta["sloppod"] = json!({});
                }
                meta["sloppod"]["cardId"] = json!(Uuid::new_v4().to_string());
                if let Some(server) = eliciting_server(&state.tools, &params) {
                    meta["sloppod"]["server"] = json!(server);
                }
                params["_meta"] = meta;
            }
            // A URL elicitation the server's own completion could settle, unless another open question answers to
            // the same server-chosen id: then neither is, for as long as they're open (#481).
            let mut completable =
                method == "elicitation/create" && params["elicitationId"].is_string();
            if let Some(elicitation_id) = params["elicitationId"].as_str() {
                for open in state.permissions.values_mut() {
                    if open.params["elicitationId"].as_str() == Some(elicitation_id) {
                        open.completable = false;
                        completable = false;
                    }
                }
            }
            state.next_permission += 1;
            let pid = state.next_permission;
            state.permissions.insert(
                pid,
                Permission {
                    method: method.clone(),
                    params: params.clone(),
                    asker: Asker::Agent {
                        request_id,
                        agent: agent.clone(),
                    },
                    completable,
                },
            );
            live.sync_asks(&mut state);
            self.set_phase(id, Phase::Waiting).await;
            pid
        };
        self.broadcast(
            id,
            UiEvent::PermissionRequest {
                id: pid,
                method,
                params,
            },
        );
        self.broadcast_session(id).await;
    }

    /// The server's own URL elicitation is done — the user opened the link and finished what it asked for there — as
    /// the agent passes on with `elicitation/complete` (#481): the card closes for every UI and the question stops
    /// counting as waiting, the request the agent may still be holding is answered as the user having accepted it
    /// (they did, through the link), and the chat is told, so a card that goes isn't the only sign.
    async fn completed_elicitation(self: &Arc<Self>, id: Uuid, params: &Value) {
        let Some(elicitation_id) = params["elicitationId"].as_str() else {
            tracing::debug!(session = %id, "an elicitation completed without naming itself");
            return;
        };
        let open = {
            let live = self.live(id);
            let state = live.state.lock().await;
            state
                .permissions
                .iter()
                .find(|(_, p)| p.params["elicitationId"].as_str() == Some(elicitation_id))
                .map(|(pid, p)| (*pid, p.completable))
        };
        // One that isn't open any more: answered meanwhile, or never shown here.
        let Some((pid, completable)) = open else {
            tracing::debug!(session = %id, elicitation = %elicitation_id, "an elicitation completed that wasn't open");
            return;
        };
        // The id is the server's to choose and the notification says nothing else, so when another of the session's
        // open questions answers to it too, this would be a guess at which server finished: it stays the user's to
        // answer (#481).
        if !completable {
            tracing::debug!(session = %id, elicitation = %elicitation_id, "an elicitation completed whose id is shared; leaving it to the user");
            return;
        }
        self.answer_permission(id, pid, Ok(json!({"action": "accept"})), "the server")
            .await;
        self.record(
            id,
            json!({
                "sessionUpdate": "notice",
                "severity": "info",
                "title": "Link completed",
                "description": "The server finished what it asked for through the link.",
            }),
        )
        .await;
    }

    /// The first answer to a permission request wins; later ones are ignored. `by` says who answered, for the log.
    pub async fn answer_permission(
        self: &Arc<Self>,
        id: Uuid,
        pid: u64,
        result: Result<Value, RpcError>,
        by: &str,
    ) {
        // The UI took `pid` from this replica's hub: an `ask_user` question it shows goes to the owner by the question's
        // own id, as the owner may number it otherwise.
        let question = match self.existing(id) {
            Some(live) => {
                live.state
                    .lock()
                    .await
                    .permissions
                    .get(&pid)
                    .and_then(|p| match &p.asker {
                        Asker::Tool { key, .. } => Some(*key),
                        _ => None,
                    })
            }
            None => None,
        };
        let forwarded = self
            .forward(id, || {
                let (result, error) = match &result {
                    Ok(answer) => (Some(answer.clone()), None),
                    Err(e) => (None, serde_json::to_value(e).ok()),
                };
                crate::handle::Call::Answer {
                    request: pid,
                    question,
                    result,
                    error,
                    by: by.to_owned(),
                }
            })
            .await;
        match forwarded {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(e) => tracing::warn!(session = %id, error = %e, "answering at the session's owner"),
        }
        let permission = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let permission = state.permissions.remove(&pid);
            live.sync_asks(&mut state);
            let blocked = |p: &Permission| matches!(p.asker, Asker::Agent { .. });
            let agent_asked = permission.as_ref().is_some_and(blocked);
            if agent_asked {
                live.boundary.notify_waiters();
            }
            if agent_asked && !state.permissions.values().any(blocked) && state.agent.is_some() {
                let phase = if state.turn_running {
                    Phase::Working
                } else {
                    Phase::Idle
                };
                self.set_phase(id, phase).await;
            }
            permission
        };
        let Some(permission) = permission else {
            tracing::debug!(session = %id, permission = pid, by, "ignoring an answer to a settled permission request");
            return;
        };
        self.broadcast_session(id).await;
        let tool_call_id = tool_call_id(&permission.params);
        tracing::info!(
            session = %id,
            permission = pid,
            method = %permission.method,
            tool_call = tool_call_id.as_deref().unwrap_or_default(),
            outcome = %answer_outcome(&result),
            by,
            "permission request answered"
        );
        match permission.asker {
            Asker::Agent { request_id, agent } => {
                // Its supervisor still has the request waiting, and reports it to the next link, which asks again: the
                // link went, or was redirected as this replica hands the session off.
                if !agent.respond(request_id, result) {
                    tracing::info!(session = %id, permission = pid, "the answer didn't reach the agent; it's asked again once the agent links");
                }
            }
            Asker::Tool { key, questions } => {
                let answer = result.unwrap_or_else(|_| json!({"action": "cancel"}));
                // The notice is kept until it reaches the agent, so the question can go once that's stored. If it
                // couldn't be, the question stays stored and comes back after a restart rather than both being lost.
                let kept = self
                    .notify(id, crate::questions::answer_text(&questions, &answer))
                    .await;
                if !kept {
                    tracing::warn!(session = %id, "keeping an answered question, as its answer couldn't be stored");
                } else {
                    match self.store.forget_question(key).await {
                        Ok(Some(asked)) => {
                            let how = answer["action"].as_str().unwrap_or("cancel");
                            self.trace_question(id, asked, how);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::warn!(session = %id, error = %e, "forgetting an answered question")
                        }
                    }
                }
            }
        }
        self.broadcast(
            id,
            UiEvent::PermissionResolved {
                id: pid,
                tool_call_id,
            },
        );
    }

    async fn agent_for(&self, id: Uuid) -> Result<(Arc<AgentConn>, String), RpcError> {
        let live = self.live(id);
        let state = live.state.lock().await;
        match (&state.agent, &state.agent_session_id) {
            (Some(agent), Some(sid)) => Ok((agent.clone(), sid.clone())),
            _ => Err(RpcError::of(
                ErrorKind::Unavailable,
                "the session's agent isn't running yet; try again shortly",
            )),
        }
    }

    /// Records what the user sent, under the id their UI gave it if any, so a UI that lost its connection can
    /// tell whether it arrived.
    pub async fn record_user_message(
        &self,
        id: Uuid,
        prompt: &Value,
        steering: bool,
        message_id: Option<Uuid>,
    ) {
        self.record_message(id, prompt, steering, message_id, None)
            .await
    }

    /// [`Hub::record_user_message`], for a message that may be an edit of the one `edits` names (#47): marked
    /// `_meta.sloppod.edits` with its id, so UIs fold that one, and what came after it, under this one.
    async fn record_message(
        &self,
        id: Uuid,
        prompt: &Value,
        steering: bool,
        message_id: Option<Uuid>,
        edits: Option<Uuid>,
    ) {
        let message_id = message_id.unwrap_or_else(Uuid::new_v4);
        for block in prompt.as_array().into_iter().flatten() {
            let mut update = json!({"sessionUpdate": "user_message_chunk", "messageId": message_id, "content": block});
            if steering {
                update["_meta"] = json!({"sloppod": {"steering": true}});
            }
            if let Some(edits) = edits {
                update["_meta"]["sloppod"]["edits"] = json!(edits);
            }
            self.record(id, update).await;
        }
    }

    /// Whether `params` would be a new message to the session: not one it received, has queued or had taken back,
    /// which [`Hub::prompt`] answers without running. Read before a model the user picked is moved onto (#461), so a
    /// UI sending a message again doesn't start the agent again.
    pub async fn is_new_prompt(&self, id: Uuid, params: &Value) -> Result<bool, RpcError> {
        let Some(message_id) = client_message_id(params) else {
            return Ok(true);
        };
        let failed = |e: sqlx::Error| RpcError::internal(e);
        if self
            .store
            .has_message(id, message_id)
            .await
            .map_err(failed)?
            || self
                .store
                .message_removed(id, message_id)
                .await
                .map_err(failed)?
        {
            return Ok(false);
        }
        let live = self.live(id);
        let state = live.state.lock().await;
        Ok(!has_queued(&state, message_id))
    }

    /// Starts a turn, or queues the prompt until the agent is up or the running turn ends; resolves when its
    /// turn ends.
    pub async fn prompt(self: &Arc<Self>, id: Uuid, params: Value) -> Result<Value, RpcError> {
        self.prompt_editing(id, params, None).await
    }

    /// [`Hub::prompt`], for a message that may replace the one `edits` names (#47).
    async fn prompt_editing(
        self: &Arc<Self>,
        id: Uuid,
        params: Value,
        edits: Option<Uuid>,
    ) -> Result<Value, RpcError> {
        let blocks = params["prompt"].as_array().cloned().unwrap_or_default();
        let message_id = client_message_id(&params);
        // A UI sends a message again when it can't tell whether the first send arrived, e.g. after a reload; it
        // doesn't run twice. A UI can't always tell: it only has the latest of a long session's history.
        let failed = |e: sqlx::Error| RpcError::internal(e);
        let received = match message_id {
            Some(message_id) => self
                .store
                .has_message(id, message_id)
                .await
                .map_err(failed)?,
            None => false,
        };
        let logged_as = message_id.unwrap_or_else(Uuid::new_v4);
        let sender = params["_meta"]["traceparent"]
            .as_str()
            .filter(|traceparent| crate::traces::remote(traceparent).is_some())
            .map(str::to_owned);
        let mut cancelled = false;
        let live = self.live(id);
        // Nor is one this replica can't keep: it stepped down, or another replica owns the session (ADR 38).
        let owning = self.owning().map_err(|_| not_admitted())?;
        {
            let mut lease = live.lease.lock().await;
            self.reclaim(id, &mut lease)
                .await
                .map_err(|_| not_admitted())?;
            if *lease == Lease::Lost {
                drop(lease);
                self.lose(id, &live.lease);
            }
        }
        if !live.owned().await {
            return Err(not_admitted());
        }
        let (queued, behind_turn, held) = {
            let mut state = live.state.lock().await;
            // Nor does one the user took back out of the queue, sent again by a UI that didn't hear so. Read under
            // the lock taking it back holds, so a resend can't miss a removal that's under way.
            if let Some(message_id) = message_id
                && self
                    .store
                    .message_removed(id, message_id)
                    .await
                    .map_err(failed)?
            {
                return Ok(json!({"stopReason": "cancelled"}));
            }
            if received || message_id.is_some_and(|m| has_queued(&state, m)) {
                return Ok(
                    json!({"stopReason": "end_turn", "_meta": {"sloppod": {"alreadyReceived": true}}}),
                );
            }
            // An edit (#47) is checked and reserved under one lock with every other message's admission, so none
            // can come between; the turn it stops is the one running now, its message the one edited.
            if let Some(edits) = edits {
                self.editable(id, &state, edits).await?;
                if state.turn_running {
                    // On a redirected link the edit itself is refused too, and sent again to the next owner.
                    let _ = self.cancel_locked(id, &mut state, "an edit of the user's message");
                    cancelled = true;
                }
            }
            let agent_up = state.agent.is_some() && state.agent_session_id.is_some();
            // While the session waits for its usage limit, messages queue as they do behind a turn.
            if agent_up && !state.turn_running && !state.held_for_limit() {
                state.turn_running = true;
                let turn = Queued {
                    id: Some(logged_as),
                    blocks: blocks.clone(),
                    notice: false,
                    ride_along: false,
                    own_work: false,
                    reply: None,
                    edits,
                    trace: sender.clone(),
                    seq: 0,
                };
                let held = self.hold(id, &mut state, std::slice::from_ref(&turn)).await;
                (None, false, held)
            } else {
                // Shown as waiting, and not waking a parked session, unless it waits only for the agent to be up.
                let waiting = agent_up || state.held_for_limit();
                let (reply, receiver) = oneshot::channel();
                state.enqueue(Queued {
                    id: waiting.then_some(logged_as),
                    blocks: blocks.clone(),
                    notice: false,
                    ride_along: false,
                    own_work: false,
                    reply: Some(reply),
                    edits,
                    trace: sender.clone(),
                    seq: 0,
                });
                self.save_queue(id, &state).await;
                // A pod waiting to try preparing again after it failed tries at once for the user.
                if !waiting && let Some(agent) = &state.agent {
                    agent.retry_launch();
                }
                (Some(receiver), waiting, None)
            }
        };
        // Its admission lost the lease (ADR 38): another replica claimed the session, and the entry is gone with what it
        // kept, or this one stepped down meanwhile (so its queue's save may have been refused), and what it admitted is
        // taken back out. The message isn't logged or sent here, and the caller is told to send it again.
        if self.owning().ok() != Some(owning) || !live.owned().await {
            let mut state = live.state.lock().await;
            match queued {
                Some(receiver) => {
                    drop(receiver);
                    state
                        .queue
                        .retain(|q| !q.reply.as_ref().is_some_and(|r| r.is_closed()));
                }
                None => {
                    state.in_flight.retain(|h| Some(h.key) != held);
                    state.turn_running = false;
                }
            }
            return Err(not_admitted());
        }
        // Held no longer than admission, or a prompt waiting in the queue would keep the entry from being dropped.
        drop(live);
        if cancelled {
            self.answer_cancelled(id, "an edit of the user's message")
                .await;
        }
        if behind_turn {
            self.broadcast_queue(id).await;
        } else {
            self.record_message(id, &params["prompt"], false, Some(logged_as), edits)
                .await;
        }
        if queued.is_some() && !behind_turn {
            self.wake_for_message(id).await?;
        }
        match queued {
            Some(receiver) => receiver.await.unwrap_or_else(|_| {
                Err(RpcError::of(
                    ErrorKind::Conflict,
                    "the session stopped before the prompt ran",
                ))
            }),
            None => {
                let led = edits.map(|_| json!({"type": "text", "text": EDITED_LINE}));
                self.run_turn(id, led.into_iter().chain(blocks).collect(), held)
                    .await
            }
        }
    }

    /// Runs one turn; the caller has set `turn_running`. Messages queued behind it run as the next turn.
    /// The spans that sent the messages batch `held` carries, which its turn links to.
    async fn senders(&self, id: Uuid, held: Option<Uuid>) -> Vec<crate::traces::SpanContext> {
        let Some(held) = held else {
            return Vec::new();
        };
        if !self.traces().on() {
            return Vec::new();
        }
        let live = self.live(id);
        let state = live.state.lock().await;
        state
            .in_flight
            .iter()
            .filter(|h| h.key == held)
            .flat_map(|h| h.stored.iter())
            .filter_map(|q| q["trace"].as_str().and_then(crate::traces::remote))
            .collect()
    }

    async fn run_turn(
        self: &Arc<Self>,
        id: Uuid,
        blocks: Vec<Value>,
        held: Option<Uuid>,
    ) -> Result<Value, RpcError> {
        #[cfg(test)]
        self.start_gate.pass().await;
        let Some((agent, agent_session_id)) = self.begin_turn(id).await else {
            self.live(id).state.lock().await.turn_running = false;
            return Err(self.unsent(id, held).await);
        };
        self.turn_on(id, &agent, &agent_session_id, blocks, false, held, false)
            .await
    }

    /// A turn whose link went before it was sent goes back to the front of the queue, for the agent that's up now
    /// or the next; what its senders are told.
    async fn unsent(self: &Arc<Self>, id: Uuid, held: Option<Uuid>) -> RpcError {
        if let Some(key) = held {
            self.requeue_held(id, key, |queue, back| {
                let since = std::mem::take(queue);
                *queue = back.into_iter().chain(since).collect();
            })
            .await;
        }
        RpcError::of(
            ErrorKind::Unavailable,
            "the agent's link dropped; the message is kept, and runs once the agent is back",
        )
    }

    /// Marks a turn working on the session's current agent, which it returns; `None` if there isn't one up.
    /// The turn and agent paths (starting and ending turns, an agent getting ready, adopted or detached, permission
    /// requests and answers) write phase under the state lock, so their writes follow the state they're derived
    /// from rather than racing each other. Park and wake write it under the session's transition lock instead,
    /// and stop writes it last, once nothing can run any more.
    async fn begin_turn(&self, id: Uuid) -> Option<(Arc<AgentConn>, String)> {
        let live = self.live(id);
        let state = live.state.lock().await;
        let (Some(agent), Some(agent_session_id)) = (&state.agent, &state.agent_session_id) else {
            return None;
        };
        let started = (agent.clone(), agent_session_id.clone());
        self.set_phase(id, Phase::Working).await;
        turn_started();
        Some(started)
    }

    /// Runs a turn on `agent`; `held`, what it carries, stays kept until the agent answers. `delivered`: the files
    /// `blocks` link to are in the pod already, so nothing stands between a first message cleared from the store and
    /// its sending.
    #[allow(clippy::too_many_arguments)]
    async fn turn_on(
        self: &Arc<Self>,
        id: Uuid,
        agent: &Arc<AgentConn>,
        agent_session_id: &str,
        blocks: Vec<Value>,
        notice: bool,
        held: Option<Uuid>,
        delivered: bool,
    ) -> Result<Value, RpcError> {
        let _turning = Turning::new(self.live(id));
        // Taken for this turn, and put back if it turns out not to be sent: the agent hears them with whatever goes
        // after it instead (#462). Once it's sent, they're held with it (`hold_riding`).
        let senders = self.senders(id, held).await;
        let mut trace = self.traces().turn_from(id, senders);
        let mut riding = self.take_riding_notes(id).await;
        riding.extend(self.unfinish(id).await);
        let mut prompt = self.with_time(id, blocks, notice, riding.clone()).await;
        // The files it links to are in the pod before the agent reads it; a link that goes meanwhile leaves it unsent.
        if !delivered
            && self
                .deliver_uploads(id, agent, &mut prompt, Some((false, held)))
                .await
                .is_err()
        {
            trace.end("unsent", None);
            self.return_riding_notes(id, riding).await;
            return Err(self.unsent(id, held).await);
        }
        #[cfg(test)]
        self.send_gate.pass().await;
        // Sent and noted under the lock a link's going takes, so that either finds the other done: a turn sent on a
        // link that then goes is settled by the next one, and one whose link went first isn't sent on it.
        let answer = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            if held.is_some() && state.cancel_unsent == held {
                state.cancel_unsent = None;
                Err(true)
            } else if state.sends_on(agent) {
                let mut params = json!({"sessionId": agent_session_id, "prompt": prompt});
                // Where ACP reserves it, for an agent that puts its work under the runtime's trace.
                if let Some(traceparent) = trace.send() {
                    params["_meta"] = json!({"traceparent": traceparent});
                }
                let (request, answer) = agent.send_request("session/prompt", params);
                state.silent_since = None;
                state.force_settled = None;
                state.stopped_prompt = None;
                state.limit_said = false;
                state.prompt_request = Some(request);
                hold_riding(&mut state, held, &riding);
                self.note_sent(id, &mut state, held, request, true).await;
                Ok((request, answer))
            } else {
                Err(false)
            }
        };
        // Stopped before it was sent (#47): it ends as a stopped turn would, and what waits behind it runs.
        if let Err(true) = answer {
            trace.end("cancelled", None);
            self.return_riding_notes(id, riding).await;
            {
                let live = self.live(id);
                let mut state = live.state.lock().await;
                self.release(id, &mut state, held).await;
            }
            self.turn_finished(id, agent, TurnEnd::Cancelled).await;
            self.end_turn(id, agent).await;
            return Ok(json!({"stopReason": "cancelled"}));
        }
        let Ok((request, answer)) = answer else {
            trace.end("unsent", None);
            self.return_riding_notes(id, riding).await;
            return Err(self.unsent(id, held).await);
        };
        let result = answer.await;
        #[cfg(test)]
        self.answer_gate.pass().await;
        let (end, forced) = self.turn_end_of(id, agent, request, &result).await;
        trace_end(&mut trace, &result, &end, forced);
        {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            // Dropped with its link, it waits for the next one, which says whether the agent has it.
            if matches!(&result, Err(e) if e.is_disconnected()) {
                return Err(RpcError::of(
                    ErrorKind::Unavailable,
                    "the agent's link dropped; the message is kept, and runs once the agent is back if it didn't get it",
                ));
            }
            self.release(id, &mut state, held).await;
        }
        self.turn_finished(id, agent, end).await;
        self.end_turn(id, agent).await;
        result
    }

    /// Syncs the transcript after a turn and runs the messages queued behind it as the next one. A turn that ran
    /// on an agent since replaced leaves the session to the new one.
    pub async fn end_turn(self: &Arc<Self>, id: Uuid, agent: &Arc<AgentConn>) {
        // The turn's last message is followed by nothing that ends it in the log, so it's ended here.
        if let Err(e) = self.store.close_message(id).await {
            tracing::warn!(session = %id, error = %e, "ending the turn's last message");
        }
        let next = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            if !state.ends_on(agent) {
                return;
            }
            live.end_work(&mut state);
            self.take_queue_to_run(id, &mut state).await
        };
        agent.sync_transcript();
        self.run_taken(id, agent, next).await;
    }

    /// Takes the queue for a turn of its own if the agent is up, it asks for one and nothing holds the session;
    /// otherwise the session is idle. Under the state lock, with no turn running.
    async fn take_queue_to_run(
        &self,
        id: Uuid,
        state: &mut LiveState,
    ) -> Option<(Vec<Queued>, Option<Uuid>)> {
        let agent_up = state.agent_session_id.is_some();
        state.turn_running = agent_up && asks_for_agent(&state.queue) && !state.held_for_limit();
        let next = state.turn_running.then(|| std::mem::take(&mut state.queue));
        let held = match &next {
            Some(queued) => self.hold(id, state, queued).await,
            None => None,
        };
        if next.is_none() && agent_up {
            self.set_phase(id, Phase::Idle).await;
        }
        next.map(|queued| (queued, held))
    }

    async fn run_taken(
        self: &Arc<Self>,
        id: Uuid,
        agent: &Arc<AgentConn>,
        next: Option<(Vec<Queued>, Option<Uuid>)>,
    ) {
        if let Some((queued, held)) = next {
            self.broadcast_queue(id).await;
            tokio::spawn(
                self.clone()
                    .run_queued(id, agent.clone(), None, queued, held),
            );
        }
    }

    /// Moves a message waiting behind the running turn into it. It's kept in the stored queue until the agent takes
    /// it, and logged then; if it can't be delivered, it goes back to its place in the queue.
    pub async fn steer_queued(
        self: &Arc<Self>,
        id: Uuid,
        params: Value,
    ) -> Result<Value, RpcError> {
        // Waiting for its usage limit with no agent to steer into, the session carries on now, with all it has queued.
        let qid = params["id"].as_str().and_then(|q| q.parse::<Uuid>().ok());
        let try_now = {
            let live = self.live(id);
            let state = live.state.lock().await;
            let up = state.agent.is_some() && state.agent_session_id.is_some();
            !up && state.limited_until.is_some()
                && state.queue.iter().any(|q| qid.is_some() && q.id == qid)
        };
        if try_now {
            self.move_limit(id, self.now()).await;
            return Ok(json!({"outcome": "queued"}));
        }
        let (queued, held) = self.take_queued(id, &params, Take::Steer).await?;
        match self
            .steer_in(id, queued.blocks.clone(), false, held, queued.id)
            .await
        {
            Ok(result) => {
                if let Some(reply) = queued.reply {
                    let _ = reply.send(Ok(result.clone()));
                }
                Ok(result)
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "steering a queued message in");
                if let Some(key) = held {
                    // Ahead of everything queued after it, so the queue keeps its order.
                    let put = move |queue: &mut Vec<Queued>, _: Vec<Queued>| {
                        let at = queue
                            .iter()
                            .position(|q| q.seq > queued.seq)
                            .unwrap_or(queue.len());
                        queue.insert(at, queued);
                    };
                    self.requeue_held(id, key, put).await;
                }
                Err(RpcError {
                    message: format!("{}; it's back in the queue", e.message),
                    ..e
                })
            }
        }
    }

    /// Takes a message waiting behind the running turn out of the queue, e.g. for the user to edit, and returns it.
    pub async fn remove_queued(&self, id: Uuid, params: Value) -> Result<Value, RpcError> {
        let (queued, _) = self.take_queued(id, &params, Take::Remove).await?;
        if let Some(reply) = queued.reply {
            let _ = reply.send(Ok(json!({"stopReason": "cancelled"})));
        }
        Ok(json!({"prompt": queued.blocks}))
    }

    /// Takes the waiting message `params.id` names out of the queue. Taken back, the store remembers it wasn't run;
    /// taken to steer in, it's held until the agent has it. Returns it, and what holds it.
    async fn take_queued(
        &self,
        id: Uuid,
        params: &Value,
        take: Take,
    ) -> Result<(Queued, Option<Uuid>), RpcError> {
        let qid = params["id"]
            .as_str()
            .and_then(|q| q.parse::<Uuid>().ok())
            .ok_or_else(|| RpcError::of(ErrorKind::Invalid, "missing or invalid id"))?;
        let taken = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let index = state
                .queue
                .iter()
                .position(|q| q.id == Some(qid))
                .ok_or_else(|| {
                    RpcError::of(ErrorKind::Conflict, "that message isn't queued any more")
                })?;
            // An edit runs as a turn of its own, after the one it stopped: steered in, it wouldn't replace anything (#47).
            if let (Take::Steer, Some(_)) = (&take, state.queue[index].edits) {
                return Err(RpcError::of(
                    ErrorKind::Conflict,
                    "an edited message runs once the turn it stops has ended; it can't be steered in",
                ));
            }
            if let Take::Remove = take {
                self.store
                    .remove_message(id, qid)
                    .await
                    .map_err(RpcError::internal)?;
            }
            let queued = state.queue.remove(index);
            let held = match take {
                Take::Remove => {
                    self.save_queue(id, &state).await;
                    None
                }
                Take::Steer => self.hold_steer(id, &mut state, &queued).await,
            };
            (queued, held)
        };
        self.broadcast_queue(id).await;
        Ok(taken)
    }

    /// Tells the agent something happened outside its turns, e.g. a proposal was decided: a new turn when it's
    /// idle, steered into the running one, or queued until it's up.
    /// The agent's pod is going away: from now on the agent counts as not up, so new prompts and notices, and
    /// whatever its running turn would hand on when it ends, wait for the agent that replaces it.
    pub async fn retire_agent(&self, id: Uuid, agent: &Arc<AgentConn>) {
        let live = self.live(id);
        let mut state = live.state.lock().await;
        if state.runs_on(agent) {
            state.agent_session_id = None;
        }
    }

    /// How many of the session's turns have ended, and whether one is running, read together.
    pub async fn turn_state(&self, id: Uuid) -> (u64, bool) {
        let live = self.live(id);
        let state = live.state.lock().await;
        (state.turns_ended, state.turn_running)
    }

    /// How many of the session's turns have ended, and when the one before the last ended, read together: the last
    /// turn began after then. None until this replica has seen two turns end.
    pub async fn last_turn_after(&self, id: Uuid) -> (u64, Option<DateTime<Utc>>) {
        let live = self.live(id);
        let state = live.state.lock().await;
        (state.turns_ended, state.turn_before_at)
    }

    /// Sends a notice as a new turn, but only while the session is idle: the agent up, no turn running, and, if
    /// given, `turns_ended` turns ended, as the sender last saw it. Checked and the turn reserved under one lock,
    /// so nothing can start in between; says whether it was sent.
    pub async fn notify_when_idle(
        self: &Arc<Self>,
        id: Uuid,
        turns_ended: Option<u64>,
        text: String,
    ) -> bool {
        let forwarded = self
            .forward(id, || crate::handle::Call::NotifyWhenIdle {
                turns_ended,
                text: text.clone(),
            })
            .await;
        match forwarded {
            Ok(Some(sent)) => return sent.as_bool().unwrap_or(false),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "telling the session at its owner");
                return false;
            }
        }
        let notice = notice_queued(&text);
        let (agent, held) = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let up = state.agent.is_some() && state.agent_session_id.is_some();
            if !up
                || state.turn_running
                || state.held_for_limit()
                || turns_ended.is_some_and(|n| n != state.turns_ended)
            {
                return false;
            }
            state.turn_running = true;
            let held = self
                .hold(id, &mut state, std::slice::from_ref(&notice))
                .await;
            (state.agent.clone(), held)
        };
        self.record_notice(id, &notice.blocks[0], None, None).await;
        if let Some(agent) = agent {
            tokio::spawn(self.clone().run_queued(id, agent, None, vec![notice], held));
        }
        true
    }

    /// Asks the agent about the commands it left running, when the session is idle with nothing else going on: no
    /// turn, nothing queued and no open request. Once per stretch of them running: not again until one runs that it
    /// wasn't asked about, or none run. `text` makes the notice from the command lines. Says whether it was asked.
    pub async fn ask_about_commands(
        self: &Arc<Self>,
        id: Uuid,
        text: impl FnOnce(&[String]) -> String,
    ) -> bool {
        let live = self.live(id);
        // Marked asked before the notice goes, under the lock `set_commands` takes: a report of none running while
        // it's on its way clears the mark, rather than being overwritten by it afterwards.
        let (turns_ended, lines, before) = {
            let state = live.state.lock().await;
            if state.turn_running || asks_for_agent(&state.queue) || !state.permissions.is_empty() {
                return false;
            }
            let Some(commands) = live.commands.lock().expect("hub lock").clone() else {
                return false;
            };
            let mut asked = live.commands_asked.lock().expect("hub lock");
            let new = asked
                .as_ref()
                .is_none_or(|asked| commands.lines.iter().any(|l| !asked.contains(l)));
            if commands.running == 0 || !new {
                return false;
            }
            let before = asked.replace(commands.lines.clone());
            (state.turns_ended, commands.lines, before)
        };
        if self
            .notify_when_idle(id, Some(turns_ended), text(&lines))
            .await
        {
            return true;
        }
        let _state = live.state.lock().await;
        let mut asked = live.commands_asked.lock().expect("hub lock");
        if asked.as_ref() == Some(&lines) {
            *asked = before;
        }
        false
    }

    /// Says something the session's agent should know, or, when the session isn't acting (parked, stopped or deleted,
    /// `SessionRow::not_acting`), records it in the transcript instead and says so by answering `false`. A notice
    /// queued for an agent that's gone is kept, and restoring the queue wakes the session for it (#454): for one
    /// parked to stay parked that's wrong, and its transcript shows the notice either way. `title` is how the
    /// transcript heads it.
    ///
    /// Read and told as one step, under the session's transition lock, which parking takes too: deciding from a phase
    /// read and telling afterwards would let a park take the agent away in between, leaving the notice queued behind
    /// the parked session, which its next start would then wake for.
    pub async fn notify_or_record(self: &Arc<Self>, id: Uuid, title: &str, text: String) -> bool {
        let forwarded = self
            .forward(id, || crate::handle::Call::NotifyOrRecord {
                title: title.to_owned(),
                text: text.clone(),
            })
            .await;
        match forwarded {
            Ok(Some(told)) => return told.as_bool().unwrap_or(false),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "telling the session at its owner");
                return false;
            }
        }
        let live = self.live(id);
        let _transition = live.transition.lock().await;
        match self.store.get_session(id).await {
            Ok(Some(row)) if row.not_acting().is_none() => self.notify(id, text).await,
            _ => {
                self.record(
                    id,
                    json!({
                        "sessionUpdate": "notice", "severity": "info", "title": title, "description": text,
                    }),
                )
                .await;
                false
            }
        }
    }

    /// Runs `f` for one of a session's workspace-volume reports, and says whether it ran (#479). A session's reports
    /// are dealt with one at a time: `at` is when this one came in, and one that came in before a report already dealt
    /// with is dropped, so a report that is slow — waiting on the cluster — can't decide over a newer one, nor two
    /// overlapping ones decide the same thing twice. Its own lock, not the transition lock: a report being dealt with
    /// holds up no park or wake.
    pub async fn on_disk_report<T, F, Fut>(
        self: &Arc<Self>,
        id: Uuid,
        at: Instant,
        f: F,
    ) -> Option<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let live = self.live(id);
        let mut reports = live.reports.lock().await;
        if reports.newest.is_some_and(|newest| at < newest) {
            return None;
        }
        reports.newest = Some(at);
        Some(f().await)
    }

    /// Says that the session's pod was stopped while commands of its agent ran, which ended them (`what` lists them).
    /// For a pod replaced (a new image, a move) the agent is told, to start again what it still needs. For a session
    /// that isn't acting it's only recorded in its transcript: queued for the agent, it would wake the session at the
    /// next start (#454), when it was parked to stay parked.
    pub async fn commands_ended(self: &Arc<Self>, id: Uuid, what: String) {
        self.notify_or_record(id, "Commands ended", what).await;
    }

    /// Tells the agent news it has to act on: a new turn when it's idle, steered into the running one, or queued until
    /// it's up, waking it if it's parked (#539). Kept in the stored queue until it reaches the agent, so a restart
    /// doesn't lose it (#237); says whether it was kept.
    pub async fn notify(self: &Arc<Self>, id: Uuid, text: String) -> bool {
        self.tell(id, text, None, Tell::Act).await
    }

    /// Tells the agent news that's information only, which nothing has to be done about: like [`Hub::notify`] while
    /// the agent is up, but a session that isn't, e.g. a parked one, isn't woken for it (#539), nor is an idle one that
    /// declared itself done (`finish_session`) given a turn for it. It waits for whatever next reaches the agent, and
    /// rides along with that (#462).
    pub async fn notify_info(self: &Arc<Self>, id: Uuid, text: String) -> bool {
        self.tell(id, text, None, Tell::Info).await
    }

    /// A notice the UI shows folded as `summary`, e.g. a message from another session; the agent gets all of it. It
    /// asks the agent to act, as [`Hub::notify`]'s do.
    pub async fn notify_summarised(
        self: &Arc<Self>,
        id: Uuid,
        text: String,
        summary: Option<String>,
    ) -> bool {
        self.tell(id, text, summary, Tell::Act).await
    }

    async fn tell(
        self: &Arc<Self>,
        id: Uuid,
        text: String,
        summary: Option<String>,
        tell: Tell,
    ) -> bool {
        self.tell_once(id, text, summary, tell, None).await
    }

    /// Tells the agent news it has to act on, as [`Hub::notify`] does, that must land once however many times it's sent
    /// (ADR 38): it's queued only if its producer still has the claim `receipt` names and the session's queue hasn't
    /// taken it before, in one transaction with keeping the queue. A copy that fails either is dropped, as if it had been
    /// told. Says whether the session has it, in its queue and its log: `false` when keeping the queue failed, which leaves
    /// nothing behind, or the log couldn't be made to have it; either way for the producer to try again.
    pub async fn notify_once(self: &Arc<Self>, id: Uuid, text: String, receipt: &Receipt) -> bool {
        self.tell_once(id, text, None, Tell::Act, Some(receipt))
            .await
    }

    /// News about the session's own work it has to act on, as [`Hub::notify`] tells it: its proposal decided. It wakes
    /// the session even when it's held after its autopilot run (ADR 32's note of 2026-12-10).
    pub async fn notify_own_work(self: &Arc<Self>, id: Uuid, text: String) -> bool {
        self.tell(id, text, None, Tell::OwnWork).await
    }

    /// News about a pull request the session opened, as [`Hub::notify_own_work`] tells it, that must land once, as
    /// [`Hub::notify_once`] says.
    pub async fn notify_own_work_once(
        self: &Arc<Self>,
        id: Uuid,
        text: String,
        receipt: &Receipt,
    ) -> bool {
        self.tell_once(id, text, None, Tell::OwnWork, Some(receipt))
            .await
    }

    /// News the agent needn't act on, as [`Hub::notify_info`] tells it, that must land once, as [`Hub::notify_once`]
    /// says.
    pub async fn notify_info_once(
        self: &Arc<Self>,
        id: Uuid,
        text: String,
        receipt: &Receipt,
    ) -> bool {
        self.tell_once(id, text, None, Tell::Info, Some(receipt))
            .await
    }

    /// A notice forwarded from another replica ([`crate::handle::Call::Tell`]).
    pub(crate) async fn tell_kind(
        self: &Arc<Self>,
        id: Uuid,
        text: String,
        summary: Option<String>,
        tell: crate::handle::TellKind,
        receipt: Option<&Receipt>,
    ) -> bool {
        self.tell_once(id, text, summary, tell.into(), receipt)
            .await
    }

    async fn tell_once(
        self: &Arc<Self>,
        id: Uuid,
        text: String,
        summary: Option<String>,
        tell: Tell,
        receipt: Option<&Receipt>,
    ) -> bool {
        // Told where the session lives (ADR 38). One that can't reach it isn't kept, for its producer to try again.
        let forwarded = self
            .forward(id, || crate::handle::Call::Tell {
                text: text.clone(),
                summary: summary.clone(),
                tell: tell.into(),
                receipt: receipt.map(crate::handle::WireReceipt::from),
            })
            .await;
        match forwarded {
            Ok(Some(kept)) => return kept.as_bool().unwrap_or(false),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "telling the session at its owner");
                return false;
            }
        }
        let act = tell != Tell::Info;
        let mut notice = notice_queued(&text);
        notice.own_work = tell == Tell::OwnWork;
        let blocks = notice.blocks.clone();
        // A turn of its own would take back a session's finish for news it has nothing to do about, so the session
        // wouldn't settle.
        let finished = !act
            && matches!(self.store.get_session(id).await, Ok(Some(row)) if row.finished_at.is_some());
        let (delivery, kept, recorded) = 'told: {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let up = state.agent.is_some() && state.agent_session_id.is_some();
            let delivery = if !up
                || (state.held_for_limit() && !state.turn_running)
                || (finished && !state.turn_running)
            {
                // One waiting for its usage limit is woken when that ends.
                let wake = (act && !up && !state.held_for_limit()).then_some(match tell {
                    Tell::OwnWork => WakeFor::OwnWork,
                    _ => WakeFor::News,
                });
                if !act {
                    notice.notice = false;
                    notice.ride_along = true;
                }
                state.enqueue(notice);
                Delivery::Queued(wake)
            } else if state.turn_running {
                Delivery::Steer(Some(push_held(&mut state, std::slice::from_ref(&notice))))
            } else {
                state.turn_running = true;
                let held = push_held(&mut state, std::slice::from_ref(&notice));
                Delivery::Turn(state.agent.clone(), notice, Some(held))
            };
            let Some(receipt) = receipt else {
                let kept = self.save_queue(id, &state).await;
                break 'told (delivery, kept, false);
            };
            let queue = stored_queue(&state);
            let saved = self
                .fenced(id, &state.lease, |fence| {
                    self.store.save_queue_once(id, &queue, receipt, fence)
                })
                .await;
            match saved {
                // Recorded under the state lock, so a copy that comes meanwhile finds it in the log.
                // It goes to the agent either way; until it's in the log too, the producer is told to try again, and its
                // next copy, a duplicate, logs it.
                Ok(Fenced::Written(Saved::Kept)) => {
                    let logged = self
                        .ensure_logged(id, &blocks[0], summary.as_deref(), receipt)
                        .await;
                    (delivery, logged, true)
                }
                // Nothing was kept, so nothing goes: a copy is dropped, and a failure or a lost lease leaves it to the
                // producer.
                dropped => {
                    match delivery {
                        Delivery::Queued(_) => {
                            state.queue.pop();
                        }
                        Delivery::Steer(held) => state.in_flight.retain(|h| Some(h.key) != held),
                        Delivery::Turn(_, _, held) => {
                            state.in_flight.retain(|h| Some(h.key) != held);
                            state.turn_running = false;
                        }
                    }
                    return match dropped {
                        Ok(Fenced::Written(saved)) => {
                            tracing::info!(session = %id, notice = %receipt.notice_id(), ?saved, "dropped a copy of a notice");
                            saved == Saved::Stale
                                || self.ensure_logged(id, &blocks[0], None, receipt).await
                        }
                        // This replica no longer owns the session: the producer tries again, and its owner takes it.
                        Ok(Fenced::Stale) => false,
                        Err(e) => {
                            tracing::warn!(session = %id, error = %e, "keeping the session's queue");
                            false
                        }
                    };
                }
            }
        };
        if !recorded {
            self.record_notice(id, &blocks[0], summary.as_deref(), None)
                .await;
        }
        self.deliver(id, delivery, blocks, kept).await
    }

    /// Makes sure the session's log has a notice that must land once, recording it if it hasn't: the copy that was kept
    /// records it, and a later copy records it if that one's sender stopped or failed before it did. Under the state
    /// lock, so two copies don't both record it. Says whether the log has it.
    async fn ensure_logged(
        &self,
        id: Uuid,
        block: &Value,
        summary: Option<&str>,
        receipt: &Receipt,
    ) -> bool {
        let notice_id = receipt.notice_id();
        for recorded in [false, true] {
            match self.store.notice_logged(id, &notice_id).await {
                Ok(true) => return true,
                Ok(false) if !recorded => {
                    self.record_notice(id, block, summary, Some(&notice_id))
                        .await
                }
                Ok(false) => break,
                Err(e) => {
                    tracing::warn!(session = %id, notice = %notice_id, error = %e, "reading whether a notice was logged");
                    return false;
                }
            }
        }
        tracing::warn!(session = %id, notice = %notice_id, "a notice wasn't logged; trying again later");
        false
    }

    /// Sends a notice that was queued or held for the agent, and recorded, on its way.
    async fn deliver(
        self: &Arc<Self>,
        id: Uuid,
        delivery: Delivery,
        blocks: Vec<Value>,
        kept: bool,
    ) -> bool {
        match delivery {
            Delivery::Queued(None) => {}
            // In the background, so whoever tells it doesn't wait for its pod. A no-op unless it's parked.
            Delivery::Queued(Some(why)) => self.wake_for_news(id, why),
            Delivery::Turn(agent, notice, held) => {
                if let Some(agent) = agent {
                    tokio::spawn(self.clone().run_queued(id, agent, None, vec![notice], held));
                }
            }
            Delivery::Steer(held) => {
                let hub = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = hub.steer_in(id, blocks.clone(), true, held, None).await {
                        tracing::warn!(session = %id, error = %e, "steering a notice in");
                        if let Some(key) = held {
                            hub.requeue_held(id, key, |queue, back| queue.extend(back))
                                .await;
                        }
                    }
                });
            }
        }
        kept
    }

    /// Has the session's supervisor write the files a prompt links to into the pod, before the agent reads it: one
    /// written already isn't sent again, and its link names where it went. Once written, its content leaves the blob
    /// store. A file the pod can't take is named in the prompt as one that didn't arrive, and the log shows why. `Err`
    /// when the link goes meanwhile, for the prompt to wait for the next one. `turn`, for a turn Stop can cancel
    /// before it's sent (whether it carries the first message, and its held batch): once stopped, no further file is
    /// sent, and the caller cancels the turn.
    async fn deliver_uploads(
        &self,
        id: Uuid,
        agent: &Arc<AgentConn>,
        prompt: &mut [Value],
        turn: Option<(bool, Option<Uuid>)>,
    ) -> Result<(), RpcError> {
        if !prompt.iter().any(|b| uploads::linked(b).is_some()) {
            return Ok(());
        }
        let live = self.live(id);
        let _delivering = live.delivering.lock().await;
        for block in prompt.iter_mut() {
            let Some(upload) = uploads::linked(block) else {
                continue;
            };
            if let Some((first, held)) = turn {
                let state = live.state.lock().await;
                let stopped = (first && state.cancel_first)
                    || (held.is_some() && state.cancel_unsent == held);
                if stopped {
                    return Ok(());
                }
            }
            let name = block["name"].as_str().unwrap_or("a file").to_owned();
            let written = match self.store.upload(id, upload).await {
                Ok(Some(stored)) if stored.written => Ok(stored.path),
                Ok(Some(stored)) => match self.upload_content(upload).await {
                    Ok(Some(data)) => {
                        match agent.write_upload(upload, &stored.file_name, &data).await {
                            Ok(path) => {
                                self.upload_delivered(id, upload, &path).await;
                                Ok(path)
                            }
                            Err(UploadFailed::Gone) => return Err(RpcError::disconnected()),
                            Err(UploadFailed::Refused(why)) => Err(why),
                        }
                    }
                    Ok(None) => Err("it isn't kept any more".to_owned()),
                    Err(e) => {
                        tracing::error!(session = %id, %upload, error = %e, "reading an upload's content");
                        Err("the runtime couldn't read it".to_owned())
                    }
                },
                Ok(None) => Err("it isn't kept any more".to_owned()),
                Err(e) => {
                    tracing::error!(session = %id, %upload, error = %e, "reading an upload");
                    Err("the runtime couldn't read it".to_owned())
                }
            };
            match written {
                Ok(path) => block["uri"] = json!(format!("file://{path}")),
                Err(why) => {
                    tracing::warn!(session = %id, %upload, %why, "an upload didn't reach the pod");
                    let text = format!(
                        "sloppod: the user attached {name}, but it couldn't be put in your workspace: {why}."
                    );
                    *block = json!({"type": "text", "text": text});
                    let summary = format!("{name} didn't reach the session's workspace");
                    self.record_notice(id, block, Some(&summary), None).await;
                }
            }
        }
        Ok(())
    }

    /// An uploaded file's content, from the blob store; `None` when it isn't there.
    async fn upload_content(&self, upload: Uuid) -> sloppod_contracts::Result<Option<Vec<u8>>> {
        let blobs = self.blobs.lock().expect("hub lock").clone();
        match blobs {
            Some(blobs) => blobs.get(&BlobKey::upload(upload)).await,
            None => Ok(None),
        }
    }

    /// Notes that the supervisor wrote an uploaded file to `path`, and lets its content go.
    async fn upload_delivered(&self, id: Uuid, upload: Uuid, path: &str) {
        if let Err(e) = self.store.upload_written(upload, path).await {
            tracing::warn!(session = %id, %upload, error = %e, "noting an upload written");
            return;
        }
        let blobs = self.blobs.lock().expect("hub lock").clone();
        if let Some(blobs) = blobs
            && let Err(e) = blobs.delete(&BlobKey::upload(upload)).await
        {
            // The sweep takes it later: its record says it's written.
            tracing::warn!(session = %id, %upload, error = %e, "deleting a written upload's content");
        }
    }

    /// Shows a notice in the session's log as a message to the agent; `notice_id` for one that must land once, so a
    /// later copy can tell whether it was logged.
    async fn record_notice(
        &self,
        id: Uuid,
        block: &Value,
        summary: Option<&str>,
        notice_id: Option<&str>,
    ) {
        let mut sloppod = json!({"notice": true});
        if let Some(summary) = summary {
            sloppod["summary"] = json!(summary);
        }
        if let Some(notice_id) = notice_id {
            sloppod["noticeId"] = json!(notice_id);
        }
        self.record(
            id,
            json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": Uuid::new_v4(),
                "content": block,
                "_meta": {"sloppod": sloppod},
            }),
        )
        .await;
    }

    /// Tells the agent which of its highlights the user has seen (#462), with its next turn rather than a turn of its
    /// own: the user's next message, a notice, a steer. One note however many highlights: each is a line of it. It
    /// waits in the queue, and so through a restart, until something is sent that it can go with. Only a highlight that
    /// was open and is seen now is told: a second Seen, or one the agent has taken back, says nothing.
    pub async fn note_highlight_seen(self: &Arc<Self>, id: Uuid, marked: &crate::db::Marked) {
        let crate::db::Marked::Seen(highlight) = marked else {
            return;
        };
        let line = format!(
            "sloppod: the user has seen your highlight {}: {}",
            highlight.id,
            first_line(&highlight.text)
        );
        self.add_riding_line(id, &line).await;
    }

    /// Adds a line to the note riding along with the agent's next prompt or steer (#462), starting one if there's none:
    /// at the session's owner (ADR 38), whose queue it joins.
    async fn add_riding_line(self: &Arc<Self>, id: Uuid, line: &str) {
        let forwarded = self
            .forward(id, || crate::handle::Call::Ride {
                line: line.to_owned(),
            })
            .await;
        match forwarded {
            Ok(Some(_)) => {}
            Ok(None) => self.ride_here(id, line).await,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "adding a note to ride along at the session's owner");
            }
        }
    }

    /// [`Hub::add_riding_line`] on this replica, which owns the session.
    pub(crate) async fn ride_here(&self, id: Uuid, line: &str) {
        let live = self.live(id);
        let mut state = live.state.lock().await;
        match state.queue.iter_mut().find(|q| q.ride_along) {
            // A note put back from a prompt that wasn't sent holds several blocks: each is kept.
            Some(note) => {
                let last = note.blocks.last_mut();
                match last
                    .as_ref()
                    .and_then(|b| b["text"].as_str())
                    .map(str::to_owned)
                {
                    Some(text) => {
                        if let Some(block) = last {
                            block["text"] = json!(format!("{text}\n{line}"));
                        }
                    }
                    None => note.blocks.push(json!({"type": "text", "text": line})),
                }
            }
            None => state.enqueue(Queued {
                id: None,
                blocks: vec![json!({"type": "text", "text": line})],
                notice: false,
                ride_along: true,
                own_work: false,
                reply: None,
                edits: None,
                trace: None,
                seq: 0,
            }),
        }
        self.save_queue(id, &state).await;
    }

    /// Steers blocks into the running turn. If that turn has just ended they start a new one here, so the turn
    /// is tracked like any other rather than run detached by the adapter. `held` is released once they reach the
    /// agent, and the user's `message` among them is logged then. A `notice` waits for a moment between the agent's
    /// tool calls (see `before_steer`).
    async fn steer_in(
        self: &Arc<Self>,
        id: Uuid,
        blocks: Vec<Value>,
        notice: bool,
        held: Option<Uuid>,
        message: Option<Uuid>,
    ) -> Result<Value, RpcError> {
        let _turning = Turning::new(self.live(id));
        // Taken once, and with every attempt from here on: a steer the agent turns into a prompt, or one that can't be
        // delivered at all, must not lose the notes that were meant to lead this message (#462).
        let mut riding = self.take_riding_notes(id).await;
        for _ in 0..10 {
            self.before_steer(id, notice).await;
            let (agent, agent_session_id) = match self.agent_for(id).await {
                Ok(found) => found,
                Err(e) => {
                    self.return_riding_notes(id, riding).await;
                    return Err(e);
                }
            };
            riding.extend(self.unfinish(id).await);
            let mut prompt = self
                .with_time(id, blocks.clone(), notice, riding.clone())
                .await;
            if self
                .deliver_uploads(id, &agent, &mut prompt, None)
                .await
                .is_err()
            {
                self.return_riding_notes(id, riding).await;
                return Err(RpcError::disconnected());
            }
            // New work for the running turn: its silence ends with the steer, under the lock the settling of a silent
            // turn decides under (#633), and the agent's next model call's end starts another.
            let (request, answer) = {
                let live = self.live(id);
                let mut state = live.state.lock().await;
                state.silent_since = None;
                agent.send_request(
                    "_session/steering",
                    json!({
                        "sessionId": agent_session_id,
                        "prompt": prompt,
                        "_meta": {"steering": {"idleBehavior": "promptRequired"}},
                    }),
                )
            };
            self.sent(id, held, request, false).await;
            let answer = answer.await;
            #[cfg(test)]
            self.answer_gate.pass().await;
            let result = match answer {
                Ok(result) => result,
                Err(e) => {
                    self.return_riding_notes(id, riding).await;
                    return Err(e);
                }
            };
            if result["outcome"] != "promptRequired" {
                if message.is_some() {
                    self.record_user_message(id, &json!(blocks), true, message)
                        .await;
                }
                {
                    let live = self.live(id);
                    let mut state = live.state.lock().await;
                    self.release(id, &mut state, held).await;
                }
                self.broadcast_queue(id).await;
                return Ok(result);
            }
            let start = {
                let live = self.live(id);
                let mut state = live.state.lock().await;
                !std::mem::replace(&mut state.turn_running, true)
            };
            if start {
                // Back in the queue, where the turn that starts now takes them and leads its prompt with them.
                self.return_riding_notes(id, riding).await;
                let queued = vec![Queued {
                    id: message,
                    blocks,
                    notice,
                    ride_along: false,
                    own_work: false,
                    reply: None,
                    edits: None,
                    trace: None,
                    seq: 0,
                }];
                tokio::spawn(self.clone().run_queued(id, agent, None, queued, held));
                return Ok(json!({"outcome": "startedNewTurn"}));
            }
            // Our record of the turn hasn't caught up with the agent's yet.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        self.return_riding_notes(id, riding).await;
        Err(RpcError::of(
            ErrorKind::Unavailable,
            "couldn't deliver the message; send it again",
        ))
    }

    /// A steer pre-empts whatever the agent is doing (the adapter doesn't let us ask it to wait), and a compaction it
    /// pre-empts is cancelled rather than resumed. So steers wait for one to end, however long it takes. A notice
    /// also waits for the agent's tool calls and permission requests to end, or its turn: one it pre-empts is
    /// cancelled, which the agent reads as the user telling it to stop. The user's own steers go in at once.
    async fn before_steer(&self, id: Uuid, notice: bool) {
        let live = self.live(id);
        loop {
            let changed = live.boundary.notified();
            {
                let state = live.state.lock().await;
                let busy = notice
                    && (!state.tools.is_empty()
                        || state
                            .permissions
                            .values()
                            .any(|p| matches!(p.asker, Asker::Agent { .. })));
                if !state.compacting && !busy {
                    return;
                }
            }
            changed.await;
        }
    }

    /// Delivers a message into the running turn; before the agent is up it joins the queue instead.
    pub async fn steer(self: &Arc<Self>, id: Uuid, params: Value) -> Result<Value, RpcError> {
        let blocks = params["prompt"].as_array().cloned().unwrap_or_default();
        let message_id = client_message_id(&params);
        if self.agent_for(id).await.is_err() {
            {
                let live = self.live(id);
                let mut state = live.state.lock().await;
                state.enqueue(Queued {
                    id: None,
                    blocks,
                    notice: false,
                    ride_along: false,
                    own_work: false,
                    reply: None,
                    edits: None,
                    trace: None,
                    seq: 0,
                });
                self.save_queue(id, &state).await;
            }
            self.record_user_message(id, &params["prompt"], false, message_id)
                .await;
            self.wake_for_message(id).await?;
            return Ok(json!({"outcome": "queued"}));
        }
        // Kept until the agent takes it, and logged then; one it never gets is let go, for the client to send again.
        let message = Some(message_id.unwrap_or_else(Uuid::new_v4));
        let held = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let steer = Queued {
                id: message,
                blocks: blocks.clone(),
                notice: false,
                ride_along: false,
                own_work: false,
                reply: None,
                edits: None,
                trace: None,
                seq: 0,
            };
            self.hold_steer(id, &mut state, &steer).await
        };
        self.broadcast_queue(id).await;
        let result = self.steer_in(id, blocks, false, held, message).await;
        if result.is_err() {
            {
                let live = self.live(id);
                let mut state = live.state.lock().await;
                self.release(id, &mut state, held).await;
            }
            self.broadcast_queue(id).await;
        }
        result
    }

    /// Replaces the user's latest message with `prompt` (#47), as a correction: the turn it started is cancelled if it
    /// still runs, and the new message is sent marked as an edit of it (`_meta.sloppod.edits`), led by a line telling
    /// the agent it replaces the earlier one, which stays in the agent's context. Only that message, and only while
    /// nothing but the agent's own output came after it: no other message, steer or notice, recorded or waiting.
    /// Answers as `session/prompt` does, a resend under the same `_meta.sloppod.messageId` included.
    pub async fn edit_message(
        self: &Arc<Self>,
        id: Uuid,
        params: Value,
    ) -> Result<Value, RpcError> {
        let edits = edited_message(&params)?;
        if params["prompt"].as_array().is_none_or(|p| p.is_empty()) {
            return Err(RpcError::of(
                ErrorKind::Invalid,
                "the edited prompt is empty",
            ));
        }
        // Checked, and the edit reserved, under the lock in `prompt_editing`.
        self.prompt_editing(id, params, Some(edits)).await
    }

    /// Whether the message `edits` can be edited now (#47): it's the latest from anyone but the agent, the user's own,
    /// and nothing waits to come after it, queued, steered in or held for the agent but not logged yet. A UI's edit
    /// sent again, already received, passes, to be answered as received. Read before an edit's side effects (a
    /// pending model moved onto, egress for its links), and again under the state lock as the edit is reserved.
    pub async fn may_edit(&self, id: Uuid, params: &Value) -> Result<(), RpcError> {
        if !self.is_new_prompt(id, params).await? {
            return Ok(());
        }
        let edits = edited_message(params)?;
        let live = self.live(id);
        let state = live.state.lock().await;
        self.editable(id, &state, edits).await
    }

    /// [`Hub::may_edit`] under the state lock: the message `edits` is the latest, and nothing waits after it.
    async fn editable(&self, id: Uuid, state: &LiveState, edits: Uuid) -> Result<(), RpcError> {
        let refused = || {
            RpcError::of(
                ErrorKind::Conflict,
                "only your latest message can be edited, and only while nothing but the agent's reply came after it",
            )
        };
        if waiting_behind(&state.queue) > 0 || state.in_flight.iter().any(|h| h.steer) {
            return Err(refused());
        }
        // A notice held for the agent came after the user's latest message, logged yet or not: news the agent may act
        // on, which an edit would leave behind it.
        if state
            .in_flight
            .iter()
            .flat_map(|h| h.stored.iter())
            .any(|q| q["notice"] == true)
        {
            return Err(refused());
        }
        // A message held for the agent is logged once the lock that held it is let go: one not logged yet comes
        // after whatever the log has.
        for held in state.in_flight.iter().flat_map(|h| h.stored.iter()) {
            if let Some(message) = held["id"].as_str().and_then(|s| s.parse().ok())
                && !self
                    .store
                    .has_message(id, message)
                    .await
                    .map_err(RpcError::internal)?
            {
                return Err(refused());
            }
        }
        match self.latest_message(id).await.map_err(RpcError::internal)? {
            Some((latest, true)) if latest == edits => Ok(()),
            _ => Err(refused()),
        }
    }

    /// The id of the latest message in the session's log from someone other than the agent, and whether it's one the
    /// user sent as a message of its own: not a steer, nor a notice from sloppod.
    async fn latest_message(&self, id: Uuid) -> sqlx::Result<Option<(Uuid, bool)>> {
        const PAGE: i64 = 500;
        let mut before = i64::MAX;
        loop {
            let page = self.store.events_before(id, before, PAGE).await?;
            if let Some((_, _, update)) = page
                .iter()
                .rev()
                .find(|(_, _, update)| update["sessionUpdate"] == "user_message_chunk")
            {
                let sloppod = &update["_meta"]["sloppod"];
                let own = sloppod["steering"] != true && sloppod["notice"] != true;
                return Ok(update["messageId"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .map(|message| (message, own)));
            }
            match page.first() {
                Some((seq, _, _)) if page.len() as i64 == PAGE => before = *seq,
                _ => return Ok(None),
            }
        }
    }

    /// Cancels the running turn; `by` says who did, for the log.
    pub async fn cancel(self: &Arc<Self>, id: Uuid, by: &str) {
        self.await_link(id, false).await;
        for _ in 0..crate::handle::TRIES {
            // A cancel that can't reach the session's owner is made here, where it does nothing worse than nothing.
            match self
                .forward(id, || crate::handle::Call::Cancel { by: by.to_owned() })
                .await
            {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "cancelling at the session's owner")
                }
            }
            // This replica is handing the session off: the cancel goes to the next owner once the lease has moved.
            if self.cancel_here(id, by).await.is_ok() || !self.wait_out_hand_off(id).await {
                return;
            }
        }
    }

    /// Cancels the running turn here, as this replica owns the session ([`Hub::cancel`]); refused, with nothing done,
    /// if the link here was redirected as this replica hands the session off.
    pub(crate) async fn cancel_here(
        self: &Arc<Self>,
        id: Uuid,
        by: &str,
    ) -> Result<(), crate::agent::Redirected> {
        {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            self.cancel_locked(id, &mut state, by)?;
        }
        self.answer_cancelled(id, by).await;
        Ok(())
    }

    /// The part of [`Hub::cancel`] decided under the state lock: it tells the agent, and marks the turn stopped. One the
    /// agent's link refuses as redirected does nothing: it's the next owner's.
    fn cancel_locked(
        &self,
        id: Uuid,
        state: &mut LiveState,
        by: &str,
    ) -> Result<(), crate::agent::Redirected> {
        if state.agent.as_ref().is_some_and(|a| a.redirected()) {
            return Err(crate::agent::Redirected);
        }
        tracing::info!(session = %id, by, "cancelling the turn");
        // Someone's Stop: the turn ends stopped, whatever the hub does about its silence (#633), noted under the lock
        // the hub's own cancel is decided under.
        match (&state.agent, &state.agent_session_id) {
            (Some(agent), Some(agent_session_id)) => {
                let sent = agent.notify("session/cancel", json!({"sessionId": agent_session_id}));
                if !sent && agent.redirected() {
                    return Err(crate::agent::Redirected);
                }
            }
            // No agent is ready here yet: a link that takes over the agent mid-turn soon cancels it then, and an agent
            // started afresh doesn't carry on with a turn its link went in.
            _ => {
                state.stop_unlinked = Some(Instant::now());
                if let Some((_, stopped)) = state.cut_off.as_mut() {
                    *stopped = true;
                }
            }
        }
        if let (Some(agent), Some(request)) = (state.agent.clone(), state.prompt_request) {
            state.stopped_prompt = Some((agent, request));
        } else if state.turn_running {
            // A turn reserved but not sent yet: the cancel would reach the agent before it, so it isn't sent (#47).
            state.cancel_unsent = state
                .in_flight
                .iter()
                .find(|h| h.request.is_none() && !h.steer && !h.restored)
                .map(|h| h.key);
            state.cancel_first = state.cancel_unsent.is_none();
        }
        state.force_settled = None;
        state.silent_since = None;
        Ok(())
    }

    /// ACP: a client that cancels a turn answers its outstanding permission requests and questions as cancelled.
    /// Questions from `ask_user` don't belong to the turn, so they stay.
    async fn answer_cancelled(self: &Arc<Self>, id: Uuid, by: &str) {
        let pending: Vec<(u64, bool)> = self
            .live(id)
            .state
            .lock()
            .await
            .permissions
            .iter()
            .filter(|(_, p)| matches!(p.asker, Asker::Agent { .. }))
            .map(|(pid, p)| (*pid, p.method == "elicitation/create"))
            .collect();
        for (pid, question) in pending {
            let answer = if question {
                json!({"action": "cancel"})
            } else {
                json!({"outcome": {"outcome": "cancelled"}})
            };
            self.answer_permission(id, pid, Ok(answer), &format!("the cancel by {by}"))
                .await;
        }
    }

    /// Cancels the running turn once it has been silent for `after` since its last model call ended at `since` (#633):
    /// claude-agent-acp sometimes never answers a `session/prompt` whose work is done, and the session would show
    /// working until someone stopped it. Silent is nothing from the agent since that says work goes on, and none of its
    /// work in flight: no tool call or compaction under way, no permission request or question open, no background
    /// task in its own process (a Workflow, a background Agent, which a turn may wait on) and none of its commands
    /// running by its supervisor's count. The silence counts from no earlier than the last time any of that was seen
    /// (`busy_at`, or a look that found work).
    ///
    /// The cancel goes to the turn's own prompt, decided and sent under the state lock, so nothing the agent sends
    /// meanwhile is overtaken by it. A cancel the agent doesn't answer within [`CANCEL_ANSWERED_WITHIN`] is reported,
    /// and the turn is left to the user's Stop, as before.
    async fn settle_if_silent(
        self: Arc<Self>,
        id: Uuid,
        since: tokio::time::Instant,
        after: std::time::Duration,
    ) {
        let mut next = since + after;
        let (agent, request, since) = loop {
            tokio::time::sleep_until(next).await;
            let live = self.live(id);
            let mut state = live.state.lock().await;
            // The hub cancels a prompt once: a reconnect leaves this silence's watcher from before it and the one
            // adopting the prompt started, and the agent may say more after the cancel. A stopped prompt is the
            // user's to end.
            if state.silent_since != Some(since)
                || !state.turn_running
                || state
                    .force_settled
                    .as_ref()
                    .is_some_and(|s| s.sent && Some(s.request) == state.prompt_request)
                || state
                    .stopped_prompt
                    .as_ref()
                    .is_some_and(|(_, r)| Some(*r) == state.prompt_request)
            {
                return;
            }
            let now = tokio::time::Instant::now();
            if live.in_flight(&mut state) {
                // Looked at as often as the supervisor reports the commands, so the silence counts from close to
                // when the work ended.
                state.busy_at = Some(now);
                next = now + COMMANDS_EVERY.min(after);
                continue;
            }
            // A cancel sent on a link that went goes again once this one shows nothing in flight.
            let retry = state
                .force_settled
                .as_ref()
                .filter(|s| Some(s.request) == state.prompt_request)
                .map(|s| s.since);
            let quiet_from = state.busy_at.map_or(since, |busy| busy.max(since));
            if retry.is_none() && now < quiet_from + after {
                next = quiet_from + after;
                continue;
            }
            let (Some(agent), Some(session), Some(request)) = (
                state.agent.clone(),
                state.agent_session_id.clone(),
                state.prompt_request,
            ) else {
                return;
            };
            if agent.is_closed() {
                return;
            }
            tracing::warn!(session = %id, silent_secs = since.elapsed().as_secs(), "cancelling a turn that went silent after its last model call");
            agent.notify("session/cancel", json!({"sessionId": session}));
            let since = retry.unwrap_or(since);
            state.force_settled = Some(Settling {
                agent: agent.clone(),
                request,
                since,
                sent: true,
            });
            break (agent, request, since);
        };
        self.report_if_unanswered(id, agent, request, since).await;
    }

    /// Reports the hub's cancel of the silent prompt `request` on `agent` as unanswered if it still is after
    /// [`CANCEL_ANSWERED_WITHIN`]: answered, the turn has ended; its link gone, the watcher on the next link that still has
    /// the prompt silent sends the cancel again, and reports on its own.
    async fn report_if_unanswered(
        &self,
        id: Uuid,
        agent: Arc<AgentConn>,
        request: i64,
        since: tokio::time::Instant,
    ) {
        tokio::time::sleep(CANCEL_ANSWERED_WITHIN).await;
        let unanswered = {
            let live = self.live(id);
            let state = live.state.lock().await;
            state
                .force_settled
                .as_ref()
                .is_some_and(|s| s.of(&agent, request) && s.since == since)
                && state.prompt_request == Some(request)
                && state.runs_on(&agent)
        };
        if unanswered {
            tracing::warn!(session = %id, "the agent didn't answer the cancel of its silent turn");
            let settled = self.force_settled.lock().unwrap().clone();
            if let Some(settled) = settled {
                settled(id, since.elapsed(), "unanswered");
            }
        }
    }

    /// How a turn ended, from the agent's answer on `agent` to its prompt `request`, and whether the hub settled it
    /// for its silence: then its `cancelled` is the end it had already had, and the settling is reported. A prompt
    /// someone stopped ends stopped.
    async fn turn_end_of(
        &self,
        id: Uuid,
        agent: &Arc<AgentConn>,
        request: i64,
        result: &Result<Value, RpcError>,
    ) -> (TurnEnd, bool) {
        // Dropped with its link, the prompt hasn't ended: its answer comes on the next one.
        if matches!(result, Err(e) if e.is_disconnected()) {
            return (TurnEnd::of(result), false);
        }
        let (since, limit_said) = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let settled = state
                .force_settled
                .take_if(|s| s.of(agent, request))
                .map(|s| s.since);
            let stopped = state
                .stopped_prompt
                .take_if(|(a, r)| Arc::ptr_eq(a, agent) && *r == request)
                .is_some();
            let limit_said = std::mem::take(&mut state.limit_said);
            (settled.filter(|_| !stopped), limit_said)
        };
        let (end, forced) = match (TurnEnd::of(result), since) {
            (TurnEnd::Cancelled, Some(since)) => {
                let settled = self.force_settled.lock().unwrap().clone();
                if let Some(settled) = settled {
                    settled(id, since.elapsed(), "answered");
                }
                (TurnEnd::Ended, true)
            }
            (end, _) => (end, false),
        };
        match end {
            TurnEnd::Ended if limit_said => (TurnEnd::Limited(None), forced),
            end => (end, forced),
        }
    }

    /// Changes a session config option; the mode is fixed, and a model change sticks across restarts.
    pub async fn set_config_option(&self, id: Uuid, mut params: Value) -> Result<Value, RpcError> {
        if params["configId"] == "mode" {
            return Err(RpcError::of(
                ErrorKind::Invalid,
                "a session's mode is fixed",
            ));
        }
        let (agent, agent_session_id) = self.agent_for(id).await?;
        params["sessionId"] = json!(agent_session_id);
        let result = agent
            .request("session/set_config_option", params.clone())
            .await?;
        if let Some(options) = result.get("configOptions") {
            self.live(id).state.lock().await.agent_state["configOptions"] = options.clone();
        }
        if params["configId"] == "model"
            && let Some(model) = params["value"].as_str()
            && let Err(e) = self.store.set_session_model(id, model).await
        {
            tracing::warn!(session = %id, error = %e, "recording the session's model");
        }
        Ok(result)
    }

    /// Up to `limit` of the session's latest recorded updates before `before`. A UI gets the latest when it loads a
    /// session and older pages as it asks for them, so neither it nor the runtime holds a long session's whole log.
    pub async fn events_before(
        &self,
        id: Uuid,
        before: i64,
        limit: i64,
    ) -> Result<Vec<(i64, DateTime<Utc>, Value)>, sqlx::Error> {
        self.store.events_before(id, before, limit).await
    }

    /// The sequence number of the session's latest recorded update; 0 when it has none.
    pub async fn last_event(&self, id: Uuid) -> Result<i64, sqlx::Error> {
        self.store.last_event(id).await
    }

    /// Whether the session's log still holds the event with this sequence number, which a load resuming from a UI's
    /// own place needs it to (#449).
    pub async fn has_event(&self, id: Uuid, seq: i64) -> Result<bool, sqlx::Error> {
        self.store.has_event(id, seq).await
    }

    /// Up to `limit` of the session's recorded updates after `after` and before `before`, oldest first: what a UI
    /// that reconnects is sent, rather than the whole latest page again (#449).
    pub async fn events_after(
        &self,
        id: Uuid,
        after: i64,
        before: i64,
        limit: i64,
    ) -> Result<Vec<(i64, DateTime<Utc>, Value)>, sqlx::Error> {
        self.store.events_after(id, after, before, limit).await
    }

    /// Everything a UI needs when it loads a session, but the log.
    pub async fn replay(&self, id: Uuid) -> Result<Replay, sqlx::Error> {
        let live = self.live(id);
        let state = live.state.lock().await;
        let agent_state = if state.agent_state.is_null() {
            self.store
                .get_session(id)
                .await?
                .and_then(|r| r.agent_state)
                .unwrap_or_else(|| json!({}))
        } else {
            state.agent_state.clone()
        };
        let mut permissions: Vec<(u64, String, Value)> = state
            .permissions
            .iter()
            .map(|(pid, p)| (*pid, p.method.clone(), p.params.clone()))
            .collect();
        permissions.sort_by_key(|(pid, _, _)| *pid);
        Ok(Replay {
            agent_state,
            permissions,
            queue: Self::queue_notification(id, &state),
        })
    }

    /// Shows the user questions from the agent's `ask_user` tool, without the agent waiting: the answer reaches it
    /// as a notice.
    pub async fn ask(self: &Arc<Self>, id: Uuid, questions: Value) -> Result<Uuid, String> {
        let forwarded = self
            .forward(id, || crate::handle::Call::Ask {
                questions: questions.clone(),
            })
            .await
            .map_err(crate::handle::question_refusal)?;
        if let Some(key) = forwarded {
            return key
                .as_str()
                .and_then(|k| k.parse().ok())
                .ok_or_else(|| "the session's owner kept the question, but didn't say how".into());
        }
        let params = crate::questions::elicitation(&questions, &id.to_string())?;
        let key = Uuid::new_v4();
        self.store
            .save_question(id, key, &questions)
            .await
            .map_err(|e| format!("couldn't keep the question: {e}"))?;
        self.show_question(id, key, questions, params).await;
        Ok(key)
    }

    /// Writes a question that closed as a span from when it was asked (#487): how long the session waited on the user.
    /// `how` is the answer's action (`accept`, `decline`, `cancel`) or `withdrawn`.
    fn trace_question(&self, id: Uuid, asked: DateTime<Utc>, how: &str) {
        self.traces()
            .finished_about(id, question_span(asked, self.now(), how));
    }

    /// The agent takes back a question it asked with `ask_user` that no longer applies, saying why: it closes for the
    /// user, stops counting as waiting, and is kept out of the restart's restore; the chat says it was withdrawn. The
    /// agent is told nothing: it did this itself, and nothing answers it.
    pub async fn withdraw_question(
        self: &Arc<Self>,
        id: Uuid,
        key: Uuid,
        reason: &str,
    ) -> Result<(), String> {
        let forwarded = self
            .forward(id, || crate::handle::Call::WithdrawQuestion {
                key,
                reason: reason.to_owned(),
            })
            .await
            .map_err(crate::handle::question_refusal)?;
        if forwarded.is_some() {
            return Ok(());
        }
        let live = self.live(id);
        let open = |state: &LiveState| {
            state
                .permissions
                .iter()
                .find_map(|(pid, p)| match &p.asker {
                    Asker::Tool {
                        key: asked,
                        questions,
                    } if *asked == key => Some((*pid, questions.clone())),
                    _ => None,
                })
        };
        const GONE: &str = "no such open question of yours: it was answered or withdrawn already";
        if open(&*live.state.lock().await).is_none() {
            return Err(GONE.into());
        }
        // Forgotten for good first: if that can't be done, it stays open and can be withdrawn again, rather than
        // closing now and coming back after a restart.
        let asked_at = self
            .store
            .forget_question(key)
            .await
            .map_err(|e| format!("couldn't withdraw the question, it stays open: {e}"))?;
        let (pid, questions) = {
            let mut state = live.state.lock().await;
            // Answered while it was being forgotten: its answer went to the agent, and there's nothing to take back.
            let Some((pid, questions)) = open(&state) else {
                return Err(GONE.into());
            };
            state.permissions.remove(&pid);
            live.sync_asks(&mut state);
            (pid, questions)
        };
        self.broadcast_session(id).await;
        self.broadcast(
            id,
            UiEvent::PermissionResolved {
                id: pid,
                tool_call_id: None,
            },
        );
        if let Some(asked_at) = asked_at {
            self.trace_question(id, asked_at, "withdrawn");
        }
        let asked = questions[0]["question"].as_str().unwrap_or_default();
        self.record(
            id,
            json!({
                "sessionUpdate": "notice", "severity": "info",
                "title": format!("Withdrawn: {reason}"),
                "description": format!("The agent took back its question: {asked}"),
            }),
        )
        .await;
        Ok(())
    }

    /// Shows the questions a restart left unanswered again (#39). On an error reading them it shows none, for the
    /// caller to try again.
    pub async fn restore_questions(&self) -> sqlx::Result<()> {
        for (id, key, questions) in self.store.questions().await? {
            self.restore_question(id, key, questions).await;
        }
        Ok(())
    }

    /// Shows one of session `id`'s unanswered questions again ([`Hub::restore_questions`]).
    async fn restore_question(&self, id: Uuid, key: Uuid, questions: Value) {
        // Shown already: by startup's restore, before the entry loaded what its session left on its first claim.
        let shown = self
            .live(id)
            .state
            .lock()
            .await
            .permissions
            .values()
            .any(|p| matches!(&p.asker, Asker::Tool { key: shown, .. } if *shown == key));
        if shown {
            return;
        }
        match crate::questions::elicitation(&questions, &id.to_string()) {
            Ok(params) => self.show_question(id, key, questions, params).await,
            Err(e) => tracing::warn!(session = %id, error = %e, "restoring a question"),
        }
    }

    async fn show_question(&self, id: Uuid, key: Uuid, questions: Value, mut params: Value) {
        // The question's own id, the same every time it's shown, e.g. again after a reconnect or a restart: UIs tell
        // questions apart by it, two identical ones included (#300).
        params["_meta"] = json!({"sloppod": {"questionId": key.to_string()}});
        let pid = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            state.next_permission += 1;
            let pid = state.next_permission;
            state.permissions.insert(
                pid,
                Permission {
                    method: "elicitation/create".into(),
                    params: params.clone(),
                    asker: Asker::Tool { key, questions },
                    // An `ask_user` question has no server behind it to finish it: the agent answers it, or the user
                    // never does (#481).
                    completable: false,
                },
            );
            live.sync_asks(&mut state);
            pid
        };
        self.broadcast_session(id).await;
        self.broadcast(
            id,
            UiEvent::PermissionRequest {
                id: pid,
                method: "elicitation/create".into(),
                params,
            },
        );
    }

    /// Whether a turn of session `id`'s is running: as this replica knows if it owns the session, or as the phase its
    /// owner stored says if that's another replica (ADR 38): working, or waiting on a permission request its agent made
    /// mid-turn.
    pub async fn turn_running(&self, id: Uuid) -> bool {
        if !self.owns(id).await {
            let elsewhere = match self.store.session_owner(id).await {
                Ok(owner) => owner.is_some_and(|(replica, _)| Some(replica) != self.replica()),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "finding the session's owner");
                    false
                }
            };
            if elsewhere {
                return matches!(
                    self.store.get_session(id).await,
                    Ok(Some(row)) if matches!(row.phase, Phase::Working | Phase::Waiting)
                );
            }
        }
        match self.existing(id) {
            Some(live) => live.state.lock().await.turn_running,
            None => false,
        }
    }

    /// Counts a turn the hub sent to `agent` as ended, if that is still the current agent. One that hit the usage
    /// limit leaves the session waiting for the reset; one that ended well ends any such wait.
    async fn turn_finished(self: &Arc<Self>, id: Uuid, agent: &Arc<AgentConn>, end: TurnEnd) {
        // A turn whose link was replaced or dropped hasn't ended: the agent may still be running it, under a newer
        // link. A usage limit its agent said, held for, is the account's whatever the link: it's worked out for the
        // session all the same.
        let stale = {
            let live = self.live(id);
            let state = live.state.lock().await;
            let stale = !state.ends_on(agent);
            if stale && !holds_for(&state, agent) {
                return;
            }
            stale
        };
        if !stale {
            self.heard_from_agent(id);
        }
        let now = self.now();
        let limit_hit = self.limit_hit.lock().unwrap().clone();
        let next = match (&end, limit_hit) {
            (TurnEnd::Limited(reset), Some(limit_hit)) => limit_hit(id, *reset).await,
            (TurnEnd::Limited(reset), None) => limits::Next::Wait(*reset),
            _ => limits::Next::Wait(None),
        };
        // A limit the runtime doesn't know of, an endpoint's (#461), is an ordinary failure, its error as it came.
        let end = match (end, &next) {
            (TurnEnd::Limited(_), limits::Next::Failed(error)) => TurnEnd::Failed(error.clone()),
            (end, _) => end,
        };
        let (limited, queued, stale, wake) = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let was_pending = take_hold_of(&mut state, agent);
            let stale = !state.ends_on(agent);
            if stale && !was_pending {
                return;
            }
            if !stale {
                state.turns_ended += 1;
                state.last_turn = Some(end.clone());
                state.turn_before_at = state.last_turn_at.replace(now);
            }
            let until = match end {
                TurnEnd::Limited(_) => match next {
                    // Another account isn't limited: the wait ends at once, and the session carries on with it.
                    limits::Next::Fallback(notice) => {
                        state.limit_notice = Some(notice);
                        Some(now)
                    }
                    limits::Next::Wait(reset) => {
                        state.limit_notice = None;
                        Some(limits::wait_until(reset, now))
                    }
                    limits::Next::Failed(_) => state.limited_until,
                },
                TurnEnd::Ended | TurnEnd::Cancelled => None,
                TurnEnd::Failed(_) => state.limited_until,
            };
            let changed = until != state.limited_until;
            if changed {
                state.limited_until = until;
                match until {
                    Some(_) => self.save_limit(id, until).await,
                    None => self.end_limit(id, now).await,
                }
            }
            // A limit held for that came to nothing (one the runtime doesn't know the accounts of, #461, is an
            // ordinary failure): what queued meanwhile goes now, to the session's agent of now, taken before anything
            // else can start a turn.
            let current = state.agent.clone().filter(|a| !a.is_closed());
            let released = was_pending && until.is_none() && !state.turn_running;
            // Parked meanwhile, with a message the hold kept from waking it: it's woken for that now.
            let wake = released && current.is_none() && asks_for_agent(&state.queue);
            let queued = match current {
                Some(current) if released => self
                    .take_queue_to_run(id, &mut state)
                    .await
                    .map(|next| (current, next)),
                _ => None,
            };
            (until.filter(|_| changed), queued, stale, wake)
        };
        if wake && let Err(e) = self.wake_for_message(id).await {
            tracing::warn!(session = %id, error = %e.message, "waking a session whose limit came to nothing");
        }
        if let Some(until) = limited {
            tracing::info!(session = %id, %until, "the session hit its usage limit; it carries on then");
            self.resume_at(id, until);
        }
        if let Some((current, next)) = queued {
            self.run_taken(id, &current, Some(next)).await;
        }
        if stale {
            return;
        }
        // A turn that was stopped, or failed, is marked in the transcript, where the user can resume it with one
        // click (#406). One that hit the usage limit carries on by itself.
        let marker = match &end {
            TurnEnd::Cancelled => Some(("info", "Stopped", None)),
            TurnEnd::Failed(error) => Some(("warning", "The turn failed", Some(error.clone()))),
            TurnEnd::Ended | TurnEnd::Limited(_) => None,
        };
        if let Some((severity, title, description)) = marker {
            if let TurnEnd::Failed(error) = &end {
                if let Err(e) = self.store.record_failure(id, title, Some(error)).await {
                    tracing::warn!(session = %id, error = %e, "keeping the session's failure");
                }
                let turn_failed = self.turn_failed.lock().unwrap().clone();
                if let Some(turn_failed) = turn_failed {
                    tokio::spawn(turn_failed(id, error.clone()));
                }
            }
            self.record(
                id,
                json!({
                    "sessionUpdate": "notice", "severity": severity, "title": title, "description": description,
                    "resume": true,
                }),
            )
            .await;
        }
        let turn_ended = self.turn_ended.lock().unwrap().clone();
        if let (TurnEnd::Ended, Some(turn_ended)) = (end, turn_ended) {
            tokio::spawn(turn_ended(id));
        }
    }

    /// Keeps when a session waiting for its usage limit carries on, and tells the UIs; under the state lock.
    /// Ends the session's wait for its usage limit at `at`, and a review round's it works on, in one write.
    async fn end_limit(&self, id: Uuid, at: DateTime<Utc>) {
        self.limit_saved(id, self.store.end_limit(id, at).await)
            .await;
    }

    async fn save_limit(&self, id: Uuid, until: Option<DateTime<Utc>>) {
        self.limit_saved(id, self.store.set_limited_until(id, until).await)
            .await;
    }

    async fn limit_saved(&self, id: Uuid, saved: sqlx::Result<Option<crate::db::SessionRow>>) {
        match saved {
            Ok(Some(row)) => {
                self.touch(id);
                self.broadcast(
                    id,
                    UiEvent::Notification {
                        seq: None,
                        message: notification(
                            "_sloppod/session",
                            json!({"session": self.session_api(&row).await}),
                        ),
                    },
                )
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "keeping the session's usage limit")
            }
        }
    }

    /// When the session waiting for its usage limit is to carry on, if it is.
    pub async fn limited_until(&self, id: Uuid) -> Option<DateTime<Utc>> {
        self.live(id).state.lock().await.limited_until
    }

    /// Moves a session's wait for its usage limit to end at `until`, e.g. now that its credential isn't limited any
    /// more; a session that isn't waiting is left alone.
    pub async fn move_limit(self: &Arc<Self>, id: Uuid, until: DateTime<Utc>) {
        match self
            .forward(id, || crate::handle::Call::MoveLimit { until })
            .await
        {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "moving a usage limit at the session's owner");
                return;
            }
        }
        {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            if state.limited_until.is_none_or(|current| current == until) {
                return;
            }
            state.limited_until = Some(until);
            self.save_limit(id, Some(until)).await;
        }
        self.resume_at(id, until);
    }

    /// Has a session whose turn ended at its usage limit unnoticed wait for it until `until`, as if the turn had failed
    /// on it: e.g. one its autopilot run would otherwise park as idle with nothing to wake it (ADR 32). One already
    /// waiting or working a limit out, in a turn, or stopped is left alone.
    pub async fn wait_for_limit(self: &Arc<Self>, id: Uuid, until: DateTime<Utc>) {
        match self
            .forward(id, || crate::handle::Call::WaitForLimit { until })
            .await
        {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "starting a wait for a usage limit at the session's owner");
                return;
            }
        }
        {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            if state.held_for_limit() || state.turn_running || state.stopped {
                return;
            }
            state.limit_notice = None;
            state.limited_until = Some(until);
            self.save_limit(id, Some(until)).await;
        }
        tracing::info!(session = %id, %until, "the session ended at its usage limit unnoticed; it carries on then");
        self.resume_at(id, until);
    }

    /// Drops a session's wait for its usage limit, so the reset doesn't carry it on: e.g. one held after its autopilot
    /// run (ADR 32). What was queued stays queued for its next wake.
    pub async fn drop_limit(self: &Arc<Self>, id: Uuid) {
        match self.forward(id, || crate::handle::Call::DropLimit).await {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "dropping a usage limit at the session's owner");
                return;
            }
        }
        let live = self.live(id);
        let mut state = live.state.lock().await;
        if state.limited_until.take().is_some() {
            state.limit_notice = None;
            self.end_limit(id, self.now()).await;
        }
    }

    /// Carries the session on at `until`, unless its wait has ended or moved meanwhile, or this replica no longer owns
    /// the session (ADR 38): the replica that claimed it since loaded its wait, and carries it on itself.
    fn resume_at(self: &Arc<Self>, id: Uuid, until: DateTime<Utc>) {
        let hub = self.clone();
        tokio::spawn(async move {
            let wait = (until - hub.now()).to_std().unwrap_or_default();
            tokio::time::sleep(wait).await;
            if hub.owns(id).await {
                hub.resume_after_limit(id, until).await;
            }
        });
    }

    /// Ends a session's wait for its usage limit, if it's still the one that was to end at `until`: the session is
    /// told to carry on, in one turn with whatever queued meanwhile. If that turn hits the limit again, it waits again.
    pub async fn resume_after_limit(self: &Arc<Self>, id: Uuid, until: DateTime<Utc>) {
        let (start, wake, block) = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            if state.limited_until != Some(until) || state.stopped {
                return;
            }
            let text = state
                .limit_notice
                .take()
                .unwrap_or_else(|| LIMIT_RESET_NOTICE.to_owned());
            let notice = notice_queued(&text);
            let block = notice.blocks[0].clone();
            // A turn the user started meanwhile carries on by itself, and the queue runs after it.
            if state.turn_running {
                state.limited_until = None;
                self.end_limit(id, self.now()).await;
                (None, false, block)
            } else {
                let up = state.agent.is_some() && state.agent_session_id.is_some();
                // Kept before the wait is cleared, so a restart in between still carries on; one kept by a restart
                // that came after it isn't queued again.
                let kept = state.queue.iter().any(|q| q.blocks.first() == Some(&block));
                if !kept {
                    state.queue.insert(0, notice);
                }
                let start = if up {
                    state.turn_running = true;
                    let queued = std::mem::take(&mut state.queue);
                    let held = self.hold(id, &mut state, &queued).await;
                    state.agent.clone().map(|agent| (agent, queued, held))
                } else {
                    self.save_queue(id, &state).await;
                    None
                };
                state.limited_until = None;
                self.end_limit(id, self.now()).await;
                (start, !up, block)
            }
        };
        self.record_notice(id, &block, None, None).await;
        if let Some((agent, queued, held)) = start {
            self.broadcast_queue(id).await;
            tokio::spawn(self.clone().run_queued(id, agent, None, queued, held));
        }
        if wake && let Err(e) = self.wake_queued_for(id, WakeFor::LimitReset).await {
            tracing::warn!(session = %id, error = %e.message, "waking a session whose usage limit reset");
        }
    }

    /// Puts back the waits for usage limits a restart left, and returns them for [`Self::resume_limits`] once the
    /// queues are back too, so none carries on, and keeps its queue, before its queue is restored.
    pub async fn restore_limits(&self) -> Vec<(Uuid, DateTime<Utc>)> {
        let limited = match self.store.limited_sessions().await {
            Ok(limited) => limited,
            Err(e) => {
                tracing::error!(error = %e, "loading sessions waiting for their usage limit");
                return Vec::new();
            }
        };
        for (id, until) in &limited {
            self.live(*id).state.lock().await.limited_until = Some(*until);
        }
        limited
    }

    /// Has the restored waits carry on when they were to.
    pub fn resume_limits(self: &Arc<Self>, limited: Vec<(Uuid, DateTime<Utc>)>) {
        for (id, until) in limited {
            self.resume_at(id, until);
        }
    }

    /// How many of the session's turns have ended, and how the last one did.
    pub async fn turns_ended(&self, id: Uuid) -> (u64, Option<TurnEnd>) {
        let live = self.live(id);
        let state = live.state.lock().await;
        (state.turns_ended, state.last_turn.clone())
    }

    /// Parks a session between turns (ADR 5): lets go of its agent, then `suspend` ends its pod. Messages sent
    /// meanwhile stay queued for its wake. Refused during a turn, as one that starts while parking can't.
    pub async fn park<F, Fut>(self: &Arc<Self>, id: Uuid, suspend: F) -> Result<(), ParkError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        self.park_if(id, Quiet::No, suspend, || async { Ok(()) })
            .await
            .map(|_| ())
    }

    /// Parks a session like [`Hub::park`], or runs `parked` under the same transition lock if it's parked already: so
    /// what `parked` does lands before a wake that comes meanwhile, as what `suspend` does when it parks the session.
    pub async fn park_else<F, Fut, G, GFut>(
        self: &Arc<Self>,
        id: Uuid,
        suspend: F,
        parked: G,
    ) -> Result<(), ParkError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
        G: FnOnce() -> GFut,
        GFut: Future<Output = anyhow::Result<()>>,
    {
        self.park_if(id, Quiet::No, suspend, parked)
            .await
            .map(|_| ())
    }

    /// Parks a session like [`Hub::park`], but only if it's idle with nothing going on: no turn, nothing queued, no
    /// permission request or `ask_user` question open, its supervisor says none of the agent's commands are running, and no task in the agent's own
    /// process (a Workflow, a background Agent) started within [`HOLDS_PARK_FOR`](crate::background::HOLDS_PARK_FOR) is running as far as its updates
    /// tell. Checked under its transition
    /// lock; says whether it parked it.
    pub async fn park_quiet<F, Fut>(
        self: &Arc<Self>,
        id: Uuid,
        suspend: F,
    ) -> Result<bool, ParkError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        self.park_if(id, Quiet::Yes, suspend, || async { Ok(()) })
            .await
    }

    /// Parks a session like [`Hub::park_quiet`], except that an `ask_user` question open doesn't keep it up unless it's
    /// a sub-session: for the idle sweep (ADR 25), whose caller has checked that the answer's news would wake it. A
    /// sub-session's answer can find its tree full, whose wake then waits for another reason to come.
    pub async fn park_idle<F, Fut>(
        self: &Arc<Self>,
        id: Uuid,
        suspend: F,
    ) -> Result<bool, ParkError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        self.park_if(id, Quiet::PastQuestions, suspend, || async { Ok(()) })
            .await
    }

    async fn park_if<F, Fut, G, GFut>(
        self: &Arc<Self>,
        id: Uuid,
        quiet: Quiet,
        suspend: F,
        parked: G,
    ) -> Result<bool, ParkError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
        G: FnOnce() -> GFut,
        GFut: Future<Output = anyhow::Result<()>>,
    {
        let live = self.live(id);
        let _transition = live.transition.lock().await;
        let questions_hold = match self
            .store
            .get_session(id)
            .await
            .map_err(anyhow::Error::from)?
        {
            Some(row) if row.phase() == Phase::Stopped => return Err(ParkError::Stopped),
            Some(row) if row.phase() == Phase::Parked => {
                parked().await?;
                return Ok(quiet == Quiet::No);
            }
            Some(row) if quiet != Quiet::No && row.phase() != Phase::Idle => return Ok(false),
            Some(row) => quiet != Quiet::PastQuestions || row.parent_id.is_some(),
            None => return Err(ParkError::Stopped),
        };
        let (agent, agent_session_id) = {
            let mut state = live.state.lock().await;
            if state.turn_running {
                return if quiet != Quiet::No {
                    Ok(false)
                } else {
                    Err(ParkError::InTurn)
                };
            }
            let busy = asks_for_agent(&state.queue)
                || agent_blocked(&state)
                || (questions_hold && !state.permissions.is_empty())
                || live.running_commands().is_none_or(|running| running > 0)
                || state.background.holds_park(Instant::now());
            if quiet != Quiet::No && busy {
                return Ok(false);
            }
            live.end_work(&mut state);
            self.traces().agent_idle(id, "parked", None);
            (state.agent.take(), state.agent_session_id.take())
        };
        // Parked before the pod ends, so its supervisor's attempts to reconnect meanwhile are turned away. Unsaved, the
        // session would still look active with its pod gone: not woken, and placed again on the next startup.
        if let Err(e) = self.save_phase(id, Phase::Parked).await {
            self.unpark(id, agent, agent_session_id).await;
            return Err(anyhow::Error::from(e)
                .context("saving the parked phase")
                .into());
        }
        if let Err(e) = suspend().await {
            self.unpark(id, agent, agent_session_id).await;
            return Err(e.into());
        }
        if let Some(agent) = agent {
            agent.close();
        }
        // News told it once its agent was taken, before it was parked, found it neither up nor parked; its wake, which
        // waits for this transition, goes ahead now that it is.
        let news = {
            let state = live.state.lock().await;
            (!state.held_for_limit())
                .then(|| news_waiting(&state.queue))
                .flatten()
        };
        if let Some(why) = news {
            self.wake_for_news(id, why);
        }
        Ok(true)
    }

    /// Replaces a quiet session's pod (#28), and says whether it did. Under the session's transition lock, and only
    /// if it's idle with nothing going on (no turn, nothing queued, no open request, none of the agent's commands
    /// known to be running, no recent task in the agent's own process, as for [`Hub::park_quiet`]), its agent stops getting work: what comes in meanwhile waits for the agent in the new
    /// pod. Then `replace` ends the pod. If that fails, the agent is given back.
    pub async fn replace_pod<F, Fut>(self: &Arc<Self>, id: Uuid, replace: F) -> anyhow::Result<bool>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        self.when_quiet(id, false, |_| replace()).await
    }

    /// Replaces a quiet and settled session's pod, as [`Hub::restart_agent`] restarts its agent: only once none of the
    /// agent's commands are known to run, from a report after the last turn ended, so moving its pod for memory (ADR 39)
    /// never cuts off a build. Says whether it did.
    pub async fn move_pod<F, Fut>(self: &Arc<Self>, id: Uuid, replace: F) -> anyhow::Result<bool>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        self.when_quiet(id, true, |_| replace()).await
    }

    /// Restarts a quiet session's agent in its pod (#323), as [`Hub::replace_pod`] replaces the pod: what comes in
    /// meanwhile waits for the agent's next start, which the supervisor's next link launches. Says whether it did.
    /// Stopping the agent would end its commands, so it waits until a report on them is known to be from after the
    /// last turn ended: the supervisor reports a change every [`COMMANDS_EVERY`], so a command started in the turn's
    /// last seconds may not be in the last report yet.
    pub async fn restart_agent(self: &Arc<Self>, id: Uuid) -> anyhow::Result<bool> {
        self.when_quiet(id, true, |agent| async move {
            let Some(agent) = agent else {
                anyhow::bail!("the session has no agent");
            };
            if !agent.restart() {
                anyhow::bail!("the agent's link has gone");
            }
            Ok(())
        })
        .await
    }

    /// The number this hub showed `ask_user` question `key` of session `id` under, while it's open.
    pub(crate) async fn question_request(&self, id: Uuid, key: Uuid) -> Option<u64> {
        let live = self.existing(id)?;
        let state = live.state.lock().await;
        state
            .permissions
            .iter()
            .find_map(|(pid, p)| match &p.asker {
                Asker::Tool { key: shown, .. } if *shown == key => Some(*pid),
                _ => None,
            })
    }

    /// Restarts the agent in its running turn, at the session's owner (ADR 38); why not, if it can't.
    pub async fn restart_turn(self: &Arc<Self>, id: Uuid, notice: String) -> Result<(), String> {
        let forwarded = self
            .forward(id, || crate::handle::Call::RestartTurn {
                notice: notice.clone(),
            })
            .await
            .map_err(|e| e.message)?;
        if forwarded.is_some() {
            return Ok(());
        }
        self.restart_turn_here(id, notice)
            .await
            .map_err(str::to_owned)
    }

    /// Restarts the agent in its pod in the middle of its turn, as its owner asks when it has gone quiet: one that has
    /// stopped answering may not take a cancel either. The agent loads the session again and is told `notice`; the
    /// turn's messages go to it again, as after a runtime restart, since it may not have taken them. Refused, with why,
    /// without a running turn, an agent whose supervisor restarts it, or a count from that supervisor of none of the
    /// agent's commands running: the supervisor stops only the agent's own process, and a command it leaves behind
    /// would go on beside the next agent.
    async fn restart_turn_here(&self, id: Uuid, notice: String) -> Result<(), &'static str> {
        let live = self.live(id);
        let mut state = live.state.lock().await;
        if !state.turn_running {
            return Err("no turn is running");
        }
        let Some(agent) = state.agent.clone() else {
            return Err("the session's agent isn't linked");
        };
        if !agent.restarts_in_turn() {
            return Err(
                "the session's pod is too old to restart its agent; it gets a newer one when it's next recreated",
            );
        }
        if live.running_commands() != Some(0) {
            return Err(
                "the agent's commands are running, or its supervisor hasn't said whether they are",
            );
        }
        // A command it started since it was last heard from (as a tool call), or since its turn started or carried
        // on, may not be in the count yet.
        let heard = (*live.heard_at.lock().expect("hub lock"))
            .max(*live.heard_shown.lock().expect("hub lock"));
        if heard.is_some_and(|at| self.now() - at < settle_after()) {
            return Err(
                "the agent was heard from just now; the count of its commands may not cover what it started",
            );
        }
        if !agent.restart_in_turn() {
            return Err("the session's agent isn't linked");
        }
        tracing::info!(session = %id, "restarting the agent in its turn, as its owner asked");
        state.restart_notice = Some(notice);
        state.restart_asked = true;
        Ok(())
    }

    /// Restarts a quiet session's agent like [`Hub::restart_agent`] if it's out of date for `servers`, the MCP servers
    /// its grants serve it now (`AgentConn::restart_due`), and says whether it did. When that brings it servers it
    /// didn't have, it gets a turn once it's back, to use them: a session asks for a server to use it now.
    pub async fn restart_agent_for(
        self: &Arc<Self>,
        id: Uuid,
        servers: &[String],
    ) -> anyhow::Result<bool> {
        let Some(agent) = self.agent(id).await else {
            return Ok(false);
        };
        if !agent.restart_due(servers) {
            return Ok(false);
        }
        // Kept before the restart, which the new agent's start can follow at once, and stored, so a runtime restart
        // before that start doesn't lose them.
        let live = self.live(id);
        let added: Vec<String> = {
            let _state = live.state.lock().await;
            let mut due = self.store.tools_due(id).await?;
            let added: Vec<String> = agent
                .new_servers(servers)
                .into_iter()
                .filter(|name| !due.contains(name))
                .collect();
            if !added.is_empty() {
                due.extend(added.iter().cloned());
                self.store.set_tools_due(id, &due).await?;
            }
            added
        };
        let restarted = self.restart_agent(id).await;
        if !added.is_empty() && !matches!(restarted, Ok(true)) {
            let _state = live.state.lock().await;
            let kept = match self.store.tools_due(id).await {
                Ok(mut due) => {
                    due.retain(|name| !added.contains(name));
                    self.store.set_tools_due(id, &due).await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = kept {
                tracing::warn!(session = %id, error = %e, "taking back the servers due to an agent that wasn't restarted");
            }
        }
        restarted
    }

    /// The notice for the servers due to the session's agent that it has now, if any; those that didn't answer as it
    /// started stay due, and those it wasn't started with at all, no longer granted, aren't any more. Under the
    /// session's state lock.
    async fn tools_arrived_with(&self, id: Uuid, agent: &AgentConn) -> Option<String> {
        let due = match self.store.tools_due(id).await {
            Ok(due) if due.is_empty() => return None,
            Ok(due) => due,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "reading the servers due to the agent");
                return None;
            }
        };
        let (arrived, missing) = agent.reaches(&due);
        if let Err(e) = self.store.set_tools_due(id, &missing).await {
            // Told now, it would be told again at its next start; not told, it would sit idle.
            tracing::warn!(session = %id, error = %e, "storing the servers still due to the agent");
        }
        tools_arrived(&arrived)
    }

    /// Runs `f` with the session's agent once it has stopped getting work, if the session is quiet; see
    /// [`Hub::replace_pod`]. `settled`: only once the agent's commands are known, none are running, and the last turn
    /// ended long enough ago for that to count ([`Hub::restart_agent`]).
    async fn when_quiet<F, Fut>(
        self: &Arc<Self>,
        id: Uuid,
        settled: bool,
        f: F,
    ) -> anyhow::Result<bool>
    where
        F: FnOnce(Option<Arc<AgentConn>>) -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        let live = self.live(id);
        let _transition = live.transition.lock().await;
        let idle = self
            .store
            .get_session(id)
            .await?
            .is_some_and(|row| row.phase() == Phase::Idle);
        if !idle {
            return Ok(false);
        }
        let (agent, agent_session_id) = {
            let mut state = live.state.lock().await;
            let busy = state.turn_running
                || asks_for_agent(&state.queue)
                || agent_blocked(&state)
                || live.running_commands().is_some_and(|running| running > 0)
                || state.background.holds_park(Instant::now());
            let unsettled = settled
                && (live.running_commands() != Some(0)
                    || state
                        .last_turn_at
                        .is_some_and(|at| self.now() - at < settle_after()));
            if busy || unsettled || state.agent_session_id.is_none() {
                return Ok(false);
            }
            (state.agent.clone(), state.agent_session_id.take())
        };
        if let Err(e) = f(agent.clone()).await {
            self.unpark(id, agent, agent_session_id).await;
            return Err(e);
        }
        Ok(true)
    }

    /// Runs `f` while no other pick of the session's model is recorded or applied (#461).
    pub async fn one_switch_at_a_time<F, T>(&self, id: Uuid, f: F) -> T
    where
        F: Future<Output = T>,
    {
        let live = self.live(id);
        let _switching = live.switching.lock().await;
        f.await
    }

    /// Moves a session onto another provider's model (#461), under its transition lock and only while nothing is in
    /// flight: parked, when `change` records it and the session starts on it when woken; or idle, with no turn,
    /// queue, open request or running command, when `change` records it and `replace` starts the agent again on a
    /// new pod. If either fails, `revert` puts back whatever was changed and the old agent carries on, so the
    /// agent never runs against routing that isn't its own. Says whether it moved; `false` when the session isn't
    /// quiet, and nothing was changed.
    pub async fn switch_provider<C, CF, R, RF, V, VF>(
        self: &Arc<Self>,
        id: Uuid,
        change: C,
        replace: R,
        revert: V,
    ) -> anyhow::Result<bool>
    where
        C: FnOnce() -> CF,
        CF: Future<Output = anyhow::Result<()>>,
        R: FnOnce() -> RF,
        RF: Future<Output = anyhow::Result<()>>,
        V: FnOnce() -> VF,
        VF: Future<Output = anyhow::Result<()>>,
    {
        let live = self.live(id);
        let _transition = live.transition.lock().await;
        let phase = self.store.get_session(id).await?.map(|row| row.phase());
        let quiet = match phase {
            Some(Phase::Parked) => None,
            Some(Phase::Idle) => {
                let mut state = live.state.lock().await;
                let busy = state.turn_running
                    || asks_for_agent(&state.queue)
                    || !state.permissions.is_empty()
                    || live.running_commands().is_some_and(|running| running > 0)
                    || state.background.holds_park(Instant::now());
                if busy || state.agent_session_id.is_none() {
                    return Ok(false);
                }
                Some((state.agent.clone(), state.agent_session_id.take()))
            }
            _ => return Ok(false),
        };
        // A parked session only needs the record; an idle one, a new pod too.
        let moved = match change().await {
            Ok(()) if quiet.is_some() => replace().await,
            done => done,
        };
        if let Err(e) = moved {
            // Whatever part of the change was made is put back, a parked session's too.
            if let Err(undo) = revert().await {
                tracing::error!(session = %id, error = %undo, "putting back a session's model after its move failed");
            }
            if let Some((agent, agent_session_id)) = quiet {
                self.unpark(id, agent, agent_session_id).await;
            }
            return Err(e);
        }
        Ok(true)
    }

    /// Gives a session whose suspend failed its agent back, and runs what was sent to it meanwhile.
    async fn unpark(
        self: &Arc<Self>,
        id: Uuid,
        agent: Option<Arc<AgentConn>>,
        agent_session_id: Option<String>,
    ) {
        let taken = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            let up = agent.is_some() && agent_session_id.is_some();
            state.agent = agent.clone();
            state.agent_session_id = agent_session_id;
            match agent.filter(|_| up) {
                Some(agent) if asks_for_agent(&state.queue) && !state.held_for_limit() => {
                    let queued = std::mem::take(&mut state.queue);
                    let held = self.hold(id, &mut state, &queued).await;
                    state.turn_running = true;
                    self.set_phase(id, Phase::Working).await;
                    turn_started();
                    Some((agent, queued, held))
                }
                Some(_) => {
                    self.set_phase(id, Phase::Idle).await;
                    None
                }
                None => {
                    self.set_phase(id, Phase::Disconnected).await;
                    None
                }
            }
        };
        if let Some((agent, queued, held)) = taken {
            self.broadcast_queue(id).await;
            tokio::spawn(self.clone().run_queued(id, agent, None, queued, held));
        }
    }

    /// Runs `run` with the session as it is now, read under its egress lock, held until `run` ends: for work that
    /// writes to its egress only sometimes, such as its Kubernetes access, which follows its grants whether it's acting
    /// or not.
    pub async fn with_egress<T, F, Fut>(&self, id: Uuid, run: F) -> anyhow::Result<T>
    where
        F: FnOnce(Option<SessionRow>) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let (_egress, session) = self.store.lock_egress(id).await?;
        run(session).await
    }

    /// Applies the egress `spec` makes of the session as it is now, read under its egress lock: writes to a session's
    /// egress land one at a time, each with what it read, so the last to land reflects the current grants and phase.
    /// A session that isn't acting gets none, and `false` says so; waking applies its egress again.
    pub async fn apply_egress<F, Fut>(
        &self,
        id: Uuid,
        enforcer: &dyn Enforcer,
        spec: F,
    ) -> anyhow::Result<bool>
    where
        F: FnOnce(SessionRow) -> Fut,
        Fut: Future<Output = anyhow::Result<EgressSpec>>,
    {
        let (_egress, session) = self.store.lock_egress(id).await?;
        match session {
            Some(row) if row.not_acting().is_none() => {
                enforcer
                    .apply(&spec(row).await?)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Denies a stopping session's pod all egress but its link to the runtime, once any apply already under way has
    /// landed.
    pub async fn release_egress(&self, id: Uuid, enforcer: &dyn Enforcer) -> anyhow::Result<()> {
        let (_egress, _) = self.store.lock_egress(id).await?;
        release_egress(id, enforcer).await
    }

    /// Removes a stopped session's egress for good, once any apply already under way has landed.
    pub async fn remove_egress(&self, id: Uuid, enforcer: &dyn Enforcer) -> anyhow::Result<()> {
        let (_egress, _) = self.store.lock_egress(id).await?;
        remove_egress(id, enforcer).await
    }

    /// Runs `f` on a session while it's parked, under its transition lock and its egress lock, with the egress lock
    /// for `f` to write its egress under. Like [`Hub::while_parked`], but it holds across replicas too: a wake on any
    /// replica takes the egress lock to leave parked ([`Hub::wake_if_checked`]), so it waits for `f`, and what it puts
    /// back can't be undone by a sweep that read the session as parked.
    pub async fn while_parked_held<T, F, Fut>(&self, id: Uuid, f: F) -> anyhow::Result<Option<T>>
    where
        F: FnOnce(SessionRow, HeldEgress) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        self.while_so_held(id, |row| row.phase() == Phase::Parked, f)
            .await
    }

    /// Runs `f` like [`Hub::while_so`], under the session's egress lock too, if `holds` says so of its row read under
    /// that lock: for sweeps that act on a session that isn't acting (#71, #455), which a wake on any replica waits for
    /// (see [`Hub::while_parked_held`]). `f` writes the session's egress through the [`HeldEgress`] it's given: taking
    /// the egress lock again, as [`Hub::remove_egress`] does, would wait for itself.
    pub async fn while_so_held<P, T, F, Fut>(
        &self,
        id: Uuid,
        holds: P,
        f: F,
    ) -> anyhow::Result<Option<T>>
    where
        P: FnOnce(&SessionRow) -> bool,
        F: FnOnce(SessionRow, HeldEgress) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let live = self.live(id);
        let _transition = live.transition.lock().await;
        // Held here, not by what `f` is given, so it's held until `f` ends whether or not `f` keeps that.
        let (_egress, row) = self.store.lock_egress(id).await?;
        match row {
            Some(row) if holds(&row) => f(row, HeldEgress { id }).await.map(Some),
            _ => Ok(None),
        }
    }

    /// Runs `f` on a session while it's parked, under its transition lock, so it doesn't wake meanwhile; nothing if it
    /// isn't parked (any more). For removing what a parked session doesn't need (#455): what waking puts back can't be
    /// removed after it's put back.
    pub async fn while_parked<T, F, Fut>(&self, id: Uuid, f: F) -> anyhow::Result<Option<T>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        self.while_so(id, |row| row.phase() == Phase::Parked, |_| f())
            .await
    }

    /// Runs `f` on a session under its transition lock, with its row as it is then, if `holds` says so of that row;
    /// nothing otherwise, or if it's gone. For setting right what a session should have in its phase (#71): parking
    /// and waking can't change the phase it was decided on meanwhile.
    pub async fn while_so<P, T, F, Fut>(
        &self,
        id: Uuid,
        holds: P,
        f: F,
    ) -> anyhow::Result<Option<T>>
    where
        P: FnOnce(&crate::db::SessionRow) -> bool,
        F: FnOnce(crate::db::SessionRow) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let live = self.live(id);
        let _transition = live.transition.lock().await;
        match self.store.get_session(id).await? {
            Some(row) if holds(&row) => f(row).await.map(Some),
            _ => Ok(None),
        }
    }

    /// Wakes a parked session: `place` brings its pod back. A failure leaves it parked, so waking can be retried.
    /// Sessions that aren't parked are left as they are.
    pub async fn wake<F, Fut>(&self, id: Uuid, place: F) -> anyhow::Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        self.wake_if(id, |_| true, place).await
    }

    /// Wakes a parked session like [`Hub::wake`], if `may` says so of it as it is under its transition lock; one it
    /// doesn't is left parked, as it was.
    pub async fn wake_if<P, F, Fut>(&self, id: Uuid, may: P, place: F) -> anyhow::Result<()>
    where
        P: FnOnce(&crate::db::SessionRow) -> bool,
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        self.wake_if_checked(id, may, || async { Ok(true) }, place)
            .await
    }

    /// Wakes a parked session like [`Hub::wake_if`], if `check` too says so, under the transition lock, once `may` has:
    /// for what the session's row doesn't hold, such as whether the login of a preview that asks for the wake still
    /// holds (ADR 34).
    pub async fn wake_if_checked<P, C, CFut, F, Fut>(
        &self,
        id: Uuid,
        may: P,
        check: C,
        place: F,
    ) -> anyhow::Result<()>
    where
        P: FnOnce(&crate::db::SessionRow) -> bool,
        C: FnOnce() -> CFut,
        CFut: Future<Output = anyhow::Result<bool>>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        let live = self.live(id);
        let _transition = live.transition.lock().await;
        // Decided and left parked under its egress lock: a sweep on another replica that read it as parked under that
        // lock ([`Hub::while_so_held`]), such as archiving, is done before `may` and `check` see it, and one after sees
        // it isn't parked.
        let (egress, row) = self.store.lock_egress(id).await?;
        let parked = row.is_some_and(|row| row.phase() == Phase::Parked && may(&row));
        if !parked || !check().await? {
            return Ok(());
        }
        self.save_phase(id, Phase::Starting).await?;
        drop(egress);
        if let Err(e) = place().await {
            self.set_phase(id, Phase::Parked).await;
            return Err(e);
        }
        Ok(())
    }

    /// Stops a session for good; errs if that couldn't be saved, when it would still look active to the next startup.
    pub async fn stop(self: &Arc<Self>, id: Uuid) -> sqlx::Result<()> {
        // Stopped where the session lives (ADR 38), so its owner's queue and lease aren't written over from here.
        match self.forward(id, || crate::handle::Call::Stop).await {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(e) => {
                return Err(sqlx::Error::Protocol(format!(
                    "stopping the session at its owner: {}",
                    e.message
                )));
            }
        }
        self.stop_here(id).await
    }

    /// [`Hub::stop`] on this replica, which owns the session.
    pub(crate) async fn stop_here(&self, id: Uuid) -> sqlx::Result<()> {
        let (agent, queued) = {
            let live = self.live(id);
            let mut state = live.state.lock().await;
            state.stopped = true;
            live.end_work(&mut state);
            self.traces().agent_idle(id, "stopped", None);
            let queued = std::mem::take(&mut state.queue);
            state.in_flight.clear();
            self.save_queue(id, &state).await;
            (state.agent.take(), queued)
        };
        for reply in queued.into_iter().filter_map(|q| q.reply) {
            let _ = reply.send(Err(RpcError::of(
                ErrorKind::Conflict,
                "the session was stopped",
            )));
        }
        if let Some(agent) = agent {
            agent.close();
        }
        self.save_phase(id, Phase::Stopped).await
    }
}

/// Writes of a session's egress for a sweep that holds its egress lock ([`Hub::while_so_held`]), which only that
/// gives.
pub struct HeldEgress {
    id: Uuid,
}

impl HeldEgress {
    /// Denies the session's pod all egress but its link to the runtime.
    pub async fn release(&self, enforcer: &dyn Enforcer) -> anyhow::Result<()> {
        release_egress(self.id, enforcer).await
    }

    /// Removes the session's egress for good.
    pub async fn remove(&self, enforcer: &dyn Enforcer) -> anyhow::Result<()> {
        remove_egress(self.id, enforcer).await
    }
}

async fn release_egress(id: Uuid, enforcer: &dyn Enforcer) -> anyhow::Result<()> {
    let session = id.to_string();
    enforcer
        .release(&session, &crate::pods::pod_labels(&session))
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))
}

async fn remove_egress(id: Uuid, enforcer: &dyn Enforcer) -> anyhow::Result<()> {
    enforcer
        .remove(&id.to_string())
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))
}

/// The id the UI gave a message it sent (`_meta.sloppod.messageId`), if it gave one.
/// The message an edit names (`messageId`), which it replaces (#47).
fn edited_message(params: &Value) -> Result<Uuid, RpcError> {
    params["messageId"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| RpcError::of(ErrorKind::Invalid, "messageId must be a message's id"))
}

fn client_message_id(params: &Value) -> Option<Uuid> {
    params["_meta"]["sloppod"]["messageId"]
        .as_str()
        .and_then(|s| s.parse().ok())
}

/// What a permission request or question was answered with, for the log.
fn answer_outcome(result: &Result<Value, RpcError>) -> String {
    match result {
        Ok(answer) => match (
            answer["outcome"]["outcome"].as_str(),
            answer["action"].as_str(),
        ) {
            (Some("selected"), _) => format!("selected {}", answer["outcome"]["optionId"]),
            (Some(outcome), _) | (None, Some(outcome)) => outcome.to_owned(),
            (None, None) => answer.to_string(),
        },
        Err(e) => format!("error {}: {}", e.code, e.message),
    }
}

/// Whether the agent waits on a permission request of its own, which goes with its connection.
fn agent_blocked(state: &LiveState) -> bool {
    state
        .permissions
        .values()
        .any(|p| matches!(p.asker, Asker::Agent { .. }))
}

/// Removes the agent's permission requests, whose agent connection is gone: their ids and tool calls.
fn take_agent_permissions(state: &mut LiveState) -> Vec<(u64, Option<String>)> {
    state
        .permissions
        .extract_if(|_, p| matches!(p.asker, Asker::Agent { .. }))
        .map(|(pid, p)| (pid, tool_call_id(&p.params)))
        .collect()
}

fn tool_call_id(params: &Value) -> Option<String> {
    params["toolCall"]["toolCallId"]
        .as_str()
        .or(params["toolCallId"].as_str())
        .map(str::to_owned)
}

/// Notes a tool call as running, with the MCP server it went to when this says so. A call's first update names it; a
/// later one of the same call often says nothing about it, and keeps what was noted.
fn track_tool(tools: &mut HashMap<String, Option<String>>, tool: &str, update: &Value) {
    let server = mcp_server(update);
    let known = tools.entry(tool.to_owned()).or_default();
    if server.is_some() {
        *known = server;
    }
}

/// The MCP server a tool call went to, when it is one: the call's own `_meta` (claude-agent-acp names it there,
/// since it's the config key as authored, which is the user's text rather than the agent's), the call's `rawInput`
/// (codex-acp), or a title naming one. Nothing for a call that isn't an MCP server's.
fn mcp_server(update: &Value) -> Option<String> {
    if let Some(name) = update["_meta"]["claudeCode"]["mcpServer"]["name"].as_str() {
        return Some(name.to_owned());
    }
    if let Some(name) = update["rawInput"]["server"].as_str()
        && update["rawInput"]["tool"].is_string()
    {
        return Some(name.to_owned());
    }
    // `mcp__<server>__<tool>`: claude-agent-acp's tool name (its title reads "<server>: <tool>"), or an older one's
    // title; `mcp.<server>.<tool>`: Codex's title.
    let title = update["_meta"]["claudeCode"]["toolName"]
        .as_str()
        .filter(|name| name.starts_with("mcp__"))
        .or(update["title"].as_str())
        .unwrap_or_default();
    let (rest, separator) = match title.strip_prefix("mcp__") {
        Some(rest) => (rest, "__"),
        None => (title.strip_prefix("mcp.")?, "."),
    };
    let name = rest.split(separator).next().unwrap_or_default();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Which MCP server asked the user something, as far as that can be told (#481): the tool call the request names, or
/// the one MCP tool call in flight while none is named. Nothing when it can't be — a question shown as one from a
/// tool rather than one credited to the wrong server. `tools` maps the agent's tool calls to their MCP server, if any.
fn eliciting_server(tools: &HashMap<String, Option<String>>, params: &Value) -> Option<String> {
    // A request that names a call is about that call: nothing when it isn't one of the session's any more, rather
    // than another call's server.
    if let Some(call) = tool_call_id(params) {
        return tools.get(&call).cloned().flatten();
    }
    let mut servers = tools.values().flatten();
    let only = servers.next()?;
    servers.next().is_none().then(|| only.clone())
}

/// What an agent restarted for its MCP servers is told when that brought it `new` ones; nothing for a restart that only
/// took some away.
fn tools_arrived(new: &[String]) -> Option<String> {
    let names = match new {
        [] => return None,
        [one] => format!("the {one} MCP server is"),
        [rest @ .., last] => format!("the {} and {last} MCP servers are", rest.join(", ")),
    };
    Some(format!(
        "sloppod: from the grants you were given, {names} now available. Carry on with what you needed them for."
    ))
}

/// How long after a turn ends a report on the agent's commands is sure to cover it.
fn settle_after() -> chrono::TimeDelta {
    chrono::TimeDelta::from_std(COMMANDS_EVERY).unwrap_or_default() + chrono::TimeDelta::seconds(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_new_tools_notice_names_the_servers_that_arrived() {
        let names = |names: &[&str]| -> Vec<String> { names.iter().map(|n| (*n).into()).collect() };
        assert_eq!(tools_arrived(&[]), None);
        assert!(
            tools_arrived(&names(&["victorialogs"]))
                .unwrap()
                .contains("the victorialogs MCP server is now")
        );
        assert!(
            tools_arrived(&names(&["a", "b", "c"]))
                .unwrap()
                .contains("the a, b and c MCP servers are now")
        );
    }

    #[test]
    fn a_tool_call_names_its_mcp_server_where_it_can() {
        // claude-agent-acp, which carries it in `_meta`: the config key as the user authored it.
        assert_eq!(
            mcp_server(&json!({"_meta": {"claudeCode": {"mcpServer": {"name": "docs"}}}}))
                .as_deref(),
            Some("docs")
        );
        // claude-agent-acp since 0.115, which names the tool there instead, under a title "docs: search".
        assert_eq!(
            mcp_server(&json!({"title": "docs: search", "_meta": {"claudeCode": {"toolName": "mcp__docs__search"}}}))
                .as_deref(),
            Some("docs")
        );
        assert_eq!(
            mcp_server(
                &json!({"title": "Read a.rs", "_meta": {"claudeCode": {"toolName": "Read"}}})
            ),
            None
        );
        // codex-acp, whose server calls carry it in their input.
        assert_eq!(
            mcp_server(&json!({"rawInput": {"server": "logs", "tool": "search", "arguments": {}}}))
                .as_deref(),
            Some("logs")
        );
        // And the titles the two adapters give such a call.
        assert_eq!(
            mcp_server(&json!({"title": "mcp__docs__search"})).as_deref(),
            Some("docs")
        );
        assert_eq!(
            mcp_server(&json!({"title": "mcp.logs.search"})).as_deref(),
            Some("logs")
        );
        // A call that isn't a server's: nothing, rather than something read out of it.
        assert_eq!(mcp_server(&json!({"title": "npm test -- reconnect"})), None);
        assert_eq!(
            mcp_server(&json!({"rawInput": {"command": "ls", "server": "not a server call"}})),
            None
        );
    }

    #[test]
    fn a_later_update_of_a_call_keeps_the_server_the_call_named() {
        let mut tools = HashMap::new();
        track_tool(
            &mut tools,
            "call-1",
            &json!({"sessionUpdate": "tool_call", "title": "mcp__docs__search"}),
        );
        assert_eq!(tools["call-1"].as_deref(), Some("docs"));
        // A progress update, which says nothing about where the call went.
        track_tool(
            &mut tools,
            "call-1",
            &json!({"sessionUpdate": "tool_call_update", "status": "in_progress", "content": []}),
        );
        assert_eq!(tools["call-1"].as_deref(), Some("docs"));
    }

    #[test]
    fn an_elicitation_is_credited_to_the_call_it_names_or_the_only_one_running() {
        let tools = HashMap::from([
            ("call-1".to_owned(), Some("docs".to_owned())),
            ("call-2".to_owned(), None),
        ]);
        // The call the request names, when it names one.
        assert_eq!(
            eliciting_server(&tools, &json!({"toolCallId": "call-1"})).as_deref(),
            Some("docs")
        );
        // One that isn't a server's, or isn't running any more: nothing, and not the other call's server either.
        assert_eq!(
            eliciting_server(&tools, &json!({"toolCallId": "call-2"})),
            None
        );
        assert_eq!(
            eliciting_server(&tools, &json!({"toolCallId": "call-9"})),
            None
        );
        // Nothing named: the one server's call in flight, whether or not other calls are running.
        assert_eq!(
            eliciting_server(&tools, &json!({})).as_deref(),
            Some("docs")
        );
        // Two of them: no guessing between servers, and none at all when no call is a server's.
        let two = HashMap::from([
            ("call-1".to_owned(), Some("docs".to_owned())),
            ("call-3".to_owned(), Some("logs".to_owned())),
        ]);
        assert_eq!(eliciting_server(&two, &json!({})), None);
        assert_eq!(
            eliciting_server(&HashMap::from([("call-2".to_owned(), None)]), &json!({})),
            None
        );
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;
    use crate::store::memory::MemoryStore;

    /// A notice reserved after the user's message but not logged yet still keeps that message from being edited (#47):
    /// `notify_when_idle` logs it after letting go of the lock it was held under.
    #[tokio::test]
    async fn a_held_notice_not_logged_yet_keeps_the_message_before_it_from_an_edit() {
        let store = Arc::new(MemoryStore::default());
        let id = Uuid::new_v4();
        store.add_session(crate::db::SessionRow::for_test(id, "dev"));
        let hub = Hub::new(store);
        let message = Uuid::new_v4();
        hub.record_user_message(
            id,
            &json!([{"type": "text", "text": "Ship it"}]),
            false,
            Some(message),
        )
        .await;
        let edit = json!({"sessionId": id, "messageId": message, "prompt": [{"type": "text", "text": "Ship it Monday"}]});
        hub.may_edit(id, &edit).await.unwrap();

        {
            let live = hub.live(id);
            let mut state = live.state.lock().await;
            push_held(
                &mut state,
                &[notice_queued("sloppod: your pull request merged")],
            );
        }
        let refused = hub.may_edit(id, &edit).await.unwrap_err();
        assert_eq!(refused.code, ErrorKind::Conflict.rpc_code());
    }
}

/// Lets go of the hold for a limit being worked out if `agent`'s agent raised it, and says whether it did.
fn take_hold_of(state: &mut LiveState, agent: &Arc<AgentConn>) -> bool {
    let held = holds_for(state, agent);
    if held {
        state.limit_pending = None;
    }
    held
}

/// Whether the hold for a limit being worked out is `agent`'s agent's.
fn holds_for(state: &LiveState, agent: &Arc<AgentConn>) -> bool {
    state
        .limit_pending
        .as_ref()
        .is_some_and(|a| Arc::ptr_eq(a, agent))
}

/// Where an entry starts numbering its permission requests and questions: at random, so a number one entry gave a UI
/// names no request of another's, on another replica or after this one dropped the session (ADR 38). An answer that
/// reaches the session's new owner with its old owner's number then finds nothing, and the UI is sent the request
/// again under the new number. Below 2^52, so it stays a whole number in JavaScript too.
fn first_permission() -> u64 {
    (Uuid::new_v4().as_u128() as u64) >> 12
}
