//! Filing issues in a repository the session can push to (ADR 3).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use sloppod_contracts::{
    Error, Manifest, ProposalKind, RepoGrant, Result, SessionContext, ToolSpec,
};

use super::{Attempt, err, target_repo};
use crate::credentials::Credentials;

pub struct Issues {
    db: sqlx::PgPool,
    credentials: Arc<Credentials>,
}

impl Issues {
    pub fn new(db: sqlx::PgPool, credentials: Arc<Credentials>) -> Self {
        Self { db, credentials }
    }
}

const MAX_ISSUES: usize = 50;

/// Checks a list of issues from the agent or the reviewer, keeping only the fields GitHub gets and `work`, where each
/// goes in the work graph (#611).
fn issue_list(issues: &Value) -> Result<Vec<Value>> {
    let Some(issues) = issues.as_array().filter(|i| !i.is_empty()) else {
        return Err(Error::new("give at least one issue"));
    };
    if issues.len() > MAX_ISSUES {
        return Err(Error::new(format!(
            "propose at most {MAX_ISSUES} issues at a time"
        )));
    }
    issues
        .iter()
        .enumerate()
        .map(|(i, issue)| {
            let title = issue["title"].as_str().map(str::trim).unwrap_or_default();
            if title.is_empty() {
                return Err(Error::new(format!("issue {} has no title", i + 1)));
            }
            let labels: Vec<&str> = match &issue["labels"] {
                Value::Null => Vec::new(),
                Value::Array(labels) => labels
                    .iter()
                    .map(|l| l.as_str().map(str::trim).filter(|l| !l.is_empty()))
                    .collect::<Option<_>>()
                    .ok_or_else(|| Error::new(format!("issue {}'s labels must be names", i + 1)))?,
                _ => {
                    return Err(Error::new(format!(
                        "issue {}'s labels must be a list",
                        i + 1
                    )));
                }
            };
            let mut kept = json!({
                "title": title,
                "body": issue["body"].as_str().unwrap_or_default(),
                "labels": labels,
            });
            // Where it goes in the work graph is checked against the session's grants when it's proposed, and again
            // when it's placed.
            if let Some(work) = issue.get("work").filter(|w| !w.is_null()) {
                kept["work"] = work.clone();
            }
            Ok(kept)
        })
        .collect()
}

/// The reviewer sends the issues to file, so dropping one leaves it out.
fn edit_issues(payload: &Value, edits: &Value) -> Result<Value> {
    let mut payload = payload.clone();
    if let Some(issues) = edits.get("issues") {
        payload["issues"] = json!(issue_list(issues)?);
    }
    Ok(payload)
}

#[async_trait]
impl ProposalKind for Issues {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("github")
    }

    fn kind(&self) -> String {
        "github.issue.create".into()
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "propose_issues".into(),
            description: "Propose filing one or more GitHub issues in a repository this session can push to. A \
                          human reviews them together, and can edit or drop any of them; once approved, sloppod \
                          files them, creating labels that don't exist yet. Returns the proposal's id; check it \
                          with get_proposal."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "description": "Repository as owner/name (host/owner/name off GitHub); needed when the session can push to more than one"},
                    "issues": {
                        "type": "array",
                        "maxItems": MAX_ISSUES,
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string"},
                                "body": {"type": "string", "description": "Markdown"},
                                "labels": {"type": "array", "items": {"type": "string"}},
                                "work": {
                                    "type": "object",
                                    "description": "Where the issue goes in the work graph once it's filed: `item` links it from an item (with `role`, completes by default); `parent_id` makes it a new item that's part of that one. `graph` if you have several",
                                    "properties": {
                                        "item": {"type": "string"},
                                        "role": {"type": "string", "enum": ["completes", "related"]},
                                        "parent_id": {"type": "string"},
                                        "graph": {"type": "string"},
                                    },
                                },
                            },
                            "required": ["title"],
                        },
                    },
                },
                "required": ["issues"],
            }),
        }
    }

    fn target(&self, payload: &Value) -> Option<String> {
        payload["repo"].as_str().map(str::to_owned)
    }

    fn summary(&self, payload: &Value) -> String {
        let repo = payload["repo"].as_str().unwrap_or_default();
        match payload["issues"].as_array().map(Vec::as_slice) {
            Some([issue]) => format!(
                "issue \"{}\" on {repo}",
                issue["title"].as_str().unwrap_or_default()
            ),
            Some(issues) => format!("{} issues on {repo}", issues.len()),
            None => format!("issues on {repo}"),
        }
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let RepoGrant { repo, .. } = target_repo(session, arguments["repo"].as_str())?;
        let mut issues = issue_list(&arguments["issues"])?;
        for (i, issue) in issues.iter_mut().enumerate() {
            if let Some(work) = issue.get("work") {
                issue["work"] = crate::work::issues::placement(&self.db, session, work)
                    .await
                    .map_err(|e| Error::new(format!("issue {}'s `work`: {e}", i + 1)))?;
            }
        }
        Ok(json!({"repo": repo, "issues": issues}))
    }

    async fn detail(&self, _session: &SessionContext, _payload: &Value) -> Result<Value> {
        Ok(json!({}))
    }

    fn edit(&self, payload: &Value, edits: &Value) -> Result<Value> {
        edit_issues(payload, edits)
    }

    async fn execute(
        &self,
        session: &SessionContext,
        proposal: uuid::Uuid,
        payload: &Value,
    ) -> Result<Value> {
        self.carry_out(session, proposal, payload, Attempt::First)
            .await
    }

    async fn reconcile(
        &self,
        session: &SessionContext,
        proposal: uuid::Uuid,
        payload: &Value,
    ) -> Result<Value> {
        self.carry_out(session, proposal, payload, Attempt::AfterUncertain)
            .await
    }
}

impl Issues {
    async fn carry_out(
        &self,
        session: &SessionContext,
        proposal: uuid::Uuid,
        payload: &Value,
        attempt: Attempt,
    ) -> Result<Value> {
        let repo = payload["repo"].as_str().unwrap_or_default();
        let issues = issue_list(&payload["issues"])?;
        let app = super::acting_for(&self.credentials, session, repo).await?;
        let (mut result, filed) = file(&app, repo, proposal, &issues, attempt).await?;
        // Placed in the same step it's filed: a cut-off attempt places what it finds filed, and one placed already is
        // left where it is.
        let mut placed = Vec::new();
        for (index, number) in filed {
            let issue = &issues[index];
            let Some(work) = issue.get("work") else {
                continue;
            };
            let title = issue["title"].as_str().unwrap_or_default();
            placed.push(
                match crate::work::issues::place(&self.db, session, work, repo, number, title).await
                {
                    Ok(sentence) => sentence,
                    Err(e) => format!("#{number} wasn't placed in the work graph: {e}."),
                },
            );
        }
        if !placed.is_empty() {
            let message = format!(
                "{} {}",
                result["message"].as_str().unwrap_or_default(),
                placed.join(" ")
            );
            result["message"] = json!(message);
        }
        Ok(result)
    }
}

/// Files a proposal's issues, each marked as its own. After an uncertain attempt (ADR 38) it files nothing, since
/// GitHub would file an issue twice: it finds the ones that attempt filed by their marks, however long ago and whatever
/// else has the same title, and fails the rest for the user to check.
async fn file(
    app: &super::Acting,
    repo: &str,
    proposal: uuid::Uuid,
    issues: &[Value],
    attempt: Attempt,
) -> Result<(Value, Vec<(usize, u64)>)> {
    let (mut filed, mut failed) = (Vec::new(), Vec::new());
    let mut numbers = Vec::new();
    if attempt == Attempt::AfterUncertain {
        let earlier = app
            .issues_since(repo, super::made_since(proposal))
            .await
            .map_err(err)?;
        for (item, issue) in issues.iter().enumerate() {
            let marker = super::marker(proposal, item);
            match earlier.iter().find(|i| {
                i["body"]
                    .as_str()
                    .is_some_and(|body| body.contains(&marker))
            }) {
                Some(existing) => {
                    numbers.extend(existing["number"].as_u64().map(|n| (item, n)));
                    filed.push(
                        json!({"title": issue["title"], "url": existing["url"], "number": existing["number"]}),
                    )
                }
                None => failed.push(
                    json!({"title": issue["title"], "error": super::may_have_been("it may have been filed")}),
                ),
            }
        }
    } else {
        let mut labels: Vec<&str> = issues
            .iter()
            .flat_map(|i| i["labels"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect();
        labels.sort_unstable();
        labels.dedup();
        app.ensure_labels(repo, &labels).await.map_err(err)?;
        for (item, issue) in issues.iter().enumerate() {
            let mut marked = issue.clone();
            if let Some(marked) = marked.as_object_mut() {
                marked.remove("work");
            }
            marked["body"] = json!(super::marked(
                issue["body"].as_str().unwrap_or_default(),
                &super::marker(proposal, item)
            ));
            match app.create_issue(repo, &marked).await {
                Ok(result) => {
                    numbers.extend(result["number"].as_u64().map(|n| (item, n)));
                    let mut one = json!({
                        "title": issue["title"],
                        "url": result["url"],
                        "number": result["number"],
                    });
                    if !result["unlabelled"].is_null() {
                        one["unlabelled"] = result["unlabelled"].clone();
                    }
                    filed.push(one)
                }
                Err(e) => failed.push(json!({"title": issue["title"], "error": e.to_string()})),
            }
        }
    }
    if filed.is_empty() {
        return Err(Error::new(format!(
            "no issues were filed: {}",
            failed[0]["error"].as_str().unwrap_or_default()
        )));
    }
    let mut message = format!(
        "Filed {}.",
        filed
            .iter()
            .map(|i| format!("#{} {}", i["number"], i["url"].as_str().unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for unlabelled in filed.iter().filter(|i| !i["unlabelled"].is_null()) {
        message.push_str(&format!(
            " #{} didn't get the labels {}: the account sloppod acts as there may not write to {repo}.",
            unlabelled["number"], unlabelled["unlabelled"]
        ));
    }
    for failure in &failed {
        message.push_str(&format!(
            " \"{}\" failed: {}.",
            failure["title"].as_str().unwrap_or_default(),
            failure["error"].as_str().unwrap_or_default()
        ));
    }
    Ok((
        json!({"issues": filed, "failed": failed, "message": message}),
        numbers,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sloppod_protocol::api::ProposalStatus;

    #[test]
    fn checks_issue_lists() {
        let issues = issue_list(&json!([
            {"title": "  First  ", "body": "Details", "labels": ["dogfood", " ui "]},
            {"title": "Second"},
        ]))
        .unwrap();
        assert_eq!(
            issues,
            vec![
                json!({"title": "First", "body": "Details", "labels": ["dogfood", "ui"]}),
                json!({"title": "Second", "body": "", "labels": []}),
            ]
        );
        assert!(issue_list(&json!([])).is_err());
        assert!(issue_list(&json!([{"title": " "}])).is_err());
        assert!(issue_list(&json!([{"title": "a", "labels": "ui"}])).is_err());
        assert!(issue_list(&json!([{"title": "a", "labels": [""]}])).is_err());
        assert!(issue_list(&json!(vec![json!({"title": "a"}); MAX_ISSUES + 1])).is_err());
    }

    #[test]
    fn edits_issues() {
        let payload = json!({"repo": "a/one", "issues": [{"title": "One", "body": "", "labels": []}, {"title": "Two", "body": "", "labels": []}]});
        assert_eq!(edit_issues(&payload, &json!({})).unwrap(), payload);
        let edited = edit_issues(&payload, &json!({"issues": [{"title": "Two, edited"}]})).unwrap();
        assert_eq!(edited["repo"], "a/one");
        assert_eq!(
            edited["issues"],
            json!([{"title": "Two, edited", "body": "", "labels": []}])
        );
        assert!(edit_issues(&payload, &json!({"issues": []})).is_err());
    }

    /// A fake GitHub's issues: what's filed, each with when it was last updated, which `since` filters on.
    #[derive(Default)]
    struct Fake {
        issues: std::sync::Mutex<Vec<Value>>,
    }

    impl Fake {
        fn add(&self, title: &str, body: &str, updated_at: chrono::DateTime<chrono::Utc>) -> u64 {
            let mut issues = self.issues.lock().unwrap();
            let number = issues.len() as u64 + 1;
            issues.push(json!({
                "number": number,
                "html_url": format!("https://github.com/o/r/issues/{number}"),
                "title": title,
                "body": body,
                "updated_at": updated_at.to_rfc3339(),
            }));
            number
        }
    }

    async fn github() -> (Arc<Fake>, crate::github::GitHubApp) {
        use axum::extract::{Query, State};
        use axum::routing::get;
        use axum::{Json, Router};
        type Shared = State<Arc<Fake>>;

        async fn list(
            State(fake): Shared,
            Query(query): Query<std::collections::HashMap<String, String>>,
        ) -> Json<Value> {
            let since = query
                .get("since")
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
            let issues = fake.issues.lock().unwrap();
            Json(json!(
                issues
                    .iter()
                    .filter(|i| since.is_none_or(|since| {
                        chrono::DateTime::parse_from_rfc3339(i["updated_at"].as_str().unwrap())
                            .unwrap()
                            >= since
                    }))
                    .cloned()
                    .collect::<Vec<_>>()
            ))
        }

        async fn create(State(fake): Shared, Json(issue): Json<Value>) -> Json<Value> {
            let number = fake.add(
                issue["title"].as_str().unwrap_or_default(),
                issue["body"].as_str().unwrap_or_default(),
                chrono::Utc::now(),
            );
            Json(
                json!({"number": number, "html_url": format!("https://github.com/o/r/issues/{number}")}),
            )
        }

        let fake = Arc::new(Fake::default());
        let router = Router::new()
            .route("/repos/{owner}/{name}/issues", get(list).post(create))
            .route(
                "/repos/{owner}/{name}/labels",
                get(|| async { Json(json!([])) }),
            )
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let app = crate::github::GitHubApp::for_user_with_api(&api, "token".into(), "octo".into())
            .unwrap();
        (fake, app)
    }

    fn proposal_at(at: chrono::DateTime<chrono::Utc>) -> uuid::Uuid {
        let secs = u64::try_from(at.timestamp()).unwrap();
        uuid::Uuid::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, secs, 0))
    }

    fn numbers(result: &Value) -> Vec<u64> {
        result["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["number"].as_u64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn issues_are_filed_marked_as_the_proposal_s() {
        let (fake, app) = github().await;
        let app = super::super::Acting::GitHub(Arc::new(app));
        let issues = issue_list(&json!([{"title": "Flaky test", "body": "Ours"}])).unwrap();
        let proposal = proposal_at(chrono::Utc::now());
        let filed = file(&app, "o/r", proposal, &issues, Attempt::First)
            .await
            .unwrap()
            .0;
        assert_eq!(numbers(&filed), [1]);
        let ours = fake.issues.lock().unwrap()[0]["body"].clone();
        assert_eq!(
            ours.as_str().unwrap(),
            format!("Ours\n\n{}", super::super::marker(proposal, 0))
        );
    }

    /// After an attempt cut off days ago, which filed only the first before it went away: that one is found by its
    /// mark, not someone else's with the same title, and the second isn't filed again but failed for the user to check,
    /// since the old attempt's request may still land.
    #[tokio::test]
    async fn after_an_uncertain_attempt_nothing_is_filed_again() {
        let (fake, app) = github().await;
        let app = super::super::Acting::GitHub(Arc::new(app));
        let then = chrono::Utc::now() - chrono::Duration::days(3);
        let proposal = proposal_at(then);
        let issues = issue_list(&json!([{"title": "One"}, {"title": "Two"}])).unwrap();
        fake.add("Two", "Someone else's report", then);
        fake.add("One", &super::super::marker(proposal, 0), then);
        let again = file(&app, "o/r", proposal, &issues, Attempt::AfterUncertain)
            .await
            .unwrap()
            .0;
        assert_eq!(numbers(&again), [2]);
        assert_eq!(again["failed"][0]["title"], "Two");
        assert!(
            again["failed"][0]["error"]
                .as_str()
                .unwrap()
                .starts_with("it may have been filed already")
        );
        assert_eq!(fake.issues.lock().unwrap().len(), 2);

        let none = issue_list(&json!([{"title": "Three"}])).unwrap();
        let failed = file(
            &app,
            "o/r",
            proposal_at(then),
            &none,
            Attempt::AfterUncertain,
        )
        .await
        .unwrap_err();
        assert!(
            failed.0.contains("may have been filed already"),
            "{}",
            failed.0
        );
        assert_eq!(fake.issues.lock().unwrap().len(), 2);
    }

    /// The replica filing an issue died mid-way: the next carries the proposal out, finds nothing carrying its mark,
    /// and fails it for the user rather than filing it again, since the dead one's request may still land.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn an_issue_cut_off_mid_way_fails_for_the_user_instead_of_being_filed_again(
        db: sqlx::PgPool,
    ) {
        use super::super::tests::{approved, lapse, replica};
        use sloppod_accounts::credentials::GITHUB_APP;

        let (fake, app) = github().await;
        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 32]);
        let credentials = Credentials::new(
            db.clone(),
            sloppod_base::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap();
        credentials
            .add_github_client("dev", GITHUB_APP, json!({}), app)
            .await;
        let issues = Issues::new(db.clone(), Arc::new(credentials));
        let payload =
            json!({"repo": "o/r", "issues": issue_list(&json!([{"title": "One"}])).unwrap()});
        let id = approved(&db, "github.issue.create", payload).await;

        let (dead, alive) = (replica(&db).await, replica(&db).await);
        let cut_off = sloppod_db::executions::take(&db, id, dead)
            .await
            .unwrap()
            .unwrap();
        drop(cut_off);
        lapse(&db, dead).await;

        let mut carried = None;
        for _ in 0..100 {
            carried =
                super::super::execute_claimed(&db, alive, id, &issues, super::super::untold())
                    .await
                    .unwrap();
            if carried.is_some() {
                break;
            }
            // The dead replica's connection, and with it the proposal's lock, goes shortly after.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let finished = carried.expect("carried out").finished;
        assert_eq!(finished.status, ProposalStatus::Failed);
        let error = finished.error.unwrap();
        assert!(error.contains("it may have been filed already"), "{error}");
        assert!(fake.issues.lock().unwrap().is_empty(), "nothing was filed");
    }

    /// An issue filed with `work` is placed under the parent it names as it's filed, and carrying the proposal out
    /// again after an uncertain attempt doesn't place it twice.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_filed_issue_is_placed_where_its_work_says(db: sqlx::PgPool) {
        use sloppod_accounts::credentials::GITHUB_APP;
        use sloppod_contracts::{Grant, capability};

        let (_fake, app) = github().await;
        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 32]);
        let credentials = Credentials::new(
            db.clone(),
            sloppod_base::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap();
        credentials
            .add_github_client("dev", GITHUB_APP, json!({}), app)
            .await;
        let issues = Issues::new(db.clone(), Arc::new(credentials));

        let dev = crate::work::Actor {
            user: "dev",
            session: None,
        };
        let graph = crate::work::create_graph(&db, "dev", "g").await.unwrap().id;
        let new = |title: &str, parent| crate::work::NewItem {
            title: title.into(),
            description: String::new(),
            parent_id: parent,
            after: None,
        };
        let parent = crate::work::create_item(&db, dev, graph, &new("Parent", None))
            .await
            .unwrap()
            .id;
        crate::work::create_item(&db, dev, graph, &new("Part", Some(parent)))
            .await
            .unwrap();
        let session = SessionContext {
            session_id: uuid::Uuid::now_v7().to_string(),
            owner: "dev".into(),
            role: Default::default(),
            grants: vec![
                Grant::new(
                    capability::REPO,
                    json!({"repo": "o/r", "access": "rw", "branch": "sloppod/abcd1234"}),
                ),
                Grant::new(
                    capability::WORK,
                    json!({"graph": graph, "name": "g", "level": "track"}),
                ),
            ],
        };

        let refused = issues
            .prepare(
                &session,
                json!({"issues": [{"title": "Lost", "work": {"item": uuid::Uuid::now_v7().to_string()}}]}),
            )
            .await
            .unwrap_err();
        assert!(refused.0.starts_with("issue 1's `work`"), "{}", refused.0);

        let payload = issues
            .prepare(
                &session,
                json!({"issues": [
                    {"title": "Placed", "work": {"parent_id": parent.to_string()}},
                    {"title": "Unplaced"},
                ]}),
            )
            .await
            .unwrap();
        assert_eq!(
            payload["issues"][0]["work"],
            json!({"graph": graph, "parent_id": parent})
        );
        let proposal = proposal_at(chrono::Utc::now());
        let filed = issues
            .carry_out(&session, proposal, &payload, Attempt::First)
            .await
            .unwrap();
        let message = filed["message"].as_str().unwrap();
        assert!(message.contains("#1 is linked from item"), "{message}");
        assert_eq!(message.matches("linked from").count(), 1, "{message}");
        let again = issues
            .carry_out(&session, proposal, &payload, Attempt::AfterUncertain)
            .await
            .unwrap();
        assert!(
            again["message"]
                .as_str()
                .unwrap()
                .contains("#1 was linked already"),
            "{again}"
        );

        let items = crate::work::graph_items(&db, "dev", graph)
            .await
            .unwrap()
            .unwrap();
        let placed: Vec<_> = items
            .iter()
            .filter(|i| i.links.iter().any(|l| l.target == "o/r#1"))
            .collect();
        assert_eq!(placed.len(), 1);
        assert_eq!(
            (placed[0].title.as_str(), placed[0].parent_id),
            ("Placed", Some(parent))
        );
        assert!(
            !items
                .iter()
                .any(|i| i.links.iter().any(|l| l.target == "o/r#2"))
        );
    }
}
