//! What each grant lets a session do, in the words both its owner and its agent see.

use serde_json::{Value, json};
use sloppod_contracts::capability;
use sloppod_contracts::forge::{forge_of, is_hosted};
use sloppod_contracts::{Grant, READ_ONLY, READ_WRITE};

/// The built-ins the owner can grant a session mid-session from its grants list (`capabilities::BUILTINS`).
pub fn grantable(capability: &str) -> bool {
    crate::capabilities::builtin(capability).is_some_and(|b| b.grantable)
}

/// A narrower version of a grant, if it has one: a repository the session can push to becomes read only.
pub fn narrowed(grant: &Grant) -> Option<Value> {
    if grant.capability != capability::REPO || grant.param("access") != Some(READ_WRITE) {
        return None;
    }
    let mut params = grant.params.clone();
    let fields = params.as_object_mut()?;
    fields.insert("access".into(), json!(READ_ONLY));
    fields.remove("branch");
    Some(params)
}

/// The accounts the owner gives a model grant, in order, checked (ADR 29): at least one, each one of theirs of the
/// grant's kind, none twice. The first is the one it uses; putting another first is ADR 20's account switch.
pub async fn accounts_given(
    credentials: &crate::credentials::Credentials,
    owner: &str,
    grant: &Grant,
    ids: &[String],
) -> sqlx::Result<Result<Vec<crate::credentials::CredentialRow>, String>> {
    let Some(kind) = crate::capabilities::account_kind(&grant.capability) else {
        return Ok(Err(format!(
            "a {} grant doesn't name accounts",
            grant.capability
        )));
    };
    // Its endpoint is the model's: another one is another model, which the session moves onto as a whole (#461).
    if grant.capability == sloppod_contracts::capability::ENDPOINT {
        return Ok(Err(
            "an endpoint grant follows the session's model; choose another model in the session's model selector instead"
                .into(),
        ));
    }
    if ids.is_empty() {
        return Ok(Err("a model grant names at least one account".into()));
    }
    let mut accounts: Vec<crate::credentials::CredentialRow> = Vec::new();
    for id in ids {
        let Some(account) = credentials.owned(owner, kind, id).await? else {
            return Ok(Err(format!("{id} isn't one of your {kind} credentials")));
        };
        if accounts.iter().any(|a| a.id == account.id) {
            return Ok(Err(format!("{} is in the list twice", account.name)));
        }
        accounts.push(account);
    }
    Ok(Ok(accounts))
}

pub use crate::capabilities::describe;

/// A grant a session can be given, checked by [`to_give`].
pub struct Giving {
    pub grant: Grant,
    /// The session holds a `work` grant of the same graph at a lower level, which this one would raise.
    pub raises: bool,
}

/// Why a grant can't be given.
pub enum Refusal {
    /// It isn't a built-in the owner can grant here, or one of their definitions.
    NotGrantable(String),
    /// Its params don't name one, e.g. a graph that isn't the owner's.
    Invalid(String),
    /// The session holds it already.
    Held(String),
}

/// What granting `capability` with `params` would give a session of `owner`'s, checked the same way whoever asks: the
/// owner from its grants list, or the session itself with `request_grant`. It's a built-in the owner can grant, a
/// `work` grant of one of their graphs at a level, or one of their own definitions (`defined`, when it's been found
/// already). Held already is refused: for `work`, at that level or higher. A `host` is checked by [`direct_host`]
/// against `reserved`, the hosts a request policy handles.
#[allow(clippy::too_many_arguments)]
pub async fn to_give(
    db: &sqlx::PgPool,
    owner: &str,
    session: &sloppod_contracts::SessionContext,
    capability: &str,
    params: &Value,
    defined: Option<crate::definitions::Definition>,
    reserved: &[String],
    kube: &sloppod_base::kube_access::KubeAccess,
) -> anyhow::Result<Result<Giving, Refusal>> {
    let defined = match defined {
        Some(definition) => Some(definition),
        // A built-in is never an owner's definition, whatever they named one before it was built in.
        None if crate::capabilities::builtin(capability).is_some() => None,
        None => crate::definitions::named(db, owner, capability).await?,
    };
    let capability = defined.as_ref().map_or(capability, |d| d.name.as_str());
    if !grantable(capability) && defined.is_none() {
        return Ok(Err(Refusal::NotGrantable(format!(
            "{capability} can't be granted here; repositories are added with POST /sessions/{{id}}/repos"
        ))));
    }
    let grant = match (&defined, capability) {
        (Some(definition), _) => crate::definitions::grant(definition),
        (None, capability::WORK) => match crate::work::agent::grant(db, owner, params).await {
            Ok(grant) => grant,
            Err(why) => return Ok(Err(Refusal::Invalid(why))),
        },
        (None, capability::BRANCH) => match branch_grant(session, params) {
            Ok(grant) => grant,
            Err(why) => return Ok(Err(Refusal::Invalid(why))),
        },
        (None, capability::KUBE) => match kube.check(params).await {
            Ok(checked) => checked.grant,
            Err(why) => return Ok(Err(Refusal::Invalid(why))),
        },
        (None, capability::NAMESPACE) => {
            let held = session
                .grants
                .iter()
                .find(|g| g.capability == capability::NAMESPACE)
                .map(|g| &g.params);
            match sloppod_base::namespaces::check(
                kube.settings.own.as_ref(),
                &session.session_id,
                params,
                held,
            ) {
                Ok(grant) => grant,
                Err(why) => return Ok(Err(Refusal::Invalid(why))),
            }
        }
        (None, capability::HOST) => {
            match direct_host(params["host"].as_str().unwrap_or_default(), reserved) {
                Ok(host) => Grant::new(capability::HOST, json!({"host": host})),
                Err(why) => return Ok(Err(Refusal::Invalid(why))),
            }
        }
        (None, _) => Grant::new(capability, json!({})),
    };
    let mut raises = false;
    if capability == capability::WORK {
        let level = |g: &Grant| g.param("level").and_then(crate::work::agent::Level::parse);
        // A session holds a work grant per graph.
        if let Some(held) = session
            .grants
            .iter()
            .find(|g| g.capability == capability && g.param("graph") == grant.param("graph"))
        {
            if level(held) >= level(&grant) {
                return Ok(Err(Refusal::Held(format!(
                    "the session already has {capability} on {} at {}",
                    grant.param("name").unwrap_or("that graph"),
                    held.param("level").unwrap_or("some level")
                ))));
            }
            raises = true;
        }
    } else if capability == capability::BRANCH {
        let (repo, branch) = (
            grant.param("repo").unwrap_or_default(),
            grant.param("branch").unwrap_or_default(),
        );
        // Where sessions name their branches, a branch is one session's: two pushing it would undo each other. A session
        // on its session branch there is kept off one too.
        if let Ok(id) = session.session_id.parse()
            && let Some(holder) =
                crate::db::branch_holder(db, id, repo, branch, session.names_branches(repo)).await?
        {
            return Ok(Err(Refusal::Invalid(format!(
                "`{branch}` on {repo} is held by another session ({holder}); pick another name"
            ))));
        }
        if let Some(held) = sloppod_github::names::granted_branch(session, repo, branch) {
            if held.params["force"].as_bool() == Some(true)
                || grant.params["force"].as_bool() != Some(true)
            {
                return Ok(Err(Refusal::Held(format!(
                    "the session already has `{branch}` on {repo}"
                ))));
            }
            raises = true;
        }
    } else if capability == capability::HOST {
        let host = grant.param("host").unwrap_or_default();
        if session
            .grants
            .iter()
            .any(|g| g.capability == capability::HOST && g.param("host") == Some(host))
        {
            return Ok(Err(Refusal::Held(format!(
                "the session already reaches {host} directly"
            ))));
        }
    } else if capability == capability::NAMESPACE {
        // A session has one namespace of its own; asking again with another quota raises (or lowers) the grant it holds
        // in place (ADR 13, 2026-12-22).
        if let Some(held) = session.grants.iter().find(|g| g.capability == capability) {
            if held.params["quota"] == grant.params["quota"] {
                return Ok(Err(Refusal::Held(
                    "the session already has its namespace, with that quota".into(),
                )));
            }
            raises = true;
        }
    } else if capability == capability::KUBE {
        // A session holds as many as it needs, at different levels or in different places, but not the same one twice;
        // one suspended since its level changed is asked for again.
        let same = |g: &Grant| {
            ["level", "namespaces", "cluster", "rules"]
                .iter()
                .all(|key| g.params.get(*key) == grant.params.get(*key))
        };
        if session
            .grants
            .iter()
            .any(|g| g.capability == capability::KUBE && same(g) && kube.as_approved(&g.params))
        {
            return Ok(Err(Refusal::Held(
                "the session already has that Kubernetes access".into(),
            )));
        }
    } else if session.has(capability) {
        return Ok(Err(Refusal::Held(format!(
            "the session already has {capability}"
        ))));
    }
    Ok(Ok(Giving { grant, raises }))
}

/// The `branch` grant `params` ask for (ADR 2, 2026-12-09): a branch other than the session's own, on a repository it
/// can push to, named as [`sloppod_github::names::is_branch_name`] allows, and whether force-push comes with it. An
/// open pull request it was asked for as (`pull`, with its `title`, `author` and `url`) has been resolved to its head
/// branch already, by whoever asked: the session's request does that with GitHub.
pub fn branch_grant(
    session: &sloppod_contracts::SessionContext,
    params: &Value,
) -> Result<Grant, String> {
    use sloppod_github::names::{SESSION_PREFIX, is_branch_name, is_session_branch};

    let wanted = params["repo"].as_str().unwrap_or_default();
    let Some(own) = session.writable_repo_for(wanted) else {
        return Err(format!(
            "`repo` is a repository this session can push to, and it can't push to {wanted:?}; ask for write access \
             to it first"
        ));
    };
    let branch = params["branch"].as_str().unwrap_or_default();
    if !is_branch_name(branch) {
        return Err(
            "`branch` is a branch's name: letters, digits, `.`, `_` and `-`, in parts separated by `/`, not under `refs/`".into(),
        );
    }
    match own.branch {
        Some(own) if is_session_branch(own, branch) => {
            return Err(format!(
                "`{branch}` is one of this session's own branches, which it can push already"
            ));
        }
        None if branch.starts_with(SESSION_PREFIX) => {
            return Err(format!(
                "on {} this session names its own branches, and none is pushed under `{SESSION_PREFIX}` there",
                own.repo
            ));
        }
        _ => {}
    }
    let force = match &params["force"] {
        Value::Null => false,
        Value::Bool(force) => *force,
        _ => return Err("`force` is true or false".into()),
    };
    let mut granted = json!({"repo": own.repo, "branch": branch, "force": force});
    if let Some(pull) = params["pull"].as_u64() {
        granted["pull"] = json!(pull);
        for field in ["title", "author", "url"] {
            if let Some(text) = params[field].as_str() {
                granted[field] = json!(text);
            }
        }
    }
    // Where the session names its branches, whether the branch was there when it asked, which the runtime looked up:
    // one that wasn't is the session's own work (`names::is_own_branch`).
    if let Some(exists) = params["exists"].as_bool() {
        granted["exists"] = json!(exists);
    }
    Ok(Grant::new(capability::BRANCH, granted))
}

/// A grant just given, for its agent: what it is, and when it can use it.
pub fn granted(grant: &Grant) -> String {
    // An agent gets its MCP servers when its session starts, so it's restarted for a server granted now.
    let later = if crate::definitions::serves(grant) {
        " Its MCP server reaches you once your turn ends, if one is running: your agent is restarted in place then, carrying on with this conversation, and you get a turn once it's there."
    } else {
        ""
    };
    format!("{}: {}{later}", grant.capability, describe(grant))
}

/// Whether a session may ask for a capability with `request_grant`: what the owner can grant it, but not `model`,
/// which follows the session's model like `endpoint` does. Repositories have `request_repository`.
pub fn requestable(capability: &str) -> bool {
    grantable(capability) && capability != capability::MODEL
}

/// What a session lacks and could ask for with `request_grant`, a line each with what it reaches, for `list_grants`:
/// the built-ins it can ask for (those needing a credential only when the owner has one), the owner's work graphs it
/// doesn't hold at the highest level, and the owner's own capabilities.
pub async fn requestable_lines(
    db: &sqlx::PgPool,
    credentials: &crate::credentials::Credentials,
    direct_hosts: &[String],
    kube: &sloppod_base::kube_access::KubeAccess,
    session: &sloppod_contracts::SessionContext,
) -> anyhow::Result<Vec<String>> {
    use crate::work::agent::Level;
    let kinds: Vec<String> = credentials
        .list(&session.owner)
        .await?
        .into_iter()
        .map(|c| c.kind)
        .collect();
    let mut lines = Vec::new();
    for builtin in crate::capabilities::BUILTINS {
        let name = builtin.name;
        if !requestable(name)
            || name == capability::WORK
            || name == capability::BRANCH
            || name == capability::HOST
            || name == capability::KUBE
            || name == capability::NAMESPACE
            || session.has(name)
            || builtin
                .needs
                .is_some_and(|kind| !kinds.iter().any(|k| k == kind))
        {
            continue;
        }
        let reaches = match name {
            capability::PACKAGES => format!(
                "These hosts, reached directly: {}.",
                direct_hosts.join(", ")
            ),
            _ => describe(&Grant::new(name, json!({}))),
        };
        lines.push(format!("- {name}: {reaches}"));
    }
    if session.writable_repo().is_some() {
        lines.push(format!(
            "- {}: push a branch other than your own on a repository you can push to (where you name your own branches, every branch you push), with params {{\"repo\", \"branch\"}}, or {{\"repo\", \"pull\": N}} for an open pull request's head; add \"force\": true only if you must rewrite its history (without it, only fast-forwards go through).",
            capability::BRANCH
        ));
    }
    lines.push(format!(
        "- {}: one host nothing above reaches (a private registry or forge, a chart repository), reached directly, with params {{\"host\": \"git.example.com\"}}; the user chooses whether it's for this session or all of theirs.",
        capability::HOST
    ));
    if let Some(line) = kube_line(kube).await {
        lines.push(line);
    }
    if let Some(line) = namespace_line(kube, session) {
        lines.push(line);
    }
    let held = crate::work::agent::granted(session);
    for graph in crate::work::list_graphs(db, &session.owner).await? {
        let level = held.iter().find(|(id, _)| *id == graph.id).map(|(_, l)| *l);
        if level == Some(Level::Plan) {
            continue;
        }
        let now = level.map_or(String::new(), |l| format!("; held at {}", l.as_str()));
        lines.push(format!(
            "- {}: the work graph {}, with params {{\"graph\": \"{}\", \"level\": \"read\" | \"track\" | \"plan\"}}{now}.",
            capability::WORK,
            graph.name,
            graph.id
        ));
    }
    for definition in crate::definitions::list(db, &session.owner).await? {
        if !session.has(&definition.name) {
            lines.push(format!("- {}: {}", definition.name, definition.description));
        }
    }
    Ok(lines)
}

/// The `kube` line of what a session can ask for: the levels it can be granted now, and where. None where the
/// deployment doesn't offer Kubernetes access.
async fn kube_line(kube: &sloppod_base::kube_access::KubeAccess) -> Option<String> {
    let settings = &kube.settings;
    if !settings.enabled() {
        return None;
    }
    let levels: Vec<String> = settings
        .levels
        .iter()
        .filter_map(|(name, role)| match kube.level(name)? {
            Ok(rules) if rules.writes => Some(format!("`{name}` ({role}, writes)")),
            Ok(_) => Some(format!("`{name}` ({role}, reads)")),
            Err(_) => None,
        })
        .collect();
    if levels.is_empty() {
        return None;
    }
    let namespaces = match kube.grantable_namespaces().await {
        Ok(namespaces) if !namespaces.is_empty() => namespaces.join(", "),
        Ok(_) => "none".to_owned(),
        Err(e) => {
            tracing::warn!(error = %e, "listing the namespaces a kube grant may name");
            "(couldn't be listed just now)".to_owned()
        }
    };
    let cluster = if settings.cluster {
        ", or {\"level\", \"cluster\": true} for the whole cluster"
    } else {
        ""
    };
    Some(format!(
        "- {}: the Kubernetes API through kubectl, with no token in the pod, at a level ({}) in namespaces from {namespaces}, with params {{\"level\", \"namespaces\": [...]}}{cluster}. Add \"rules\": [{{\"verbs\", \"apiGroups\", \"resources\", \"names\"?, \"namespaces\"?}}] to ask only for those requests under the level (e.g. `patch` `deployments` in `apps` named `web`; a subresource as `pods/exec`). Access that writes (exec, port-forward and proxy count) runs out within {} hours and a person approves each grant of it.",
        capability::KUBE,
        levels.join(", "),
        settings.max_write_hours,
    ))
}

/// The `namespace` line of what a session can ask for: its own namespace with a quota, or another quota for the one it
/// has (ADR 13, 2026-12-22). None where the deployment doesn't offer it.
fn namespace_line(
    kube: &sloppod_base::kube_access::KubeAccess,
    session: &sloppod_contracts::SessionContext,
) -> Option<String> {
    let own = kube.settings.own.as_ref()?;
    let held = session
        .grants
        .iter()
        .find(|g| g.capability == capability::NAMESPACE)
        .and_then(|g| sloppod_base::namespaces::quota(&g.params))
        .map_or(String::new(), |q| {
            format!(
                " You hold one with {}; ask again to change it in place.",
                q.words()
            )
        });
    Some(format!(
        "- {}: a Kubernetes namespace of your own for workloads such as a throwaway Postgres, reached with kubectl, with params {{\"quota\": {{\"cpu\", \"memory\", \"storage\", \"pods\"}}}} (each optional; by default {}, at most {}). It lives as long as the grant.{held}",
        capability::NAMESPACE,
        own.default.words(),
        own.max.words(),
    ))
}

/// Why a repository grant's identity can't reach its repository, if it can't (ADR 29): the GitHub App isn't installed
/// there, or the token it acts with, the user's or a bot's, doesn't list it. Said when the grant is made, rather than left to the first
/// push or proposal to find out. A lookup that fails says nothing.
pub async fn reach_warning(
    credentials: &crate::credentials::Credentials,
    owner: &str,
    grant: &Grant,
) -> Option<String> {
    if grant.capability != capability::REPO {
        return None;
    }
    let repo = grant.param("repo")?;
    let forge = forge_of(repo);
    match grant.param("credential") {
        Some(credential) => match credentials
            .repository_token_reaching(owner, credential, repo)
            .await
        {
            Ok(Some((_, Some(_)))) => None,
            Ok(Some((token, None))) => Some(format!(
                "the {} {} it acts with on {repo} doesn't reach it, so git and {forge}'s API there will be refused",
                token.token_words(),
                token.name
            )),
            Ok(None) => Some(format!(
                "the {forge} token it acts with on {repo} is gone, so git and {forge}'s API there will be refused"
            )),
            Err(_) => None,
        },
        None if is_hosted(repo) => Some(format!(
            "it names no token to act on {repo} with, so git and {forge}'s API there will be refused"
        )),
        None => match credentials.github(owner).await {
            Ok(app) => match app.installed_on(repo).await {
                Ok(false) => Some(format!(
                    "the GitHub App isn't installed on {repo}, so pushing and proposing there will fail, and so will \
                     reading it if it's private; the user can install the App there, or have the session act with one \
                     of their GitHub tokens"
                )),
                _ => None,
            },
            Err(_) => Some(format!(
                "the user has no GitHub App, so nothing on {repo} can be done as one"
            )),
        },
    }
}
/// A host someone asks a session to reach directly (a `host` grant, or one of the owner's hosts for all their
/// sessions), as it's stored: lowercase, without a trailing dot. One name, not a pattern, address, port or URL, and
/// none a request policy handles (`reserved`, e.g. GitHub's, which go through the authorizer with their credentials),
/// nor a name only the cluster or a local network answers.
pub fn direct_host(raw: &str, reserved: &[String]) -> Result<String, String> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return Err("name the `host`, e.g. git.example.com".into());
    }
    if host.contains(['/', ':', '@', '*', ' ']) {
        return Err(format!(
            "`host` is a host's name alone, e.g. git.example.com: not a URL, port or pattern ({raw:?})"
        ));
    }
    let labels: Vec<&str> = host.split('.').collect();
    let well_formed = host.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        });
    if !well_formed {
        return Err(format!(
            "{raw:?} isn't a host's name: labels of letters, digits and dashes, separated by dots"
        ));
    }
    if labels
        .last()
        .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!("{raw:?} is an address; name the host instead"));
    }
    if [
        "local",
        "localhost",
        "internal",
        "svc",
        "home",
        "lan",
        "arpa",
    ]
    .iter()
    .any(|private| labels.last() == Some(private))
        || host.ends_with(".cluster.local")
    {
        return Err(format!(
            "{host} is a name only a local network or the cluster answers, which sessions don't reach"
        ));
    }
    if is_reserved(reserved, &host) {
        return Err(format!(
            "{host} is never reached directly: it's the cluster's, or reached through a capability of its own, with \
             its credentials and rules (`list_grants` says which)"
        ));
    }
    Ok(host)
}

/// What no host reaches directly: the hosts the request policies handle (`policy_hosts`), and every name under the
/// cluster's domain, as `**.<domain>`.
pub fn reserved_hosts(policy_hosts: Vec<String>, cluster_domain: &str) -> Vec<String> {
    let mut reserved = policy_hosts;
    let domain = cluster_domain.trim_matches('.');
    if !domain.is_empty() {
        reserved.push(format!("**.{domain}"));
    }
    reserved
}

/// Whether `host` is one of `reserved`: a name exactly, or under the domain of a `**.` entry, or that domain itself.
fn is_reserved(reserved: &[String], host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    reserved.iter().any(|r| match r.strip_prefix("**.") {
        Some(domain) => {
            let domain = domain.to_ascii_lowercase();
            host == domain || host.ends_with(&format!(".{domain}"))
        }
        None => r.eq_ignore_ascii_case(&host),
    })
}

/// The hosts a session reaches directly (ADR 11): the built-in package hosts (`deployment`) when it holds a
/// grant with an egress part (`packages`), its owner's hosts for all their sessions (`owner`), and the host of each
/// of its `host` grants. None a request policy handles (`reserved`) is among them, whatever was stored: those go
/// through the authorizer.
pub fn direct_hosts(
    session: &sloppod_contracts::SessionContext,
    deployment: &[String],
    owner: &[String],
    reserved: &[String],
) -> Vec<String> {
    use crate::capabilities::{Part, holds};
    let packages = if holds(session, &Part::Egress) {
        deployment
    } else {
        &[]
    };
    let granted = session
        .grants
        .iter()
        .filter(|g| crate::capabilities::has_part(&g.capability, &Part::Host))
        .filter_map(|g| g.param("host"));
    let mut hosts: Vec<String> = Vec::new();
    for host in packages
        .iter()
        .map(String::as_str)
        .chain(owner.iter().map(String::as_str))
        .chain(granted)
    {
        if !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) && !is_reserved(reserved, host) {
            hosts.push(host.to_owned());
        }
    }
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_direct_host_is_one_public_name_no_policy_handles() {
        let reserved = reserved_hosts(vec!["api.github.com".to_owned()], "k8s.example.net");
        let host = |raw: &str| direct_host(raw, &reserved);
        assert_eq!(host(" Git.Sable.moe. ").as_deref(), Ok("git.sable.moe"));
        assert_eq!(
            host("forgejo.ellis.link").as_deref(),
            Ok("forgejo.ellis.link")
        );
        for refused in [
            "localhost",
            "example",
            "registry.local",
            "db.default.svc",
            "x.internal",
            "1.2.3.4",
            "[::1]",
            "example.com:8443",
            "*.example.com",
            "-bad.example.com",
            "under_score.example.com",
            "API.GitHub.com",
            "k8s.example.net",
            "sloppod.sloppod.svc.k8s.example.net",
        ] {
            assert!(host(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn only_a_writable_repository_narrows() {
        let rw = Grant::new(
            "repo",
            json!({"repo": "a/b", "access": "rw", "branch": "sloppod/1"}),
        );
        assert_eq!(narrowed(&rw), Some(json!({"repo": "a/b", "access": "ro"})));
        let ro = Grant::new("repo", json!({"repo": "a/b", "access": "ro"}));
        assert_eq!(narrowed(&ro), None);
        assert_eq!(narrowed(&Grant::new("github", json!({}))), None);
        assert!(grantable("packages") && !grantable("memory") && !grantable("repo"));
    }

    #[test]
    fn repo_grants_name_their_branch() {
        let rw = Grant::new(
            "repo",
            json!({"repo": "a/b", "access": "rw", "branch": "sloppod/1"}),
        );
        assert_eq!(
            describe(&rw),
            "a/b: read, and push the session branch `sloppod/1` and branches named after it."
        );
        let ro = Grant::new(capability::REPO, json!({"repo": "a/b", "access": "ro"}));
        assert_eq!(describe(&ro), "a/b: read only.");
    }
}
