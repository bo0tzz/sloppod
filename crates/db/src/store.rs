//! What the session hub keeps in the database, behind a trait so the hub can run against memory in tests.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sloppod_protocol::api::{Phase, PlanProgress, WorkItemRef};
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use crate::db::{self, SessionRow};
use crate::owners::{Fence, Fenced};

#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn get_session(&self, id: Uuid) -> sqlx::Result<Option<SessionRow>>;
    /// What the rows of `ids` don't hold of how the API shows them to `owner` (`db::session_extras`); a session left
    /// out has none.
    async fn session_extras(
        &self,
        _ids: &[Uuid],
        _owner: &str,
    ) -> sqlx::Result<HashMap<Uuid, db::SessionExtras>> {
        Ok(HashMap::new())
    }
    /// The work items `ids` are for (`db::session_work_items`); a session left out has none.
    async fn session_work_items(
        &self,
        _ids: &[Uuid],
        _owner: &str,
    ) -> sqlx::Result<HashMap<Uuid, WorkItemRef>> {
        Ok(HashMap::new())
    }
    /// Sets the session's phase, under the lease `fence` when the hub has one (ADR 38), and gives its row; `None` when
    /// it's stopped, which only `Stopped` changes.
    async fn set_phase(
        &self,
        id: Uuid,
        phase: Phase,
        fence: Option<Fence>,
    ) -> sqlx::Result<Fenced<Option<SessionRow>>>;
    /// Clears the session's declaration that it's done (`finish_session`), as something reaches its agent; says whether
    /// it had one.
    async fn unfinish(&self, _id: Uuid) -> sqlx::Result<bool> {
        Ok(false)
    }
    async fn set_auto_title(&self, id: Uuid, title: &str) -> sqlx::Result<bool>;
    /// Keeps how far along the session's agent's latest plan is (ADR 35); says whether that changed what was kept.
    async fn set_plan(&self, id: Uuid, plan: Option<&PlanProgress>) -> sqlx::Result<bool>;
    /// Stores what only the session's owner, `replica`, knows live (ADR 38), for every replica's reads of it, as the
    /// owner's store numbered `version`.
    async fn set_live(
        &self,
        id: Uuid,
        replica: Option<Uuid>,
        version: i64,
        fields: &db::LiveFields,
    ) -> sqlx::Result<()>;
    /// Clears what `replica` stored of the session's live fields, unless it stored more after `version`.
    async fn clear_live(&self, id: Uuid, replica: Option<Uuid>, version: i64) -> sqlx::Result<()>;
    async fn set_session_model(&self, id: Uuid, model: &str) -> sqlx::Result<()>;
    /// Appends to the session's event log, under the lease `fence` when the hub has one (ADR 38), and returns the
    /// event's sequence number and when it was recorded.
    async fn append_event(
        &self,
        id: Uuid,
        payload: &Value,
        fence: Option<Fence>,
    ) -> sqlx::Result<Fenced<(i64, DateTime<Utc>)>>;
    /// Ends the message the session's log ends in, if it does, at a turn's end (`db::close_message`).
    async fn close_message(&self, _id: Uuid) -> sqlx::Result<()> {
        Ok(())
    }
    /// The sequence number of the session's latest event; 0 when it has none.
    async fn last_event(&self, id: Uuid) -> sqlx::Result<i64>;
    /// Whether the session has a user message with this id, as its UI gave it.
    async fn has_message(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<bool>;
    /// Notes that the user took the message with this id back out of the session's queue.
    async fn remove_message(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<()>;
    /// Whether the user took the message with this id back out of the session's queue.
    async fn message_removed(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<bool>;
    /// Up to `limit` of the session's latest events before `before`, in order, each with when it was recorded.
    async fn events_before(
        &self,
        id: Uuid,
        before: i64,
        limit: i64,
    ) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>>;
    /// Whether the session's log still holds the event with this sequence number, which a load resuming from a UI's
    /// own place needs it to (#449).
    async fn has_event(&self, id: Uuid, seq: i64) -> sqlx::Result<bool>;
    /// Up to `limit` of the session's events after `after` and before `before`, oldest first, each with when it was
    /// recorded.
    async fn events_after(
        &self,
        id: Uuid,
        after: i64,
        before: i64,
        limit: i64,
    ) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>>;
    /// Keeps a session's queued messages, `{id, blocks}` each, replacing what was kept; none clears them. Under the
    /// lease `fence` when the hub has one (ADR 38).
    async fn save_queue(
        &self,
        id: Uuid,
        queue: &[Value],
        fence: Option<Fence>,
    ) -> sqlx::Result<Fenced<()>>;
    /// Keeps a session's queue with a notice that must land once (ADR 38), if its producer still has the claim the
    /// notice was produced under and the queue hasn't taken it before; says whether it was kept. `false` keeps nothing.
    async fn save_queue_once(
        &self,
        id: Uuid,
        queue: &[Value],
        receipt: &crate::notices::Receipt,
        fence: Option<Fence>,
    ) -> sqlx::Result<Fenced<crate::notices::Saved>>;
    /// Whether the session's log has the notice `notice_id`, as the hub records one that must land once.
    async fn notice_logged(&self, id: Uuid, notice_id: &str) -> sqlx::Result<bool>;
    /// Every session's kept queue, for after a restart.
    async fn queues(&self) -> sqlx::Result<Vec<(Uuid, Vec<Value>)>>;
    /// Session `id`'s kept queue, for when a replica claims it (ADR 38).
    async fn queue_of(&self, id: Uuid) -> sqlx::Result<Vec<Value>> {
        Ok(self
            .queues()
            .await?
            .into_iter()
            .find(|(s, _)| *s == id)
            .map(|(_, queue)| queue)
            .unwrap_or_default())
    }
    /// Keeps questions the session's agent asked with `ask_user`, until they're answered.
    async fn save_question(&self, id: Uuid, question: Uuid, questions: &Value) -> sqlx::Result<()>;
    /// Forgets an answered question, giving when it was asked, if it was still kept.
    async fn forget_question(&self, question: Uuid) -> sqlx::Result<Option<DateTime<Utc>>>;
    /// Every kept question, `(session, question, questions)`, oldest first, for after a restart.
    async fn questions(&self) -> sqlx::Result<Vec<(Uuid, Uuid, Value)>>;
    /// Session `id`'s kept questions, `(question, questions)`, oldest first, for when a replica claims it (ADR 38).
    async fn questions_of(&self, id: Uuid) -> sqlx::Result<Vec<(Uuid, Value)>> {
        Ok(self
            .questions()
            .await?
            .into_iter()
            .filter(|(s, _, _)| *s == id)
            .map(|(_, question, questions)| (question, questions))
            .collect())
    }
    /// Claims session `id` for `replica` (`owners::claim`): its new epoch, or `None` if another live replica holds it.
    async fn claim_session(&self, id: Uuid, replica: Uuid) -> sqlx::Result<Option<i64>>;
    /// Takes session `id`'s lease for `replica` whoever holds it (`owners::take_over`).
    async fn take_over_session(&self, id: Uuid, replica: Uuid) -> sqlx::Result<Option<i64>>;
    /// Takes session `id`'s lease for `replica` only while its holder gave no address and isn't draining
    /// (`owners::take_over_unaddressed`): `None` otherwise.
    async fn take_over_unaddressed_session(
        &self,
        id: Uuid,
        replica: Uuid,
    ) -> sqlx::Result<Option<i64>>;
    /// Claims session `id` again under `fence` if nobody claimed it since (`owners::reclaim`).
    async fn reclaim_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<Option<i64>>;
    /// Releases session `id`'s lease if `fence` is still it (`owners::release`).
    async fn release_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<bool>;
    /// The live replica that owns session `id`, and the address it registered (`owners::owner_at`); `None` when
    /// nobody does.
    async fn session_owner(&self, id: Uuid) -> sqlx::Result<Option<(Uuid, Option<String>)>>;
    /// Who held session `id`'s lease last, alive or not, if it has ever been claimed: `Some(None)` once it was
    /// released (`owners::holder`).
    async fn session_holder(&self, id: Uuid) -> sqlx::Result<Option<Option<Uuid>>>;
    /// Hands session `id`'s lease under `fence` to replica `to` (`owners::hand_off`): its new epoch, or `None` if
    /// `fence` is stale or `to` can't take it.
    async fn hand_off_session(&self, id: Uuid, fence: Fence, to: Uuid)
    -> sqlx::Result<Option<i64>>;
    /// The live replica other than `except` that a draining one hands its next session to, and its address
    /// (`owners::fewest_owned`).
    async fn fewest_owned(&self, except: Uuid) -> sqlx::Result<Option<(Uuid, String)>>;
    /// Whether `fence` is still session `id`'s lease (`owners::current`).
    async fn current_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<bool>;
    /// The session's first message as prompt blocks, until a turn has started with it.
    async fn pending_prompt(&self, id: Uuid) -> sqlx::Result<Option<Vec<Value>>>;
    /// Forgets the session's first message, once a turn has started with it.
    async fn clear_pending_prompt(&self, id: Uuid) -> sqlx::Result<()>;
    /// Sets when the session, waiting for its usage limit, carries on; none when it isn't waiting.
    async fn set_limited_until(
        &self,
        id: Uuid,
        until: Option<DateTime<Utc>>,
    ) -> sqlx::Result<Option<SessionRow>>;
    /// Ends the session's wait for its usage limit at `at`, with a review round's wait it works on as a reviewer.
    async fn end_limit(&self, id: Uuid, at: DateTime<Utc>) -> sqlx::Result<Option<SessionRow>>;
    /// The sessions waiting for their usage limit, for after a restart.
    async fn limited_sessions(&self) -> sqlx::Result<Vec<(Uuid, DateTime<Utc>)>>;
    /// The MCP servers the session's agent was restarted for and hasn't had yet.
    async fn tools_due(&self, id: Uuid) -> sqlx::Result<Vec<String>>;

    async fn set_tools_due(&self, id: Uuid, due: &[String]) -> sqlx::Result<()>;
    /// Keeps that the session failed (a turn that failed), for the dashboard (#137).
    async fn record_failure(
        &self,
        _id: Uuid,
        _title: &str,
        _description: Option<&str>,
    ) -> sqlx::Result<()> {
        Ok(())
    }
    /// The timezone of a session's owner, for the times its agent is told.
    async fn owner_zone(&self, owner: &str) -> sqlx::Result<chrono_tz::Tz>;
    /// A file uploaded to the session that a prompt links to.
    async fn upload(&self, id: Uuid, upload: Uuid) -> sqlx::Result<Option<crate::uploads::Stored>>;
    /// The session's supervisor wrote the uploaded file to `path`.
    async fn upload_written(&self, upload: Uuid, path: &str) -> sqlx::Result<()>;
    /// Holds session `id`'s egress lock until what it gives is dropped, so writes of its egress land one at a time
    /// whichever replica makes them: a grant can change on any (ADR 38). Gives the session as it is under the lock.
    async fn lock_egress(&self, id: Uuid) -> sqlx::Result<(EgressLock, Option<SessionRow>)>;
}

/// A session's egress lock, held until it's dropped.
pub struct EgressLock(#[allow(dead_code)] Box<dyn Send>);

impl EgressLock {
    pub fn new(held: impl Send + 'static) -> Self {
        Self(Box::new(held))
    }
}

/// Session `$1`'s egress lock, for as long as the transaction that takes it.
const EGRESS_LOCK: &str =
    "select pg_advisory_xact_lock(hashtextextended('sloppod.egress:' || $1::text, 0))";

/// How many of this replica's egress writes may hold or wait for their lock at once. Each holds a connection meanwhile,
/// so this keeps them, and writes to one session queued behind each other, from taking the whole pool: what they need
/// of the database under the lock still gets a connection.
const EGRESS_SLOTS: usize = 4;
static EGRESS_WRITES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(EGRESS_SLOTS);

pub struct PgStore(pub PgPool);

#[async_trait]
impl SessionStore for PgStore {
    async fn get_session(&self, id: Uuid) -> sqlx::Result<Option<SessionRow>> {
        db::get_session(&self.0, id).await
    }

    async fn session_extras(
        &self,
        ids: &[Uuid],
        owner: &str,
    ) -> sqlx::Result<HashMap<Uuid, db::SessionExtras>> {
        db::session_extras(&self.0, ids, owner).await
    }

    async fn session_work_items(
        &self,
        ids: &[Uuid],
        owner: &str,
    ) -> sqlx::Result<HashMap<Uuid, WorkItemRef>> {
        db::session_work_items(&self.0, ids, owner).await
    }

    async fn lock_egress(&self, id: Uuid) -> sqlx::Result<(EgressLock, Option<SessionRow>)> {
        let slot = EGRESS_WRITES
            .acquire()
            .await
            .expect("the egress semaphore is never closed");
        let mut tx = self.0.begin().await?;
        sqlx::query(EGRESS_LOCK).bind(id).execute(&mut *tx).await?;
        // On the lock's own connection, so holding it needs no other.
        let session = db::get_session(&mut *tx, id).await?;
        // Dropping the transaction rolls it back, which lets the lock go.
        Ok((EgressLock::new((tx, slot)), session))
    }

    async fn owner_zone(&self, owner: &str) -> sqlx::Result<chrono_tz::Tz> {
        db::user_zone(&self.0, owner).await
    }

    async fn upload(&self, id: Uuid, upload: Uuid) -> sqlx::Result<Option<crate::uploads::Stored>> {
        crate::uploads::stored(&self.0, id, upload).await
    }

    async fn upload_written(&self, upload: Uuid, path: &str) -> sqlx::Result<()> {
        crate::uploads::written(&self.0, upload, path).await
    }

    async fn set_phase(
        &self,
        id: Uuid,
        phase: Phase,
        fence: Option<Fence>,
    ) -> sqlx::Result<Fenced<Option<SessionRow>>> {
        db::set_phase_fenced(&self.0, id, phase, fence).await
    }

    async fn unfinish(&self, id: Uuid) -> sqlx::Result<bool> {
        db::set_finished(&self.0, id, None).await
    }

    async fn set_auto_title(&self, id: Uuid, title: &str) -> sqlx::Result<bool> {
        db::set_auto_title(&self.0, id, title).await
    }

    async fn set_plan(&self, id: Uuid, plan: Option<&PlanProgress>) -> sqlx::Result<bool> {
        db::set_plan(&self.0, id, plan).await
    }

    async fn set_live(
        &self,
        id: Uuid,
        replica: Option<Uuid>,
        version: i64,
        fields: &db::LiveFields,
    ) -> sqlx::Result<()> {
        db::set_live(&self.0, id, replica, version, fields).await
    }

    async fn clear_live(&self, id: Uuid, replica: Option<Uuid>, version: i64) -> sqlx::Result<()> {
        db::clear_live(&self.0, id, replica, version).await
    }

    async fn set_session_model(&self, id: Uuid, model: &str) -> sqlx::Result<()> {
        db::set_session_model(&self.0, id, model).await
    }

    async fn append_event(
        &self,
        id: Uuid,
        payload: &Value,
        fence: Option<Fence>,
    ) -> sqlx::Result<Fenced<(i64, DateTime<Utc>)>> {
        db::append_event_fenced(&self.0, id, payload, fence).await
    }

    async fn close_message(&self, id: Uuid) -> sqlx::Result<()> {
        db::close_message(&self.0, id).await
    }

    async fn last_event(&self, id: Uuid) -> sqlx::Result<i64> {
        db::last_event(&self.0, id).await
    }

    async fn has_message(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<bool> {
        db::has_message(&self.0, id, message_id).await
    }

    async fn remove_message(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<()> {
        db::remove_message(&self.0, id, message_id).await
    }

    async fn message_removed(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<bool> {
        db::message_removed(&self.0, id, message_id).await
    }

    async fn events_before(
        &self,
        id: Uuid,
        before: i64,
        limit: i64,
    ) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>> {
        db::events_before(&self.0, id, before, limit).await
    }

    async fn has_event(&self, id: Uuid, seq: i64) -> sqlx::Result<bool> {
        db::has_event(&self.0, id, seq).await
    }

    async fn events_after(
        &self,
        id: Uuid,
        after: i64,
        before: i64,
        limit: i64,
    ) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>> {
        db::events_after(&self.0, id, after, before, limit).await
    }

    async fn pending_prompt(&self, id: Uuid) -> sqlx::Result<Option<Vec<Value>>> {
        db::pending_prompt(&self.0, id).await
    }

    async fn save_queue(
        &self,
        id: Uuid,
        queue: &[Value],
        fence: Option<Fence>,
    ) -> sqlx::Result<Fenced<()>> {
        db::save_queue_fenced(&self.0, id, queue, fence).await
    }

    async fn save_queue_once(
        &self,
        id: Uuid,
        queue: &[Value],
        receipt: &crate::notices::Receipt,
        fence: Option<Fence>,
    ) -> sqlx::Result<Fenced<crate::notices::Saved>> {
        crate::notices::save_queue_once(&self.0, id, queue, receipt, fence).await
    }

    async fn notice_logged(&self, id: Uuid, notice_id: &str) -> sqlx::Result<bool> {
        crate::notices::logged(&self.0, id, notice_id).await
    }

    async fn queues(&self) -> sqlx::Result<Vec<(Uuid, Vec<Value>)>> {
        db::queues(&self.0).await
    }

    async fn queue_of(&self, id: Uuid) -> sqlx::Result<Vec<Value>> {
        db::queue_of(&self.0, id).await
    }

    async fn questions_of(&self, id: Uuid) -> sqlx::Result<Vec<(Uuid, Value)>> {
        db::questions_of(&self.0, id).await
    }

    async fn claim_session(&self, id: Uuid, replica: Uuid) -> sqlx::Result<Option<i64>> {
        crate::owners::claim(&self.0, id, replica).await
    }

    async fn take_over_session(&self, id: Uuid, replica: Uuid) -> sqlx::Result<Option<i64>> {
        crate::owners::take_over(&self.0, id, replica).await
    }

    async fn take_over_unaddressed_session(
        &self,
        id: Uuid,
        replica: Uuid,
    ) -> sqlx::Result<Option<i64>> {
        crate::owners::take_over_unaddressed(&self.0, id, replica).await
    }

    async fn reclaim_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<Option<i64>> {
        crate::owners::reclaim(&self.0, id, fence).await
    }

    async fn release_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<bool> {
        crate::owners::release(&self.0, id, fence).await
    }

    async fn session_owner(&self, id: Uuid) -> sqlx::Result<Option<(Uuid, Option<String>)>> {
        crate::owners::owner_at(&self.0, id).await
    }

    async fn session_holder(&self, id: Uuid) -> sqlx::Result<Option<Option<Uuid>>> {
        crate::owners::holder(&self.0, id).await
    }

    async fn hand_off_session(
        &self,
        id: Uuid,
        fence: Fence,
        to: Uuid,
    ) -> sqlx::Result<Option<i64>> {
        crate::owners::hand_off(&self.0, id, fence, to).await
    }

    async fn fewest_owned(&self, except: Uuid) -> sqlx::Result<Option<(Uuid, String)>> {
        crate::owners::fewest_owned(&self.0, except).await
    }

    async fn current_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<bool> {
        crate::owners::current(&self.0, id, fence).await
    }

    async fn save_question(&self, id: Uuid, question: Uuid, questions: &Value) -> sqlx::Result<()> {
        db::save_question(&self.0, id, question, questions).await
    }

    async fn forget_question(&self, question: Uuid) -> sqlx::Result<Option<DateTime<Utc>>> {
        db::forget_question(&self.0, question).await
    }

    async fn questions(&self) -> sqlx::Result<Vec<(Uuid, Uuid, Value)>> {
        db::questions(&self.0).await
    }

    async fn clear_pending_prompt(&self, id: Uuid) -> sqlx::Result<()> {
        db::clear_pending_prompt(&self.0, id).await
    }

    async fn set_limited_until(
        &self,
        id: Uuid,
        until: Option<DateTime<Utc>>,
    ) -> sqlx::Result<Option<SessionRow>> {
        db::set_limited_until(&self.0, id, until).await
    }

    async fn end_limit(&self, id: Uuid, at: DateTime<Utc>) -> sqlx::Result<Option<SessionRow>> {
        db::end_limit(&self.0, id, at).await
    }

    async fn limited_sessions(&self) -> sqlx::Result<Vec<(Uuid, DateTime<Utc>)>> {
        db::limited_sessions(&self.0).await
    }

    async fn tools_due(&self, id: Uuid) -> sqlx::Result<Vec<String>> {
        db::tools_due(&self.0, id).await
    }

    async fn set_tools_due(&self, id: Uuid, due: &[String]) -> sqlx::Result<()> {
        db::set_tools_due(&self.0, id, due).await
    }

    async fn record_failure(
        &self,
        id: Uuid,
        title: &str,
        description: Option<&str>,
    ) -> sqlx::Result<()> {
        crate::dashboard::record_failure(&self.0, id, title, description).await
    }
}

#[cfg(any(test, feature = "test-util"))]
pub mod memory {
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    use super::*;

    /// Sessions and their event logs in memory.
    #[derive(Default)]
    pub struct MemoryStore {
        /// Which replica holds each session's lease (ADR 38), if one does, and its epoch. Its replicas are always alive.
        pub owners: Mutex<HashMap<Uuid, (Option<Uuid>, i64)>>,
        /// The replicas a draining one may hand its sessions to, in the order it picks them.
        pub replicas: Mutex<Vec<Uuid>>,
        /// The waits for a usage limit ended, and when, for tests.
        pub limits_ended: Mutex<Vec<(Uuid, DateTime<Utc>)>>,
        sessions: Mutex<HashMap<Uuid, SessionRow>>,
        /// The version of each session's live fields that's stored.
        live_versions: Mutex<HashMap<Uuid, i64>>,
        /// Makes clearing a session's live fields fail, as a lost database would.
        pub fail_clearing_live: std::sync::atomic::AtomicBool,
        events: Mutex<Vec<(Uuid, i64, Value)>>,
        /// Sessions' kept queues.
        pub queues: Mutex<HashMap<Uuid, Vec<Value>>>,
        /// The notices sessions' queues have taken, by session and notice id, for notices that must land once.
        pub receipts: Mutex<HashSet<(Uuid, String)>>,
        /// Makes reading whether a notice was logged fail, as a lost database would.
        pub fail_notice_lookups: std::sync::atomic::AtomicBool,
        /// Makes claiming a session again after a step-down fail, as a database still recovering would.
        pub fail_reclaims: std::sync::atomic::AtomicBool,
        /// The MCP servers sessions' agents were restarted for and haven't had yet.
        pub tools_due: Mutex<HashMap<Uuid, Vec<String>>>,
        /// Messages taken back out of sessions' queues.
        removed: Mutex<HashSet<(Uuid, Uuid)>>,
        /// Questions from `ask_user`, until they're answered.
        pub questions: Mutex<Vec<(Uuid, Uuid, Value)>>,
        /// Sessions' first messages, until a turn starts with them.
        pub pending_prompts: Mutex<HashMap<Uuid, Vec<Value>>>,
        /// Sessions whose first message a turn has started with.
        pub cleared_prompts: Mutex<Vec<Uuid>>,
        /// Makes clearing a first message fail, as a lost database would.
        pub fail_clearing: std::sync::atomic::AtomicBool,
        /// Files uploaded to sessions: the session, and the file.
        pub uploads: Mutex<HashMap<Uuid, (Uuid, crate::uploads::Stored)>>,
        /// Owners' timezones; UTC for the rest.
        pub zones: Mutex<HashMap<String, chrono_tz::Tz>>,
        /// Each session's egress lock.
        egress: Mutex<HashMap<Uuid, std::sync::Arc<tokio::sync::Mutex<()>>>>,
        /// Makes reading unanswered questions fail, as a lost database would.
        pub fail_reading_questions: std::sync::atomic::AtomicBool,
        /// Makes forgetting a question fail, as a lost database would.
        pub fail_forgetting_questions: std::sync::atomic::AtomicBool,
        /// Makes saving this phase fail, as a lost database would.
        pub fail_phase: Mutex<Option<Phase>>,
        /// Holds saving this phase, before it's written, until `phases_released`; says when one reaches it with
        /// `phase_started`.
        pub gate_phase: Mutex<Option<Phase>>,
        pub phase_started: tokio::sync::Notify,
        pub phases_released: tokio::sync::Notify,
        /// Makes keeping a session's queue fail, as a lost database would.
        pub fail_saving_queues: std::sync::atomic::AtomicBool,
        /// Makes reading whether a message was taken back fail, as a lost database would.
        pub fail_removal_lookups: std::sync::atomic::AtomicBool,
        /// Holds taking a message back, while its state lock is held, until `removals_released`; says when one
        /// reaches it with `removal_started`.
        pub gate_removals: std::sync::atomic::AtomicBool,
        pub removal_started: tokio::sync::Notify,
        pub removals_released: tokio::sync::Notify,
        /// Holds reading a session, with the row it has just read, until `reads_released`; says when one reaches
        /// it with `read_started`. For how a session is told what happened to it while something else is changing
        /// what it is (#479).
        pub gate_reads: std::sync::atomic::AtomicBool,
        pub read_started: tokio::sync::Notify,
        pub reads_released: tokio::sync::Notify,
        /// Holds recording an event, once it has its sequence number, until `appends_released`; says when one reaches
        /// it with `append_started`.
        pub gate_appends: std::sync::atomic::AtomicBool,
        pub append_started: tokio::sync::Notify,
        pub appends_released: tokio::sync::Notify,
    }

    /// When the memory store says an event was recorded: a second after the one before.
    fn at(seq: i64) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + chrono::Duration::seconds(seq)
    }

    impl MemoryStore {
        /// Whether a write under `fence` may be made: there's none, or it's the session's current lease.
        fn holds(&self, id: Uuid, fence: Option<Fence>) -> bool {
            fence.is_none_or(|f| {
                self.owners.lock().unwrap().get(&id) == Some(&(Some(f.replica), f.epoch))
            })
        }

        /// Claims session `id` for `replica` at the next epoch, where `may` says it may take it from who holds it.
        fn claim_if(
            &self,
            id: Uuid,
            replica: Uuid,
            may: impl FnOnce(Option<Uuid>) -> bool,
        ) -> Option<i64> {
            let mut owners = self.owners.lock().unwrap();
            let (holder, epoch) = owners.get(&id).copied().unwrap_or((None, 0));
            if epoch > 0 && !may(holder) {
                return None;
            }
            owners.insert(id, (Some(replica), epoch + 1));
            Some(epoch + 1)
        }

        pub fn add_session(&self, row: SessionRow) {
            self.sessions.lock().unwrap().insert(row.id, row);
        }

        /// The session's recorded `session/update` payloads, in order.
        pub fn updates(&self, id: Uuid) -> Vec<Value> {
            let events = self.events.lock().unwrap();
            events
                .iter()
                .filter(|(s, _, _)| *s == id)
                .map(|(_, _, p)| p.clone())
                .collect()
        }
    }

    #[async_trait]
    impl SessionStore for MemoryStore {
        async fn get_session(&self, id: Uuid) -> sqlx::Result<Option<SessionRow>> {
            // The row is read before the gate, so a test can hold a session as it was before whatever it lets
            // happen meanwhile.
            let row = self.sessions.lock().unwrap().get(&id).cloned();
            if self.gate_reads.load(std::sync::atomic::Ordering::SeqCst) {
                self.read_started.notify_one();
                self.reads_released.notified().await;
            }
            Ok(row)
        }

        async fn lock_egress(&self, id: Uuid) -> sqlx::Result<(EgressLock, Option<SessionRow>)> {
            let lock = self.egress.lock().unwrap().entry(id).or_default().clone();
            let held = EgressLock::new(lock.lock_owned().await);
            Ok((held, self.get_session(id).await?))
        }

        async fn upload(
            &self,
            id: Uuid,
            upload: Uuid,
        ) -> sqlx::Result<Option<crate::uploads::Stored>> {
            let uploads = self.uploads.lock().unwrap();
            Ok(uploads
                .get(&upload)
                .filter(|(session, _)| *session == id)
                .map(|(_, stored)| stored.clone()))
        }

        async fn upload_written(&self, upload: Uuid, path: &str) -> sqlx::Result<()> {
            if let Some((_, stored)) = self.uploads.lock().unwrap().get_mut(&upload) {
                stored.written = true;
                stored.path = path.to_owned();
            }
            Ok(())
        }

        async fn owner_zone(&self, owner: &str) -> sqlx::Result<chrono_tz::Tz> {
            Ok(self
                .zones
                .lock()
                .unwrap()
                .get(owner)
                .copied()
                .unwrap_or(chrono_tz::UTC))
        }

        async fn set_phase(
            &self,
            id: Uuid,
            phase: Phase,
            fence: Option<Fence>,
        ) -> sqlx::Result<Fenced<Option<SessionRow>>> {
            let gated = *self.gate_phase.lock().unwrap() == Some(phase);
            if gated {
                self.phase_started.notify_one();
                self.phases_released.notified().await;
            }
            if *self.fail_phase.lock().unwrap() == Some(phase) {
                return Err(sqlx::Error::PoolTimedOut);
            }
            if !self.holds(id, fence) {
                return Ok(Fenced::Stale);
            }
            let mut sessions = self.sessions.lock().unwrap();
            Ok(Fenced::Written(sessions.get_mut(&id).map(|row| {
                row.phase = phase;
                row.clone()
            })))
        }

        async fn unfinish(&self, id: Uuid) -> sqlx::Result<bool> {
            let mut sessions = self.sessions.lock().unwrap();
            Ok(sessions.get_mut(&id).is_some_and(|row| {
                row.finish_summary = None;
                row.finished_at.take().is_some()
            }))
        }

        async fn set_auto_title(&self, id: Uuid, title: &str) -> sqlx::Result<bool> {
            let mut sessions = self.sessions.lock().unwrap();
            Ok(sessions.get_mut(&id).is_some_and(|row| {
                let changed = row.title != title;
                row.title = title.to_owned();
                changed
            }))
        }

        async fn set_live(
            &self,
            id: Uuid,
            _replica: Option<Uuid>,
            version: i64,
            fields: &db::LiveFields,
        ) -> sqlx::Result<()> {
            let fields = serde_json::to_value(fields).expect("live fields serialize");
            if let Some(row) = self.sessions.lock().unwrap().get_mut(&id) {
                row.live = Some(fields);
                self.live_versions.lock().unwrap().insert(id, version);
            }
            Ok(())
        }

        async fn clear_live(
            &self,
            id: Uuid,
            _replica: Option<Uuid>,
            version: i64,
        ) -> sqlx::Result<()> {
            if self
                .fail_clearing_live
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(sqlx::Error::PoolTimedOut);
            }
            // In `set_live`'s order: sessions, then versions.
            let mut sessions = self.sessions.lock().unwrap();
            let mut versions = self.live_versions.lock().unwrap();
            if versions.get(&id).is_some_and(|stored| *stored <= version) {
                versions.remove(&id);
                if let Some(row) = sessions.get_mut(&id) {
                    row.live = None;
                }
            }
            Ok(())
        }

        async fn set_plan(&self, id: Uuid, plan: Option<&PlanProgress>) -> sqlx::Result<bool> {
            let plan = plan.map(|p| serde_json::to_value(p).expect("a plan serializes"));
            let mut sessions = self.sessions.lock().unwrap();
            Ok(sessions.get_mut(&id).is_some_and(|row| {
                let changed = row.plan != plan;
                row.plan = plan;
                changed
            }))
        }

        async fn set_session_model(&self, id: Uuid, model: &str) -> sqlx::Result<()> {
            if let Some(row) = self.sessions.lock().unwrap().get_mut(&id) {
                row.model = Some(model.to_owned());
            }
            Ok(())
        }

        async fn append_event(
            &self,
            id: Uuid,
            payload: &Value,
            fence: Option<Fence>,
        ) -> sqlx::Result<Fenced<(i64, DateTime<Utc>)>> {
            if !self.holds(id, fence) {
                return Ok(Fenced::Stale);
            }
            let seq = {
                let mut events = self.events.lock().unwrap();
                let seq = events.len() as i64 + 1;
                events.push((id, seq, payload.clone()));
                seq
            };
            if payload["sessionUpdate"] == "agent_message_chunk"
                && let Some(row) = self.sessions.lock().unwrap().get_mut(&id)
            {
                row.reply_seq = Some(seq);
            }
            if self.gate_appends.load(std::sync::atomic::Ordering::SeqCst) {
                self.append_started.notify_one();
                self.appends_released.notified().await;
            }
            Ok(Fenced::Written((seq, at(seq))))
        }

        async fn has_message(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<bool> {
            let events = self.events.lock().unwrap();
            Ok(events.iter().any(|(s, _, p)| {
                *s == id
                    && p["sessionUpdate"] == "user_message_chunk"
                    && p["messageId"] == message_id.to_string().as_str()
            }))
        }

        async fn remove_message(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<()> {
            if self.gate_removals.load(std::sync::atomic::Ordering::SeqCst) {
                self.removal_started.notify_one();
                self.removals_released.notified().await;
            }
            self.removed.lock().unwrap().insert((id, message_id));
            Ok(())
        }

        async fn message_removed(&self, id: Uuid, message_id: Uuid) -> sqlx::Result<bool> {
            if self
                .fail_removal_lookups
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(sqlx::Error::PoolTimedOut);
            }
            Ok(self.removed.lock().unwrap().contains(&(id, message_id)))
        }

        async fn last_event(&self, id: Uuid) -> sqlx::Result<i64> {
            let events = self.events.lock().unwrap();
            Ok(events
                .iter()
                .filter(|(s, _, _)| *s == id)
                .map(|(_, seq, _)| *seq)
                .max()
                .unwrap_or(0))
        }

        async fn events_before(
            &self,
            id: Uuid,
            before: i64,
            limit: i64,
        ) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>> {
            let events = self.events.lock().unwrap();
            let mut latest: Vec<(i64, DateTime<Utc>, Value)> = events
                .iter()
                .filter(|(s, seq, _)| *s == id && *seq < before)
                .rev()
                .take(limit as usize)
                .map(|(_, seq, p)| (*seq, at(*seq), p.clone()))
                .collect();
            latest.reverse();
            Ok(latest)
        }

        async fn has_event(&self, id: Uuid, seq: i64) -> sqlx::Result<bool> {
            Ok(self
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|(session, event, _)| *session == id && *event == seq))
        }

        async fn events_after(
            &self,
            id: Uuid,
            after: i64,
            before: i64,
            limit: i64,
        ) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>> {
            let events = self.events.lock().unwrap();
            Ok(events
                .iter()
                .filter(|(session, seq, _)| *session == id && *seq > after && *seq < before)
                .take(limit as usize)
                .map(|(_, seq, payload)| (*seq, at(*seq), payload.clone()))
                .collect())
        }

        async fn save_queue(
            &self,
            id: Uuid,
            queue: &[Value],
            fence: Option<Fence>,
        ) -> sqlx::Result<Fenced<()>> {
            if self
                .fail_saving_queues
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(sqlx::Error::PoolTimedOut);
            }
            if !self.holds(id, fence) {
                return Ok(Fenced::Stale);
            }
            let mut queues = self.queues.lock().unwrap();
            if queue.is_empty() {
                queues.remove(&id);
            } else {
                queues.insert(id, queue.to_vec());
            }
            Ok(Fenced::Written(()))
        }

        async fn save_queue_once(
            &self,
            id: Uuid,
            queue: &[Value],
            receipt: &crate::notices::Receipt,
            fence: Option<Fence>,
        ) -> sqlx::Result<Fenced<crate::notices::Saved>> {
            if self
                .fail_saving_queues
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(sqlx::Error::PoolTimedOut);
            }
            if !self.holds(id, fence) {
                return Ok(Fenced::Stale);
            }
            if !self
                .receipts
                .lock()
                .unwrap()
                .insert((id, receipt.notice_id()))
            {
                return Ok(Fenced::Written(crate::notices::Saved::Duplicate));
            }
            self.save_queue(id, queue, fence).await?;
            Ok(Fenced::Written(crate::notices::Saved::Kept))
        }

        async fn notice_logged(&self, id: Uuid, notice_id: &str) -> sqlx::Result<bool> {
            if self
                .fail_notice_lookups
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(sqlx::Error::PoolTimedOut);
            }
            Ok(self
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|(session, _, payload)| {
                    *session == id && payload["_meta"]["sloppod"]["noticeId"] == notice_id
                }))
        }

        async fn queues(&self) -> sqlx::Result<Vec<(Uuid, Vec<Value>)>> {
            Ok(self.queues.lock().unwrap().clone().into_iter().collect())
        }

        async fn claim_session(&self, id: Uuid, replica: Uuid) -> sqlx::Result<Option<i64>> {
            Ok(self.claim_if(id, replica, |holder| {
                holder.is_none_or(|holder| holder == replica)
            }))
        }

        async fn take_over_session(&self, id: Uuid, replica: Uuid) -> sqlx::Result<Option<i64>> {
            Ok(self.claim_if(id, replica, |_| true))
        }

        async fn take_over_unaddressed_session(
            &self,
            id: Uuid,
            replica: Uuid,
        ) -> sqlx::Result<Option<i64>> {
            Ok(self.claim_if(id, replica, |_| true))
        }

        async fn reclaim_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<Option<i64>> {
            if self.fail_reclaims.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(sqlx::Error::PoolTimedOut);
            }
            let mut owners = self.owners.lock().unwrap();
            match owners.get_mut(&id) {
                Some(lease)
                    if lease.1 == fence.epoch
                        && lease.0.is_none_or(|holder| holder == fence.replica) =>
                {
                    *lease = (Some(fence.replica), fence.epoch + 1);
                    Ok(Some(fence.epoch + 1))
                }
                _ => Ok(None),
            }
        }

        async fn release_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<bool> {
            let mut owners = self.owners.lock().unwrap();
            match owners.get_mut(&id) {
                Some(lease) if *lease == (Some(fence.replica), fence.epoch) => {
                    lease.0 = None;
                    Ok(true)
                }
                _ => Ok(false),
            }
        }

        async fn session_owner(&self, id: Uuid) -> sqlx::Result<Option<(Uuid, Option<String>)>> {
            Ok(self
                .owners
                .lock()
                .unwrap()
                .get(&id)
                .and_then(|lease| lease.0)
                .map(|holder| (holder, Some("memory".into()))))
        }

        async fn session_holder(&self, id: Uuid) -> sqlx::Result<Option<Option<Uuid>>> {
            Ok(self.owners.lock().unwrap().get(&id).map(|lease| lease.0))
        }

        async fn hand_off_session(
            &self,
            id: Uuid,
            fence: Fence,
            to: Uuid,
        ) -> sqlx::Result<Option<i64>> {
            let mut owners = self.owners.lock().unwrap();
            match owners.get_mut(&id) {
                Some(lease) if *lease == (Some(fence.replica), fence.epoch) => {
                    *lease = (Some(to), fence.epoch + 1);
                    Ok(Some(fence.epoch + 1))
                }
                _ => Ok(None),
            }
        }

        async fn current_session(&self, id: Uuid, fence: Fence) -> sqlx::Result<bool> {
            Ok(self.owners.lock().unwrap().get(&id) == Some(&(Some(fence.replica), fence.epoch)))
        }

        async fn fewest_owned(&self, except: Uuid) -> sqlx::Result<Option<(Uuid, String)>> {
            Ok(self
                .replicas
                .lock()
                .unwrap()
                .iter()
                .find(|r| **r != except)
                .map(|r| (*r, "memory".into())))
        }

        async fn save_question(
            &self,
            id: Uuid,
            question: Uuid,
            questions: &Value,
        ) -> sqlx::Result<()> {
            self.questions
                .lock()
                .unwrap()
                .push((id, question, questions.clone()));
            Ok(())
        }

        async fn forget_question(&self, question: Uuid) -> sqlx::Result<Option<DateTime<Utc>>> {
            if self
                .fail_forgetting_questions
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(sqlx::Error::PoolTimedOut);
            }
            let mut questions = self.questions.lock().unwrap();
            let kept = questions.len();
            questions.retain(|(_, q, _)| *q != question);
            Ok((questions.len() < kept).then(Utc::now))
        }

        async fn questions(&self) -> sqlx::Result<Vec<(Uuid, Uuid, Value)>> {
            if self
                .fail_reading_questions
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(sqlx::Error::PoolTimedOut);
            }
            Ok(self.questions.lock().unwrap().clone())
        }

        async fn pending_prompt(&self, id: Uuid) -> sqlx::Result<Option<Vec<Value>>> {
            Ok(self.pending_prompts.lock().unwrap().get(&id).cloned())
        }

        async fn clear_pending_prompt(&self, id: Uuid) -> sqlx::Result<()> {
            if self.fail_clearing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(sqlx::Error::PoolTimedOut);
            }
            self.pending_prompts.lock().unwrap().remove(&id);
            self.cleared_prompts.lock().unwrap().push(id);
            Ok(())
        }

        async fn set_limited_until(
            &self,
            id: Uuid,
            until: Option<DateTime<Utc>>,
        ) -> sqlx::Result<Option<SessionRow>> {
            let mut sessions = self.sessions.lock().unwrap();
            Ok(sessions.get_mut(&id).map(|row| {
                row.limited_until = until;
                row.clone()
            }))
        }

        async fn end_limit(&self, id: Uuid, at: DateTime<Utc>) -> sqlx::Result<Option<SessionRow>> {
            self.limits_ended.lock().unwrap().push((id, at));
            self.set_limited_until(id, None).await
        }

        async fn limited_sessions(&self) -> sqlx::Result<Vec<(Uuid, DateTime<Utc>)>> {
            let sessions = self.sessions.lock().unwrap();
            Ok(sessions
                .values()
                .filter_map(|row| row.limited_until.map(|until| (row.id, until)))
                .collect())
        }

        async fn tools_due(&self, id: Uuid) -> sqlx::Result<Vec<String>> {
            Ok(self
                .tools_due
                .lock()
                .unwrap()
                .get(&id)
                .cloned()
                .unwrap_or_default())
        }

        async fn set_tools_due(&self, id: Uuid, due: &[String]) -> sqlx::Result<()> {
            self.tools_due.lock().unwrap().insert(id, due.to_vec());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::postgres::PgPoolOptions;

    use super::*;

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_session_s_egress_is_written_by_one_replica_at_a_time(db: PgPool) {
        // Two replicas, each with its own store over the one database.
        let (one, other) = (PgStore(db.clone()), PgStore(db));
        let (id, unrelated) = (Uuid::now_v7(), Uuid::now_v7());
        let (held, _) = one.lock_egress(id).await.unwrap();
        let waiting = tokio::spawn(async move {
            let (lock, _) = other.lock_egress(id).await.unwrap();
            (other, lock)
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !waiting.is_finished(),
            "the other replica waits for the write under way"
        );
        // Another session's egress doesn't wait.
        drop(one.lock_egress(unrelated).await.unwrap());
        drop(held);
        let (other, _lock) = waiting.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), one.lock_egress(id))
                .await
                .is_err(),
            "and holds it in turn"
        );
        drop(other);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn many_egress_writes_at_once_leave_the_pool_room_to_read(
        _: PgPoolOptions,
        options: sqlx::postgres::PgConnectOptions,
    ) {
        // A pool barely larger than the writes allowed at once, as the runtime's is larger than them.
        let db = PgPoolOptions::new()
            .max_connections(EGRESS_SLOTS as u32 + 1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await
            .unwrap();
        let store = std::sync::Arc::new(PgStore(db.clone()));
        let (id, others) = (Uuid::now_v7(), Uuid::now_v7());
        let writes: Vec<_> = (0..20)
            .map(|n| {
                let (store, db) = (store.clone(), db.clone());
                // Most to one session, queued behind each other; the rest to another.
                let session = if n % 4 == 0 { others } else { id };
                tokio::spawn(async move {
                    let (_lock, _) = store.lock_egress(session).await.unwrap();
                    // What a write reads under its lock, as the session's linked hosts.
                    sqlx::query("select 1").execute(&db).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                })
            })
            .collect();
        tokio::time::timeout(Duration::from_secs(30), async {
            for write in writes {
                write.await.unwrap();
            }
        })
        .await
        .expect("every write lands");
    }
}
