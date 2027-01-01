//! Items follow what's linked to them (ADR 30): the runtime moves a link's status as the pull request, issue,
//! session or report it points at moves, and the rules move the item. Every change is recorded with the runtime as its
//! author. Pull requests are followed from the PR watcher (`pulls.rs`), issues and pull requests no watcher covers as
//! GitHub's webhooks tell of them (#204) and by polling (the runtime's `work::poll`), sessions as the database tells of
//! them moving ([`SESSION_MOVED`]) and from their reports, proposals as their status changes, and a proposal that opens
//! a pull request links it to the items its session is linked to. A slow pass over all of them ([`reconcile`]) makes up
//! what was missed.

use serde_json::json;
use sqlx::postgres::PgListener;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::rules::{LinkKind, LinkStatus, Role};
use super::{
    Actor, LINK_COLUMNS, Link, WorkResult, kind_str, lock_item_graph, lock_link, record, settle,
    status_str, write_link_status,
};
use sloppod_accounts::credentials::Credentials;

/// Who the runtime's own changes are by, in an item's history.
pub const RUNTIME: &str = "sloppod";

const BY_RUNTIME: Actor = Actor {
    user: RUNTIME,
    session: None,
};

/// The channel the database tells of a session moving in a way its links follow: its phase, settling, deletion or the
/// autopilot run holding it. The payload is its id.
pub const SESSION_MOVED: &str = "work_session_moved";

/// Moves every one of the owner's links to `kind` `target` to `status`, as the runtime, and the items with them.
/// Returns how many links changed. Targets compare without case, as GitHub's names do.
pub async fn follow(
    db: &PgPool,
    owner: &str,
    kind: LinkKind,
    target: &str,
    status: LinkStatus,
) -> WorkResult<usize> {
    let links: Vec<Uuid> = sqlx::query_scalar(
        "select l.id from work_links l join work_items i on i.id = l.item_id \
         join work_graphs g on g.id = i.graph_id \
         where g.owner = $1 and l.kind = $2 and lower(l.target) = lower($3) and l.status <> $4",
    )
    .bind(owner)
    .bind(kind_str(kind))
    .bind(target)
    .bind(status_str(status))
    .fetch_all(db)
    .await?;
    let mut changed = 0;
    for id in links {
        let mut tx = db.begin().await?;
        let (graph, link) = lock_link(&mut tx, owner, id).await?;
        // It may have moved since it was listed.
        if link.status == status_str(status) {
            continue;
        }
        write_link_status(&mut tx, id, status_str(status)).await?;
        record(
            &mut tx,
            BY_RUNTIME,
            graph,
            Some(link.item_id),
            "link_status",
            Some(json!({"link": id, "status": link.status})),
            Some(json!({"link": id, "status": status})),
            None,
        )
        .await?;
        settle(&mut tx, BY_RUNTIME, graph, &[link.item_id]).await?;
        tx.commit().await?;
        changed += 1;
    }
    Ok(changed)
}

/// An item that all that's left of is closing issues ([`super::rules::Graph::waits_only_on_issues`]).
#[derive(Debug, PartialEq)]
pub struct WaitingOnIssues {
    pub item: Uuid,
    pub title: String,
    pub issues: Vec<String>,
}

/// The items of the owner's that pull request `target`, now merged, leaves waiting only on their issues once
/// `session`, which opened it, settles: the items it's linked to, and those they're part of, up to the first one that
/// wouldn't be done. Read after [`follow`] has settled them. The session's own links still hold its parts open at the
/// merge (#610), and it's the one to tell while it's at hand.
pub async fn left_to_issues(
    db: &PgPool,
    owner: &str,
    target: &str,
    session: Uuid,
) -> WorkResult<Vec<WaitingOnIssues>> {
    let linked: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select l.item_id, i.graph_id from work_links l join work_items i on i.id = l.item_id \
         join work_graphs g on g.id = i.graph_id \
         where g.owner = $1 and l.kind = $2 and lower(l.target) = lower($3)",
    )
    .bind(owner)
    .bind(kind_str(LinkKind::PullRequest))
    .bind(target)
    .fetch_all(db)
    .await?;
    let mut waiting: Vec<WaitingOnIssues> = Vec::new();
    let mut conn = db.acquire().await?;
    for (item, graph) in linked {
        let mut rules = super::snapshot_assuming(&mut conn, graph, Some(session)).await?;
        let held: Vec<Uuid> = sqlx::query_scalar(
            "select l.item_id from work_links l join work_items i on i.id = l.item_id \
             where i.graph_id = $1 and l.kind = $2 and l.target = $3",
        )
        .bind(graph)
        .bind(kind_str(LinkKind::Session))
        .bind(session.to_string())
        .fetch_all(&mut *conn)
        .await?;
        for at in held {
            rules.resettle(at);
        }
        for at in std::iter::once(item).chain(rules.ancestors(item)) {
            if rules.waits_only_on_issues(at) && waiting.iter().all(|w| w.item != at) {
                let title: String =
                    sqlx::query_scalar("select title from work_items where id = $1")
                        .bind(at)
                        .fetch_one(&mut *conn)
                        .await?;
                let issues: Vec<String> = sqlx::query_scalar(
                    "select target from work_links where item_id = $1 and kind = $2 \
                     and role = $3 and status = $4 order by target",
                )
                .bind(at)
                .bind(kind_str(LinkKind::Issue))
                .bind(super::role_str(Role::Completes))
                .bind(status_str(LinkStatus::Open))
                .fetch_all(&mut *conn)
                .await?;
                waiting.push(WaitingOnIssues {
                    item: at,
                    title,
                    issues,
                });
            }
            if !rules.items.get(&at).is_some_and(|a| a.state.settled()) {
                break;
            }
        }
    }
    Ok(waiting)
}

/// A pull request's link status from what GitHub says of it: open, merged (finished), or closed without merging
/// (abandoned, so it stops counting as completing).
pub fn pull_status(state: &str) -> LinkStatus {
    match state.to_ascii_uppercase().as_str() {
        "MERGED" => LinkStatus::Finished,
        "CLOSED" => LinkStatus::Abandoned,
        _ => LinkStatus::Open,
    }
}

/// An issue's (or pull request's) link status from GitHub's REST issue: open; closed as completed (finished); closed
/// as not planned or a duplicate (abandoned). A pull request is finished only if it was merged.
pub fn issue_status(issue: &serde_json::Value) -> LinkStatus {
    if issue["state"] != "closed" {
        return LinkStatus::Open;
    }
    if issue.get("pull_request").is_some_and(|p| !p.is_null()) {
        return match issue["pull_request"]["merged_at"].is_string() {
            true => LinkStatus::Finished,
            false => LinkStatus::Abandoned,
        };
    }
    match issue["state_reason"].as_str() {
        Some("not_planned" | "duplicate") => LinkStatus::Abandoned,
        _ => LinkStatus::Finished,
    }
}

/// Links pull requests a session's proposal opened to the items the session is linked to, each with the role the
/// session's own link has: a pull request from a session that completes an item completes it too.
pub async fn opened(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    repo: &str,
    numbers: &[u64],
) -> WorkResult<()> {
    let items: Vec<(Uuid, String)> = sqlx::query_as(
        "select l.item_id, l.role from work_links l join work_items i on i.id = l.item_id \
         join work_graphs g on g.id = i.graph_id \
         where g.owner = $1 and l.kind = 'session' and l.target = $2",
    )
    .bind(owner)
    .bind(session.to_string())
    .fetch_all(db)
    .await?;
    for (item, role) in items {
        for number in numbers {
            let target = sloppod_github::names::pull_ref(repo, *number);
            let mut tx = db.begin().await?;
            let graph = lock_item_graph(&mut tx, owner, item).await?;
            if let Some(link) = insert_link(&mut tx, item, &target, &role).await? {
                record(
                    &mut tx,
                    BY_RUNTIME,
                    graph,
                    Some(item),
                    "link",
                    None,
                    Some(json!(link)),
                    None,
                )
                .await?;
                settle(&mut tx, BY_RUNTIME, graph, &[item]).await?;
            }
            tx.commit().await?;
        }
    }
    Ok(())
}

async fn insert_link(
    tx: &mut PgConnection,
    item: Uuid,
    target: &str,
    role: &str,
) -> sqlx::Result<Option<Link>> {
    let role = match role {
        "completes" => Role::Completes,
        _ => Role::Related,
    };
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into work_links (id, item_id, kind, target, role) values ($1, $2, $3, $4, $5) \
         on conflict (item_id, kind, target) do nothing returning {LINK_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(item)
    .bind(kind_str(LinkKind::PullRequest))
    .bind(target)
    .bind(super::role_str(role))
    .fetch_optional(&mut *tx)
    .await
}

/// Brings the owner's links to sessions in line with the sessions: open while one acts, finished once it has
/// reported its work done (a sub-session's executed report) or settled, its pull requests merged or closed or done
/// by its own word (#509), abandoned once it's parked, stopped or deleted otherwise. A session parked under an
/// autopilot run, idle during it or held after it, keeps its item (ADR 32): its link stays open. `only` limits it to
/// one session.
pub async fn sessions(db: &PgPool, only: Option<Uuid>) -> WorkResult<usize> {
    let linked: Vec<(String, String, String)> = sqlx::query_as(
        "select distinct g.owner, l.target, \
           case when exists (select 1 from proposals p where p.session_id = s.id \
                             and p.kind = 'sloppod.session.report' and p.status = 'executed') then 'finished' \
                when s.deleted_at is null and s.phase = 'parked' and s.settled_at is not null then 'finished' \
                when s.deleted_at is null and s.phase = 'parked' and s.autopilot_run is not null then 'open' \
                when s.deleted_at is null and s.phase not in ('parked', 'stopped') then 'open' \
                else 'abandoned' end \
         from work_links l join work_items i on i.id = l.item_id join work_graphs g on g.id = i.graph_id \
         join sessions s on s.id::text = l.target and s.owner = g.owner \
         where l.kind = 'session' and ($1::uuid is null or s.id = $1)",
    )
    .bind(only)
    .fetch_all(db)
    .await?;
    let mut changed = 0;
    for (owner, target, status) in linked {
        let status = match status.as_str() {
            "finished" => LinkStatus::Finished,
            "open" => LinkStatus::Open,
            _ => LinkStatus::Abandoned,
        };
        changed += follow(db, &owner, LinkKind::Session, &target, status).await?;
    }
    Ok(changed)
}

/// Brings the owner's links to proposals in line with the proposals: open while one waits or is carried out, finished
/// once it's executed, abandoned once it's rejected, withdrawn or failed. `only` limits it to one proposal.
pub async fn proposals(db: &PgPool, only: Option<Uuid>) -> WorkResult<usize> {
    let linked: Vec<(String, String, String)> = sqlx::query_as(
        "select distinct g.owner, l.target, \
           case when p.status = 'executed' then 'finished' \
                when p.status in ('rejected', 'withdrawn', 'failed') then 'abandoned' \
                else 'open' end \
         from work_links l join work_items i on i.id = l.item_id join work_graphs g on g.id = i.graph_id \
         join proposals p on p.id::text = l.target join sessions s on s.id = p.session_id and s.owner = g.owner \
         where l.kind = 'proposal' and ($1::uuid is null or p.id = $1)",
    )
    .bind(only)
    .fetch_all(db)
    .await?;
    let mut changed = 0;
    for (owner, target, status) in linked {
        let status = match status.as_str() {
            "finished" => LinkStatus::Finished,
            "open" => LinkStatus::Open,
            _ => LinkStatus::Abandoned,
        };
        changed += follow(db, &owner, LinkKind::Proposal, &target, status).await?;
    }
    Ok(changed)
}

/// Follows a proposal that was just decided or carried out. A failure is only logged: the next pass makes it up.
pub async fn proposal_moved(db: &PgPool, proposal: Uuid) {
    if let Err(e) = proposals(db, Some(proposal)).await {
        tracing::warn!(%proposal, error = ?e, "following a proposal's links");
    }
}

/// Polls the issues and pull requests open links point at that are `due` (given the owner, the repository and the
/// number), as the owner's GitHub App, or on a Forgejo with one of the owner's tokens there that reaches the
/// repository ([`forgejo_link_status`]), and follows them.
pub async fn issues(
    db: &PgPool,
    credentials: &Credentials,
    mut due: impl FnMut(&str, &str, u64) -> bool,
) -> WorkResult<usize> {
    let linked: Vec<(String, String, String)> = sqlx::query_as(
        "select distinct g.owner, l.kind, l.target from work_links l \
         join work_items i on i.id = l.item_id join work_graphs g on g.id = i.graph_id \
         where l.kind in ('issue', 'pull_request') and l.status = 'open' order by g.owner, l.target",
    )
    .fetch_all(db)
    .await?;
    let mut changed = 0;
    for (owner, kind, target) in linked {
        let Some((repo, number)) = target
            .rsplit_once('#')
            .and_then(|(repo, n)| Some((repo, n.parse::<u64>().ok()?)))
        else {
            continue;
        };
        if !due(&owner, repo, number) {
            continue;
        }
        let kind = if kind == "issue" {
            LinkKind::Issue
        } else {
            LinkKind::PullRequest
        };
        let read = async {
            if sloppod_contracts::forge::is_hosted(repo) {
                return forgejo_link_status(credentials, &owner, repo, number, kind).await;
            }
            let app = credentials.github(&owner).await?;
            Ok(Ok(issue_status(&app.issue_state(repo, number).await?)))
        };
        let status = match read.await {
            Ok(Ok(status)) => {
                unfollowed_because(db, &owner, kind, &target, None).await?;
                status
            }
            Ok(Err(why)) => {
                unfollowed_because(db, &owner, kind, &target, Some(&why)).await?;
                continue;
            }
            Err(e) => {
                tracing::debug!(%owner, %target, error = %format!("{e:#}"), "reading a linked issue");
                continue;
            }
        };
        changed += follow(db, &owner, kind, &target, status).await?;
    }
    Ok(changed)
}

/// Records why the owner's links to `target` aren't followed, or that they are again (`None`), where that changed.
async fn unfollowed_because(
    db: &PgPool,
    owner: &str,
    kind: LinkKind,
    target: &str,
    why: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "update work_links l set unfollowed = $4 from work_items i join work_graphs g on g.id = i.graph_id \
         where l.item_id = i.id and g.owner = $1 and l.kind = $2 and l.target = $3 \
         and l.unfollowed is distinct from $4",
    )
    .bind(owner)
    .bind(kind_str(kind))
    .bind(target)
    .bind(why)
    .execute(db)
    .await
    .map(|_| ())
}

/// Where an issue or pull request on a Forgejo stands, read with the first of the owner's bots' tokens there that
/// reaches `repo`; with none, why it can't be read. A person's token is used only where they chose it, for a session
/// (ADR 29), and links are the owner's, not a session's. A Forgejo doesn't say why an issue was closed, so a closed
/// one is finished.
pub async fn forgejo_link_status(
    credentials: &Credentials,
    owner: &str,
    repo: &str,
    number: u64,
    kind: LinkKind,
) -> anyhow::Result<Result<LinkStatus, String>> {
    use sloppod_accounts::credentials::{FORGEJO, token_reaches};
    use sloppod_contracts::forge::PullState;

    let tokens = credentials.repository_tokens(owner).await?;
    let Some(token) = tokens.iter().find(|token| {
        token.kind == FORGEJO && !token.is_persons() && token_reaches(token, repo).is_some()
    }) else {
        return Ok(Err(format!(
            "no bot's token of yours on its Forgejo reaches {repo}, so sloppod doesn't follow it: add one under \
             Settings, or set its status by hand"
        )));
    };
    let forgejo = credentials.forgejo_client(token).await?;
    if kind == LinkKind::PullRequest {
        return Ok(Ok(match forgejo.pull(repo, number).await?.state {
            PullState::Open => LinkStatus::Open,
            PullState::Merged => LinkStatus::Finished,
            PullState::Closed => LinkStatus::Abandoned,
        }));
    }
    Ok(Ok(if forgejo.issue(repo, number).await?.open {
        LinkStatus::Open
    } else {
        LinkStatus::Finished
    }))
}

/// Starts listening for sessions moving ([`SESSION_MOVED`]).
pub async fn listen(db: &PgPool) -> sqlx::Result<PgListener> {
    let mut listener = PgListener::connect_with(db).await?;
    listener.listen(SESSION_MOVED).await?;
    Ok(listener)
}

/// Follows each session's links as the session moves, from when `listener` began listening: all of them first, for what
/// moved before, and again once its connection was lost, as what moved meanwhile went untold.
pub async fn sessions_moving(db: PgPool, mut listener: PgListener) {
    if let Err(e) = sessions(&db, None).await {
        tracing::warn!(error = ?e, "following linked sessions");
    }
    loop {
        let only = match listener.try_recv().await {
            Ok(Some(notice)) => match notice.payload().parse::<Uuid>() {
                Ok(session) => Some(session),
                Err(_) => continue,
            },
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(error = ?e, "listening for sessions moving");
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
        };
        if let Err(e) = sessions(&db, only).await {
            tracing::warn!(session = ?only, error = ?e, "following a session's links");
        }
    }
}

/// Follows every link to a session or a proposal, and links what proposals opened where that was missed: what the
/// events make up for, as after a restart or a failure.
pub async fn reconcile(db: &PgPool) {
    if let Err(e) = sessions(db, None).await {
        tracing::warn!(error = ?e, "following linked sessions");
    }
    if let Err(e) = proposals(db, None).await {
        tracing::warn!(error = ?e, "following linked proposals");
    }
    if let Err(e) = unfollowed(db).await {
        tracing::warn!(error = ?e, "linking pull requests proposals opened");
    }
}

/// What a carried-out proposal moves: a pull request or stack links what it opened to its session's items, and a
/// sub-session's report finishes its session's links.
pub async fn executed(
    db: &PgPool,
    owner: &str,
    proposal: Uuid,
    session: Uuid,
    kind: &str,
    payload: &serde_json::Value,
    result: &serde_json::Value,
) -> WorkResult<()> {
    let repo = payload["repo"].as_str().unwrap_or_default();
    match kind {
        "github.pr.create" => {
            if let Some(number) = result["number"].as_u64() {
                opened(db, owner, session, repo, &[number]).await?;
            }
        }
        "github.stack.create" => {
            let numbers: Vec<u64> = result["pull_requests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|pull| pull["number"].as_u64())
                .collect();
            opened(db, owner, session, repo, &numbers).await?;
        }
        "sloppod.session.report" => {
            return sessions(db, Some(session)).await.map(|_| ());
        }
        _ => return Ok(()),
    }
    // Done: the next pass leaves it be, also once someone unlinks what it linked.
    sqlx::query(
        "insert into work_followed_proposals (proposal_id) values ($1) on conflict do nothing",
    )
    .bind(proposal)
    .execute(db)
    .await?;
    Ok(())
}

/// Links what executed pull request and stack proposals opened, however long ago, where that wasn't done when they were
/// carried out: it failed, or the runtime stopped in between. Carrying one out again isn't needed, nor done.
pub async fn unfollowed(db: &PgPool) -> WorkResult<()> {
    let missed: Vec<(
        Uuid,
        String,
        Uuid,
        String,
        serde_json::Value,
        serde_json::Value,
    )> = sqlx::query_as(
        "select p.id, s.owner, p.session_id, p.kind, p.payload, p.result from proposals p \
         join sessions s on s.id = p.session_id \
         where p.kind in ('github.pr.create', 'github.stack.create') and p.status = 'executed' \
         and p.result is not null \
         and not exists (select 1 from work_followed_proposals f where f.proposal_id = p.id)",
    )
    .fetch_all(db)
    .await?;
    for (proposal, owner, session, kind, payload, result) in missed {
        executed(db, &owner, proposal, session, &kind, &payload, &result).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sloppod_protocol::api::{ReviewPolicy, SessionKind};

    use super::*;
    use crate::rules::State;
    use crate::{NewItem, NewLink, create_graph, create_item, item, item_history};

    const DEV: Actor = Actor {
        user: "dev",
        session: None,
    };

    async fn new_item(db: &PgPool, graph: Uuid, title: &str) -> Uuid {
        let new = NewItem {
            title: title.into(),
            description: String::new(),
            parent_id: None,
            after: None,
        };
        create_item(db, DEV, graph, &new).await.unwrap().id
    }

    async fn link(db: &PgPool, item: Uuid, kind: LinkKind, target: &str, role: Role) {
        let new = NewLink {
            kind,
            target: target.into(),
            role,
        };
        crate::add_link(db, DEV, item, &new).await.unwrap();
    }

    async fn state(db: &PgPool, id: Uuid) -> String {
        item(db, "dev", id).await.unwrap().unwrap().state
    }

    async fn session(db: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        sloppod_db::db::insert_session(
            db,
            sloppod_db::db::NewSessionRow {
                id,
                owner: "dev",
                title: "t",
                custom_title: false,
                pending_prompt: "",
                agent: "claude-code",
                kind: SessionKind::Work,
                review: ReviewPolicy::Off,
                model: None,
                repo: None,
                grants: &[],
            },
        )
        .await
        .unwrap();
        id
    }

    #[test]
    fn reads_what_github_says_of_a_link() {
        assert_eq!(pull_status("MERGED"), LinkStatus::Finished);
        assert_eq!(pull_status("CLOSED"), LinkStatus::Abandoned);
        assert_eq!(pull_status("OPEN"), LinkStatus::Open);
        let issue = |v: serde_json::Value| issue_status(&v);
        assert_eq!(issue(json!({"state": "open"})), LinkStatus::Open);
        assert_eq!(
            issue(json!({"state": "closed", "state_reason": "completed"})),
            LinkStatus::Finished
        );
        assert_eq!(
            issue(json!({"state": "closed", "state_reason": "not_planned"})),
            LinkStatus::Abandoned
        );
        assert_eq!(
            issue(json!({"state": "closed", "pull_request": {"merged_at": null}})),
            LinkStatus::Abandoned
        );
        assert_eq!(
            issue(
                json!({"state": "closed", "pull_request": {"merged_at": "2026-10-29T12:00:00Z"}})
            ),
            LinkStatus::Finished
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_merged_pull_request_finishes_its_item_as_the_runtime(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let fix = new_item(&db, graph, "fix").await;
        link(&db, fix, LinkKind::PullRequest, "o/r#7", Role::Completes).await;
        assert_eq!(state(&db, fix).await, "active");
        // Someone else's link to the same pull request isn't theirs to move.
        let theirs = create_graph(&db, "eve", "g").await.unwrap().id;
        let eve = Actor {
            user: "eve",
            session: None,
        };
        let other = create_item(
            &db,
            eve,
            theirs,
            &NewItem {
                title: "x".into(),
                description: String::new(),
                parent_id: None,
                after: None,
            },
        )
        .await
        .unwrap()
        .id;
        let new = NewLink {
            kind: LinkKind::PullRequest,
            target: "o/r#7".into(),
            role: Role::Completes,
        };
        crate::add_link(&db, eve, other, &new).await.unwrap();

        let moved = follow(
            &db,
            "dev",
            LinkKind::PullRequest,
            "O/R#7",
            LinkStatus::Finished,
        )
        .await
        .unwrap();
        assert_eq!(moved, 1);
        assert_eq!(state(&db, fix).await, "done");
        assert_eq!(
            item(&db, "eve", other).await.unwrap().unwrap().state,
            "active"
        );
        // Following again changes nothing.
        assert_eq!(
            follow(
                &db,
                "dev",
                LinkKind::PullRequest,
                "o/r#7",
                LinkStatus::Finished
            )
            .await
            .unwrap(),
            0
        );
        let history = item_history(&db, "dev", fix).await.unwrap().unwrap();
        let by_runtime: Vec<&str> = history
            .iter()
            .filter(|e| e.actor == RUNTIME)
            .map(|e| e.kind.as_str())
            .collect();
        assert_eq!(by_runtime, ["link_status", "state"]);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn the_last_part_s_merge_leaves_its_parent_to_its_issue(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let parent = new_item(&db, graph, "telemetry").await;
        link(&db, parent, LinkKind::Issue, "o/r#487", Role::Completes).await;
        let mut parts = Vec::new();
        for (title, pull) in [("step 1", "o/r#1"), ("step 2", "o/r#2")] {
            let new = NewItem {
                title: title.into(),
                description: String::new(),
                parent_id: Some(parent),
                after: None,
            };
            let part = create_item(&db, DEV, graph, &new).await.unwrap().id;
            link(&db, part, LinkKind::PullRequest, pull, Role::Completes).await;
            parts.push(part);
        }
        let merged = |pull: &'static str| {
            let db = db.clone();
            async move {
                follow(
                    &db,
                    "dev",
                    LinkKind::PullRequest,
                    pull,
                    LinkStatus::Finished,
                )
                .await
                .unwrap();
                left_to_issues(&db, "dev", pull, Uuid::nil()).await.unwrap()
            }
        };

        // Step 2 is still under way.
        assert_eq!(merged("o/r#1").await, []);
        assert_eq!(
            merged("o/r#2").await,
            [WaitingOnIssues {
                item: parent,
                title: "telemetry".into(),
                issues: vec!["o/r#487".into()],
            }]
        );
        assert_eq!(state(&db, parent).await, "open");
        // Once the issue is closed, the item is done and nothing's left.
        follow(&db, "dev", LinkKind::Issue, "o/r#487", LinkStatus::Finished)
            .await
            .unwrap();
        assert_eq!(state(&db, parent).await, "done");
        assert_eq!(
            left_to_issues(&db, "dev", "o/r#2", Uuid::nil())
                .await
                .unwrap(),
            []
        );

        // A pull request linked to the item itself, its parts already done, leaves it to its issue just the same.
        let item = new_item(&db, graph, "quota").await;
        link(&db, item, LinkKind::Issue, "o/r#500", Role::Completes).await;
        link(&db, item, LinkKind::PullRequest, "o/r#3", Role::Completes).await;
        let new = NewItem {
            title: "step".into(),
            description: String::new(),
            parent_id: Some(item),
            after: None,
        };
        let part = create_item(&db, DEV, graph, &new).await.unwrap().id;
        link(&db, part, LinkKind::PullRequest, "o/r#4", Role::Completes).await;
        assert_eq!(merged("o/r#4").await, []);
        assert_eq!(
            merged("o/r#3").await,
            [WaitingOnIssues {
                item,
                title: "quota".into(),
                issues: vec!["o/r#500".into()],
            }]
        );
    }

    /// As with #405: the session that did the last part still holds it open at the merge, so its item only waits on its
    /// issue once that session settles. It's told at the merge; another session isn't.
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn the_last_part_s_session_is_told_before_it_settles(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        let parent = new_item(&db, graph, "telemetry").await;
        link(&db, parent, LinkKind::Issue, "o/r#405", Role::Completes).await;
        let mut parts = Vec::new();
        for (title, pull) in [("step 1", "o/r#1"), ("step 2", "o/r#2")] {
            let new = NewItem {
                title: title.into(),
                description: String::new(),
                parent_id: Some(parent),
                after: None,
            };
            let part = create_item(&db, DEV, graph, &new).await.unwrap().id;
            link(&db, part, LinkKind::PullRequest, pull, Role::Completes).await;
            link(
                &db,
                part,
                LinkKind::Session,
                &worker.to_string(),
                Role::Completes,
            )
            .await;
            parts.push(part);
        }
        let merged = |pull: &'static str, by: Uuid| {
            let db = db.clone();
            async move {
                follow(
                    &db,
                    "dev",
                    LinkKind::PullRequest,
                    pull,
                    LinkStatus::Finished,
                )
                .await
                .unwrap();
                left_to_issues(&db, "dev", pull, by).await.unwrap()
            }
        };
        assert_eq!(merged("o/r#1", worker).await, []);
        assert_eq!(state(&db, parts[0]).await, "active");
        assert_eq!(merged("o/r#2", Uuid::nil()).await, []);
        assert_eq!(
            left_to_issues(&db, "dev", "o/r#2", worker).await.unwrap(),
            [WaitingOnIssues {
                item: parent,
                title: "telemetry".into(),
                issues: vec!["o/r#405".into()],
            }]
        );
        // Only assumed: the parts stay held until the session really settles.
        assert_eq!(state(&db, parts[1]).await, "active");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_proposal_s_pull_request_joins_its_session_s_items(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        let fix = new_item(&db, graph, "fix").await;
        let background = new_item(&db, graph, "background").await;
        link(
            &db,
            fix,
            LinkKind::Session,
            &worker.to_string(),
            Role::Completes,
        )
        .await;
        link(
            &db,
            background,
            LinkKind::Session,
            &worker.to_string(),
            Role::Related,
        )
        .await;
        executed(
            &db,
            "dev",
            Uuid::now_v7(),
            worker,
            "github.pr.create",
            &json!({"repo": "o/r"}),
            &json!({"number": 9, "url": "https://github.com/o/r/pull/9"}),
        )
        .await
        .unwrap();
        let links = |id| {
            let db = db.clone();
            async move { item(&db, "dev", id).await.unwrap().unwrap().links }
        };
        let pr = |links: Vec<crate::Link>| {
            links
                .into_iter()
                .find(|l| l.kind == "pull_request")
                .map(|l| (l.target, l.role))
        };
        assert_eq!(
            pr(links(fix).await),
            Some(("o/r#9".into(), "completes".into()))
        );
        assert_eq!(
            pr(links(background).await),
            Some(("o/r#9".into(), "related".into()))
        );
        // Its merge finishes the item it completes, and only that one.
        follow(
            &db,
            "dev",
            LinkKind::PullRequest,
            "o/r#9",
            LinkStatus::Finished,
        )
        .await
        .unwrap();
        assert_eq!(
            state(&db, fix).await,
            "active",
            "the session still works on it"
        );
        assert_eq!(state(&db, background).await, "active");

        // A stack links each of its pull requests; carrying one out again adds nothing twice.
        let stack = json!({"pull_requests": [{"number": 10}, {"number": 11}]});
        for _ in 0..2 {
            executed(
                &db,
                "dev",
                Uuid::now_v7(),
                worker,
                "github.stack.create",
                &json!({"repo": "o/r"}),
                &stack,
            )
            .await
            .unwrap();
        }
        assert_eq!(links(background).await.len(), 4);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_pull_request_linking_missed_at_execution_is_made_up_once(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        let fix = new_item(&db, graph, "fix").await;
        link(
            &db,
            fix,
            LinkKind::Session,
            &worker.to_string(),
            Role::Completes,
        )
        .await;
        // Carried out, but the runtime stopped before linking what it opened.
        let proposal = sloppod_db::db::insert_proposal(
            &db,
            worker,
            "github.pr.create",
            sloppod_protocol::api::ProposalStatus::Pending,
            &json!({"repo": "o/r"}),
        )
        .await
        .unwrap();
        sqlx::query(
            "update proposals set status = 'executed', result = $2, decided_at = now() - interval '30 days' where id = $1",
        )
        .bind(proposal.id)
        .bind(json!({"number": 12}))
        .execute(&db)
        .await
        .unwrap();
        unfollowed(&db).await.unwrap();
        let pull = |links: Vec<crate::Link>| links.into_iter().find(|l| l.target == "o/r#12");
        let linked = pull(item(&db, "dev", fix).await.unwrap().unwrap().links).unwrap();
        // Once made up, it's left be, also after the user unlinks it.
        crate::remove_link(&db, DEV, linked.id).await.unwrap();
        unfollowed(&db).await.unwrap();
        assert!(pull(item(&db, "dev", fix).await.unwrap().unwrap().links).is_none());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_session_link_is_found_however_its_id_was_written(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        let fix = new_item(&db, graph, "fix").await;
        let shouting = worker.to_string().to_uppercase();
        link(&db, fix, LinkKind::Session, &shouting, Role::Completes).await;
        let stored = item(&db, "dev", fix).await.unwrap().unwrap().links;
        assert_eq!(stored[0].target, worker.to_string());
        sqlx::query("update sessions set phase = 'parked' where id = $1")
            .bind(worker)
            .execute(&db)
            .await
            .unwrap();
        sessions(&db, None).await.unwrap();
        assert_eq!(stored_status(&db, fix).await, "abandoned");
    }

    /// A session that settled with its pull requests landed (#509) has finished its work, and one woken again hasn't.
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_settled_session_finishes_its_link(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        let fix = new_item(&db, graph, "fix").await;
        link(
            &db,
            fix,
            LinkKind::Session,
            &worker.to_string(),
            Role::Completes,
        )
        .await;
        sloppod_db::db::set_settled(&db, worker, true)
            .await
            .unwrap();
        sloppod_db::db::set_phase(&db, worker, sloppod_protocol::api::Phase::Parked)
            .await
            .unwrap();
        sessions(&db, None).await.unwrap();
        assert_eq!(stored_status(&db, fix).await, "finished");
        assert_eq!(state(&db, fix).await, "done");
        sloppod_db::db::set_phase(&db, worker, sloppod_protocol::api::Phase::Starting)
            .await
            .unwrap();
        sessions(&db, None).await.unwrap();
        assert_eq!(stored_status(&db, fix).await, "open");
        assert_eq!(state(&db, fix).await, "active");
    }

    /// Without a pass over every session: a session's links follow it as it moves, whatever writes the move.
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn session_links_follow_the_session_as_it_moves(db: PgPool) {
        use sloppod_protocol::api::Phase;

        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let (settling, parking, early) =
            (session(&db).await, session(&db).await, session(&db).await);
        let (fix, other, before) = (
            new_item(&db, graph, "fix").await,
            new_item(&db, graph, "other").await,
            new_item(&db, graph, "before").await,
        );
        for (item, session) in [(fix, settling), (other, parking), (before, early)] {
            link(
                &db,
                item,
                LinkKind::Session,
                &session.to_string(),
                Role::Completes,
            )
            .await;
        }
        // Before anything listens: no one hears of it.
        sqlx::query("update sessions set phase = 'stopped' where id = $1")
            .bind(early)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(state(&db, before).await, "active");
        let listener = listen(&db).await.unwrap();
        let following = tokio::spawn(sessions_moving(db.clone(), listener));
        let becomes = async |item: Uuid, want: &str| {
            for _ in 0..100 {
                if state(&db, item).await == want {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("{item} isn't {want}: {}", state(&db, item).await);
        };
        // Followed once it listens.
        becomes(before, "open").await;

        sloppod_db::db::set_settled(&db, settling, true)
            .await
            .unwrap();
        sloppod_db::db::set_phase(&db, settling, Phase::Parked)
            .await
            .unwrap();
        becomes(fix, "done").await;
        assert_eq!(stored_status(&db, fix).await, "finished");
        sloppod_db::db::set_phase(&db, settling, Phase::Starting)
            .await
            .unwrap();
        becomes(fix, "active").await;

        // Settled once parked already, as autopilot does.
        sqlx::query("update sessions set phase = 'parked' where id = $1")
            .bind(parking)
            .execute(&db)
            .await
            .unwrap();
        becomes(other, "open").await;
        sqlx::query("update sessions set settled_at = now() where id = $1")
            .bind(parking)
            .execute(&db)
            .await
            .unwrap();
        becomes(other, "done").await;
        following.abort();
    }

    /// A link to a session or proposal that has moved on already starts where it stands, with nothing to tell of it.
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_new_link_follows_what_it_points_at(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let settled = session(&db).await;
        sqlx::query("update sessions set phase = 'parked', settled_at = now() where id = $1")
            .bind(settled)
            .execute(&db)
            .await
            .unwrap();
        let proposal = sloppod_db::db::insert_proposal(
            &db,
            settled,
            "github.issue.create",
            sloppod_protocol::api::ProposalStatus::Rejected,
            &json!({}),
        )
        .await
        .unwrap();
        let (fix, filed) = (
            new_item(&db, graph, "fix").await,
            new_item(&db, graph, "filed").await,
        );
        let new = NewLink {
            kind: LinkKind::Session,
            target: settled.to_string(),
            role: Role::Completes,
        };
        let made = crate::add_link(&db, DEV, fix, &new).await.unwrap();
        assert_eq!(made.status, "finished");
        assert_eq!(state(&db, fix).await, "done");
        link(
            &db,
            filed,
            LinkKind::Proposal,
            &proposal.id.to_string(),
            Role::Completes,
        )
        .await;
        assert_eq!(stored_status(&db, filed).await, "abandoned");
        assert_eq!(state(&db, filed).await, "open");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn older_links_name_their_ids_canonically_once_each(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        let (one, two) = (
            new_item(&db, graph, "one").await,
            new_item(&db, graph, "two").await,
        );
        let canonical = worker.to_string();
        let shouting = canonical.to_uppercase();
        let bare = worker.simple().to_string();
        let braced = format!("{{{canonical}}}");
        // As links were stored before: two spellings of one id on `one`, none of them canonical; one on `two`.
        for (item, target) in [(one, &shouting), (one, &bare), (two, &braced)] {
            sqlx::query(
                "insert into work_links (id, item_id, kind, target, role) values ($1, $2, 'session', $3, 'related')",
            )
            .bind(Uuid::now_v7())
            .bind(item)
            .bind(target)
            .execute(&db)
            .await
            .unwrap();
        }
        sqlx::raw_sql(include_str!("../../db/migrations/0030_work_link_ids.sql"))
            .execute(&db)
            .await
            .unwrap();
        for item in [one, two] {
            let links = super::super::item(&db, "dev", item)
                .await
                .unwrap()
                .unwrap()
                .links;
            let targets: Vec<&str> = links.iter().map(|l| l.target.as_str()).collect();
            assert_eq!(targets, [canonical.as_str()]);
        }
    }

    async fn stored_status(db: &PgPool, id: Uuid) -> String {
        item(db, "dev", id).await.unwrap().unwrap().links[0]
            .status
            .clone()
    }

    /// The release a session's prompt teaches: an item a running session stops working on is free again, and stays
    /// free after the follower's next round.
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn an_item_a_running_session_lets_go_of_stays_free(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        sqlx::query("update sessions set phase = 'running' where id = $1")
            .bind(worker)
            .execute(&db)
            .await
            .unwrap();
        let fix = new_item(&db, graph, "fix").await;
        let new = NewLink {
            kind: LinkKind::Session,
            target: worker.to_string(),
            role: Role::Related,
        };
        let claim = crate::add_link(&db, DEV, fix, &new).await.unwrap();
        sessions(&db, None).await.unwrap();
        assert_eq!(state(&db, fix).await, "active");
        crate::remove_link(&db, DEV, claim.id).await.unwrap();
        sessions(&db, None).await.unwrap();
        assert_eq!(state(&db, fix).await, "open");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn session_links_follow_the_session(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        let fix = new_item(&db, graph, "fix").await;
        link(
            &db,
            fix,
            LinkKind::Session,
            &worker.to_string(),
            Role::Completes,
        )
        .await;
        sessions(&db, None).await.unwrap();
        assert_eq!(state(&db, fix).await, "active");
        // Parked without reporting: nothing works on it, and it doesn't finish it.
        sqlx::query("update sessions set phase = 'parked' where id = $1")
            .bind(worker)
            .execute(&db)
            .await
            .unwrap();
        sessions(&db, None).await.unwrap();
        assert_eq!(state(&db, fix).await, "open");
        // Woken, then reported done.
        sqlx::query("update sessions set phase = 'running' where id = $1")
            .bind(worker)
            .execute(&db)
            .await
            .unwrap();
        sessions(&db, None).await.unwrap();
        assert_eq!(state(&db, fix).await, "active");
        let report = sloppod_db::db::insert_proposal(
            &db,
            worker,
            "sloppod.session.report",
            sloppod_protocol::api::ProposalStatus::Pending,
            &json!({"summary": "done"}),
        )
        .await
        .unwrap();
        sqlx::query("update proposals set status = 'executed' where id = $1")
            .bind(report.id)
            .execute(&db)
            .await
            .unwrap();
        executed(
            &db,
            "dev",
            Uuid::now_v7(),
            worker,
            "sloppod.session.report",
            &json!({}),
            &json!({}),
        )
        .await
        .unwrap();
        assert_eq!(state(&db, fix).await, State::Done.as_str());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn proposal_links_follow_the_proposal(db: PgPool) {
        use sloppod_protocol::api::ProposalStatus;

        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let worker = session(&db).await;
        let mut linked = Vec::new();
        for status in [
            ProposalStatus::Pending,
            ProposalStatus::Executed,
            ProposalStatus::Rejected,
            ProposalStatus::Withdrawn,
            ProposalStatus::Failed,
        ] {
            let proposal = sloppod_db::db::insert_proposal(
                &db,
                worker,
                "github.issue.create",
                ProposalStatus::Pending,
                &json!({}),
            )
            .await
            .unwrap();
            let id = new_item(&db, graph, status.as_str()).await;
            link(
                &db,
                id,
                LinkKind::Proposal,
                &proposal.id.to_string(),
                Role::Completes,
            )
            .await;
            assert_eq!(state(&db, id).await, "active");
            sqlx::query("update proposals set status = $2 where id = $1")
                .bind(proposal.id)
                .bind(status.as_str())
                .execute(&db)
                .await
                .unwrap();
            linked.push((id, proposal.id));
        }
        // One proposal at once, as when it's decided; the rest on the next pass.
        proposal_moved(&db, linked[1].1).await;
        assert_eq!(state(&db, linked[1].0).await, "done");
        assert_eq!(state(&db, linked[2].0).await, "active");
        assert_eq!(proposals(&db, None).await.unwrap(), 3);
        let mut states = Vec::new();
        for (id, _) in &linked {
            states.push(state(&db, *id).await);
        }
        assert_eq!(states, ["active", "done", "open", "open", "open"]);
        assert_eq!(proposals(&db, None).await.unwrap(), 0);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn linked_issues_and_pull_requests_are_polled(db: PgPool) {
        use sloppod_accounts::credentials::GITHUB_APP;

        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 32]);
        let credentials = Credentials::new(
            db.clone(),
            sloppod_base::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap();
        let (_, app) = sloppod_github::tests::fake_github().await;
        credentials
            .add_github_client("dev", GITHUB_APP, json!({}), app)
            .await;
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let mut items = Vec::new();
        for (n, kind) in [
            (1, LinkKind::Issue),
            (3, LinkKind::Issue),
            (4, LinkKind::Issue),
            (5, LinkKind::PullRequest),
            (6, LinkKind::PullRequest),
        ] {
            let id = new_item(&db, graph, &format!("#{n}")).await;
            link(&db, id, kind, &format!("o/r#{n}"), Role::Completes).await;
            items.push(id);
        }
        // Only what's due is asked about.
        assert_eq!(
            issues(&db, &credentials, |_, _, n| n != 3).await.unwrap(),
            3
        );
        assert_eq!(state(&db, items[1]).await, "open");
        assert_eq!(issues(&db, &credentials, |_, _, _| true).await.unwrap(), 1);
        let mut states = Vec::new();
        for id in &items {
            states.push(state(&db, *id).await);
        }
        // Open; closed as completed; as not planned (it stops counting); merged; closed unmerged.
        assert_eq!(states, ["open", "done", "open", "done", "open"]);
        // What's no longer open isn't asked about again.
        assert_eq!(issues(&db, &credentials, |_, _, _| true).await.unwrap(), 0);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn linked_issues_and_pull_requests_on_a_forgejo_are_polled(db: PgPool) {
        use sloppod_forgejo::Forgejo;
        use sloppod_forgejo::tests::{Fake, FakeIssue, HOST, LOGIN, TOKEN, serve};

        let fake = Fake::with_repo("o/r");
        let issue = |number: u64, open: bool| FakeIssue {
            number,
            title: format!("#{number}"),
            body: String::new(),
            open,
            labels: Vec::new(),
            comments: Vec::new(),
            is_pull: false,
        };
        fake.repo("o/r", |r| {
            r.issues.insert(1, issue(1, true));
            r.issues.insert(2, issue(2, false));
        });
        fake.branch("o/r", "a", &fake.head("o/r", "main"));
        let (merged, closed) = (
            fake.open_pull("o/r", "a", "main"),
            fake.open_pull("o/r", "a", "main"),
        );
        fake.pull("o/r", merged, |p| (p.open, p.merged) = (false, true));
        fake.pull("o/r", closed, |p| p.open = false);
        let (fake, client) = serve(fake).await;
        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 32]);
        let credentials = Credentials::new(
            db.clone(),
            sloppod_base::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap();
        // Only the user's own token reaches it at first, which isn't used outside a session (ADR 29).
        credentials
            .add_forgejo_client(
                "dev",
                json!({"account": "personal", "repositories": ["git.example.com/o/r"]}),
                client,
            )
            .await;
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let mut items = Vec::new();
        for (target, kind) in [
            ("git.example.com/o/r#1".to_owned(), LinkKind::Issue),
            ("git.example.com/o/r#2".to_owned(), LinkKind::Issue),
            (
                format!("git.example.com/o/r#{merged}"),
                LinkKind::PullRequest,
            ),
            (
                format!("git.example.com/o/r#{closed}"),
                LinkKind::PullRequest,
            ),
            // No token of the owner's reaches it, so it stays as it is.
            ("code.example.org/o/r#2".to_owned(), LinkKind::Issue),
        ] {
            let id = new_item(&db, graph, &target).await;
            link(&db, id, kind, &target, Role::Completes).await;
            items.push(id);
        }
        let unfollowed = || async {
            let mut why: Vec<Option<String>> = Vec::new();
            for id in &items {
                why.push(
                    sqlx::query_scalar("select unfollowed from work_links where item_id = $1")
                        .bind(id)
                        .fetch_one(&db)
                        .await
                        .unwrap(),
                );
            }
            why
        };
        assert_eq!(issues(&db, &credentials, |_, _, _| true).await.unwrap(), 0);
        assert!(fake.requests().is_empty(), "the person's token wasn't used");
        let why = unfollowed().await;
        assert!(why.iter().all(Option::is_some), "{why:?}");
        assert!(
            why[0].as_deref().unwrap().contains("no bot's token"),
            "{why:?}"
        );
        let read = crate::items(&db, graph, None).await.unwrap();
        assert!(
            read.iter()
                .flat_map(|i| &i.links)
                .all(|l| l.unfollowed.is_some()),
            "shown with the item"
        );

        // A bot's that reaches it follows them.
        let bot = Forgejo::with_base(fake.base(), HOST, TOKEN.into(), LOGIN.into()).unwrap();
        credentials
            .add_forgejo_client(
                "dev",
                json!({"account": "bot", "repositories": ["git.example.com/o/r"]}),
                bot,
            )
            .await;
        assert_eq!(issues(&db, &credentials, |_, _, _| true).await.unwrap(), 3);
        let mut states = Vec::new();
        for id in &items {
            states.push(state(&db, *id).await);
        }
        assert_eq!(states, ["open", "done", "done", "open", "open"]);
        let why = unfollowed().await;
        assert_eq!(why[..4], [None, None, None, None]);
        assert!(
            why[4].is_some(),
            "no token of any kind reaches the other host"
        );
    }
}
