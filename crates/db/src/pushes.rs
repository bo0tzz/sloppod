//! What the authorizer admits of pushes to branches, shared by every replica (ADR 38): when each branch was last
//! pushed to (`branch_pushes`) and from which commits (`branch_push_sources`), and the pushes to heads of pull requests set to merge themselves that wait to be
//! rechecked (`push_rechecks`, #106), with what another replica needs to resume a recheck whose replica is gone. Repositories are keyed in lower case.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::types::Json;
use sqlx::{PgConnection, PgPool};

/// The source recorded for a push whose commit isn't known: one a replica from before sources were recorded let
/// through, kept when a later push replaces it as the branch's latest. No commit's id is empty.
const UNKNOWN_SOURCE: &str = "";

/// Records that a push to `branch` from the commit `from` is let through now. If the branch's latest push has no
/// source (see [`UNKNOWN_SOURCE`]), it's kept as one of unknown source, since this push replaces it as the latest.
/// [`purge_sources`] drops old ones.
pub async fn admit_push(db: &PgPool, repo: &str, branch: &str, from: &str) -> sqlx::Result<()> {
    let repo = repo.to_lowercase();
    let mut tx = db.begin().await?;
    // The branch's row is locked before its latest push is read, so a push admitted alongside (by a replica that
    // doesn't record sources) is either read below or lands after this one; neither is lost. The row is made first,
    // at a time no settle window reaches, so there is one to lock.
    sqlx::query(
        "insert into branch_pushes (repo, branch, admitted_at) values ($1, $2, '-infinity') \
         on conflict (repo, branch) do nothing",
    )
    .bind(&repo)
    .bind(branch)
    .execute(&mut *tx)
    .await?;
    sqlx::query("select 1 from branch_pushes where repo = $1 and branch = $2 for update")
        .bind(&repo)
        .bind(branch)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "with now as (select clock_timestamp() as at), \
         unknown as (insert into branch_push_sources (repo, branch, from_sha, admitted_at) \
           select p.repo, p.branch, $4, p.admitted_at from branch_pushes p where p.repo = $1 and p.branch = $2 \
           and p.admitted_at >= (select at from now) - interval '1 day' \
           and not exists (select 1 from branch_push_sources s where s.repo = p.repo and s.branch = p.branch \
             and s.admitted_at = p.admitted_at) \
           on conflict (repo, branch, from_sha) \
           do update set admitted_at = greatest(branch_push_sources.admitted_at, excluded.admitted_at)), \
         latest as (insert into branch_pushes (repo, branch, admitted_at) select $1, $2, at from now \
           on conflict (repo, branch) do update set admitted_at = excluded.admitted_at) \
         insert into branch_push_sources (repo, branch, from_sha, admitted_at) \
           select $1, $2, $3, at from now \
           on conflict (repo, branch, from_sha) do update set admitted_at = excluded.admitted_at",
    )
    .bind(&repo)
    .bind(branch)
    // git reads object ids in either case; GitHub gives them in lower case.
    .bind(from.to_ascii_lowercase())
    .bind(UNKNOWN_SOURCE)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Forgets which commits pushes were sent from, a day after they were let through: nothing asks about pushes that
/// long ago. Run every so often, apart from admitting pushes, so they don't wait on it.
pub async fn purge_sources(db: &PgPool) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "delete from branch_push_sources where admitted_at < clock_timestamp() - interval '1 day'",
    )
    .execute(db)
    .await?
    .rows_affected())
}

/// Now, on the database's clock, which [`admit_push`] records with.
pub async fn now(db: &PgPool) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(db)
        .await
}

/// The first of `branches` a push was let through to since `settle` before `since`.
pub async fn pushed_since(
    db: &PgPool,
    repo: &str,
    branches: &[&str],
    since: DateTime<Utc>,
    settle: Duration,
) -> sqlx::Result<Option<String>> {
    let pushed: Vec<String> = sqlx::query_scalar(
        "select branch from branch_pushes where repo = $1 and branch = any($2) \
         and admitted_at >= $3 - make_interval(secs => $4)",
    )
    .bind(repo.to_lowercase())
    .bind(branches)
    .bind(since)
    .bind(settle.as_secs_f64())
    .fetch_all(db)
    .await?;
    Ok(branches
        .iter()
        .find(|branch| pushed.iter().any(|p| p == *branch))
        .map(|branch| (*branch).to_owned()))
}

/// When a push was last let through since `since` to a branch of `session`'s: its session branch `session_branch` or
/// one named after it, in any repository, or a branch the board has posted for it (one it names itself, or is granted).
pub async fn session_pushed_since(
    db: &PgPool,
    session: uuid::Uuid,
    session_branch: &str,
    since: DateTime<Utc>,
) -> sqlx::Result<Option<DateTime<Utc>>> {
    sqlx::query_scalar(
        "select max(p.admitted_at) from branch_pushes p where p.admitted_at >= $3 \
         and (p.branch = $2 or starts_with(p.branch, $2 || '-') \
           or exists (select 1 from board_posts b where b.session_id = $1 and b.kind = 'branch' \
             and lower(b.repo) = p.repo and b.branch = p.branch))",
    )
    .bind(session)
    .bind(session_branch)
    .bind(since)
    .fetch_one(db)
    .await
}

/// The first of `layers`, each a branch and a commit, that a push from that commit was let through to since `settle`
/// before `since`. git applies a push only while its branch is still at the commit it was sent from, so these are the
/// only pushes that can still land on a branch at that commit. Pushes whose commit isn't known count too (a replica
/// from before sources were recorded let them through): the branch's latest without a source, and earlier ones kept as
/// [`UNKNOWN_SOURCE`].
pub async fn pushed_from(
    db: &PgPool,
    repo: &str,
    layers: &[(&str, &str)],
    since: DateTime<Utc>,
    settle: Duration,
) -> sqlx::Result<Option<String>> {
    let (branches, shas): (Vec<&str>, Vec<String>) = layers
        .iter()
        .map(|(branch, sha)| (*branch, sha.to_ascii_lowercase()))
        .unzip();
    sqlx::query_scalar(
        "with start as (select $4 - make_interval(secs => $5) as at) \
         select l.branch from unnest($2::text[], $3::text[]) with ordinality as l(branch, sha, n) \
         where exists (select 1 from branch_push_sources where repo = $1 and branch = l.branch \
           and from_sha in (l.sha, $6) and admitted_at >= (select at from start)) \
         or exists (select 1 from branch_pushes p where p.repo = $1 and p.branch = l.branch \
           and p.admitted_at >= (select at from start) \
           and not exists (select 1 from branch_push_sources s where s.repo = p.repo and s.branch = p.branch \
             and s.admitted_at = p.admitted_at)) \
         order by l.n limit 1",
    )
    .bind(repo.to_lowercase())
    .bind(&branches)
    .bind(&shas)
    .bind(since)
    .bind(settle.as_secs_f64())
    .bind(UNKNOWN_SOURCE)
    .fetch_optional(db)
    .await
}

/// A branch's pull requests waiting to have auto-merge turned back on, with the fingerprint each was reviewed with.
pub type Waiting = BTreeMap<u64, String>;

/// Admits a push to `branch` in `tx`, which holds the branch's row until it ends: a new admission number, the latest
/// from now on, and the pull requests already waiting. Those are the push's to recheck from now on, whether the recheck
/// they waited on is still to come or died with its replica: either way, auto-merge only goes back on for a pull request
/// whose change is still the one that was reviewed.
pub async fn admit_recheck(
    tx: &mut PgConnection,
    repo: &str,
    branch: &str,
) -> sqlx::Result<(i64, Waiting)> {
    let (latest, Json(pulls)): (i64, Json<Waiting>) = sqlx::query_as(
        "insert into push_rechecks (repo, branch, latest) values ($1, $2, nextval('push_admissions')) \
         on conflict (repo, branch) do update set latest = excluded.latest returning latest, pulls",
    )
    .bind(repo.to_lowercase())
    .bind(branch)
    .fetch_one(tx)
    .await?;
    Ok((latest, pulls))
}

/// Locks `branch`'s row in `tx` until it ends, and gives its latest admission (0 if none) and the pull requests waiting.
pub async fn lock_rechecks(
    tx: &mut PgConnection,
    repo: &str,
    branch: &str,
) -> sqlx::Result<(i64, Waiting)> {
    let row: Option<(i64, Json<Waiting>)> = sqlx::query_as(
        "select latest, pulls from push_rechecks where repo = $1 and branch = $2 for update",
    )
    .bind(repo.to_lowercase())
    .bind(branch)
    .fetch_optional(tx)
    .await?;
    Ok(row
        .map(|(latest, Json(pulls))| (latest, pulls))
        .unwrap_or_default())
}

/// The latest admission to `branch` committed (0 if none).
pub async fn latest_admission(db: &PgPool, repo: &str, branch: &str) -> sqlx::Result<i64> {
    let latest =
        sqlx::query_scalar("select latest from push_rechecks where repo = $1 and branch = $2")
            .bind(repo.to_lowercase())
            .bind(branch)
            .fetch_optional(db)
            .await?;
    Ok(latest.unwrap_or_default())
}

/// Sets the pull requests waiting on `branch`, whose row `tx` holds.
pub async fn set_waiting(
    tx: &mut PgConnection,
    repo: &str,
    branch: &str,
    pulls: &Waiting,
) -> sqlx::Result<()> {
    sqlx::query("update push_rechecks set pulls = $3 where repo = $1 and branch = $2")
        .bind(repo.to_lowercase())
        .bind(branch)
        .bind(Json(pulls))
        .execute(tx)
        .await?;
    Ok(())
}

/// What a push's recheck needs besides its branch's row, so another replica can resume it ([`resume_rechecks`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Pusher {
    pub session: uuid::Uuid,
    pub owner: String,
    /// The owner's GitHub token the session pushed with, by id, or none for the GitHub App.
    pub credential: Option<String>,
    /// The commit the push sets the branch to.
    pub sha: String,
}

/// Sets the pull requests waiting on `branch`, whose row `tx` holds, to be rechecked after admission `admission`, the
/// push `pusher` made, by the replica `by`.
pub async fn set_recheck(
    tx: &mut PgConnection,
    repo: &str,
    branch: &str,
    pulls: &Waiting,
    admission: i64,
    pusher: &Pusher,
    by: uuid::Uuid,
) -> sqlx::Result<()> {
    sqlx::query(
        "update push_rechecks set pulls = $3, recheck_admission = $4, session_id = $5, owner = $6, credential = $7, \
         sha = $8, rechecked_by = $9 where repo = $1 and branch = $2",
    )
    .bind(repo.to_lowercase())
    .bind(branch)
    .bind(Json(pulls))
    .bind(admission)
    .bind(pusher.session)
    .bind(&pusher.owner)
    .bind(&pusher.credential)
    .bind(&pusher.sha)
    .bind(by)
    .execute(tx)
    .await?;
    Ok(())
}

/// A push's recheck taken over from a replica that's gone.
#[derive(Debug, Clone, PartialEq)]
pub struct Resumed {
    /// In lower case, as rows key it.
    pub repo: String,
    pub branch: String,
    pub admission: i64,
    pub pulls: Waiting,
    pub pusher: Pusher,
}

/// Takes over, for the replica `by`, the rechecks whose replica is gone (dead or deregistered, ADR 38): those of a
/// branch's latest admission that still have pull requests waiting. A row being admitted to or held is left for the
/// next time. The update marks each as `by`'s, so one replica takes it.
pub async fn resume_rechecks(db: &PgPool, by: uuid::Uuid) -> sqlx::Result<Vec<Resumed>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        repo: String,
        branch: String,
        latest: i64,
        pulls: Json<Waiting>,
        session_id: uuid::Uuid,
        owner: String,
        credential: Option<String>,
        sha: String,
    }
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update push_rechecks p set rechecked_by = $1 from ( \
           select repo, branch from push_rechecks where pulls <> '{{}}' and recheck_admission = latest \
           and session_id is not null and owner is not null and sha is not null and {} \
           for update skip locked) gone \
         where p.repo = gone.repo and p.branch = gone.branch \
         returning p.repo, p.branch, p.latest, p.pulls, p.session_id, p.owner, p.credential, p.sha",
        crate::replicas::lapsed("rechecked_by", "$2")
    )))
    .bind(by)
    .bind(crate::replicas::DEAD_AFTER.as_secs_f64())
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Resumed {
            repo: row.repo,
            branch: row.branch,
            admission: row.latest,
            pulls: row.pulls.0,
            pusher: Pusher {
                session: row.session_id,
                owner: row.owner,
                credential: row.credential,
                sha: row.sha,
            },
        })
        .collect())
}

/// Gives up the recheck of admission `admission` to `branch`, which couldn't run: no replica resumes it, and its pull
/// requests stay waiting for the branch's next push. Says whether this call gave it up: not if it was given up, or
/// finished, already, or a later push was admitted.
pub async fn give_up_recheck(
    db: &PgPool,
    repo: &str,
    branch: &str,
    admission: i64,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "update push_rechecks set recheck_admission = null where repo = $1 and branch = $2 and latest = $3 \
         and recheck_admission = $3 and pulls <> '{}'",
    )
    .bind(repo.to_lowercase())
    .bind(branch)
    .bind(admission)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}
