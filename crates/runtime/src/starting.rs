//! A new session's starting set (ADR 2): its repository and capabilities, suggested from the first message
//! while the user writes it (#232), edited by them, and checked when the session is created.

use serde_json::{Value, json};
use sloppod_contracts::{Grant, READ_WRITE, capability, find_repo};
use uuid::Uuid;

use sloppod_protocol::api::StartingGrant;

use crate::credentials::{CHATGPT, CredentialRow, token_reaches};
use crate::definitions::{Adoption, Definition};
use crate::work::WorkGraph;
use crate::work::agent::{grant_of, graph_param};
use crate::{AppState, api, proposals};

/// The built-ins a new session can start with, given what the owner has. Every session has model access and the
/// read-only utilities (`ALWAYS`), which aren't chosen; memory comes with the owner's memini, as before.
pub async fn offered(state: &AppState, owner: &str) -> anyhow::Result<Vec<&'static str>> {
    let chatgpt = state.credentials.has_default(owner, CHATGPT).await?;
    Ok(crate::capabilities::offered(|kind| {
        kind == CHATGPT && chatgpt
    }))
}

/// Those of `offered` a session starts with unless the user leaves them out.
pub fn on_by_default(offered: &[&'static str]) -> Vec<&'static str> {
    offered
        .iter()
        .copied()
        .filter(|c| crate::capabilities::on_by_default(c))
        .collect()
}

/// A new session's grants: model access, the `chosen` capabilities (those of `offered` on by default when not given;
/// only ever some of `offered`), and write access to its repository, which needs GitHub, so it brings it.
pub fn grants(
    offered: &[&'static str],
    chosen: Option<&[String]>,
    repo: Option<&str>,
    session: Uuid,
) -> Result<Vec<Grant>, String> {
    if let Some(unknown) = chosen.into_iter().flatten().find(|c| {
        !offered.contains(&c.as_str()) && !crate::capabilities::always().any(|a| a == c.as_str())
    }) {
        return Err(format!(
            "a new session can start with {}, not {unknown}",
            offered.join(", ")
        ));
    }
    let wanted = |capability: &str| {
        let chosen = match chosen {
            Some(chosen) => chosen.iter().any(|c| c == capability),
            None => crate::capabilities::on_by_default(capability),
        };
        chosen || (capability == capability::GITHUB && repo.is_some())
    };
    // What every session has (model access, and read-only utilities like docs), whatever it starts with.
    let mut grants: Vec<Grant> = crate::capabilities::always()
        .map(|c| Grant::new(c, json!({})))
        .collect();
    grants.extend(
        offered
            .iter()
            .filter(|capability| wanted(capability))
            .map(|capability| Grant::new(capability, json!({}))),
    );
    if let Some(repo) = repo {
        grants.push(Grant::new(
            capability::REPO,
            json!({"repo": repo, "access": READ_WRITE, "branch": proposals::session_branch(session)}),
        ));
    }
    Ok(grants)
}

/// The starting set suggested for a first message (#232): `{repo, repo_from, capabilities, offered,     let tags = crate::tags::list(&state.db, owner).await?;s}`. It starts from
/// what's on by default and only ever adds to it: a repository the message names, or failing that the work item it's
/// for (`item`, as [`with_item`] describes it), which the user's GitHub App reaches; `repo_from` says which. No model judges it, so it never leaves out what the user wants on almost every session: a
/// missing grant stalls a session partway, while an extra one costs little in a pod whose outward actions are
/// proposals. `offered` is everything the user can choose from. `tags` are the owner's tags the message names (ADR
/// 31), none for a session for a work item, as picking one isn't judged (#546); those the rules apply come anyway.
pub async fn suggest(
    state: &AppState,
    owner: &str,
    prompt: &str,
    item: Option<&str>,
) -> anyhow::Result<Value> {
    let repos = api::accessible_repos(state, owner).await;
    let tags = crate::tags::list(&state.db, owner).await?;
    Ok(matched(
        prompt,
        item,
        &repos,
        &offered(state, owner).await?,
        &tags,
    ))
}

fn matched(
    prompt: &str,
    item: Option<&str>,
    repos: &[String],
    offered: &[&'static str],
    tags: &[crate::tags::Tag],
) -> Value {
    let (repo, from) = match api::derive_repo(prompt, repos) {
        Some(repo) => (Some(repo), Some("message")),
        None => match item.and_then(|item| api::derive_repo(item, repos)) {
            Some(repo) => (Some(repo), Some("work_item")),
            None => (None, None),
        },
    };
    json!({
        "repo": repo,
        "repo_from": from,
        "capabilities": on_by_default(offered),
        "offered": offered,
        "tags": if item.is_some() { Vec::new() } else { named_tags(prompt, tags, repo.as_deref()) },
    })
}

/// Those of `tags` that `prompt` names as words of their own, whatever the case: `ui` in "fix the UI's colours", not in
/// "rebuild". Those the rules give a session for `repo` come anyway, so they're left out; of the rest, at most as many
/// as a session can start with, so the suggestion is always one it can.
fn named_tags<'a>(prompt: &str, tags: &'a [crate::tags::Tag], repo: Option<&str>) -> Vec<&'a str> {
    let text = prompt.to_lowercase();
    let in_word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
    let by_rules = repo.map(|repo| rule_tags(tags, repo)).unwrap_or_default();
    tags.iter()
        .map(|tag| tag.name.as_str())
        .filter(|tag| !by_rules.contains(tag))
        .filter(|tag| {
            let tag = tag.to_lowercase();
            !tag.is_empty()
                && text.match_indices(&tag).any(|(at, _)| {
                    !text[..at].chars().next_back().is_some_and(in_word)
                        && !text[at + tag.len()..].chars().next().is_some_and(in_word)
                })
        })
        .take(crate::tags::MAX_STARTING)
        .collect()
}

/// The tags a session granted `repo` gets by the rules, as `tag_session_repo` (migration 0049) gives them: those with a
/// rule matching it, or failing that the one named after it, if the owner has it.
fn rule_tags<'a>(tags: &'a [crate::tags::Tag], repo: &str) -> Vec<&'a str> {
    let matching: Vec<&str> = tags
        .iter()
        .filter(|tag| tag.rules.iter().any(|rule| rule_matches(rule, repo)))
        .map(|tag| tag.name.as_str())
        .collect();
    if !matching.is_empty() {
        return matching;
    }
    tags.iter()
        .filter(|tag| tag.name.eq_ignore_ascii_case(repo))
        .map(|tag| tag.name.as_str())
        .collect()
}

/// Whether a rule, `owner/name` with `*` for any run of characters, matches `repo`, whatever the case.
fn rule_matches(rule: &str, repo: &str) -> bool {
    let (rule, repo) = (rule.to_lowercase(), repo.to_lowercase());
    let parts: Vec<&str> = rule.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if parts.len() == 1 {
        return rule == repo;
    }
    if !repo.starts_with(first) || repo.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &repo[first.len()..repo.len() - last.len()];
    if !repo.ends_with(last) {
        return false;
    }
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

/// What a starting set's repository is matched from for a session started for a work item (ADR 30), when the draft
/// names none: the item's title, description and the repositories it's about ([`item_repos`]).
pub fn with_item(item: &crate::work::Item, graph: &[crate::work::Item]) -> String {
    let mut text = format!("The work item: {}\n", item.title);
    if !item.description.trim().is_empty() {
        text.push_str(&format!("{}\n", item.description.trim()));
    }
    for repo in item_repos(item, graph) {
        text.push_str(&format!("Repository: {repo}\n"));
    }
    text
}

/// The repositories a work item is about: those of the issues and pull requests it links; for an item that links
/// none, its nearest ancestor's that does; failing that, the graph's, if all its items link the one repository.
/// `graph` is all the items of the item's graph.
pub fn item_repos<'a>(item: &'a crate::work::Item, graph: &'a [crate::work::Item]) -> Vec<&'a str> {
    let mut repos = linked_repos(std::slice::from_ref(item));
    let mut parent = item.parent_id;
    while repos.is_empty()
        && let Some(above) = parent.and_then(|id| graph.iter().find(|i| i.id == id))
    {
        repos = linked_repos(std::slice::from_ref(above));
        parent = above.parent_id;
    }
    if repos.is_empty() {
        repos = linked_repos(graph);
        if repos.len() > 1 {
            repos.clear();
        }
    }
    repos
}

/// The repositories of the issues and pull requests `items` link, each once.
fn linked_repos(items: &[crate::work::Item]) -> Vec<&str> {
    let mut repos: Vec<&str> = Vec::new();
    for link in items.iter().flat_map(|item| &item.links) {
        if (link.kind == "issue" || link.kind == "pull_request")
            && let Some((repo, _)) = link.target.split_once('#')
            && !repos.iter().any(|r| r.eq_ignore_ascii_case(repo))
        {
            repos.push(repo);
        }
    }
    repos
}

/// A starting set given as grants, checked and made into a new session's grants, with the repository it's about (the
/// first one): every session's own (`capabilities::always`), then those asked for, in order. Offered servers granted
/// straight from the offer come as the owner's definitions, those to add among them added only by the caller, once
/// the session is being made ([`crate::definitions::add_adopted`]).
pub async fn from_grants(
    state: &AppState,
    owner: &str,
    wanted: &[StartingGrant],
    session: Uuid,
) -> anyhow::Result<Result<Starting, String>> {
    let offered = offered(state, owner).await?;
    let app_repos = api::accessible_repos(state, owner).await;
    let tokens = state.credentials.github_users(owner).await?;
    // A server a source offers (`{offered}`) is granted as the owner's definition following it, added if need be.
    let mut wanted = wanted.to_vec();
    let mut adoptions: Vec<Adoption> = Vec::new();
    for want in &mut wanted {
        let Some(reference) = want.params.get("offered").and_then(|r| r.as_str()) else {
            continue;
        };
        let same = |a: &&Adoption| {
            a.definition
                .source
                .as_ref()
                .is_some_and(|s| s.reference == reference)
        };
        let definition = match adoptions.iter().find(same) {
            Some(adoption) => adoption.definition.clone(),
            None => {
                let adopted = crate::definitions::adopt(
                    &state.db,
                    &state.sources,
                    owner,
                    &want.capability,
                    reference,
                )
                .await?;
                match adopted {
                    Ok(adoption) => {
                        adoptions.push(adoption.clone());
                        adoption.definition
                    }
                    Err(refused) => {
                        return Ok(Err(api::refusal(refused, &want.capability, reference).1));
                    }
                }
            }
        };
        want.capability = definition.name;
        want.params = Value::Null;
    }
    let mut definitions = crate::definitions::list(&state.db, owner).await?;
    definitions.extend(
        adoptions
            .iter()
            .filter(|a| a.new)
            .map(|a| a.definition.clone()),
    );
    let graphs = crate::work::list_graphs(&state.db, owner).await?;
    Ok(build(
        &wanted,
        &offered,
        &app_repos,
        &tokens,
        &definitions,
        &graphs,
        session,
    )
    .map(|(grants, repo)| Starting {
        grants,
        repo,
        adoptions,
    }))
}

/// A new session's grants from its starting set, the repository it's about, and the offered servers it's granted
/// straight from the offer, to add as the owner's definitions when it's made.
pub struct Starting {
    pub grants: Vec<Grant>,
    pub repo: Option<String>,
    pub adoptions: Vec<Adoption>,
}

/// [`from_grants`], given what the owner has: the built-ins offered them, the repositories their GitHub App reaches,
/// their GitHub tokens, their own capabilities and their work graphs. Only a repository names a credential, and only one of the owner's
/// tokens that reaches it; a person's credential is never in a starting set unless the owner chose it (ADR 29).
fn build(
    wanted: &[StartingGrant],
    offered: &[&str],
    app_repos: &[String],
    tokens: &[CredentialRow],
    definitions: &[Definition],
    graphs: &[WorkGraph],
    session: Uuid,
) -> Result<(Vec<Grant>, Option<String>), String> {
    let mut grants: Vec<Grant> = crate::capabilities::always()
        .map(|c| Grant::new(c, json!({})))
        .collect();
    let mut repo: Option<String> = None;
    let has = |grants: &[Grant], c: &str| grants.iter().any(|g| g.capability == c);
    for want in wanted {
        let name = want.capability.trim();
        if want.credential.is_some() && name != capability::REPO {
            return Err(format!(
                "only a repository grant names a credential, not {name}"
            ));
        }
        match name {
            capability::REPO => {
                let Some(asked) = want.params["repo"].as_str().map(str::trim) else {
                    return Err("a repository grant names its repository in params.repo".into());
                };
                let (found, token) = match &want.credential {
                    Some(id) => {
                        let token = tokens
                            .iter()
                            .find(|t| t.id.to_string() == *id)
                            .ok_or("that isn't one of your GitHub tokens")?;
                        let found = token_reaches(token, asked).ok_or_else(|| {
                            format!("the token {} doesn't reach {asked}", token.name)
                        })?;
                        (found, Some(token))
                    }
                    None => (
                        find_repo(app_repos, asked).cloned().ok_or_else(|| {
                            format!("{asked} isn't accessible to your GitHub App")
                        })?,
                        None,
                    ),
                };
                if grants.iter().any(|g| {
                    g.capability == capability::REPO
                        && g.param("repo")
                            .is_some_and(|r| sloppod_contracts::same_repo(r, &found))
                }) {
                    return Err(format!("{found} is in the starting set twice"));
                }
                let mut params = json!({"repo": found, "access": READ_WRITE, "branch": proposals::session_branch(session)});
                if let Some(token) = token {
                    params["credential"] = json!(token.id.to_string());
                    params["as"] = json!(token.config("login").unwrap_or_default());
                }
                grants.push(Grant::new(capability::REPO, params));
                repo.get_or_insert(found);
            }
            capability::WORK => {
                let id = graph_param(&want.params)?;
                let graph = graphs
                    .iter()
                    .find(|graph| graph.id == id)
                    .ok_or("that isn't one of your work graphs")?;
                if grants.iter().any(|g| {
                    g.capability == capability::WORK && g.param("graph") == Some(&id.to_string())
                }) {
                    return Err(format!(
                        "the work graph {} is in the starting set twice",
                        graph.name
                    ));
                }
                grants.push(grant_of(graph, &want.params)?);
            }
            name if has(&grants, name) => {}
            name if offered.contains(&name) => grants.push(Grant::new(name, json!({}))),
            name => match definitions.iter().find(|d| d.name == name) {
                Some(definition) => grants.push(crate::definitions::grant(definition)),
                None => {
                    return Err(format!(
                        "a new session can start with {}, a repository, a work graph, or one of your own capabilities, not {name}",
                        offered.join(", ")
                    ));
                }
            },
        }
    }
    // A repository needs GitHub, so it comes along.
    if repo.is_some() && !has(&grants, capability::GITHUB) {
        grants.push(Grant::new(capability::GITHUB, json!({})));
    }
    Ok((grants, repo))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFERED: &[&str] = &[capability::GITHUB, capability::PACKAGES, capability::CODEX];

    fn repos() -> Vec<String> {
        vec!["bo0tzz/sloppod".into(), "bo0tzz/dotfiles".into()]
    }

    #[test]
    fn a_work_items_repository_comes_from_what_it_links() {
        let now = chrono::Utc::now();
        let link = |kind: &str, target: &str| crate::work::Link {
            id: Uuid::nil(),
            item_id: Uuid::nil(),
            kind: kind.into(),
            target: target.into(),
            role: "completes".into(),
            status: "open".into(),
            created_at: now,
        };
        let item = |id: u128, parent: Option<u128>, links| crate::work::Item {
            id: Uuid::from_u128(id),
            graph_id: Uuid::nil(),
            parent_id: parent.map(Uuid::from_u128),
            title: "Tidy the parser".into(),
            description: "All of it.".into(),
            state: "open".into(),
            rank: 1.0,
            unattended: false,
            wrapped_up: None,
            blocked_until: None,
            settled_at: None,
            created_at: now,
            updated_at: now,
            links,
            blocks: vec![],
            blocked_by: vec![],
            delays: Default::default(),
            waits_until: None,
            waits_only_until: None,
        };
        let linked = item(
            1,
            None,
            vec![
                link("session", "0192f000-0000-7000-8000-000000000001"),
                link("issue", "bo0tzz/sloppod#12"),
                link("pull_request", "bo0tzz/sloppod#13"),
            ],
        );
        let text = with_item(&linked, &[]);
        assert_eq!(
            text,
            "The work item: Tidy the parser\nAll of it.\nRepository: bo0tzz/sloppod\n"
        );
        let draft = "Work on \"Tidy the parser\".";
        let suggested = matched(draft, Some(&text), &repos(), OFFERED, &[]);
        assert_eq!(suggested["repo"], "bo0tzz/sloppod");
        assert_eq!(suggested["repo_from"], "work_item");
        // One the draft names comes first, and says so.
        let named = matched("Do it in dotfiles", Some(&text), &repos(), OFFERED, &[]);
        assert_eq!(named["repo"], "bo0tzz/dotfiles");
        assert_eq!(named["repo_from"], "message");

        // An item that links nothing is about its nearest ancestor's repository that links one, past one that doesn't.
        let parent = item(2, Some(3), vec![]);
        let grandparent = item(3, None, vec![link("issue", "bo0tzz/dotfiles#4")]);
        let bare = item(4, Some(2), vec![]);
        let graph = [linked.clone(), parent.clone(), grandparent, bare.clone()];
        let text = with_item(&bare, &graph);
        let suggested = matched("Go.", Some(&text), &repos(), OFFERED, &[]);
        assert_eq!(suggested["repo"], "bo0tzz/dotfiles");
        assert_eq!(suggested["repo_from"], "work_item");

        // With none up the tree, the graph's, if all its items link the one repository.
        let unparented = item(5, None, vec![]);
        let one = [linked.clone(), parent.clone(), unparented.clone()];
        let text = with_item(&unparented, &one);
        let suggested = matched("Go.", Some(&text), &repos(), OFFERED, &[]);
        assert_eq!(suggested["repo"], "bo0tzz/sloppod");
        assert_eq!(suggested["repo_from"], "work_item");
        let text = with_item(&unparented, &graph);
        let suggested = matched("Go.", Some(&text), &repos(), OFFERED, &[]);
        assert_eq!(suggested["repo"], Value::Null);
        assert_eq!(suggested["repo_from"], Value::Null);
    }

    #[test]
    fn a_suggestion_starts_from_the_defaults_and_only_adds() {
        // Nothing named: everything on by default, never fewer (codex is chosen, never suggested).
        let plain = matched("What's a monad?", None, &repos(), OFFERED, &[]);
        assert_eq!(plain["repo"], Value::Null);
        assert_eq!(plain["capabilities"], json!(["github", "packages"]));
        assert_eq!(plain["offered"], json!(OFFERED));

        // A repository the message names is added, as GitHub spells it; the defaults stay.
        let named = matched(
            "the CI cache in BO0TZZ/sloppod is broken",
            None,
            &repos(),
            OFFERED,
            &[],
        );
        assert_eq!(named["repo"], "bo0tzz/sloppod");
        assert_eq!(named["repo_from"], "message");
        assert_eq!(named["capabilities"], json!(["github", "packages"]));

        // One the GitHub App doesn't reach isn't.
        assert_eq!(
            matched("tidy up evil/repo", None, &repos(), OFFERED, &[])["repo"],
            Value::Null
        );
    }

    #[test]
    fn a_suggestion_tags_with_the_owners_tags_the_message_names() {
        let tag = |name: &str, rules: &[&str]| crate::tags::Tag {
            id: Uuid::nil(),
            name: name.into(),
            rules: rules.iter().map(|r| r.to_string()).collect(),
            sessions: 0,
            created_at: chrono::Utc::now(),
        };
        let tags = [
            tag("ui", &[]),
            tag("Homelab", &[]),
            tag("bo0tzz/sloppod", &[]),
            tag("home-assistant", &[]),
            tag("dots", &["bo0tzz/dot*"]),
        ];
        let suggest = |prompt: &str, item: Option<&str>| {
            matched(prompt, item, &repos(), OFFERED, &tags)["tags"].clone()
        };
        // Named as words of their own, whatever the case, and as the owner spells them.
        assert_eq!(
            suggest("Fix the UI's colours for the homelab", None),
            json!(["ui", "Homelab"])
        );
        assert_eq!(suggest("the dots of evil/repo", None), json!(["dots"]));
        // Not those the rules give for the repository suggested, which come anyway: one whose rule matches it, or
        // failing that the one named after it.
        assert_eq!(suggest("the dots of bo0tzz/dotfiles", None), json!([]));
        assert_eq!(suggest("the dots in bo0tzz/sloppod", None), json!(["dots"]));
        // Not inside another word, nor one only part of a tag's name.
        assert_eq!(suggest("rebuild the guide for home", None), json!([]));
        assert_eq!(
            suggest("ui-kit and home-assistant", None),
            json!(["home-assistant"])
        );
        // Never a tag the owner doesn't have, whatever the message says.
        assert_eq!(suggest("tag it backend, ux and ops", None), json!([]));
        // Picking a work item suggests none: its line isn't the owner's choice of words.
        assert_eq!(
            suggest("Work on \"The UI's colours\".", Some("item")),
            json!([])
        );

        // No more than a session can start with, however many the message names, the rules' not counted.
        let mut many: Vec<_> = (0..30).map(|i| tag(&format!("t{i}"), &[])).collect();
        many[0].rules = vec!["bo0tzz/*".into()];
        let names: Vec<String> = many.iter().map(|t| t.name.clone()).collect();
        let prompt = format!("{} in bo0tzz/sloppod", names.join(" "));
        let suggested = matched(&prompt, None, &repos(), OFFERED, &many);
        let suggested: Vec<String> = serde_json::from_value(suggested["tags"].clone()).unwrap();
        assert_eq!(suggested, names[1..=crate::tags::MAX_STARTING]);
        assert!(crate::tags::check_starting(&suggested).is_ok());
    }

    #[test]
    fn a_rule_matches_as_the_database_does() {
        for (rule, repo, matches) in [
            ("bo0tzz/sloppod", "BO0TZZ/Sloppod", true),
            ("bo0tzz/sloppod", "bo0tzz/sloppod2", false),
            ("immich-app/*", "immich-app/immich", true),
            ("immich-app/*", "immich/immich", false),
            ("*/dot*", "bo0tzz/dotfiles", true),
            ("*/*-ui", "bo0tzz/a-ui", true),
            ("a*b*c/x", "abc/x", true),
            ("a*b*c/x", "acb/x", false),
            ("ab*ba/x", "aba/x", false),
        ] {
            assert_eq!(rule_matches(rule, repo), matches, "{rule} {repo}");
        }
    }

    fn token(id: u128, login: &str, repositories: &[&str]) -> CredentialRow {
        CredentialRow {
            id: Uuid::from_u128(id),
            owner: "dev".into(),
            kind: crate::credentials::GITHUB_USER.into(),
            name: format!("{login}'s token"),
            config: json!({"login": login, "repositories": repositories, "more_repositories": false}),
            secret: Vec::new(),
            is_default: false,
            created_at: chrono::Utc::now(),
        }
    }

    fn want(capability: &str, params: Value, credential: Option<u128>) -> StartingGrant {
        StartingGrant {
            capability: capability.into(),
            params,
            credential: credential.map(|id| Uuid::from_u128(id).to_string()),
        }
    }

    #[test]
    fn a_starting_set_of_grants_is_checked_and_completed() {
        let id = Uuid::nil();
        let app = ["bo0tzz/sloppod".to_owned()];
        let tokens = [token(1, "bo0tzz", &["bo0tzz/private"])];
        let logs = Definition {
            id: Uuid::from_u128(9),
            name: "victorialogs".into(),
            description: "Production logs".into(),
            mcp_url: "http://vl:8080/mcp".into(),
            credential_id: None,
            created_at: chrono::Utc::now(),
            source: None,
            available: None,
        };
        let defs = [logs];
        let plan = WorkGraph {
            id: Uuid::from_u128(7),
            name: "sloppod".into(),
            created_at: chrono::Utc::now(),
        };
        let graphs = [plan];
        let build =
            |wanted: &[StartingGrant]| build(wanted, OFFERED, &app, &tokens, &defs, &graphs, id);
        let names = |grants: &[Grant]| {
            grants
                .iter()
                .map(|g| g.capability.clone())
                .collect::<Vec<_>>()
        };

        // A repository acting as the owner's token, and their own capability, chosen at the start.
        let (grants, repo) = build(&[
            want("repo", json!({"repo": "BO0TZZ/private"}), Some(1)),
            want("victorialogs", json!({}), None),
        ])
        .unwrap();
        assert_eq!(repo.as_deref(), Some("bo0tzz/private"));
        assert_eq!(
            names(&grants),
            [
                "model",
                "docs",
                "subsessions",
                "repo",
                "victorialogs",
                "github"
            ]
        );
        assert_eq!(grants[3].param("as"), Some("bo0tzz"));
        assert_eq!(
            grants[3].param("credential"),
            Some(Uuid::from_u128(1).to_string().as_str())
        );

        // The App's repository, without a token; packages; model and docs asked for again change nothing.
        let (grants, _) = build(&[
            want("repo", json!({"repo": "bo0tzz/sloppod"}), None),
            want("packages", json!({}), None),
            want("docs", json!({}), None),
        ])
        .unwrap();
        assert_eq!(
            names(&grants),
            ["model", "docs", "subsessions", "repo", "packages", "github"]
        );
        assert_eq!(grants[3].param("credential"), None);

        // One of the owner's work graphs, at the level asked for, or `track`.
        let graph = Uuid::from_u128(7).to_string();
        let (grants, _) =
            build(&[want("work", json!({"graph": graph, "level": "plan"}), None)]).unwrap();
        assert_eq!(names(&grants), ["model", "docs", "subsessions", "work"]);
        assert_eq!(grants[3].param("name"), Some("sloppod"));
        assert_eq!(grants[3].param("level"), Some("plan"));
        let (grants, _) = build(&[want("work", json!({"graph": graph}), None)]).unwrap();
        assert_eq!(grants[3].param("level"), Some("track"));

        for (wanted, why) in [
            (
                vec![want("repo", json!({"repo": "bo0tzz/private"}), None)],
                "accessible to your GitHub App",
            ),
            (
                vec![want("repo", json!({"repo": "bo0tzz/sloppod"}), Some(1))],
                "doesn't reach",
            ),
            (
                vec![want("repo", json!({"repo": "bo0tzz/private"}), Some(2))],
                "isn't one of your GitHub tokens",
            ),
            (
                vec![want("packages", json!({}), Some(1))],
                "only a repository grant names a credential",
            ),
            (vec![want("repo", json!({}), None)], "params.repo"),
            (vec![want("memory", json!({}), None)], "not memory"),
            (
                vec![want(
                    "work",
                    json!({"graph": Uuid::from_u128(8).to_string()}),
                    None,
                )],
                "isn't one of your work graphs",
            ),
            (
                vec![want(
                    "work",
                    json!({"graph": Uuid::from_u128(7).to_string(), "level": "boss"}),
                    None,
                )],
                "read, track or plan",
            ),
            (
                vec![
                    want(
                        "work",
                        json!({"graph": Uuid::from_u128(7).to_string()}),
                        None,
                    ),
                    want(
                        "work",
                        json!({"graph": Uuid::from_u128(7).to_string(), "level": "plan"}),
                        None,
                    ),
                ],
                "twice",
            ),
            (
                vec![
                    want("repo", json!({"repo": "bo0tzz/sloppod"}), None),
                    want("repo", json!({"repo": "BO0TZZ/sloppod"}), None),
                ],
                "twice",
            ),
        ] {
            let refused = build(&wanted).unwrap_err();
            assert!(refused.contains(why), "{refused}");
        }
    }

    #[test]
    fn a_starting_set_only_ever_narrows() {
        let id = Uuid::nil();
        let capabilities = |grants: Vec<Grant>| -> Vec<String> {
            grants.into_iter().map(|g| g.capability).collect()
        };
        assert_eq!(
            capabilities(grants(OFFERED, None, None, id).unwrap()),
            ["model", "docs", "subsessions", "github", "packages"],
            "codex only when chosen"
        );
        let codex = ["codex".to_owned()];
        assert_eq!(
            capabilities(grants(OFFERED, Some(&codex), None, id).unwrap()),
            ["model", "docs", "subsessions", "codex"]
        );
        // Model access, docs and the ability to spawn come whatever's chosen, even nothing.
        assert_eq!(
            capabilities(grants(OFFERED, Some(&[]), None, id).unwrap()),
            ["model", "docs", "subsessions"]
        );
        let packages = ["packages".to_owned()];
        assert_eq!(
            capabilities(grants(OFFERED, Some(&packages), None, id).unwrap()),
            ["model", "docs", "subsessions", "packages"]
        );
        // A repository needs GitHub, so it comes along.
        assert_eq!(
            capabilities(grants(OFFERED, Some(&packages), Some("o/r"), id).unwrap()),
            ["model", "docs", "subsessions", "github", "packages", "repo"]
        );
        let more = ["memory".to_owned()];
        assert!(grants(OFFERED, Some(&more), None, id).is_err());
    }
}
