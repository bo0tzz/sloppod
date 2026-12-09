//! What the authorizer admits of pushes to branches, shared by every replica (ADR 38): when each branch was last
//! pushed to (`branch_pushes`), and the pushes to heads of pull requests set to merge themselves that wait to be
//! rechecked (`push_rechecks`, #106). Repositories are keyed in lower case.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use uuid::Uuid;

use crate::replicas::{DEAD_AFTER, lapsed};

/// Records that a push to `branch` is let through now.
pub async fn admit_push(db: &PgPool, repo: &str, branch: &str) -> sqlx::Result<()> {
    sqlx::query(
        "insert into branch_pushes (repo, branch, admitted_at) values ($1, $2, clock_timestamp()) \
         on conflict (repo, branch) do update set admitted_at = excluded.admitted_at",
    )
    .bind(repo.to_lowercase())
    .bind(branch)
    .execute(db)
    .await?;
    Ok(())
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

/// A branch's pull requests waiting to have auto-merge turned back on, with the fingerprint each was reviewed with.
pub type Waiting = BTreeMap<u64, String>;

/// Admits a push to `branch` in `tx`, which holds the branch's row until it ends: a new admission number, the latest
/// from now on, and the pull requests already waiting.
pub async fn admit_recheck(
    tx: &mut PgConnection,
    repo: &str,
    branch: &str,
) -> sqlx::Result<(i64, Waiting)> {
    // Pull requests whose recheck died with its replica aren't inherited: nothing would turn auto-merge back on for
    // them but this push's recheck, after GitHub found nothing to turn off, which a later push can't vouch for.
    let (latest, Json(pulls)): (i64, Json<Waiting>) = sqlx::query_as(AssertSqlSafe(format!(
        "insert into push_rechecks (repo, branch, latest) values ($1, $2, nextval('push_admissions')) \
         on conflict (repo, branch) do update set latest = excluded.latest, \
         pulls = case when {} then '{{}}'::jsonb else push_rechecks.pulls end \
         returning latest, pulls",
        lapsed("push_rechecks.recheck_by", "$3")
    )))
    .bind(repo.to_lowercase())
    .bind(branch)
    .bind(DEAD_AFTER.as_secs_f64())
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

/// Sets the pull requests waiting on `branch`, whose row `tx` holds, for `recheck_by`'s recheck to turn auto-merge back
/// on for.
pub async fn set_waiting(
    tx: &mut PgConnection,
    repo: &str,
    branch: &str,
    pulls: &Waiting,
    recheck_by: Uuid,
) -> sqlx::Result<()> {
    sqlx::query(
        "update push_rechecks set pulls = $3, recheck_by = case when $3 = '{}'::jsonb then null else $4 end \
         where repo = $1 and branch = $2",
    )
    .bind(repo.to_lowercase())
    .bind(branch)
    .bind(Json(pulls))
    .bind(recheck_by)
    .execute(tx)
    .await?;
    Ok(())
}
