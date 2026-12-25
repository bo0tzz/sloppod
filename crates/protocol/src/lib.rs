//! Wire types for the runtime API (`docs/api.md`) and the supervisor link (ADR 17).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub mod peer;
pub mod tool_store;

pub mod api {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct NewSession {
        pub prompt: String,
        /// Derived from the prompt when absent; `null` for none, e.g. when the user cleared a suggested one (#232).
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present"
        )]
        pub repo: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String>,
        /// The agent to run, e.g. `claude-code` (the default) or `codex`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        /// The capabilities it starts with, from the defaults (#232); all of them when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub capabilities: Option<Vec<String>>,
        /// The model to run, instead of the user's default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        /// The starting set as grants (ADR 2): built-ins, repositories (each with the token it acts with, if not the
        /// GitHub App) and the user's own capabilities. Instead of `repo` and `capabilities`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub grants: Option<Vec<StartingGrant>>,
        /// A work item the session is started for (ADR 30): it's linked to the item from the start, which claims it,
        /// and holds a `work` grant of its graph. Needs `grants`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub work_item: Option<Uuid>,
        /// Images sent with the first message; with any, `prompt` may be empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub images: Vec<PromptImage>,
        /// Files uploaded for the first message (`POST /api/v1/uploads`), by id; with any, `prompt` may be empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub uploads: Vec<Uuid>,
        /// Tags it's given as it's created, by name, made where the owner has none by that name (ADR 31).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub tags: Vec<String>,
    }

    /// A file uploaded to a session, kept by the runtime until the session's supervisor has written it to `path` in
    /// the pod. A prompt links to it with a `resource_link` block naming its id.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    pub struct Upload {
        pub id: Uuid,
        /// The name it was uploaded with, for showing.
        pub name: String,
        /// Where it's written in the pod: the uploads directory, under a name made safe there.
        pub path: String,
        pub mime_type: String,
        pub size: u64,
    }

    /// An image in a prompt, as an ACP `image` block carries it: base64 `data`, and the link it came from as `uri`.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    pub struct PromptImage {
        pub mime_type: String,
        pub data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub uri: Option<String>,
    }

    /// One grant of a starting set: a capability, its params (`{repo}` for a repository), and the credential it acts
    /// with, by id, where it takes one (ADR 29).
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct StartingGrant {
        pub capability: String,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        pub params: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub credential: Option<String>,
    }

    /// A session preset: an owner's saved way to start a session. Starting from one fills the new-session page, and
    /// the owner's click on Start grants what it holds.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct Preset {
        pub id: Uuid,
        pub name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        pub grants: Vec<StartingGrant>,
        pub tags: Vec<String>,
        /// The first message, where `{text}` stands for what a deep link fills in.
        pub template: String,
        pub created_at: String,
        pub updated_at: String,
    }

    /// A preset as the owner sends it, to add or to replace one whole.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct PresetChange {
        pub name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        #[serde(default)]
        pub grants: Vec<StartingGrant>,
        #[serde(default)]
        pub tags: Vec<String>,
        #[serde(default)]
        pub template: String,
    }

    /// Tells a field that's `null` (`Some(None)`) from one that's absent (`None`, with `#[serde(default)]`).
    fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: Deserialize<'de>,
    {
        T::deserialize(deserializer).map(Some)
    }

    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    pub enum Phase {
        Starting,
        Idle,
        Working,
        Waiting,
        Disconnected,
        /// No pod; the session keeps everything else and wakes on request (ADR 5).
        Parked,
        Stopped,
    }

    impl Phase {
        pub fn as_str(self) -> &'static str {
            match self {
                Phase::Starting => "starting",
                Phase::Idle => "idle",
                Phase::Working => "working",
                Phase::Waiting => "waiting",
                Phase::Disconnected => "disconnected",
                Phase::Parked => "parked",
                Phase::Stopped => "stopped",
            }
        }

        pub const ALL: &[Phase] = &[
            Phase::Starting,
            Phase::Idle,
            Phase::Working,
            Phase::Waiting,
            Phase::Disconnected,
            Phase::Parked,
            Phase::Stopped,
        ];
    }

    /// A phase this release doesn't know, e.g. one a newer release wrote before a rollback, is an error: read as another
    /// phase, it would have the runtime act on the session (start its pod for `starting`).
    impl std::str::FromStr for Phase {
        type Err = String;

        fn from_str(s: &str) -> Result<Self, String> {
            Phase::ALL
                .iter()
                .copied()
                .find(|phase| phase.as_str() == s)
                .ok_or_else(|| format!("unknown phase {s}"))
        }
    }

    impl TryFrom<String> for Phase {
        type Error = String;

        fn try_from(s: String) -> Result<Self, String> {
            s.parse()
        }
    }

    impl std::fmt::Display for Phase {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.as_str())
        }
    }

    /// An enum stored and sent as its snake_case name.
    macro_rules! named {
        ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
            $(#[$meta])*
            #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
            #[serde(rename_all = "snake_case")]
            pub enum $name {
                $($(#[$vmeta])* $variant),+
            }

            impl $name {
                pub const ALL: &[$name] = &[$($name::$variant),+];

                pub fn as_str(self) -> &'static str {
                    match self {
                        $($name::$variant => $text),+
                    }
                }
            }

            impl std::str::FromStr for $name {
                type Err = String;

                fn from_str(s: &str) -> Result<Self, String> {
                    match s {
                        $($text => Ok($name::$variant),)+
                        _ => Err(format!("unknown {} {s}", stringify!($name))),
                    }
                }
            }

            impl TryFrom<String> for $name {
                type Error = String;

                fn try_from(s: String) -> Result<Self, String> {
                    s.parse()
                }
            }

            impl std::fmt::Display for $name {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str(self.as_str())
                }
            }
        };
    }

    named! {
        /// What a session is for.
        SessionKind {
            Work = "work",
            /// It reviews another session's proposal (ADR 24).
            Review = "review",
            /// An owner's own, for the runtime's judgements (ADR 26); its agent isn't prompted.
            Utility = "utility",
        }
    }

    named! {
        /// Whether a session's proposals are reviewed by another model before a human sees them (ADR 24).
        ReviewPolicy {
            Off = "off",
            Required = "required",
        }
    }

    named! {
        /// Where a proposal is in its life (ADR 3, ADR 24).
        ProposalStatus {
            InReview = "in_review",
            ChangesRequested = "changes_requested",
            Pending = "pending",
            Approved = "approved",
            Rejected = "rejected",
            Executed = "executed",
            Failed = "failed",
            Withdrawn = "withdrawn",
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Session {
        pub id: Uuid,
        pub title: String,
        /// From the session's writable repository grant, if any.
        pub repo: Option<String>,
        pub branch: Option<String>,
        pub grants: Vec<Grant>,
        pub phase: Phase,
        pub agent: String,
        /// The model the agent runs on, if one was chosen rather than the agent's default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        /// A model the user picked that needs the agent started again (an endpoint's, or Claude's from one): the session
        /// moves onto it before its next message is sent (#461).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pending_model: Option<String>,
        pub kind: SessionKind,
        pub review: ReviewPolicy,
        pub created_at: String,
        pub updated_at: String,
        /// When something last happened in the session; the session list is ordered by it.
        pub active_at: String,
        /// When it was deleted; it can be restored until it's purged a week later.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub deleted_at: Option<String>,
        /// What the pod is doing while the agent starts, e.g. cloning the repository.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_status: Option<String>,
        /// Why the agent last failed to start or exited; it's started again meanwhile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_error: Option<String>,
        /// Why the repository's tools weren't installed as the session's pod last started (ADR 12). Unlike
        /// `agent_status` it stays once the agent is ready, until a start installs them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tools_problem: Option<String>,
        /// The session that spawned this one, for a sub-session (ADR 27).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub parent_id: Option<Uuid>,
        /// When the session, waiting for its usage limit to reset, carries on by itself (#251).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub limited_until: Option<String>,
        /// How many of the agent's commands are running, foreground or background, as its supervisor last said;
        /// `null` when it hasn't (#413).
        #[serde(default)]
        pub commands: Option<usize>,
        /// Those commands' command lines, when the supervisor sends them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub command_lines: Vec<String>,
        /// Why the cluster can't place the session's pod, while it can't (#454): `waiting for room (insufficient memory)`
        /// when it's short of resources, otherwise the scheduler's own message, e.g. about a volume. Absent while the pod
        /// is merely being placed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub unschedulable: Option<String>,
        /// How much of the session's workspace volume is used, as its supervisor last said; kept while it's parked (#455).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub disk: Option<Disk>,
        /// How full the session's context is, in tokens, as its agent last said; kept while it's parked (#508).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub context: Option<Context>,
        /// Whether the user keeps the volume of a stopped session, which is otherwise removed a week after it stopped.
        #[serde(default)]
        pub volume_kept: bool,
        /// Whether the session is from before its repositories were tracked and its history is closed to other sessions
        /// until the owner verifies it (`POST /sessions/{id}/history/verify`, #506).
        #[serde(default)]
        pub history_unverified: bool,
        /// When it settled, while it's parked for that (#509): a work session parks by itself once every pull request
        /// it opened has merged or closed, or it declared itself done, and it has gone quiet. Any change of phase,
        /// waking it included, clears it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub settled_at: Option<String>,
        /// Whether the user pinned it (ADR 25): it's never archived by itself, and UIs list it first.
        #[serde(default)]
        pub pinned: bool,
        /// Its checkouts that have work not pushed (ADR 25): changes not committed, or commits on no remote, as its
        /// supervisor last said; empty when they have none, absent when it hasn't said. Such a session isn't archived.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub unpushed_work: Option<Vec<super::link::Checkout>>,
        /// When it was archived (ADR 25), while it is: parked with its pod, volume and keys gone, read-only in UIs.
        /// Waking it (`POST /sessions/{id}/wake`, or a message) resumes it on a fresh volume and clears this.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub archived_at: Option<String>,
        /// The owner asked for it to be archived, which happens once its pod is gone.
        #[serde(default)]
        pub archiving: bool,
        /// While its agent's declaration that it's done stands (`finish_session`): it settles once quiet, as when its pull
        /// requests have landed. Anything that reaches the agent after, or waking it, clears it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub finished: Option<Finished>,
        /// Its tags, labels to find it by (ADR 31), in the order they were added.
        #[serde(default)]
        pub tags: Vec<SessionTag>,
        /// What waits on the user in the session, so a list of sessions can say which need them (#368).
        #[serde(default)]
        pub waiting: Waiting,
        /// The seq of the last event the user (the owner) has read up to in this session, as their UIs reported it
        /// (`PUT /sessions/{id}/read`); absent until one has (#48).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub read_seq: Option<i64>,
        /// The seq of the session's last agent message, tool calls and notices aside: while it's past `read_seq`, or
        /// there's no `read_seq`, the user hasn't read its reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reply_seq: Option<i64>,
        /// What the agent did last: its latest tool call's title, or the start of its latest message. Kept live, and
        /// stored by the replica that holds the session (ADR 38), so a list of sessions can say what each is doing
        /// without loading it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub doing: Option<Doing>,
        /// How many messages wait behind the running turn.
        #[serde(default)]
        pub queued: usize,
        /// When its agent was last heard from (an update, or its commands running by its supervisor's count), or its
        /// turn last started or carried on after a question, if later; kept live like `doing`, to within 30 s. A UI
        /// tells a running turn with no word from the agent for minutes by it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub heard_at: Option<String>,
        /// The work item the session is for (ADR 30): one its open session link completes, still open or active.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub work_item: Option<WorkItemRef>,
        /// What its agent says it's working on (`set_status`, ADR 35), and when it said so. Cleared when it settles,
        /// declares itself done or is archived.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub status: Option<Status>,
        /// How far along its agent's latest plan is (ADR 35); kept while it's parked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plan: Option<PlanProgress>,
        /// How many waits its agent has open (`wait_for`, #72); `GET /sessions/{id}/waits` lists them.
        #[serde(default)]
        pub waits: usize,
        /// How many times one of its waits fired and asked it to act, to see whether waits loop.
        #[serde(default)]
        pub condition_wakes: u32,
    }

    /// A wait a session's agent set (`wait_for`, #72, ADR 5): its conditions are alternatives, and the first to fire
    /// ends it. Every wait has a timer.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct Wait {
        pub id: Uuid,
        /// What the agent waits for, as it told the user.
        pub reason: String,
        /// When its timer runs out.
        pub until: String,
        /// The GitHub webhook events that also end it.
        #[serde(default)]
        pub events: Vec<WaitEvent>,
        pub created_at: String,
        /// When it ended, for one that has.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ended_at: Option<String>,
        /// How it ended: `time`, `event`, `check` (a run said to wake), `check_failed` (three runs failed in a row),
        /// `deployed`, `pull` (its pull request's checks came out), `stopped` (by the agent), `ended` (by the user) or
        /// `archived`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ended: Option<String>,
        /// The check that also ends it, for one that has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub check: Option<WaitCheck>,
        /// The commit whose deploy also ends it: once the runtime's build has it in its history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub deployed: Option<String>,
        /// The pull request whose checks also end it, for one that has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pull: Option<WaitPull>,
    }

    /// A pull request whose checks end a wait: once every check and status on its head commit has finished (`checks`:
    /// `done`), or already at the first that fails (`failed`). A push that moves its head follows the new head.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct WaitPull {
        pub repo: String,
        pub number: u64,
        /// `done` or `failed`.
        pub checks: String,
        /// The head commit it follows, as last read.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub head: Option<String>,
        /// The head commit it had when the wait was set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub set_on: Option<String>,
        /// When every check on `head` was first seen to have passed: it fires once they still have a little later, in
        /// case more checks were still to be created.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub passed_at: Option<String>,
        /// A digest of the checks that had passed then, each run or status: other checks passing, or one run again,
        /// starts that over.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub passed_checks: Option<String>,
    }

    /// A wait's check: a wasm module of the session's that the runtime runs every `every_secs` seconds, given
    /// `config`, until a run says to wake the session.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct WaitCheck {
        pub every_secs: u32,
        #[serde(default)]
        pub config: Value,
        /// When it runs next, for an open wait.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub next_at: Option<String>,
        /// How many runs in a row have failed; three end the wait.
        #[serde(default)]
        pub failures: u32,
        /// The latest runs, the latest first.
        #[serde(default)]
        pub runs: Vec<WaitCheckRun>,
    }

    /// A run of a wait's check: what it said, or why it failed.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct WaitCheckRun {
        pub at: String,
        #[serde(default)]
        pub wake: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }

    /// A webhook event a wait listens for: `event` on `repo`, where the CEL expression `filter`, if any, holds of
    /// the delivery's `payload`.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct WaitEvent {
        pub event: String,
        pub repo: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub filter: Option<String>,
    }

    /// What a session's agent says it's working on (`set_status`, ADR 35).
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Status {
        pub text: String,
        /// When it was set.
        pub at: String,
    }

    /// How far along an agent's plan is (ADR 35): its entries done, of how many, and the one in progress.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct PlanProgress {
        pub done: usize,
        pub total: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub current: Option<String>,
    }

    /// What a session's agent did last (`Session::doing`).
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Doing {
        pub kind: DoingKind,
        /// The tool call's title, or the start of the message.
        pub text: String,
        /// When it last changed.
        pub at: String,
    }

    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    pub enum DoingKind {
        Tool,
        Message,
    }

    /// A work item, as a session names the one it's for.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct WorkItemRef {
        pub id: Uuid,
        pub title: String,
        /// How many of its parts are done, of how many, dropped ones aside; absent when it has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub parts: Option<Parts>,
    }

    /// How many of a work item's parts are done, of how many.
    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Parts {
        pub done: usize,
        pub total: usize,
    }

    /// What the cluster holds for sloppod's sessions, as Settings → Storage shows it (`GET /storage`).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Storage {
        pub volumes: Vec<StoredVolume>,
    }

    /// A session's workspace volume in the cluster.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct StoredVolume {
        /// Its name in the cluster, e.g. `workdir-sloppod-<session id>`.
        pub name: String,
        /// Its size in bytes, as the cluster has it.
        pub capacity: Option<u64>,
        /// The session it's for, of any kind, deleted ones included; absent when the database doesn't know it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session: Option<Session>,
    }

    /// A tag on a session (ADR 31).
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct SessionTag {
        pub id: Uuid,
        pub name: String,
    }

    /// A session's workspace volume: bytes used and its size, and when its supervisor said so.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Disk {
        pub used: u64,
        pub size: u64,
        pub seen_at: String,
    }

    /// A session's declaration that it's done (`finish_session`): when, and what its agent said it did.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Finished {
        pub at: String,
        pub summary: String,
    }

    /// A session's context: tokens used, and how many it holds.
    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Context {
        pub used: u64,
        pub size: u64,
    }

    /// What a session has open for the user to answer.
    #[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Waiting {
        /// Proposals awaiting a decision.
        pub proposals: usize,
        /// Questions from the agent, `ask_user`'s included.
        pub questions: usize,
        /// The agent's permission requests.
        pub permissions: usize,
        /// What the agent highlighted for the user and they haven't marked seen (#439).
        #[serde(default)]
        pub highlights: usize,
        /// Secrets the agent asked for that the user hasn't sealed or declined (ADR 36).
        #[serde(default)]
        pub secrets: usize,
    }

    /// An issue or pull request the session has acted on (#205): what its carried-out proposals did to it.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct WorkDone {
        /// `owner/repo`, lower case.
        pub repo: String,
        pub number: u64,
        /// `pull_request` or `issue`.
        pub kind: String,
        /// What the proposals call it, when one did; an update that doesn't retitle it doesn't.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String>,
        pub url: String,
        /// What was done, in the order it was: `opened`, `filed`, `commented`, `closed`...
        pub did: Vec<String>,
        /// When the last of it was carried out.
        pub at: String,
        /// Where a pull request stands now, if the runtime watches it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub state: Option<WorkState>,
    }

    /// What the runtime last saw of a pull request (`pull_watches`).
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct WorkState {
        /// `open`, `merged` or `closed`.
        pub state: String,
        /// `success`, `failure` or `error`, once the checks have settled.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub checks: Option<String>,
        /// The checks that failed, when they did.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub failing: Vec<String>,
    }

    /// A secret the agent asked for with `request_secret` (ADR 36): what the form shows, and what came of it. It holds
    /// no secret: the template and fields are the agent's own text, the keys are public.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct SecretRequest {
        pub id: Uuid,
        pub session_id: Uuid,
        /// The sealer's name, e.g. `sops`; the UI seals with the browser module registered under it.
        pub sealer: String,
        pub repo: String,
        /// Where the sealed file goes, relative to the repository's root.
        pub path: String,
        pub format: String,
        /// The file the values go into, with a placeholder `{{secret:NAME}}` as the whole of each secret value.
        pub template: String,
        pub fields: Vec<sloppod_contracts::sealer::SecretField>,
        /// What the sealer seals to, where that came from, and its settings for the browser's module.
        pub keys: sloppod_contracts::sealer::SealingKeys,
        /// `open`, `sealed`, `declined` or `withdrawn`.
        pub state: String,
        /// Why the user declined it, or the agent took it back.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reason: Option<String>,
        pub created_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub closed_at: Option<String>,
        /// When the session's pod wrote the sealed file into its checkout.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub delivered_at: Option<String>,
        /// Why the pod couldn't write it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub delivery_error: Option<String>,
    }

    /// A file the agent showed the user with `show_user` (ADR 34): `GET /api/v1/sessions/{id}/shown/{shown}` serves it,
    /// live while the session runs and from its copy otherwise.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct ShownFile {
        pub id: Uuid,
        pub session_id: Uuid,
        /// Relative to the workspace root, e.g. `repo/out/chart.png`.
        pub path: String,
        /// The file's name, the path's last segment.
        pub name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String>,
        /// In bytes, as last read.
        pub size: u64,
        /// By its magic bytes for PNG, JPEG, GIF and WebP (which render inline), by its extension otherwise.
        pub content_type: String,
        /// When it was last read from the session's pod: what a copy served while the pod is down is as of.
        pub read_at: String,
        /// Whether a copy is kept to serve while the pod is down: not for a file over 25 MB, nor once retracted.
        pub kept: bool,
        /// Whether the files host shows it (an image, SVG, HTML, PDF or text) rather than sending it as an attachment:
        /// only those open in the pane.
        #[serde(default)]
        pub pane: bool,
        pub created_at: String,
        /// When the agent took it back: its routes answer 410, and the card stays with the reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retracted_at: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retraction_reason: Option<String>,
        /// Whether the last open found the file gone from its running pod and served its copy, as of `read_at`;
        /// the next read that finds it clears it.
        #[serde(default)]
        pub gone: bool,
        /// Its live public link, when the owner published it (ADR 34, 2026-12-21).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub publication: Option<Box<Publication>>,
    }

    /// A shown file published at a public link (ADR 34, 2026-12-21): anyone with `url` reads the snapshot it serves,
    /// without signing in, until it's revoked or expires.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Publication {
        pub id: Uuid,
        pub session_id: Uuid,
        pub shown_id: Uuid,
        /// The file's name, the link's last segment.
        pub name: String,
        /// The public link: absolute when the runtime knows where `/public/` is routed (`SLOPPOD_PUBLISH_URL`, else
        /// `SLOPPOD_PUBLIC_URL`), else a path on the UI's own origin. Empty once revoked.
        pub url: String,
        pub content_type: String,
        /// The snapshot's size, in bytes.
        pub size: u64,
        pub created_at: String,
        /// When its snapshot was last replaced, by publishing the file again.
        pub updated_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub expires_at: Option<String>,
        /// When the link was last served, to the minute.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub last_served_at: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub revoked_at: Option<String>,
        /// A site (ADR 34, 2026-12-22): the file is its entry page, published with the other files under its directory.
        #[serde(default)]
        pub site: bool,
        /// How many files it serves, the entry page among them.
        #[serde(default = "one")]
        pub files: u32,
        /// How many more times the link answers with the file before it's revoked; none: no limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub views_left: Option<u32>,
        /// The app it was published to open in, by the handler's name: not the file's link, but one of its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub handler: Option<String>,
    }

    fn one() -> u32 {
        1
    }

    /// An app a shown file opens in from its card (ADR 34, 2026-12-23): one of the runtime's, or one its owner added.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct OpenHandler {
        /// A built-in one's name in lowercase (`orcaslicer`), else the id of the owner's.
        pub id: String,
        pub name: String,
        /// File extensions, lowercase without the dot, or media types (`model/3mf`, `image/*`).
        pub accepts: Vec<String>,
        /// A URL with `{url}` where the file's link goes, URL-encoded.
        pub template: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub hint: Option<String>,
        /// How many requests its link answers.
        pub views: u32,
        #[serde(default)]
        pub builtin: bool,
    }

    /// A port the agent showed the user with `show_user {port}` (ADR 34): the UI opens it on the preview domain, with a
    /// token from `POST /api/v1/sessions/{id}/previews`.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct ShownPort {
        pub id: Uuid,
        pub session_id: Uuid,
        pub port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String>,
        pub created_at: String,
        /// When the agent took it back: it leaves the header's list, and the UI mints no more tokens for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retracted_at: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retraction_reason: Option<String>,
    }

    /// One of the things `GET /api/v1/sessions/{id}/shown` lists: a file (it has a `path`) or a port (a `port`).
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(untagged)]
    pub enum Shown {
        File(ShownFile),
        Port(ShownPort),
    }

    /// Something the agent asked the user to see with its `highlight` tool: open until they mark it seen.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Highlight {
        pub id: Uuid,
        pub session_id: Uuid,
        /// What the agent wants the user to see, in Markdown.
        pub text: String,
        pub created_at: String,
        /// When the user marked it seen; absent while it's open.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub seen_at: Option<String>,
        /// Until when the user put it off (#467): while that's in the future it stops counting as waiting on them, and
        /// the runtime brings it back (clears this) when the time passes. Absent when it isn't snoozed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub snoozed_until: Option<String>,
        /// When the agent took it back (it no longer applies, or changed): no longer open, and kept in the chat with
        /// the reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retracted_at: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retraction_reason: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Grant {
        pub capability: String,
        #[serde(default)]
        pub params: Value,
        /// What the grant lets the session do; set by the runtime, ignored on input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub description: Option<String>,
        /// The grant's id, for changing or revoking it; set by the runtime.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub id: Option<Uuid>,
        /// When it was granted (RFC 3339); set by the runtime.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub created_at: Option<String>,
        /// When it runs out (RFC 3339), if it does.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub expires_at: Option<String>,
        /// For a grant that runs out once idle (`web:read`): each use moves `expires_at` to this many seconds after
        /// it. Set by the runtime; setting an expiry by hand clears it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub idle_for: Option<i64>,
    }

    #[derive(Clone, Serialize, Deserialize)]
    pub struct NewCredential {
        pub kind: String,
        pub name: String,
        #[serde(default)]
        pub config: serde_json::Map<String, Value>,
        pub secret: String,
    }

    /// Leaves the secret out, so logging one can't leak it.
    impl std::fmt::Debug for NewCredential {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("NewCredential")
                .field("kind", &self.kind)
                .field("name", &self.name)
                .field("config", &self.config)
                .finish_non_exhaustive()
        }
    }

    /// A credential as the API shows it; the secret is write-only.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Credential {
        pub id: Uuid,
        pub kind: String,
        pub name: String,
        pub config: Value,
        pub default: bool,
        pub created_at: String,
        /// When and why its provider last refused it, if it has since it last worked: it needs signing in again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub rejected: Option<Rejected>,
    }

    /// That a credential's provider refused it: when it was first refused since it last worked, and what was said.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Rejected {
        pub at: String,
        pub reason: String,
    }

    /// An MCP server a definition source offers every user (ADR 2, #405), to add as one of their own definitions.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct OfferedServer {
        /// How its source names it: what adding it takes, and what a definition made from it follows.
        pub reference: String,
        pub name: String,
        /// The name it's added under when granted straight from the offer, and suggested when added: its name as a
        /// definition's. None when that's a name sloppod keeps for itself, or leaves nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub grant_as: Option<String>,
        /// The kind of object it comes from in its source's terms (e.g. `MCPServer`), and which (`namespace/name`).
        pub kind: String,
        pub object: String,
        /// Where it's reached now; empty while it has no address yet.
        pub url: String,
        pub available: bool,
        /// Headers it takes from Secrets the runtime doesn't read: adding it takes a `token` credential naming one.
        #[serde(default)]
        pub headers: Vec<String>,
    }

    /// Adds an offered server as the caller's own definition.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct AddOfferedServer {
        pub reference: String,
        pub name: String,
        pub description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub credential_id: Option<Uuid>,
    }

    /// Where a definition added from a source came from, and follows.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct DefinitionSource {
        pub reference: String,
        pub kind: String,
        pub object: String,
    }

    /// Changes to a definition: what's absent stays. A sourced definition's URL isn't the owner's to change.
    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct DefinitionUpdate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub mcp_url: Option<String>,
        /// `null` takes its credential off.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present"
        )]
        pub credential_id: Option<Option<Uuid>>,
    }

    /// What's left of an inference credential's usage limits, as last reported (#140).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Quota {
        pub credential_id: Uuid,
        pub kind: String,
        pub name: String,
        /// The provider refuses its requests now, until `resets_at`.
        pub limited: bool,
        pub resets_at: Option<String>,
        pub windows: Vec<QuotaWindow>,
        pub observed_at: String,
        /// The resets of its limits it holds to use when it chooses; `None` when it holds none, as far as is known.
        #[serde(default)]
        pub banked_resets: Option<BankedResets>,
    }

    /// Resets of an account's limits that it holds, to use when it chooses: a ChatGPT login's reset credits.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct BankedResets {
        /// How many it holds. `resets` lists them where the provider said, so it may be shorter.
        pub count: u32,
        pub resets: Vec<BankedReset>,
        /// When they were last read: listed, or only counted where they weren't listed.
        pub observed_at: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct BankedReset {
        pub id: String,
        /// The provider's kind of reset, e.g. ChatGPT's `codex_rate_limits`.
        pub kind: String,
        /// What the provider calls it, e.g. "Full reset (Weekly + 5 hr)".
        pub label: Option<String>,
        /// How many uses it holds.
        pub count: u32,
        pub expires_at: Option<String>,
        /// The windows it refills, where known.
        pub clears: Option<Vec<String>>,
        /// Whether it can be used now, where the provider says.
        pub usable_now: Option<bool>,
        /// Whether it can be used only once a limit is reached, where the provider says.
        pub use_requires_limit: Option<bool>,
    }

    /// The owner uses one of the resets an account holds (`POST /credentials/{id}/resets/use`).
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct UseReset {
        /// Made once when the owner confirms and sent again on every retry, so a retry never uses a second reset.
        pub redeem_request_id: String,
        /// The reset to use; ChatGPT chooses when absent. A retry sends the same as the first try.
        #[serde(default)]
        pub credit_id: Option<String>,
    }

    /// What the provider said of using a reset.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ResetOutcome {
        /// It was used, and refilled `windows_reset` windows.
        Reset,
        /// This request's reset had been used already: an earlier try got through.
        AlreadyRedeemed,
        /// The limits don't allow one now, so none was used.
        NothingToReset,
        /// The account holds no such reset (any more).
        NoCredit,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct UsedReset {
        pub outcome: ResetOutcome,
        pub windows_reset: i64,
        /// The account's quota as read again just after; `None` if it couldn't be.
        pub quota: Option<Quota>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct QuotaWindow {
        /// `five_hour` and `seven_day` for the session and weekly limits; other names for other limits.
        pub window: String,
        /// The fraction used, usually 0 to 1.
        pub utilization: Option<f64>,
        pub resets_at: Option<String>,
        pub status: QuotaStatus,
        /// When the window started: its reset less its length, unless it started over before its reset.
        #[serde(default)]
        pub started_at: Option<String>,
        /// How much of it would be used at its reset at the pace since it started: over 1 when it runs out before.
        #[serde(default)]
        pub projected: Option<f64>,
        /// When it runs out at that pace, if that's before its reset.
        #[serde(default)]
        pub runs_out_at: Option<String>,
        /// For a window counting one model alone: the provider refuses that model's requests now, its window spent with no
        /// usage credits to go on. Other models' still run.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub refused: bool,
    }

    /// What sessions on endpoint models have spent, as the endpoints last said (#461): every key's, and their sum.
    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct Spend {
        /// In dollars, over every key the user's sessions used.
        pub total: f64,
        pub keys: Vec<SpentKey>,
    }

    /// One key's spend: a session's own (`session_id`), or a key several sessions share, such as an endpoint
    /// credential's (`name`).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct SpentKey {
        pub key_id: String,
        pub session_id: Option<Uuid>,
        /// The session's title, or the shared key's name.
        pub name: String,
        pub spend: f64,
        /// The most the key may spend, where the endpoint keeps a budget for it.
        pub max_budget: Option<f64>,
        pub observed_at: String,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum QuotaStatus {
        Allowed,
        /// Past a warning threshold the provider set.
        Warning,
        /// At or past the limit.
        Rejected,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Proposal {
        pub id: Uuid,
        pub session_id: Uuid,
        pub kind: String,
        pub status: ProposalStatus,
        pub payload: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reason: Option<String>,
        pub created_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub decided_at: Option<String>,
        /// The user who decided, or `standing-approval:<id>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub decided_by: Option<String>,
        /// The session reviewing it, or that did (ADR 24).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub review_session_id: Option<Uuid>,
        /// It waits for the user at a version no review covers: sent on after the last review round, or after a round
        /// that got no verdict (ADR 24). The rounds shown are of an earlier version, or unfinished.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub review_skipped: bool,
        /// What it does, in a line: its kind's own summary, for a UI that doesn't know the kind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub summary: Option<String>,
        /// A digest of `payload`, which changes as an undecided proposal follows its branch: approving with it as
        /// `seen` applies only if the proposal is still what the user saw.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub version: Option<String>,
        /// What carrying out an approved proposal waits on, while it does; gone once it's carried out or failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub progress: Option<ProposalProgress>,
        /// Why it reached the user without the review it was to have: a round that stalled, a reviewer that couldn't
        /// run, a review that couldn't start. Gone once a round starts again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub unreviewed: Option<String>,
    }

    /// What carrying out a proposal waits on.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ProposalProgress {
        pub note: String,
        /// When it was said, which orders copies of a proposal still being carried out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub at: Option<String>,
        /// About when it gives up waiting (RFC 3339): a look after it that still finds it held ends the wait.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub until: Option<String>,
    }

    /// One round of a proposal's review by another model (ADR 24).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Review {
        pub round: i32,
        /// The commit reviewed.
        pub head_sha: String,
        /// The author's replies to the previous round's findings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub replies: Option<String>,
        /// `pass` or `changes`; absent while the round runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub verdict: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub summary: Option<String>,
        /// `{id, severity, category, title, explanation, path?, line?, end_line?, suggested_fix?}`; an id carried
        /// over from an earlier round marks the same finding.
        pub findings: Value,
        /// Ids of the previous round's findings that no longer hold.
        pub resolved: Value,
        pub created_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub finished_at: Option<String>,
    }

    /// Comments the user left on a proposal's lines: a rejection's, or a request for changes from before Reject carried
    /// them (#52), which went to its author.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ChangeRequest {
        pub id: Uuid,
        /// The proposal's `version` the comments are on.
        pub version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub note: Option<String>,
        /// `{id, path, side: old | new, line, end_line?, body, suggestion?, head?}`; `head` names a stack's branch.
        pub comments: Value,
        pub requested_by: String,
        pub created_at: String,
        /// When its author sent the proposal back.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub answered_at: Option<String>,
        /// The author's replies to the comments, by id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub replies: Option<String>,
    }

    /// A pre-approved proposal pattern (ADR 3).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct StandingApproval {
        pub id: Uuid,
        pub kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_id: Option<Uuid>,
        pub edits: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub expires_at: Option<String>,
        pub created_at: String,
        /// Paths it leaves out (a directory ends in `/`): a change touching one waits for the owner.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub excluded_paths: Vec<String>,
    }

    #[derive(Debug, Clone, Deserialize)]
    pub struct NewStandingApproval {
        pub kind: String,
        #[serde(default)]
        pub target: Option<String>,
        #[serde(default)]
        pub session_id: Option<Uuid>,
        #[serde(default)]
        pub edits: Option<Value>,
        /// RFC 3339.
        #[serde(default)]
        pub expires_at: Option<String>,
        #[serde(default)]
        pub excluded_paths: Vec<String>,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct Decision {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reason: Option<String>,
        /// Comments on lines of a change's diff that go with the rejection to its agent.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub comments: Vec<Value>,
    }
}

pub mod link {
    use super::*;

    /// Where the supervisor serves the runtime's session endpoints (MCP, memory) to the agent, attaching the pod's
    /// ServiceAccount token to each request, so the runtime knows the session from the pod's own identity.
    pub const LOCAL_PROXY: &str = "127.0.0.1:7811";

    /// How often the supervisor pings the runtime and, when it changed, reports how many of the agent's commands
    /// are running (`Commands`). A count is at most this old.
    pub const COMMANDS_EVERY: std::time::Duration = std::time::Duration::from_secs(20);

    /// How often the supervisor says how much of the workspace volume is used.
    pub const DISK_EVERY: std::time::Duration = std::time::Duration::from_secs(300);

    /// How often the supervisor reads its pod's memory cgroup (ADR 39).
    pub const MEMORY_READ_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

    /// The longest the supervisor goes without reporting its pod's memory (`Memory`), changed or not (ADR 39).
    pub const MEMORY_REPORT_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

    /// How far use moves, in bytes, before the supervisor reports it sooner than [`MEMORY_REPORT_EVERY`] (ADR 39).
    pub const MEMORY_CHANGE: u64 = 64 << 20;

    /// Whether `name` can be a transcript file: a plain `.jsonl` file name, nothing that reaches outside the
    /// transcript directory. Checked when the runtime stores a file and again when a supervisor restores it.
    pub fn is_transcript_file_name(name: &str) -> bool {
        name.ends_with(".jsonl")
            && name.len() > ".jsonl".len()
            && !name.starts_with('.')
            && !name.contains(['/', '\\', '\0'])
    }

    /// Whether `name` is a skill's name by the Agent Skills spec (#403): 1 to 64 lowercase letters, digits and
    /// hyphens, not starting or ending with one and with no two in a row. A skill's directory is named after it, so
    /// this is also what keeps it in the skills directory. Checked when the runtime takes a skill and again when a
    /// supervisor writes it.
    pub fn is_skill_name(name: &str) -> bool {
        (1..=64).contains(&name.chars().count())
            && !name.starts_with('-')
            && !name.ends_with('-')
            && !name.contains("--")
            && name
                .chars()
                .all(|c| c == '-' || (c.is_alphanumeric() && !c.is_uppercase()))
    }

    /// Whether `path` can be where a file goes in a repository's checkout (ADR 36): relative and staying inside it,
    /// as [`is_skill_file_path`] has it, and nowhere in git's own directory. Checked when the agent names the path
    /// and again when a supervisor writes there.
    pub fn is_repo_file_path(path: &str) -> bool {
        is_skill_file_path(path)
            && !path
                .split('/')
                .any(|part| part.eq_ignore_ascii_case(".git"))
    }

    /// Whether `path` can be a file of a skill: relative, `/`-separated, with no part empty, `.` or `..`, so it
    /// stays in the skill's directory.
    pub fn is_skill_file_path(path: &str) -> bool {
        !path.is_empty()
            && path.len() <= 1024
            && !path.contains(['\\', '\0'])
            && path
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".." && part.len() <= 255)
    }

    /// The directory in the agent's home that files uploaded to the session are written to, each in a directory of its
    /// own named by its upload id, so one never takes another's name: `uploads/<id>/<name>`.
    pub const UPLOADS_DIR: &str = "uploads";
    /// The longest name an uploaded file has, in bytes.
    pub const MAX_UPLOAD_NAME: usize = 100;
    /// How much of an uploaded file goes in one `Upload` piece, before base64.
    pub const UPLOAD_PIECE: usize = 1 << 20;

    /// The name an uploaded file called `raw` gets in [`UPLOADS_DIR`]: one plain path segment of ASCII letters,
    /// digits, `.`, `-` and `_`, so it can't reach outside the directory, isn't hidden or taken for an option, and
    /// needs no escaping in a `file://` URI. Anything else becomes `_`; a long name keeps its extension. The runtime
    /// names uploads with it, and the supervisor writes only names it leaves as they are ([`is_upload_file_name`]).
    pub fn upload_file_name(raw: &str) -> String {
        let mut name = String::with_capacity(raw.len().min(MAX_UPLOAD_NAME));
        for c in raw.chars() {
            let c = if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            };
            // Runs of `.` or `_` count as one, so there's no `..` anywhere.
            if matches!(c, '.' | '_') && name.ends_with(c) {
                continue;
            }
            name.push(c);
        }
        let name = name
            .trim_start_matches(['.', '_', '-'])
            .trim_end_matches(['.', '_']);
        let name = if name.len() <= MAX_UPLOAD_NAME {
            name.to_owned()
        } else {
            let ext = name
                .rfind('.')
                .map(|at| &name[at..])
                .filter(|ext| ext.len() <= 16)
                .unwrap_or("");
            let stem = name[..MAX_UPLOAD_NAME - ext.len()].trim_end_matches(['.', '_']);
            format!("{stem}{ext}")
        };
        if name.is_empty() { "file".into() } else { name }
    }

    /// Whether `name` is one [`upload_file_name`] would give: safe to write in [`UPLOADS_DIR`].
    pub fn is_upload_file_name(name: &str) -> bool {
        upload_file_name(name) == name
    }

    /// Path of the supervisor link WebSocket on the runtime.
    pub const PATH: &str = "/link/v1";
    /// Where a supervisor fetches a transcript file the runtime has: `GET {TRANSCRIPT_PATH}/{name}`, with the pod's
    /// token, streamed.
    pub const TRANSCRIPT_PATH: &str = "/link/v1/transcript";
    /// Where a supervisor dials back a stream the runtime asked for (`OpenStream`, ADR 34): a WebSocket at
    /// `{STREAM_PATH}/{id}`, with the pod's token.
    pub const STREAM_PATH: &str = "/link/v1/stream";

    /// What a stream opens in the pod (ADR 34).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum StreamTarget {
        /// A port on the pod's localhost: the stream carries bytes both ways as binary frames.
        Port(u16),
        /// A file in the workspace: the stream carries a [`FileHeader`] as a text frame, then, unless it's
        /// unchanged, the file's bytes as binary frames, and closes.
        File(FileRequest),
        /// A directory in the workspace, listed (ADR 34, 2026-12-22): the stream carries a [`Listing`] as a text frame,
        /// and closes. Only to a supervisor that said `listings`.
        Listing(ListingRequest),
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ListingRequest {
        /// Relative to the workspace root, as `sloppod_contracts::workspace_path` yields it.
        pub path: String,
    }

    /// A directory's regular files, recursively, without following symlinks or entering anything whose name starts
    /// with `.`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Listing {
        pub files: Vec<ListedFile>,
        /// It had more files than the supervisor lists ([`LISTING_MAX`]), or directories more than 16 deep.
        #[serde(default)]
        pub truncated: bool,
    }

    /// The most files a [`Listing`] names.
    pub const LISTING_MAX: usize = 1000;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ListedFile {
        /// Relative to the listed directory, `/`-separated.
        pub path: String,
        pub size: u64,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct FileRequest {
        /// Relative to the workspace root, as `sloppod_contracts::workspace_path` yields it.
        pub path: String,
        /// The copy the runtime has: if the file still matches it, only [`FileHeader::Unchanged`] is sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub unless: Option<FileStamp>,
    }

    /// A file's size in bytes and its modification time in nanoseconds since the epoch.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct FileStamp {
        pub size: u64,
        pub mtime: i64,
    }

    /// A file stream's first frame.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum FileHeader {
        /// The file matches `FileRequest::unless`; no bytes follow.
        Unchanged,
        /// The file as it is now; its bytes follow.
        Changed(FileStamp),
    }
    /// Where in the session's workdir the supervisor keeps `{"build": ...}` for the runtime it's connected to.
    pub const RUNTIME_INFO: &str = ".sloppod/runtime.json";

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct File {
        pub path: String,
        pub content: String,
        pub overwrite: bool,
    }

    /// The owner's skills (#403), for the supervisor to write into `dir`, where the agent loads them: each in a
    /// directory named after it, replacing what was there. Those it wrote before that aren't among them any more go.
    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct Skills {
        pub dir: String,
        pub skills: Vec<Skill>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Skill {
        pub name: String,
        pub files: Vec<SkillFile>,
    }

    /// A file of a skill, relative to its directory.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct SkillFile {
        pub path: String,
        pub content_b64: String,
        #[serde(default)]
        pub executable: bool,
    }

    /// A transcript file, relative to the agent's transcript directory.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct TranscriptFile {
        pub name: String,
        pub content_b64: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Repo {
        pub clone_url: String,
        /// The session branch to check out; none where the session names its own branches (ADR 2, 2026-12-10), which
        /// it checks out once one is granted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String>,
        pub path: String,
        /// A commit to check out, detached, at every start, e.g. the one a review session reviews.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub commit: Option<String>,
        /// The branch a new session branch starts from, e.g. a sub-session's from its parent's; else the default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub from: Option<String>,
    }

    /// A transcript file the runtime has, and how many bytes of it.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct TranscriptRef {
        pub name: String,
        pub len: u64,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Launch {
        pub session_id: Uuid,
        /// Where the runtime replica this link is on takes the pod's traffic (ADR 38), e.g. `http://10.0.0.5:8081`:
        /// a supervisor that says `redirect` sends its local proxy's requests, transcript fetches and streams dialled
        /// back there while the link lasts, and to the Service while it's down. None from a replica that doesn't know
        /// its own address.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub address: Option<String>,
        pub files: Vec<File>,
        pub transcript_dir: String,
        /// Transcript files inline, for a supervisor that doesn't fetch them.
        #[serde(default)]
        pub transcript: Vec<TranscriptFile>,
        /// The transcript files the runtime has, for the supervisor to fetch any it's missing from
        /// [`TRANSCRIPT_PATH`], and to sync only what's appended to them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub transcript_files: Vec<TranscriptRef>,
        /// The runtime's CA, which every client in the pod must trust (ADR 11).
        pub ca_pem: Option<String>,
        pub repo: Option<Repo>,
        /// Run `mise install` in the checkout when it has a mise config.
        pub install_tools: bool,
        /// This workspace is a copy of another session's volume (#478), and hasn't been taken over yet: the
        /// supervisor puts the checkout on this session's own branch, without the other session's uncommitted work,
        /// and clears what that session left of its identity (keys, agent state, transcripts) before the agent
        /// starts. The runtime stops saying so once the agent has come up on the copy, and after that the copy is
        /// the session's own and nothing is undone.
        #[serde(default)]
        pub workspace_copied: bool,
        pub command: Vec<String>,
        pub env: Vec<(String, String)>,
        pub cwd: String,
        /// What the runtime was built from; the supervisor writes it where the agent can read it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub runtime_build: Option<String>,
        /// The endpoints the agent connects to as it starts: an MCP client that finds one down doesn't try it again.
        /// The supervisor waits a while for them to answer before it starts the agent, and says when the ones it
        /// started without answer after all (`EndpointsUp`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub wait_for: Vec<Endpoint>,
        /// The owner's skills, when the agent loads skills; written at every start, so a change reaches the agent at
        /// its next one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub skills: Option<Skills>,
        /// Who the session's commits are by, for a supervisor that writes them into git's config
        /// (`Hello::git_identities`); the runtime sends them again as they change (`ToSupervisor::GitIdentities`).
        /// Without them, the identity is in `env`, or, for a supervisor that takes them late
        /// (`Hello::late_git_identities`), they come as `GitIdentities` once the runtime can read them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub git_identities: Option<GitIdentities>,
        /// Where the session reaches the Kubernetes API, while it holds a `kube` grant; the supervisor writes it as
        /// `~/.kube/config` (ADR 17, 2026-12-10).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kube: Option<KubeConfig>,
        /// When to report the pod's memory at once (ADR 39): from a runtime that resizes pods, to a supervisor that
        /// says `memory`. Without them, it's reported on changes and every [`MEMORY_REPORT_EVERY`] only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub memory_thresholds: Option<MemoryThresholds>,
    }

    /// What `~/.kube/config` points kubectl at (ADR 11, 2026-12-10): the API server through the session's kube listener,
    /// checked against the runtime's CA the pod already trusts, with a placeholder token the listener replaces. Not a
    /// credential.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct KubeConfig {
        pub server: String,
        /// The context's namespace: the first of the session's grants'.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub namespace: Option<String>,
        /// Whether the session holds a live grant now; the file is there on every deployment that offers `kube`, so a
        /// grant made through another replica than the one its link is on finds it, but kubectl comes with a grant.
        #[serde(default)]
        pub live: bool,
    }

    /// Who the session's commits are by (ADR 29): `default` on every repository but those in `repos`, which the
    /// session acts on as someone else, e.g. the user with their own GitHub token. Without a `default` (the App's
    /// can't be read, or there's no App), commits elsewhere name no one, and git refuses them; only a supervisor that
    /// takes identities late (`Hello::late_git_identities`) is sent identities without one.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct GitIdentities {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub default: Option<GitIdentity>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub repos: Vec<RepoIdentity>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct GitIdentity {
        pub name: String,
        pub email: String,
    }

    /// The identity of commits on a GitHub repository, `owner/name`, in whichever checkout has it as a remote.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RepoIdentity {
        pub repo: String,
        pub identity: GitIdentity,
    }

    /// An endpoint the agent reaches through the pod's local proxy, by what it is and its URL.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Endpoint {
        pub name: String,
        pub url: String,
    }

    /// A part of preparing the pod for the agent (`AgentStarted::stages`), e.g. `clone`: when it began and ended, in
    /// milliseconds since the epoch.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Stage {
        pub name: String,
        pub start_ms: u64,
        pub end_ms: u64,
    }

    /// An agent that outlived the supervisor's last link, reported when it reconnects.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RunningAgent {
        pub ready: AgentReady,
        /// Requests the runtime sent the agent that it hasn't answered.
        pub open: Vec<Value>,
        /// Requests the agent sent the runtime that weren't answered.
        pub waiting: Vec<Value>,
    }

    /// The agent's session is up; the supervisor keeps this to report the agent after a reconnect.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct AgentReady {
        pub agent_session_id: String,
        /// The agent's `initialize` result.
        pub capabilities: Value,
        /// The MCP servers of the session's grants that the agent's session was started with, by name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub mcp_servers: Option<Vec<String>>,
        /// Those of them that didn't answer as it started (`AgentStarted::missing`), so it runs without them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub missing: Vec<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ToSupervisor {
        /// Start the agent, replacing any that's running.
        Launch(Box<Launch>),
        /// Carry on with the running agent.
        Attach {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            runtime_build: Option<String>,
            /// The runtime replica this link is on (`Launch::address`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            address: Option<String>,
            /// As `Launch::memory_thresholds`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            memory_thresholds: Option<MemoryThresholds>,
        },
        /// Another runtime replica owns the session (ADR 38): link to it at `address` instead, at once, and drop this
        /// link. As the answer to the hello, or later, as a replica hands the session over. Only to a supervisor that
        /// says `redirect`.
        Redirect {
            address: String,
        },
        AgentReady(AgentReady),
        Acp {
            message: Value,
        },
        SyncTranscript,
        /// Runs a command in the pod apart from the agent, in its working directory and environment with `env`
        /// changed, with `input` on its standard input: e.g. a judgement (ADR 26). Answered with `RunResult`.
        Run {
            id: u64,
            command: Vec<String>,
            #[serde(default)]
            env: Vec<(String, String)>,
            input: String,
            timeout_secs: u64,
        },
        /// The runtime's copy of a transcript file doesn't match; send all of it.
        ResyncTranscript {
            name: String,
        },
        /// Stop the agent and end the link; the next link launches it again, e.g. to give it other MCP servers.
        Restart,
        /// As `Restart`, in the middle of a turn, as its owner asks (`POST /sessions/{id}/restart`): only if none of the
        /// agent's commands run by the supervisor's own look, since stopping the agent leaves them running; otherwise
        /// it keeps the agent and says so (`RestartRefused`). Only to a supervisor that says `restart_in_turn`.
        RestartInTurn,
        /// Report the checkouts' state now (`Checkouts`, with `requested`), e.g. as a turn ends (ADR 25).
        ReportCheckouts,
        /// Preparing the pod failed and the supervisor waits to try again (`Error::retry_in_secs`): relink now for a
        /// fresh launch, tried at once and from the shortest wait again; e.g. as the user sent a message or the grants
        /// changed. Older supervisors ignore it.
        RetryLaunch,
        /// Who the session's commits are by now, e.g. after its grants changed; for a supervisor that said
        /// `git_identities`.
        GitIdentities(GitIdentities),
        /// Where the session reaches the Kubernetes API now (ADR 17, 2026-12-10), e.g. after its `kube` grants changed:
        /// the supervisor rewrites `~/.kube/config`, or removes the one it wrote. Older supervisors ignore it.
        KubeConfig(Option<KubeConfig>),
        /// Write a sealed file (ADR 36) at `path` in the checkout at `dir`, replacing what's there, but never through a
        /// symlink; for a supervisor that said `write_files`. Answered with `FileWritten`.
        WriteFile {
            id: Uuid,
            dir: String,
            path: String,
            content: String,
        },
        /// Open a stream (ADR 34): connect to the port, or open the file, then dial back to `{STREAM_PATH}/{id}`; or
        /// answer `StreamFailed` if it can't. For a supervisor that said `streams`. The stream is dialled back to `to`,
        /// the replica that holds the request for it (ADR 38), or, without one, to the replica the link is on; only a
        /// supervisor that said `streams_to` is sent one.
        OpenStream {
            id: Uuid,
            #[serde(flatten)]
            target: StreamTarget,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            to: Option<String>,
        },
        /// A piece of a file uploaded to the session, to write as `name` (an [`upload_file_name`]) in the directory named
        /// by `id` in [`UPLOADS_DIR`]. Pieces come in order from offset 0, the last
        /// says so, and the file is answered with `UploadWritten`. Only to supervisors that say they take them
        /// (`uploads` in their hello).
        Upload {
            id: Uuid,
            name: String,
            offset: u64,
            content_b64: String,
            last: bool,
        },
        /// What came of an `InstallTools` (ADR 12): each tool's outcome, or why none could be installed (the runtime
        /// has no tool store, or its installer failed).
        ToolsInstalled {
            id: Uuid,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            tools: Vec<crate::tool_store::ToolOutcome>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            error: Option<String>,
        },
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum FromSupervisor {
        Hello {
            version: String,
            /// An agent still running from an earlier link; the runtime attaches to it rather than launching.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            agent: Option<RunningAgent>,
            /// The supervisor serves the runtime's session endpoints at [`LOCAL_PROXY`], which every one since 2026-10-28 does;
            /// the runtime refuses one that doesn't (#196).
            #[serde(default)]
            local_proxy: bool,
            /// The supervisor fetches transcript files it's missing rather than having them inline in `Launch`, which
            /// for a long session is one message tens of megabytes long (#211); older ones don't.
            #[serde(default)]
            fetch_transcript: bool,
            /// The supervisor restarts the agent when asked (`Restart`); older ones don't.
            #[serde(default)]
            restart: bool,
            /// The supervisor takes `RestartInTurn`, looking for the agent's commands itself; older ones don't.
            #[serde(default)]
            restart_in_turn: bool,
            /// The supervisor writes who commits are by into git's config (`Launch::git_identities`, and
            /// `GitIdentities` as they change); older ones take one identity for everything from the environment.
            #[serde(default)]
            git_identities: bool,
            /// The supervisor takes an agent launched without `Launch::git_identities` to have them sent later
            /// (`GitIdentities`), and has git refuse to commit until they come. It also takes identities without a
            /// `default`. Older ones ignore late ones and can't read those without a default.
            #[serde(default)]
            late_git_identities: bool,
            /// The supervisor writes sealed files into checkouts (`WriteFile`); older ones don't.
            #[serde(default)]
            write_files: bool,
            /// The supervisor opens streams to ports and files when asked (`OpenStream`); older ones don't.
            #[serde(default)]
            streams: bool,
            /// The supervisor writes files uploaded to the session (`Upload`); older ones don't.
            #[serde(default)]
            uploads: bool,
            /// The supervisor follows `Redirect` to the replica that owns the session, and sends the pod's traffic to
            /// the replica its link is on (ADR 38); older ones are linked wherever they land.
            #[serde(default)]
            redirect: bool,
            /// The supervisor dials a stream back to the replica `OpenStream::to` names (ADR 38); older ones dial back to
            /// the replica their link is on.
            #[serde(default)]
            streams_to: bool,
            /// The supervisor lists directories when asked (`StreamTarget::Listing`); older ones don't.
            #[serde(default)]
            listings: bool,
            /// The supervisor reports its pod's memory (`Memory`, ADR 39); older ones don't.
            #[serde(default)]
            memory: bool,
        },
        Status {
            message: String,
        },
        /// How installing the repository's tools went as the pod was prepared: why they weren't all installed, or
        /// `None` when they were or the repository has none. Sent besides the `Status` that says it, since the runtime
        /// keeps this past the agent being ready; older supervisors don't send it.
        Tools {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            problem: Option<String>,
        },
        AgentStarted {
            /// The endpoints of `Launch::wait_for`, by name, that didn't answer in time, which the agent started without;
            /// older supervisors don't say.
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            missing: Vec<String>,
            /// How long each part of preparing the pod took, in order; older supervisors don't say.
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            stages: Vec<Stage>,
        },
        Acp {
            message: Value,
        },
        /// Whole transcript files (supervisors before incremental sync).
        Transcript {
            files: Vec<TranscriptFile>,
        },
        /// The bytes appended to a transcript file from `offset` on; offset 0 replaces the whole file.
        TranscriptAppend {
            name: String,
            offset: u64,
            content_b64: String,
            /// On the first piece of a replacement (offset 0) that takes more than one: the whole replacement's
            /// length. The runtime keeps its copy until all of it is in.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            replaces: Option<u64>,
        },
        AgentExited {
            code: Option<i32>,
        },
        Error {
            message: String,
            /// Preparing the pod failed, and the supervisor tries again on this link in this many seconds, waiting
            /// longer each time an attempt gets no further than before; older supervisors drop the link instead.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            retry_in_secs: Option<u64>,
        },
        /// How much of the workspace volume is used, and its size, in bytes; sent every [`DISK_EVERY`] (#455).
        Disk {
            used: u64,
            size: u64,
        },
        /// The pod's memory (ADR 39): when use moves by [`MEMORY_CHANGE`] or crosses a threshold (`MemoryThresholds`),
        /// on a new `oom` or `oom_kill`, and at least every [`MEMORY_REPORT_EVERY`]. Only from a supervisor that says
        /// `memory`.
        Memory(Memory),
        /// The state of the session's checkouts (ADR 25), sent with each `Disk`, as the pod stops, and when asked
        /// (`ReportCheckouts`, then with `requested`).
        Checkouts {
            checkouts: Vec<Checkout>,
            #[serde(default)]
            requested: bool,
            /// Whether every checkout could be read; an incomplete report can't show the work is all pushed.
            #[serde(default)]
            complete: bool,
            /// When the supervisor started taking it, in milliseconds since the epoch: of two reports, the one
            /// taken later stands, whichever arrives last.
            #[serde(default)]
            taken_at: u64,
            /// Taken as the pod stops, after the agent has: the workspace as it's left, which nothing changes after.
            #[serde(default)]
            last: bool,
        },
        /// How many of the agent's commands are running, foreground or in the background; sent when it changes.
        Commands {
            running: usize,
            /// Their command lines, each cut short; from supervisors that send them.
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            lines: Vec<String>,
        },
        /// What a `Run` printed, or why it failed (it couldn't start, timed out, or exited unsuccessfully).
        RunResult {
            id: u64,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            output: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            error: Option<String>,
        },
        /// The pod is being terminated, and these of the agent's commands were still running; ending the pod ends
        /// them (ADR 10, 17).
        ShutdownReport {
            running: Vec<RunningProcess>,
        },
        /// An uploaded file is written (`Upload`): where, or why it couldn't be.
        UploadWritten {
            id: Uuid,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            path: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            error: Option<String>,
        },
        /// A `RestartInTurn` refused, as these of the agent's commands run: the agent goes on as it was.
        RestartRefused {
            running: usize,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            lines: Vec<String>,
        },
        /// The endpoints the agent was started without, since they didn't answer (`Launch::wait_for`), answer now.
        /// Sent on each link until the agent is restarted.
        EndpointsUp,
        /// What came of a `WriteFile`: whether a file was there that it replaced, or why it couldn't write.
        FileWritten {
            id: Uuid,
            #[serde(default)]
            replaced: bool,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            error: Option<String>,
        },
        /// Why an `OpenStream` wasn't dialled back: nothing listens on the port, the file isn't there, or it's
        /// outside the workspace.
        StreamFailed {
            id: Uuid,
            reason: String,
        },
        /// Asks the tool store's installer (ADR 12) for the tools of the session's `mise.toml` that its `mise.lock`
        /// locks. Answered with `ToolsInstalled`.
        InstallTools {
            id: Uuid,
            #[serde(flatten)]
            request: crate::tool_store::InstallRequest,
        },
    }

    /// A repository checked out in the session's workspace, or a worktree of one, and what of its work is only there.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Checkout {
        /// Where it is: relative to the workspace when it's in it, e.g. `repo`.
        pub path: String,
        /// The commit checked out; absent before the first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub head: Option<String>,
        /// Whether it has changes, staged, unstaged or untracked, that aren't committed.
        pub uncommitted: bool,
        /// How many commits of its HEAD aren't on any remote-tracking branch.
        pub unpushed: u32,
        /// The repository's local branches that no worktree has checked out and that have commits on no
        /// remote-tracking branch. Reported with its main worktree only, since they're the repository's.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub branches: Vec<String>,
        /// How many entries the repository's stash has; reported with its main worktree only.
        #[serde(default, skip_serializing_if = "is_zero")]
        pub stashes: u32,
    }

    fn is_zero(n: &u32) -> bool {
        *n == 0
    }

    impl Checkout {
        /// Whether it has work that removing the workspace would lose.
        pub fn has_unpushed_work(&self) -> bool {
            self.uncommitted || self.unpushed > 0 || !self.branches.is_empty() || self.stashes > 0
        }
    }

    /// A reading of the pod's memory cgroup (ADR 39), in bytes unless said otherwise.
    #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
    pub struct Memory {
        /// `memory.max`: the limit as it is now; absent when there's none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub limit: Option<u64>,
        /// `memory.current`: all of it, page cache included.
        pub current: u64,
        /// From `memory.stat`.
        pub anon: u64,
        pub file: u64,
        pub shmem: u64,
        pub kernel: u64,
        /// `memory.pressure`'s `some` and `full` `avg10`, in percent; absent where the kernel has no PSI.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pressure_some: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pressure_full: Option<f64>,
        /// `memory.events`' counts, since the cgroup was made.
        pub events_max: u64,
        pub events_oom: u64,
        pub events_oom_kill: u64,
        /// Which run of the supervisor, and so of its container, took it: new each time the container starts, so a
        /// reading of `memory.events` is compared only with earlier ones of the same counters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub container: Option<Uuid>,
    }

    impl Memory {
        /// What the kernel can't reclaim: all of it but page cache, with tmpfs counted back in, since it can't be
        /// dropped.
        pub fn used(&self) -> u64 {
            self.current.saturating_sub(self.file) + self.shmem
        }
    }

    /// When the supervisor reports its pod's memory at once, besides on a change of [`MEMORY_CHANGE`]: use crossing
    /// `grow_at` of the limit (a fraction), or `memory.pressure`'s `some avg10` crossing `pressure` (percent).
    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
    pub struct MemoryThresholds {
        pub grow_at: f64,
        pub pressure: f64,
    }

    /// A command the agent started that was still running, foreground or in the background.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct RunningProcess {
        pub command: String,
        /// The last lines it wrote, when it writes to a file, as background commands do.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub output_tail: Option<String>,
    }
}

#[cfg(test)]
mod transcript_name_tests {
    use super::link::is_transcript_file_name;

    #[test]
    fn transcript_files_stay_in_their_directory() {
        assert!(is_transcript_file_name("0b6a1c.jsonl"));
        for refused in [
            "../x.jsonl",
            "a/b.jsonl",
            "a\\b.jsonl",
            ".jsonl",
            ".hidden.jsonl",
            "x.txt",
            "",
        ] {
            assert!(!is_transcript_file_name(refused), "{refused}");
        }
    }
}

#[cfg(test)]
mod upload_name_tests {
    use super::link::{MAX_UPLOAD_NAME, is_upload_file_name, upload_file_name};

    #[test]
    fn an_uploaded_files_name_stays_in_its_directory() {
        for (raw, safe) in [
            ("report.pdf", "report.pdf"),
            ("../../x", "x"),
            ("a/b", "a_b"),
            ("a\\b.txt", "a_b.txt"),
            ("..", "file"),
            (".", "file"),
            ("", "file"),
            (".bashrc", "bashrc"),
            ("-rf", "rf"),
            ("a..b", "a.b"),
            ("evil\0name.txt", "evil_name.txt"),
            ("line\nbreak\u{1b}[31m.txt", "line_break_31m.txt"),
            ("my report (final).xlsx", "my_report_final_.xlsx"),
            ("Überblick.csv", "berblick.csv"),
        ] {
            assert_eq!(upload_file_name(raw), safe, "{raw:?}");
            assert!(is_upload_file_name(safe), "{safe:?}");
        }
        for refused in ["../x", "a/b", "..", ".hidden", "", "a b", "x\0", "-x"] {
            assert!(!is_upload_file_name(refused), "{refused:?}");
        }
    }

    #[test]
    fn a_long_name_is_cut_and_keeps_its_extension() {
        let long = format!("{}.pdf", "a".repeat(500));
        let safe = upload_file_name(&long);
        assert_eq!(safe.len(), MAX_UPLOAD_NAME);
        assert!(safe.ends_with("a.pdf"));
        assert_eq!(upload_file_name(&"é".repeat(300)), "file");
        let mixed = upload_file_name(&"aé".repeat(300));
        assert!(mixed.len() <= MAX_UPLOAD_NAME && is_upload_file_name(&mixed));
    }
}

#[cfg(test)]
mod skill_name_tests {
    use super::link::{is_skill_file_path, is_skill_name};

    #[test]
    fn skill_names_follow_the_spec() {
        for name in ["pdf-processing", "ste80-humanizer", "a", "x1", "données"] {
            assert!(is_skill_name(name), "{name}");
        }
        for name in [
            "",
            "PDF-Processing",
            "-pdf",
            "pdf-",
            "pdf--processing",
            "a/b",
            "..",
            "a.b",
            "a b",
            &"a".repeat(65),
        ] {
            assert!(!is_skill_name(name), "{name}");
        }
    }

    #[test]
    fn skill_files_stay_in_their_directory() {
        for path in ["SKILL.md", "scripts/check.py", ".hidden", "a/.b/c"] {
            assert!(is_skill_file_path(path), "{path}");
        }
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a//b",
            "a/./b",
            "a\\b",
            "a/",
            "a\0b",
        ] {
            assert!(!is_skill_file_path(path), "{path:?}");
        }
    }
}

#[cfg(test)]
mod new_session_tests {
    use super::api::NewSession;

    #[test]
    fn no_repository_is_told_from_one_left_to_be_found() {
        let parse = |json: &str| serde_json::from_str::<NewSession>(json).unwrap().repo;
        assert_eq!(
            parse(r#"{"prompt": "Fix sloppod"}"#),
            None,
            "absent: found from the message"
        );
        assert_eq!(
            parse(r#"{"prompt": "Fix sloppod", "repo": null}"#),
            Some(None),
            "null: none"
        );
        assert_eq!(
            parse(r#"{"prompt": "Fix it", "repo": "o/r"}"#),
            Some(Some("o/r".to_owned()))
        );
    }
}

#[cfg(test)]
mod stream_tests {
    use serde_json::json;
    use uuid::Uuid;

    use super::link::{FileHeader, FileRequest, FileStamp, StreamTarget, ToSupervisor};

    #[test]
    fn open_stream_names_a_port_or_a_file_beside_its_id() {
        let id = Uuid::nil();
        let port = ToSupervisor::OpenStream {
            id,
            target: StreamTarget::Port(5173),
            to: None,
        };
        let file = ToSupervisor::OpenStream {
            id,
            target: StreamTarget::File(FileRequest {
                path: "repo/out.png".to_owned(),
                unless: Some(FileStamp { size: 3, mtime: 7 }),
            }),
            to: None,
        };
        // Dialled back to the replica that holds the request, when that's another than the link's.
        let elsewhere = ToSupervisor::OpenStream {
            id,
            target: StreamTarget::Port(5173),
            to: Some("http://10.0.0.6:8081".to_owned()),
        };
        let wire = |m: &ToSupervisor| serde_json::to_value(m).unwrap();
        assert_eq!(
            wire(&port),
            json!({"type": "open_stream", "id": id, "port": 5173})
        );
        assert_eq!(
            wire(&file),
            json!({"type": "open_stream", "id": id, "file": {"path": "repo/out.png", "unless": {"size": 3, "mtime": 7}}})
        );
        assert_eq!(
            wire(&elsewhere),
            json!({"type": "open_stream", "id": id, "port": 5173, "to": "http://10.0.0.6:8081"})
        );
        for message in [port, file, elsewhere] {
            let back: ToSupervisor = serde_json::from_value(wire(&message)).unwrap();
            assert_eq!(wire(&back), wire(&message));
        }
        assert_eq!(
            serde_json::to_value(FileHeader::Unchanged).unwrap(),
            json!("unchanged")
        );
    }
}
