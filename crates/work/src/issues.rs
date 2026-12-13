//! Every open issue has an item (#611): an issue a session files is placed in its graph as it's filed, on an item
//! the session names or as a new item under a parent it names.

use serde_json::{Value, json};
use sloppod_contracts::SessionContext;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::agent::{
    Level, first_part_refused, graph_for, has_parts, in_graph, uuid_arg, work_error,
};
use super::rules::{LinkKind, Role};
use super::{Actor, NewItem, WorkError, WorkResult};

/// Where an issue goes: linked from an item, or from a new item of its own under `parent` (top level for `None`).
#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    Item { id: Uuid, role: Role },
    Under { parent: Option<Uuid> },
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
    actor: Actor<'_>,
    graph: Uuid,
    target: &str,
    title: &str,
    place: &Place,
) -> WorkResult<Placed> {
    let mut tx = db.begin().await?;
    super::lock_graph(&mut tx, actor.user, graph).await?;
    let target = super::check_target(&mut tx, actor.user, LinkKind::Issue, target.trim()).await?;
    if let Some((item, title)) = linked_from(&mut tx, actor.user, &target).await? {
        return Ok(Placed {
            item,
            title,
            now: false,
        });
    }
    let (item, role) = match place {
        Place::Item { id, role } => (*id, *role),
        Place::Under { parent } => {
            // Checked when proposed, and again here: its parts may have gone meanwhile, and a first part would finish
            // a parent with work of its own once the part is done.
            if let Some(parent) = parent {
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
                parent_id: *parent,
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
    let placed = place_issue(db, actor, graph, &target, title, &place)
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
    use crate::{NewLink, add_link, create_graph, create_item, item, move_state};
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
}
