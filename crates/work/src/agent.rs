//! Agents on the work graph (ADR 30): the `work` grant and its levels, sloppod's MCP tools for reading and tracking a
//! graph, `plan` changes as proposals, and what a session is told about the graph and the items it's linked to.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sloppod_contracts::{
    Error, Grant, Manifest, ProposalKind, Result, SessionContext, ToolSpec, capability,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::rules::{LinkKind, LinkStatus, Role, State};
use super::text;
use super::{Actor, ItemEdit, ItemMove, NewItem, NewLink, WorkError};
use sloppod_base::api_error::failure_message;

/// What a `work` grant lets a session do with its graph (ADR 30), each level including the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// See the graph.
    Read,
    /// Also add items and edges, link sessions, pull requests and issues, and move items between open, active and
    /// done.
    Track,
    /// Also rank, reparent, drop and reopen items: as proposals, when an agent does it.
    Plan,
}

impl Level {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "read" => Level::Read,
            "track" => Level::Track,
            "plan" => Level::Plan,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Read => "read",
            Level::Track => "track",
            Level::Plan => "plan",
        }
    }
}

/// The graphs a session's `work` grants cover, each with its level.
pub fn granted(session: &SessionContext) -> Vec<(Uuid, Level)> {
    session
        .grants
        .iter()
        .filter(|g| g.capability == capability::WORK)
        .filter_map(|g| {
            Some((
                g.param("graph")?.parse().ok()?,
                Level::parse(g.param("level")?)?,
            ))
        })
        .collect()
}

/// A grant of one of the owner's graphs at `level`, for `POST /sessions/{id}/grants`.
pub async fn grant(db: &PgPool, owner: &str, params: &Value) -> std::result::Result<Grant, String> {
    let graph = super::graph(db, owner, graph_param(params)?)
        .await
        .map_err(failure_message)?
        .ok_or("that isn't one of your work graphs")?;
    grant_of(&graph, params)
}

/// The graph a work grant's `params` name.
pub fn graph_param(params: &Value) -> std::result::Result<Uuid, String> {
    params["graph"]
        .as_str()
        .and_then(|g| g.parse().ok())
        .ok_or_else(|| "a work grant names its `graph` by id".into())
}

/// A grant of `graph`, one of the owner's, at the level `params` ask for, `track` by default.
pub fn grant_of(graph: &super::WorkGraph, params: &Value) -> std::result::Result<Grant, String> {
    let level = match params["level"].as_str() {
        None => Level::Track,
        Some(level) => Level::parse(level).ok_or("`level` is read, track or plan")?,
    };
    Ok(Grant::new(
        capability::WORK,
        json!({"graph": graph.id, "name": graph.name, "level": level.as_str()}),
    ))
}

/// A sub-session's grant of its parent's graph: at most `track` (ADR 30's attenuation), and no more than the parent's.
pub fn inherited(grant: &mut Grant) {
    let level = grant
        .param("level")
        .and_then(Level::parse)
        .unwrap_or(Level::Read)
        .min(Level::Track);
    grant.params["level"] = json!(level.as_str());
}

/// The graph a call is about: the one it names, which the session must hold a grant of, or else its only one.
pub(crate) fn graph_for(
    session: &SessionContext,
    arguments: &Value,
) -> std::result::Result<(Uuid, Level), String> {
    let granted = granted(session);
    match arguments["graph"].as_str() {
        Some(named) => {
            let id: Uuid = named.parse().map_err(|_| "`graph` is a graph's id")?;
            granted
                .into_iter()
                .find(|(graph, _)| *graph == id)
                .ok_or_else(|| "this session has no work grant of that graph".into())
        }
        None => match granted.as_slice() {
            [] => Err("this session has no work grant".into()),
            [only] => Ok(*only),
            _ => Err("this session has several work graphs; say which with `graph`".into()),
        },
    }
}

/// The item an `update_work` call links the calling session to, if that's what it does.
pub fn linked_itself(session: &SessionContext, arguments: &Value) -> Option<Uuid> {
    let target = arguments["target"].as_str().unwrap_or(&session.session_id);
    (arguments["action"] == "link"
        && arguments["kind"] == "session"
        && target == session.session_id)
        .then(|| uuid_arg(arguments, "item").ok())
        .flatten()
}

pub(crate) fn uuid_arg(arguments: &Value, key: &str) -> std::result::Result<Uuid, String> {
    arguments[key]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("give `{key}`, an id"))
}

/// What a session's tools answer once the owner has deleted the graph its grant names.
pub(crate) const GONE: &str = "that work graph is gone: its owner deleted it";

pub(crate) fn work_error(e: WorkError) -> String {
    match e {
        WorkError::NotFound => "no such item or link in this graph".into(),
        WorkError::Invalid(message) | WorkError::Conflict(message) => message,
        WorkError::Db(e) => failure_message(e),
    }
}

/// Checks that `item` is in `graph`, so a grant of one graph reaches nothing in another.
pub(crate) async fn in_graph(
    db: &PgPool,
    owner: &str,
    graph: Uuid,
    item: Uuid,
) -> std::result::Result<super::Item, String> {
    match super::item(db, owner, item)
        .await
        .map_err(failure_message)?
    {
        Some(found) if found.graph_id == graph => Ok(found),
        _ => Err("no such item in this graph".into()),
    }
}

pub(crate) async fn has_parts(db: &PgPool, item: Uuid) -> std::result::Result<bool, String> {
    sqlx::query_scalar("select exists (select 1 from work_items where parent_id = $1)")
        .bind(item)
        .fetch_one(db)
        .await
        .map_err(failure_message)
}

/// An item with parts is done once they are, if nothing completing is linked to it: a first part added to an item
/// with work of its own would finish it without that work (session 4e4af275, the second-tier map).
pub(crate) fn first_part_refused(title: &str) -> String {
    format!(
        "\"{title}\" has no parts yet, and a first part makes it done once its parts are, if nothing completing is \
         linked to it. If you're splitting it, pass `split: true` and add all of its remaining work as parts. If \
         the new item only feeds into it, add it beside it (with its `parent_id`, if it has one) and `block` it with \
         the new item."
    )
}

/// How many lines `list_work`'s `graph` and `frontier` views answer with by default, and at most.
const LIST_PAGE: usize = 100;
const LIST_MAX: usize = 500;

pub const LIST: &str = "list_work";
pub const UPDATE: &str = "update_work";
pub const PROPOSE_PLAN: &str = "propose_work_plan";

/// The work tools a session gets: none without a `work` grant, `update_work` from `track`, and the plan proposal's
/// tool only at `plan`.
pub fn shown(session: &SessionContext, tool: &str) -> bool {
    let best = granted(session).into_iter().map(|(_, level)| level).max();
    match tool {
        LIST => best.is_some(),
        UPDATE => best >= Some(Level::Track),
        PROPOSE_PLAN => best == Some(Level::Plan),
        _ => true,
    }
}

pub fn tools(session: &SessionContext) -> Vec<Value> {
    let tools = [
        json!({
            "name": LIST,
            "description": "Read the work graph this session is granted (ADR 30), as text. `view: \"graph\"` lists \
                its items that aren't done or dropped as a tree, a line each: id, [state], title, links and what \
                still blocks it. `view: \"frontier\"` lists what's ready to start, in order; read it after your \
                context was compacted rather than relying on memory. `view: \"item\"` shows one item in full: its \
                description, parts, links with their ids (for `unlink` and `link_status`) and history. Long lists \
                come a page at a time, and say how to read on.",
            "inputSchema": sloppod_base::paging::schema(json!({
                "type": "object",
                "properties": {
                    "graph": {"type": "string", "description": "The graph's id; defaults to the only one granted"},
                    "view": {"type": "string", "enum": ["graph", "frontier", "item"], "default": "graph"},
                    "item": {"type": "string", "description": "The item's id, for `view: \"item\"`"},
                    "closed": {"type": "boolean", "default": false, "description": "For `view: \"graph\"`: also list done and dropped items"},
                },
            }), LIST_PAGE, LIST_MAX),
        }),
        json!({
            "name": UPDATE,
            "description": "Track work in the graph, applied at once and recorded in the item's history, which the \
                user can undo: add an item (`add_item`, last among its siblings; with `unattended: true` it also \
                proposes the `unattended` mark, which the user decides; an item's first part \
                needs `split: true`, since one with parts and no links of its own is done once they are), edit one (`edit_item`; changing \
                the description clears the item's `unattended` mark), move it \
                between open, active and done (`set_state`), say one blocks another (`block`, `unblock`; with a \
                `delay` it also waits that long after the blocker is done, e.g. for data to build up after a \
                deploy), or that an item waits until a date (`block` with `until`; `unblock` without `blocks` \
                clears it), and link \
                an issue, pull request, session or proposal (`link`, with `role` completes or related; a session \
                link defaults to this session) or change or remove a link (`link_status`, `unlink`). Hand back an \
                item you leave unfinished with `wrap_up`: push your branch first, and give a `note` of what's done \
                and what's left; it records the note and your branch on the item, for the session that carries \
                on, and unlinks this session, leaving the description and its `unattended` mark as they are. An \
                item is done by itself once its completing links finish and its parts are done. Ranking, \
                reparenting, dropping and reopening are plan changes: propose_work_plan.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "graph": {"type": "string", "description": "The graph's id; defaults to the only one granted"},
                    "action": {"type": "string", "enum": ["add_item", "edit_item", "set_state", "block", "unblock", "link", "unlink", "link_status", "wrap_up"]},
                    "item": {"type": "string", "description": "The item's id (every action but add_item, unlink and link_status)"},
                    "title": {"type": "string"},
                    "description": {"type": "string"},
                    "parent_id": {"type": "string", "description": "For add_item: the item it's part of"},
                    "split": {"type": "boolean", "description": "For add_item: the parent has no parts yet, and you're splitting all of its remaining work into parts"},
                    "unattended": {"type": "boolean", "description": "For add_item: also propose marking it unattended: its description says what done looks like"},
                    "state": {"type": "string", "enum": ["open", "active", "done"]},
                    "blocks": {"type": "string", "description": "For block and unblock: the item that `item` blocks"},
                    "delay": {"type": "string", "description": "For block: how long `blocks` waits after `item` is done, e.g. \"7d\", \"12h\" or \"2w\"; given again it changes, and left out it clears"},
                    "until": {"type": "string", "description": "For block without `blocks`: the date `item` waits until, \"2026-12-20\" (midnight UTC) or an RFC 3339 time"},
                    "kind": {"type": "string", "enum": ["issue", "pull_request", "session", "proposal"]},
                    "target": {"type": "string", "description": "owner/repo#n for an issue or pull request, an id for a session or proposal"},
                    "role": {"type": "string", "enum": ["completes", "related"]},
                    "link": {"type": "string", "description": "The link's id, for unlink and link_status"},
                    "status": {"type": "string", "enum": ["open", "finished", "abandoned"]},
                    "note": {"type": "string", "description": "For wrap_up: what's done, what's left, and anything the next session should know"},
                    "branch": {"type": "string", "description": "For wrap_up: the branch you pushed the work to, if not your session branch"},
                    "repo": {"type": "string", "description": "For wrap_up: the repository `branch` is in, if not your first"},
                },
                "required": ["action"],
            },
        }),
    ];
    tools
        .into_iter()
        .filter(|tool| shown(session, tool["name"].as_str().unwrap_or_default()))
        .collect()
}

/// Runs `list_work` or `update_work` for a session.
pub async fn call(
    db: &PgPool,
    session: &SessionContext,
    name: &str,
    arguments: &Value,
) -> std::result::Result<String, String> {
    let (graph, level) = graph_for(session, arguments)?;
    let owner = session.owner.as_str();
    if name == LIST {
        return list(db, owner, graph, arguments).await;
    }
    if level < Level::Track {
        return Err("this session's work grant of that graph is read only".into());
    }
    super::graph(db, owner, graph)
        .await
        .map_err(failure_message)?
        .ok_or(GONE)?;
    let actor = Actor {
        user: owner,
        session: session.session_id.parse().ok(),
    };
    let item = || uuid_arg(arguments, "item");
    let text = |key: &str| arguments[key].as_str().map(str::to_owned);
    let done = |item: super::Item| Ok(format!("Done: {}", text::line(&item, &Default::default())));
    match arguments["action"].as_str().unwrap_or_default() {
        // The runtime handles `unattended: true` (`add_unattended`), since it files a proposal.
        "add_item" if adds_unattended(arguments) => {
            Err("the runtime adds an item marked unattended, and it didn't here".into())
        }
        "add_item" => done(add(db, actor, graph, arguments).await?),
        "edit_item" => {
            let item = in_graph(db, owner, graph, item()?).await?;
            let edit = ItemEdit {
                title: text("title"),
                description: text("description"),
                unattended: None,
            };
            done(
                super::edit_item(db, actor, item.id, &edit)
                    .await
                    .map_err(work_error)?,
            )
        }
        "set_state" => {
            let item = in_graph(db, owner, graph, item()?).await?;
            let to = arguments["state"]
                .as_str()
                .and_then(State::parse)
                .ok_or("`state` is open, active or done")?;
            if to == State::Dropped || item.state == State::Dropped.as_str() {
                return Err(plan_change(level));
            }
            done(
                super::track_state(db, actor, item.id, to)
                    .await
                    .map_err(work_error)?,
            )
        }
        action @ ("block" | "unblock") if arguments.get("blocks").is_none() => {
            let item = in_graph(db, owner, graph, item()?).await?;
            let until = match (action, text("until")) {
                ("block", Some(until)) => Some(parse_until(&until)?),
                ("block", None) => {
                    return Err("give `blocks`, the item `item` blocks, or `until`, a date".into());
                }
                (_, _) => None,
            };
            done(
                super::block_until(db, actor, item.id, until)
                    .await
                    .map_err(work_error)?,
            )
        }
        action @ ("block" | "unblock") => {
            let blocker = in_graph(db, owner, graph, item()?).await?;
            let blocked = in_graph(db, owner, graph, uuid_arg(arguments, "blocks")?).await?;
            let changed = if action == "block" {
                let delay = text("delay").map(|d| parse_delay(&d)).transpose()?;
                super::add_block(db, actor, blocker.id, blocked.id, delay).await
            } else {
                super::remove_block(db, actor, blocker.id, blocked.id).await
            };
            changed.map_err(work_error)?;
            // Answer with the blocked item, whose line shows what holds it.
            done(in_graph(db, owner, graph, blocked.id).await?)
        }
        "link" => {
            let item = in_graph(db, owner, graph, item()?).await?;
            let kind: LinkKind = serde_json::from_value(arguments["kind"].clone())
                .map_err(|_| "`kind` is issue, pull_request, session or proposal")?;
            let target = match (text("target"), kind) {
                (Some(target), _) => target,
                (None, LinkKind::Session) => session.session_id.clone(),
                (None, _) => return Err("give the link's `target`".into()),
            };
            let role: Role = serde_json::from_value(arguments["role"].clone())
                .map_err(|_| "`role` is completes or related")?;
            let link = super::add_link(db, actor, item.id, &NewLink { kind, target, role })
                .await
                .map_err(work_error)?;
            Ok(format!("Linked (link {}): {}", link.id, text::link(&link)))
        }
        action @ ("unlink" | "link_status") => {
            let link = uuid_arg(arguments, "link")?;
            let on = super::link_item(db, owner, link)
                .await
                .map_err(failure_message)?
                .ok_or("no such link in this graph")?;
            in_graph(db, owner, graph, on).await?;
            if action == "unlink" {
                super::remove_link(db, actor, link)
                    .await
                    .map_err(work_error)?;
                return Ok("Unlinked.".into());
            }
            let status: LinkStatus = serde_json::from_value(arguments["status"].clone())
                .map_err(|_| "`status` is open, finished or abandoned")?;
            let link = super::set_link_status(db, actor, link, status)
                .await
                .map_err(work_error)?;
            Ok(format!("Link {} is now: {}", link.id, text::link(&link)))
        }
        "wrap_up" => {
            let item = in_graph(db, owner, graph, item()?).await?;
            let session_id = actor.session.ok_or("only a session wraps an item up")?;
            let (pushed, branch) = wrapped_on(session, text("repo"), text("branch"))?;
            let run_id: Option<Uuid> =
                sqlx::query_scalar("select autopilot_run from sessions where id = $1")
                    .bind(session_id)
                    .fetch_optional(db)
                    .await
                    .map_err(failure_message)?
                    .flatten();
            let wrap_up = super::WrapUp {
                note: text("note").unwrap_or_default(),
                session_id,
                repo: pushed.map(|p| p.repo.to_owned()),
                branch,
                run_id,
                at: chrono::Utc::now(),
            };
            done(
                super::wrap_up(db, actor, item.id, &wrap_up)
                    .await
                    .map_err(work_error)?,
            )
        }
        other => Err(format!("{other:?} isn't one of update_work's actions")),
    }
}

/// Adds the item `add_item` describes.
async fn add(
    db: &PgPool,
    actor: Actor<'_>,
    graph: Uuid,
    arguments: &Value,
) -> std::result::Result<super::Item, String> {
    let owner = actor.user;
    let parent_id = match arguments["parent_id"].as_str() {
        Some(_) => {
            let parent = in_graph(db, owner, graph, uuid_arg(arguments, "parent_id")?).await?;
            if arguments["split"] != json!(true) && !has_parts(db, parent.id).await? {
                return Err(first_part_refused(&parent.title));
            }
            Some(parent.id)
        }
        None => None,
    };
    let text = |key: &str| arguments[key].as_str().map(str::to_owned);
    let new = NewItem {
        title: text("title").ok_or("give the item a `title`")?,
        description: text("description").unwrap_or_default(),
        parent_id,
        after: None,
    };
    super::create_item(db, actor, graph, &new)
        .await
        .map_err(work_error)
}

/// Whether an `update_work` call adds an item and asks for it to be marked unattended.
pub fn adds_unattended(arguments: &Value) -> bool {
    arguments["action"] == "add_item" && arguments["unattended"] == json!(true)
}

/// An item `add_item` added with `unattended: true`, and the payload of the plan proposal (`PLAN_KIND`) that marks it,
/// for the runtime to file.
pub struct AddedUnattended {
    pub item: super::Item,
    pub line: String,
    pub mark: Value,
}

/// `add_item` with `unattended: true` (#542): adds the item unmarked, and prepares the proposal marking it with its
/// description as written, which only the owner decides. Asking widens nothing, so `track` is enough for it; marking
/// an item that already exists stays a `plan` change.
pub async fn add_unattended(
    db: &PgPool,
    session: &SessionContext,
    arguments: &Value,
) -> std::result::Result<AddedUnattended, String> {
    let (graph, level) = graph_for(session, arguments)?;
    if level < Level::Track {
        return Err("this session's work grant of that graph is read only".into());
    }
    let owner = session.owner.as_str();
    let name = super::graph(db, owner, graph)
        .await
        .map_err(failure_message)?
        .ok_or(GONE)?
        .name;
    let actor = Actor {
        user: owner,
        session: session.session_id.parse().ok(),
    };
    let item = add(db, actor, graph, arguments).await?;
    let mark = json!({
        "graph": graph,
        "graph_name": name,
        "changes": [{
            "item": item.id, "title": item.title, "action": "mark_unattended", "description": item.description,
        }],
        "reason": "Added to run unattended.",
        ADDED: true,
    });
    let line = text::line(&item, &Default::default());
    Ok(AddedUnattended { item, line, mark })
}

/// Set on a plan proposal the runtime filed for `add_item` with `unattended: true`, never from an agent's arguments:
/// carrying out its mark then needs only `track`.
const ADDED: &str = "added_unattended";

/// A plan proposal's marks.
fn marks(payload: &Value) -> impl Iterator<Item = &Value> {
    payload["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|change| change["action"] == "mark_unattended")
}

/// What the payload of a plan proposal marking `item` contains, to find them by (`@>`).
pub fn marking(item: Uuid) -> Value {
    json!({"changes": [{"item": item, "action": "mark_unattended"}]})
}

/// A delay as agents write one: a whole number of minutes, hours, days or weeks, `30m`, `12h`, `7d` or `2w`.
fn parse_delay(delay: &str) -> std::result::Result<chrono::Duration, String> {
    let refused = || format!("{delay:?} isn't a delay: write one as 30m, 12h, 7d or 2w");
    let delay = delay.trim();
    let unit = delay.chars().last().ok_or_else(refused)?;
    let count: i64 = delay[..delay.len() - unit.len_utf8()]
        .trim()
        .parse()
        .map_err(|_| refused())?;
    let parsed = match unit {
        'm' => chrono::Duration::try_minutes(count),
        'h' => chrono::Duration::try_hours(count),
        'd' => chrono::Duration::try_days(count),
        'w' => chrono::Duration::try_weeks(count),
        _ => None,
    };
    parsed.ok_or_else(refused)
}

/// A date an item waits until: `2026-12-20`, midnight UTC, or an RFC 3339 time.
fn parse_until(until: &str) -> std::result::Result<chrono::DateTime<chrono::Utc>, String> {
    let until = until.trim();
    if let Ok(date) = chrono::NaiveDate::parse_from_str(until, "%Y-%m-%d") {
        return Ok(date.and_time(chrono::NaiveTime::MIN).and_utc());
    }
    chrono::DateTime::parse_from_rfc3339(until)
        .map(|t| t.to_utc())
        .map_err(|_| format!("{until:?} isn't a date: write 2026-12-20, or an RFC 3339 time"))
}

/// Why a plan change was refused, and what to do instead.
fn plan_change(level: Level) -> String {
    if level == Level::Plan {
        "dropping an item, and reopening a dropped one, are plan changes: propose them with propose_work_plan".into()
    } else {
        "dropping an item, and reopening a dropped one, are plan changes, which this session's work grant doesn't \
         cover; say what you'd change, and the user or your parent session decides"
            .into()
    }
}

async fn list(
    db: &PgPool,
    owner: &str,
    graph: Uuid,
    arguments: &Value,
) -> std::result::Result<String, String> {
    let all = super::graph_items(db, owner, graph)
        .await
        .map_err(failure_message)?
        .ok_or(GONE)?;
    let window = sloppod_base::paging::Window::of(arguments, LIST_PAGE, LIST_MAX);
    match arguments["view"].as_str().unwrap_or("graph") {
        "frontier" => {
            let ready = super::frontier(db, owner, graph)
                .await
                .map_err(failure_message)?
                .ok_or(GONE)?;
            Ok(window.page(&text::frontier(&ready, &all), "Nothing is ready to start."))
        }
        "item" => {
            let item = in_graph(db, owner, graph, uuid_arg(arguments, "item")?).await?;
            let history = super::item_history(db, owner, item.id)
                .await
                .map_err(failure_message)?
                .unwrap_or_default();
            Ok(text::item(&item, &all, &history))
        }
        "graph" => {
            let closed = arguments["closed"].as_bool().unwrap_or(false);
            let empty = if closed {
                "The graph has no items."
            } else {
                "No items that aren't done or dropped; `closed: true` lists those too."
            };
            Ok(window.page(&text::graph(&all, closed), empty))
        }
        other => Err(format!("{other:?} isn't a view: graph, frontier or item")),
    }
}

/// How a session marks what it works on, so that several working from one graph don't take the same item: the session
/// link is the claim, since it makes the item active and the frontier leaves active items out.
const TAKING: &str = "When you work on an item, link this session to it before starting (`update_work`, \
    `action: \"link\"`, `kind: \"session\"`). That makes it active, which takes it off the frontier, so other sessions \
    working from the graph leave it alone; an item that's already active is someone else's. If you stop working on it \
    without finishing it, remove your link (`unlink`) so it's free again: a session link's status follows the session, \
    so one set `abandoned` is open again while this session runs.\n";

/// How a session and the user point each other at an item: the web UI shows a link to `/work/<id>`, and a bare id
/// of one of the user's items, as a link with the item's title, and a pasted link to an item becomes one.
const MENTIONING: &str = "To point the user at an item, write a Markdown link to `/work/<id>` with its title, e.g. \
    `[Fix the login](/work/<id>)`: it shows as a link they can click. A link like that in their message is the item \
    they mean.\n";

/// How a session keeps every issue it files in the graph (#611).
const FILING: &str = "When you file issues with `propose_issues`, give each a `work`: the item it belongs to, or the \
    parent of a new item for it.\n";

/// How a session hands back an item the user cleared to run without them (#542) when it turns out to need them.
const HANDING_BACK: &str = "An item marked `unattended` is one the user has cleared to run without them: its \
    description says what done looks like, and they may not be there to answer. If one you work on needs a decision \
    only they can make, don't guess and don't hold it waiting: write the question into its description (`edit_item`, \
    which clears the mark), unlink this session from it, and leave it.\n";

/// How a session that may propose plan changes puts a handed-back item back in autopilot's queue, rather than asking
/// the user to set the mark; a track-only session can't propose it.
const REMARKING: &str = "Once the user has answered such a question, write the answer into the item's description, \
    then propose the mark again (`propose_work_plan`, `mark_unattended`) rather than ask them to set it.\n";

/// How a session autopilot started hands its item back unfinished when its run ends (ADR 32).
const WRAPPING_UP: &str = "Autopilot runs this session while the user is away, until a time they picked. Shortly \
    before then you're told to wrap up. If your work is proposed already and only waits on review, checks or a merge, \
    there's nothing to wrap up: stop. Otherwise commit and push what you have, then hand the item back with \
    `update_work`, `action: \"wrap_up\"`, its `item` and a `note` of what's done, what's left and what the next \
    session should know; a later run starts a session on it from your branch and note. A session that hasn't wrapped \
    up by the end is parked still linked to its item, and a later run wakes it to carry on.\n";

pub use sloppod_db::db::linked_work as linked;

/// Where a wrap-up says the work is: `repo` and `branch` as the session named them, or its first writable repository
/// and its own branch there (`names::own_branches`, when there's exactly one). A granted branch is the repository's
/// it's granted on, which `repo` names when there's more than one; the session's own branch names are the same in
/// every repository where it has a session branch, so those stay with the first.
fn wrapped_on<'a>(
    session: &'a SessionContext,
    named: Option<String>,
    branch: Option<String>,
) -> std::result::Result<(Option<sloppod_contracts::RepoGrant<'a>>, Option<String>), String> {
    let first = session.writable_repo();
    let pushed = match named.as_deref() {
        Some(repo) => Some(
            session
                .writable_repo_for(repo)
                .ok_or_else(|| format!("this session can't push to {repo}"))?,
        ),
        None => first.clone(),
    };
    let (pushed, branch) = match branch {
        None => {
            let own = match &pushed {
                Some(p) => default_branch(session, p)?,
                None => None,
            };
            (pushed.clone(), own)
        }
        Some(branch) => {
            let Some(own) = pushed.as_ref() else {
                return Err("this session can't push to a repository".into());
            };
            let refused = || match own.branch {
                Some(own) => format!(
                    "`branch` is your session branch, {own}, one named after it or a branch granted to you"
                ),
                None => format!("`branch` is a branch granted to you on {}", own.repo),
            };
            if named.is_some() {
                if sloppod_github::names::may_push(session, own.repo, &branch).is_none() {
                    return Err(refused());
                }
                (pushed.clone(), Some(branch))
            } else {
                let granted: Vec<_> = session
                    .writable_repos()
                    .filter(|r| {
                        sloppod_github::names::granted_branch(session, r.repo, &branch).is_some()
                    })
                    .collect();
                let on = match granted.as_slice() {
                    [] if sloppod_github::names::may_push(session, own.repo, &branch).is_some() => {
                        own.clone()
                    }
                    [] => return Err(refused()),
                    [on] => on.clone(),
                    _ => {
                        return Err(format!(
                            "`{branch}` is granted to you on more than one repository: say which with `repo`"
                        ));
                    }
                };
                (Some(on), Some(branch))
            }
        }
    };
    Ok((pushed, branch))
}
/// The branch a wrap-up on `pushed` is on when it names none: its own branch there, if it has exactly one. Where the
/// session names its branches and holds several, or only ones it didn't ask for as new, it has to say which.
fn default_branch(
    session: &SessionContext,
    pushed: &sloppod_contracts::RepoGrant<'_>,
) -> std::result::Result<Option<String>, String> {
    if let [only] = sloppod_github::names::own_branches(session, pushed.repo).as_slice() {
        return Ok(Some((*only).to_owned()));
    }
    let held: Vec<String> = session
        .grants
        .iter()
        .filter(|g| {
            g.capability == sloppod_contracts::capability::BRANCH
                && g.param("repo")
                    .is_some_and(|r| sloppod_contracts::same_repo(r, pushed.repo))
        })
        .filter_map(|g| g.param("branch"))
        .map(|b| format!("`{b}`"))
        .collect();
    if held.is_empty() {
        return Ok(None);
    }
    Err(format!(
        "say which branch the work is on with `branch`: {}",
        held.join(", ")
    ))
}

/// What a session is told about its work: the graphs it's granted, the items it's linked to, and that the plan is
/// one call away. `None` when it has neither.
pub async fn prompt(db: &PgPool, session: &SessionContext) -> Option<String> {
    let autopilot = match session.session_id.parse::<Uuid>() {
        Ok(id) => sqlx::query_scalar::<_, bool>(
            "select autopilot_run is not null from sessions where id = $1",
        )
        .bind(id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or(false),
        Err(_) => false,
    };
    prompt_for(session, linked(db, session).await, autopilot)
}

/// [`prompt`], given the items the session is linked to and whether it's held to an autopilot run.
pub fn prompt_for(
    session: &SessionContext,
    linked: Vec<(Uuid, String, String, bool, String)>,
    autopilot: bool,
) -> Option<String> {
    let grants: Vec<String> = session
        .grants
        .iter()
        .filter(|g| g.capability == capability::WORK)
        .map(|g| {
            format!(
                "`{}` ({}, at the `{}` level)",
                g.param("name").unwrap_or("?"),
                g.param("graph").unwrap_or("?"),
                g.param("level").unwrap_or("?")
            )
        })
        .collect();
    if linked.is_empty() && grants.is_empty() {
        return None;
    }
    let mut text = String::from("\n# Work items\n");
    if !grants.is_empty() {
        text.push_str(&format!(
            "The plan lives in sloppod's work graph, not in your context: this session can use {}. `list_work` \
             reads it; after a compaction, read the frontier (`view: \"frontier\"`) for what's ready next rather \
             than going by memory.\n",
            grants.join(", ")
        ));
        text.push_str(MENTIONING);
        if granted(session)
            .iter()
            .any(|(_, level)| *level >= Level::Track)
        {
            text.push_str(TAKING);
            text.push_str(FILING);
            text.push_str(HANDING_BACK);
            if granted(session)
                .iter()
                .any(|(_, level)| *level >= Level::Plan)
            {
                text.push_str(REMARKING);
            }
            if autopilot {
                text.push_str(WRAPPING_UP);
            }
        }
    }
    if !linked.is_empty() {
        text.push_str("This session is linked to these items:\n");
        for (id, title, state, unattended, graph) in linked {
            let mark = if unattended { ", unattended" } else { "" };
            text.push_str(&format!("- {title} ({state}{mark}, in `{graph}`, {id})\n"));
        }
        if !grants.is_empty() {
            text.push_str(
                "`list_work` with `view: \"item\"` gives an item's description, links and history.\n",
            );
        }
    }
    Some(text)
}

/// A session's `plan` changes to its work graph (ADR 30): ranking, reparenting, dropping and reopening items. The
/// owner approves them, or a standing approval for the session does.
pub struct WorkPlan {
    db: PgPool,
}

impl WorkPlan {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

pub const PLAN_KIND: &str = "sloppod.work.plan";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Change {
    Move,
    Drop,
    Reopen,
    /// Marks it ready to run unattended (#542), which only the owner decides.
    MarkUnattended,
}

#[async_trait]
impl ProposalKind for WorkPlan {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("work")
    }

    fn kind(&self) -> String {
        PLAN_KIND.into()
    }

    fn target(&self, payload: &Value) -> Option<String> {
        payload["graph"].as_str().map(str::to_owned)
    }

    /// Marking an item to run unattended approves running it without the owner, so only they decide it.
    fn standing_approves(&self, payload: &Value) -> bool {
        marks(payload).next().is_none()
    }

    fn summary(&self, payload: &Value) -> String {
        let changes = payload["changes"].as_array().map_or(0, Vec::len);
        format!(
            "{changes} change{} to the work graph {}",
            if changes == 1 { "" } else { "s" },
            payload["graph_name"].as_str().unwrap_or_default()
        )
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: PROPOSE_PLAN.into(),
            description: "Propose plan changes to the work graph: move an item (`move`: under another item with \
                          `parent_id`, null for the top level, and after a sibling with `after`, null for first), \
                          drop one (`drop`), reopen a dropped one (`reopen`), or mark one ready to run unattended \
                          (`mark_unattended`: its description says what done looks like, and nothing in it waits on \
                          the user). The user approves them, or a standing approval for this session does, except a \
                          mark, which the user always decides; you're told when it's decided."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "graph": {"type": "string", "description": "The graph's id; defaults to the only one granted"},
                    "changes": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "item": {"type": "string"},
                                "action": {"type": "string", "enum": ["move", "drop", "reopen", "mark_unattended"]},
                                "parent_id": {"type": ["string", "null"]},
                                "after": {"type": ["string", "null"]},
                            },
                            "required": ["item", "action"],
                        },
                    },
                    "reason": {"type": "string", "description": "Why, shown to the user"},
                },
                "required": ["changes", "reason"],
            }),
        }
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let (graph, level) = graph_for(session, &arguments).map_err(Error::new)?;
        if level < Level::Plan {
            return Err(Error::new(plan_change(level)));
        }
        let name = super::graph(&self.db, &session.owner, graph)
            .await
            .map_err(|e| Error::new(e.to_string()))?
            .ok_or_else(|| Error::new(GONE))?
            .name;
        let asked = arguments["changes"].as_array().cloned().unwrap_or_default();
        if asked.is_empty() {
            return Err(Error::new("give at least one change"));
        }
        let mut changes = Vec::new();
        for change in asked {
            let item = uuid_arg(&change, "item").map_err(Error::new)?;
            let item = in_graph(&self.db, &session.owner, graph, item)
                .await
                .map_err(Error::new)?;
            let action: Change =
                serde_json::from_value(change["action"].clone()).map_err(|_| {
                    Error::new("a change's `action` is move, drop, reopen or mark_unattended")
                })?;
            let mut prepared =
                json!({"item": item.id, "title": item.title, "action": change["action"]});
            // A mark approves the description as it is now, which the user reads in the proposal.
            if action == Change::MarkUnattended {
                prepared["description"] = json!(item.description);
            }
            if action == Change::Move {
                for key in ["parent_id", "after"] {
                    if let Some(value) = change.get(key) {
                        if let Some(id) = value.as_str() {
                            let id: Uuid = id
                                .parse()
                                .map_err(|_| Error::new(format!("`{key}` is an item's id")))?;
                            in_graph(&self.db, &session.owner, graph, id)
                                .await
                                .map_err(Error::new)?;
                        }
                        prepared[key] = value.clone();
                    }
                }
            }
            changes.push(prepared);
        }
        Ok(json!({
            "graph": graph,
            "graph_name": name,
            "changes": changes,
            "reason": arguments["reason"].as_str().unwrap_or_default(),
        }))
    }

    /// The items the changes touch, as they are now, so a reviewer sees what each change moves from.
    async fn detail(&self, session: &SessionContext, payload: &Value) -> Result<Value> {
        let mut current = Vec::new();
        for change in payload["changes"].as_array().into_iter().flatten() {
            let Some(id) = change["item"].as_str().and_then(|i| i.parse().ok()) else {
                continue;
            };
            if let Ok(Some(item)) = super::item(&self.db, &session.owner, id).await {
                current.push(json!({
                    "id": item.id, "title": item.title, "state": item.state, "parent_id": item.parent_id,
                    "rank": item.rank,
                }));
            }
        }
        Ok(json!({"current": current}))
    }

    /// A mark approves the description it was proposed for (`mark_as_described`), so one whose item's description
    /// changed since would only fail once approved.
    async fn stale(&self, session: &SessionContext, payload: &Value) -> Result<Option<String>> {
        for change in marks(payload) {
            let Some(id) = change["item"].as_str().and_then(|i| i.parse().ok()) else {
                continue;
            };
            let item = super::item(&self.db, &session.owner, id)
                .await
                .map_err(|e| Error::new(e.to_string()))?;
            if let Some(item) = item
                && Some(item.description.as_str()) != change["description"].as_str()
            {
                return Ok(Some(format!(
                    "the description of \"{}\" changed since its mark was proposed, and a mark approves the \
                     description it was proposed for",
                    item.title
                )));
            }
        }
        Ok(None)
    }

    async fn execute(
        &self,
        session: &SessionContext,
        _proposal: Uuid,
        payload: &Value,
    ) -> Result<Value> {
        let graph: Uuid = payload["graph"]
            .as_str()
            .and_then(|g| g.parse().ok())
            .ok_or_else(|| Error::new("the proposal names no graph"))?;
        // The grant may have been revoked or narrowed while the proposal waited: it acts only with `plan` now, or
        // `track` for the mark on an item `add_item` added.
        let marks_added = payload[ADDED] == json!(true)
            && payload["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|change| change["action"] == "mark_unattended");
        let needs = if marks_added {
            Level::Track
        } else {
            Level::Plan
        };
        match graph_for(session, &json!({"graph": graph})) {
            Ok((_, level)) if level >= needs => {}
            _ => {
                return Err(Error::new(format!(
                    "this session no longer holds a {}-level work grant of that graph, so nothing was changed",
                    needs.as_str()
                )));
            }
        }
        let actor = Actor {
            user: &session.owner,
            session: session.session_id.parse().ok(),
        };
        let mut done = Vec::new();
        for change in payload["changes"].as_array().into_iter().flatten() {
            let title = change["title"].as_str().unwrap_or_default();
            let applied = async {
                let item: Uuid = uuid_arg(change, "item")?;
                in_graph(&self.db, &session.owner, graph, item).await?;
                let action: Change =
                    serde_json::from_value(change["action"].clone()).map_err(|e| e.to_string())?;
                let result = match action {
                    Change::Move => {
                        let to: ItemMove =
                            serde_json::from_value(change.clone()).map_err(|e| e.to_string())?;
                        super::move_item(&self.db, actor, item, &to).await
                    }
                    Change::Drop => super::move_state(&self.db, actor, item, State::Dropped).await,
                    Change::Reopen => super::move_state(&self.db, actor, item, State::Open).await,
                    Change::MarkUnattended => {
                        let described = change["description"]
                            .as_str()
                            .ok_or("the mark names no description to approve")?;
                        super::mark_as_described(&self.db, actor, item, described).await
                    }
                };
                result.map(|_| ()).map_err(work_error)
            }
            .await;
            if let Err(e) = applied {
                let before = if done.is_empty() {
                    String::new()
                } else {
                    format!(" ({} applied before it)", done.join(", "))
                };
                return Err(Error::new(format!(
                    "changing \"{title}\" failed: {e}{before}"
                )));
            }
            done.push(format!("\"{title}\""));
        }
        Ok(json!({"message": format!("Applied {} change(s) to the work graph.", done.len())}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(grants: Vec<Grant>) -> SessionContext {
        SessionContext {
            session_id: Uuid::now_v7().to_string(),
            owner: "dev".into(),
            grants,
            role: Default::default(),
        }
    }

    #[test]
    fn a_wrap_up_names_the_repository_its_branch_is_in() {
        let repo = |repo: &str| {
            Grant::new(
                "repo",
                json!({"repo": repo, "access": "rw", "branch": "sloppod/0123abcd"}),
            )
        };
        let branch = |repo: &str, branch: &str| {
            Grant::new(
                "branch",
                json!({"repo": repo, "branch": branch, "force": false}),
            )
        };
        let s = session(vec![
            repo("o/a"),
            repo("o/b"),
            branch("o/b", "fix/x"),
            branch("o/a", "renovate/x"),
            branch("o/b", "renovate/x"),
        ]);
        let on = |named: Option<&str>, wrapped: Option<&str>| {
            wrapped_on(&s, named.map(Into::into), wrapped.map(Into::into))
                .map(|(pushed, branch)| (pushed.map(|p| p.repo.to_owned()), branch))
        };
        let at = |repo: &str, branch: &str| Ok((Some(repo.to_owned()), Some(branch.to_owned())));
        // The session's own branches stay with the first repository unless another is named.
        assert_eq!(on(None, None), at("o/a", "sloppod/0123abcd"));
        assert_eq!(
            on(None, Some("sloppod/0123abcd-2")),
            at("o/a", "sloppod/0123abcd-2")
        );
        assert_eq!(on(Some("o/b"), None), at("o/b", "sloppod/0123abcd"));
        // A branch granted on one repository is that one's.
        assert_eq!(on(None, Some("fix/x")), at("o/b", "fix/x"));
        assert!(on(Some("o/a"), Some("fix/x")).is_err());
        // Granted on more than one, the session says which.
        assert!(on(None, Some("renovate/x")).unwrap_err().contains("`repo`"));
        assert_eq!(on(Some("o/b"), Some("renovate/x")), at("o/b", "renovate/x"));
        assert!(on(Some("o/c"), Some("renovate/x")).is_err());
        assert!(on(None, Some("main")).is_err());
    }

    #[test]
    fn where_branches_are_named_a_wrap_up_says_which_unless_there_is_one() {
        let repo = Grant::new(
            "repo",
            json!({"repo": "o/r", "access": "rw", "branches": "named"}),
        );
        let new = |branch: &str| {
            Grant::new(
                "branch",
                json!({"repo": "o/r", "branch": branch, "force": false, "exists": false}),
            )
        };
        let wrapped = |grants: Vec<Grant>| {
            let s = session(grants);
            wrapped_on(&s, None, None).map(|(_, branch)| branch)
        };
        assert_eq!(wrapped(vec![repo.clone()]), Ok(None));
        assert_eq!(
            wrapped(vec![repo.clone(), new("feat/x")]),
            Ok(Some("feat/x".to_owned()))
        );
        let several = wrapped(vec![repo, new("feat/x"), new("feat/y")]).unwrap_err();
        assert!(several.contains("`feat/x`, `feat/y`"), "{several}");
    }

    async fn granted_at(db: &PgPool, graph: Uuid, level: &str) -> SessionContext {
        let grant = grant(db, "dev", &json!({"graph": graph, "level": level}))
            .await
            .unwrap();
        session(vec![grant])
    }

    /// What `update_work` answered, with the first id in it (the item's, or the link's) as `id`.
    async fn update(
        db: &PgPool,
        session: &SessionContext,
        arguments: Value,
    ) -> std::result::Result<Value, String> {
        call(db, session, UPDATE, &arguments).await.map(|text| {
            let id = text
                .split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
                .find(|word| word.parse::<Uuid>().is_ok());
            json!({"id": id, "text": text})
        })
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn each_level_does_what_it_covers_and_no_more(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "g")
            .await
            .unwrap()
            .id;
        // Only the owner's graphs can be granted.
        let elsewhere = super::super::create_graph(&db, "eve", "g")
            .await
            .unwrap()
            .id;
        assert!(
            grant(&db, "dev", &json!({"graph": elsewhere}))
                .await
                .is_err()
        );
        assert_eq!(
            grant(&db, "dev", &json!({"graph": graph}))
                .await
                .unwrap()
                .param("level"),
            Some("track"),
            "track by default"
        );

        let reader = granted_at(&db, graph, "read").await;
        let tracker = granted_at(&db, graph, "track").await;
        let planner = granted_at(&db, graph, "plan").await;
        let names = |s: &SessionContext| {
            tools(s)
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&reader), [LIST]);
        assert_eq!(names(&tracker), [LIST, UPDATE]);
        assert!(names(&session(vec![])).is_empty());
        assert!(shown(&planner, PROPOSE_PLAN) && !shown(&tracker, PROPOSE_PLAN));

        let add = json!({"action": "add_item", "title": "fix"});
        assert!(
            update(&db, &reader, add.clone())
                .await
                .unwrap_err()
                .contains("read only")
        );
        let fix = update(&db, &tracker, add).await.unwrap();
        let fix_id = fix["id"].as_str().unwrap().to_owned();
        let listed = call(&db, &reader, LIST, &json!({"view": "frontier"}))
            .await
            .unwrap();
        assert!(listed.contains("] fix\n"), "{listed}");

        // Tracking: a link to this session makes it active; done by hand isn't allowed while a completing link
        // decides, but is once it's related only.
        let linked = update(
            &db,
            &tracker,
            json!({"action": "link", "item": fix_id, "kind": "pull_request", "target": "o/r#1", "role": "completes"}),
        )
        .await
        .unwrap();
        assert_eq!(
            super::super::item(&db, "dev", fix_id.parse().unwrap())
                .await
                .unwrap()
                .unwrap()
                .state,
            "active"
        );
        let finished = update(
            &db,
            &tracker,
            json!({"action": "link_status", "link": linked["id"], "status": "finished"}),
        )
        .await
        .unwrap();
        assert!(
            finished["text"]
                .as_str()
                .unwrap()
                .ends_with("pull_request o/r#1 (finished)"),
            "{finished}"
        );
        assert_eq!(
            super::super::item(&db, "dev", fix_id.parse().unwrap())
                .await
                .unwrap()
                .unwrap()
                .state,
            "done"
        );

        // Dropping and reopening are plan changes, at any level, through a proposal.
        for level in [&tracker, &planner] {
            let dropped = update(
                &db,
                level,
                json!({"action": "set_state", "item": fix_id, "state": "dropped"}),
            )
            .await;
            assert!(dropped.unwrap_err().contains("plan change"));
        }
        let plan = WorkPlan::new(db.clone());
        let changes =
            json!({"changes": [{"item": fix_id, "action": "drop"}], "reason": "superseded"});
        assert!(plan.prepare(&tracker, changes.clone()).await.is_err());
        let payload = plan.prepare(&planner, changes).await.unwrap();
        assert_eq!(
            plan.target(&payload).as_deref(),
            Some(graph.to_string().as_str())
        );
        assert_eq!(payload["changes"][0]["title"], "fix");
        assert_eq!(plan.summary(&payload), "1 change to the work graph g");

        // A grant of one graph reaches nothing in another.
        let theirs = super::super::create_graph(&db, "dev", "other")
            .await
            .unwrap()
            .id;
        let other = super::super::create_item(
            &db,
            Actor {
                user: "dev",
                session: None,
            },
            theirs,
            &NewItem {
                title: "x".into(),
                description: String::new(),
                parent_id: None,
                after: None,
            },
        )
        .await
        .unwrap();
        let reach = update(
            &db,
            &tracker,
            json!({"action": "edit_item", "item": other.id, "title": "y"}),
        )
        .await;
        assert!(reach.unwrap_err().contains("no such item"));
        let named = update(
            &db,
            &tracker,
            json!({"graph": theirs, "action": "add_item", "title": "y"}),
        )
        .await;
        assert!(named.unwrap_err().contains("no work grant"));
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn an_approved_plan_moves_drops_and_reopens(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "g")
            .await
            .unwrap()
            .id;
        let planner = granted_at(&db, graph, "plan").await;
        let add =
            |title: &str| update(&db, &planner, json!({"action": "add_item", "title": title}));
        let first = add("first").await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let second = add("second").await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let plan = WorkPlan::new(db.clone());
        let payload = plan
            .prepare(
                &planner,
                json!({
                    "changes": [
                        {"item": second, "action": "move", "after": null},
                        {"item": first, "action": "drop"},
                    ],
                    "reason": "reorder",
                }),
            )
            .await
            .unwrap();
        let detail = plan.detail(&planner, &payload).await.unwrap();
        assert_eq!(detail["current"].as_array().unwrap().len(), 2);
        plan.execute(&planner, Uuid::now_v7(), &payload)
            .await
            .unwrap();
        let ready = call(&db, &planner, LIST, &json!({"view": "frontier"}))
            .await
            .unwrap();
        assert_eq!(ready, format!("{second} [open] second\n"));
        // Its changes are recorded as the session's.
        let history = super::super::item_history(&db, "dev", first.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let dropped = history.last().unwrap();
        assert_eq!(
            dropped.session_id.map(|s| s.to_string()),
            Some(planner.session_id.clone())
        );

        let reopen = plan
            .prepare(
                &planner,
                json!({"changes": [{"item": first, "action": "reopen"}], "reason": "back"}),
            )
            .await
            .unwrap();
        plan.execute(&planner, Uuid::now_v7(), &reopen)
            .await
            .unwrap();
        assert_eq!(
            super::super::item(&db, "dev", first.parse().unwrap())
                .await
                .unwrap()
                .unwrap()
                .state,
            "open"
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_plan_carries_out_only_while_the_grant_still_covers_it(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "g")
            .await
            .unwrap()
            .id;
        let planner = granted_at(&db, graph, "plan").await;
        let item = update(&db, &planner, json!({"action": "add_item", "title": "x"}))
            .await
            .unwrap();
        let plan = WorkPlan::new(db.clone());
        let payload = plan
            .prepare(
                &planner,
                json!({"changes": [{"item": item["id"], "action": "drop"}], "reason": "r"}),
            )
            .await
            .unwrap();
        // Revoked, then narrowed to track, while it waited.
        let revoked = SessionContext {
            grants: vec![],
            ..planner.clone()
        };
        let narrowed = granted_at(&db, graph, "track").await;
        let narrowed = SessionContext {
            session_id: planner.session_id.clone(),
            ..narrowed
        };
        for session in [&revoked, &narrowed] {
            assert!(
                plan.execute(session, Uuid::now_v7(), &payload)
                    .await
                    .is_err()
            );
        }
        let id = item["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            super::super::item(&db, "dev", id)
                .await
                .unwrap()
                .unwrap()
                .state,
            "open"
        );
        plan.execute(&planner, Uuid::now_v7(), &payload)
            .await
            .unwrap();
        assert_eq!(
            super::super::item(&db, "dev", id)
                .await
                .unwrap()
                .unwrap()
                .state,
            "dropped"
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn tracking_never_reopens_a_drop_that_landed_first(db: PgPool) {
        // The agent's read saw it open; the owner's drop lands before its change takes the graph's lock.
        let graph = super::super::create_graph(&db, "dev", "g")
            .await
            .unwrap()
            .id;
        let tracker = granted_at(&db, graph, "track").await;
        let item = update(&db, &tracker, json!({"action": "add_item", "title": "x"}))
            .await
            .unwrap();
        let id = item["id"].as_str().unwrap().parse().unwrap();
        let owner = Actor {
            user: "dev",
            session: None,
        };
        super::super::move_state(&db, owner, id, State::Dropped)
            .await
            .unwrap();
        let agent = Actor {
            user: "dev",
            session: tracker.session_id.parse().ok(),
        };
        assert!(matches!(
            super::super::track_state(&db, agent, id, State::Active).await,
            Err(WorkError::Conflict(_))
        ));
        assert!(matches!(
            super::super::track_state(&db, agent, id, State::Dropped).await,
            Err(WorkError::Conflict(_))
        ));
        assert_eq!(
            super::super::item(&db, "dev", id)
                .await
                .unwrap()
                .unwrap()
                .state,
            "dropped"
        );
    }
    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn only_the_user_approves_marking_an_item_unattended(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "g")
            .await
            .unwrap()
            .id;
        let planner = granted_at(&db, graph, "plan").await;
        let item = update(&db, &planner, json!({"action": "add_item", "title": "x"}))
            .await
            .unwrap();
        let plan = WorkPlan::new(db.clone());
        let propose = |action: &str| {
            plan.prepare(
                &planner,
                json!({"changes": [{"item": item["id"], "action": action}], "reason": "r"}),
            )
        };
        let mark = propose("mark_unattended").await.unwrap();
        assert!(!plan.standing_approves(&mark));
        assert!(plan.standing_approves(&propose("drop").await.unwrap()));
        plan.execute(&planner, Uuid::now_v7(), &mark).await.unwrap();
        let id = item["id"].as_str().unwrap().parse().unwrap();
        assert!(
            super::super::item(&db, "dev", id)
                .await
                .unwrap()
                .unwrap()
                .unattended
        );
        // Handing it back: a new description clears the mark.
        let asked = update(
            &db,
            &planner,
            json!({"action": "edit_item", "item": id.to_string(), "description": "which API?"}),
        )
        .await
        .unwrap();
        assert!(
            !asked["text"].as_str().unwrap().contains("unattended"),
            "{asked}"
        );
        // A mark approves the description it was proposed for: one changed since is refused, and stays unmarked.
        assert_eq!(mark["changes"][0]["description"], "");
        let stale = plan.execute(&planner, Uuid::now_v7(), &mark).await;
        assert!(
            stale
                .unwrap_err()
                .to_string()
                .contains("description has changed")
        );
        assert!(
            !super::super::item(&db, "dev", id)
                .await
                .unwrap()
                .unwrap()
                .unattended
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn adding_an_item_unattended_proposes_its_mark_even_at_track(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "g")
            .await
            .unwrap()
            .id;
        let tracker = granted_at(&db, graph, "track").await;
        let arguments = json!({
            "action": "add_item", "title": "follow-up", "description": "done when X", "unattended": true,
        });
        assert!(adds_unattended(&arguments));
        // `call` leaves it to the runtime, which files the proposal.
        assert!(call(&db, &tracker, UPDATE, &arguments).await.is_err());
        let reader = granted_at(&db, graph, "read").await;
        assert!(add_unattended(&db, &reader, &arguments).await.is_err());

        let added = add_unattended(&db, &tracker, &arguments).await.unwrap();
        let id = added.item.id;
        let stored = || async { super::super::item(&db, "dev", id).await.unwrap().unwrap() };
        assert!(!stored().await.unattended, "added unmarked");
        let plan = WorkPlan::new(db.clone());
        assert_eq!(plan.target(&added.mark), Some(graph.to_string()));
        assert_eq!(added.mark["changes"][0]["item"], json!(id));
        assert_eq!(added.mark["changes"][0]["description"], "done when X");
        assert!(!plan.standing_approves(&added.mark));

        // Marking an item that already exists stays a plan change: a tracker can't propose it.
        assert!(
            plan.prepare(
                &tracker,
                json!({"changes": [{"item": id, "action": "mark_unattended"}], "reason": "r"}),
            )
            .await
            .is_err()
        );
        // Nor does a plan proposal pass for one filed for `add_item` by saying so.
        let planner = granted_at(&db, graph, "plan").await;
        let mut prepared = plan
            .prepare(
                &planner,
                json!({"changes": [{"item": id, "action": "mark_unattended"}], "added_unattended": true, "reason": "r"}),
            )
            .await
            .unwrap();
        assert!(prepared.get(ADDED).is_none());
        prepared["changes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"item": id, "action": "drop", "title": "follow-up"}));
        prepared[ADDED] = json!(true);
        assert!(
            plan.execute(&tracker, Uuid::now_v7(), &prepared)
                .await
                .is_err()
        );

        // Approved, the mark is carried out with the tracker's grant.
        plan.execute(&tracker, Uuid::now_v7(), &added.mark)
            .await
            .unwrap();
        assert!(stored().await.unattended);

        // A description changed before approval makes the mark fail, as any mark's does.
        let second = add_unattended(&db, &tracker, &arguments).await.unwrap();
        update(
            &db,
            &tracker,
            json!({"action": "edit_item", "item": second.item.id.to_string(), "description": "which API?"}),
        )
        .await
        .unwrap();
        let stale = plan.execute(&tracker, Uuid::now_v7(), &second.mark).await;
        assert!(
            stale
                .unwrap_err()
                .to_string()
                .contains("description has changed")
        );
        assert!(
            !super::super::item(&db, "dev", second.item.id)
                .await
                .unwrap()
                .unwrap()
                .unattended
        );
    }

    #[test]
    fn a_sub_session_tracks_at_most() {
        let mut plan = Grant::new(capability::WORK, json!({"graph": "g", "level": "plan"}));
        inherited(&mut plan);
        assert_eq!(plan.param("level"), Some("track"));
        let mut read = Grant::new(capability::WORK, json!({"graph": "g", "level": "read"}));
        inherited(&mut read);
        assert_eq!(read.param("level"), Some("read"));
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_session_sets_time_blockers(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "g")
            .await
            .unwrap()
            .id;
        let tracker = granted_at(&db, graph, "track").await;
        let add = |title: &str| json!({"action": "add_item", "title": title});
        let deploy = update(&db, &tracker, add("deploy")).await.unwrap()["id"].clone();
        let report = update(&db, &tracker, add("report")).await.unwrap()["id"].clone();

        let blocked = update(
            &db,
            &tracker,
            json!({"action": "block", "item": deploy, "blocks": report, "delay": "7d"}),
        )
        .await
        .unwrap();
        let text = blocked["text"].as_str().unwrap();
        assert!(
            text.contains(&format!("blocked by: {} (+7d)", deploy.as_str().unwrap())),
            "{text}"
        );
        for wrong in ["7", "7y", "d", "7é", "99999999999999w"] {
            let refused = update(
                &db,
                &tracker,
                json!({"action": "block", "item": deploy, "blocks": report, "delay": wrong}),
            )
            .await
            .unwrap_err();
            assert!(refused.contains("isn't a delay"), "{wrong}: {refused}");
        }

        let date = (chrono::Utc::now() + chrono::Duration::days(30))
            .format("%Y-%m-%d")
            .to_string();
        let dated = update(
            &db,
            &tracker,
            json!({"action": "block", "item": deploy, "until": date}),
        )
        .await
        .unwrap();
        let text = dated["text"].as_str().unwrap();
        assert!(text.ends_with(&format!("blocked by: {date}")), "{text}");
        let listed = call(&db, &tracker, LIST, &json!({"view": "frontier"}))
            .await
            .unwrap();
        assert_eq!(listed.trim(), "Nothing is ready to start.");
        let cleared = update(&db, &tracker, json!({"action": "unblock", "item": deploy}))
            .await
            .unwrap();
        assert!(!cleared["text"].as_str().unwrap().contains("blocked by"));
        assert!(
            update(&db, &tracker, json!({"action": "block", "item": deploy}))
                .await
                .unwrap_err()
                .contains("`until`")
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_session_is_told_its_graph_and_the_items_it_works_on(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "sloppod")
            .await
            .unwrap()
            .id;
        let tracker = granted_at(&db, graph, "track").await;
        let item = update(
            &db,
            &tracker,
            json!({"action": "add_item", "title": "stage 2"}),
        )
        .await
        .unwrap();
        assert!(prompt(&db, &session(vec![])).await.is_none());
        let told = prompt(&db, &tracker).await.unwrap();
        assert!(
            told.contains("`sloppod`") && told.contains("view: \"frontier\""),
            "{told}"
        );
        assert!(!told.contains("stage 2"));
        // How to claim what it works on, from the level that can link an item.
        assert!(told.contains("link this session to it"), "{told}");
        assert!(told.contains("marked `unattended`"), "{told}");
        assert!(told.contains("(/work/<id>)"), "{told}");
        let reader = prompt(&db, &granted_at(&db, graph, "read").await)
            .await
            .unwrap();
        assert!(!reader.contains("link this session to it"), "{reader}");
        // Linked (here directly, since the session isn't a real one), it's told the item.
        sqlx::query(
            "insert into work_links (id, item_id, kind, target, role) values ($1, $2, 'session', $3, 'related')",
        )
        .bind(Uuid::now_v7())
        .bind(item["id"].as_str().unwrap().parse::<Uuid>().unwrap())
        .bind(&tracker.session_id)
        .execute(&db)
        .await
        .unwrap();
        let told = prompt(&db, &tracker).await.unwrap();
        assert!(told.contains("- stage 2 (open, in `sloppod`"), "{told}");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn an_item_s_first_part_is_a_split_said_so(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "sloppod")
            .await
            .unwrap()
            .id;
        let tracker = granted_at(&db, graph, "track").await;
        let add = |title: &str, extra: Value| {
            let mut arguments = json!({"action": "add_item", "title": title});
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            update(&db, &tracker, arguments)
        };
        let map = add("map the second tier", json!({})).await.unwrap()["id"].clone();

        // A follow-up filed as its first part would finish it without its own work: refused, saying what to do.
        let refused = add("place authz.rs", json!({"parent_id": map}))
            .await
            .unwrap_err();
        assert!(
            refused.contains("split: true") && refused.contains("`block`"),
            "{refused}"
        );
        assert!(
            add("place authz.rs", json!({"parent_id": map, "split": false}))
                .await
                .is_err()
        );

        // Said to be a split, it's added, and the parts after it need nothing.
        add("stage 1", json!({"parent_id": map, "split": true}))
            .await
            .unwrap();
        add("stage 2", json!({"parent_id": map})).await.unwrap();
        let parts: i64 = sqlx::query_scalar("select count(*) from work_items where parent_id = $1")
            .bind(map.as_str().unwrap().parse::<Uuid>().unwrap())
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(parts, 2);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_grant_of_a_deleted_graph_says_so(db: PgPool) {
        let graph = super::super::create_graph(&db, "dev", "g")
            .await
            .unwrap()
            .id;
        let tracker = granted_at(&db, graph, "track").await;
        let item = update(&db, &tracker, json!({"action": "add_item", "title": "fix"}))
            .await
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        super::super::delete_graph(&db, "dev", graph).await.unwrap();

        for view in ["graph", "frontier", "item"] {
            let answer = call(&db, &tracker, LIST, &json!({"view": view, "item": item})).await;
            assert_eq!(answer.unwrap_err(), GONE, "{view}");
        }
        for arguments in [
            json!({"action": "add_item", "title": "more"}),
            json!({"action": "set_state", "item": item, "state": "done"}),
        ] {
            assert_eq!(update(&db, &tracker, arguments).await.unwrap_err(), GONE);
        }
    }
}
