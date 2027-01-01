//! A new session's starting set (ADR 2): its repository and capabilities, suggested from the first message
//! while the user writes it (#232), edited by them, and checked when the session is created.

use serde_json::{Value, json};
use sloppod_contracts::forge::{RepoName, forge_of, is_hosted};
use sloppod_contracts::{Grant, capability, find_repo};
use uuid::Uuid;

use sloppod_protocol::api::StartingGrant;

use crate::AppState;
use crate::credentials::{CHATGPT, CredentialRow, GITHUB_APP, acting_repo_params, token_reaches};
use crate::definitions::{Adoption, Definition};
use crate::work::WorkGraph;
use crate::work::agent::{grant_of, graph_param};
use sloppod_base::api_error::{ApiError, bad_request};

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
/// only ever some of `offered`), and write access to its repository, which on GitHub needs `github`, so it brings it.
pub fn grants(
    offered: &[&'static str],
    chosen: Option<&[String]>,
    repo: Option<&Access>,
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
        let on_github = repo.is_some_and(|access| !is_hosted(&access.repo));
        chosen || (capability == capability::GITHUB && on_github)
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
    if let Some(access) = repo {
        grants.push(Grant::new(
            capability::REPO,
            acting_repo_params(&access.repo, session, None, access.token.as_ref())?,
        ));
    }
    Ok(grants)
}

/// A repository a session can be granted, as its forge names it, and the token it acts on it with; none for the
/// GitHub App.
#[derive(Debug, Clone)]
pub struct Access {
    pub repo: String,
    pub token: Option<CredentialRow>,
}

/// How a session acts on `wanted` when nobody named a credential: as the GitHub App, or on a Forgejo as one of the
/// owner's bots that can push there (ADR 40). A person's token is never picked here: acting as one is always asked for
/// (ADR 29).
pub async fn access_by_default(
    state: &AppState,
    owner: &str,
    wanted: &str,
) -> anyhow::Result<Result<Access, String>> {
    if is_hosted(wanted) {
        let found = state.credentials.bot_pushing(owner, wanted).await?;
        return Ok(found
            .map(|(token, repo)| Access {
                repo,
                token: Some(token),
            })
            .ok_or_else(|| no_default(wanted)));
    }
    Ok(find_repo(&app_repos(state, owner).await?, wanted)
        .map(|repo| Access {
            repo: repo.clone(),
            token: None,
        })
        .ok_or_else(|| no_default(wanted)))
}

/// Why a session can't act on `wanted` unless it's said with which credential.
fn no_default(wanted: &str) -> String {
    if is_hosted(wanted) {
        format!(
            "none of your bots' Forgejo tokens can push to {wanted}; name one of your own tokens to have the session \
             act as you there"
        )
    } else {
        format!("{wanted} isn't accessible to your GitHub App")
    }
}

/// The starting set suggested for a first message (#232): `{repo, repo_from, capabilities, offered}`. It starts from
/// what's on by default and only ever adds to it: a repository the message names, or failing that the work item it's
/// for (`item`, as [`with_item`] describes it), which the user's GitHub App or a bot of theirs reaches or the item's
/// graph's autopilot settings grant with a token, whose `credential` (and `branches`) it then carries; `repo_from`
/// says which. No model judges it, so it never leaves out what the user wants on almost every session: a missing
/// grant stalls a session partway, while an extra one costs little in a pod whose outward actions are proposals.
/// `offered` is everything the user can choose from. When listing the App's repositories fails, it has no repository
/// the App reaches and `repos_error` says why.
pub async fn suggest(
    state: &AppState,
    owner: &str,
    prompt: &str,
    item: Option<&ForItem>,
) -> anyhow::Result<Value> {
    let offered = offered(state, owner).await?;
    // A failed listing still suggests the rest, the repositories the user's bots reach too, and says why there's no
    // repository the App reaches, so the user can choose one a token reaches, or none, rather than have the App's
    // absence taken for an App that reaches nothing.
    let mut set = match accessible_repos(state, owner).await {
        Ok(repos) => matched(prompt, item, &repos, &offered),
        Err(e) => match e.downcast::<ApiError>() {
            Ok(failed) if failed.kind == sloppod_base::api_error::ErrorKind::Upstream => {
                let bots = state.credentials.bot_repos(owner).await?;
                let mut set = matched(prompt, item, &bots, &offered);
                set["repos_error"] = json!(failed.message);
                set
            }
            Ok(other) => return Err(other.into()),
            Err(e) => return Err(e),
        },
    };
    // The bot it would be acted on as, so whoever starts the session sees it.
    if set.get("credential").is_none()
        && let Some(repo) = set["repo"].as_str().filter(|repo| is_hosted(repo))
        && let Some((bot, _)) = state.credentials.bot_pushing(owner, repo).await?
    {
        set["credential"] = json!(bot.id.to_string());
    }
    Ok(set)
}

/// What a session started for a work item is suggested from beyond its draft: the item's text ([`with_item`]), and the
/// grants of its repositories ([`item_repos`]) that its graph's autopilot settings make with a token ([`by_token`]).
pub struct ForItem {
    pub text: String,
    pub by_token: Vec<StartingGrant>,
}

/// Those of a graph's autopilot settings' `grants` that grant one of `repos` with one of the owner's `tokens` that
/// still reaches it, as last read: the owner chose that credential for the graph's work, so a session started for one
/// of its items may use it (ADR 29, 2026-12-23). One whose token is deleted or no longer reaches it is left out.
pub fn by_token(
    grants: Vec<StartingGrant>,
    repos: &[&str],
    tokens: &[CredentialRow],
) -> Vec<StartingGrant> {
    grants
        .into_iter()
        .filter(|g| {
            let Some(granted) = g.params["repo"].as_str().map(str::trim) else {
                return false;
            };
            g.capability.trim() == capability::REPO
                && find_repo(repos.iter().copied(), granted).is_some()
                && g.credential.as_ref().is_some_and(|c| {
                    tokens
                        .iter()
                        .any(|t| t.id.to_string() == *c && token_reaches(t, granted).is_some())
                })
        })
        .collect()
}

fn matched(
    prompt: &str,
    item: Option<&ForItem>,
    repos: &[String],
    offered: &[&'static str],
) -> Value {
    let granted = |g: &StartingGrant| g.params["repo"].as_str().map(str::trim).map(str::to_owned);
    let mut set = json!({
        "repo": null,
        "repo_from": null,
        "capabilities": on_by_default(offered),
        "offered": offered,
    });
    if let Some(repo) = derive_repo(prompt, repos) {
        set["repo"] = json!(repo);
        set["repo_from"] = json!("message");
        return set;
    }
    let Some(item) = item else { return set };
    let repo = derive_repo(&item.text, repos).or_else(|| {
        let mut reached = repos.to_vec();
        for repo in item.by_token.iter().filter_map(granted) {
            if find_repo(&reached, &repo).is_none() {
                reached.push(repo);
            }
        }
        derive_repo(&item.text, &reached)
    });
    let Some(repo) = repo else { return set };
    let configured = item
        .by_token
        .iter()
        .find(|g| granted(g).is_some_and(|r| sloppod_contracts::same_repo(&repo, &r)));
    set["repo"] = json!(repo);
    set["repo_from"] = json!("work_item");
    if let Some(g) = configured {
        set["credential"] = json!(g.credential);
        if g.params["branches"] == "named" {
            set["branches"] = json!("named");
        }
    }
    set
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
/// none, its nearest ancestor's that does; failing that, the graph's: the one linked by the most of its items, each
/// counted once, done and dropped ones too, since they show where the graph's work lives. A tie gives none.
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
        repos.extend(graph_repo(graph));
    }
    repos
}

/// The repository linked by the most of `graph`'s items, each counted once; none on a tie.
fn graph_repo(graph: &[crate::work::Item]) -> Option<&str> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for item in graph {
        for repo in linked_repos(std::slice::from_ref(item)) {
            match counts
                .iter_mut()
                .find(|(r, _)| r.eq_ignore_ascii_case(repo))
            {
                Some((_, n)) => *n += 1,
                None => counts.push((repo, 1)),
            }
        }
    }
    let most = counts.iter().map(|(_, n)| *n).max()?;
    match counts
        .iter()
        .filter(|(_, n)| *n == most)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [(repo, _)] => Some(repo),
        _ => None,
    }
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
    // Listed only when a repository is asked for through the App, so a failed listing doesn't hold up the rest.
    let through_app = |w: &StartingGrant| {
        w.capability.trim() == capability::REPO
            && w.credential.is_none()
            && !w.params["repo"]
                .as_str()
                .is_some_and(|repo| is_hosted(repo.trim()))
    };
    let app_repos = if wanted.iter().any(through_app) {
        app_repos(state, owner).await?
    } else {
        Vec::new()
    };
    let mut wanted = wanted.to_vec();
    let mut tokens = state.credentials.repository_tokens(owner).await?;
    for want in &mut wanted {
        if want.capability.trim() != capability::REPO {
            continue;
        }
        let Some(asked) = want.params["repo"].as_str().map(str::trim) else {
            continue;
        };
        let Some(id) = &want.credential else {
            // One on a Forgejo that names no token goes through a bot's.
            if is_hosted(asked) {
                match access_by_default(state, owner, asked).await? {
                    Ok(Access {
                        token: Some(bot), ..
                    }) => {
                        want.credential = Some(bot.id.to_string());
                        tokens.retain(|t| t.id != bot.id);
                        tokens.push(bot);
                    }
                    Ok(_) => {}
                    Err(why) => return Ok(Err(why)),
                }
            }
            continue;
        };
        // A token that doesn't reach a repository it's named for, as last read, is read again: it may have been
        // widened on its forge since.
        if let Some(token) = tokens.iter_mut().find(|t| t.id.to_string() == *id) {
            *token = state.credentials.reaching(token.clone(), asked).await.0;
        }
    }
    // A server a source offers (`{offered}`) is granted as the owner's definition following it, added if need be.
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
                        return Ok(Err(refusal(refused, &want.capability, reference).message));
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
/// their GitHub and Forgejo tokens, their own capabilities and their work graphs. Only a repository names a
/// credential, and only one of the owner's tokens that reaches it; a person's credential is never in a starting set
/// unless the owner chose it (ADR 29).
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
                let (found, token) =
                    match &want.credential {
                        Some(id) => {
                            let token =
                                tokens.iter().find(|t| t.id.to_string() == *id).ok_or_else(
                                    || format!("that isn't one of your {} tokens", forge_of(asked)),
                                )?;
                            let found = token_reaches(token, asked).ok_or_else(|| {
                                format!("the token {} doesn't reach {asked}", token.name)
                            })?;
                            (found, Some(token))
                        }
                        None => (
                            find_repo(app_repos, asked)
                                .cloned()
                                .ok_or_else(|| no_default(asked))?,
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
                let branches = match &want.params["branches"] {
                    Value::Null => None,
                    Value::String(branches) => Some(branches.as_str()),
                    _ => return Err("`branches` is `session` or `named`".to_owned()),
                };
                let params = acting_repo_params(&found, session, branches, token)?;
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
    // A repository on GitHub needs `github`, so it comes along.
    let on_github = grants.iter().any(|g| {
        g.capability == capability::REPO && g.param("repo").is_some_and(|repo| !is_hosted(repo))
    });
    if on_github && !has(&grants, capability::GITHUB) {
        grants.push(Grant::new(capability::GITHUB, json!({})));
    }
    Ok((grants, repo))
}

/// The repositories a session can be granted without saying with which credential ([`access_by_default`]): those the
/// user's GitHub App reaches, and those their bots can push to on a Forgejo.
pub async fn accessible_repos(state: &AppState, user: &str) -> anyhow::Result<Vec<String>> {
    let mut repos = app_repos(state, user).await?;
    repos.extend(state.credentials.bot_repos(user).await?);
    Ok(repos)
}

/// The repositories the user's GitHub App reaches: none without an App, and an error when listing them fails, so a
/// failed listing isn't taken for an App that reaches nothing.
async fn app_repos(state: &AppState, user: &str) -> anyhow::Result<Vec<String>> {
    if !state.credentials.has_default(user, GITHUB_APP).await? {
        return Ok(Vec::new());
    }
    let app = state.credentials.github(user).await?;
    app.repos().await.map_err(|e| {
        tracing::warn!(%user, error = %format!("{e:#}"), "listing the GitHub App's repositories");
        ApiError::upstream("listing the repositories your GitHub App reaches failed; try again")
            .into()
    })
}

pub fn default_title(prompt: &str) -> String {
    let line = prompt
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("New session")
        .trim();
    match line.char_indices().nth(80) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

/// The repository a first message is about: one named as `owner/name` (after its host, on a Forgejo), or a bare name
/// that matches exactly one accessible repository. Sessions don't need one (ADR 1).
pub fn derive_repo(prompt: &str, repos: &[String]) -> Option<String> {
    let text = prompt.to_lowercase();
    let words: Vec<&str> = text
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')))
        .map(|w| w.trim_matches(|c: char| matches!(c, '.' | '/')))
        .filter(|w| !w.is_empty())
        .collect();
    let hosts: Vec<&str> = repos
        .iter()
        .filter_map(|repo| RepoName::parse(repo)?.host)
        .collect();
    // A word that starts with one of those hosts names a repository there, not GitHub's of the same owner and name.
    let on_a_host = |word: &str| {
        word.split_once('/')
            .is_some_and(|(host, _)| hosts.iter().any(|h| h.eq_ignore_ascii_case(host)))
    };
    let named = |repo: &&String| {
        let hosted = is_hosted(repo);
        let repo = repo.to_lowercase();
        words.iter().any(|w| {
            if on_a_host(w) {
                let rest = w.trim_end_matches(".git").strip_prefix(repo.as_str());
                return hosted && rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            }
            w.trim_end_matches(".git") == repo
                || w.contains(&format!("/{repo}/"))
                || w.ends_with(&format!("/{repo}"))
        })
    };
    let full: Vec<&String> = repos.iter().filter(named).collect();
    if let [repo] = full.as_slice() {
        return Some((*repo).clone());
    }
    let bare: Vec<&String> = repos
        .iter()
        .filter(|repo| {
            let name = repo.rsplit('/').next().unwrap_or_default().to_lowercase();
            words.iter().any(|w| w.trim_end_matches("'s") == name)
        })
        .collect();
    match bare.as_slice() {
        [repo] => Some((*repo).clone()),
        _ => None,
    }
}

/// Why an offered server wasn't added, or can't be granted as `name`.
pub fn refusal(
    refused: sloppod_provisions::definitions::Added,
    name: &str,
    reference: &str,
) -> ApiError {
    use sloppod_provisions::definitions::Added;
    match refused {
        Added::NotOffered => ApiError::not_found(format!("no source offers {reference}")),
        Added::Taken | Added::Done(_) => {
            ApiError::conflict(format!("you have a capability called {name} already"))
        }
        Added::Invalid(why) => bad_request(why),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    const OFFERED: &[&str] = &[
        capability::GITHUB,
        capability::PACKAGES,
        capability::SUBSESSIONS,
        capability::WEB_READ,
        capability::CODEX,
    ];

    fn repos() -> Vec<String> {
        vec!["bo0tzz/sloppod".into(), "bo0tzz/dotfiles".into()]
    }

    fn for_item(text: &str) -> ForItem {
        ForItem {
            text: text.into(),
            by_token: vec![],
        }
    }

    fn link(kind: &str, target: &str) -> crate::work::Link {
        crate::work::Link {
            id: Uuid::nil(),
            item_id: Uuid::nil(),
            kind: kind.into(),
            target: target.into(),
            role: "completes".into(),
            status: "open".into(),
            created_at: chrono::Utc::now(),
            unfollowed: None,
        }
    }

    fn item(id: u128, parent: Option<u128>, links: Vec<crate::work::Link>) -> crate::work::Item {
        let now = chrono::Utc::now();
        crate::work::Item {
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
        }
    }

    #[test]
    fn with_nothing_up_the_tree_an_item_is_about_the_repository_most_of_its_graph_links() {
        let done = |mut item: crate::work::Item| {
            item.state = "done".into();
            item
        };
        let bare = item(1, Some(2), vec![]);
        let parent = item(2, None, vec![]);
        // Each item counts once, however many of its links name the repository; done ones count too.
        let many = item(
            3,
            None,
            vec![
                link("issue", "o/b#1"),
                link("pull_request", "o/b#2"),
                link("issue", "o/b#3"),
            ],
        );
        let graph = [
            bare.clone(),
            parent.clone(),
            done(item(4, None, vec![link("pull_request", "o/a#1")])),
            item(5, None, vec![link("issue", "O/A#2")]),
            many.clone(),
            item(6, None, vec![link("session", "o/b#9")]),
        ];
        assert_eq!(item_repos(&bare, &graph), ["o/a"]);

        // An even split gives none.
        let split = [
            bare.clone(),
            parent.clone(),
            item(4, None, vec![link("issue", "o/a#1")]),
            many.clone(),
        ];
        assert!(item_repos(&bare, &split).is_empty());
        assert!(item_repos(&bare, std::slice::from_ref(&bare)).is_empty());

        // The item's own links, then its ancestors', come before the graph's.
        let own = item(1, Some(2), vec![link("issue", "o/b#4")]);
        assert_eq!(item_repos(&own, &graph), ["o/b"]);
        let linked_parent = item(2, None, vec![link("issue", "o/c#1")]);
        let graph = [
            bare.clone(),
            linked_parent,
            item(4, None, vec![link("issue", "o/a#1")]),
            item(5, None, vec![link("issue", "o/a#2")]),
        ];
        assert_eq!(item_repos(&bare, &graph), ["o/c"]);
    }

    #[test]
    fn a_work_items_repository_comes_from_what_it_links() {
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
        let suggested = matched(draft, Some(&for_item(&text)), &repos(), OFFERED);
        assert_eq!(suggested["repo"], "bo0tzz/sloppod");
        assert_eq!(suggested["repo_from"], "work_item");
        // One the draft names comes first, and says so.
        let named = matched(
            "Do it in dotfiles",
            Some(&for_item(&text)),
            &repos(),
            OFFERED,
        );
        assert_eq!(named["repo"], "bo0tzz/dotfiles");
        assert_eq!(named["repo_from"], "message");

        // An item that links nothing is about its nearest ancestor's repository that links one, past one that doesn't.
        let parent = item(2, Some(3), vec![]);
        let grandparent = item(3, None, vec![link("issue", "bo0tzz/dotfiles#4")]);
        let bare = item(4, Some(2), vec![]);
        let graph = [linked.clone(), parent.clone(), grandparent, bare.clone()];
        let text = with_item(&bare, &graph);
        let suggested = matched("Go.", Some(&for_item(&text)), &repos(), OFFERED);
        assert_eq!(suggested["repo"], "bo0tzz/dotfiles");
        assert_eq!(suggested["repo_from"], "work_item");

        // With none up the tree, the one most of the graph links; none on a tie.
        let unparented = item(5, None, vec![]);
        let one = [linked.clone(), parent.clone(), unparented.clone()];
        let text = with_item(&unparented, &one);
        let suggested = matched("Go.", Some(&for_item(&text)), &repos(), OFFERED);
        assert_eq!(suggested["repo"], "bo0tzz/sloppod");
        assert_eq!(suggested["repo_from"], "work_item");
        let text = with_item(&unparented, &graph);
        let suggested = matched("Go.", Some(&for_item(&text)), &repos(), OFFERED);
        assert_eq!(suggested["repo"], Value::Null);
        assert_eq!(suggested["repo_from"], Value::Null);
    }

    #[test]
    fn a_work_items_repository_only_a_token_reaches_comes_with_the_token_its_graphs_autopilot_grants_it_with()
     {
        let tok = Uuid::from_u128(7).to_string();
        let grant = |repo: &str, credential: Option<&str>, params: Value| StartingGrant {
            capability: capability::REPO.into(),
            params: {
                let mut params = params;
                params["repo"] = json!(repo);
                params
            },
            credential: credential.map(Into::into),
        };
        let settings = vec![
            grant(
                "bo0tzz/aur-operator",
                Some(tok.as_str()),
                json!({"branches": "named"}),
            ),
            grant("bo0tzz/other", Some(tok.as_str()), json!({})),
            grant("bo0tzz/dotfiles", None, json!({})),
            StartingGrant {
                capability: capability::WEB_READ.into(),
                params: Value::Null,
                credential: None,
            },
        ];
        let linked = item(1, None, vec![link("issue", "BO0TZZ/aur-operator#1")]);
        let wanted = item_repos(&linked, &[]);
        let reaching = token(7, "bo0tzz", &["bo0tzz/aur-operator", "bo0tzz/other"]);
        assert!(
            by_token(
                settings.clone(),
                &wanted,
                &[token(8, "bo0tzz", &["bo0tzz/aur-operator"])]
            )
            .is_empty(),
            "not with a token the owner no longer has"
        );
        assert!(
            by_token(
                settings.clone(),
                &wanted,
                &[token(7, "bo0tzz", &["bo0tzz/other"])]
            )
            .is_empty(),
            "not with a token that no longer reaches it, so the App's match stands"
        );
        let by_token = by_token(settings, &wanted, &[reaching]);
        assert_eq!(
            by_token.len(),
            1,
            "only the item's repositories, granted with a token"
        );
        let about = ForItem {
            text: with_item(&linked, &[]),
            by_token,
        };

        let suggested = matched("Go.", Some(&about), &repos(), OFFERED);
        assert_eq!(suggested["repo"], "bo0tzz/aur-operator");
        assert_eq!(suggested["repo_from"], "work_item");
        assert_eq!(suggested["credential"], tok.as_str());
        assert_eq!(suggested["branches"], "named");

        // The App's listing failing doesn't hold it up, since the token reaches it.
        assert_eq!(
            matched("Go.", Some(&about), &[], OFFERED)["credential"],
            tok.as_str()
        );

        // A repository the message names is the user's, through the App, not the graph's token.
        let named = matched("Do it in dotfiles", Some(&about), &repos(), OFFERED);
        assert_eq!(named["repo"], "bo0tzz/dotfiles");
        assert_eq!(named.get("credential"), None);

        // Without the graph's grant, a repository the App doesn't reach isn't suggested.
        let bare = matched("Go.", Some(&for_item(&about.text)), &repos(), OFFERED);
        assert_eq!(bare["repo"], Value::Null);

        // An item about one repository of each kind keeps the App's, as before, rather than finding two.
        let both = item(
            2,
            None,
            vec![
                link("issue", "bo0tzz/aur-operator#2"),
                link("issue", "bo0tzz/sloppod#3"),
            ],
        );
        let about = ForItem {
            text: with_item(&both, &[]),
            by_token: about.by_token,
        };
        let suggested = matched("Update dependencies", Some(&about), &repos(), OFFERED);
        assert_eq!(suggested["repo"], "bo0tzz/sloppod");
        assert_eq!(suggested.get("credential"), None);

        // Only a grant of named branches carries its branches.
        let session = ForItem {
            text: with_item(&linked, &[]),
            by_token: vec![grant(
                "bo0tzz/aur-operator",
                Some(tok.as_str()),
                json!({"branches": "session"}),
            )],
        };
        assert_eq!(
            matched("Go.", Some(&session), &repos(), OFFERED).get("branches"),
            None
        );
    }

    #[test]
    fn a_suggestion_starts_from_the_defaults_and_only_adds() {
        // Nothing named: everything on by default, never fewer (codex is chosen, never suggested).
        let plain = matched("What's a monad?", None, &repos(), OFFERED);
        assert_eq!(plain["repo"], Value::Null);
        assert_eq!(
            plain["capabilities"],
            json!(["github", "packages", "web:read"])
        );
        assert_eq!(plain["offered"], json!(OFFERED));

        // A repository the message names is added, as GitHub spells it; the defaults stay.
        let named = matched(
            "the CI cache in BO0TZZ/sloppod is broken",
            None,
            &repos(),
            OFFERED,
        );
        assert_eq!(named["repo"], "bo0tzz/sloppod");
        assert_eq!(named["repo_from"], "message");
        assert_eq!(
            named["capabilities"],
            json!(["github", "packages", "web:read"])
        );

        // One the GitHub App doesn't reach isn't.
        assert_eq!(
            matched("tidy up evil/repo", None, &repos(), OFFERED)["repo"],
            Value::Null
        );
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
            webhook_secret: None,
        }
    }

    fn forgejo(id: u128, account: &str, repositories: &[&str]) -> CredentialRow {
        CredentialRow {
            kind: crate::credentials::FORGEJO.into(),
            config: json!({
                "host": "git.example.com", "login": "helper", "account": account, "repositories": repositories,
                "writable": repositories, "more_repositories": false, "listed": true,
            }),
            ..token(id, "helper", &[])
        }
    }

    fn through_app(repo: &str) -> Access {
        Access {
            repo: repo.into(),
            token: None,
        }
    }

    #[test]
    fn a_repository_on_a_forgejo_is_only_what_its_whole_name_says() {
        let both = ["o/r".to_owned(), "git.example.com/o/r".to_owned()];
        let hosted = Some("git.example.com/o/r".to_owned());
        for prompt in [
            "fix git.example.com/o/r",
            "see https://git.example.com/o/r/pulls/3",
            "clone https://Git.Example.com/O/R.git",
        ] {
            assert_eq!(derive_repo(prompt, &both), hosted, "{prompt}");
        }
        for prompt in ["fix o/r", "see https://github.com/o/r/pull/3"] {
            assert_eq!(
                derive_repo(prompt, &both).as_deref(),
                Some("o/r"),
                "{prompt}"
            );
        }
        assert_eq!(derive_repo("fix r", &both), None, "either's");
        // Another repository on that host isn't GitHub's of the same name.
        let other = ["o/r".to_owned(), "git.example.com/o/other".to_owned()];
        assert_eq!(derive_repo("see https://git.example.com/o/r", &other), None);
    }

    #[test]
    fn a_starting_set_acts_on_a_forgejo_with_the_token_it_names() {
        let tokens = [
            token(1, "bo0tzz", &["o/r"]),
            forgejo(3, "bot", &["git.example.com/o/r"]),
            forgejo(4, "personal", &["git.example.com/o/mine"]),
        ];
        let build =
            |wanted: &[StartingGrant]| build(wanted, OFFERED, &[], &tokens, &[], &[], Uuid::nil());
        let on = |repo: &str, credential| want("repo", json!({"repo": repo}), credential);

        let (grants, repo) = build(&[on("git.example.com/O/R", Some(3))]).unwrap();
        assert_eq!(repo.as_deref(), Some("git.example.com/o/r"));
        // No `github`, which it doesn't need.
        assert_eq!(grants.len(), 3);
        assert_eq!(grants[2].param("account"), Some("bot"));
        assert!(!grants[2].as_person());
        let (grants, _) = build(&[on("git.example.com/o/mine", Some(4))]).unwrap();
        assert!(grants[2].as_person());
        let (grants, _) =
            build(&[on("git.example.com/o/mine", Some(4)), on("o/r", Some(1))]).unwrap();
        assert_eq!(grants[4].capability, capability::GITHUB);

        for (wanted, why) in [
            // A person's token is never picked for them.
            (on("git.example.com/o/mine", None), "none of your bots'"),
            // One host's token isn't another's, nor GitHub's.
            (on("git.other.com/o/r", Some(3)), "doesn't reach"),
            (on("o/r", Some(3)), "doesn't reach"),
            (on("git.example.com/o/r", Some(1)), "doesn't reach"),
            (
                on("git.example.com/o/r", Some(9)),
                "one of your Forgejo tokens",
            ),
        ] {
            let refused = build(&[wanted]).unwrap_err();
            assert!(refused.contains(why), "{refused}");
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
            inbox_id: None,
            inbox_waiting: None,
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
            ["model", "docs", "repo", "victorialogs", "github"]
        );
        assert_eq!(grants[2].param("as"), Some("bo0tzz"));
        assert_eq!(
            grants[2].param("credential"),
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
            ["model", "docs", "repo", "packages", "github"]
        );
        assert_eq!(grants[2].param("credential"), None);

        // One of the owner's work graphs, at the level asked for, or `track`.
        let graph = Uuid::from_u128(7).to_string();
        let (grants, _) =
            build(&[want("work", json!({"graph": graph, "level": "plan"}), None)]).unwrap();
        assert_eq!(names(&grants), ["model", "docs", "work"]);
        assert_eq!(grants[2].param("name"), Some("sloppod"));
        assert_eq!(grants[2].param("level"), Some("plan"));
        let (grants, _) = build(&[want("work", json!({"graph": graph}), None)]).unwrap();
        assert_eq!(grants[2].param("level"), Some("track"));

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
            ["model", "docs", "github", "packages", "web:read"],
            "codex and sub-sessions only when chosen"
        );
        let codex = ["codex".to_owned()];
        assert_eq!(
            capabilities(grants(OFFERED, Some(&codex), None, id).unwrap()),
            ["model", "docs", "codex"]
        );
        // Starting sub-sessions is the user's to turn on (ADR 27, 2026-12-14).
        let spawn = ["subsessions".to_owned()];
        assert_eq!(
            capabilities(grants(OFFERED, Some(&spawn), None, id).unwrap()),
            ["model", "docs", "subsessions"]
        );
        // Model access and docs come whatever's chosen, even nothing.
        assert_eq!(
            capabilities(grants(OFFERED, Some(&[]), None, id).unwrap()),
            ["model", "docs"]
        );
        let packages = ["packages".to_owned()];
        assert_eq!(
            capabilities(grants(OFFERED, Some(&packages), None, id).unwrap()),
            ["model", "docs", "packages"]
        );
        // A repository needs GitHub, so it comes along.
        assert_eq!(
            capabilities(grants(OFFERED, Some(&packages), Some(&through_app("o/r")), id).unwrap()),
            ["model", "docs", "github", "packages", "repo"]
        );
        // One on a Forgejo doesn't, and is acted on as the bot that reaches it.
        let bots = Access {
            repo: "git.example.com/o/r".into(),
            token: Some(forgejo(3, "bot", &["git.example.com/o/r"])),
        };
        let hosted = grants(OFFERED, Some(&packages), Some(&bots), id).unwrap();
        assert_eq!(hosted[3].param("account"), Some("bot"));
        assert_eq!(hosted[3].param("as"), Some("helper"));
        assert_eq!(capabilities(hosted), ["model", "docs", "packages", "repo"]);
        let more = ["memory".to_owned()];
        assert!(grants(OFFERED, Some(&more), None, id).is_err());
    }
}
