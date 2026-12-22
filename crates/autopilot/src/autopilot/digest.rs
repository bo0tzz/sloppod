//! The digest of an autopilot run (#137): one session, started in the margin of the run's last window, that reads what
//! its sessions did and writes a short overview of what the run landed, grouped by what it does for the user, then
//! what the dashboard's list of it can't say: pull requests that conflict or overlap,
//! patterns across sessions, an order for the morning, and the graph changes it proposes. The list stays the source of
//! truth; the digest sits at the top of the run's view and links into it.
//!
//! Like a run's groomer it isn't one of the run's sessions: it holds no slot and has no standing approval. Past the
//! run's end it's held to the run as they are ([`hold_past_end`]), unless the usage limit stopped it until then or
//! later: the limit's reset carries it on, and the digest is written just after it.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{DRAIN, Launch, RUN_COLUMNS, Repos, Run, launch, run_sessions, settings};
use crate::AppState;
use sloppod_base::api_error::{ApiError, ErrorKind, failure_message};
use sloppod_base::locks::LOCKS;

/// How long before its end a draining run starts its digest session at the latest, when its sessions haven't all given
/// up their slots by then.
pub const LEAD: Duration = Duration::minutes(10);

/// How long after a run stopped early its digest can still start: a runtime that was down for longer leaves it out.
const LATE: Duration = Duration::hours(1);

/// The longest digest, in characters: it's read above a list, not as a report.
const LIMIT: usize = 20_000;

/// The digest session's tool.
pub const WRITE: &str = "write_digest";

/// What a run's view and digest cover: the sessions it started or woke, its groomer and its digest session, and the
/// items it started sessions for.
#[derive(Debug, Default)]
pub struct Scope {
    pub sessions: Vec<Uuid>,
    pub items: Vec<Uuid>,
}

pub async fn scope(db: &PgPool, run: &Run) -> sqlx::Result<Scope> {
    let rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "select session_id, item_id from autopilot_run_sessions where run_id = $1 order by added_at, session_id",
    )
    .bind(run.id)
    .fetch_all(db)
    .await?;
    let mut scope = Scope::default();
    for id in rows
        .iter()
        .map(|(session, _)| *session)
        .chain(run.groomer)
        .chain(run.digest_session)
    {
        if !scope.sessions.contains(&id) {
            scope.sessions.push(id);
        }
    }
    for item in rows.iter().filter_map(|(_, item)| *item) {
        if !scope.items.contains(&item) {
            scope.items.push(item);
        }
    }
    Ok(scope)
}

/// The runs whose digest is due: on a graph that has them on, with sessions to write about, none started or tried
/// yet, and time left before the run's end. A run going is due once it drains and its sessions have given up their
/// slots, or [`LEAD`] before its end; one that stopped early (its last window spent, stuck, or its target done) right
/// away. A run the owner stopped has none: they're there.
pub async fn due(db: &PgPool, only: Option<Uuid>) -> sqlx::Result<Vec<Run>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {RUN_COLUMNS} from autopilot_runs where id in ( \
           select r.id from autopilot_runs r join autopilot_settings s on s.graph_id = r.graph_id \
           where s.digest and r.digest_session is null and r.digest_error is null and r.ends_at > now() \
             and r.stop_reason is distinct from 'stopped' \
             and exists (select 1 from autopilot_run_sessions where run_id = r.id) \
             and (r.stopped_at > now() - $3 \
               or (r.stopped_at is null and r.ends_at - $1 <= now() \
                 and (r.ends_at - $2 <= now() or not exists (select 1 from sessions x where x.autopilot_run = r.id \
                   and x.deleted_at is null and x.phase not in ('parked', 'stopped')))))) \
           and ($4::uuid is null or id = $4) \
         order by started_at"
    )))
    .bind(DRAIN)
    .bind(LEAD)
    .bind(LATE)
    .bind(only)
    .fetch_all(db)
    .await
}

/// Starts the digest sessions that are due, each under its run's lock, so the owner's stop and other passes wait for it
/// and it sees what they did. One that fails to start is recorded on its run and not tried again, unless GitHub failed to
/// list the App's repositories: that one is let go, and a later pass tries again while it's due.
pub async fn start_due(state: &AppState) {
    let runs = match due(&state.db, None).await {
        Ok(runs) => runs,
        Err(e) => {
            tracing::warn!(error = %e, "listing autopilot runs whose digest is due");
            return;
        }
    };
    for run in runs {
        let _run = match super::lock_run(&LOCKS, &state.db, run.id).await {
            Ok(held) => held,
            Err(e) => {
                tracing::warn!(run = %run.id, error = %e, "locking an autopilot run");
                continue;
            }
        };
        let run = match due(&state.db, Some(run.id)).await {
            Ok(mut still) if !still.is_empty() => still.remove(0),
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!(run = %run.id, error = %e, "checking an autopilot run's digest is still due");
                continue;
            }
        };
        let id = Uuid::new_v4();
        match start(state, &run, id).await {
            Ok(true) => {
                tracing::info!(run = %run.id, session = %id, "started an autopilot run's digest")
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(run = %run.id, error = %format!("{e:#}"), "starting an autopilot run's digest");
                // GitHub failing to list the App's repositories passes: the next pass tries again while it's due.
                if e.downcast_ref::<ApiError>()
                    .is_some_and(|e| e.kind == ErrorKind::Upstream)
                {
                    if let Err(e) = release(&state.db, run.id, id).await {
                        tracing::warn!(run = %run.id, error = %e, "letting go of a run's digest to try again");
                    }
                } else if let Err(e) = failed(&state.db, run.id, id, &format!("{e:#}")).await {
                    tracing::warn!(run = %run.id, error = %e, "recording that a run's digest didn't start");
                }
            }
        }
    }
}

/// Lets go of `session` as the digest session of `run`, which didn't start, so a later pass starts the digest again.
pub async fn release(db: &PgPool, run: Uuid, session: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update autopilot_runs set digest_session = null where id = $1 and digest_session = $2",
    )
    .bind(run)
    .bind(session)
    .execute(db)
    .await?;
    Ok(())
}

/// Records that the digest of `run` didn't start, and lets go of `session` if it was recorded as its digest session,
/// in one: nothing can take the digest in between.
pub async fn failed(db: &PgPool, run: Uuid, session: Uuid, error: &str) -> sqlx::Result<()> {
    sqlx::query(
        "update autopilot_runs set digest_error = $3, digest_session = null \
         where id = $1 and (digest_session is null or digest_session = $2)",
    )
    .bind(run)
    .bind(session)
    .bind(error)
    .execute(db)
    .await?;
    Ok(())
}

/// A session of the run, as its digest session is told of it.
#[derive(Debug, Clone, Default)]
pub struct Reported {
    pub id: Uuid,
    pub title: String,
    pub item: Option<(Uuid, String)>,
    pub woken: bool,
    pub phase: String,
    pub wrapped_up: bool,
    pub summary: Option<String>,
    /// `owner/repo#n "title" (STATE) url`
    pub pulls: Vec<String>,
    pub failure: Option<String>,
}

/// What the digest session is told of the run.
#[derive(Debug, Clone)]
pub struct Report {
    pub run: Uuid,
    pub graph: String,
    pub graph_id: Uuid,
    pub started_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub stop_reason: Option<String>,
    pub sessions: Vec<Reported>,
    /// The resets of its limits the account still holds as the run ends: how many, and when those listed with an
    /// expiry expire, with how many then.
    pub resets_held: u32,
    pub resets_expiring: Vec<(DateTime<Utc>, u32)>,
}

/// The digest session's first message.
pub fn prompt(report: &Report) -> String {
    let graph_id = report.graph_id;
    let mut text = format!(
        "Write the digest of an autopilot run on the graph `{graph}`.\n\n\
         The user handed their account over to autopilot from {start} UTC until {end} UTC, and it ran sessions for \
         the graph's items while they were away{how}. They'll read what it did on their dashboard's view of the run \
         (/?run={run}), which lists every proposal, pull request, failure and item of its sessions, each with the \
         session's own summary. That list stays the source of truth, one entry at a time, by session. Your digest \
         sits above it.\n\n\
         Open it with a short overview of what the run landed, in plain words: the features and fixes merged or \
         ready to merge, and the items done, grouped by what they do for the user rather than by session or pull \
         request. A few lines with links, not the list again; if the run landed nothing, say so in a line. The \
         list below doesn't tell you all of that, so check before you count something: that a pull request merged \
         during the run, not before it (a session woken from an earlier run lists what it opened then too), or is \
         ready to merge (not a draft, not conflicting with its base, its checks passing: `gh pr view --json \
         mergedAt,isDraft,mergeable,statusCheckRollup`), \
         and that an item is done (`list_work`).\n\n\
         Then say what a list can't:\n\
         - pull requests that conflict or overlap: the same files or code, one undoing or repeating another (`gh pr \
           view`, `gh pr diff`);\n\
         - patterns across sessions: the same flaky test or failing check in several, the same obstacle, the same \
           missing grant;\n\
         - a suggested order for the morning: what to review or merge first, and why;\n\
         - what the graph should change: items to add, split, reorder, block or drop. Propose those with \
           `propose_work_plan` and say in the digest what you proposed. Don't edit items directly with \
           `update_work`, and don't link this session to any.\n\n\
         Read the sessions' histories (`sessions_read`, `sessions_search`) and their pull requests where the digest \
         needs them, not everything. Don't redo or fix their work, open pull requests, or message the sessions.\n\n\
         Write it with `{WRITE}`: Markdown, short (at most a screen), the overview first and then what matters \
         most. Beyond the overview, don't repeat what the list already says plainly, such as each pull request's \
         state or a session's summary. Link what you mention: a session as [its title](/sessions/<id>), an item as [its \
         title](/work/{graph_id}?item=<id>), a pull request by its URL. If nothing is worth saying beyond the \
         overview, say that in a line. Then call `finish_session`. The account is the user's again at {end} UTC: be \
         done before then. If the account's usage limit stops you and its reset carries you on \
         after then, still write the digest and finish, reading no more than it needs.\n\nThe run's sessions:",
        graph = report.graph,
        start = report.started_at.format("%Y-%m-%d %H:%M"),
        end = report.ends_at.format("%H:%M"),
        run = report.run,
        how = match report.stop_reason.as_deref() {
            Some("spent") => ", until its last window had no room for another session",
            Some("done") => ", until the item it was aimed at was done",
            Some("stuck") => ", until it was stuck on what only the user can move",
            Some("dropped") => ", until the item it was aimed at was dropped",
            _ => "",
        },
    );
    for session in &report.sessions {
        text.push_str(&format!(
            "\n- [{}](/sessions/{}), {}",
            session.title,
            session.id,
            if session.woken {
                "woken from an earlier run"
            } else {
                "started"
            }
        ));
        if let Some((id, title)) = &session.item {
            text.push_str(&format!(" for \"{title}\" ({id})"));
        }
        text.push_str(&format!("; {}", session.phase));
        if session.wrapped_up {
            text.push_str("; handed its item back unfinished");
        }
        if let Some(summary) = &session.summary {
            text.push_str(&format!("\n  Its summary: {summary}"));
        }
        for pull in &session.pulls {
            text.push_str(&format!("\n  Pull request: {pull}"));
        }
        if let Some(failure) = &session.failure {
            text.push_str(&format!("\n  Failed: {failure}"));
        }
    }
    text.push_str(&resets_held(report));
    text
}

/// What the digest session is told of the resets the account still holds as the run ends, if any.
fn resets_held(report: &Report) -> String {
    if report.resets_held == 0 {
        return String::new();
    }
    let held = match report.resets_held {
        1 => "a reset".to_owned(),
        n => format!("{n} resets"),
    };
    let when = if report.resets_expiring.is_empty() {
        match report.resets_held {
            1 => "; when it expires isn't known".to_owned(),
            _ => "; when they expire isn't known".to_owned(),
        }
    } else {
        let at: Vec<String> = report
            .resets_expiring
            .iter()
            .map(|(at, count)| {
                let at = at.format("%Y-%m-%d %H:%M UTC");
                if *count == 1 {
                    at.to_string()
                } else {
                    format!("{at} ({count} of them)")
                }
            })
            .collect();
        format!(", expiring at {}", at.join(", "))
    };
    format!(
        "\n\nThe run ended with the account still holding {held} of its usage limits{when}. A reset is room the \
         account has until it expires, and one that runs out unused is lost, as what's left of a window is at its \
         reset. Autopilot never uses one: only the user does. Say in the digest that the run ended with resets held \
         and when they expire, so the user can use one in time."
    )
}

/// What the run's digest session is told of it.
async fn report(state: &AppState, run: &Run) -> anyhow::Result<Report> {
    let db = &state.db;
    let sessions = run_sessions(db, run.id).await?;
    let ids: Vec<Uuid> = sessions.iter().map(|s| s.session_id).collect();
    let summaries = sloppod_db::dashboard::summaries(db, &ids).await?;
    let pulls = sloppod_db::dashboard::opened(db, &ids).await?;
    let failures =
        sloppod_db::dashboard::failures(db, &run.owner, run.started_at, Some(&ids)).await?;
    let graph = super::graph_name(state, run).await?;
    let now = Utc::now();
    let quota = crate::quota::for_credential(db, run.account, now).await?;
    let resets_held = quota
        .as_ref()
        .and_then(|q| q.banked_resets.as_ref())
        .map_or(0, |banked| banked.count);
    let mut resets_expiring: Vec<(DateTime<Utc>, u32)> = Vec::new();
    for held in super::pace::held(quota.as_ref(), now) {
        match resets_expiring.last_mut() {
            Some((at, count)) if *at == held.expires_at => *count += held.count,
            _ => resets_expiring.push((held.expires_at, held.count)),
        }
    }
    let sessions = sessions
        .into_iter()
        .map(|s| Reported {
            id: s.session_id,
            title: s.title,
            item: s.item_id.zip(s.item_title),
            woken: s.woken,
            phase: if s.deleted { "deleted".into() } else { s.phase },
            wrapped_up: s.wrapped_up_at.is_some(),
            summary: summaries
                .iter()
                .find(|x| x.session_id == s.session_id)
                .map(|x| x.text.clone()),
            pulls: pulls
                .iter()
                .filter(|p| p.session_id == s.session_id)
                .map(|p| {
                    let url = p
                        .url
                        .clone()
                        .unwrap_or_else(|| crate::pulls::pull_url(&p.repo, p.number.max(0) as u64));
                    format!(
                        "{}#{} \"{}\" ({}) {url}",
                        p.repo,
                        p.number,
                        p.title.as_deref().unwrap_or_default(),
                        p.state.as_deref().unwrap_or("not watched"),
                    )
                })
                .collect(),
            failure: failures
                .iter()
                .find(|f| f.session_id == s.session_id)
                .map(|f| {
                    let mut failure = f.title.clone();
                    if let Some(description) = &f.description {
                        failure.push_str(&format!(": {description}"));
                    }
                    if f.count > 1 {
                        failure.push_str(&format!(" ({} times)", f.count));
                    }
                    failure
                }),
        })
        .collect();
    Ok(Report {
        run: run.id,
        graph,
        graph_id: run.graph_id,
        started_at: run.started_at,
        ends_at: run.ends_at,
        stop_reason: run.stop_reason.clone(),
        sessions,
        resets_held,
        resets_expiring,
    })
}

/// Starts `run`'s digest session on its account, with the repositories its sessions worked in and `plan` on the graph
/// to propose changes to it, and records it on the run.
async fn start(state: &AppState, run: &Run, id: Uuid) -> anyhow::Result<bool> {
    let settings = settings(&state.db, &run.owner, run.graph_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the graph is gone"))?;
    let report = report(state, run).await?;
    let repos: Vec<String> = sqlx::query_scalar(
        "select s.repo from autopilot_run_sessions r join sessions s on s.id = r.session_id \
         where r.run_id = $1 and s.repo is not null group by s.repo order by count(*) desc, s.repo",
    )
    .bind(run.id)
    .fetch_all(&state.db)
    .await?;
    if !take(&state.db, run.id, id).await? {
        return Ok(false);
    }
    launch(
        state,
        run,
        &settings,
        Launch {
            id,
            repos: Repos::These(&repos),
            prompt: &prompt(&report),
            title: &format!("Digest of the autopilot run on {}", report.graph),
            level: "plan",
            work_item: None,
            run: None,
        },
    )
    .await?;
    Ok(true)
}

/// Records `session` as the digest session of `run` before its pod is placed, so it has its tool from its first
/// connection and a restart in between doesn't start another. Says whether it did: not when the run has one already,
/// which another pass started, on this replica or another (ADR 38), or one was tried and failed.
pub async fn take(db: &PgPool, run: Uuid, session: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "update autopilot_runs set digest_session = $2 where id = $1 and digest_session is null and digest_error is null",
    )
    .bind(run)
    .bind(session)
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}

/// The run whose digest `session` writes, if it's a digest session.
pub async fn run_of(db: &PgPool, session: Uuid) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("select id from autopilot_runs where digest_session = $1")
        .bind(session)
        .fetch_optional(db)
        .await
}

pub fn tool() -> Value {
    json!({
        "name": WRITE,
        "description": "Write the digest of the autopilot run this session was started for. It shows at the top of the user's view of the run, above the list of what the run's sessions did, which links stay the source of truth for. Calling it again replaces it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "The digest, in Markdown: short, leading with what matters most, linking what it mentions"},
            },
            "required": ["text"],
        },
    })
}

/// Keeps the digest `session` wrote of its run.
pub async fn write(db: &PgPool, session: Uuid, arguments: &Value) -> Result<String, String> {
    let text = arguments["text"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or("give the digest as `text`")?;
    if text.chars().count() > LIMIT {
        return Err(format!(
            "keep the digest under {LIMIT} characters: it's read above the list, not as a report"
        ));
    }
    let kept = sqlx::query(
        "update autopilot_runs set digest = $2, digest_at = now() where digest_session = $1",
    )
    .bind(session)
    .bind(text)
    .execute(db)
    .await
    .map_err(failure_message)?;
    if kept.rows_affected() == 0 {
        return Err("this session doesn't write a run's digest".into());
    }
    Ok("Kept: it shows at the top of the run's view. Call `finish_session` once what you propose is proposed.".into())
}

/// Records that the digest session `session` stopped at its account's usage limit and waits until `until`, if it's
/// one: one that waits until its run's end or later isn't held at the end ([`hold_past_end`]), and the limit's reset
/// carries it on. Recorded as the limit is hit, before the session waits, so no reset can come before it. A wait moved
/// since (a quota update, the owner steering) is recorded as it's saved (`db::set_limited_until`).
pub async fn limited(db: &PgPool, session: Uuid, until: DateTime<Utc>) -> sqlx::Result<()> {
    sqlx::query("update autopilot_runs set digest_limited_until = $2 where digest_session = $1")
        .bind(session)
        .bind(until)
        .execute(db)
        .await?;
    Ok(())
}

/// Holds the digest sessions of runs whose end has passed to their run, once each, as the run's own sessions are
/// held (ADR 32): parked, and woken by nothing but the owner, so it spends nothing after the time picked. A digest the
/// usage limit last stopped until the end or later ([`limited`]) isn't held: the owner wants that digest, so the reset
/// carries it on, and it writes it then. One the reset carried on before the end is held as any other. Gives the
/// sessions it held. One the owner wakes after is let go as any held session is, and isn't held again.
pub async fn hold_past_end(db: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "with due as ( \
           update autopilot_runs set digest_held_at = now() \
           where digest_session is not null and digest_held_at is null and stopped_at is not null \
             and ends_at <= now() \
           returning id, digest_session, ends_at, digest_limited_until) \
         update sessions s set autopilot_run = due.id from due \
         where s.id = due.digest_session and not coalesce(due.digest_limited_until >= due.ends_at, false) \
           and s.deleted_at is null and s.settled_at is null \
         returning s.id",
    )
    .fetch_all(db)
    .await
}

/// [`hold_past_end`], dropping the held ones' wait for a usage limit's reset, as the run's own sessions' are: a quota
/// update may have moved it past the end since it was recorded. The controller's [`super::park_held`] parks them.
pub async fn hold_due(state: &AppState) {
    match hold_past_end(&state.db).await {
        Ok(held) => {
            for id in held {
                state.hub.drop_limit(id).await;
                tracing::info!(session = %id, "held an autopilot run's digest session at the run's end");
            }
        }
        Err(e) => tracing::warn!(error = %e, "holding digest sessions at their run's end"),
    }
}
