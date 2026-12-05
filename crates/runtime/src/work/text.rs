//! How the work tools put a graph to an agent (#552): compact text, a line per item, rather than JSON, since every call
//! that follows pays for what one returned.

use std::collections::HashMap;

use serde_json::Value;
use uuid::Uuid;

use super::rules::State;
use super::{Event, Item, Link, WrapUp};

fn settled(item: &Item) -> bool {
    State::parse(&item.state).is_some_and(State::settled)
}

/// A link as a list shows it: what it points to, with its role and status only where they aren't the usual
/// `completes` and `open`.
pub fn link(link: &Link) -> String {
    let notes: Vec<&str> = [
        (link.role != "completes").then_some(link.role.as_str()),
        (link.status != "open").then_some(link.status.as_str()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join(", "))
    };
    format!("{} {}{notes}", link.kind, link.target)
}

/// The item's id, state and title: how every line about it starts.
fn head(item: &Item) -> String {
    let unattended = if item.unattended { ", unattended" } else { "" };
    let wrapped = if item.wrapped_up.is_some() {
        ", wrapped up"
    } else {
        ""
    };
    format!(
        "{} [{}{unattended}{wrapped}] {}",
        item.id, item.state, item.title
    )
}

/// Where a wrapped-up item's work is, and which session left it.
pub fn wrapped_on(wrap_up: &WrapUp) -> String {
    match (&wrap_up.repo, &wrap_up.branch) {
        (Some(repo), Some(branch)) => format!(
            "pushed to `{branch}` in {repo} by session {}",
            wrap_up.session_id
        ),
        _ => format!("by session {}, with no branch", wrap_up.session_id),
    }
}

/// One line for an item in a list: its head, its links but the related ones that are over, and what still blocks it
/// (a done or dropped blocker no longer does).
pub fn line(item: &Item, by_id: &HashMap<Uuid, &Item>) -> String {
    let mut line = head(item);
    let links: Vec<String> = item
        .links
        .iter()
        .filter(|l| l.role == "completes" || l.status == "open")
        .map(link)
        .collect();
    if !links.is_empty() {
        line.push_str(&format!("; links: {}", links.join(", ")));
    }
    if let Some(wrap_up) = item.wrap_up() {
        line.push_str(&format!("; wrapped up, {}", wrapped_on(wrap_up)));
    }
    let blockers: Vec<String> = item
        .blocked_by
        .iter()
        .filter(|b| by_id.get(b).is_none_or(|b| !settled(b)))
        .map(Uuid::to_string)
        .collect();
    if !blockers.is_empty() {
        line.push_str(&format!("; blocked by: {}", blockers.join(", ")));
    }
    line
}

/// The `graph` view: items as a tree, each part indented under the item it's part of, in rank order. Done and dropped
/// items are left out unless `closed`, but for one with a part that's still shown.
pub fn graph(items: &[Item], closed: bool) -> Vec<String> {
    let by_id: HashMap<Uuid, &Item> = items.iter().map(|i| (i.id, i)).collect();
    let mut parts: HashMap<Option<Uuid>, Vec<&Item>> = HashMap::new();
    for item in items {
        let parent = item.parent_id.filter(|p| by_id.contains_key(p));
        parts.entry(parent).or_default().push(item);
    }
    fn shown(item: &Item, parts: &HashMap<Option<Uuid>, Vec<&Item>>, closed: bool) -> bool {
        closed
            || !settled(item)
            || parts
                .get(&Some(item.id))
                .is_some_and(|ps| ps.iter().any(|p| shown(p, parts, closed)))
    }
    fn walk(
        parent: Option<Uuid>,
        depth: usize,
        parts: &HashMap<Option<Uuid>, Vec<&Item>>,
        by_id: &HashMap<Uuid, &Item>,
        closed: bool,
        out: &mut Vec<String>,
    ) {
        for item in parts.get(&parent).into_iter().flatten() {
            if shown(item, parts, closed) {
                out.push(format!("{}{}", "  ".repeat(depth), line(item, by_id)));
                walk(Some(item.id), depth + 1, parts, by_id, closed, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(None, 0, &parts, &by_id, closed, &mut out);
    out
}

/// The `frontier` view: what's ready, in order, each with the item it's part of, which the flat list doesn't show.
pub fn frontier(ready: &[Item], all: &[Item]) -> Vec<String> {
    let by_id: HashMap<Uuid, &Item> = all.iter().map(|i| (i.id, i)).collect();
    ready
        .iter()
        .map(|item| {
            let mut line = line(item, &by_id);
            if let Some(parent) = item.parent_id.and_then(|p| by_id.get(&p)) {
                line.push_str(&format!("; part of: {}", parent.title));
            }
            line
        })
        .collect()
}

/// The `item` view: everything about one item, its links with their ids (which `unlink` and `link_status` take), its
/// parts and its history. A description in the history that's the current one is said to be, not repeated.
pub fn item(item: &Item, all: &[Item], history: &[Event]) -> String {
    let by_id: HashMap<Uuid, &Item> = all.iter().map(|i| (i.id, i)).collect();
    let mut out = format!("{}\n", head(item));
    let related = |label: &str, ids: &[Uuid], out: &mut String| {
        if ids.is_empty() {
            return;
        }
        out.push_str(&format!("{label}:\n"));
        for id in ids {
            match by_id.get(id) {
                Some(other) => out.push_str(&format!("  {}\n", head(other))),
                None => out.push_str(&format!("  {id}\n")),
            }
        }
    };
    related(
        "Part of",
        &item.parent_id.into_iter().collect::<Vec<_>>(),
        &mut out,
    );
    let parts: Vec<Uuid> = all
        .iter()
        .filter(|i| i.parent_id == Some(item.id))
        .map(|i| i.id)
        .collect();
    related("Parts", &parts, &mut out);
    related("Blocked by", &item.blocked_by, &mut out);
    related("Blocks", &item.blocks, &mut out);
    if !item.links.is_empty() {
        out.push_str("Links:\n");
        for l in &item.links {
            out.push_str(&format!("  {}: {}\n", l.id, link(l)));
        }
    }
    if item.description.is_empty() {
        out.push_str("No description.\n");
    } else {
        out.push_str(&format!("Description:\n{}\n", item.description));
    }
    if let Some(wrap_up) = item.wrap_up() {
        out.push_str(&format!(
            "Wrapped up {}, {}, with this note:\n{}\n",
            wrap_up.at.format("%Y-%m-%d %H:%M"),
            wrapped_on(wrap_up),
            wrap_up.note
        ));
    }
    if !history.is_empty() {
        out.push_str("History, oldest first:\n");
        for event in history {
            out.push_str(&format!("  {}\n", history_line(event, &item.description)));
        }
    }
    out
}

fn history_line(event: &Event, description: &str) -> String {
    let mut line = format!("{} {}", event.at.format("%Y-%m-%d %H:%M"), event.actor);
    if let Some(session) = event.session_id {
        line.push_str(&format!(" (session {session})"));
    }
    if event.automatic {
        line.push_str(" (automatic)");
    }
    line.push_str(&format!(": {}", event.kind));
    let shown = |value: &Option<Value>| -> String {
        let Some(value) = value else {
            return "none".into();
        };
        let mut value = value.clone();
        if value["description"].as_str() == Some(description) && !description.is_empty() {
            value["description"] = "(the description above)".into();
        }
        value.to_string()
    };
    if event.before.is_some() {
        line.push_str(&format!(" {} ->", shown(&event.before)));
    }
    line.push_str(&format!(" {}", shown(&event.after)));
    line
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;

    use super::*;

    fn item(n: u128, title: &str, state: &str, parent: Option<u128>) -> Item {
        Item {
            id: Uuid::from_u128(n),
            graph_id: Uuid::nil(),
            parent_id: parent.map(Uuid::from_u128),
            title: title.into(),
            description: String::new(),
            state: state.into(),
            rank: n as f64,
            unattended: false,
            wrapped_up: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            links: Vec::new(),
            blocks: Vec::new(),
            blocked_by: Vec::new(),
        }
    }

    fn link(kind: &str, target: &str, role: &str, status: &str) -> Link {
        Link {
            id: Uuid::from_u128(99),
            item_id: Uuid::nil(),
            kind: kind.into(),
            target: target.into(),
            role: role.into(),
            status: status.into(),
            created_at: Utc::now(),
        }
    }

    /// The graph view is a tree of what's still to do: a line per item with what it links to and what still blocks
    /// it, leaving out done items, related links that are over and blockers that are settled (#552).
    #[test]
    fn the_graph_is_a_tree_of_lines_without_what_is_over() {
        let id = |n: u128| Uuid::from_u128(n).to_string();
        let mut theme = item(1, "theme", "open", None);
        theme.unattended = true;
        let mut fix = item(2, "fix", "active", Some(1));
        fix.links = vec![
            link("issue", "o/r#5", "completes", "open"),
            link("pull_request", "o/r#6", "related", "finished"),
            link("session", "s", "related", "open"),
        ];
        fix.blocked_by = vec![Uuid::from_u128(3), Uuid::from_u128(4)];
        let shipped = item(3, "shipped", "done", Some(1));
        let next = item(4, "next", "open", None);
        // A done item with an open part stays, so the part has its place.
        let old = item(5, "old", "done", None);
        let left = item(6, "left over", "open", Some(5));
        let items = [theme, fix, shipped, next, old, left];
        assert_eq!(
            graph(&items, false),
            [
                format!("{} [open, unattended] theme", id(1)),
                format!(
                    "  {} [active] fix; links: issue o/r#5, session s (related); blocked by: {}",
                    id(2),
                    id(4)
                ),
                format!("{} [open] next", id(4)),
                format!("{} [done] old", id(5)),
                format!("  {} [open] left over", id(6)),
            ]
        );
        assert_eq!(
            graph(&items, true).len(),
            6,
            "closed lists the done ones too"
        );
        assert_eq!(
            frontier(&items[3..4], &items),
            [format!("{} [open] next", id(4))]
        );
        assert_eq!(
            frontier(&items[5..6], &items),
            [format!("{} [open] left over; part of: old", id(6))]
        );
    }

    /// The item view has everything, links with their ids, and a history that doesn't repeat the description.
    #[test]
    fn an_item_is_told_in_full_without_repeating_its_description() {
        let mut fix = item(2, "fix", "active", Some(1));
        fix.description = "a long description".into();
        fix.links = vec![link("pull_request", "o/r#6", "related", "finished")];
        let all = [item(1, "theme", "open", None), fix.clone()];
        let event = Event {
            id: Uuid::nil(),
            graph_id: Uuid::nil(),
            item_id: Some(fix.id),
            actor: "dev".into(),
            session_id: None,
            kind: "edit".into(),
            before: Some(json!({"description": "short"})),
            after: Some(json!({"description": "a long description"})),
            automatic: false,
            undoes: None,
            at: "2026-12-04T20:01:00Z".parse().unwrap(),
        };
        let told = super::item(&fix, &all, &[event]);
        assert_eq!(
            told,
            format!(
                "{fix} [active] fix\nPart of:\n  {theme} [open] theme\nLinks:\n  {link}: pull_request o/r#6 \
                 (related, finished)\nDescription:\na long description\nHistory, oldest first:\n  2026-12-04 20:01 \
                 dev: edit {{\"description\":\"short\"}} -> {{\"description\":\"(the description above)\"}}\n",
                fix = fix.id,
                theme = Uuid::from_u128(1),
                link = Uuid::from_u128(99),
            )
        );
    }
}
