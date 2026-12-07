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
use crate::api::{ApiResult, bad_request};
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

    let proposals = queries::proposals(db, &user, since).await?;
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

    let questions: Vec<Question> = queries::open_questions(db, &user)
        .await?
        .into_iter()
        .map(|q| Question {
            id: q.id,
            session_id: q.session_id,
            questions: question_texts(&q.questions),
            asked_at: q.created_at,
        })
        .collect();
    let failures: Vec<Failure> = queries::failures(db, &user, since)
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
    let merged: Vec<Merged> = queries::merged(db, &user, since)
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
    let unfinished: Vec<Unfinished> = queries::unfinished(db, &user, since)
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
    let done_items: Vec<DoneItem> = queries::done_items(db, &user, since)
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
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
