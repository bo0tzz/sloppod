//! What sessions' lifecycle needs of autopilot (ADR 32): holding a session to a run and adopting one a run started.
//! The runs themselves are the runtime's `autopilot`.

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::{self, HELD};

/// The proposal kinds a run's standing approval covers.
pub(crate) const APPROVED_KINDS: [&str; 2] = ["github.pr.create", "github.stack.create"];

/// What a session started by a run needs to know of it.
#[derive(Debug, Clone)]
pub struct RunStart {
    pub id: Uuid,
    pub excluded_paths: Vec<String>,
    /// Whether its sessions' pull requests and stacks are approved once their review passes.
    pub auto_approve: bool,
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

/// Counts an attempt to wake a held session for news about its own work (ADR 32's note of 2026-12-10) on its row of the
/// run it's held to, and gives that run; a wake whose placement then fails takes it back ([`unnote_held_wake`]). That
/// tells the controller's parking of held sessions that are up to leave it to park as for news. A later run that holds
/// it again has a row of its own. `None` for one no longer held, or held without being one of the run's (its digest session, which
/// isn't woken so).
pub async fn note_held_wake(db: &PgPool, session: Uuid) -> sqlx::Result<Option<Uuid>> {
    // Held in the same statement, so a run that takes the session over meanwhile, whose own wake brings it up, isn't
    // counted on.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "update autopilot_run_sessions set held_wakes = held_wakes + 1 \
         where session_id = $1 \
         and run_id = (select autopilot_run from sessions where id = $1 and {HELD}) \
         returning run_id"
    )))
    .bind(session)
    .fetch_optional(db)
    .await
}

/// Takes back a wake [`note_held_wake`] counted on `run`'s row, whose placement failed: the session is parked again.
pub async fn unnote_held_wake(db: &PgPool, session: Uuid, run: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update autopilot_run_sessions set held_wakes = held_wakes - 1 \
         where session_id = $1 and run_id = $2 and held_wakes > 0",
    )
    .bind(session)
    .bind(run)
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

/// Makes a session just started by a run the run's: it's held to it, and, unless the run doesn't approve them
/// (`auto_approve`), its pull requests and stacks are approved once their review passes, with auto-merge, unless they
/// touch the paths left out.
pub async fn adopt(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    run: &RunStart,
    item: Option<Uuid>,
) -> sqlx::Result<()> {
    hold(db, run.id, session, item, false).await?;
    if run.auto_approve {
        approve(db, owner, session, run).await?;
    }
    Ok(())
}

async fn approve(db: &PgPool, owner: &str, session: Uuid, run: &RunStart) -> sqlx::Result<()> {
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

/// Whether a session's standing approvals of the kinds a run approves apply: not while it's held to a run that doesn't
/// approve them, whoever made them.
pub async fn approving(db: &PgPool, session: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select coalesce((select r.auto_approve from sessions s join autopilot_runs r on r.id = s.autopilot_run \
           where s.id = $1), true)",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

/// Gives a session a run that approves has just woken the approval [`adopt`] would have, when it never had one of those
/// kinds: it was started by a run that didn't approve. One that was revoked stays revoked.
pub async fn approve_woken(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    run: &RunStart,
) -> sqlx::Result<()> {
    if !run.auto_approve {
        return Ok(());
    }
    let had: bool = sqlx::query_scalar(
        "select exists (select 1 from standing_approvals where session_id = $1 and kind = any($2))",
    )
    .bind(session)
    .bind(&APPROVED_KINDS[..])
    .fetch_one(db)
    .await?;
    if !had {
        approve(db, owner, session, run).await?;
    }
    Ok(())
}
