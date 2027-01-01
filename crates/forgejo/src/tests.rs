//! A fake Forgejo, answering as 17 does (read from its sources and checked against real ones), and this crate's tests.
//! It keeps real histories: commits with parents and files, so comparisons, trees and diffs come out as they would.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

use crate::Forgejo;

/// The fake's host in repositories' names.
pub const HOST: &str = "git.example.com";
/// The one token it takes, of the account [`LOGIN`].
pub const TOKEN: &str = "fake-forgejo-token";
pub const LOGIN: &str = "Octo";

/// A file's mode and content, by path.
type Files = BTreeMap<String, (String, Vec<u8>)>;
/// A file as a commit makes it, its mode and content; none for one it deletes.
type Changed<'a> = Option<(&'a str, Vec<u8>)>;

#[derive(Debug, Clone)]
pub struct FakeCommit {
    pub parents: Vec<String>,
    pub message: String,
    pub files: Files,
    /// Later ones are higher.
    at: usize,
}

#[derive(Debug, Clone)]
pub struct FakePull {
    pub number: u64,
    /// As the Forgejo has it, a draft's prefix included.
    pub title: String,
    pub body: String,
    pub open: bool,
    pub merged: bool,
    pub base: String,
    pub head: String,
    /// `owner/name`; none once a fork is gone.
    pub head_repo: Option<String>,
    pub head_sha: String,
    /// Opened by a push to `refs/for/`.
    pub agit: bool,
    pub mergeable: bool,
    /// What its merge was scheduled with.
    pub scheduled: Option<Value>,
    pub reviews: Vec<Value>,
    /// It fails to be read, which makes it null in a list.
    pub broken: bool,
}

#[derive(Debug, Clone)]
pub struct FakeIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub open: bool,
    pub labels: Vec<String>,
    pub comments: Vec<String>,
    pub is_pull: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FakeRepo {
    pub private: bool,
    /// The token's account can push to it.
    pub push: bool,
    pub default_branch: String,
    /// `default_merge_style` and the `allow_…` settings.
    pub merging: Value,
    pub branches: BTreeMap<String, String>,
    pub commits: HashMap<String, FakeCommit>,
    pub pulls: BTreeMap<u64, FakePull>,
    pub issues: BTreeMap<u64, FakeIssue>,
    /// By id.
    pub labels: BTreeMap<u64, String>,
    /// Commit statuses by commit, as the API gives them.
    pub statuses: HashMap<String, Vec<Value>>,
    /// Workflow runs and jobs by id, as the API gives them.
    pub runs: HashMap<u64, Value>,
    pub jobs: HashMap<u64, Value>,
}

/// What a fake Forgejo has.
#[derive(Debug, Clone)]
pub struct Data {
    /// By `owner/name`.
    pub repos: BTreeMap<String, FakeRepo>,
    /// Labels of organisations by id, by the organisation's name.
    pub organisations: BTreeMap<String, BTreeMap<u64, String>>,
    pub version: String,
    /// The token was made for chosen repositories: it can't read its account.
    pub limited: bool,
    /// Accounts aren't shown to who isn't signed in.
    pub hides_accounts: bool,
    /// As 15 does, it doesn't know `head` when listing pull requests and has no jobs.
    pub is_15: bool,
    /// The longest page of a list it gives.
    pub longest_page: usize,
    /// The biggest file whose content it gives.
    pub biggest_blob: usize,
    /// A push that lands just as a merge is scheduled: a repository, a branch and the commit it moves to.
    pub push_as_scheduled: Option<(String, String, String)>,
    trees: HashMap<String, Files>,
    blobs: HashMap<String, Vec<u8>>,
    made: usize,
}

impl Default for Data {
    fn default() -> Self {
        Self {
            repos: BTreeMap::new(),
            organisations: BTreeMap::new(),
            version: "17.0.4+gitea-1.22.0".into(),
            limited: false,
            hides_accounts: false,
            is_15: false,
            longest_page: 50,
            biggest_blob: 10 * 1024 * 1024,
            push_as_scheduled: None,
            trees: HashMap::new(),
            blobs: HashMap::new(),
            made: 0,
        }
    }
}

#[derive(Default)]
pub struct Fake {
    data: Mutex<Data>,
    /// Every request, as `GET /repos/o/r?x=y`, with ` anonymous` after one that brought no token.
    requests: Mutex<Vec<String>>,
    /// Answers given in place of its own, by the start of the request.
    instead: Mutex<Vec<(String, u16, Value)>>,
    base: OnceLock<String>,
}

fn id(of: &impl Hash) -> String {
    let mut text = String::new();
    for round in 0..3 {
        let mut hasher = DefaultHasher::new();
        (round, of).hash(&mut hasher);
        text.push_str(&format!("{:016x}", hasher.finish()));
    }
    text.truncate(40);
    text
}

impl Data {
    fn next(&mut self) -> usize {
        self.made += 1;
        self.made
    }

    fn keep_tree(&mut self, files: &Files) -> String {
        let sha = id(&("tree", files));
        for (_, content) in files.values() {
            self.blobs.insert(id(&("blob", content)), content.clone());
        }
        self.trees.insert(sha.clone(), files.clone());
        sha
    }
}

impl FakeRepo {
    fn resolve(&self, reference: &str) -> Option<String> {
        self.branches.get(reference).cloned().or_else(|| {
            self.commits
                .contains_key(reference)
                .then(|| reference.into())
        })
    }

    /// A commit and all it builds on.
    fn reach(&self, sha: &str) -> BTreeSet<String> {
        let (mut seen, mut left) = (BTreeSet::new(), vec![sha.to_owned()]);
        while let Some(sha) = left.pop() {
            if seen.insert(sha.clone()) {
                left.extend(self.commits[&sha].parents.clone());
            }
        }
        seen
    }

    fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        let (a, b) = (self.reach(a), self.reach(b));
        a.intersection(&b)
            .max_by_key(|sha| self.commits[*sha].at)
            .cloned()
    }

    fn newest_first(&self, shas: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut shas: Vec<String> = shas.into_iter().collect();
        shas.sort_by_key(|sha| std::cmp::Reverse(self.commits[sha].at));
        shas
    }

    fn commit_json(&self, sha: &str) -> Value {
        let commit = &self.commits[sha];
        let parents: Vec<Value> = commit.parents.iter().map(|p| json!({"sha": p})).collect();
        json!({"sha": sha, "commit": {"message": format!("{}\n", commit.message)}, "parents": parents})
    }

    /// The head's commit now: a branch's of this repository, or the one the pull request was given.
    fn head_sha(&self, name: &str, pull: &FakePull) -> String {
        if pull.open && !pull.agit && pull.head_repo.as_deref() == Some(name) {
            return self
                .branches
                .get(&pull.head)
                .unwrap_or(&pull.head_sha)
                .clone();
        }
        pull.head_sha.clone()
    }

    fn pull_json(&self, name: &str, pull: &FakePull) -> Value {
        if pull.broken {
            return Value::Null;
        }
        let upper = pull.title.to_uppercase();
        let draft = upper.starts_with("WIP:") || upper.starts_with("[WIP]");
        let gone = pull.agit
            || pull.head_repo.as_deref() == Some(name) && !self.branches.contains_key(&pull.head);
        json!({
            "number": pull.number, "title": pull.title, "body": pull.body, "draft": draft,
            "state": if pull.open { "open" } else { "closed" }, "merged": pull.merged,
            "mergeable": pull.mergeable && !draft, "flow": u8::from(pull.agit),
            "user": {"login": LOGIN},
            "base": {"label": pull.base, "ref": pull.base, "repo": {"full_name": name}},
            "head": {
                "label": pull.head,
                "ref": if gone { format!("refs/pull/{}/head", pull.number) } else { pull.head.clone() },
                "sha": self.head_sha(name, pull),
                "repo": pull.head_repo.as_ref().map(|name| json!({"full_name": name})),
            },
        })
    }

    fn issue_json(&self, issue: &FakeIssue, organisation: &BTreeMap<u64, String>) -> Value {
        let labels: Vec<Value> = issue
            .labels
            .iter()
            .map(|name| {
                let id = self
                    .labels
                    .iter()
                    .chain(organisation)
                    .find(|(_, l)| *l == name);
                json!({"id": id.map(|(id, _)| id), "name": name})
            })
            .collect();
        json!({
            "number": issue.number, "title": issue.title, "body": issue.body, "labels": labels,
            "state": if issue.open { "open" } else { "closed" },
            "pull_request": if issue.is_pull { json!({"merged": false}) } else { Value::Null },
        })
    }
}

impl Fake {
    /// One with `repo` (`owner/name`): private, writable, and with a commit of a `README.md` on `main`.
    pub fn with_repo(repo: &str) -> Self {
        let fake = Self::default();
        fake.add_repo(repo);
        fake
    }

    pub fn add_repo(&self, repo: &str) {
        self.data(|data| {
            let added = FakeRepo {
                private: true,
                push: true,
                default_branch: "main".into(),
                merging: json!({
                    "default_merge_style": "squash", "allow_squash_merge": true, "allow_merge_commits": true,
                }),
                ..FakeRepo::default()
            };
            data.repos.insert(repo.into(), added);
        });
        self.commit(repo, "main", "Start", &[("README.md", Some("# Read me\n"))]);
    }

    /// Reads or changes what it has.
    pub fn data<T>(&self, with: impl FnOnce(&mut Data) -> T) -> T {
        with(&mut self.data.lock().unwrap())
    }

    pub fn repo<T>(&self, repo: &str, with: impl FnOnce(&mut FakeRepo) -> T) -> T {
        self.data(|data| with(data.repos.get_mut(repo).unwrap()))
    }

    /// A commit on `branch`, one that's new starting without history: files by path, none for one it deletes. Returns
    /// its sha.
    pub fn commit(
        &self,
        repo: &str,
        branch: &str,
        message: &str,
        files: &[(&str, Option<&str>)],
    ) -> String {
        let parent = self.repo(repo, |r| r.branches.get(branch).cloned());
        let files: Vec<_> = files
            .iter()
            .map(|(path, content)| (*path, content.map(|c| ("100644", c.as_bytes().to_vec()))))
            .collect();
        let sha = self.commit_with(
            repo,
            &parent.into_iter().collect::<Vec<_>>(),
            message,
            files,
        );
        self.branch(repo, branch, &sha);
        sha
    }

    /// A commit on no branch: `parents`, the first's files being what `files` change, each with its mode.
    pub fn commit_with(
        &self,
        repo: &str,
        parents: &[String],
        message: &str,
        files: Vec<(&str, Changed<'_>)>,
    ) -> String {
        self.data(|data| {
            let at = data.next();
            let known = &data.repos[repo].commits;
            let mut tree = parents
                .first()
                .map_or_else(Files::new, |p| known[p].files.clone());
            for (path, content) in files {
                match content {
                    Some((mode, content)) => tree.insert(path.into(), (mode.into(), content)),
                    None => tree.remove(path),
                };
            }
            data.keep_tree(&tree);
            let sha = id(&("commit", at, parents, message));
            let commit = FakeCommit {
                parents: parents.to_vec(),
                message: message.into(),
                files: tree,
                at,
            };
            let repo = data.repos.get_mut(repo).unwrap();
            repo.commits.insert(sha.clone(), commit);
            sha
        })
    }

    /// Makes `branch`, or moves it, to a commit.
    pub fn branch(&self, repo: &str, branch: &str, sha: &str) {
        self.repo(repo, |r| r.branches.insert(branch.into(), sha.into()));
    }

    /// The commit a branch is at.
    pub fn head(&self, repo: &str, branch: &str) -> String {
        self.repo(repo, |r| r.branches[branch].clone())
    }

    /// Opens a pull request from `head` to `base`, two branches of `repo`.
    pub fn open_pull(&self, repo: &str, head: &str, base: &str) -> u64 {
        self.data(|data| {
            let number = data.next() as u64;
            let r = data.repos.get_mut(repo).unwrap();
            let pull = FakePull {
                number,
                title: format!("Change {head}"),
                body: String::new(),
                open: true,
                merged: false,
                base: base.into(),
                head: head.into(),
                head_repo: Some(repo.into()),
                head_sha: r.branches.get(head).cloned().unwrap_or_default(),
                agit: false,
                mergeable: true,
                scheduled: None,
                reviews: Vec::new(),
                broken: false,
            };
            r.pulls.insert(number, pull);
            number
        })
    }

    pub fn pull<T>(&self, repo: &str, number: u64, with: impl FnOnce(&mut FakePull) -> T) -> T {
        self.repo(repo, |r| with(r.pulls.get_mut(&number).unwrap()))
    }

    /// Gives `answer` to requests starting with `request` (`GET /repos/o/r/pulls`) in place of its own.
    pub fn answer_instead(&self, request: &str, status: u16, answer: Value) {
        let instead = (request.to_owned(), status, answer);
        self.instead.lock().unwrap().push(instead);
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// Its address, once it's served.
    pub fn base(&self) -> &str {
        self.base.get().unwrap()
    }
}

/// Serves `fake`, with a client that has its token.
pub async fn serve(fake: Fake) -> (Arc<Fake>, Forgejo) {
    let fake = Arc::new(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    fake.base.set(base.clone()).unwrap();
    let router = axum::Router::new()
        .fallback(handle)
        .with_state(fake.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let forgejo = Forgejo::with_base(&base, HOST, TOKEN.into(), LOGIN.into()).unwrap();
    (fake, forgejo)
}

type Query = HashMap<String, String>;

fn no(status: u16, message: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap();
    (
        status,
        Json(json!({"message": message, "url": "https://git.example.com/api/swagger"})),
    )
        .into_response()
}

fn missing() -> Response {
    no(404, "The target couldn't be found.")
}

/// A page of a list, with how many there are in all.
fn page(items: Vec<Value>, query: &Query, longest: usize) -> (HeaderMap, Vec<Value>) {
    let number = |name: &str| query.get(name).and_then(|n| n.parse::<usize>().ok());
    let limit = number("limit").unwrap_or(longest).min(longest);
    let skip = (number("page").unwrap_or(1).max(1) - 1) * limit;
    let mut headers = HeaderMap::new();
    headers.insert("x-total-count", items.len().into());
    (headers, items.into_iter().skip(skip).take(limit).collect())
}

fn listed(items: Vec<Value>, query: &Query, longest: usize) -> Response {
    let (headers, items) = page(items, query, longest);
    (headers, Json(items)).into_response()
}

async fn handle(
    State(fake): State<Arc<Fake>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    let path = uri.path().strip_prefix("/api/v1").unwrap_or(uri.path());
    let signed = headers
        .get("authorization")
        .is_some_and(|h| h.to_str().unwrap() == format!("token {TOKEN}"));
    let mut request = format!("{method} {}", decode(path));
    if let Some(query) = uri.query() {
        request.push_str(&format!("?{}", decode(query)));
    }
    let instead = fake.instead.lock().unwrap().clone();
    let known = if headers.contains_key("authorization") {
        ""
    } else {
        " anonymous"
    };
    fake.requests
        .lock()
        .unwrap()
        .push(format!("{request}{known}"));
    if let Some((_, status, answer)) = instead
        .iter()
        .find(|(start, ..)| request.starts_with(start))
    {
        let status = StatusCode::from_u16(*status).unwrap();
        let location = [("location", format!("{}/elsewhere", fake.base()))];
        if status.is_redirection() {
            return (status, location, Json(answer)).into_response();
        }
        return (status, Json(answer)).into_response();
    }
    let query: Query = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (decode(key), decode(value)))
        .collect();
    let segments: Vec<String> = path
        .trim_start_matches('/')
        .split('/')
        .map(decode)
        .collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let mut data = fake.data.lock().unwrap();
    let longest = data.longest_page;
    match segments.as_slice() {
        ["version"] => Json(json!({"version": data.version})).into_response(),
        ["user", ..] if !signed => no(401, "token is required"),
        ["user", ..] | ["orgs", ..] if data.limited => no(
            403,
            "token does not have at least one of required scope(s), required=[read:user]",
        ),
        ["user"] => Json(json!({
            "id": 7, "login": LOGIN, "full_name": "Octo <Cat>", "email": "octo@private.example",
        }))
        .into_response(),
        ["user", "repos"] => {
            let repos = data
                .repos
                .iter()
                .map(|(name, repo)| repo_json(name, repo, signed));
            listed(repos.collect(), &query, longest)
        }
        ["users", login] if login.eq_ignore_ascii_case(LOGIN) && !data.hides_accounts => {
            Json(json!({
                "id": 7, "login": LOGIN, "full_name": "", "email": "octo@noreply.git.example.com",
            }))
            .into_response()
        }
        ["orgs", name, "labels"] => match data.organisations.get(*name) {
            Some(labels) => listed(labels_json(labels), &query, longest),
            None => missing(),
        },
        ["repos", owner, name, rest @ ..] => {
            let name = format!("{owner}/{name}");
            let found = data
                .repos
                .keys()
                .find(|n| n.eq_ignore_ascii_case(&name))
                .cloned();
            let Some(name) = found.filter(|name| signed || !data.repos[name].private) else {
                return missing();
            };
            if method != Method::GET {
                if !signed {
                    return no(401, "token is required");
                }
                if !data.repos[&name].push {
                    return no(403, "user should have a permission to write to a repo");
                }
                return write(&mut data, &name, method, rest, &body);
            }
            read(&mut data, &name, rest, &query, signed)
        }
        _ => missing(),
    }
}

fn repo_json(name: &str, repo: &FakeRepo, signed: bool) -> Value {
    let mut info = json!({
        "full_name": name, "default_branch": repo.default_branch, "private": repo.private,
        "permissions": {"admin": false, "push": repo.push && signed, "pull": true},
    });
    for (key, value) in repo.merging.as_object().into_iter().flatten() {
        info[key] = value.clone();
    }
    info
}

fn labels_json(labels: &BTreeMap<u64, String>) -> Vec<Value> {
    labels
        .iter()
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect()
}

fn read(data: &mut Data, name: &str, rest: &[&str], query: &Query, signed: bool) -> Response {
    let longest = data.longest_page;
    let organisation = organisation_of(data, name);
    let repo = data.repos[name].clone();
    let number = |text: &str| text.parse::<u64>().unwrap_or(0);
    let asked = |key: &str| query.get(key).map(String::as_str);
    match rest {
        [] => Json(repo_json(name, &repo, signed)).into_response(),
        ["branches", branch @ ..] => {
            let branch = branch.join("/");
            match repo.branches.get(&branch) {
                Some(sha) => Json(json!({"name": branch, "commit": {"id": sha}})).into_response(),
                None => missing(),
            }
        }
        ["git", "commits", reference] => match repo.resolve(reference) {
            Some(sha) => Json(repo.commit_json(&sha)).into_response(),
            None => missing(),
        },
        ["commits"] => {
            let Some(sha) = asked("sha").and_then(|sha| repo.resolve(sha)) else {
                return missing();
            };
            let mut shas = repo.reach(&sha);
            if let Some(not) = asked("not") {
                let Some(not) = repo.resolve(not) else {
                    return no(500, "");
                };
                shas = &shas - &repo.reach(&not);
            }
            let commits = repo.newest_first(shas);
            let commits = commits.iter().map(|sha| repo.commit_json(sha));
            listed(commits.collect(), query, longest)
        }
        ["compare", range @ ..] => {
            let range = range.join("/");
            let (base, head) = range.split_once("...").unwrap();
            let (Some(base), Some(head)) = (repo.resolve(base), repo.resolve(head)) else {
                return missing();
            };
            // Histories with nothing in common come out as nothing to compare.
            let commits = match repo.merge_base(&base, &head) {
                Some(from) => repo.newest_first(&repo.reach(&head) - &repo.reach(&from)),
                None => Vec::new(),
            };
            let commits: Vec<Value> = commits.iter().map(|sha| repo.commit_json(sha)).collect();
            Json(json!({"total_commits": commits.len(), "commits": commits, "files": []}))
                .into_response()
        }
        ["git", "trees", sha] => {
            let files = match repo.resolve(sha) {
                Some(commit) => repo.commits[&commit].files.clone(),
                None => match data.trees.get(*sha) {
                    Some(files) => files.clone(),
                    None => return no(400, "sha not found"),
                },
            };
            let mut directories: BTreeMap<String, Files> = BTreeMap::new();
            let mut entries: BTreeMap<String, Value> = BTreeMap::new();
            for (path, (mode, content)) in files {
                if let Some((directory, path)) = path.split_once('/') {
                    let within = directories.entry(directory.into()).or_default();
                    within.insert(path.into(), (mode, content));
                } else if mode == "160000" {
                    let sha = String::from_utf8(content).unwrap();
                    entries.insert(
                        path.clone(),
                        json!({"path": path, "mode": mode, "sha": sha, "size": 0}),
                    );
                } else {
                    let sha = id(&("blob", &content));
                    let entry =
                        json!({"path": path, "mode": mode, "sha": sha, "size": content.len()});
                    entries.insert(path, entry);
                }
            }
            for (path, files) in directories {
                let sha = data.keep_tree(&files);
                let entry = json!({"path": path, "mode": "040000", "sha": sha, "size": 0});
                entries.insert(path, entry);
            }
            let limit = asked("per_page")
                .unwrap()
                .parse::<usize>()
                .unwrap()
                .min(longest);
            let skip = (asked("page").unwrap().parse::<usize>().unwrap() - 1) * limit;
            let total = entries.len();
            let tree: Vec<Value> = entries.into_values().skip(skip).take(limit).collect();
            Json(json!({"tree": tree, "total_count": total, "truncated": total > limit}))
                .into_response()
        }
        ["git", "blobs", sha] => match data.blobs.get(*sha) {
            Some(content) => {
                let given = if content.len() > data.biggest_blob {
                    &[][..]
                } else {
                    content
                };
                let given = base64::engine::general_purpose::STANDARD.encode(given);
                Json(json!({"content": given, "encoding": "base64", "size": content.len()}))
                    .into_response()
            }
            None => no(400, "object does not exist"),
        },
        ["pulls"] => {
            let pulls = repo.pulls.values().filter(|pull| {
                let state = match asked("state") {
                    Some("all") => true,
                    Some("closed") => !pull.open,
                    _ => pull.open,
                };
                state && (data.is_15 || asked("head").is_none_or(|head| head == pull.head))
            });
            listed(
                pulls.map(|pull| repo.pull_json(name, pull)).collect(),
                query,
                longest,
            )
        }
        ["pulls", pull] => match repo.pulls.get(&number(pull)) {
            Some(pull) => Json(repo.pull_json(name, pull)).into_response(),
            None => missing(),
        },
        ["pulls", pull, "reviews"] => match repo.pulls.get(&number(pull)) {
            Some(pull) => listed(pull.reviews.clone(), query, longest),
            None => missing(),
        },
        ["commits", sha, "status"] => {
            let Some(sha) = repo.resolve(sha) else {
                return missing();
            };
            let statuses = repo.statuses.get(&sha).cloned().unwrap_or_default();
            if statuses.is_empty() {
                return Json(json!({"state": "", "sha": "", "total_count": 0, "statuses": null}))
                    .into_response();
            }
            let (headers, statuses) = page(statuses, query, longest);
            (headers, Json(json!({"sha": sha, "statuses": statuses}))).into_response()
        }
        ["issues"] => {
            let issues = repo.issues.values().filter(|issue| {
                (asked("state") == Some("all") || issue.open)
                    && (asked("type") != Some("issues") || !issue.is_pull)
            });
            let issues = issues.map(|issue| repo.issue_json(issue, &organisation));
            listed(issues.collect(), query, longest)
        }
        ["issues", issue] => match repo.issues.get(&number(issue)) {
            Some(issue) => Json(repo.issue_json(issue, &organisation)).into_response(),
            None => missing(),
        },
        ["issues", issue, "comments"] => match repo.issues.get(&number(issue)) {
            Some(issue) => {
                let comments = issue.comments.iter().map(|body| json!({"body": body}));
                Json(comments.collect::<Vec<_>>()).into_response()
            }
            None => missing(),
        },
        ["labels"] => listed(labels_json(&repo.labels), query, longest),
        ["actions", "runs", run] => match repo.runs.get(&number(run)) {
            Some(run) => Json(run.clone()).into_response(),
            None => missing(),
        },
        ["actions", "jobs", job] if !data.is_15 => match repo.jobs.get(&number(job)) {
            Some(job) => Json(job.clone()).into_response(),
            None => missing(),
        },
        _ => missing(),
    }
}

fn organisation_of(data: &Data, repo: &str) -> BTreeMap<u64, String> {
    let owner = repo.split('/').next().unwrap_or_default();
    data.organisations.get(owner).cloned().unwrap_or_default()
}

fn write(data: &mut Data, name: &str, method: Method, rest: &[&str], body: &Value) -> Response {
    let organisation = organisation_of(data, name);
    let next = data.next() as u64;
    let push = data.push_as_scheduled.clone();
    let repo = data.repos.get_mut(name).unwrap();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let number = |text: &str| text.parse::<u64>().unwrap_or(0);
    let names = |repo: &FakeRepo, ids: &Value| -> Vec<String> {
        let ids = ids
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64);
        ids.filter_map(|id| repo.labels.get(&id).or(organisation.get(&id)).cloned())
            .collect()
    };
    let created = |value: Value| (StatusCode::CREATED, Json(value)).into_response();
    match (method.as_str(), rest) {
        ("POST", ["pulls"]) => {
            let (base, head) = (text(&body["base"]), text(&body["head"]));
            let (Some(_), Some(head_sha)) = (repo.branches.get(&base), repo.branches.get(&head))
            else {
                return missing();
            };
            let pull = FakePull {
                number: next,
                title: text(&body["title"]),
                body: text(&body["body"]),
                open: true,
                merged: false,
                base,
                head_sha: head_sha.clone(),
                head,
                head_repo: Some(name.into()),
                agit: false,
                mergeable: true,
                scheduled: None,
                reviews: Vec::new(),
                broken: false,
            };
            let answer = repo.pull_json(name, &pull);
            repo.pulls.insert(next, pull);
            created(answer)
        }
        ("PATCH", ["pulls", pull]) => {
            let Some(pull) = repo.pulls.get_mut(&number(pull)) else {
                return missing();
            };
            if let Some(title) = body["title"].as_str().filter(|title| !title.is_empty()) {
                pull.title = title.into();
            }
            if let Some(body) = body["body"].as_str() {
                pull.body = body.into();
            }
            if let Some(state) = body["state"].as_str() {
                pull.open = state == "open";
            }
            let pull = pull.clone();
            created(repo.pull_json(name, &pull))
        }
        ("POST", ["pulls", pull, "merge"]) => {
            let Some(pull) = repo.pulls.get(&number(pull)).cloned() else {
                return missing();
            };
            let head = repo.head_sha(name, &pull);
            if repo.pull_json(name, &pull)["draft"] == true {
                return no(405, "Work in progress PRs cannot be merged");
            }
            if pull.scheduled.is_some() {
                return no(
                    409,
                    "pull request is already scheduled to auto merge when checks succeed [pull_id: 1]",
                );
            }
            let checks = repo.statuses.get(&head);
            let passed =
                checks.is_none_or(|checks| checks.iter().all(|c| c["status"] == "success"));
            let changed = repo.pulls.get_mut(&pull.number).unwrap();
            if passed {
                if body["head_commit_id"] != *head {
                    return no(409, "head out of date");
                }
                (changed.open, changed.merged, changed.head_sha) = (false, true, head);
                return StatusCode::OK.into_response();
            }
            changed.scheduled = Some(body.clone());
            if let Some((repo, branch, sha)) = push {
                data.repos
                    .get_mut(&repo)
                    .unwrap()
                    .branches
                    .insert(branch, sha);
            }
            StatusCode::CREATED.into_response()
        }
        ("DELETE", ["pulls", pull, "merge"]) => {
            let pull = repo.pulls.get_mut(&number(pull));
            match pull.and_then(|pull| pull.scheduled.take()) {
                Some(_) => StatusCode::NO_CONTENT.into_response(),
                None => missing(),
            }
        }
        ("POST", ["issues"]) => {
            let issue = FakeIssue {
                number: next,
                title: text(&body["title"]),
                body: text(&body["body"]),
                open: true,
                labels: names(repo, &body["labels"]),
                comments: Vec::new(),
                is_pull: false,
            };
            let answer = repo.issue_json(&issue, &organisation);
            repo.issues.insert(next, issue);
            created(answer)
        }
        (_, ["issues", issue, rest @ ..]) => {
            let added = names(repo, &body["labels"]);
            let labels: Vec<String> = repo
                .labels
                .values()
                .chain(organisation.values())
                .cloned()
                .collect();
            let Some(issue) = repo.issues.get_mut(&number(issue)) else {
                return missing();
            };
            match (method.as_str(), rest) {
                ("PATCH", []) => {
                    if let Some(title) = body["title"].as_str() {
                        issue.title = title.into();
                    }
                    if let Some(body) = body["body"].as_str() {
                        issue.body = body.into();
                    }
                    if let Some(state) = body["state"].as_str() {
                        issue.open = state == "open";
                    }
                    created(json!({"number": issue.number}))
                }
                ("POST", ["labels"]) => {
                    for label in added {
                        if !issue.labels.contains(&label) {
                            issue.labels.push(label);
                        }
                    }
                    Json(json!([])).into_response()
                }
                ("DELETE", ["labels", label]) => {
                    if !labels.iter().any(|known| known == label) {
                        return no(422, "label does not exist");
                    }
                    issue.labels.retain(|l| l != label);
                    StatusCode::NO_CONTENT.into_response()
                }
                ("POST", ["comments"]) => {
                    issue.comments.push(text(&body["body"]));
                    created(json!({"body": body["body"]}))
                }
                _ => missing(),
            }
        }
        ("POST", ["labels"]) => {
            repo.labels.insert(next, text(&body["name"]));
            created(json!({"id": next, "name": body["name"]}))
        }
        _ => missing(),
    }
}

#[cfg(test)]
mod cases;
