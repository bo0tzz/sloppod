//! What sessions' lifecycle needs of autopilot (ADR 32): holding a session to a run and adopting one a run started.
//! The runs themselves are the runtime's `autopilot`.

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::{self, HELD};

/// The proposal kinds a run's standing approval covers.
const APPROVED_KINDS: [&str; 2] = ["github.pr.create", "github.stack.create"];

/// What a session started by a run needs to know of it.
#[derive(Debug, Clone)]
pub struct RunStart {
    pub id: Uuid,
    pub excluded_paths: Vec<String>,
}

/// Whether a session is held after its run ended (ADR 32): only the owner or the next run on the graph wakes it.
pub async fn held(db: &PgPool, session: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select exists (select 1 from sessions where id = $1 and {HELD})"
    )))
    .bind(session)
    .fetch_one(db)
    .await
}

/// How many times news about its own work (a pull request it opened, its proposal decided) wakes a held session, per
/// hold (ADR 32's note of 2026-12-10): enough for a conflict, a failed check and review findings, while a pull request
/// that keeps failing can't keep spending the account after the run's time.
pub const HELD_WAKES: i32 = 3;

/// Takes one of a held session's [`HELD_WAKES`] for news about its own work; whether there was one left. Counted on the
/// session's row of the run it's held to, so a later run that takes it over and holds it again starts afresh.
pub async fn take_held_wake(db: &PgPool, session: Uuid) -> sqlx::Result<bool> {
    let taken = sqlx::query(
        "update autopilot_run_sessions set held_wakes = held_wakes + 1 \
         where session_id = $1 and run_id = (select autopilot_run from sessions where id = $1) \
         and held_wakes < $2",
    )
    .bind(session)
    .bind(HELD_WAKES)
    .execute(db)
    .await?;
    Ok(taken.rows_affected() == 1)
}

/// Gives back a wake [`take_held_wake`] took, when waking the session failed, so a placement error doesn't use one up.
pub async fn give_back_held_wake(db: &PgPool, session: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update autopilot_run_sessions set held_wakes = held_wakes - 1 \
         where session_id = $1 and run_id = (select autopilot_run from sessions where id = $1) and held_wakes > 0",
    )
    .bind(session)
    .execute(db)
    .await?;
    Ok(())
}

/// Lets go of a held session: the owner woke it, so it's theirs again.
pub async fn release_held(db: &PgPool, session: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set autopilot_run = null where id = $1 \
         and autopilot_run in (select id from autopilot_runs where stopped_at is not null)",
    )
    .bind(session)
    .execute(db)
    .await?;
    Ok(())
}

/// Holds a session to a run, and records it among the run's: one it starts for `item`, or one it wakes. Gives the run
/// it was held to before.
pub async fn hold(
    db: &PgPool,
    run: Uuid,
    session: Uuid,
    item: Option<Uuid>,
    woken: bool,
) -> sqlx::Result<Option<Uuid>> {
    let mut tx = db.begin().await?;
    let before: Option<Uuid> =
        sqlx::query_scalar("select autopilot_run from sessions where id = $1 for update")
            .bind(session)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    sqlx::query("update sessions set autopilot_run = $2 where id = $1")
        .bind(session)
        .bind(run)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "insert into autopilot_run_sessions (run_id, session_id, item_id, woken) values ($1, $2, $3, $4) \
         on conflict do nothing",
    )
    .bind(run)
    .bind(session)
    .bind(item)
    .bind(woken)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(before)
}

/// Makes a session just started by a run the run's: it's held to it, and its pull requests and stacks are approved
/// once their review passes, with auto-merge, unless they touch the paths left out.
pub async fn adopt(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    run: &RunStart,
    item: Option<Uuid>,
) -> sqlx::Result<()> {
    hold(db, run.id, session, item, false).await?;
    for kind in APPROVED_KINDS {
        db::insert_standing_approval(
            db,
            db::NewStandingApproval {
                owner,
                kind,
                target: None,
                session_id: Some(session),
                edits: &json!({"auto_merge": true}),
                expires_at: None,
                excluded_paths: &run.excluded_paths,
            },
        )
        .await?;
    }
    Ok(())
}
