//! What sloppod knows of each built-in capability, in one place (ADR 2): whether the owner can grant it mid-session,
//! what a new session starts with, what a sub-session keeps, and which credential it needs. The owner's
//! own capabilities are definitions (`definitions.rs`); this is the built-ins' side of the same picture, and a
//! built-in that's an MCP server is served like one of those.

use serde_json::Value;
use sloppod_contracts::forge::forge_of;
use sloppod_contracts::{Grant, NAMED_BRANCHES, READ_WRITE, SessionContext, capability, operation};

use crate::credential_kinds::{CHATGPT, CLAUDE, ENDPOINT};

/// Where a capability stands in a new session's starting set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Every session has it; it isn't chosen.
    Always,
    /// Offered, and on unless left out.
    Offered,
    /// Offered, but off unless chosen.
    Optional,
    /// Not in a starting set as such: it comes another way (a repository chosen, the owner's memini).
    Not,
}

#[derive(Debug)]
pub struct Builtin {
    pub name: &'static str,
    /// The owner can grant it from a session's grants list. Repositories have their own endpoint; memory needs a key
    /// minted when the pod is placed.
    pub grantable: bool,
    pub start: Start,
    /// A sub-session keeps it whatever it's narrowed to: its agent can't run without it.
    pub always_inherited: bool,
    /// A credential kind the owner needs before it's offered at all.
    pub needs: Option<&'static str>,
    /// What it's made of (ADR 2, 2026-10-29). The core reads a session's reach from its grants' parts, not from
    /// which capability they belong to.
    pub parts: &'static [Part],
}

/// One kind of part a capability is made of. The behaviour behind each stays code; which capability is made of
/// which is data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// An MCP server, served by the runtime at `/servers/<name>` to the sessions granted it, with no credential.
    Mcp(&'static str),
    /// Inference for the session's agent, with the owner's credential for its provider.
    Model(Provider),
    /// GitHub through tokens scoped to the session's repository grants, with push rules and proposals.
    Github,
    /// A memini key minted at placement, the runtime's proxy, and the agent's plugin.
    Memory,
    /// The deployment's package hosts, with any method and no credential.
    Egress,
    /// The one host its grant names (`host`), reached like the package hosts.
    Host,
    /// Any public host, through the session's listener, for `GET` and `HEAD` only and with no credential (ADR 11).
    Web,
    /// One of the owner's work graphs, through sloppod's MCP tools (ADR 30).
    Work,
    /// Starting sub-sessions of its own (ADR 27, #495).
    Spawn,
    /// Searching and reading the owner's other sessions' histories, on the repositories the session holds (#506).
    History,
    /// The Kubernetes API through a listener of the session's own, with a token attached outside the pod (ADR 11,
    /// 2026-12-10).
    Kube,
}

/// Whose models a model part reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// Claude, on one of the owner's Claude accounts.
    Anthropic,
    /// Codex's backend, on one of the owner's ChatGPT logins.
    ChatGpt,
    /// An Anthropic-compatible endpoint of the owner's (#461), reached through the runtime.
    Endpoint,
}

impl Provider {
    /// The kind of credential it's reached with.
    pub fn kind(self) -> &'static str {
        match self {
            Provider::Anthropic => CLAUDE,
            Provider::ChatGpt => CHATGPT,
            Provider::Endpoint => ENDPOINT,
        }
    }
}

pub const BUILTINS: &[Builtin] = &[
    Builtin {
        name: capability::MODEL,
        grantable: true,
        start: Start::Always,
        always_inherited: true,
        needs: None,
        parts: &[Part::Model(Provider::Anthropic)],
    },
    Builtin {
        name: capability::DOCS,
        grantable: true,
        start: Start::Always,
        always_inherited: false,
        needs: None,
        // Context7's hosted server (#195), used without an API key, so it's rate limited.
        parts: &[Part::Mcp("https://mcp.context7.com/mcp")],
    },
    Builtin {
        name: capability::GITHUB,
        grantable: true,
        start: Start::Offered,
        always_inherited: false,
        needs: None,
        parts: &[Part::Github],
    },
    Builtin {
        name: capability::PACKAGES,
        grantable: true,
        start: Start::Offered,
        always_inherited: false,
        needs: None,
        parts: &[Part::Egress],
    },
    Builtin {
        name: capability::HISTORY,
        // Offered and on unless left out; a sub-session only gets it when its parent passes it on (#506).
        grantable: true,
        start: Start::Offered,
        always_inherited: false,
        needs: None,
        parts: &[Part::History],
    },
    Builtin {
        name: capability::SUBSESSIONS,
        // Offered, but off unless the owner chooses it: starting sub-sessions is theirs to turn on for a session
        // (ADR 27, 2026-12-14). A sub-session gets it only when its parent passes it on (#495).
        grantable: true,
        start: Start::Optional,
        always_inherited: false,
        needs: None,
        parts: &[Part::Spawn],
    },
    Builtin {
        name: capability::WEB_READ,
        grantable: true,
        // On unless the owner leaves it out (ADR 2, 2026-12-22): a session asked about outside facts needs it, and
        // asking for it mid-turn is a delay agents skip by answering from memory.
        start: Start::Offered,
        // Passed on like `packages`, unless the parent leaves it out.
        always_inherited: false,
        needs: None,
        parts: &[Part::Web],
    },
    Builtin {
        name: capability::CODEX,
        grantable: true,
        // It spends the owner's ChatGPT quota, so a session has it only when they choose it.
        start: Start::Optional,
        always_inherited: true,
        needs: Some(CHATGPT),
        parts: &[Part::Model(Provider::ChatGpt)],
    },
    Builtin {
        name: capability::ENDPOINT,
        // It follows the session's model: chosen with it, never granted on its own (#461).
        grantable: false,
        start: Start::Not,
        // Not copied to a child as such: a child's endpoint grant follows its own model (ADR 27, 2026-11-07).
        always_inherited: false,
        needs: None,
        parts: &[Part::Model(Provider::Endpoint)],
    },
    Builtin {
        name: capability::REPO,
        grantable: false,
        start: Start::Not,
        always_inherited: false,
        needs: None,
        // No parts: a repository is a param of github, so a grant of repo alone doesn't reach GitHub. With a GitHub
        // part, a sub-session narrowed to just its repositories would gain the GitHub access it was narrowed out of.
        parts: &[],
    },
    Builtin {
        name: capability::BRANCH,
        // With its repository and branch, asked for by the session (`request_grant`) or given from the API.
        grantable: true,
        start: Start::Not,
        // Not passed on unless the parent names it: a child pushes branches named after its parent's.
        always_inherited: false,
        needs: None,
        // No parts, like `repo`: it widens what a repository grant pushes, and reaches nothing without one.
        parts: &[],
    },
    Builtin {
        name: capability::HOST,
        // With the host it names, asked for by the session (`request_grant`) or given from the API.
        grantable: true,
        start: Start::Not,
        // Passed on like `packages`, unless the parent leaves it out.
        always_inherited: false,
        needs: None,
        parts: &[Part::Host],
    },
    Builtin {
        name: capability::MEMORY,
        grantable: false,
        start: Start::Not,
        always_inherited: false,
        needs: None,
        parts: &[Part::Memory],
    },
    Builtin {
        name: capability::WORK,
        // With its graph and level, from the grants list.
        grantable: true,
        start: Start::Not,
        always_inherited: false,
        needs: None,
        parts: &[Part::Work],
    },
    Builtin {
        name: capability::KUBE,
        // Asked for with `request_grant` or given from the grants list, with its level and scope; never in a starting
        // set (ADR 2, 2026-12-10).
        grantable: true,
        start: Start::Not,
        always_inherited: false,
        needs: None,
        parts: &[Part::Kube],
    },
    Builtin {
        name: capability::NAMESPACE,
        // Asked for with `request_grant` or given from the grants list, with its quota; never in a starting set, like
        // `kube`, whose machinery it's made with (ADR 13, 2026-12-22).
        grantable: true,
        start: Start::Not,
        always_inherited: false,
        needs: None,
        parts: &[Part::Kube],
    },
];

pub fn builtin(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.name == name)
}

/// Names no definition of the owner's can take: the built-ins', and the agent's own MCP servers'.
pub fn reserved(name: &str) -> bool {
    builtin(name).is_some() || matches!(name, "sloppod" | "memini")
}

/// The URL of the MCP server a built-in is, if it's one.
pub fn mcp_url(name: &str) -> Option<&'static str> {
    builtin(name)?.parts.iter().find_map(|part| match part {
        Part::Mcp(url) => Some(*url),
        _ => None,
    })
}

/// Whether a capability has a part of this kind.
pub fn has_part(name: &str, kind: &Part) -> bool {
    builtin(name).is_some_and(|b| b.parts.contains(kind))
}

/// Whether a session holds a grant with a part of this kind.
pub fn holds(session: &SessionContext, kind: &Part) -> bool {
    grant_with(session, kind).is_some()
}

/// The session's first grant with a part of this kind, for its params.
pub fn grant_with<'a>(session: &'a SessionContext, kind: &Part) -> Option<&'a Grant> {
    session
        .grants
        .iter()
        .find(|grant| has_part(&grant.capability, kind))
}

/// Whether a session keeps a capability of its parent's, whatever it's narrowed to.
pub fn always_inherited(name: &str) -> bool {
    builtin(name).is_some_and(|b| b.always_inherited)
}

/// The kind of account a capability's grant names as its `credential` (ADR 29), filled in with the owner's default
/// when the grant is made: a Claude account for `model`, a ChatGPT login for `codex`. Repository grants name a
/// credential only when the owner picks one.
pub fn account_kind(name: &str) -> Option<&'static str> {
    builtin(name)?.parts.iter().find_map(|part| match part {
        Part::Model(provider) => Some(provider.kind()),
        _ => None,
    })
}

/// How long after its last use a grant of `name` given without an expiry runs out, if it does (ADR 11): `web:read`'s
/// a day, so a grant in use doesn't run out, and one forgotten does.
pub fn idle_expiry(name: &str) -> Option<chrono::TimeDelta> {
    (name == capability::WEB_READ).then(|| chrono::TimeDelta::days(1))
}

/// The built-ins every new session has.
pub fn always() -> impl Iterator<Item = &'static str> {
    BUILTINS
        .iter()
        .filter(|b| b.start == Start::Always)
        .map(|b| b.name)
}

/// The built-ins offered in a starting set, given which credential kinds the owner has.
pub fn offered(has: impl Fn(&str) -> bool) -> Vec<&'static str> {
    BUILTINS
        .iter()
        .filter(|b| matches!(b.start, Start::Offered | Start::Optional) && b.needs.is_none_or(&has))
        .map(|b| b.name)
        .collect()
}

/// Whether an offered built-in is on in a starting set unless the user leaves it out.
pub fn on_by_default(name: &str) -> bool {
    builtin(name).is_some_and(|b| b.start == Start::Offered)
}

/// What a grant lets a session do, in the words both its owner and its agent see.
pub fn describe(grant: &Grant) -> String {
    match grant.capability.as_str() {
        capability::MODEL => "Claude's API, with the first of the owner's Claude accounts this grant names.".into(),
        capability::GITHUB => "GitHub's API and git: reads of public repositories and the ones granted below, pushes to \
                     the session's branches and the branches granted it. Other writes go through proposals."
            .into(),
        capability::PACKAGES => "Package registries and tool downloads (crates.io, npm, PyPI, Go, GitHub releases, mise, \
                       public container and chart registries and others)."
            .into(),
        capability::WEB_READ => "Any public website or API, read only: `GET` and `HEAD` without a body, on ports 443 \
                   and 80, with no credential of sloppod's (your own headers pass). HTTPS goes through the pod's proxy \
                   (`HTTPS_PROXY`). Given without an expiry, runs out a day after it was last used."
            .into(),
        capability::CODEX => "Codex's API on chatgpt.com, with the first of the owner's ChatGPT logins this grant names.".into(),
        capability::ENDPOINT => "The inference API of the owner's model endpoint this grant names, which the session's model is on, through the runtime with its key; it follows the model.".into(),
        capability::DOCS => "Library documentation, searched by library and topic, through Context7's MCP server (the `docs` \
                   tools)."
            .into(),
        capability::SUBSESSIONS => "Start sub-sessions of its own (`spawn_session`), each with its own pod and at most \
                   this session's grants."
            .into(),
        capability::HISTORY => "Search and read the user's other sessions' histories (`sessions_search`, `sessions_read`), on the \
                   repositories this session holds. Its own history it can always read."
            .into(),
        capability::MEMORY => match grant.param("namespace") {
            Some(namespace) => format!("Long-term memory (memini), in the namespace {namespace}."),
            None => "Long-term memory (memini).".into(),
        },
        capability::REPO => {
            let repo = grant.param("repo").unwrap_or("?");
            let access = match (grant.param("access"), grant.param("branch")) {
                (Some(READ_WRITE), _) if grant.param("branches") == Some(NAMED_BRANCHES) => format!(
                    "{repo}: read, and push the branches granted to the session, each named by it and approved by a \
                     person; never one under `sloppod/`"
                ),
                (Some(READ_WRITE), Some(branch)) => format!(
                    "{repo}: read, and push the session branch `{branch}` and branches named after it"
                ),
                _ => format!("{repo}: read only"),
            };
            let limited = grant
                .params
                .get("operations")
                .and_then(Value::as_array)
                .is_some_and(|ops| !ops.iter().any(|o| o == operation::PROPOSE));
            let forge = forge_of(repo);
            match grant.param("as") {
                Some(login) if !grant.as_person() => {
                    format!("{access}, as {login} (a bot's {forge} token).")
                }
                Some(login) if limited => format!(
                    "{access}, as {login} (the user's own {forge} token, inherited from the parent session for reading \
                     and pushing only: proposals there are the parent's)."
                ),
                Some(login) => format!("{access}, as {login} (the user's own {forge} token)."),
                None => format!("{access}."),
            }
        }
        capability::BRANCH => {
            let (repo, branch) = (
                grant.param("repo").unwrap_or("?"),
                grant.param("branch").unwrap_or("?"),
            );
            let pull = match grant.params["pull"].as_u64() {
                Some(number) => format!(
                    ", the head of pull request {repo}#{number} \"{}\" by {} ({})",
                    grant.param("title").unwrap_or_default(),
                    grant.param("author").unwrap_or("?"),
                    grant.param("url").unwrap_or_default(),
                ),
                None => String::new(),
            };
            let force = if grant.params["force"].as_bool() == Some(true) {
                "including force-pushes: it can rewrite this branch's history"
            } else {
                "fast-forwards only: a push that would rewrite its history is refused"
            };
            let exists = match grant.params["exists"].as_bool() {
                Some(true) if pull.is_empty() => ", a branch that exists already",
                Some(false) => ", a new branch",
                _ => "",
            };
            format!("{repo}: push the branch `{branch}`{pull}{exists}, {force}.")
        }
        capability::HOST => format!(
            "{}, on ports 443 and 80, with any method and without credentials.",
            grant.param("host").unwrap_or("?")
        ),
        capability::WORK => format!(
            "The work graph {} ({}): {}.",
            grant.param("name").unwrap_or("?"),
            grant.param("graph").unwrap_or("?"),
            match grant.param("level") {
                Some("plan") => "read it, track work in it, and propose plan changes (ranking, reparenting, dropping)",
                Some("track") => "read it and track work in it: add items and edges, link work, move items between open, active and done",
                _ => "read it",
            }
        ),
        capability::KUBE => crate::kube_access::describe(&grant.params),
        capability::NAMESPACE => crate::namespaces::describe(&grant.params),
        // A capability the owner defined says what it is itself.
        other => match grant.param("description") {
            Some(description) => description.to_owned(),
            None => format!("{other}."),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_ins_say_where_they_stand() {
        // What each is made of: only packages reaches hosts directly, and docs is an MCP server.
        assert!(has_part("packages", &Part::Egress) && !has_part("github", &Part::Egress));
        let (claude, chatgpt) = (
            Part::Model(Provider::Anthropic),
            Part::Model(Provider::ChatGpt),
        );
        assert!(has_part("model", &claude) && !has_part("model", &chatgpt));
        assert!(has_part("codex", &chatgpt) && !has_part("codex", &claude));
        assert!(has_part("github", &Part::Github) && has_part("memory", &Part::Memory));
        // A repository is github's param, not GitHub access of its own.
        assert!(builtin("repo").unwrap().parts.is_empty());
        let session = |grants: &[&str]| SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants: grants
                .iter()
                .map(|name| sloppod_contracts::Grant::new(name, serde_json::json!({})))
                .collect(),
            role: Default::default(),
        };
        assert_eq!(account_kind("model"), Some(CLAUDE));
        assert_eq!(account_kind("codex"), Some(CHATGPT));
        assert_eq!(account_kind("repo"), None);
        assert!(holds(&session(&["docs", "github"]), &Part::Github));
        assert!(!holds(&session(&["repo", "model"]), &Part::Github));
        assert!(!holds(&session(&["model"]), &chatgpt));
        assert_eq!(mcp_url("docs"), Some("https://mcp.context7.com/mcp"));
        assert_eq!(mcp_url("github"), None);
        assert_eq!(always().collect::<Vec<_>>(), ["model", "docs"]);
        // Starting sub-sessions is offered but off unless chosen (ADR 27, 2026-12-14); a sub-session only gets it when
        // its parent allows it (#495).
        assert!(has_part("subsessions", &Part::Spawn));
        assert!(!always_inherited("subsessions") && !on_by_default("subsessions"));
        assert_eq!(
            offered(|_| false),
            ["github", "packages", "history", "subsessions", "web:read"]
        );
        assert!(on_by_default("web:read") && builtin("web:read").unwrap().grantable);
        assert!(has_part("web:read", &Part::Web) && !has_part("packages", &Part::Web));
        assert_eq!(
            offered(|kind| kind == CHATGPT),
            [
                "github",
                "packages",
                "history",
                "subsessions",
                "web:read",
                "codex"
            ]
        );
        assert!(builtin("packages").unwrap().grantable);
        assert!(!builtin("repo").unwrap().grantable && !builtin("memory").unwrap().grantable);
        assert!(
            always_inherited("model") && always_inherited("codex") && !always_inherited("github")
        );
        assert_eq!(mcp_url("docs"), Some("https://mcp.context7.com/mcp"));
        assert!(mcp_url("github").is_none() && mcp_url("victorialogs").is_none());
        assert!(
            reserved("docs")
                && reserved("sloppod")
                && reserved("memini")
                && !reserved("victorialogs")
        );
    }
}
