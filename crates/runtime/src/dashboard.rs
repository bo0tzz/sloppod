//! The home page's dashboard (#137): what needs the user, what's running and what happened since their last visit,
//! gathered from what the runtime keeps, with no model calls. Sessions themselves come to the UI live
//! (`_sloppod/session`); this is the rest.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sloppod_db::dashboard as queries;
use sloppod_protocol::api::Proposal;
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiResult, bad_request, not_found};
use crate::pulls::pull_url;
use crate::users::User;

/// How far back "since you were last here" reaches for a user who has no last visit yet.
const FIRST_VISIT_HOURS: i64 = 24;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/dashboard", get(dashboard))
        .route("/me/seen", post(seen))
}

#[derive(Serialize)]
struct Seen {
    last_visit: Option<DateTime<Utc>>,
}

async fn seen(State(state): State<AppState>, User(user): User) -> ApiResult<Json<Seen>> {
    Ok(Json(Seen {
        last_visit: queries::seen(&state.db, &user).await?,
    }))
}

#[derive(Deserialize)]
struct DashboardQuery {
    since: Option<String>,
    /// An autopilot run to anchor on instead of the last visit: from its start, and only its sessions.
    run: Option<Uuid>,
}

#[derive(Serialize)]
struct ReviewVerdict {
    round: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    verdict: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
}

#[derive(Serialize)]
struct DashboardProposal {
    #[serde(flatten)]
    proposal: Proposal,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<ReviewVerdict>,
}

#[derive(Serialize)]
struct Question {
    id: Uuid,
    session_id: Uuid,
    questions: Vec<String>,
    asked_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct Failure {
    session_id: Uuid,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    at: DateTime<Utc>,
    count: i64,
}

#[derive(Serialize)]
struct Merged {
    session_id: Uuid,
    repo: String,
    number: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    url: String,
    at: DateTime<Utc>,
}

#[derive(Serialize)]
struct Unfinished {
    id: Uuid,
    graph_id: Uuid,
    graph: String,
    title: String,
    note: String,
    session_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    at: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
struct DoneItem {
    id: Uuid,
    graph_id: Uuid,
    graph: String,
    title: String,
    at: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
struct Summary {
    text: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
struct Dashboard {
    since: DateTime<Utc>,
    last_visit: Option<DateTime<Utc>>,
    proposals: Vec<DashboardProposal>,
    questions: Vec<Question>,
    failures: Vec<Failure>,
    merged: Vec<Merged>,
    unfinished: Vec<Unfinished>,
    done_items: Vec<DoneItem>,
    summaries: BTreeMap<Uuid, Summary>,
    /// The run it's anchored on.
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<RunView>,
    /// The owner's sign-ins to MCP servers that have lapsed (ADR 21, 2026-12-08), until they sign in again.
    sign_ins: Vec<Value>,
    /// The owner's credentials whose provider refuses them, until they work again or are given a new secret.
    rejected: Vec<sloppod_protocol::api::Credential>,
    /// The owner's autopilot runs that stopped since, to open each's view.
    runs: Vec<StoppedRun>,
}

/// The question texts of an `ask_user` call's kept questions.
fn question_texts(questions: &Value) -> Vec<String> {
    questions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| q["question"].as_str().or(q["header"].as_str()))
        .map(str::to_owned)
        .collect()
}

async fn dashboard(
    State(state): State<AppState>,
    User(user): User,
    Query(query): Query<DashboardQuery>,
) -> ApiResult<Json<Dashboard>> {
    let db = &state.db;
    let last_visit = queries::last_visit(db, &user).await?;
    let since = match query.since.as_deref() {
        Some(since) => DateTime::parse_from_rfc3339(since)
            .map_err(|e| bad_request(format!("since isn't an RFC 3339 time: {e}")))?
            .with_timezone(&Utc),
        None => last_visit.unwrap_or_else(|| Utc::now() - Duration::hours(FIRST_VISIT_HOURS)),
    };
    let run = match query.run {
        Some(_) if query.since.is_some() => {
            return Err(bad_request("give since or run, not both"));
        }
        Some(id) => Some(
            crate::autopilot::run(db, &user, id)
                .await?
                .ok_or_else(not_found)?,
        ),
        None => None,
    };
    // A run's view counts from its start, and only what its sessions did.
    let (since, scope) = match &run {
        Some(run) => (
            run.started_at,
            Some(crate::autopilot::digest::scope(db, run).await?),
        ),
        None => (since, None),
    };
    let only = scope.as_ref().map(|s| s.sessions.as_slice());
    let only_items = scope.as_ref().map(|s| s.items.as_slice());

    let proposals = queries::proposals(db, &user, since, only).await?;
    let ids: Vec<Uuid> = proposals.iter().map(|p| p.id).collect();
    let mut reviews: BTreeMap<Uuid, ReviewVerdict> = queries::latest_reviews(db, &ids)
        .await?
        .into_iter()
        .map(|r| {
            let verdict = ReviewVerdict {
                round: r.round,
                verdict: r.verdict,
                summary: r.summary,
            };
            (r.proposal_id, verdict)
        })
        .collect();
    let proposals: Vec<DashboardProposal> = proposals
        .iter()
        .map(|p| DashboardProposal {
            proposal: state.proposals.summarized(p.to_api()),
            review: reviews.remove(&p.id),
        })
        .collect();

    let questions: Vec<Question> = queries::open_questions(db, &user, only)
        .await?
        .into_iter()
        .map(|q| Question {
            id: q.id,
            session_id: q.session_id,
            questions: question_texts(&q.questions),
            asked_at: q.created_at,
        })
        .collect();
    let failures: Vec<Failure> = queries::failures(db, &user, since, only)
        .await?
        .into_iter()
        .map(|f| Failure {
            session_id: f.session_id,
            title: f.title,
            description: f.description,
            at: f.at,
            count: f.count,
        })
        .collect();
    let merged: Vec<Merged> = queries::merged(db, &user, since, only)
        .await?
        .into_iter()
        .map(|m| Merged {
            url: m
                .url
                .unwrap_or_else(|| pull_url(&m.repo, m.number.max(0) as u64)),
            session_id: m.session_id,
            repo: m.repo,
            number: m.number,
            title: m.title,
            at: m.at,
        })
        .collect();
    let unfinished: Vec<Unfinished> = queries::unfinished(db, &user, since, only)
        .await?
        .into_iter()
        .map(|item| {
            let wrap_up = item.wrapped_up.unwrap_or_default();
            let text = |key: &str| wrap_up[key].as_str().map(str::to_owned);
            Unfinished {
                id: item.id,
                graph_id: item.graph_id,
                graph: item.graph,
                title: item.title,
                note: text("note").unwrap_or_default(),
                session_id: text("session_id").and_then(|id| id.parse().ok()),
                repo: text("repo"),
                branch: text("branch"),
                at: text("at").and_then(|at| at.parse().ok()),
            }
        })
        .collect();
    let done_items: Vec<DoneItem> = queries::done_items(db, &user, since, only_items)
        .await?
        .into_iter()
        .map(|item| DoneItem {
            id: item.id,
            graph_id: item.graph_id,
            graph: item.graph,
            title: item.title,
            at: item.settled_at,
        })
        .collect();

    let sessions: BTreeSet<Uuid> = proposals
        .iter()
        .map(|p| p.proposal.session_id)
        .chain(questions.iter().map(|q| q.session_id))
        .chain(failures.iter().map(|f| f.session_id))
        .chain(merged.iter().map(|m| m.session_id))
        .chain(unfinished.iter().filter_map(|u| u.session_id))
        .chain(only.into_iter().flatten().copied())
        .collect();
    let sessions: Vec<Uuid> = sessions.into_iter().collect();
    let summaries = queries::summaries(db, &sessions)
        .await?
        .into_iter()
        .map(|s| {
            let summary = Summary {
                text: s.text,
                source: s.source,
                at: s.at,
            };
            (s.session_id, summary)
        })
        .collect();
    let run = match run {
        Some(run) => Some(run_view(&state, &user, run).await?),
        None => None,
    };
    let runs = stopped_runs(db, &user, since).await?;
    let sign_ins = crate::oauth::lapsed(&state, &user).await?;
    let rejected = state
        .credentials
        .rejected(&user)
        .await?
        .iter()
        .map(|row| row.to_api())
        .collect();

    Ok(Json(Dashboard {
        since,
        last_visit,
        proposals,
        questions,
        failures,
        merged,
        unfinished,
        done_items,
        summaries,
        run,
        runs,
        sign_ins,
        rejected,
    }))
}

/// How long a five-hour window lasts.
const WINDOW: Duration = Duration::hours(5);

/// The most windows a run's view lists: a week's.
const MOST_WINDOWS: usize = 34;

/// A five-hour window a run went through.
#[derive(Debug, PartialEq, Serialize)]
struct Window {
    from: DateTime<Utc>,
    to: DateTime<Utc>,
}

/// How much of the account's week a run spent, from its weekly window as it started and as it stopped (or now).
#[derive(Debug, PartialEq, Serialize)]
struct Week {
    at_start: f64,
    at_stop: f64,
    /// `at_stop - at_start`; none when the week reset during the run, which leaves what went before it unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    spent: Option<f64>,
    reset_during: bool,
}

#[derive(Serialize)]
struct Digest {
    /// Whether the graph's runs end with one.
    on: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// The autopilot run a dashboard is anchored on.
#[derive(Serialize)]
struct RunView {
    id: Uuid,
    graph_id: Uuid,
    graph: String,
    account: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_name: Option<String>,
    started_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<Uuid>,
    /// What it started or woke, and its groomer and digest sessions.
    sessions: Vec<Uuid>,
    /// None on an account without windows, or for a run from before they were kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    windows: Option<Vec<Window>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    week: Option<Week>,
    digest: Digest,
}

/// A run that stopped since the dashboard's anchor.
#[derive(Serialize, sqlx::FromRow)]
struct StoppedRun {
    id: Uuid,
    graph_id: Uuid,
    graph: String,
    started_at: DateTime<Utc>,
    stopped_at: DateTime<Utc>,
    stop_reason: Option<String>,
    digest: bool,
}

async fn stopped_runs(
    db: &sqlx::PgPool,
    owner: &str,
    since: DateTime<Utc>,
) -> sqlx::Result<Vec<StoppedRun>> {
    sqlx::query_as(
        "select r.id, r.graph_id, g.name as graph, r.started_at, r.stopped_at, r.stop_reason, \
           r.digest is not null as digest \
         from autopilot_runs r join work_graphs g on g.id = r.graph_id \
         where r.owner = $1 and r.stopped_at > $2 order by r.stopped_at desc",
    )
    .bind(owner)
    .bind(since)
    .fetch_all(db)
    .await
}

/// A window of a run's quota snapshot (`autopilot::quota_snapshot`): its utilization and when it resets.
fn snapshot_window(
    snapshot: Option<&Value>,
    name: &str,
) -> Option<(Option<f64>, Option<DateTime<Utc>>)> {
    let window = snapshot?.get(name)?;
    let resets_at = window["resets_at"]
        .as_str()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc));
    Some((window["utilization"].as_f64(), resets_at))
}

/// The five-hour windows a run went through from `started` to `stopped`: the one running as it started (which reset at
/// `resets_at`), or one starting with it, and those that followed, each starting as the last reset (ADR 32).
fn windows_filled(
    started: DateTime<Utc>,
    stopped: DateTime<Utc>,
    resets_at: Option<DateTime<Utc>>,
) -> Vec<Window> {
    let mut to = resets_at
        .filter(|at| *at > started)
        .unwrap_or(started + WINDOW);
    let mut windows = Vec::new();
    while windows.len() < MOST_WINDOWS {
        windows.push(Window {
            from: to - WINDOW,
            to,
        });
        if to >= stopped {
            break;
        }
        to += WINDOW;
    }
    windows
}

/// How much of the week a run spent, from its weekly window at its start and at its stop.
fn week_spent(start: Option<&Value>, stop: Option<&Value>) -> Option<Week> {
    let (Some(at_start), start_reset) = snapshot_window(start, "seven_day")? else {
        return None;
    };
    let (Some(at_stop), stop_reset) = snapshot_window(stop, "seven_day")? else {
        return None;
    };
    // The reset a report gives moves by a little from one to the next.
    let reset_during = match (start_reset, stop_reset) {
        (Some(a), Some(b)) => (b - a).abs() > Duration::hours(1),
        _ => at_stop < at_start,
    };
    Some(Week {
        at_start,
        at_stop,
        spent: (!reset_during).then(|| (at_stop - at_start).max(0.0)),
        reset_during,
    })
}

async fn run_view(
    state: &AppState,
    owner: &str,
    run: crate::autopilot::Run,
) -> anyhow::Result<RunView> {
    let db = &state.db;
    let graph = crate::work::graph(db, owner, run.graph_id).await?;
    let settings = crate::autopilot::settings(db, owner, run.graph_id).await?;
    let account_name = state
        .credentials
        .list(owner)
        .await?
        .into_iter()
        .find(|c| c.id == run.account)
        .map(|c| c.name);
    let scope = crate::autopilot::digest::scope(db, &run).await?;
    let now = Utc::now();
    // A run going is measured to now.
    let at_stop = match &run.quota_at_stop {
        Some(snapshot) => Some(snapshot.clone()),
        None if run.stopped_at.is_none() => {
            crate::autopilot::quota_snapshot(db, run.account, now).await?
        }
        None => None,
    };
    let windows = snapshot_window(run.quota_at_start.as_ref(), "five_hour")
        .map(|(_, resets)| windows_filled(run.started_at, run.stopped_at.unwrap_or(now), resets));
    Ok(RunView {
        id: run.id,
        graph_id: run.graph_id,
        graph: graph.map(|g| g.name).unwrap_or_default(),
        account: run.account,
        account_name,
        started_at: run.started_at,
        ends_at: run.ends_at,
        stopped_at: run.stopped_at,
        stop_reason: run.stop_reason,
        target: run.target,
        sessions: scope.sessions,
        windows,
        week: week_spent(run.quota_at_start.as_ref(), at_stop.as_ref()),
        digest: Digest {
            on: settings.is_some_and(|s| s.digest),
            session_id: run.digest_session,
            text: run.digest,
            at: run.digest_at,
            error: run.digest_error,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(hours: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-07T22:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::hours(hours)
    }

    #[test]
    fn a_run_goes_through_the_window_running_as_it_starts_and_those_after() {
        // Started an hour into a window, until two windows on.
        let windows = windows_filled(at(0), at(9), Some(at(4)));
        let spans: Vec<(DateTime<Utc>, DateTime<Utc>)> =
            windows.iter().map(|w| (w.from, w.to)).collect();
        assert_eq!(spans, [(at(-1), at(4)), (at(4), at(9))]);
        // With none running, its first window starts with it.
        let windows = windows_filled(at(0), at(6), None);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].from, at(0));
        // A reset already past is no window of its.
        assert_eq!(windows_filled(at(0), at(1), Some(at(-1)))[0].from, at(0));
        // A run stopped at once still went through one.
        assert_eq!(windows_filled(at(0), at(0), Some(at(3))).len(), 1);
    }

    #[test]
    fn a_run_spent_the_rise_of_its_week() {
        let snapshot = |utilization: f64, resets: i64| json!({"seven_day": {"utilization": utilization, "resets_at": at(resets).to_rfc3339()}});
        let week = week_spent(Some(&snapshot(0.4, 30)), Some(&snapshot(0.55, 30))).unwrap();
        assert!(!week.reset_during);
        assert!((week.spent.unwrap() - 0.15).abs() < 1e-9);
        // The week reset during it: what went before is unknown.
        let week = week_spent(Some(&snapshot(0.9, 5)), Some(&snapshot(0.1, 173))).unwrap();
        assert!(week.reset_during);
        assert_eq!(week.spent, None);
        // Without a weekly window at either end, nothing.
        assert!(week_spent(Some(&json!({})), Some(&snapshot(0.1, 5))).is_none());
        assert!(week_spent(None, Some(&snapshot(0.1, 5))).is_none());
    }

    #[test]
    fn question_texts_are_the_questions_asked() {
        let questions = json!([
            {"question": "Which auth method?", "header": "Auth", "options": []},
            {"header": "Only a header", "options": []},
            {"options": []},
        ]);
        assert_eq!(
            question_texts(&questions),
            ["Which auth method?", "Only a header"]
        );
    }
}
