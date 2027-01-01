//! Requests to a Forgejo's REST API: where they go, what they carry and how its lists and refusals are read.

use std::time::Duration;

use anyhow::{Context, bail};
use futures::{StreamExt, TryStreamExt};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sloppod_contracts::forge::RepoName;

use crate::Forgejo;

/// Lookups the authorizer makes while deciding a request, which Envoy gives 10 s in all.
pub(crate) const AUTHZ_TIMEOUT: Duration = Duration::from_secs(5);
/// Items asked for per page: what a Forgejo gives at most, unless its administrator says otherwise.
const PAGE: usize = 50;
/// Requests made at once for one answer.
pub(crate) const AT_ONCE: usize = 8;
/// The most read of one answer, so that a host that isn't a Forgejo can't fill the runtime's memory.
const MAX_ANSWER: usize = 64 * 1024 * 1024;

/// Unreserved characters stay as they are in a URL's path.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_');
const BRANCH: &AsciiSet = &SEGMENT.remove(b'/');

/// A branch name as part of a URL's path: its `/`s stay, since Forgejo reads them as part of the name there.
pub(crate) fn branch_in_path(branch: &str) -> String {
    utf8_percent_encode(branch, BRANCH).to_string()
}

/// A name that's one segment of a URL's path, a `/` in it included.
pub(crate) fn segment(name: &str) -> String {
    utf8_percent_encode(name, SEGMENT).to_string()
}

fn query(pairs: &[(&str, &str)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let pairs: Vec<String> = pairs
        .iter()
        .map(|(key, value)| format!("{key}={}", utf8_percent_encode(value, NON_ALPHANUMERIC)))
        .collect();
    format!("?{}", pairs.join("&"))
}

/// What a request is, besides where it goes.
#[derive(Clone, Copy, Default)]
pub(crate) struct Ask<'a> {
    pub query: &'a [(&'a str, &'a str)],
    pub payload: Option<&'a Value>,
    pub timeout: Option<Duration>,
    /// Asked as nobody, for what a token limited to repositories may not read though everybody can.
    pub anonymous: bool,
}

pub(crate) struct Answer {
    pub status: StatusCode,
    /// How many items there are in all, of a list.
    pub total: Option<u64>,
    /// What the Forgejo says is wrong, when it says so.
    pub message: String,
    host: String,
    body: Vec<u8>,
}

impl Answer {
    pub fn is_missing(&self) -> bool {
        self.status == StatusCode::NOT_FOUND
    }

    /// The Forgejo's refusal, in its words.
    pub fn refusal(&self) -> anyhow::Error {
        let why = if self.status.is_redirection() {
            "it answers with a redirect, which isn't followed; the repository may have been renamed"
        } else if !self.message.is_empty() {
            &self.message
        } else if self.status == StatusCode::UNAUTHORIZED {
            "the token is wrong, expired or revoked"
        } else {
            "no message"
        };
        anyhow::anyhow!("{} refused it ({}): {why}", self.host, self.status)
    }

    pub fn ok(self) -> anyhow::Result<Self> {
        if self.status.is_success() {
            Ok(self)
        } else {
            Err(self.refusal())
        }
    }

    pub fn json<T: DeserializeOwned>(&self) -> anyhow::Result<T> {
        serde_json::from_slice(&self.body)
            .with_context(|| format!("{} answered with something unexpected", self.host))
    }
}

/// A list read page by page.
pub(crate) struct List {
    pub items: Vec<Value>,
    /// All of it was read: no page was left out, and it has as many items as the Forgejo says there are.
    pub complete: bool,
}

/// What the Forgejo says is wrong, in one line, without the token should it repeat that.
fn message(body: &[u8], token: &str) -> String {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return String::new();
    };
    let errors = body["errors"].as_array().into_iter().flatten();
    let said: Vec<&str> = std::iter::once(&body["message"])
        .chain(errors)
        .filter_map(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .collect();
    let said = said.join(": ").replace(token, "…");
    let mut line: String = said
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(400)
        .collect();
    if line.chars().count() == 400 {
        line.push('…');
    }
    line
}

impl Forgejo {
    /// `repo` as this Forgejo names it; an error when it's on another host.
    pub(crate) fn repo_name<'a>(&self, repo: &'a str) -> anyhow::Result<RepoName<'a>> {
        let name = RepoName::parse(repo).with_context(|| format!("{repo:?} isn't a repository"))?;
        match name.host {
            Some(host) if host.eq_ignore_ascii_case(&self.host) => Ok(name),
            _ => bail!("{repo} isn't on {}", self.host),
        }
    }

    /// The API's path of something of `repo`.
    pub(crate) fn repo_path(&self, repo: &str, rest: &str) -> anyhow::Result<String> {
        Ok(format!("/repos/{}{rest}", self.repo_name(repo)?.path))
    }

    /// A request to the API, `path` starting after `/api/v1`. Any answer is `Ok`, a refusal too.
    pub(crate) async fn ask(
        &self,
        method: Method,
        path: &str,
        ask: Ask<'_>,
    ) -> anyhow::Result<Answer> {
        if !ask.anonymous {
            tracing::info!(as_user = self.login, host = self.host, %method, %path, "runtime call with a Forgejo token");
        }
        let url = format!("{}/api/v1{path}{}", self.base, query(ask.query));
        let mut request = self
            .http
            .request(method, url)
            .header(reqwest::header::ACCEPT, "application/json");
        if !ask.anonymous {
            let mut token = reqwest::header::HeaderValue::from_str(&self.api_authorization())?;
            token.set_sensitive(true);
            request = request.header(reqwest::header::AUTHORIZATION, token);
        }
        if let Some(timeout) = ask.timeout {
            request = request.timeout(timeout);
        }
        if let Some(payload) = ask.payload {
            request = request.json(payload);
        }
        let mut response = request
            .send()
            .await
            .with_context(|| format!("couldn't reach {}", self.host))?;
        let status = response.status();
        let total = response
            .headers()
            .get("x-total-count")
            .and_then(|total| total.to_str().ok()?.parse().ok());
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("{} stopped answering", self.host))?
        {
            if body.len() + chunk.len() > MAX_ANSWER {
                bail!("{} answered with more than sloppod reads", self.host);
            }
            body.extend_from_slice(&chunk);
        }
        let message = if status.is_success() {
            String::new()
        } else {
            message(&body, &self.token)
        };
        Ok(Answer {
            status,
            total,
            message,
            host: self.host.clone(),
            body,
        })
    }

    pub(crate) async fn get(&self, path: &str, query: &[(&str, &str)]) -> anyhow::Result<Answer> {
        let ask = Ask {
            query,
            ..Ask::default()
        };
        self.ask(Method::GET, path, ask).await
    }

    pub(crate) async fn get_json(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> anyhow::Result<Value> {
        self.get(path, query).await?.ok()?.json()
    }

    pub(crate) async fn send(
        &self,
        method: Method,
        path: &str,
        payload: &Value,
    ) -> anyhow::Result<Value> {
        let ask = Ask {
            payload: Some(payload),
            ..Ask::default()
        };
        self.ask(method, path, ask).await?.ok()?.json()
    }

    /// A list, up to `pages` pages of it: the first, then the rest at once by the total the Forgejo gives with it.
    /// `items` takes a page's items out of the answer.
    pub(crate) async fn list(
        &self,
        path: &str,
        query: &[(&str, &str)],
        pages: usize,
        items: fn(Value) -> Option<Vec<Value>>,
    ) -> anyhow::Result<List> {
        let page = |page: usize| async move {
            let (page, limit) = (page.to_string(), PAGE.to_string());
            let mut query = query.to_vec();
            query.extend([("page", page.as_str()), ("limit", limit.as_str())]);
            let answer = self.get(path, &query).await?.ok()?;
            let items = items(answer.json()?).with_context(|| {
                format!("{} answered with something that isn't a list", self.host)
            })?;
            anyhow::Ok((answer.total, items))
        };
        let (total, mut all) = page(1).await?;
        let Some(total) = total.map(|total| total as usize) else {
            // The total is missing: on until a page brings nothing, since a short one may be the server's own limit.
            let mut last = all.is_empty();
            for number in 2..=pages {
                if last {
                    break;
                }
                let (_, more) = page(number).await?;
                last = more.is_empty();
                all.extend(more);
            }
            return Ok(List {
                items: all,
                complete: last,
            });
        };
        // The page the server gave may be shorter than the one asked for.
        if !all.is_empty() && all.len() < total {
            let last = total.div_ceil(all.len()).min(pages);
            let rest: Vec<_> = futures::stream::iter((2..=last).map(page))
                .buffered(AT_ONCE)
                .try_collect()
                .await?;
            all.extend(rest.into_iter().flat_map(|(_, items)| items));
        }
        Ok(List {
            complete: all.len() >= total,
            items: all,
        })
    }

    /// All of a list; an error when it's longer than sloppod reads or changed while it was read.
    pub(crate) async fn whole_list(
        &self,
        path: &str,
        query: &[(&str, &str)],
        pages: usize,
    ) -> anyhow::Result<Vec<Value>> {
        let list = self.list(path, query, pages, plain).await?;
        if !list.complete {
            bail!(
                "{} didn't give all of a list: it changed meanwhile, or it's longer than sloppod reads",
                self.host
            );
        }
        Ok(list.items)
    }

    /// Whether the token sees `repo` at all. A Forgejo answers a revoked token as it does nobody, so something of a
    /// private repository is then "not found"; that must not be taken for it not being there.
    pub(crate) async fn check_seen(&self, repo: &str) -> anyhow::Result<()> {
        let answer = self.get(&self.repo_path(repo, "")?, &[]).await?;
        if answer.is_missing() {
            bail!("{repo} isn't there, or the token doesn't reach it any more");
        }
        answer.ok().map(|_| ())
    }
}

/// The items of a list that's nothing else.
pub(crate) fn plain(page: Value) -> Option<Vec<Value>> {
    match page {
        Value::Array(items) => Some(items),
        // How an empty one can come out.
        Value::Null => Some(Vec::new()),
        _ => None,
    }
}
