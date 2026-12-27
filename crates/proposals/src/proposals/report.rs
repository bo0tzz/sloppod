//! A sub-session's report to its parent that its task is done (ADR 27). It's a proposal so that it's reviewed like
//! one, but nothing outward happens: once its review settles, the runtime delivers it.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use sloppod_contracts::{
    Error, Manifest, ProposalKind, Result, ReviewSubject, SessionContext, ToolSpec, same_repo,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{branch_detail, err, head_branch};
use crate::credentials::Credentials;
use crate::db;

pub use sloppod_session::proposal_kinds::REPORT;

pub struct Report {
    db: PgPool,
    credentials: Arc<Credentials>,
}

impl Report {
    pub fn new(db: PgPool, credentials: Arc<Credentials>) -> Self {
        Self { db, credentials }
    }
}

/// What the parent is told of a report.
fn report_text(child: &str, payload: &Value) -> String {
    let field = |key: &str| payload[key].as_str().unwrap_or_default();
    let work = if payload["head_sha"].is_string() {
        format!(
            "Its work is on `{}` in {}, at {}, from `{}`.",
            field("head"),
            field("repo"),
            field("head_sha"),
            field("base")
        )
    } else {
        "It has no commits to hand over.".to_owned()
    };
    let review = &payload["review"];
    let review = match review["verdict"].as_str() {
        Some("pass") => format!(
            "Its review passed: {}",
            review["summary"].as_str().unwrap_or_default()
        ),
        Some("changes") => format!(
            "Its review still had findings after the last round:\n\n{}",
            review["findings"].as_str().unwrap_or_default()
        ),
        Some(_) => "Its review didn't finish.".to_owned(),
        None => "It wasn't reviewed.".to_owned(),
    };
    format!(
        "sloppod: your sub-session {child} reports that it's done: {}\n\n{work} {review}\n\nReview it yourself as \
         you integrate it.",
        field("summary")
    )
}

/// A report's edits: the child corrects its title and summary between review rounds, and the runtime adds the
/// review's outcome when it delivers the report.
fn edit_report(payload: &Value, edits: &Value) -> Result<Value> {
    let mut payload = payload.clone();
    for field in ["title", "summary"] {
        if let Some(value) = edits.get(field) {
            let value = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::new(format!("the {field} can't be empty")))?;
            payload[field] = json!(value);
        }
    }
    if let Some(review) = edits.get("review") {
        payload["review"] = review.clone();
    }
    Ok(payload)
}

#[async_trait]
impl ProposalKind for Report {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("sloppod")
    }

    fn kind(&self) -> String {
        REPORT.into()
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "report_done".into(),
            description: "For a sub-session: report to your parent session that your task is done. Push your \
                          commits first, to your session branch or, for a later task, a branch named after it \
                          (`<session branch>-<name>`) or granted to you. Under your review policy your branch is reviewed first, and \
                          findings come back to you like a pull request's; your parent hears once the review is \
                          over, with your summary, your branch and the review's verdict."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "summary": {"type": "string", "description": "What was done, what's left, and what needs your parent or the user: the user's dashboard shows it too"},
                    "title": {"type": "string", "description": "What the task was; defaults to the session's title"},
                    "head": {"type": "string", "description": "The branch your work is on: the session branch (the default), `<session branch>-<name>` or a branch granted to you"},
                    "review": {"type": "boolean", "description": "Have another model review your branch first, whatever your policy", "default": false},
                },
                "required": ["summary"],
            }),
        }
    }

    fn outward(&self) -> bool {
        false
    }

    fn reviewed_again(&self) -> bool {
        true
    }

    fn review_subject(&self, payload: &Value) -> Option<ReviewSubject> {
        let field = |key: &str| payload[key].as_str().map(str::to_owned);
        Some(ReviewSubject {
            repo: field("repo")?,
            base: field("base")?,
            head: field("head")?,
            head_sha: field("head_sha")?,
            title: field("title")?,
            body: field("summary").unwrap_or_default(),
            describes_change: true,
            whole: false,
        })
    }

    fn summary(&self, payload: &Value) -> String {
        format!(
            "report \"{}\" to your parent session",
            payload["title"].as_str().unwrap_or_default()
        )
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let summary = arguments["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::new("give a summary of what you did"))?;
        let id: Uuid = session.session_id.parse().map_err(err)?;
        let row = db::get_session(&self.db, id)
            .await
            .map_err(err)?
            .ok_or_else(|| Error::new("this session no longer exists"))?;
        let parent = row
            .parent_id
            .ok_or_else(|| Error::new("only a sub-session reports to a parent"))?;
        let title = arguments["title"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(&row.title);
        let mut payload = json!({"parent": parent, "summary": summary, "title": title});
        let named = arguments["head"].as_str().filter(|h| !h.trim().is_empty());
        // The repository the child works in and the branch it started from: the parent's, or where it names its
        // branches, the parent's own one if it had one, else the default branch.
        let branch = session.grants.iter().find_map(|g| {
            let repo = g.param("repo")?;
            row.repo
                .as_deref()
                .is_some_and(|working| same_repo(working, repo))
                .then_some(())?;
            if session.names_branches(repo) && session.writable_repo_for(repo).is_some() {
                return Some((repo, g.param("from")));
            }
            g.param("branch")?;
            Some((repo, Some(g.param("from")?)))
        });
        if named.is_some() && branch.is_none() {
            return Err(Error::new(
                "this session has no branch of its own to report on; leave `head` out",
            ));
        }
        // Where it names its branches and holds none of its own yet, there's no branch to report on unless it names one;
        // with several, it says which.
        let branch = match branch {
            Some((repo, from)) => match head_branch(session, repo, named) {
                Ok(head) => Some((repo, head, from)),
                Err(_)
                    if named.is_none()
                        && session.names_branches(repo)
                        && crate::github::names::own_branches(session, repo).is_empty() =>
                {
                    None
                }
                Err(e) => return Err(e),
            },
            None => None,
        };
        if let Some((repo, head, base)) = branch {
            let app = super::github_for(&self.credentials, session, repo).await?;
            let base = match base {
                Some(base) => base.to_owned(),
                None => app.default_branch(repo).await.map_err(err)?,
            };
            // A child spawned before its parent pushed started from the default branch, so that's its base then. A
            // branch that was never pushed has nothing to hand over; a failed comparison is retried.
            let mut base = super::current_base(&*app, session, repo, base).await?;
            let mut comparison = app.compare_if_found(repo, &base, head).await.map_err(err)?;
            if comparison.is_none() {
                base = app.default_branch(repo).await.map_err(err)?;
                comparison = app.compare_if_found(repo, &base, head).await.map_err(err)?;
            }
            let ahead = comparison.as_ref().is_some_and(|c| c.ahead_by > 0);
            // A named branch is one the child means to hand over, so it has to have something to hand over.
            if named.is_some() && !ahead {
                return Err(Error::new(format!(
                    "`{head}` has no commits on `{base}`; push your work to it first"
                )));
            }
            if let Some(comparison) = comparison.filter(|_| ahead) {
                payload["repo"] = json!(repo);
                payload["base"] = json!(base);
                payload["head"] = json!(head);
                payload["head_sha"] = json!(comparison.head_sha);
            }
        }
        Ok(payload)
    }

    async fn detail(&self, session: &SessionContext, payload: &Value) -> Result<Value> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let app = super::github_for(&self.credentials, session, repo).await?;
        branch_detail(&*app, payload).await
    }

    fn edit(&self, payload: &Value, edits: &Value) -> Result<Value> {
        edit_report(payload, edits)
    }

    async fn execute(
        &self,
        session: &SessionContext,
        _proposal: uuid::Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let child = format!(
            "\"{}\" ({})",
            payload["title"].as_str().unwrap_or_default(),
            session.session_id
        );
        let mut text = report_text(&child, payload);
        if payload["review"]["verdict"] == "pass" && payload["head_sha"].is_string() {
            text.push_str(&format!(
                "\n\nTo propose its work with this review carried over, so its reviewer looks at what changed since it \
                 passed rather than the whole change, add `from_sub_session: \"{}\"` to propose_pull_request or \
                 propose_stack.",
                session.session_id
            ));
        }
        Ok(json!({
            "message": "Your parent session has your report.",
            "notify": [{
                "session": payload["parent"],
                "text": text,
                "summary": format!("Sub-session \"{}\" reports it's done", payload["title"].as_str().unwrap_or_default()),
            }],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parent_hears_the_summary_the_branch_and_the_review() {
        let payload = json!({
            "summary": "Fixed it.", "repo": "o/r", "base": "sloppod/abcd1234",
            "head": "sloppod/abcd1234-01234567", "head_sha": "f00",
            "review": {"verdict": "changes", "findings": "- [1.1] p1 a bug"},
        });
        let text = report_text("\"Fix\" (x)", &payload);
        assert!(text.contains("reports that it's done: Fixed it."));
        assert!(
            text.contains("`sloppod/abcd1234-01234567` in o/r, at f00, from `sloppod/abcd1234`")
        );
        assert!(text.contains("still had findings after the last round:\n\n- [1.1] p1 a bug"));

        let edited = edit_report(&payload, &json!({"summary": " Fixed it properly. "})).unwrap();
        assert_eq!(edited["summary"], "Fixed it properly.");
        assert!(edit_report(&payload, &json!({"summary": " "})).is_err());
        let retitled = edit_report(&payload, &json!({"title": "The second task"})).unwrap();
        assert_eq!(retitled["title"], "The second task");
        assert_eq!(retitled["head"], payload["head"]);
        assert!(edit_report(&payload, &json!({"title": ""})).is_err());

        let bare = report_text("\"Look\" (y)", &json!({"summary": "Nothing to change."}));
        assert!(bare.contains("no commits to hand over"));
        assert!(bare.contains("It wasn't reviewed."));
    }
}
