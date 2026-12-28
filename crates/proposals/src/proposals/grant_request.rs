//! A session's request for a capability it lacks (ADR 2's grant requests, ADR 3): whatever its owner could grant it
//! from its grants list, checked the same way, and granted as asked once approved.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sloppod_contracts::forge::{PullState, is_hosted};
use sloppod_contracts::{
    Error, Grant, Manifest, ProposalKind, Result, SessionContext, ToolSpec, capability, same_repo,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::err;
use crate::credentials::Credentials;
use crate::db;
use crate::github::names::{pull_ref, pull_url};
use crate::grants::{self, Giving, Refusal};
use sloppod_base::kube_access::{self, KubeAccess};

pub const GRANT_REQUEST: &str = "sloppod.grant.request";

pub struct GrantRequest {
    db: PgPool,
    credentials: Arc<Credentials>,
    /// The hosts a request policy handles, which no `host` grant reaches directly.
    reserved: Vec<String>,
    /// The `kube` capability's levels and namespaces.
    kube: Arc<KubeAccess>,
}

impl GrantRequest {
    pub fn new(db: PgPool, credentials: Arc<Credentials>, reserved: Vec<String>) -> Self {
        Self {
            db,
            credentials,
            reserved,
            kube: KubeAccess::new(Default::default(), None),
        }
    }

    /// With the deployment's `kube` capability, which is off without it.
    pub fn with_kube(mut self, kube: Arc<KubeAccess>) -> Self {
        self.kube = kube;
        self
    }

    /// The grant a request asks for, checked against the session as it is now; one it holds already is refused.
    async fn giving(
        &self,
        session: &SessionContext,
        capability: &str,
        params: &Value,
    ) -> Result<Giving> {
        self.giving_or_held(session, capability, params)
            .await?
            .map_err(Error::new)
    }

    /// The grant a request asks for, checked against the session as it is now, or why the session holds it already.
    async fn giving_or_held(
        &self,
        session: &SessionContext,
        capability: &str,
        params: &Value,
    ) -> Result<std::result::Result<Giving, String>> {
        match grants::to_give(
            &self.db,
            &session.owner,
            session,
            capability,
            params,
            None,
            &self.reserved,
            &self.kube,
        )
        .await
        .map_err(err)?
        {
            Ok(giving) => Ok(Ok(giving)),
            Err(Refusal::Held(why)) => Ok(Err(why)),
            Err(Refusal::NotGrantable(_)) => Err(Error::new(format!(
                "there's no capability called {capability} to ask for; `list_grants` says what you can ask for"
            ))),
            Err(Refusal::Invalid(why)) => Err(Error::new(why)),
        }
    }

    /// Whether `owner` lets all their sessions reach `host` already.
    async fn owner_has(&self, owner: &str, host: &str) -> Result<bool> {
        Ok(db::owner_hosts(&self.db, owner)
            .await
            .map_err(err)?
            .iter()
            .any(|h| h.host == host))
    }

    /// Pull request `number` of `repo`, as the forge it's on has it.
    async fn pull_asked(
        &self,
        session: &SessionContext,
        repo: &str,
        number: u64,
    ) -> Result<PullAsked> {
        let unread = |e: String| {
            Error::new(format!(
                "couldn't read pull request {}: {e}",
                pull_ref(repo, number)
            ))
        };
        if is_hosted(repo) {
            let credential = session.repo_credential(repo);
            crate::github::record_credential(credential);
            let pull = self
                .credentials
                .forgejo_for(&session.owner, repo, credential)
                .await
                .map_err(err)?
                .pull(repo, number)
                .await
                .map_err(|e| unread(e.to_string()))?;
            return Ok(PullAsked {
                open: pull.state == PullState::Open,
                head_repo: pull.head_repo.unwrap_or_default(),
                branch: json!(pull.head),
                title: json!(pull.title),
                author: json!(pull.author),
            });
        }
        let app = super::github_for(&self.credentials, session, repo).await?;
        let pull = app
            .pull(repo, number)
            .await
            .map_err(|e| unread(e.to_string()))?;
        Ok(PullAsked {
            open: pull["state"] == "open",
            head_repo: pull["head"]["repo"]["full_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            branch: pull["head"]["ref"].clone(),
            title: pull["title"].clone(),
            author: pull["user"]["login"].clone(),
        })
    }

    /// What a request for a `branch` grant asks for, from what the session gave: a branch by name, or an open pull
    /// request whose head is on the repository itself, resolved to that branch with the pull request's title, author
    /// and link for whoever approves it. Nothing else the session passes is kept.
    async fn branch_asked(&self, session: &SessionContext, params: &Value) -> Result<Value> {
        let wanted = params["repo"].as_str().unwrap_or_default();
        let mut asked = json!({"repo": wanted, "force": params["force"]});
        match (&params["pull"], params["branch"].as_str()) {
            // A full ref is the branch it names; only here, where the session names one, never once it's stored.
            (Value::Null, Some(branch)) => {
                asked["branch"] = json!(branch.strip_prefix("refs/heads/").unwrap_or(branch))
            }
            (Value::Null, None) => {
                return Err(Error::new(
                    "name the `branch`, or an open pull request's number as `pull`",
                ));
            }
            (pull, None) => {
                let number = pull
                    .as_u64()
                    .ok_or_else(|| Error::new("`pull` is a pull request's number"))?;
                let Some(own) = session.writable_repo_for(wanted) else {
                    return Err(Error::new(format!(
                        "`repo` is a repository this session can push to, and it can't push to {wanted:?}"
                    )));
                };
                let pull = self.pull_asked(session, own.repo, number).await?;
                if !pull.open {
                    return Err(Error::new(format!(
                        "{} isn't open",
                        pull_ref(own.repo, number)
                    )));
                }
                let head = pull.head_repo.as_str();
                if !same_repo(head, own.repo) {
                    return Err(Error::new(format!(
                        "the head of {} is on {}, which this session can't push to",
                        pull_ref(own.repo, number),
                        if head.is_empty() {
                            "a repository that's gone"
                        } else {
                            head
                        }
                    )));
                }
                asked["branch"] = pull.branch;
                asked["pull"] = json!(number);
                asked["title"] = pull.title;
                asked["author"] = pull.author;
                asked["url"] = json!(pull_url(own.repo, number));
            }
            (_, Some(_)) => {
                return Err(Error::new(
                    "name the `branch` or the `pull` request, not both",
                ));
            }
        }
        // Where the session names its branches, whoever approves sees whether the branch is there already, and so
        // whether they'd let it push to existing work; one that isn't becomes the session's own. A raise to force-push
        // keeps what the grant it raises found, since by then the session has pushed the branch.
        if session.names_branches(wanted) {
            let branch = asked["branch"].as_str().unwrap_or_default().to_owned();
            let id: Uuid = session.session_id.parse().map_err(err)?;
            let held = db::live_branch_grant(&self.db, id, wanted, &branch)
                .await
                .map_err(err)?;
            asked["exists"] = match held {
                Some((_, held)) => json!(held["exists"] != false),
                None if asked["pull"].is_u64() => json!(true),
                None => {
                    let Some(own) = session.writable_repo_for(wanted) else {
                        return Err(Error::new(format!(
                            "`repo` is a repository this session can push to, and it can't push to {wanted:?}"
                        )));
                    };
                    let forge = super::forge_for(&self.credentials, session, own.repo).await?;
                    json!(forge.branch_exists(own.repo, &branch).await.map_err(|e| {
                        Error::new(format!("couldn't look `{branch}` up on {}: {e}", own.repo))
                    })?)
                }
            };
        }
        Ok(asked)
    }
}

/// What a `branch` request keeps of the pull request it names.
struct PullAsked {
    open: bool,
    /// The repository its head is on, by its whole name; empty when that's gone.
    head_repo: String,
    branch: Value,
    title: Value,
    author: Value,
}

/// When a request's grant runs out, if it does.
fn expires_at(payload: &Value) -> Option<DateTime<Utc>> {
    payload["expires_at"]
        .as_str()
        .and_then(|at| at.parse().ok())
}

#[async_trait]
impl ProposalKind for GrantRequest {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("sloppod")
    }

    fn kind(&self) -> String {
        GRANT_REQUEST.into()
    }

    /// The capability, so a standing approval naming it covers requests for it and nothing else.
    fn target(&self, payload: &Value) -> Option<String> {
        payload["capability"].as_str().map(str::to_owned)
    }

    /// A standing approval names the capability it approves: none covers every capability there is.
    fn standing_target(&self, target: Option<&str>) -> Result<()> {
        match target {
            None => Err(Error::new(
                "a standing approval of grant requests names the capability it approves as its target",
            )),
            Some(capability::BRANCH) => Err(Error::new(
                "a branch is granted only by a person, request by request: no standing approval covers `branch`",
            )),
            Some(_) => Ok(()),
        }
    }

    /// A branch, and with it the right to push to it or rewrite it, is granted by a person only (ADR 2, 2026-12-09),
    /// whatever standing approval there is.
    fn standing_approves(&self, payload: &Value) -> bool {
        match payload["capability"].as_str() {
            Some(capability::BRANCH) => false,
            // Kubernetes access that writes, or crosses one of sloppod's sensitive namespaces, is approved one grant at
            // a time, by a person who sees what it would get around (ADR 2, 2026-12-10).
            Some(capability::KUBE) => !kube_access::one_at_a_time(&payload["params"]),
            // A namespace of its own within the deployment's default quota may be standing; past it, a person sees the
            // amounts (ADR 13, 2026-12-22).
            Some(capability::NAMESPACE) => sloppod_base::namespaces::within_default(
                self.kube.settings.own.as_ref(),
                &payload["params"],
            ),
            _ => true,
        }
    }

    fn summary(&self, payload: &Value) -> String {
        let capability = payload["capability"].as_str().unwrap_or_default();
        let params = &payload["params"];
        if capability == capability::KUBE {
            let until = match expires_at(payload) {
                Some(at) => format!(" until {}", at.format("%Y-%m-%d %H:%M UTC")),
                None => String::new(),
            };
            return format!(
                "the grant of {capability}{until}: {}",
                kube_access::describe(params)
            );
        }
        if capability == capability::NAMESPACE {
            let quota = |params: &Value| {
                sloppod_base::namespaces::quota(params)
                    .map_or_else(|| "?".to_owned(), |q| q.words())
            };
            let held = match payload.get(HELD_QUOTA) {
                Some(held) => format!(" in place of {}", quota(&json!({"quota": held}))),
                None => String::new(),
            };
            return format!(
                "the grant of a namespace of its own ({}) with {}{held}",
                params["namespace"].as_str().unwrap_or_default(),
                quota(params)
            );
        }
        if capability == capability::HOST {
            let to = if payload[SCOPE] == OWNER_SCOPE {
                "all the user's sessions"
            } else {
                "this session"
            };
            let until = match expires_at(payload) {
                Some(at) => format!(" until {}", at.format("%Y-%m-%d %H:%M UTC")),
                None => String::new(),
            };
            return format!(
                "the grant of {capability} {} for {to}{until}",
                params["host"].as_str().unwrap_or_default()
            );
        }
        let on = match (
            params["name"].as_str(),
            params["level"].as_str(),
            params["branch"].as_str(),
        ) {
            (Some(graph), Some(level), _) => format!(" on {graph} at {level}"),
            (_, _, Some(branch)) => {
                let repo = params["repo"].as_str().unwrap_or_default();
                let pull = match params["pull"].as_u64() {
                    Some(number) => format!(", the head of {}", pull_ref(repo, number)),
                    None => String::new(),
                };
                let force = if params["force"].as_bool() == Some(true) {
                    ", with force-push"
                } else {
                    ""
                };
                let exists = match params["exists"].as_bool() {
                    Some(true) if pull.is_empty() => ", a branch that exists already",
                    Some(false) => ", a new branch",
                    _ => "",
                };
                format!(" `{branch}` on {repo}{pull}{exists}{force}")
            }
            _ => String::new(),
        };
        let until = match expires_at(payload) {
            Some(at) => format!(" until {}", at.format("%Y-%m-%d %H:%M UTC")),
            None => String::new(),
        };
        format!("the grant of {capability}{on}{until}")
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: "request_grant".into(),
            description: "Ask for a capability this session lacks, e.g. `packages` when a package registry's host \
                          doesn't resolve (a host that doesn't resolve is blocked), `host` for one host nothing else \
                          reaches, or `branch` to push to a branch that isn't yours, such as an open pull request's \
                          head. `list_grants` lists what you can \
                          ask for. A human reviews the request; you're told when it's decided, and once granted it \
                          works at once. For write access to a repository, use `request_repository`."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "capability": {"type": "string", "description": "The capability's name, as `list_grants` gives it"},
                    "params": {
                        "type": "object",
                        "description": "What the capability needs: for `work`, `{\"graph\": id, \"level\": \"read\" | \"track\" | \"plan\"}`; for `host`, `{\"host\": name}`; for `branch`, `{\"repo\", \"branch\"}` or `{\"repo\", \"pull\": N}` for an open pull request's head, with `\"force\": true` only to rewrite its history; for `kube`, as `list_grants` says",
                    },
                    "reason": {"type": "string", "description": "What you need it for, shown to the reviewer"},
                    "expires_in": {
                        "type": "number",
                        "description": "Hours until it runs out, from now; leave out for as long as the session runs",
                    },
                },
                "required": ["capability", "reason"],
            }),
        }
    }

    async fn prepare(&self, session: &SessionContext, arguments: Value) -> Result<Value> {
        let wanted = arguments["capability"].as_str().unwrap_or_default().trim();
        match wanted {
            "" => return Err(Error::new("name the `capability` you need")),
            capability::REPO => {
                return Err(Error::new(
                    "repositories aren't asked for with request_grant: use `request_repository` for write access \
                     to one; reading public repositories needs only `github`",
                ));
            }
            capability::MODEL | capability::ENDPOINT => {
                return Err(Error::new(format!(
                    "{wanted} follows the session's model, which the user chooses; it can't be asked for"
                )));
            }
            other
                if crate::capabilities::builtin(other).is_some() && !grants::requestable(other) =>
            {
                return Err(Error::new(format!("{other} can't be asked for")));
            }
            _ => {}
        }
        let params = match &arguments["params"] {
            Value::Null => json!({}),
            Value::Object(fields) if fields.contains_key("offered") => {
                return Err(Error::new(
                    "a server a source offers is added by the user; ask for one of theirs by name",
                ));
            }
            params @ Value::Object(_) => params.clone(),
            _ => return Err(Error::new("`params` is an object")),
        };
        let params = if wanted == capability::BRANCH {
            self.branch_asked(session, &params).await?
        } else {
            params
        };
        let mut held_quota = Value::Null;
        // A branch is told apart by the grant of it the session holds now, read with its row, not by the session as
        // it was read: a raise to force-push names the very grant it was told apart by, so approving it can't raise
        // one granted since.
        let (giving, raises) = if wanted == capability::BRANCH {
            let id: Uuid = session.session_id.parse().map_err(err)?;
            let (repo, branch) = (
                params["repo"].as_str().unwrap_or_default(),
                params["branch"].as_str().unwrap_or_default(),
            );
            let live = db::live_branch_grant(&self.db, id, repo, branch)
                .await
                .map_err(err)?;
            let mut now = session.clone();
            now.grants.retain(|g| {
                !(g.capability == capability::BRANCH
                    && g.param("repo").is_some_and(|r| same_repo(r, repo))
                    && g.param("branch") == Some(branch))
            });
            if let Some((_, held)) = &live {
                now.grants
                    .push(Grant::new(capability::BRANCH, held.clone()));
            }
            let giving = self.giving(&now, wanted, &params).await?;
            let raises = live.filter(|_| giving.raises).map(|(row, _)| row);
            (giving, raises)
        } else if wanted == capability::NAMESPACE {
            // Like a branch, a change of quota names the very grant it was told apart by.
            let id: Uuid = session.session_id.parse().map_err(err)?;
            let live = sloppod_db::kube::live_namespace_grant(&self.db, id)
                .await
                .map_err(err)?;
            let mut now = session.clone();
            now.grants.retain(|g| g.capability != capability::NAMESPACE);
            if let Some((_, held)) = &live {
                now.grants
                    .push(Grant::new(capability::NAMESPACE, held.clone()));
            }
            let giving = self.giving(&now, wanted, &params).await?;
            let raises = live.filter(|_| giving.raises);
            if let Some((_, held)) = &raises {
                held_quota = held["quota"].clone();
            }
            let raises = raises.map(|(row, _)| row);
            (giving, raises)
        } else {
            (self.giving(session, wanted, &params).await?, None)
        };
        let expires_at = match &arguments["expires_in"] {
            Value::Null => None,
            hours => match hours.as_f64() {
                Some(hours) if hours > 0.0 && hours <= 24.0 * 365.0 => {
                    Some(Utc::now() + chrono::Duration::seconds((hours * 3600.0) as i64))
                }
                _ => {
                    return Err(Error::new(
                        "`expires_in` is a number of hours, more than none",
                    ));
                }
            },
        };
        let expires_at = if wanted == capability::KUBE {
            kube_access::bounded_expiry(
                &giving.grant.params,
                expires_at,
                self.kube.settings.max_write_hours,
                Utc::now(),
            )
            .map_err(Error::new)?
        } else {
            expires_at
        };
        let mut payload = json!({
            "capability": giving.grant.capability,
            "params": giving.grant.params,
            "description": grants::describe(&giving.grant),
            "reason": arguments["reason"].as_str().unwrap_or_default(),
            "expires_at": expires_at.map(|at| at.to_rfc3339()),
            "raises": raises,
        });
        if !held_quota.is_null() {
            payload[HELD_QUOTA] = held_quota;
        }
        if wanted == capability::HOST {
            let host = giving.grant.param("host").unwrap_or_default();
            if self.owner_has(&session.owner, host).await? {
                return Err(Error::new(format!(
                    "the user lets all their sessions reach {host} already; `list_grants` lists those hosts"
                )));
            }
            // This session only, unless whoever approves it chooses all the user's sessions.
            payload[SCOPE] = json!(SESSION_SCOPE);
        }
        Ok(payload)
    }

    async fn detail(&self, _session: &SessionContext, _payload: &Value) -> Result<Value> {
        Ok(json!({}))
    }

    fn edit(&self, payload: &Value, edits: &Value) -> Result<Value> {
        let mut edited = payload.clone();
        let Some(fields) = edits.as_object() else {
            return Ok(edited);
        };
        for (name, value) in fields {
            match (name.as_str(), value) {
                ("expires_at", Value::Null) => {
                    if payload["capability"] == capability::KUBE
                        && payload["params"]["writes"] != false
                    {
                        return Err(Error::new(
                            "Kubernetes access that writes always runs out; give it an `expires_at`",
                        ));
                    }
                    edited["expires_at"] = Value::Null
                }
                ("expires_at", Value::String(at)) => {
                    let at: DateTime<Utc> = at.parse().map_err(|_| {
                        Error::new("`expires_at` is an RFC 3339 time, or null for none")
                    })?;
                    if at <= Utc::now() {
                        return Err(Error::new("`expires_at` is in the past"));
                    }
                    let mut at = at;
                    if payload["capability"] == capability::KUBE {
                        at = kube_access::bounded_expiry(
                            &payload["params"],
                            Some(at),
                            self.kube.settings.max_write_hours,
                            Utc::now(),
                        )
                        .map_err(Error::new)?
                        .unwrap_or(at);
                    }
                    edited["expires_at"] = json!(at.to_rfc3339());
                }
                ("expires_at", _) => {
                    return Err(Error::new(
                        "`expires_at` is an RFC 3339 time, or null for none",
                    ));
                }
                ("scope", Value::String(scope))
                    if payload["capability"] == capability::HOST
                        && (scope == SESSION_SCOPE || scope == OWNER_SCOPE) =>
                {
                    edited[SCOPE] = json!(scope);
                }
                ("scope", _) => {
                    return Err(Error::new(
                        "`scope` is `session` or `owner`, and only for a request for a `host`",
                    ));
                }
                _ => {
                    return Err(Error::new(
                        "the only edits a grant request takes are `expires_at`, and `scope` for a `host`",
                    ));
                }
            }
        }
        // The user's hosts for all their sessions don't run out: they're removed.
        if edited[SCOPE] == OWNER_SCOPE {
            edited["expires_at"] = Value::Null;
        }
        Ok(edited)
    }

    async fn execute(
        &self,
        session: &SessionContext,
        proposal: Uuid,
        payload: &Value,
    ) -> Result<Value> {
        // Carried out again after a restart before its outcome was recorded: the grant it made says so.
        let marker = proposal.to_string();
        if let Some(made) = session
            .grants
            .iter()
            .find(|g| g.param(PROPOSAL) == Some(marker.as_str()))
        {
            return Ok(granted(made, expires_at(payload)));
        }
        let capability = payload["capability"].as_str().unwrap_or_default();
        let mut expires_at = expires_at(payload);
        if expires_at.is_some_and(|at| at <= Utc::now()) {
            return Err(Error::new("it was to run out before it was approved"));
        }
        if capability == capability::HOST && payload[SCOPE] == OWNER_SCOPE {
            let host = grants::direct_host(
                payload["params"]["host"].as_str().unwrap_or_default(),
                &self.reserved,
            )
            .map_err(Error::new)?;
            // Already there, e.g. carried out again after a restart, is as good as added.
            db::add_owner_host(&self.db, &session.owner, &host, Some(proposal))
                .await
                .map_err(err)?;
            return Ok(json!({
                "message": format!(
                    "All the user's sessions, this one included, now reach {host} directly: {}",
                    grants::describe(&Grant::new(capability::HOST, json!({"host": host})))
                ),
                "grants_changed": true,
                "owner_hosts_changed": true,
            }));
        }
        // Checked again: the definition may have been removed, or the session granted it meanwhile, which leaves
        // nothing to do: it has what it asked for.
        let mut asked_scope = payload["params"].clone();
        if capability == capability::KUBE && asked_scope["cluster"] == true {
            // Checked from the scope asked for: the namespaces a write level at `cluster` scope is bound in are
            // derived, and compared below.
            if let Some(params) = asked_scope.as_object_mut() {
                params.remove("namespaces");
            }
        }
        if capability == capability::NAMESPACE {
            asked_scope = json!({"quota": payload["params"]["quota"]});
        }
        let mut giving = match self
            .giving_or_held(session, capability, &asked_scope)
            .await?
        {
            Ok(giving) => giving,
            // At `cluster` scope, what's held was checked against the namespaces as they are now, not those approved,
            // which may have been more: that isn't what was asked for.
            Err(why) if capability == capability::KUBE && payload["params"]["cluster"] == true => {
                return Err(Error::new(why));
            }
            Err(why) => return Ok(held_already(&why)),
        };
        if capability == capability::KUBE {
            // What's granted is what was approved: when its level's rules or the namespaces it covers changed, the
            // session asks again.
            let (asked, now) = (&payload["params"], &giving.grant.params);
            if [
                "level",
                "cluster_role",
                "rules_hash",
                "namespaces",
                "cluster",
                "rules",
                "writes",
                "warnings",
            ]
            .iter()
            .any(|key| asked.get(*key) != now.get(*key))
            {
                return Err(Error::new(
                    "what this Kubernetes access would allow changed since it was asked for (its level's rules, or \
                     the namespaces it covers); the session can ask again",
                ));
            }
            // Stored as capped.
            expires_at = kube_access::bounded_expiry(
                now,
                expires_at,
                self.kube.settings.max_write_hours,
                Utc::now(),
            )
            .map_err(Error::new)?;
        }
        giving.grant.params[PROPOSAL] = json!(marker);
        let id: Uuid = session.session_id.parse().map_err(err)?;
        if capability == capability::BRANCH {
            let repo = giving.grant.param("repo").unwrap_or_default().to_owned();
            let branch = giving.grant.param("branch").unwrap_or_default().to_owned();
            let named = session.names_branches(&repo);
            // Approved as a new branch, it has to be new still: one created meanwhile is someone's work, which the
            // approval didn't show. A raise keeps what the grant it raises found.
            if named && payload[RAISES].is_null() && giving.grant.params["exists"] == false {
                let forge = super::forge_for(&self.credentials, session, &repo).await?;
                if forge.branch_exists(&repo, &branch).await.map_err(err)? {
                    return Err(Error::new(format!(
                        "`{branch}` was created on {repo} since it was asked for as a new branch; the session can ask \
                         again, and the request will say it exists"
                    )));
                }
            }
            // A raise is of the very grant it was asked against, so one revoked, run out or replaced meanwhile isn't
            // raised, nor granted afresh with force-push in its place.
            let held: Option<Uuid> = payload[RAISES].as_str().and_then(|held| held.parse().ok());
            let made = match (held, giving.raises) {
                (None, false) if payload[RAISES].is_null() => {
                    match db::grant_branch_once(&self.db, id, &giving.grant, expires_at, named)
                        .await
                        .map_err(err)?
                    {
                        db::BranchGranted::Granted => Ok(true),
                        db::BranchGranted::Held => Ok(false),
                        db::BranchGranted::HeldElsewhere(holder) => {
                            return Err(Error::new(format!(
                                "`{branch}` on {repo} was granted to another session ({holder}) meanwhile"
                            )));
                        }
                    }
                }
                (Some(held), true) => {
                    db::replace_branch_grant(&self.db, id, held, &giving.grant, expires_at).await
                }
                _ => Ok(false),
            }
            .map_err(err)?;
            if !made {
                return Err(Error::new(if payload[RAISES].is_null() {
                    "the session was granted that branch meanwhile; it can ask again for what it needs now"
                } else {
                    "the grant of the branch it was to raise was revoked, ran out or changed meanwhile"
                }));
            }
        } else if capability == capability::HOST {
            if !db::grant_host(&self.db, id, &giving.grant, expires_at)
                .await
                .map_err(err)?
            {
                return Ok(held_already(&format!(
                    "the session already reaches {} directly",
                    giving.grant.param("host").unwrap_or_default()
                )));
            }
        } else if capability == capability::NAMESPACE {
            // Checked again from the quota alone, since the rest is derived: a change of quota replaces the very grant
            // it was asked against, and a first grant lands only while the session holds none.
            let held: Option<Uuid> = payload[RAISES].as_str().and_then(|held| held.parse().ok());
            let done = match (held, giving.raises) {
                (Some(held), true) => sloppod_db::kube::replace_namespace_grant(
                    &self.db,
                    id,
                    held,
                    &payload[HELD_QUOTA],
                    &giving.grant,
                    expires_at,
                )
                .await
                .map_err(err)?,
                (None, false) if payload[RAISES].is_null() => {
                    sloppod_db::kube::grant_namespace_once(&self.db, id, &giving.grant, expires_at)
                        .await
                        .map_err(err)?
                }
                _ => false,
            };
            if !done {
                return Err(Error::new(if payload[RAISES].is_null() {
                    "the session was granted a namespace meanwhile; it can ask again for the quota it needs now"
                } else {
                    "the namespace grant whose quota it was to change was revoked, ran out or had its quota changed meanwhile; it can ask again"
                }));
            }
        } else if giving.raises {
            db::replace_work_grant(&self.db, id, &giving.grant, expires_at)
                .await
                .map_err(err)?;
        } else {
            db::grant(&self.db, id, &giving.grant, expires_at)
                .await
                .map_err(err)?;
        }
        Ok(granted(&giving.grant, expires_at))
    }
}

/// The param a grant made by a request names it by, so carrying the request out again finds it made.
const PROPOSAL: &str = "proposal";

/// The payload's field naming the grant a `branch` request raises to force-push, by its row's id; null for a request
/// for a new grant.
const RAISES: &str = "raises";

/// The payload's field with the quota of the `namespace` grant a request changes in place, for whoever approves it.
const HELD_QUOTA: &str = "held_quota";

/// A carried-out request's result: what the session now has, for its agent, and that its grants changed.
fn granted(grant: &Grant, expires_at: Option<DateTime<Utc>>) -> Value {
    let until = match expires_at {
        Some(at) => format!(" It runs out at {}.", at.to_rfc3339()),
        None => String::new(),
    };
    json!({
        "message": format!("This session now has {}{until}", grants::granted(grant)),
        "grants_changed": true,
    })
}

/// The result of a request approved for what the session was granted since it asked: carried out with nothing to do,
/// since it has what it asked for, and nothing granted twice. It wakes the session, which may have parked waiting on it.
fn held_already(why: &str) -> Value {
    json!({
        "message": format!("Nothing changed: {why}, granted since it was asked for."),
        "grants_changed": false,
        "wakes": true,
    })
}

/// The payload's field saying whom a `host` request reaches the host for: this session (`session`, as asked), or
/// all its owner's sessions (`owner`), which whoever approves it chooses.
const SCOPE: &str = "scope";
const SESSION_SCOPE: &str = "session";
const OWNER_SCOPE: &str = "owner";
