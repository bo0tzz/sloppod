//! What the authorizer admits of pushes to branches, shared by every replica (ADR 38): when each branch was last
//! pushed to (`branch_pushes`) and from which commits (`branch_push_sources`), and the pushes to heads of pull requests set to merge themselves that wait to be
//! rechecked (`push_rechecks`, #106). Repositories are keyed in lower case.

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

/// Locks `branch`'s row in `tx` until it ends, and gives its latest admission (0 if none).
pub async fn lock_rechecks(tx: &mut PgConnection, repo: &str, branch: &str) -> sqlx::Result<i64> {
    let latest = sqlx::query_scalar(
        "select latest from push_rechecks where repo = $1 and branch = $2 for update",
    )
    .bind(repo.to_lowercase())
    .bind(branch)
    .fetch_optional(tx)
    .await?;
    Ok(latest.unwrap_or_default())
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
