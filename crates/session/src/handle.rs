//! Calls on a session's live state, wherever the session's owner is (ADR 38, "UIs and REST writes"). Each replica
//! handling one finds the session's owner: itself, and the call runs here; another live replica, and the call is
//! forwarded to it over the peer link; none, and it claims the session and runs the call here.
//!
//! [`Hub::handle`] gives a [`SessionHandle`], local or remote. The hub's own calls that the runtime makes from
//! anywhere (notices, cancelling, answering, questions) route themselves through it, as does the runtime's handling
//! of a UI's requests and of parking and waking, through the [`Call`]s it serves at the owner.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use tokio::sync::{broadcast, mpsc};

use crate::agent::{Redirected, RpcError};
use crate::session::{Hub, Replay, UiEvent};
use sloppod_base::api_error::ErrorKind;
use sloppod_db::notices::{Producer, Receipt};

/// A call on a session's live state, as it crosses to the session's owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub enum Call {
    /// A UI's request about the session over `/acp` that acts on it (a prompt, an edit, a steer, a message taken out
    /// of the queue, the model changed), run by the owner as if the UI had sent it there.
    Acp { method: String, params: Value },
    /// [`Hub::cancel`].
    Cancel { by: String },
    /// [`Hub::answer_permission`]: `result` is the answer, or `error` the UI's error. An answer to an `ask_user`
    /// question names it by its own id (`question`), since each replica numbers the requests it shows itself; `request`
    /// is then ignored.
    Answer {
        request: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Value>,
        by: String,
    },
    /// The hub's notices ([`Hub::notify`] and the like).
    Tell {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        tell: TellKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<WireReceipt>,
    },
    /// [`Hub::notify_or_record`].
    NotifyOrRecord { title: String, text: String },
    /// [`Hub::notify_when_idle`].
    NotifyWhenIdle {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turns_ended: Option<u64>,
        text: String,
    },
    /// [`Hub::restart_turn`].
    RestartTurn { notice: String },
    /// [`Hub::ask`].
    Ask { questions: Value },
    /// [`Hub::withdraw_question`].
    WithdrawQuestion { key: Uuid, reason: String },
    /// Parks the session, as the runtime's `lifecycle::park` (or `park_quiet`) does.
    Park {
        why: String,
        quiet: bool,
        /// Parks it for its owner's archive, as `lifecycle::park_to_archive` does; an older owner parks it without.
        #[serde(default)]
        archive: bool,
    },
    /// Asks the session's supervisor to open a stream (ADR 34) and dial it back to `to`, the replica asking, which
    /// holds the request for it; answered once the supervisor says it couldn't, or once that would have come.
    OpenStream {
        stream: Uuid,
        target: sloppod_protocol::link::StreamTarget,
        to: String,
    },
    /// Wakes the session, as the runtime's `lifecycle::wake` and the like do; `how` says which, and `login` is a
    /// preview's login for a wake from a preview.
    Wake {
        why: String,
        how: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<sloppod_db::previews::Login>,
    },
    /// [`Hub::stop`]: stops the session for good.
    Stop,
    /// Adds a line to the note riding along with the agent's next prompt or steer, as [`Hub::note_highlight_seen`] does.
    Ride { line: String },
    /// Runs a command in the session's pod apart from its agent ([`crate::agent::AgentConn::run`]), as a judgement does
    /// (ADR 26): `Ok` with its output or `Err` with why it failed. Answered [`no_agent`] while the session's agent isn't
    /// linked to its owner.
    Run {
        command: Vec<String>,
        env: Vec<(String, String)>,
        input: String,
        timeout_secs: u64,
        /// Whether it's a judgement in the utility session, which counts as using it; an older sender's always is.
        #[serde(default = "judgement")]
        judgement: bool,
    },
    /// What the session's owner does after its grants changed where that needs the session's agent or its UIs (the
    /// runtime's `lifecycle::follow_grants`): who its commits are by, its kubeconfig, a launch retried, an out-of-date
    /// agent restarted, its UIs told.
    FollowGrants,
    /// Has the session's pod write the sealed files it hasn't yet (ADR 36): `true` if its agent was there to ask.
    DeliverSealed,
    /// [`Hub::move_limit`].
    MoveLimit {
        until: chrono::DateTime<chrono::Utc>,
    },
    /// [`Hub::drop_limit`].
    DropLimit,
    /// [`Hub::wait_for_limit`].
    WaitForLimit {
        until: chrono::DateTime<chrono::Utc>,
    },
}

fn judgement() -> bool {
    true
}

/// How a notice is told ([`Call::Tell`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TellKind {
    Info,
    Act,
    OwnWork,
}

/// A notice's [`Receipt`] on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "producer", rename_all = "snake_case")]
pub enum WireReceipt {
    Wait {
        id: Uuid,
        claim: i64,
    },
    Claimed {
        kind: String,
        claim: i64,
        notice: u64,
    },
}

impl From<&Receipt> for WireReceipt {
    fn from(receipt: &Receipt) -> Self {
        match receipt.producer {
            Producer::Wait { id, claim } => WireReceipt::Wait { id, claim },
            Producer::Claimed {
                kind,
                claim,
                notice,
            } => WireReceipt::Claimed {
                kind: kind.to_owned(),
                claim,
                notice,
            },
        }
    }
}

impl WireReceipt {
    pub fn receipt(&self) -> Receipt {
        match self {
            WireReceipt::Wait { id, claim } => Receipt::wait(*id, *claim),
            WireReceipt::Claimed {
                kind,
                claim,
                notice,
            } => Receipt::claimed(intern(kind), *claim, *notice),
        }
    }
}

/// A claimed row's kind as the `&'static str` a [`Receipt`] holds. Kinds are a handful of names in the code, and only
/// the other replicas, authenticated on the peer link, send them, so each is kept once for good.
fn intern(kind: &str) -> &'static str {
    static KINDS: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let mut kinds = KINDS.lock().expect("kinds lock");
    if let Some(known) = kinds.iter().find(|k| **k == kind) {
        return known;
    }
    let kept: &'static str = Box::leak(kind.to_owned().into_boxed_str());
    kinds.push(kept);
    kept
}

/// Another replica, as the peer link reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub replica: Uuid,
    /// Its pod's IP, as it registered it.
    pub address: String,
}

type Boxed<T> = Pin<Box<dyn Future<Output = Result<T, RpcError>> + Send>>;

/// The runtime's peer link, as the hub reaches the other replicas through it.
pub trait PeerLink: Send + Sync {
    /// Sends a call to the replica that owns the session, and brings back its answer.
    fn call(&self, peer: Peer, session: Uuid, call: Call) -> Boxed<Value>;
    /// Subscribes to the session's updates at the replica that owns it ([`Hub::serve_subscription`]).
    fn subscribe(&self, peer: Peer, session: Uuid) -> Boxed<Subscription>;
}

pub type Peers = Arc<dyn PeerLink>;

/// A UI's subscription to a session's updates at another replica, its owner (ADR 38, "/acp"): what a UI loading it
/// is sent besides the log, and its updates from then on. The updates end when the owner stops sending them (it lost
/// the session, or the link dropped), and the subscription ends at the owner once this is dropped.
pub struct Subscription {
    pub replay: Replay,
    pub events: mpsc::Receiver<Followed>,
    /// Ends the subscription at the owner as it's dropped.
    pub guard: Box<dyn Send + Sync>,
}

/// What comes of a session's updates at its owner ([`Subscription::events`]).
#[derive(Debug)]
pub enum Followed {
    Event(UiEvent),
    /// The updates came faster than they were taken, and some were dropped: the subscription has ended.
    Lagged,
}

/// Where a UI follows a session's updates ([`Hub::follow`]).
pub enum Source {
    /// Here: this replica owns the session, or nobody does.
    Local,
    /// At another replica, its owner.
    Remote {
        replica: Uuid,
        /// [`Subscription::events`].
        events: mpsc::Receiver<Followed>,
        /// [`Subscription::guard`].
        guard: Box<dyn Send + Sync>,
    },
}

/// A UI's start on following a session ([`Hub::follow`]).
pub struct Following {
    /// What it's sent besides the log, from where it follows the session.
    pub replay: Replay,
    pub source: Source,
}

/// Where a call on a session runs.
pub enum SessionHandle {
    /// This replica owns the session.
    Local,
    /// Another replica does: the call goes to it.
    Remote(Remote),
}

/// A session owned by another replica ([`SessionHandle::Remote`]).
pub struct Remote {
    peers: Peers,
    pub peer: Peer,
    pub session: Uuid,
}

impl Remote {
    pub async fn call(&self, call: Call) -> Result<Value, RpcError> {
        self.peers.call(self.peer.clone(), self.session, call).await
    }
}

const MOVED: &str = "the session's owner changed while the call was on its way";

/// What a replica answers a call forwarded to it for a session it doesn't own (any more).
pub fn moved() -> RpcError {
    RpcError::of(ErrorKind::Unavailable, MOVED)
}

impl RpcError {
    /// Whether this is [`moved`]'s answer.
    pub fn is_moved(&self) -> bool {
        self.code == ErrorKind::Unavailable.rpc_code() && self.message == MOVED
    }
}

const NO_AGENT: &str = "the session's agent isn't linked to its owner";

/// What the owner answers [`Call::Run`] while the session's agent isn't linked to it.
pub fn no_agent() -> RpcError {
    RpcError::of(ErrorKind::Unavailable, NO_AGENT)
}

impl RpcError {
    /// Whether this is [`no_agent`]'s answer.
    pub fn is_no_agent(&self) -> bool {
        self.code == ErrorKind::Unavailable.rpc_code() && self.message == NO_AGENT
    }
}

/// What claiming a session while finding its owner comes back with when another replica claimed it first.
pub(crate) const OWNED_ELSEWHERE: &str = "another runtime replica owns the session";

/// How many times a call finds the session's owner again when it moves while the call is on its way.
pub(crate) const TRIES: usize = 3;

/// How long a call that needs a session's agent holds for its link while the session is handed to this replica
/// ([`Hub::await_link`]).
const LINK_WAIT: Duration = Duration::from_secs(10);

tokio::task_local! {
    /// The session whose call the current task runs for another replica that forwarded it here: it runs here, or is
    /// answered [`moved`], rather than being forwarded on.
    static FORWARDED: Uuid;
}

impl Hub {
    /// Says how this hub reaches the other replicas (ADR 38). Without it, every call runs here, as for one replica.
    pub fn set_peers(&self, peers: Peers) {
        *self.peers.lock().expect("hub lock") = Some(peers);
    }

    fn peers(&self) -> Option<Peers> {
        self.peers.lock().expect("hub lock").clone()
    }

    /// Where a call on session `id` runs: here if this replica owns it or nobody does, in which case it claims it
    /// first (loading what it left in the store, [`Hub::claim`]); at its owner if that's another live replica.
    pub async fn handle(self: &Arc<Self>, id: Uuid) -> Result<SessionHandle, RpcError> {
        let (Some(me), Some(peers)) = (self.replica(), self.peers()) else {
            return Ok(SessionHandle::Local);
        };
        let forwarded = FORWARDED.try_with(|s| *s == id).unwrap_or(false);
        for _ in 0..TRIES {
            let held = self.holds(id).await;
            // The lease as the database has it: another replica may have taken the session over from this one, whose
            // entry hears of that only at its next write.
            let owner = self
                .store
                .session_owner(id)
                .await
                .map_err(RpcError::internal)?;
            match owner {
                Some((replica, address)) if replica != me => {
                    if forwarded {
                        return Err(moved());
                    }
                    let Some(address) = address else {
                        return Err(RpcError::of(
                            ErrorKind::Unavailable,
                            "the runtime replica that owns the session didn't say where it is",
                        ));
                    };
                    return Ok(SessionHandle::Remote(Remote {
                        peers,
                        peer: Peer { replica, address },
                        session: id,
                    }));
                }
                _ if held => return Ok(SessionHandle::Local),
                _ => match self.claim_for_call(id).await {
                    Ok(()) => return Ok(SessionHandle::Local),
                    Err(e) if owned_elsewhere(&e) => continue,
                    Err(e) => return Err(RpcError::internal(e)),
                },
            }
        }
        Err(moved())
    }

    /// Runs `call` at session `id`'s owner if that's another replica, finding it again if it moves meanwhile: its
    /// answer, or `None` when the call is for this replica to run, as it now owns the session. `call` is made only if
    /// it's forwarded.
    pub async fn forward(
        self: &Arc<Self>,
        id: Uuid,
        call: impl FnOnce() -> Call,
    ) -> Result<Option<Value>, RpcError> {
        let mut call = Some(call);
        let mut made: Option<Call> = None;
        for _ in 0..TRIES {
            let SessionHandle::Remote(remote) = self.handle(id).await? else {
                return Ok(None);
            };
            let sent = match made.take() {
                Some(c) => c,
                None => (call.take().expect("made once"))(),
            };
            match remote.call(sent.clone()).await {
                Err(e) if e.is_moved() => made = Some(sent),
                answer => return answer.map(Some),
            }
        }
        Err(moved())
    }

    /// [`Hub::forward`] for what needs the session's agent or its UIs and nothing else: it goes to another replica that
    /// owns the session, but claims nothing when nobody does, since a session with no owner has no agent linked
    /// anywhere. `None` when the call is for this replica to run.
    pub async fn at_owner(
        self: &Arc<Self>,
        id: Uuid,
        call: impl Fn() -> Call,
    ) -> Result<Option<Value>, RpcError> {
        let forwarded = FORWARDED.try_with(|s| *s == id).unwrap_or(false);
        for _ in 0..TRIES {
            let Some((peer, peers)) = self.followed_at(id).await? else {
                return Ok(None);
            };
            if forwarded {
                return Err(moved());
            }
            match peers.call(peer, id, call()).await {
                Err(e) if e.is_moved() => continue,
                answer => return answer.map(Some),
            }
        }
        Err(moved())
    }

    /// Runs `command` in session `id`'s pod apart from its agent ([`crate::agent::AgentConn::run`]), through the agent
    /// wherever it's linked: here, or at the replica that owns the session ([`Call::Run`]). `None` when the agent isn't
    /// linked anywhere; `Err` says why it failed.
    pub async fn run_in_pod(
        self: &Arc<Self>,
        id: Uuid,
        command: Vec<String>,
        env: Vec<(String, String)>,
        input: String,
        timeout: Duration,
    ) -> Option<Result<String, String>> {
        let call = || Call::Run {
            command: command.clone(),
            env: env.clone(),
            input: input.clone(),
            timeout_secs: timeout.as_secs(),
            judgement: false,
        };
        for _ in 0..TRIES {
            return Some(match self.at_owner(id, call).await {
                Ok(Some(ran)) => serde_json::from_value(ran).unwrap_or_else(|e| Err(e.to_string())),
                Ok(None) => {
                    self.await_link(id, true).await;
                    let agent = self.agent(id).await?;
                    match agent
                        .try_run(command.clone(), env.clone(), input.clone(), timeout)
                        .await
                    {
                        Ok(ran) => ran,
                        // Refused unsent as this replica hands the session off: it runs at the next owner.
                        Err(Redirected) if self.wait_out_hand_off(id).await => continue,
                        Err(Redirected) => Err(MOVED.to_owned()),
                    }
                }
                Err(e) if e.is_no_agent() => return None,
                Err(e) => Err(e.message),
            });
        }
        Some(Err(MOVED.to_owned()))
    }

    /// Holds a call that needs session `id`'s agent while the session's link is on its way here (ADR 38, "Deploys"),
    /// for up to [`LINK_WAIT`]: the database says this replica owns the session, as another handed it here, but it has
    /// yet to claim it as its supervisor links; and with `adopted`, also while that link takes over the agent it found
    /// running ([`Hub::adopting`]). Returns at once otherwise, as when the session's link is down.
    pub(crate) async fn await_link(&self, id: Uuid, adopted: bool) {
        let (Some(me), Some(_)) = (self.replica(), self.peers()) else {
            return;
        };
        let until = tokio::time::Instant::now() + LINK_WAIT;
        loop {
            let waits = if adopted && self.is_adopting(id) {
                true
            } else if self.holds(id).await {
                false
            } else {
                matches!(self.store.session_owner(id).await, Ok(Some((owner, _))) if owner == me)
            };
            if !waits || tokio::time::Instant::now() >= until {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Where a UI on this replica follows session `id`'s updates (ADR 38, "/acp"): here if this replica owns it or
    /// nobody does, through a subscription to this hub the caller takes first; at its owner if that's another replica,
    /// over the peer link. Following claims nothing.
    pub async fn follow(self: &Arc<Self>, id: Uuid) -> Result<Following, RpcError> {
        for _ in 0..TRIES {
            let Some((peer, peers)) = self.followed_at(id).await? else {
                let replay = self.replay(id).await.map_err(RpcError::internal)?;
                return Ok(Following {
                    replay,
                    source: Source::Local,
                });
            };
            match peers.subscribe(peer.clone(), id).await {
                Ok(Subscription {
                    replay,
                    events,
                    guard,
                }) => {
                    return Ok(Following {
                        replay,
                        source: Source::Remote {
                            replica: peer.replica,
                            events,
                            guard,
                        },
                    });
                }
                Err(e) if e.is_moved() => continue,
                Err(e) => return Err(e),
            }
        }
        Err(moved())
    }

    /// The replica where a UI here would follow session `id` ([`Hub::follow`]): `None` for this one.
    pub async fn follows_at(self: &Arc<Self>, id: Uuid) -> Result<Option<Uuid>, RpcError> {
        Ok(self.followed_at(id).await?.map(|(peer, _)| peer.replica))
    }

    async fn followed_at(self: &Arc<Self>, id: Uuid) -> Result<Option<(Peer, Peers)>, RpcError> {
        let (Some(me), Some(peers)) = (self.replica(), self.peers()) else {
            return Ok(None);
        };
        // The lease as the database has it, not as this replica's entry remembers it: another replica may have taken the
        // session over from this one, which hears of it only at its next write.
        let owner = self
            .store
            .session_owner(id)
            .await
            .map_err(RpcError::internal)?;
        match owner {
            Some((replica, Some(address))) if replica != me => {
                Ok(Some((Peer { replica, address }, peers)))
            }
            Some((replica, None)) if replica != me => Err(RpcError::of(
                ErrorKind::Unavailable,
                "the runtime replica that owns the session didn't say where it is",
            )),
            _ => Ok(None),
        }
    }

    /// Subscribes another replica's UI to session `id`'s updates here ([`Hub::follow`]), with what it's sent besides
    /// the log, if this replica owns the session; otherwise it's answered [`moved`], and the other finds the owner
    /// again.
    pub async fn serve_subscription(
        self: &Arc<Self>,
        id: Uuid,
    ) -> Result<(Replay, broadcast::Receiver<UiEvent>), RpcError> {
        // Subscribed before the check, so an owner that loses the session after it ends the subscription.
        let events = self.subscribe(id);
        let owner = self
            .store
            .session_owner(id)
            .await
            .map_err(RpcError::internal)?;
        if !self.holds(id).await || owner.map(|(replica, _)| replica) != self.replica() {
            return Err(moved());
        }
        let replay = self.replay(id).await.map_err(RpcError::internal)?;
        Ok((replay, events))
    }

    /// Runs `run`, the call another replica forwarded here for session `id`, if this replica owns the session or can
    /// claim it; otherwise it's answered [`moved`], and the sender finds the owner again. Calls on `id` that `run`
    /// makes run here.
    pub async fn forwarded<F, Fut>(self: &Arc<Self>, id: Uuid, run: F) -> Result<Value, RpcError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, RpcError>>,
    {
        FORWARDED
            .scope(id, async {
                match self.handle(id).await? {
                    SessionHandle::Local => run().await,
                    SessionHandle::Remote(_) => Err(moved()),
                }
            })
            .await
    }

    /// Answers [`moved`] unless this replica holds session `id`, for a call forwarded here that only needs the session's
    /// agent or its UIs ([`Hub::at_owner`]): one that finds the session's owner gone in the meantime mustn't claim it,
    /// and the sender finds that nobody owns it.
    pub async fn held_for_call(&self, id: Uuid) -> Result<(), RpcError> {
        if self.holds(id).await {
            Ok(())
        } else {
            Err(moved())
        }
    }

    /// Runs one of the hub's own calls forwarded here for session `id` ([`Hub::forwarded`]); the runtime serves the
    /// others ([`Call::Acp`], [`Call::Park`], [`Call::Wake`], [`Call::OpenStream`], [`Call::FollowGrants`] and
    /// [`Call::DeliverSealed`]) itself.
    pub async fn serve(self: &Arc<Self>, id: Uuid, call: Call) -> Result<Value, RpcError> {
        match &call {
            Call::Cancel { .. } => self.await_link(id, false).await,
            Call::Run { judgement, .. } => {
                self.await_link(id, true).await;
                if !judgement {
                    self.held_for_call(id).await?;
                }
            }
            _ => {}
        }
        self.forwarded(id, || async move {
            Ok(match call {
                // One this replica's redirected link refuses waits for the lease to move, and the sender sends it on.
                Call::Cancel { by } => match self.cancel_here(id, &by).await {
                    Ok(()) => Value::Null,
                    Err(Redirected) => {
                        self.wait_out_hand_off(id).await;
                        return Err(moved());
                    }
                },
                Call::Answer {
                    request,
                    question,
                    result,
                    error,
                    by,
                } => {
                    let request = match question {
                        Some(key) => match self.question_request(id, key).await {
                            Some(request) => request,
                            // Answered or withdrawn already.
                            None => return Ok(Value::Null),
                        },
                        None => request,
                    };
                    let result = match error {
                        Some(error) => Err(RpcError::from_value(&error)),
                        None => Ok(result.unwrap_or(Value::Null)),
                    };
                    self.answer_permission(id, request, result, &by).await;
                    Value::Null
                }
                Call::Tell {
                    text,
                    summary,
                    tell,
                    receipt,
                } => {
                    let receipt = receipt.as_ref().map(WireReceipt::receipt);
                    Value::Bool(
                        self.tell_kind(id, text, summary, tell, receipt.as_ref())
                            .await,
                    )
                }
                Call::NotifyOrRecord { title, text } => {
                    Value::Bool(self.notify_or_record(id, &title, text).await)
                }
                Call::NotifyWhenIdle { turns_ended, text } => {
                    Value::Bool(self.notify_when_idle(id, turns_ended, text).await)
                }
                Call::RestartTurn { notice } => {
                    self.restart_turn(id, notice)
                        .await
                        .map_err(|why| RpcError::of(ErrorKind::Conflict, why))?;
                    Value::Null
                }
                Call::Ask { questions } => {
                    let key = self.ask(id, questions).await.map_err(question_failed)?;
                    Value::String(key.to_string())
                }
                Call::WithdrawQuestion { key, reason } => {
                    self.withdraw_question(id, key, &reason)
                        .await
                        .map_err(question_failed)?;
                    Value::Null
                }
                Call::MoveLimit { until } => {
                    self.move_limit(id, until).await;
                    Value::Null
                }
                Call::DropLimit => {
                    self.drop_limit(id).await;
                    Value::Null
                }
                Call::WaitForLimit { until } => {
                    self.wait_for_limit(id, until).await;
                    Value::Null
                }
                Call::Stop => {
                    self.stop_here(id).await.map_err(RpcError::internal)?;
                    Value::Null
                }
                Call::Ride { line } => {
                    self.ride_here(id, &line).await;
                    Value::Null
                }
                Call::Run {
                    command,
                    env,
                    input,
                    timeout_secs,
                    judgement: _,
                } => {
                    let agent = self.agent(id).await.ok_or_else(no_agent)?;
                    let ran = agent
                        .try_run(command, env, input, Duration::from_secs(timeout_secs))
                        .await;
                    match ran {
                        Ok(Ok(output)) => serde_json::json!({ "Ok": output }),
                        Ok(Err(why)) => serde_json::json!({ "Err": why }),
                        // Refused unsent: it's run at the next owner, which the sender finds once the lease has moved.
                        // One sent and then cut off isn't, as it may have run.
                        Err(Redirected) => {
                            self.wait_out_hand_off(id).await;
                            return Err(moved());
                        }
                    }
                }
                Call::Acp { .. }
                | Call::Park { .. }
                | Call::Wake { .. }
                | Call::OpenStream { .. }
                | Call::FollowGrants
                | Call::DeliverSealed => {
                    return Err(RpcError::of(
                        ErrorKind::Invalid,
                        "the hub doesn't serve this call by itself",
                    ));
                }
            })
        })
        .await
    }
}

/// A question's refusal as it crosses the peer link: its words are what the agent is told.
fn question_failed(message: String) -> RpcError {
    RpcError::of(ErrorKind::Invalid, message)
}

/// The words of a question's refusal that came back over the peer link.
pub(crate) fn question_refusal(e: RpcError) -> String {
    e.message
}

fn owned_elsewhere(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Protocol(m) if m == OWNED_ELSEWHERE)
}
