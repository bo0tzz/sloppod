//! What the home page's dashboard reads (#137): the user's last visit, and what happened across their sessions since.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{AssertSqlSafe, FromRow, PgPool};
use uuid::Uuid;

use crate::db::{PROPOSAL_COLUMNS, ProposalRow};

/// How long the user has to be away for their next visit to start a new one: seen again within it, they're still on
/// the visit they were on, so going to a session and back doesn't empty "since you were last here".
pub const VISIT_GAP_MINUTES: i32 = 30;

/// The user is here now: keeps when they were seen, and returns when their visit before this one ended, which starts
/// over once they've been away for [`VISIT_GAP_MINUTES`]. `None` before they had a visit before this one.
pub async fn seen(db: &PgPool, owner: &str) -> sqlx::Result<Option<DateTime<Utc>>> {
    sqlx::query_scalar(
        "insert into user_settings (owner, seen_at) values ($1, now()) \
         on conflict (owner) do update set \
           last_visit_at = case when user_settings.seen_at < now() - make_interval(mins => $2) \
             then user_settings.seen_at else user_settings.last_visit_at end, \
           seen_at = now() \
         returning last_visit_at",
    )
    .bind(owner)
    .bind(VISIT_GAP_MINUTES)
    .fetch_one(db)
    .await
}

/// When the user's last visit ended, as [`seen`] last kept it.
pub async fn last_visit(db: &PgPool, owner: &str) -> sqlx::Result<Option<DateTime<Utc>>> {
    let row: Option<(Option<DateTime<Utc>>,)> =
        sqlx::query_as("select last_visit_at from user_settings where owner = $1")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    Ok(row.and_then(|(at,)| at))
}

/// Keeps that a session failed: a turn that failed, or an agent that failed to start or exited.
pub async fn record_failure(
    db: &PgPool,
    session: Uuid,
    title: &str,
    description: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("insert into session_failures (session_id, title, description) values ($1, $2, $3)")
        .bind(session)
        .bind(title)
        .bind(description)
        .execute(db)
        .await
        .map(|_| ())
}

/// The owner's work sessions, as the dashboard counts them: not deleted, and not reviewers or utility sessions.
const OWNED: &str =
    "select id from sessions where owner = $1 and kind = 'work' and deleted_at is null";

/// The owner's proposals the dashboard shows: those still to be decided (in review, sent back, or pending), those that
/// failed in the last week that their session hasn't followed with another proposal and whose pull request (`repo` and
/// `number` in the payload, as a merge's has) its watch hasn't seen merged or closed since, whose session hasn't
/// settled since (the failure woke it, so settling again means it dealt with it; `last_settled_at` keeps that through
/// later wakes) and isn't archived, and those carried out since `since`. Oldest first. With `only`, only those of these
/// sessions.
pub async fn proposals(
    db: &PgPool,
    owner: &str,
    since: DateTime<Utc>,
    only: Option<&[Uuid]>,
) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals p where session_id in ({OWNED}) and ( \
           status in ('in_review', 'changes_requested', 'pending') \
           or (status = 'failed' and decided_at > now() - interval '7 days' \
               and not exists (select 1 from proposals later where later.session_id = p.session_id \
                               and later.created_at > p.created_at) \
               and not exists (select 1 from pull_watches w where w.repo = lower(p.payload->>'repo') \
                               and w.number::text = p.payload->>'number' and w.updated_at > p.decided_at \
                               and upper(w.observed->>'state') in ('MERGED', 'CLOSED')) \
               and not exists (select 1 from sessions s where s.id = p.session_id \
                               and (s.archived_at is not null or s.last_settled_at > p.decided_at))) \
           or (status = 'executed' and decided_at > $2)) and ($3::uuid[] is null or session_id = any($3)) \
         order by created_at"
    )))
    .bind(owner)
    .bind(since)
    .bind(only)
    .fetch_all(db)
    .await
    .map(crate::db::readable_rows)
}

/// A proposal's latest review round (ADR 24): its verdict, absent while it runs, and summary.
#[derive(Debug, Clone, FromRow)]
pub struct LatestReview {
    pub proposal_id: Uuid,
    pub round: i32,
    pub verdict: Option<String>,
    pub summary: Option<String>,
}

pub async fn latest_reviews(db: &PgPool, proposals: &[Uuid]) -> sqlx::Result<Vec<LatestReview>> {
    sqlx::query_as(
        "select distinct on (proposal_id) proposal_id, round, verdict, summary from reviews \
         where proposal_id = any($1) order by proposal_id, round desc",
    )
    .bind(proposals)
    .fetch_all(db)
    .await
}

/// A question an agent asked with `ask_user` that the user hasn't answered.
#[derive(Debug, Clone, FromRow)]
pub struct OpenQuestion {
    pub id: Uuid,
    pub session_id: Uuid,
    pub questions: Value,
    pub created_at: DateTime<Utc>,
}

/// The owner's open questions, oldest first; with `only`, those of these sessions.
pub async fn open_questions(
    db: &PgPool,
    owner: &str,
    only: Option<&[Uuid]>,
) -> sqlx::Result<Vec<OpenQuestion>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select id, session_id, questions, created_at from session_questions \
         where session_id in ({OWNED}) and ($2::uuid[] is null or session_id = any($2)) order by created_at"
    )))
    .bind(owner)
    .bind(only)
    .fetch_all(db)
    .await
}

/// A session's latest failure since the dashboard's anchor, and how many it had since.
#[derive(Debug, Clone, FromRow)]
pub struct Failure {
    pub session_id: Uuid,
    pub title: String,
    pub description: Option<String>,
    pub at: DateTime<Utc>,
    pub count: i64,
}

/// The owner's sessions' latest failures since `since`; with `only`, those of these sessions.
pub async fn failures(
    db: &PgPool,
    owner: &str,
    since: DateTime<Utc>,
    only: Option<&[Uuid]>,
) -> sqlx::Result<Vec<Failure>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select distinct on (session_id) session_id, title, description, at, \
           count(*) over (partition by session_id) as count \
         from session_failures where session_id in ({OWNED}) and at > $2 \
           and ($3::uuid[] is null or session_id = any($3)) \
         order by session_id, at desc"
    )))
    .bind(owner)
    .bind(since)
    .bind(only)
    .fetch_all(db)
    .await
}

/// The pull requests the runtime opened for sessions, from their carried-out proposals: a pull request's, and each of a
/// stack's, with the session, the lowercased repository, the number, the title and the URL.
const OPENED: &str = "opened as ( \
    select p.session_id, lower(p.payload->>'repo') as repo, (p.result->>'number')::bigint as number, \
      p.payload->>'title' as title, p.result->>'url' as url \
    from proposals p where p.kind = 'github.pr.create' and p.status = 'executed' and p.result ? 'number' \
    union all \
    select p.session_id, lower(p.payload->>'repo'), (pull->>'number')::bigint, \
      p.payload->'pull_requests'->((n - 1)::int)->>'title', pull->>'url' \
    from proposals p, jsonb_array_elements(p.result->'pull_requests') with ordinality as layer(pull, n) \
    where p.kind = 'github.stack.create' and p.status = 'executed' and pull ? 'number')";

/// A pull request the runtime opened for one of the owner's sessions that it saw merged.
#[derive(Debug, Clone, FromRow)]
pub struct Merged {
    pub session_id: Uuid,
    pub repo: String,
    pub number: i64,
    pub title: Option<String>,
    pub url: Option<String>,
    pub at: DateTime<Utc>,
}

/// The pull requests of the owner's sessions seen merged since `since`, newest first; with `only`, those of these
/// sessions.
pub async fn merged(
    db: &PgPool,
    owner: &str,
    since: DateTime<Utc>,
    only: Option<&[Uuid]>,
) -> sqlx::Result<Vec<Merged>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with {OPENED} \
         select o.session_id, o.repo, o.number, o.title, o.url, w.updated_at as at from opened o \
         join pull_watches w on w.repo = o.repo and w.number = o.number \
         where o.session_id in ({OWNED}) and upper(w.observed->>'state') = 'MERGED' and w.updated_at > $2 \
           and ($3::uuid[] is null or o.session_id = any($3)) \
         order by w.updated_at desc"
    )))
    .bind(owner)
    .bind(since)
    .bind(only)
    .fetch_all(db)
    .await
}

/// A pull request the runtime opened for a session, and its state as last seen (`OPEN`, `MERGED`, `CLOSED`), if it
/// was watched.
#[derive(Debug, Clone, FromRow)]
pub struct Opened {
    pub session_id: Uuid,
    pub repo: String,
    pub number: i64,
    pub title: Option<String>,
    pub url: Option<String>,
    pub state: Option<String>,
}

/// The pull requests the runtime opened for `sessions`, in the order they were opened.
pub async fn opened(db: &PgPool, sessions: &[Uuid]) -> sqlx::Result<Vec<Opened>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with {OPENED} \
         select o.session_id, o.repo, o.number, o.title, o.url, upper(w.observed->>'state') as state from opened o \
         left join pull_watches w on w.repo = o.repo and w.number = o.number \
         where o.session_id = any($1) order by o.repo, o.number"
    )))
    .bind(sessions)
    .fetch_all(db)
    .await
}

/// A work item of the owner's, for the dashboard: one handed back unfinished, or one done.
#[derive(Debug, Clone, FromRow)]
pub struct DashboardItem {
    pub id: Uuid,
    pub graph_id: Uuid,
    pub graph: String,
    pub title: String,
    /// The wrap-up (`work::WrapUp`) on an unfinished one.
    pub wrapped_up: Option<Value>,
    /// When it was done.
    pub settled_at: Option<DateTime<Utc>>,
}

/// The owner's items handed back unfinished since `since` (ADR 32), most recent first; with `only`, those handed back
/// by these sessions.
pub async fn unfinished(
    db: &PgPool,
    owner: &str,
    since: DateTime<Utc>,
    only: Option<&[Uuid]>,
) -> sqlx::Result<Vec<DashboardItem>> {
    sqlx::query_as(
        "select i.id, i.graph_id, g.name as graph, i.title, i.wrapped_up, i.settled_at from work_items i \
         join work_graphs g on g.id = i.graph_id \
         where g.owner = $1 and i.wrapped_up is not null and i.state in ('open', 'active') \
           and (i.wrapped_up->>'at')::timestamptz > $2 \
           and ($3::uuid[] is null or i.wrapped_up->>'session_id' = any($3::uuid[]::text[])) \
         order by (i.wrapped_up->>'at')::timestamptz desc",
    )
    .bind(owner)
    .bind(since)
    .bind(only)
    .fetch_all(db)
    .await
}

/// The owner's items done since `since`, most recent first; with `only`, these items.
pub async fn done_items(
    db: &PgPool,
    owner: &str,
    since: DateTime<Utc>,
    only: Option<&[Uuid]>,
) -> sqlx::Result<Vec<DashboardItem>> {
    sqlx::query_as(
        "select i.id, i.graph_id, g.name as graph, i.title, i.wrapped_up, i.settled_at from work_items i \
         join work_graphs g on g.id = i.graph_id \
         where g.owner = $1 and i.state = 'done' and i.settled_at > $2 \
           and ($3::uuid[] is null or i.id = any($3)) \
         order by i.settled_at desc",
    )
    .bind(owner)
    .bind(since)
    .bind(only)
    .fetch_all(db)
    .await
}

/// What a session's agent last said of its work, in its own words.
#[derive(Debug, Clone, FromRow)]
pub struct Summary {
    pub session_id: Uuid,
    pub text: String,
    /// `finish` (`finish_session`'s summary), `report` (a sub-session's `report_done`) or `status` (`set_status`).
    pub source: String,
    pub at: Option<DateTime<Utc>>,
}

/// Each of `sessions`' own word on its work: its declaration that it's done, else its latest report to its parent,
/// else its status line. A session with none of them is left out.
pub async fn summaries(db: &PgPool, sessions: &[Uuid]) -> sqlx::Result<Vec<Summary>> {
    sqlx::query_as(
        "select s.id as session_id, \
           coalesce(s.finish_summary, r.summary, s.status) as text, \
           case when s.finish_summary is not null then 'finish' when r.summary is not null then 'report' \
             else 'status' end as source, \
           case when s.finish_summary is not null then s.finished_at when r.summary is not null then r.created_at \
             else s.status_at end as at \
         from sessions s \
         left join lateral (select payload->>'summary' as summary, created_at from proposals \
           where session_id = s.id and kind = 'sloppod.session.report' order by created_at desc limit 1) r on true \
         where s.id = any($1) and coalesce(s.finish_summary, r.summary, s.status) is not null",
    )
    .bind(sessions)
    .fetch_all(db)
    .await
}
