//! The coordination board (ADR 33), step 1: sloppod's own posts and the overlap notice. Each owner has a board per
//! repository, which sloppod writes from what it already knows: which sessions work there and on which item, the files
//! each session branch changes, and the pull requests the runtime opened. A session that pushes, proposes a pull
//! request or starts on an item is told when its work overlaps another session's, once per overlap. The other session
//! isn't told: it hears of the overlap only if the newcomer posts a plan (step 2, [`plans`]). Once either session's pull
//! request merges into the default branch, the other is told ([`merged`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tracing::Instrument;
use uuid::Uuid;

use sloppod_base::api_error::ApiResult;
use sloppod_db::db;
use sloppod_db::notices::Receipt;
use sloppod_github::GitHubApp;
use sloppod_session::session::Hub;
use sloppod_state::AppState;
use sloppod_state::users::User;

mod plans;
pub use plans::{
    POST as POST_PLAN, SEARCH as SEARCH_BOARD, WITHDRAW as WITHDRAW_PLAN, call, tools,
};

/// How long to wait for a push the authorizer let through to show on GitHub, and how often to look.
const LANDING: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(3);

/// At most this many shared files are named in a notice; the rest are counted.
const FILES_NAMED: usize = 20;

/// A push the authorizer let through to a session branch, for the board to read once it has landed.
#[derive(Debug, Clone)]
pub struct Pushed {
    pub owner: String,
    /// The owner's token the session acts with on the repository (ADR 29), if not the GitHub App.
    pub credential: Option<String>,
    pub session: Uuid,
    pub repo: String,
    pub branch: String,
    pub sha: String,
    /// The branch is granted to the session and others push it too, such as an open pull request's head: the board
    /// follows only pull requests sessions opened, so its pull request's base is looked up on GitHub.
    pub granted: Option<Granted>,
}

/// A branch granted to a session that isn't only its own work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Granted {
    /// The pull request the grant names, if it names one.
    pub pull: Option<u64>,
}

/// Where the git proxy hands pushes to the board.
pub struct Pushes(mpsc::UnboundedSender<Pushed>);

impl Pushes {
    pub fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Pushed>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Arc::new(Self(tx)), rx)
    }

    pub fn send(&self, pushed: Pushed) {
        let _ = self.0.send(pushed);
    }
}

/// Pushes go nowhere, for tests of the policy.
impl Default for Pushes {
    fn default() -> Self {
        Self(mpsc::unbounded_channel().0)
    }
}

/// What the board reads from GitHub.
#[async_trait]
pub trait Source: Send + Sync {
    async fn default_branch(&self, repo: &str) -> anyhow::Result<String>;
    /// The files `head` changes against `base`; `None` when either isn't on GitHub.
    async fn changed_paths(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Option<Vec<String>>>;
    async fn branch_sha(&self, repo: &str, branch: &str) -> anyhow::Result<String>;
    /// Whether `branch` is on GitHub; an error when GitHub can't say.
    async fn branch_exists(&self, repo: &str, branch: &str) -> anyhow::Result<bool>;
    /// The base of the open pull request from `branch`: `pull`'s if it's still open from there, otherwise any's.
    async fn open_pull_base(
        &self,
        repo: &str,
        branch: &str,
        pull: Option<u64>,
    ) -> anyhow::Result<Option<String>>;
}

#[async_trait]
impl Source for GitHubApp {
    async fn default_branch(&self, repo: &str) -> anyhow::Result<String> {
        GitHubApp::default_branch(self, repo).await
    }

    async fn changed_paths(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Option<Vec<String>>> {
        GitHubApp::changed_paths(self, repo, base, head).await
    }

    async fn branch_sha(&self, repo: &str, branch: &str) -> anyhow::Result<String> {
        GitHubApp::branch_sha(self, repo, branch).await
    }

    async fn branch_exists(&self, repo: &str, branch: &str) -> anyhow::Result<bool> {
        GitHubApp::branch_exists(self, repo, branch).await
    }

    async fn open_pull_base(
        &self,
        repo: &str,
        branch: &str,
        pull: Option<u64>,
    ) -> anyhow::Result<Option<String>> {
        GitHubApp::open_pull_base(self, repo, branch, pull).await
    }
}

/// Reads each push once it has landed: the files its branch changes now, and whom that overlaps.
pub async fn run(state: AppState, mut pushes: mpsc::UnboundedReceiver<Pushed>) {
    while let Some(pushed) = pushes.recv().await {
        let state = state.clone();
        let going = crate::rebases::after_push();
        let span = sloppod_github::acting_span(&pushed.session.to_string(), None);
        tokio::spawn(
            async move {
                let _going = going;
                if let Err(e) = after_push(&state, &pushed).await {
                    tracing::warn!(repo = %pushed.repo, branch = %pushed.branch, error = ?e, "updating the board after a push");
                }
            }
            .instrument(span),
        );
    }
}

async fn after_push(state: &AppState, pushed: &Pushed) -> anyhow::Result<()> {
    sloppod_github::record_credential(pushed.credential.as_deref());
    let app = state
        .credentials
        .github_as(&pushed.owner, pushed.credential.as_deref())
        .await?;
    push_landing(&state.db, &state.hub, &*app, pushed, LANDING).await
}

/// Waits up to `within` for a push to show on GitHub, which may still refuse it, and updates the board once it has:
/// a deleted branch's post ends once GitHub says the branch is gone, and a pushed branch is read again.
async fn push_landing(
    db: &PgPool,
    hub: &Arc<Hub>,
    source: &dyn Source,
    pushed: &Pushed,
    within: Duration,
) -> anyhow::Result<()> {
    let (repo, branch) = (pushed.repo.as_str(), pushed.branch.as_str());
    let deletion = pushed.sha.bytes().all(|b| b == b'0');
    let until = tokio::time::Instant::now() + within;
    loop {
        let landed = if deletion {
            source.branch_exists(repo, branch).await.is_ok_and(|e| !e)
        } else {
            source
                .branch_sha(repo, branch)
                .await
                .is_ok_and(|now| now == pushed.sha)
        };
        if landed {
            break;
        }
        if tokio::time::Instant::now() >= until {
            tracing::debug!(%repo, %branch, "a push didn't land in time for the board");
            return Ok(());
        }
        tokio::time::sleep(POLL).await;
    }
    if deletion {
        return Ok(db::end_branch_post(db, repo, branch).await?);
    }
    let Some(session) = db::get_session(db, pushed.session).await? else {
        return Ok(());
    };
    let base = match pushed.granted {
        Some(Granted { pull }) if db::board_pull_base(db, repo, branch).await?.is_none() => {
            source.open_pull_base(repo, branch, pull).await?
        }
        _ => None,
    };
    branch_changed(db, hub, source, &session, repo, branch, base.as_deref()).await
}

/// Reads the files `branch` changes against `base` (or its open pull request's base, or the default branch), posts
/// them, and tells the session of the other sessions' branches that change any of them.
pub async fn branch_changed(
    db: &PgPool,
    hub: &Arc<Hub>,
    source: &dyn Source,
    session: &db::SessionRow,
    repo: &str,
    branch: &str,
    base: Option<&str>,
) -> anyhow::Result<()> {
    let base = match base {
        Some(base) => base.to_owned(),
        None => match db::board_pull_base(db, repo, branch).await? {
            Some(base) => base,
            None => source.default_branch(repo).await?,
        },
    };
    let Some(files) = source.changed_paths(repo, &base, branch).await? else {
        return Ok(());
    };
    db::post_branch(db, &session.owner, repo, session.id, branch, &base, &files).await?;
    plans::deliver(db, hub, session.id, None, Some(session.id)).await?;
    if files.is_empty() {
        return Ok(());
    }
    let mut shared: BTreeMap<Uuid, BTreeSet<String>> = BTreeMap::new();
    for overlap in db::board_overlaps(db, &session.owner, repo, session.id, &files).await? {
        shared
            .entry(overlap.session_id)
            .or_default()
            .extend(overlap.files);
    }
    let mut news = Vec::new();
    for (other, files) in shared {
        let files: Vec<String> = files.into_iter().collect();
        if db::board_note_told(db, session.id, other, &files, false).await? {
            news.push((other, files, None));
        }
    }
    tell(db, hub, session, repo, news).await
}

/// Posts that `session` started on its repository, with the item it's started for, and tells it of the sessions on
/// neighbouring items.
pub async fn session_started(
    db: &PgPool,
    hub: &Arc<Hub>,
    session: &db::SessionRow,
    item: Option<Uuid>,
) -> anyhow::Result<()> {
    let Some(repo) = session.repo.as_deref() else {
        return Ok(());
    };
    db::post_session_started(db, &session.owner, repo, session.id, item).await?;
    plans::deliver(db, hub, session.id, None, Some(session.id)).await?;
    match item {
        Some(item) => neighbours(db, hub, session, repo, item).await,
        None => Ok(()),
    }
}

/// A session linked itself to `item` after it started: its post names the item, and it hears of the sessions on
/// neighbouring items.
pub async fn session_linked(
    db: &PgPool,
    hub: &Arc<Hub>,
    session: &db::SessionRow,
    item: Uuid,
) -> anyhow::Result<()> {
    let Some(repo) = session.repo.as_deref() else {
        return Ok(());
    };
    if !db::post_session_item(db, repo, session.id, item).await? {
        db::post_session_started(db, &session.owner, repo, session.id, Some(item)).await?;
    }
    plans::deliver(db, hub, session.id, None, Some(session.id)).await?;
    neighbours(db, hub, session, repo, item).await
}

async fn neighbours(
    db: &PgPool,
    hub: &Arc<Hub>,
    session: &db::SessionRow,
    repo: &str,
    item: Uuid,
) -> anyhow::Result<()> {
    let graphs = granted_graphs(session);
    let mut news = Vec::new();
    for neighbour in db::board_neighbours(db, &session.owner, repo, session.id, item).await? {
        // What the graph says reaches a session only through its grant of the graph (ADR 33).
        if !graphs.contains(&neighbour.graph_id) {
            continue;
        }
        if db::board_note_told(db, session.id, neighbour.session_id, &[], true).await? {
            news.push((neighbour.session_id, Vec::new(), Some(neighbour)));
        }
    }
    tell(db, hub, session, repo, news).await
}

fn granted_graphs(session: &db::SessionRow) -> BTreeSet<Uuid> {
    sloppod_work::agent::granted(&session.context())
        .into_iter()
        .map(|(graph, _)| graph)
        .collect()
}

/// A pull request the watcher saw: its post, and, while its branch wasn't read against its base (it's new, its base
/// moved, or reading it failed), the files its branch changes against that base.
pub async fn pull_seen(
    db: &PgPool,
    hub: &Arc<Hub>,
    source: &dyn Source,
    pull: &db::PullSeen<'_>,
) -> anyhow::Result<()> {
    db::post_pull(db, pull).await?;
    if pull.state != "OPEN"
        || db::branch_post_base(db, pull.repo, pull.branch)
            .await?
            .as_deref()
            == Some(pull.base)
    {
        return Ok(());
    }
    let Some(session) = db::get_session(db, pull.session).await? else {
        return Ok(());
    };
    branch_changed(
        db,
        hub,
        source,
        &session,
        pull.repo,
        pull.branch,
        Some(pull.base),
    )
    .await
}

/// A session's pull request merged into the default branch: the other sessions whose branches change any of its files
/// are told, as information that doesn't wake a parked one (ADR 33). Their branches may no longer hold against the new
/// default branch even where git merges them cleanly, and an open pull request's checks never saw the change. The
/// watcher calls it once, when it first sees the merge, and saves the merge only once this has succeeded; the files are
/// those the branch's post last had, which it keeps after the merge ends it, so a retry finds them. Each session is told
/// under `receipt`, the watch's claim, so a retry, or a replica that took the watch over, tells none twice (ADR 38).
pub async fn merged(
    db: &PgPool,
    hub: &Arc<Hub>,
    source: &dyn Source,
    pull: &db::PullSeen<'_>,
    receipt: &Receipt,
) -> anyhow::Result<()> {
    if source.default_branch(pull.repo).await? != pull.base {
        return Ok(());
    }
    let files = db::branch_post_files(db, pull.repo, pull.branch)
        .await?
        .unwrap_or_default();
    if files.is_empty() {
        return Ok(());
    }
    let mut theirs: BTreeMap<Uuid, Vec<db::BoardOverlap>> = BTreeMap::new();
    for overlap in db::board_overlaps(db, pull.owner, pull.repo, pull.session, &files).await? {
        theirs.entry(overlap.session_id).or_default().push(overlap);
    }
    if theirs.is_empty() {
        return Ok(());
    }
    let title = db::get_session(db, pull.session)
        .await?
        .map(|s| s.title)
        .unwrap_or_default();
    for (other, overlaps) in theirs {
        let text = merge_notice(pull, &title, &overlaps);
        if !hub.notify_info_once(other, text, receipt).await {
            anyhow::bail!("session {other}'s queue didn't keep the merge notice");
        }
    }
    Ok(())
}

/// The merge notice: which pull request merged, from which session, and the files it shares with the branches of the
/// session told.
fn merge_notice(pull: &db::PullSeen<'_>, title: &str, overlaps: &[db::BoardOverlap]) -> String {
    let (repo, number, base) = (pull.repo, pull.number as u64, pull.base);
    let shared: BTreeSet<&String> = overlaps.iter().flat_map(|o| &o.files).collect();
    let shared: Vec<String> = shared.into_iter().cloned().collect();
    let branches: Vec<String> = overlaps.iter().map(|o| format!("`{}`", o.branch)).collect();
    format!(
        "sloppod: pull request {} ({}) from session \"{title}\" ({}) merged into `{base}` on {repo}. It changes files \
         {} too: {}.\nA clean git merge may still not hold. Merge `{base}` into your work (or rebase), check it builds \
         and its tests pass, and push, so its checks run against the new `{base}`; otherwise a pull request of yours \
         could merge with checks that never saw this change.",
        crate::pulls::pull_ref(repo, number),
        crate::pulls::pull_url(repo, number),
        pull.session,
        match branches.as_slice() {
            [one] => format!("your branch {one} changes"),
            more => format!("your branches {} change", more.join(" and ")),
        },
        code_list(&shared),
    )
}

/// The branches a pull request or stack proposal would open pull requests from, each with its base.
pub fn proposed_branches(kind: &str, payload: &Value) -> Vec<(String, String)> {
    let text = |v: &Value| v.as_str().map(str::to_owned);
    match kind {
        "github.pr.create" => text(&payload["head"])
            .zip(text(&payload["base"]))
            .into_iter()
            .collect(),
        "github.stack.create" => {
            let mut base = text(&payload["base"]);
            let mut branches = Vec::new();
            for layer in payload["pull_requests"].as_array().into_iter().flatten() {
                let Some(head) = text(&layer["head"]) else {
                    break;
                };
                if let Some(base) = base.replace(head.clone()) {
                    branches.push((head, base));
                }
            }
            branches
        }
        _ => Vec::new(),
    }
}

/// A session proposed pull requests: their branches are read against the bases they'd merge into.
pub async fn proposed(state: &AppState, session: &db::SessionRow, kind: &str, payload: &Value) {
    let branches = proposed_branches(kind, payload);
    let Some(repo) = payload["repo"].as_str().filter(|_| !branches.is_empty()) else {
        return;
    };
    let credential = session.context().repo_credential(repo).map(str::to_owned);
    sloppod_github::record_credential(credential.as_deref());
    let app = match state
        .credentials
        .github_as(&session.owner, credential.as_deref())
        .await
    {
        Ok(app) => app,
        Err(e) => {
            tracing::warn!(%repo, error = ?e, "reading a proposal's branches for the board");
            return;
        }
    };
    for (head, base) in branches {
        if let Err(e) = branch_changed(
            &state.db,
            &state.hub,
            &*app,
            session,
            repo,
            &head,
            Some(&base),
        )
        .await
        {
            tracing::warn!(%repo, branch = %head, error = ?e, "reading a proposed branch for the board");
        }
    }
}

/// An overlap to tell a session of: the other session, the files both change, and its item when that's next to the
/// session's.
type News = (Uuid, Vec<String>, Option<db::BoardNeighbour>);

/// Another session as a notice names it.
#[derive(Debug, Default, PartialEq)]
struct Other {
    id: Uuid,
    title: String,
    /// Its item, when the session told may see it: id and title.
    item: Option<(Uuid, String)>,
    /// When its item is next to the session's: whether it blocks it (otherwise they share a parent).
    blocks: Option<bool>,
    /// Its branches on the board, each with its open pull request.
    branches: Vec<(String, Option<i64>)>,
    files: Vec<String>,
}

async fn tell(
    db: &PgPool,
    hub: &Arc<Hub>,
    session: &db::SessionRow,
    repo: &str,
    news: Vec<News>,
) -> anyhow::Result<()> {
    if news.is_empty() {
        return Ok(());
    }
    let posts = db::board_posts(db, &session.owner, repo).await?;
    let ids: Vec<Uuid> = posts.iter().filter_map(|p| p.item_id).collect();
    let graphs = granted_graphs(session);
    let items: HashMap<Uuid, String> = db::board_items(db, &session.owner, &ids)
        .await?
        .into_iter()
        .filter(|(_, _, graph)| graphs.contains(graph))
        .map(|(id, title, _)| (id, title))
        .collect();
    let mut others = Vec::new();
    for (id, files, neighbour) in news {
        let title = db::get_session(db, id)
            .await?
            .map(|s| s.title)
            .unwrap_or_default();
        let theirs = || posts.iter().filter(|p| p.session_id == id);
        let item = match &neighbour {
            Some(n) => Some((n.item_id, n.title.clone())),
            None => theirs()
                .find_map(|p| p.item_id)
                .and_then(|item| Some((item, items.get(&item)?.clone()))),
        };
        let pulls: Vec<&db::BoardPost> = theirs().filter(|p| p.kind == "pull_request").collect();
        let branches = theirs()
            .filter(|p| p.kind == "branch")
            .filter_map(|p| p.branch.clone())
            .map(|branch| {
                let pull = pulls
                    .iter()
                    .find(|p| p.branch.as_deref() == Some(&branch))
                    .and_then(|p| p.pull_number);
                (branch, pull)
            })
            .collect();
        others.push(Other {
            id,
            title,
            item,
            blocks: neighbour.map(|n| n.blocks),
            branches,
            files,
        });
    }
    hub.notify(session.id, notice(repo, &others)).await;
    Ok(())
}

fn code_list(names: &[String]) -> String {
    let mut named: Vec<String> = names
        .iter()
        .take(FILES_NAMED)
        .map(|n| format!("`{n}`"))
        .collect();
    if names.len() > FILES_NAMED {
        named.push(format!("and {} more", names.len() - FILES_NAMED));
    }
    named.join(", ")
}

/// The overlap notice (ADR 33): who the other sessions are, what they share with this one's work, and that it can
/// base its work on theirs.
fn notice(repo: &str, others: &[Other]) -> String {
    let mut text = format!("sloppod: your work on {repo} overlaps other sessions' work there:");
    for other in others {
        text.push_str(&format!("\n- session \"{}\" ({})", other.title, other.id));
        if let Some((item, title)) = &other.item {
            text.push_str(&format!(", on the work item \"{title}\" ({item})"));
            match other.blocks {
                Some(true) => text.push_str(", which blocks yours"),
                Some(false) => text.push_str(", which is part of the same item as yours"),
                None => {}
            }
        }
        if !other.files.is_empty() {
            text.push_str(&format!(", also changes {}", code_list(&other.files)));
        }
        let branches: Vec<String> = other
            .branches
            .iter()
            .map(|(branch, pull)| match pull {
                Some(n) => format!(
                    "`{branch}` (pull request {}, {})",
                    crate::pulls::pull_ref(repo, *n as u64),
                    crate::pulls::pull_url(repo, *n as u64)
                ),
                None => format!("`{branch}` (no pull request yet)"),
            })
            .collect();
        if !branches.is_empty() {
            text.push_str(&format!(", on {}", branches.join(" and ")));
        }
        text.push('.');
    }
    text.push_str(
        "\nWhether that matters is your call: two changes to one file can be unrelated. If your work builds on theirs, \
         you can base it on their branch: merge it into yours and propose onto it, with `base` set to that branch \
         (`propose_pull_request`, or `propose_stack` for several); a pull request onto another session's branch \
         follows it when that one merges. They aren't told of this; if the overlap matters to their work, tell them \
         with `post_plan`: what you're changing, and the files it touches. You're told again only of a new overlap.",
    );
    text
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/boards", get(list_boards))
        .route("/boards/{owner}/{name}", get(get_board))
}

/// The repositories with something on the user's boards.
async fn list_boards(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let boards: Vec<Value> = db::board_repos(&state.db, &user)
        .await?
        .into_iter()
        .map(|(repo, sessions)| json!({"repo": repo, "sessions": sessions}))
        .collect();
    Ok(Json(boards))
}

/// The user's board of a repository: its sessions, each with its item, branches and pull requests.
async fn get_board(
    State(state): State<AppState>,
    User(user): User,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<impl IntoResponse> {
    let repo = format!("{owner}/{name}").to_lowercase();
    let posts = db::board_posts(&state.db, &user, &repo).await?;
    let ids: Vec<Uuid> = posts.iter().filter_map(|p| p.item_id).collect();
    let items: HashMap<Uuid, (String, Uuid)> = db::board_items(&state.db, &user, &ids)
        .await?
        .into_iter()
        .map(|(id, title, graph)| (id, (title, graph)))
        .collect();
    let mut order: Vec<Uuid> = Vec::new();
    for post in &posts {
        if !order.contains(&post.session_id) {
            order.push(post.session_id);
        }
    }
    let mut sessions = Vec::new();
    for id in order {
        let Some(session) = db::get_session(&state.db, id).await? else {
            continue;
        };
        let theirs = || posts.iter().filter(move |p| p.session_id == id);
        let started = theirs().find(|p| p.kind == "session");
        let item = started.and_then(|p| p.item_id).and_then(|item| {
            let (title, graph) = items.get(&item)?;
            Some(json!({"id": item, "title": title, "graph_id": graph}))
        });
        let branches: Vec<Value> = theirs()
            .filter(|p| p.kind == "branch")
            .map(|p| {
                json!({"branch": p.branch, "base": p.base, "files": p.files, "updated_at": p.updated_at.to_rfc3339()})
            })
            .collect();
        let pulls: Vec<Value> = theirs()
            .filter(|p| p.kind == "pull_request")
            .map(|p| {
                let number = p.pull_number.unwrap_or_default() as u64;
                json!({
                    "number": number,
                    "url": crate::pulls::pull_url(&repo, number),
                    "branch": p.branch,
                    "base": p.base,
                    "state": p.pull_state,
                    "created_at": p.created_at.to_rfc3339(),
                    "updated_at": p.updated_at.to_rfc3339(),
                })
            })
            .collect();
        let plans: Vec<Value> = theirs()
            .filter(|p| p.kind == "plan")
            .map(|p| {
                json!({
                    "id": p.id,
                    "text": p.text,
                    "paths": p.files,
                    "branch": p.branch,
                    "created_at": p.created_at.to_rfc3339(),
                    "updated_at": p.updated_at.to_rfc3339(),
                })
            })
            .collect();
        sessions.push(json!({
            "id": id,
            "title": session.title,
            "phase": session.phase,
            "parent_id": session.parent_id,
            "item": item,
            "started_at": started.map(|p| p.created_at.to_rfc3339()),
            "branches": branches,
            "pull_requests": pulls,
            "plans": plans,
        }));
    }
    Ok(Json(json!({"repo": repo, "sessions": sessions})))
}

#[cfg(test)]
mod tests;
