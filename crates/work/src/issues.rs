//! Every open issue has an item (#611): an issue a session files is placed in its graph as it's filed, on an item
//! the session names or as a new item under a parent it names; and a sweep files any other open issue of a graph's
//! repositories in its Inbox.

use std::collections::HashSet;

use serde_json::{Value, json};
use sloppod_contracts::SessionContext;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::agent::{
    Level, first_part_refused, graph_for, has_parts, in_graph, uuid_arg, work_error,
};
use super::rules::{LinkKind, Role};
use super::{Actor, NewItem, WorkError, WorkResult, follow};
use sloppod_accounts::credentials::Credentials;

/// Where an issue goes: linked from an item, or from a new item of its own under `parent` (top level for `None`).
#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    Item {
        id: Uuid,
        role: Role,
    },
    Under {
        parent: Option<Uuid>,
    },
    /// A new item of its own in the graph's Inbox, which is made if the graph has none (or only a dropped one).
    Inbox,
}

/// The item an issue is linked from, and whether it was placed just now or was linked already.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub item: Uuid,
    pub title: String,
    pub now: bool,
}

/// The longest an item's title is; an issue's can be longer.
const TITLE_MAX: usize = 200;

/// The item one of the owner's issues is linked from, in any of their graphs and in any state: an issue linked from a
/// done or dropped item is placed as much as one linked from an open item.
async fn linked_from(
    tx: &mut PgConnection,
    owner: &str,
    target: &str,
) -> sqlx::Result<Option<(Uuid, String)>> {
    sqlx::query_as(
        "select i.id, i.title from work_links l join work_items i on i.id = l.item_id \
         join work_graphs g on g.id = i.graph_id \
         where g.owner = $1 and l.kind = 'issue' \
         and split_part(lower(l.target), '#', 1) = split_part(lower($2), '#', 1) \
         and ltrim(split_part(l.target, '#', 2), '+0') = ltrim(split_part($2, '#', 2), '+0') \
         order by l.created_at limit 1",
    )
    .bind(owner)
    .bind(target)
    .fetch_optional(&mut *tx)
    .await
}

/// Gives issue `target` (`owner/repo#n`), titled `title`, its place in `graph`, under the graph's lock: linked from
/// `place`'s item, or from a new item under its parent, completing it. An issue an item of the owner's links already
/// is left where it is, which makes placing one again (after a cut-off attempt) do nothing.
pub async fn place_issue(
    db: &PgPool,
    owner: &str,
    actor: Actor<'_>,
    graph: Uuid,
    target: &str,
    title: &str,
    place: &Place,
) -> WorkResult<Placed> {
    let mut tx = db.begin().await?;
    super::lock_graph(&mut tx, owner, graph).await?;
    let target = super::check_target(&mut tx, owner, LinkKind::Issue, target.trim()).await?;
    if let Some((item, title)) = linked_from(&mut tx, owner, &target).await? {
        return Ok(Placed {
            item,
            title,
            now: false,
        });
    }
    let (item, role) = match place {
        Place::Item { id, role } => (*id, *role),
        Place::Under { .. } | Place::Inbox => {
            let parent = match place {
                Place::Under { parent } => *parent,
                _ => Some(inbox(&mut tx, actor, graph).await?),
            };
            // Checked when proposed, and again here: its parts may have gone meanwhile, and a first part would finish
            // a parent with work of its own once the part is done. The Inbox takes its first part.
            if let Place::Under {
                parent: Some(parent),
            } = place
            {
                let has_parts: bool = sqlx::query_scalar(
                    "select exists (select 1 from work_items where parent_id = $1)",
                )
                .bind(parent)
                .fetch_one(&mut *tx)
                .await?;
                if !has_parts {
                    return super::conflict(
                        "the parent named for it has no parts any more, and a first part takes splitting it",
                    );
                }
            }
            let title: String = title.trim().chars().take(TITLE_MAX).collect();
            let title = if title.trim().is_empty() {
                target.clone()
            } else {
                title
            };
            let new = NewItem {
                title,
                description: String::new(),
                parent_id: parent,
                after: None,
            };
            (
                super::insert_item(&mut tx, actor, graph, &new).await?,
                Role::Completes,
            )
        }
    };
    let title: Option<String> =
        sqlx::query_scalar("select title from work_items where id = $1 and graph_id = $2")
            .bind(item)
            .bind(graph)
            .fetch_optional(&mut *tx)
            .await?;
    let title = title.ok_or(WorkError::NotFound)?;
    super::insert_link(&mut tx, actor, graph, item, LinkKind::Issue, &target, role).await?;
    super::settle(&mut tx, actor, graph, &[item]).await?;
    tx.commit().await?;
    Ok(Placed {
        item,
        title,
        now: true,
    })
}

/// What the sweep's Inbox is called, and says of itself.
pub const INBOX: &str = "Inbox";
const INBOX_DESCRIPTION: &str = "Open issues no item linked, which sloppod's sweep files here (#611). Triage them: \
    move each where it belongs, or drop it.";

/// The graph's Inbox, in a graph locked for the change: the one it has unless that was dropped or deleted, or else a
/// new one, last at the top level.
async fn inbox(tx: &mut PgConnection, actor: Actor<'_>, graph: Uuid) -> WorkResult<Uuid> {
    let kept: Option<Uuid> = sqlx::query_scalar(
        "select i.id from work_graphs g join work_items i on i.id = g.inbox_id \
         where g.id = $1 and i.state <> 'dropped'",
    )
    .bind(graph)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(inbox) = kept {
        return Ok(inbox);
    }
    let new = NewItem {
        title: INBOX.into(),
        description: INBOX_DESCRIPTION.into(),
        parent_id: None,
        after: None,
    };
    let inbox = super::insert_item(tx, actor, graph, &new).await?;
    sqlx::query("update work_graphs set inbox_id = $2 where id = $1")
        .bind(graph)
        .bind(inbox)
        .execute(&mut *tx)
        .await?;
    Ok(inbox)
}

/// The graph's Inbox and how many of its parts are open or active, if it has one that isn't dropped.
pub async fn inbox_of(db: &PgPool, graph: Uuid) -> sqlx::Result<Option<(Uuid, i64)>> {
    sqlx::query_as(
        "select i.id, (select count(*) from work_items p where p.parent_id = i.id \
           and p.state in ('open', 'active')) \
         from work_graphs g join work_items i on i.id = g.inbox_id \
         where g.id = $1 and i.state <> 'dropped'",
    )
    .bind(graph)
    .fetch_optional(db)
    .await
}

/// What a sweep did: how many issues it filed, and the open issues it listed in each repository it read, by owner and
/// repository (lowercased), which stand in for reading each of them on its own (#611).
#[derive(Debug, Default)]
pub struct Swept {
    pub filed: usize,
    pub open: Vec<(String, String, HashSet<u64>)>,
}

/// Sweeps each graph's repositories (those its items link issues or pull requests of) that are `due` (given the owner
/// and the repository) for open issues no item of the owner's links, in any state, and files each in the graph's
/// Inbox, as the runtime. Pull requests, and issues with a label in `skip`, are left alone. A repository two of the
/// owner's graphs cover files its issues in the first. A repository that fails is left for the next sweep, and the
/// rest are swept.
pub async fn sweep(
    db: &PgPool,
    credentials: &Credentials,
    skip: &[String],
    mut due: impl FnMut(&str, &str) -> bool,
) -> WorkResult<Swept> {
    let covered: Vec<(String, Uuid, String)> = sqlx::query_as(
        "select g.owner, g.id, lower(split_part(l.target, '#', 1)) as repo from work_links l \
         join work_items i on i.id = l.item_id join work_graphs g on g.id = i.graph_id \
         where l.kind in ('issue', 'pull_request') \
         group by g.owner, g.id, g.created_at, repo order by g.owner, repo, g.created_at, g.id",
    )
    .fetch_all(db)
    .await?;
    let mut swept = Swept::default();
    let mut last: Option<(String, String)> = None;
    for (owner, graph, repo) in covered {
        // Each repository is swept once per owner, into the first of their graphs that covers it.
        let key = (owner.clone(), repo.clone());
        if last.as_ref() == Some(&key) {
            continue;
        }
        last = Some(key);
        if !due(&owner, &repo) {
            continue;
        }
        let read = async {
            let app = credentials.github(&owner).await?;
            app.open_issues(&repo).await
        };
        let open = match read.await {
            Ok(open) => open,
            Err(e) => {
                tracing::debug!(%owner, %repo, error = %format!("{e:#}"), "sweeping a repository's issues");
                continue;
            }
        };
        let numbers = open
            .iter()
            .filter_map(|issue| issue["number"].as_u64())
            .collect();
        match sweep_repo(db, &owner, graph, &repo, &open, skip).await {
            Ok(filed) => {
                swept.filed += filed;
                swept.open.push((owner, repo, numbers));
            }
            Err(e) => {
                tracing::warn!(%owner, %repo, error = ?e, "filing a repository's issues in the Inbox")
            }
        }
    }
    Ok(swept)
}

/// Files the issues of `open`, one repository's, that no item of the owner's links in `graph`'s Inbox.
async fn sweep_repo(
    db: &PgPool,
    owner: &str,
    graph: Uuid,
    repo: &str,
    open: &[Value],
    skip: &[String],
) -> WorkResult<usize> {
    let actor = Actor {
        user: follow::RUNTIME,
        session: None,
    };
    // By number, as a link's may have been written with leading zeros.
    let linked: HashSet<u64> = sqlx::query_scalar::<_, String>(
        "select split_part(l.target, '#', 2) from work_links l join work_items i on i.id = l.item_id \
         join work_graphs g on g.id = i.graph_id where g.owner = $1 and l.kind = 'issue' \
         and split_part(lower(l.target), '#', 1) = $2",
    )
    .bind(owner)
    .bind(repo)
    .fetch_all(db)
    .await?
    .into_iter()
    .filter_map(|number| number.parse().ok())
    .collect();
    let mut filed = 0;
    for issue in open {
        let Some(number) = issue["number"].as_u64() else {
            continue;
        };
        if linked.contains(&number) || skipped(issue, skip) {
            continue;
        }
        if placing(db, issue["body"].as_str().unwrap_or_default()).await? {
            continue;
        }
        let target = sloppod_github::names::pull_ref(repo, number);
        let title = issue["title"].as_str().unwrap_or_default();
        let placed = place_issue(db, owner, actor, graph, &target, title, &Place::Inbox).await?;
        if placed.now {
            filed += 1;
        }
    }
    Ok(filed)
}

/// Whether an issue has a label the deployment skips, compared without case.
fn skipped(issue: &Value, skip: &[String]) -> bool {
    issue["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|label| {
            let label = label.to_lowercase();
            skip.iter().any(|s| s.trim().to_lowercase() == label)
        })
}

/// Whether an issue is one an approved `propose_issues` is filing with a `work` of its own, by the mark the proposal
/// left in its body: the proposal places it itself once it has filed the rest, and the sweep leaves it to that. Once the
/// proposal is carried out or failed, the sweep takes it if it's still unplaced.
async fn placing(db: &PgPool, body: &str) -> sqlx::Result<bool> {
    for (proposal, item) in sloppod_github::names::proposal_marks(body) {
        let Ok(item) = i32::try_from(item) else {
            continue;
        };
        let pending: bool = sqlx::query_scalar(
            "select exists (select 1 from proposals where id = $1 and kind = 'github.issue.create' \
             and status = 'approved' and payload->'issues'->$2 ? 'work')",
        )
        .bind(proposal)
        .bind(item)
        .fetch_one(db)
        .await?;
        if pending {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Checks where a session asks for an issue it files to go (`propose_issues`' `work`): an `item` of a graph it tracks,
/// linked with `role` (completes by default), or a `parent_id` for a new item, which has parts already, as a first
/// part takes splitting the parent (`update_work`'s `split`). Returns it as the proposal keeps it, with the graph.
pub async fn placement(
    db: &PgPool,
    session: &SessionContext,
    work: &Value,
) -> std::result::Result<Value, String> {
    if !work.is_object() {
        return Err("`work` is an object, with `item` or `parent_id`".into());
    }
    let (graph, level) = graph_for(session, work)?;
    if level < Level::Track {
        return Err("this session's work grant of that graph is read only".into());
    }
    let owner = session.owner.as_str();
    match (work.get("item"), work.get("parent_id")) {
        (Some(_), None) => {
            let item = in_graph(db, owner, graph, uuid_arg(work, "item")?).await?;
            let role = match work.get("role") {
                None => Role::Completes,
                Some(role) => serde_json::from_value(role.clone())
                    .map_err(|_| "`role` is completes or related")?,
            };
            Ok(json!({"graph": graph, "item": item.id, "role": role}))
        }
        (None, Some(_)) => {
            let parent = in_graph(db, owner, graph, uuid_arg(work, "parent_id")?).await?;
            if !has_parts(db, parent.id).await? {
                return Err(first_part_refused(&parent.title)
                    .replace("pass `split: true` and add", "add it with update_work first, and add"));
            }
            Ok(json!({"graph": graph, "parent_id": parent.id}))
        }
        _ => Err("give `work` either `item`, an item to link the issue from, or `parent_id`, the item a new \
                  item for it is part of"
            .into()),
    }
}

/// Places a filed issue where [`placement`] said, if the session still tracks that graph. Returns a sentence for the
/// session about where it went.
pub async fn place(
    db: &PgPool,
    session: &SessionContext,
    placement: &Value,
    repo: &str,
    number: u64,
    title: &str,
) -> std::result::Result<String, String> {
    let (graph, level) = graph_for(session, placement)?;
    if level < Level::Track {
        return Err("this session's work grant of that graph is read only".into());
    }
    let place = match (placement["item"].as_str(), placement["parent_id"].as_str()) {
        (Some(_), _) => Place::Item {
            id: uuid_arg(placement, "item")?,
            role: serde_json::from_value(placement["role"].clone()).unwrap_or(Role::Completes),
        },
        (None, Some(_)) => Place::Under {
            parent: Some(uuid_arg(placement, "parent_id")?),
        },
        (None, None) => return Err("no item or parent to place it on".into()),
    };
    let actor = Actor {
        user: &session.owner,
        session: session.session_id.parse().ok(),
    };
    let target = sloppod_github::names::pull_ref(repo, number);
    let placed = place_issue(db, &session.owner, actor, graph, &target, title, &place)
        .await
        .map_err(work_error)?;
    Ok(if placed.now {
        format!(
            "#{number} is linked from item {} \"{}\".",
            placed.item, placed.title
        )
    } else {
        format!(
            "#{number} was linked already, from item {} \"{}\".",
            placed.item, placed.title
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::State;
    use crate::{NewLink, add_link, create_graph, create_item, item, move_state, set_link_status};
    use sloppod_contracts::{Grant, capability};

    fn granted_at(graph: Uuid, level: &str) -> SessionContext {
        SessionContext {
            session_id: Uuid::now_v7().to_string(),
            owner: "dev".into(),
            grants: vec![Grant::new(
                capability::WORK,
                json!({"graph": graph, "name": "g", "level": level}),
            )],
            role: Default::default(),
        }
    }

    async fn new_item(db: &PgPool, graph: Uuid, title: &str, parent: Option<Uuid>) -> Uuid {
        let actor = Actor {
            user: "dev",
            session: None,
        };
        let new = NewItem {
            title: title.into(),
            description: String::new(),
            parent_id: parent,
            after: None,
        };
        create_item(db, actor, graph, &new).await.unwrap().id
    }

    async fn linking(db: &PgPool, target: &str) -> Vec<(Uuid, String)> {
        sqlx::query_as(
            "select item_id, role from work_links where kind = 'issue' and target = $1 order by created_at",
        )
        .bind(target)
        .fetch_all(db)
        .await
        .unwrap()
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_filed_issue_becomes_a_part_of_the_parent_it_names_once(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let parent = new_item(&db, graph, "Parent", None).await;
        new_item(&db, graph, "First part", Some(parent)).await;
        let session = granted_at(graph, "track");

        let placement = placement(&db, &session, &json!({"parent_id": parent.to_string()}))
            .await
            .unwrap();
        assert_eq!(placement, json!({"graph": graph, "parent_id": parent}));
        let said = place(&db, &session, &placement, "o/r", 7, "Flaky test")
            .await
            .unwrap();
        let links = linking(&db, "o/r#7").await;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].1, "completes");
        let new = item(&db, "dev", links[0].0).await.unwrap().unwrap();
        assert_eq!(
            (new.title.as_str(), new.parent_id),
            ("Flaky test", Some(parent))
        );
        assert!(said.starts_with("#7 is linked from item"), "{said}");

        // Placed again, as after a cut-off attempt: it's where it was.
        let again = place(&db, &session, &placement, "O/R", 7, "Flaky test")
            .await
            .unwrap();
        assert!(again.contains("was linked already"), "{again}");
        assert_eq!(linking(&db, "o/r#7").await.len(), 1);

        // A link written with leading zeros is the same issue.
        sqlx::query("update work_links set target = 'o/r#007' where target = 'o/r#7'")
            .execute(&db)
            .await
            .unwrap();
        let padded = place(&db, &session, &placement, "o/r", 7, "Flaky test")
            .await
            .unwrap();
        assert!(padded.contains("was linked already"), "{padded}");
        assert!(linking(&db, "o/r#7").await.is_empty());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_filed_issue_is_linked_from_the_item_it_names(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let target = new_item(&db, graph, "Target", None).await;
        let session = granted_at(graph, "track");
        let placement = placement(
            &db,
            &session,
            &json!({"item": target.to_string(), "role": "related"}),
        )
        .await
        .unwrap();
        place(&db, &session, &placement, "o/r", 8, "Follow-up")
            .await
            .unwrap();
        assert_eq!(
            linking(&db, "o/r#8").await,
            [(target, "related".to_owned())]
        );
    }

    /// An issue linked from a dropped item counts as placed: it stays there.
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn an_issue_linked_from_a_dropped_item_stays_there(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let dropped = new_item(&db, graph, "Dropped", None).await;
        let dev = Actor {
            user: "dev",
            session: None,
        };
        add_link(
            &db,
            dev,
            dropped,
            &NewLink {
                kind: LinkKind::Issue,
                target: "o/r#9".into(),
                role: Role::Completes,
            },
        )
        .await
        .unwrap();
        move_state(&db, dev, dropped, State::Dropped).await.unwrap();
        let placed = place_issue(
            &db,
            "dev",
            dev,
            graph,
            "o/r#9",
            "Again",
            &Place::Under { parent: None },
        )
        .await
        .unwrap();
        assert_eq!((placed.item, placed.now), (dropped, false));
        assert_eq!(linking(&db, "o/r#9").await.len(), 1);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_placement_is_checked_against_the_grant_and_the_graph(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let other = create_graph(&db, "dev", "other").await.unwrap().id;
        let elsewhere = new_item(&db, other, "Elsewhere", None).await;
        let lone = new_item(&db, graph, "Lone", None).await;
        let tracking = granted_at(graph, "track");
        let reading = granted_at(graph, "read");
        let refused = |work: Value, session: SessionContext| {
            let db = db.clone();
            async move { placement(&db, &session, &work).await.unwrap_err() }
        };
        assert!(
            refused(json!({"item": lone.to_string()}), reading.clone())
                .await
                .contains("read only")
        );
        assert!(
            refused(json!({"item": elsewhere.to_string()}), tracking.clone())
                .await
                .contains("no such item")
        );
        // A first part takes splitting its parent, which filing an issue doesn't do.
        assert!(
            refused(json!({"parent_id": lone.to_string()}), tracking.clone())
                .await
                .contains("has no parts yet")
        );
        assert!(
            refused(json!({}), tracking.clone())
                .await
                .contains("either")
        );
        assert!(
            refused(
                json!({"item": lone.to_string(), "parent_id": lone.to_string()}),
                tracking.clone()
            )
            .await
            .contains("either")
        );
        assert!(refused(json!("x"), tracking).await.contains("object"));
    }

    /// A fake GitHub whose `o/r` has these open issues and pull requests, as `/issues` lists them.
    async fn github(open: serde_json::Value) -> sloppod_github::GitHubApp {
        use axum::routing::get;
        let router = axum::Router::new().route(
            "/repos/{owner}/{name}/issues",
            get(move || {
                let open = open.clone();
                async move { axum::Json(open) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        sloppod_github::GitHubApp::for_user_with_api(&api, "token".into(), "octo".into()).unwrap()
    }

    async fn credentials(db: &PgPool, app: sloppod_github::GitHubApp) -> Credentials {
        use sloppod_accounts::credentials::GITHUB_APP;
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
        credentials
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn the_sweep_files_open_issues_no_item_links_into_the_inbox(db: PgPool) {
        let label = |name: &str| json!({"name": name});
        let app = github(json!([
            {"number": 1, "title": "Covered already", "labels": []},
            {"number": 2, "title": "Unplaced", "labels": [label("bug")]},
            {"number": 3, "title": "Won't do", "labels": [label("WontFix")]},
            {"number": 4, "title": "A pull request", "labels": [], "pull_request": {}},
            {"number": 5, "title": "Its item was dropped", "labels": []},
            {"number": 6, "title": "Its item is done", "labels": []},
            {"number": 7, "title": "Linked with leading zeros", "labels": []},
        ]))
        .await;
        let credentials = credentials(&db, app).await;
        let dev = Actor {
            user: "dev",
            session: None,
        };
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        // A second graph covering the same repository, made later: the first gets its issues.
        let later = create_graph(&db, "dev", "later").await.unwrap().id;
        let issue = |n: u64| NewLink {
            kind: LinkKind::Issue,
            target: format!("o/r#{n}"),
            role: Role::Completes,
        };
        let covered = new_item(&db, graph, "Covered", None).await;
        add_link(&db, dev, covered, &issue(1)).await.unwrap();
        let dropped = new_item(&db, graph, "Dropped", None).await;
        add_link(&db, dev, dropped, &issue(5)).await.unwrap();
        move_state(&db, dev, dropped, State::Dropped).await.unwrap();
        let done = new_item(&db, later, "Done", None).await;
        let link = add_link(&db, dev, done, &issue(6)).await.unwrap();
        set_link_status(&db, dev, link.id, crate::rules::LinkStatus::Finished)
            .await
            .unwrap();
        assert_eq!(item(&db, "dev", done).await.unwrap().unwrap().state, "done");
        let padded = NewLink {
            kind: LinkKind::Issue,
            target: "o/r#007".into(),
            role: Role::Completes,
        };
        add_link(&db, dev, covered, &padded).await.unwrap();

        let skip = vec!["wontfix".to_owned()];
        let mut asked = Vec::new();
        let swept = sweep(&db, &credentials, &skip, |owner, repo| {
            asked.push((owner.to_owned(), repo.to_owned()));
            true
        })
        .await
        .unwrap();
        assert_eq!(swept.filed, 1);
        assert_eq!(
            swept.open,
            [(
                "dev".to_owned(),
                "o/r".to_owned(),
                HashSet::from([1, 2, 3, 5, 6, 7])
            )],
            "what it listed stands in for reading each open issue"
        );
        assert_eq!(
            asked,
            [("dev".to_owned(), "o/r".to_owned())],
            "once per repository"
        );
        let (inbox, waiting) = inbox_of(&db, graph).await.unwrap().unwrap();
        assert_eq!(waiting, 1);
        assert_eq!(inbox_of(&db, later).await.unwrap(), None);
        let listed = crate::list_graphs(&db, "dev").await.unwrap();
        assert_eq!(
            (listed[0].inbox_id, listed[0].inbox_waiting),
            (Some(inbox), Some(1))
        );
        assert_eq!((listed[1].inbox_id, listed[1].inbox_waiting), (None, None));
        let links = linking(&db, "o/r#2").await;
        assert_eq!(links.len(), 1);
        let placed = item(&db, "dev", links[0].0).await.unwrap().unwrap();
        assert_eq!(
            (placed.title.as_str(), placed.parent_id),
            ("Unplaced", Some(inbox))
        );
        assert_eq!(links[0].1, "completes");
        for skipped in ["o/r#3", "o/r#4"] {
            assert!(linking(&db, skipped).await.is_empty(), "{skipped}");
        }
        for settled in [5, 6] {
            assert_eq!(linking(&db, &format!("o/r#{settled}")).await.len(), 1);
        }
        assert!(linking(&db, "o/r#7").await.is_empty(), "o/r#007 is o/r#7");

        // Swept again, nothing is filed twice, and the Inbox stays the one.
        assert_eq!(
            sweep(&db, &credentials, &skip, |_, _| true)
                .await
                .unwrap()
                .filed,
            0
        );
        assert_eq!(linking(&db, "o/r#2").await.len(), 1);
        assert_eq!(inbox_of(&db, graph).await.unwrap().unwrap().0, inbox);
        // What isn't due isn't swept.
        assert_eq!(
            sweep(&db, &credentials, &[], |_, _| false)
                .await
                .unwrap()
                .filed,
            0
        );
        assert!(linking(&db, "o/r#3").await.is_empty());

        // A dropped Inbox gives way to a new one.
        move_state(&db, dev, inbox, State::Dropped).await.unwrap();
        assert_eq!(
            sweep(&db, &credentials, &[], |_, _| true)
                .await
                .unwrap()
                .filed,
            1
        );
        let (again, _) = inbox_of(&db, graph).await.unwrap().unwrap();
        assert_ne!(again, inbox);
        assert_eq!(linking(&db, "o/r#3").await.len(), 1);
    }

    /// An issue an approved proposal has filed but not yet placed, as it files the rest of its batch first, is left to
    /// the proposal; once the proposal is done with it, failed here, the sweep takes it.
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn the_sweep_leaves_an_issue_its_proposal_is_placing(db: PgPool) {
        use sloppod_protocol::api::ProposalStatus;
        let session = sloppod_db::test_util::session(&db, "dev").await;
        let payload = json!({"repo": "o/r", "issues": [
            {"title": "Placed by its proposal", "body": "", "labels": [], "work": {"graph": Uuid::nil(), "parent_id": Uuid::nil()}},
        ]});
        let proposal = sloppod_db::db::insert_proposal(
            &db,
            session,
            "github.issue.create",
            ProposalStatus::Approved,
            &payload,
        )
        .await
        .unwrap()
        .id;
        let marked = format!(
            "Details\n\n{}",
            sloppod_github::names::proposal_marker(proposal, 0)
        );
        let app = github(json!([
            {"number": 1, "title": "Placed by its proposal", "body": marked, "labels": []},
        ]))
        .await;
        let credentials = credentials(&db, app).await;
        let dev = Actor {
            user: "dev",
            session: None,
        };
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let covered = new_item(&db, graph, "Covered", None).await;
        let other = NewLink {
            kind: LinkKind::Issue,
            target: "o/r#100".into(),
            role: Role::Completes,
        };
        add_link(&db, dev, covered, &other).await.unwrap();

        assert_eq!(
            sweep(&db, &credentials, &[], |_, _| true)
                .await
                .unwrap()
                .filed,
            0
        );
        assert!(linking(&db, "o/r#1").await.is_empty());
        sqlx::query("update proposals set status = 'failed' where id = $1")
            .bind(proposal)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            sweep(&db, &credentials, &[], |_, _| true)
                .await
                .unwrap()
                .filed,
            1
        );
        assert_eq!(linking(&db, "o/r#1").await.len(), 1);
    }

    /// A parent whose parts went while the proposal waited takes no first part from it.
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_parent_that_lost_its_parts_takes_no_issue(db: PgPool) {
        let graph = create_graph(&db, "dev", "g").await.unwrap().id;
        let parent = new_item(&db, graph, "Parent", None).await;
        let part = new_item(&db, graph, "Part", Some(parent)).await;
        let session = granted_at(graph, "track");
        let placement = placement(&db, &session, &json!({"parent_id": parent.to_string()}))
            .await
            .unwrap();
        sqlx::query("delete from work_items where id = $1")
            .bind(part)
            .execute(&db)
            .await
            .unwrap();
        let refused = place(&db, &session, &placement, "o/r", 7, "Late")
            .await
            .unwrap_err();
        assert!(refused.contains("no parts any more"), "{refused}");
        assert!(linking(&db, "o/r#7").await.is_empty());
    }

    #[test]
    fn skipped_labels_compare_without_case() {
        let skip = ["équipe".to_owned(), " WontFix ".to_owned()];
        let issue = |label: &str| json!({"labels": [label]});
        assert!(skipped(&issue("Équipe"), &skip));
        assert!(skipped(&issue("wontfix"), &skip));
        assert!(!skipped(&issue("bug"), &skip));
        assert!(!skipped(&json!({}), &skip));
    }
}
