//! Issues, their labels and comments.

use anyhow::Context;
use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sloppod_contracts::forge::{Issue, IssueChange};
use sloppod_github::without_agent_credits;

use crate::Forgejo;
use crate::http::{Ask, segment};

const MAX_ISSUE_PAGES: usize = 200;
const MAX_LABEL_PAGES: usize = 20;

impl Forgejo {
    fn read_issue(&self, repo: &str, issue: &Value) -> anyhow::Result<Issue> {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let number = issue["number"].as_u64().context("issue without number")?;
        let name = self.repo_name(repo)?;
        Ok(Issue {
            number,
            url: if issue["pull_request"].is_null() {
                name.issue_url(number)
            } else {
                name.pull_url(number)
            },
            title: text(&issue["title"]),
            body: text(&issue["body"]),
            open: issue["state"] == "open",
            labels: labels_of(issue),
        })
    }

    pub async fn issue(&self, repo: &str, number: u64) -> sloppod_contracts::Result<Issue> {
        let reading = async {
            let path = self.repo_path(repo, &format!("/issues/{number}"))?;
            self.read_issue(repo, &self.get_json(&path, &[]).await?)
        };
        reading.await.map_err(crate::err)
    }

    /// Issues without pull requests.
    async fn issues(&self, repo: &str, query: &[(&str, &str)]) -> anyhow::Result<Vec<Issue>> {
        let path = self.repo_path(repo, "/issues")?;
        let mut query = query.to_vec();
        query.extend([("type", "issues"), ("sort", "oldest")]);
        let issues = self.whole_list(&path, &query, MAX_ISSUE_PAGES).await?;
        issues
            .iter()
            .filter(|issue| issue["pull_request"].is_null())
            .map(|issue| self.read_issue(repo, issue))
            .collect()
    }

    pub async fn open_issues(&self, repo: &str) -> sloppod_contracts::Result<Vec<Issue>> {
        self.issues(repo, &[("state", "open")])
            .await
            .map_err(crate::err)
    }

    /// Issues, not pull requests, updated since `since`, open or closed.
    pub async fn issues_since(
        &self,
        repo: &str,
        since: DateTime<Utc>,
    ) -> sloppod_contracts::Result<Vec<Issue>> {
        let since = since.to_rfc3339_opts(SecondsFormat::Secs, true);
        self.issues(repo, &[("state", "all"), ("since", &since)])
            .await
            .map_err(crate::err)
    }

    /// Opens an issue. Labels it isn't given show in what comes back: a Forgejo leaves them out, without a word, when
    /// the account can't write to the repository.
    pub async fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> sloppod_contracts::Result<Issue> {
        let creating = async {
            let payload = json!({
                "title": title,
                "body": without_agent_credits(body),
                "labels": self.label_ids(repo, labels).await?,
            });
            let path = self.repo_path(repo, "/issues")?;
            let issue = self.send(Method::POST, &path, &payload).await?;
            self.read_issue(repo, &issue)
        };
        creating.await.map_err(crate::err)
    }

    /// Changes an issue, or a pull request's issue half (labels, comments share its number).
    pub async fn update_issue(
        &self,
        repo: &str,
        number: u64,
        change: &IssueChange,
    ) -> sloppod_contracts::Result<()> {
        self.change_issue(repo, number, change)
            .await
            .map_err(crate::err)
    }

    async fn change_issue(
        &self,
        repo: &str,
        number: u64,
        change: &IssueChange,
    ) -> anyhow::Result<()> {
        let issue = self.repo_path(repo, &format!("/issues/{number}"))?;
        let mut payload = json!({});
        if let Some(title) = &change.title {
            payload["title"] = json!(title);
        }
        if let Some(body) = &change.body {
            payload["body"] = json!(without_agent_credits(body));
        }
        if let Some(open) = change.open {
            payload["state"] = json!(if open { "open" } else { "closed" });
        }
        if payload != json!({}) {
            self.send(Method::PATCH, &issue, &payload).await?;
        }
        if !change.add_labels.is_empty() {
            let labels = self.label_ids(repo, &change.add_labels).await?;
            let path = format!("{issue}/labels");
            self.send(Method::POST, &path, &json!({"labels": labels}))
                .await
                .context("adding labels")?;
        }
        if !change.remove_labels.is_empty() {
            // As the Forgejo spells them; one the issue doesn't have is fine.
            for label in labels_of(&self.get_json(&issue, &[]).await?) {
                let removed = change
                    .remove_labels
                    .iter()
                    .any(|name| name.to_lowercase() == label.to_lowercase());
                if removed {
                    // By name: an id would be taken for the name of a label called that, and not work for one of the
                    // organisation's.
                    let path = format!("{issue}/labels/{}", segment(&label));
                    let ask = Ask {
                        payload: Some(&json!({})),
                        ..Ask::default()
                    };
                    self.ask(Method::DELETE, &path, ask)
                        .await?
                        .ok()
                        .with_context(|| format!("removing the label {label}"))?;
                }
            }
        }
        Ok(())
    }

    /// The ids of labels by name, whatever the case: the repository's, else its organisation's. One neither has is made
    /// in the repository.
    async fn label_ids(&self, repo: &str, names: &[String]) -> anyhow::Result<Vec<u64>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let path = self.repo_path(repo, "/labels")?;
        let mut known = self.whole_list(&path, &[], MAX_LABEL_PAGES).await?;
        known.extend(self.organisation_labels(repo).await?);
        let mut ids = Vec::new();
        for name in names {
            let same = |label: &&Value| {
                label["name"]
                    .as_str()
                    .is_some_and(|known| known.to_lowercase() == name.to_lowercase())
            };
            let id = match known.iter().find(same) {
                Some(label) => label["id"].as_u64(),
                None => {
                    let label = json!({"name": name, "color": "#ededed"});
                    let made = self
                        .send(Method::POST, &path, &label)
                        .await
                        .with_context(|| format!("creating the label {name}"))?;
                    let id = made["id"].as_u64();
                    known.push(made);
                    id
                }
            };
            let id = id.with_context(|| format!("the label {name} without its id"))?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// The labels an organisation gives all its repositories. None for a person's repository, and none that can be told
    /// with a token that may not read organisations, such as one limited to repositories.
    async fn organisation_labels(&self, repo: &str) -> anyhow::Result<Vec<Value>> {
        let owner = self.repo_name(repo)?.path.split('/').next();
        let path = format!("/orgs/{}/labels", segment(owner.unwrap_or_default()));
        let first = self.get(&path, &[("limit", "1")]).await?;
        if matches!(
            first.status,
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
        ) {
            return Ok(Vec::new());
        }
        first.ok()?;
        self.whole_list(&path, &[], MAX_LABEL_PAGES).await
    }

    pub async fn comment(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> sloppod_contracts::Result<()> {
        let commenting = async {
            let path = self.repo_path(repo, &format!("/issues/{number}/comments"))?;
            let payload = json!({"body": without_agent_credits(body)});
            self.send(Method::POST, &path, &payload).await
        };
        commenting.await.map(|_| ()).map_err(crate::err)
    }

    /// The bodies of an issue's comments, oldest first.
    pub async fn comments(
        &self,
        repo: &str,
        number: u64,
    ) -> sloppod_contracts::Result<Vec<String>> {
        let reading = async {
            // The API gives them all at once.
            let path = self.repo_path(repo, &format!("/issues/{number}/comments"))?;
            let comments: Vec<Value> = self.get(&path, &[]).await?.ok()?.json()?;
            anyhow::Ok(comments)
        };
        Ok(reading
            .await
            .map_err(crate::err)?
            .iter()
            .filter_map(|comment| comment["body"].as_str().map(str::to_owned))
            .collect())
    }
}

fn labels_of(issue: &Value) -> Vec<String> {
    issue["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|label| label["name"].as_str().map(str::to_owned))
        .collect()
}
