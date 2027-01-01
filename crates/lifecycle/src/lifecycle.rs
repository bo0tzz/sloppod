//! A session's life outside a request: placing its pod, parking and waking it, and removing it for good.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sloppod_contracts::capability;
use sloppod_contracts::forge::RepoName;
use sloppod_contracts::{EgressSpec, Grant, PlacementSpec};

use crate::memini::MeminiAdmin;
use crate::placement::{TOKEN_DIR, WORKDIR};
use crate::pods::SESSION_LABEL;
pub use crate::pods::pod_labels;
use crate::policies::SESSION_KEY;
use crate::session::{ParkError, WakeFor};
use sloppod_base::api_error::ErrorKind;
use sloppod_session::agent::RpcError;
use sloppod_session::handle::Call;
use uuid::Uuid;

use crate::{AppState, db};
use sloppod_db::claims::{self, kinds};

/// Whether a session without a memini key gets one. A sub-session's memory is what its parent gave it (ADR 27), so
/// it gets a key only for a memory grant it has.
fn mints_memory(session: &db::SessionRow, has_memory_grant: bool) -> bool {
    session.parent_id.is_none() || has_memory_grant
}

/// Whether a session of `kind` gets the owner's memory when they have memini. A utility session (ADR 26) only has
/// model access.
fn gets_memory(kind: sloppod_protocol::api::SessionKind) -> bool {
    kind != sloppod_protocol::api::SessionKind::Utility
}

/// Gives a session its memini key when its owner has memini and it has none, e.g. because it was just created, or
/// its key was lost (ADR 22). Keeps the namespace of an existing memory grant.
async fn ensure_memini_key(state: &AppState, session: &db::SessionRow) -> anyhow::Result<()> {
    if !gets_memory(session.kind) {
        return Ok(());
    }
    let Some((admin, memini)) = state.credentials.memini(&session.owner).await? else {
        return Ok(());
    };
    if state
        .credentials
        .session_secret(session.id, SESSION_KEY)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let context = session.context();
    let granted = crate::capabilities::grant_with(&context, &crate::capabilities::Part::Memory)
        .and_then(|g| g.param("namespace"))
        .map(str::to_owned);
    if !mints_memory(session, granted.is_some()) {
        return Ok(());
    }
    let home = memini
        .config("home")
        .map(str::to_owned)
        .unwrap_or_else(|| format!("personal/{}", session.owner));
    let namespace = granted
        .clone()
        .unwrap_or_else(|| state.memory_namespace(session.repo.as_deref(), &home));
    let key = admin
        .create_session_key(
            &session.id.to_string(),
            memini.config("home"),
            &namespace,
            false,
        )
        .await?;
    state
        .credentials
        .put_session_secret(session.id, SESSION_KEY, &key.secret)
        .await?;
    if granted.is_none() {
        let grant = Grant::new(
            capability::MEMORY,
            json!({"namespace": namespace, "access": "rw", "key": key.name}),
        );
        db::add_grant(&state.db, session.id, &grant).await?;
    }
    Ok(())
}

/// A session to start: what `start_session` needs besides its id.
pub struct NewSession<'a> {
    pub owner: &'a str,
    pub prompt: &'a str,
    pub title: &'a str,
    pub custom_title: bool,
    pub agent: &'a str,
    pub model: Option<&'a str>,
    pub review: sloppod_protocol::api::ReviewPolicy,
    pub repo: Option<&'a str>,
    pub grants: &'a [Grant],
    /// The session that spawned it, for a sub-session (ADR 27).
    pub parent: Option<Uuid>,
    /// The session whose workspace volume this session's starts as a copy of (#478), when its parent asked for one
    /// and the cluster can copy it.
    pub workspace_copied_from: Option<Uuid>,
    /// The work item it's started for (ADR 30): it's claimed before the pod is placed, so the agent starts linked to it.
    pub work_item: Option<Uuid>,
    /// The autopilot run that starts it (ADR 32): it's held to the run, and gets the run's standing approval.
    pub run: Option<sloppod_db::autopilot::RunStart>,
    /// The span its turns link to, as a traceparent, kept before its pod is placed so its first turn links to it too.
    pub started_from: Option<String>,
    /// The first message's blocks after its text, as ACP blocks: its images, and links to files uploaded for it.
    pub images: &'a [Value],
    /// The files uploaded for the first message, which become the session's.
    pub uploads: &'a [Uuid],
    /// When it was asked for, if before it's started: the user's request, for the trace of its start.
    pub requested_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Tags it's given, by name, made where the owner has none by that name; checked by the caller.
    pub tags: &'a [String],
}

/// A session started for a work item that it couldn't claim: the item isn't the owner's, or isn't open any more.
#[derive(Debug)]
pub struct ClaimFailed(pub crate::work::WorkError);

impl std::fmt::Display for ClaimFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "claiming the work item: {:?}", self.0)
    }
}

impl std::error::Error for ClaimFailed {}

/// Starts a work session: records it and its first message, and places its pod. A session whose pod can't be
/// placed is stopped, and the error says why.
pub async fn start_session(
    state: &AppState,
    id: Uuid,
    new: NewSession<'_>,
) -> anyhow::Result<db::SessionRow> {
    state.traces.start_requested(
        id,
        "started",
        new.requested_at.unwrap_or_else(chrono::Utc::now),
    );
    let started = record_and_place(state, id, new).await;
    if let Err(e) = &started {
        state.traces.start_failed(id, e);
    }
    started
}

async fn record_and_place(
    state: &AppState,
    id: Uuid,
    new: NewSession<'_>,
) -> anyhow::Result<db::SessionRow> {
    // The endpoint grant follows the model (#461): `new.model` was checked by `endpoint::chosen`.
    let mut grants = new.grants.to_vec();
    let endpoint = match crate::endpoint::EndpointModel::parse(new.model.unwrap_or_default()) {
        Some(model) => Some(
            crate::endpoint::session_grant(state, new.owner, &model)
                .await?
                .map_err(|why| anyhow::anyhow!(why))?,
        ),
        None => None,
    };
    crate::endpoint::follow_model(&mut grants, endpoint);
    db::insert_session(
        &state.db,
        db::NewSessionRow {
            id,
            owner: new.owner,
            title: new.title,
            custom_title: new.custom_title,
            pending_prompt: new.prompt,
            agent: new.agent,
            kind: sloppod_protocol::api::SessionKind::Work,
            review: new.review,
            model: new.model,
            repo: new.repo,
            grants: &grants,
        },
    )
    .await?;
    if !new.images.is_empty() {
        db::set_pending_images(&state.db, id, new.images).await?;
    }
    match new.parent {
        Some(parent) => db::set_parent(&state.db, id, parent).await?,
        // The first message is the user's own, not a parent's brief; placing the pod opens its links (#507).
        None => {
            crate::sent_links::note(state, id, &json!([{"type": "text", "text": new.prompt}]))
                .await;
        }
    }
    // Recorded before its pod is placed: the copy is what the placement clones and what its supervisor takes over
    // (#478), until its agent has come up on it.
    if let Some(from) = new.workspace_copied_from {
        db::set_workspace_copied_from(&state.db, id, from).await?;
    }
    // Claimed with the session, so two sessions started from one file can't both link it: the one that can't have
    // them all isn't started. Before the work item, whose claim can't be taken back as simply.
    if !new.uploads.is_empty()
        && !sloppod_db::uploads::attach(&state.db, new.owner, id, new.uploads).await?
    {
        db::mark_deleted(&state.db, id).await?;
        return Err(sloppod_base::api_error::ApiError::invalid(
            "a file for the first message is another session's already, or was forgotten; upload it again",
        )
        .into());
    }
    // Claimed before its pod is placed, so its agent's prompt names the item from the first turn, and the item is off
    // the frontier meanwhile. A session that can't have it isn't started at all, and its files wait for a retry.
    if let Some(item) = new.work_item {
        let actor = crate::work::Actor {
            user: new.owner,
            session: None,
        };
        if let Err(e) = crate::work::claim(&state.db, actor, item, id).await {
            if !new.uploads.is_empty() {
                sloppod_db::uploads::detach(&state.db, id).await?;
            }
            db::mark_deleted(&state.db, id).await?;
            return Err(ClaimFailed(e).into());
        }
    }
    // After the claims that can refuse the start, so a refused one leaves no new tag behind, and before its pod is
    // placed, so its agent's first start has their instructions.
    for tag in new.tags {
        sloppod_db::tags::add_to_session(&state.db, new.owner, id, tag)
            .await
            .map_err(|e| anyhow::anyhow!("tagging the session {tag}: {e:?}"))?;
    }
    if let Some(run) = &new.run {
        sloppod_db::autopilot::adopt(&state.db, new.owner, id, run, new.work_item).await?;
    }
    if let Some(traceparent) = &new.started_from {
        state
            .traces
            .keep_started_from(&state.db, id, traceparent)
            .await;
    }
    state
        .hub
        .record_user_message(
            id,
            &Value::from(db::prompt_blocks(new.prompt, Some(Value::from(new.images)))),
            false,
            None,
        )
        .await;
    let row = db::get_session(&state.db, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("session {id} vanished"))?;
    // Said at the start, rather than found turn by turn.
    for refused in sloppod_provisions::limits::refused_accounts(state, &row).await {
        state
            .hub
            .record(
                id,
                json!({"sessionUpdate": "notice", "severity": "warning", "title": "An account was refused", "description": refused}),
            )
            .await;
    }
    if let Err(e) = crate::board::session_started(&state.db, &state.hub, &row, new.work_item).await
    {
        tracing::warn!(session = %id, error = ?e, "posting a session on the board");
    }
    if let Err(e) = place(state, &row, "started").await {
        state
            .hub
            .set_phase(id, sloppod_protocol::api::Phase::Stopped)
            .await;
        anyhow::bail!("starting the session pod: {e}");
    }
    Ok(row)
}

/// The egress policy a session's grants call for: its `direct` hosts ([`direct_hosts`]), and every `intercepted` host
/// through its listener, as are the `linked` hosts of links the user sent it (#507) that it doesn't reach either way
/// already.
pub fn egress_spec(
    session: &db::SessionRow,
    intercepted: Vec<String>,
    direct: Vec<String>,
    linked: Vec<String>,
) -> EgressSpec {
    let id = session.id.to_string();
    let direct_hosts = direct;
    let linked_hosts = linked
        .into_iter()
        .filter(|host| {
            !intercepted.contains(host)
                && !direct_hosts
                    .iter()
                    .any(|pattern| crate::sent_links::host_matches(pattern, host))
        })
        .collect();
    EgressSpec {
        session_id: id.clone(),
        pod_labels: pod_labels(&id),
        intercepted_hosts: intercepted,
        direct_hosts,
        linked_hosts,
        kube: false,
        kube_epoch: String::new(),
        web_read: crate::capabilities::holds(&session.context(), &crate::capabilities::Part::Web),
        workload_namespace: None,
    }
}

/// The hosts a session reaches directly, as they are now (ADR 11): the built-in package hosts with `packages`,
/// the hosts its owner lets all their sessions reach, and its own `host` grants'; none that a request policy decides
/// for in this session (ADR 40). What its pod's egress allows, and what its checks reach as the pod would.
pub async fn direct_hosts(
    state: &AppState,
    session: &sloppod_contracts::SessionContext,
) -> anyhow::Result<Vec<String>> {
    let owner: Vec<String> = db::owner_hosts(&state.db, &session.owner)
        .await?
        .into_iter()
        .map(|h| h.host)
        .collect();
    let reserved = reserved_in(&state.policies, session, &state.config.cluster_domain);
    Ok(crate::grants::direct_hosts(
        session,
        &sloppod_observe::config::PACKAGE_HOSTS,
        &owner,
        &reserved,
    ))
}

/// What this session reaches no host of directly: what none does ([`reserved_hosts`]), and the hosts a request policy
/// finds in its grants (ADR 40).
fn reserved_in(
    policies: &crate::policies::Policies,
    session: &sloppod_contracts::SessionContext,
    cluster_domain: &str,
) -> Vec<String> {
    let mut reserved = crate::grants::reserved_hosts(policies.hosts(), cluster_domain);
    reserved.extend(policies.hosts_for(session));
    reserved
}

/// What no host reaches directly ([`crate::grants::reserved_hosts`]): the request policies' hosts and the cluster's names.
pub fn reserved_hosts(state: &AppState) -> Vec<String> {
    crate::grants::reserved_hosts(state.policies.hosts(), &state.config.cluster_domain)
}

/// After the hosts `owner` lets all their sessions reach changed: each of their acting sessions' egress follows at
/// once, through the enforcer. The others get theirs when they're placed.
pub fn owner_hosts_changed(state: &AppState, owner: &str) {
    // Listed until it works, like each session's own reapply: a change that committed has to reach the pods.
    let (state, owner) = (state.clone(), owner.to_owned());
    tokio::spawn(async move {
        let mut wait = std::time::Duration::from_secs(5);
        loop {
            match db::owner_acting_session_ids(&state.db, &owner).await {
                Ok(ids) => {
                    for id in ids {
                        reapply_egress(&state, id);
                    }
                    return;
                }
                Err(e) => {
                    tracing::warn!(%owner, error = %e, "listing the sessions whose egress follows the owner's hosts; trying again");
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(std::time::Duration::from_secs(60));
                }
            }
        }
    });
}

/// Applies the egress policy an acting session's grants call for, from its grants, phase and links as they are when
/// the write's turn comes (ADR 11). Says whether it did: a session that isn't acting gets none. Run when its pod is
/// placed, and again when its grants or its owner's hosts change or the user sends it a link to a new host.
pub async fn apply_egress(state: &AppState, id: Uuid) -> anyhow::Result<bool> {
    apply_egress_as(state, id, false).await
}

/// [`apply_egress`], where `strict` passes a failed Kubernetes reconcile on as an error rather than applying the rest
/// and trying again later: purging needs a session's bindings gone before its row is.
async fn apply_egress_as(state: &AppState, id: Uuid, strict: bool) -> anyhow::Result<bool> {
    let (applied, revoked) = state
        .hub
        .with_egress(id, |session| async move {
            // Its RBAC bindings follow its grants whether it's acting or not, under the same lock as its egress:
            // access lost tears its kube listener down before they go.
            // One that fails (a binding the runtime may no longer delete, say) leaves the session with no redirect to the
            // API server, and the rest of its egress is applied all the same; it's tried again.
            // Its retries keep their backoff until the whole apply works, not just the reconcile.
            let mut reconciled = false;
            let kube = match crate::kube::reconcile(state, id, session.as_ref()).await {
                Ok(kube) => {
                    reconciled = true;
                    kube
                }
                Err(e) if strict => return Err(e),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "reconciling a session's Kubernetes access; trying again");
                    crate::kube::retry(state, id);
                    crate::kube::Reconciled::failed()
                }
            };
            let applied = match session {
                Some(session) if session.not_acting().is_none() => {
                    let linked = db::linked_hosts(&state.db, id).await?;
                    let context = session.context();
                    let direct = direct_hosts(state, &context).await?;
                    let mut spec =
                        egress_spec(&session, state.policies.hosts_for(&context), direct, linked);
                    spec.kube = kube.live;
                    spec.kube_epoch = kube.epoch;
                    spec.workload_namespace = kube.workload_namespace;
                    state
                        .enforcer
                        .apply(&spec)
                        .await
                        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                    true
                }
                _ => false,
            };
            if kube.cut {
                // Its kube listener is written again for the grants left, if any are, or isn't needed.
                crate::kube::finish(state, id).await?;
            }
            if reconciled {
                crate::kube::reconciled(id);
            }
            Ok::<_, anyhow::Error>((applied, kube.revoked))
        })
        .await?;
    // Told once its lock is let go: following them takes the lock again.
    for grant in revoked {
        let what = format!(
            "this session's grant was revoked, since the deployment changed what it allows; ask again if you still need it: {}",
            crate::grants::describe(&grant)
        );
        grants_changed(state, id, &what).await;
    }
    Ok(applied)
}

/// After a session's grants changed (`what`, for the agent): its egress policy follows them, its agent and UIs are
/// told. A session that isn't acting gets its egress at its next placement.
pub async fn grants_changed(state: &AppState, id: Uuid, what: &str) {
    // Before the notice, so a quiet agent hears it once it's back with its new servers.
    follow_grants(state, id).await;
    state
        .hub
        .notify_info(id, format!("sloppod: {what} See them with `list_grants`."))
        .await;
}

/// What [`grants_changed`] does but tell the agent, for a change it hears of another way, like the outcome of its
/// own `request_grant`.
pub async fn follow_grants(state: &AppState, id: Uuid) {
    reapply_egress(state, id);
    state.tool_streams.tools_changed(state, id).await;
    // The rest needs the session's agent, or tells the UIs following it, which are wherever its owner is (ADR 38).
    match state.hub.at_owner(id, || Call::FollowGrants).await {
        Ok(Some(_)) => {}
        Ok(None) => follow_grants_here(state, id).await,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "telling the session's owner its grants changed; its link reconnecting catches up")
        }
    }
}

/// After a session was given `repo`: one on a forge of its own brings that host with it (ADR 40), so its egress follows,
/// and the rest that follows a session's grants. GitHub's hosts come with `github`, whatever the repositories.
pub async fn repo_granted(state: &AppState, id: Uuid, repo: &str) {
    if RepoName::parse(repo).is_some_and(|name| name.host.is_some()) {
        follow_grants(state, id).await;
    }
}

/// What [`follow_grants`] has the session's owner do ([`Call::FollowGrants`]).
pub async fn follow_grants_here(state: &AppState, id: Uuid) {
    crate::link::refresh_git_identities(state, id).await;
    crate::kube::send_config(state, id).await;
    state.hub.retry_launch(id).await;
    restart_if_due(state, id).await;
    state.hub.broadcast_session(id).await;
}

/// Restarts a session's agent in its pod if it's out of date (`AgentConn::restart_due`): its grants now serve it
/// other MCP servers, which an agent only takes up when its session starts, or endpoints it started without answer
/// now (#323). Only while it's quiet; a busy one is restarted when its turn ends, or by [`restart_out_of_date`]. Only on
/// the replica that owns the session (ADR 38): another's finds it out of date at its next sweep.
pub async fn restart_if_due(state: &AppState, id: Uuid) {
    if !state.hub.owns(id).await {
        return;
    }
    match db::get_session(&state.db, id).await {
        Ok(Some(session)) => restart_if_out_of_date(state, &session).await,
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "reading a session to see whether its agent is out of date")
        }
    }
}

async fn restart_if_out_of_date(state: &AppState, session: &db::SessionRow) {
    let id = session.id;
    let servers = crate::definitions::server_names(&session.context().grants);
    match state.hub.restart_agent_for(id, &servers).await {
        Ok(true) => {
            tracing::info!(session = %id, "restarting the agent for its MCP servers");
            state
                .events
                .emit(id, crate::events::restarted("agent", "mcp_servers"));
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(session = %id, error = %e, "restarting the agent"),
    }
}

/// Restarts the out-of-date agents that were busy when they became so, once they're quiet: those of the sessions this
/// replica owns (ADR 38).
pub async fn restart_out_of_date(state: &AppState) {
    match db::active_sessions(&state.db).await {
        Ok(sessions) => {
            for session in state.hub.owned(sessions, |s| s.id).await {
                restart_if_out_of_date(state, &session).await;
            }
        }
        Err(e) => tracing::warn!(error = %e, "listing sessions to restart out-of-date agents"),
    }
}

/// Applies an acting session's egress again after its grants changed, retrying until it lands: a revoked `packages`
/// must not keep its direct access because the control plane was briefly unreachable. Each attempt reads the session
/// afresh, so a retry, or an attempt that overlaps a later change, never lands an older set of grants after it. A
/// session that stops acting needs nothing more, and startup applies every acting session's egress again anyway.
pub fn reapply_egress(state: &AppState, id: Uuid) {
    let state = state.clone();
    tokio::spawn(async move {
        let mut wait = std::time::Duration::from_secs(5);
        while let Err(e) = apply_egress(&state, id).await {
            tracing::warn!(session = %id, error = %e, "applying egress after a grant change; trying again");
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(std::time::Duration::from_secs(60));
        }
    });
}

/// Removes the grants that have run out and tells their sessions; they already stopped counting when they ran out.
pub async fn sweep_expired_grants(state: &AppState) {
    let expired = match db::sweep_expired_grants(&state.db).await {
        Ok(expired) => expired,
        Err(e) => {
            tracing::warn!(error = %e, "removing grants that ran out");
            return;
        }
    };
    for (session, grant) in expired {
        let what = format!(
            "this session's grant ran out: {}",
            crate::grants::describe(&grant)
        );
        grants_changed(state, session, &what).await;
    }
}

/// Makes sure a session's pod and egress policy exist.
pub async fn place(state: &AppState, session: &db::SessionRow, why: &str) -> anyhow::Result<()> {
    place_at(state, session, why, None).await
}

/// As [`place`], with the pod's memory `memory` bytes rather than what a new pod starts with: for a pod moved to a
/// node with room for that (ADR 39).
pub async fn place_at(
    state: &AppState,
    session: &db::SessionRow,
    why: &str,
    memory: Option<u64>,
) -> anyhow::Result<()> {
    state.traces.placing(session.id, why);
    if let Err(e) = ensure_memini_key(state, session).await {
        tracing::warn!(session = %session.id, error = %e, "minting the session's memini key; no memory");
    }
    // What its endpoint grant needs, e.g. a key minted for it, before its agent asks (#461).
    state.providers.provision(&session.context()).await?;
    // Its endpoint model's prices on its first use, in the background: placing the pod doesn't wait for them.
    {
        let (state, context, model) = (state.clone(), session.context(), session.model.clone());
        tokio::spawn(async move {
            crate::spend::price_missing(&state, &context, model.as_deref()).await;
        });
    }
    let id = session.id.to_string();
    let labels = BTreeMap::from([
        (SESSION_LABEL.to_owned(), id.clone()),
        ("app.kubernetes.io/part-of".to_owned(), "sloppod".to_owned()),
        (
            "app.kubernetes.io/component".to_owned(),
            "session".to_owned(),
        ),
    ]);
    // Read afresh, so it sees a memory grant minting just added. No pod goes up without its policy.
    if !apply_egress(state, session.id).await? {
        anyhow::bail!("session {id} stopped acting while it was being placed");
    }
    // A utility session (ADR 26) only runs one-shot judgements, so it gets a pod of its own size. Others start at the
    // floor and grow in place (ADR 39); cargo's jobs follow the most they can grow to, set once for the pod's life.
    // A move under way keeps its size, whichever replica places the session meanwhile, until it's over (ADR 39).
    let memory = match memory {
        Some(memory) => Some(memory),
        None => sloppod_db::memory_moves::under_way(&state.db, session.id).await?,
    };
    let memory = memory
        .map(sloppod_contracts::quantity)
        .or_else(|| crate::resize::placed_with(&state.config, session.kind));
    let jobs_for = if session.kind == sloppod_protocol::api::SessionKind::Utility {
        memory.clone()
    } else {
        state.config.session_memory.clone()
    };
    // Its policy is back, so it isn't released any more (#455).
    db::set_released(&state.db, session.id, false).await?;
    // Running again, it can change its workspace, so the report taken as its pod last stopped no longer stands for it
    // (ADR 25).
    db::unfinal_checkouts(&state.db, session.id).await?;
    // A sub-session whose workspace starts as a copy of its parent's (#478): the parent's volume has to be there to
    // copy, and a copy that can't be made is forgotten rather than pretended.
    let copy = clone_from(state, session).await;
    if let Some(parent) = copy {
        flush_before_copy(state, session.id, parent).await;
    }
    state
        .placement
        .ensure(&PlacementSpec {
            session_id: id,
            image: state.config.session_image.clone(),
            labels,
            env: [
                ("SLOPPOD_URL".into(), state.config.runtime_url()),
                ("SLOPPOD_TOKEN_FILE".into(), format!("{TOKEN_DIR}/token")),
                ("HOME".into(), crate::placement::home_dir(WORKDIR)),
                // On the volume, so scratch work outlives a restart of the pod.
                ("TMPDIR".into(), format!("{WORKDIR}/tmp")),
            ]
            .into_iter()
            .chain(
                jobs_for
                    .as_deref()
                    .and_then(crate::placement::build_jobs)
                    .map(|jobs| ("CARGO_BUILD_JOBS".into(), jobs.to_string())),
            )
            .collect(),
            cpu: state.config.session_cpu.clone(),
            memory,
            storage_size: storage_size(state, session, copy).await,
            storage_class: state.config.session_storage_class.clone(),
            clone_from: copy.map(|parent| parent.to_string()),
        })
        .await?;
    state
        .traces
        .reached(session.id, crate::traces::StartStage::Placed);
    // Only telemetry: the pod is placed either way.
    if let Err(e) = db::begin_stretch(&state.db, session.id, why).await {
        tracing::warn!(session = %session.id, error = %e, "noting when a session's active stretch began");
    }
    Ok(())
}

/// Whether this session's workspace is placed as a copy of its parent's (#478), and which session that is: what its
/// row says, once the parent's volume is there to copy. A copy that can't be made now is forgotten, so the session
/// starts fresh and nothing later tries to take over a copy that isn't one.
async fn clone_from(state: &AppState, session: &db::SessionRow) -> Option<Uuid> {
    copy_from(
        &*state.placement,
        &state.db,
        session.id,
        session.workspace_copied_from,
    )
    .await
}

/// How long the parent's pod gets to write its workspace out before the copy is taken anyway.
const FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Has a running parent write what it holds of its workspace to disk before the volume is cloned for `child` (#512).
/// The clone is of the disk, not of the parent pod's page cache, and git doesn't sync what it writes, so a fetch made
/// just before would otherwise be missing from the copy. Only when the child's volume isn't there yet, since that's
/// when the clone is taken; a parent that isn't running has nothing unwritten. A flush that fails is logged and the
/// copy goes ahead: the child's supervisor mends a copy that's missing objects.
async fn flush_before_copy(state: &AppState, child: Uuid, parent: Uuid) {
    match state.placement.volume(&child.to_string()).await {
        Ok(None) => {}
        Ok(Some(_)) => return,
        Err(e) => {
            tracing::warn!(session = %child, error = %e, "reading the volume of a copied workspace");
        }
    }
    let command = ["sync", "-f", WORKDIR].map(str::to_owned).to_vec();
    let flushed = state
        .hub
        .run_in_pod(parent, command, Vec::new(), String::new(), FLUSH_TIMEOUT)
        .await;
    match flushed {
        None => {}
        Some(Ok(_)) => tracing::info!(session = %child, %parent, "flushed the workspace to copy"),
        Some(Err(e)) => {
            tracing::warn!(session = %child, %parent, error = %e, "flushing the workspace to copy")
        }
    }
}

/// [`clone_from`]'s work, on the parts it needs, so a test can place a session with a backend that copies workspaces
/// and one that doesn't.
async fn copy_from(
    placement: &dyn sloppod_contracts::PlacementBackend,
    db: &sqlx::PgPool,
    id: Uuid,
    parent: Option<Uuid>,
) -> Option<Uuid> {
    let parent = parent?;
    match placement.can_copy_workspace(&parent.to_string()).await {
        Ok(true) => Some(parent),
        // A backend that can't copy, or a parent whose volume is gone (#478's fallback): the session starts fresh,
        // and its row is cleared so nothing later takes over a copy that was never made.
        Ok(false) => {
            if let Err(e) = db::clear_workspace_copied_from(db, id).await {
                tracing::warn!(session = %id, error = %e, "forgetting a workspace copy");
            }
            None
        }
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "asking whether a workspace can be copied");
            None
        }
    }
}

/// How big the session's workspace volume starts: the configured size, and for a copy at least what the session it's
/// copied from has (#478) — a clone can't be smaller than its source, and the parent's claim is what the child's is
/// cloned from.
async fn storage_size(
    state: &AppState,
    session: &db::SessionRow,
    clone_from: Option<Uuid>,
) -> String {
    let configured = state.config.session_storage_size.clone();
    let Some(parent) = clone_from else {
        return configured;
    };
    let from = match state.placement.volume(&parent.to_string()).await {
        Ok(volume) => volume.and_then(|volume| volume.size()),
        Err(e) => {
            tracing::warn!(session = %session.id, error = %e, "reading the volume to copy a workspace from");
            None
        }
    };
    let (Some(configured_bytes), Some(from)) =
        (sloppod_contracts::storage_bytes(&configured), from)
    else {
        return configured;
    };
    if from <= configured_bytes {
        return configured;
    }
    tracing::info!(
        session = %session.id, from, "starting a copied workspace at the size it's copied from"
    );
    format!("{from}")
}

/// How long a deleted session can be restored before it's purged for good.
pub const RESTORABLE_FOR: chrono::Duration = chrono::Duration::days(7);

/// Purges sessions deleted longer ago than [`RESTORABLE_FOR`]: their pod, volume, egress policy and keys go. Each is
/// claimed first, so another replica purging at the same time purges others (ADR 38).
pub async fn purge_deleted(state: &AppState) {
    let list = |only| async move {
        Ok(db::claim_purges(&state.db, RESTORABLE_FOR, claims::id(only)?).await?)
    };
    let key = |session: &db::SessionRow| session.id.to_string();
    claims::each_claimed(
        &state.db,
        state.replica,
        kinds::PURGE,
        list,
        key,
        |session, _| async move {
            // Left begun when cleanup fails, so the next sweep tries again.
            let purged = match remove_session(state, &session).await {
                // A deleted session wants no Kubernetes access: its bindings and identity go before it's purged.
                Ok(true) => match async {
                    apply_egress_as(state, session.id, true).await?;
                    delete_shown(state, session.id).await
                }
                .await
                {
                    Ok(()) => db::finish_purge(&state.db, session.id)
                        .await
                        .map_err(Into::into),
                    Err(e) => Err(e),
                },
                // Its pod is still going, fenced in; the next sweep finishes it.
                Ok(false) => Ok(()),
                Err(e) => Err(e),
            };
            if let Err(e) = purged {
                tracing::warn!(session = %session.id, error = %e, "purging a deleted session");
            }
        },
    )
    .await;
}

/// Deletes a purged session's shown files (ADR 34): their copies, then their records. A copy left behind is swept once
/// its record has gone.
async fn delete_shown(state: &AppState, session: Uuid) -> anyhow::Result<()> {
    let prefix = sloppod_contracts::blob::BlobKey::shown_by(session);
    for entry in state.blobs.list(&prefix).await? {
        state.blobs.delete(&entry.key).await?;
    }
    sloppod_db::shown::delete_session(&state.db, session).await?;
    Ok(())
}

/// Parks a session (ADR 5): its pod ends, and its volume, transcript, branch, grants and keys stay. `why` is recorded
/// with the event. At the session's owner, if that's another replica (ADR 38).
pub async fn park(state: &AppState, session: &db::SessionRow, why: &str) -> Result<(), ParkError> {
    if park_at_owner(state, session.id, why, false, false)
        .await?
        .is_some()
    {
        return Ok(());
    }
    state
        .hub
        .park(session.id, || suspend(state, session.id, why))
        .await
}

/// Why the idle sweep parks a session ([`park_idle`]): the only park past an `ask_user` question ([`Hub::park_idle`]).
/// Carried in `why`, so a park forwarded to the session's owner (ADR 38) is the same park there.
///
/// [`Hub::park_idle`]: crate::session::Hub::park_idle
const IDLE: &str = "idle";

/// Parks a session like [`park`], if it's idle with nothing going on ([`Hub::park_quiet`]); says whether it did. The
/// idle sweep's ([`IDLE`]) parks past an `ask_user` question, whose answer wakes the session, unless its autopilot run
/// holds it, which news doesn't wake ([`past_hold`]).
///
/// [`Hub::park_quiet`]: crate::session::Hub::park_quiet
pub async fn park_quiet(
    state: &AppState,
    session: &db::SessionRow,
    why: &str,
) -> Result<bool, ParkError> {
    if let Some(parked) = park_at_owner(state, session.id, why, true, false).await? {
        return Ok(parked);
    }
    let suspend = || suspend(state, session.id, why);
    let past_questions = why == IDLE
        && !sloppod_db::autopilot::held(&state.db, session.id)
            .await
            .map_err(|e| ParkError::Failed(e.into()))?;
    if past_questions {
        state.hub.park_idle(session.id, suspend).await
    } else {
        state.hub.park_quiet(session.id, suspend).await
    }
}

/// Parks a session its owner archives (ADR 25), and asks for its archive under its transition lock: as it parks it, or
/// under the same lock if it was parked already. So a wake already placing it finishes first, rather than clearing
/// the request after, and news waiting for its agent, which wakes it once parked, finds the archive asked for. At the
/// session's owner, if that's another replica (ADR 38); one too old to ask for it there parks it, and it's asked for
/// here. One that woke before its archive was asked for is [`ParkError::Woke`]: not archived, so not a success.
pub async fn park_to_archive(state: &AppState, session: &db::SessionRow) -> Result<(), ParkError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let id = session.id;
    let asked = AtomicBool::new(false);
    if park_at_owner(state, id, "archive", false, true)
        .await?
        .is_none()
    {
        state
            .hub
            .park_else(
                id,
                || async {
                    suspend(state, id, "archive").await?;
                    // Asked for again below if this fails: failing here would give the parked session its agent back.
                    match db::request_archive(&state.db, id).await {
                        Ok(()) => asked.store(true, Ordering::Relaxed),
                        Err(e) => tracing::warn!(
                            session = %id, error = %e, "asking for a session's archive as it parks"
                        ),
                    }
                    Ok(())
                },
                || async {
                    db::request_archive(&state.db, id).await?;
                    asked.store(true, Ordering::Relaxed);
                    Ok(())
                },
            )
            .await?;
    }
    if asked.load(Ordering::Relaxed) {
        return Ok(());
    }
    let requested = state
        .hub
        .while_parked(id, || async {
            db::request_archive(&state.db, id).await?;
            Ok(())
        })
        .await?;
    if requested.is_some() {
        return Ok(());
    }
    // Not parked any more: the owner may have asked for it before it woke, and it may have been archived since.
    match db::get_session(&state.db, id)
        .await
        .map_err(anyhow::Error::from)?
    {
        Some(row)
            if row.archive_requested_at.is_some()
                || row.archive_started_at.is_some()
                || row.archived_at.is_some() =>
        {
            Ok(())
        }
        _ => Err(ParkError::Woke),
    }
}

/// Parks session `id` at its owner if that's another replica, saying whether it parked it; `None` when it's for this
/// replica to park.
async fn park_at_owner(
    state: &AppState,
    id: Uuid,
    why: &str,
    quiet: bool,
    archive: bool,
) -> Result<Option<bool>, ParkError> {
    let parked = state
        .hub
        .forward(id, || Call::Park {
            why: why.to_owned(),
            quiet,
            archive,
        })
        .await
        .map_err(park_error_from_rpc)?;
    Ok(parked.map(|parked| parked.as_bool().unwrap_or(false)))
}

/// A [`ParkError`] as it crosses the peer link (ADR 38).
pub fn park_error_to_rpc(e: ParkError) -> RpcError {
    let (kind, why) = match &e {
        ParkError::InTurn => (ErrorKind::Conflict, "in_turn"),
        ParkError::Stopped => (ErrorKind::Conflict, "stopped"),
        ParkError::Woke => (ErrorKind::Conflict, "woke"),
        ParkError::Failed(_) => (ErrorKind::Unavailable, "failed"),
    };
    let mut rpc = RpcError::of(kind, format!("{e:#}"));
    rpc.data = Some(json!({"park": why}));
    rpc
}

/// A [`ParkError`] that came back over the peer link, or a failure to reach the owner.
fn park_error_from_rpc(e: RpcError) -> ParkError {
    match e.data.as_ref().and_then(|d| d["park"].as_str()) {
        Some("in_turn") => ParkError::InTurn,
        Some("stopped") => ParkError::Stopped,
        Some("woke") => ParkError::Woke,
        _ => ParkError::Failed(anyhow::anyhow!(e.message)),
    }
}

async fn suspend(state: &AppState, id: Uuid, why: &str) -> anyhow::Result<()> {
    state.placement.suspend(&id.to_string()).await?;
    state.events.emit(id, crate::events::parked(why));
    trace_stretch(state, id, "parked", Some(why)).await;
    // A parked session holds no listener; waking applies its policy again. Startup releases what's left here.
    // It's parked already, so no apply after this one gives its pod egress again.
    if let Err(e) = state.hub.release_egress(id, &*state.enforcer).await {
        tracing::warn!(session = %id, error = %e, "releasing a parked session's egress");
    }
    Ok(())
}

/// Ends the session's active stretch, as its pod went (`parked`, with why, or `stopped`), and writes it as a span
/// from when the pod came up (#487).
async fn trace_stretch(state: &AppState, id: Uuid, end: &'static str, parked: Option<&str>) {
    state.traces.start_ended(id, end);
    let (started, woken) = match db::end_stretch(&state.db, id).await {
        Ok(Some(stretch)) => stretch,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "ending a session's active stretch");
            return;
        }
    };
    let mut span =
        crate::traces::Written::new("sloppod.session.active", started, chrono::Utc::now())
            .attribute("sloppod.wake.why", woken)
            .attribute("sloppod.session.end", end);
    if let Some(why) = parked {
        span = span
            .attribute("sloppod.park.why", why.to_owned())
            .attribute("sloppod.session.finished", why == "finished");
    }
    state.traces.finished_about(id, span);
}

/// How long a session has to have been quiet before its pod is replaced for a newer session image.
const ROLL_AFTER_IDLE: chrono::Duration = chrono::Duration::minutes(15);
/// The same, for a session whose supervisor doesn't say whether the agent has commands running (one from before it
/// could), so it's given longer for background work to finish.
const ROLL_AFTER_IDLE_UNKNOWN: chrono::Duration = chrono::Duration::hours(2);
/// The same, for a session whose agent was asked to make room for the image (#416): long enough that the supervisor's
/// count of the agent's commands covers anything the last turn started in the background.
const ROLL_AFTER_NUDGE: chrono::Duration =
    chrono::Duration::seconds(3 * sloppod_protocol::link::COMMANDS_EVERY.as_secs() as i64);

/// How long a session's pod may run an older image before its agent is asked to find a quiet moment (#230).
const NUDGE_AFTER: chrono::Duration = chrono::Duration::hours(24);

/// Whether a session that can't be given a new pod yet should be asked to find a quiet moment: its pod has run an
/// older image for long enough, and its agent hasn't been asked to move off that image yet (`nudged`, what it was
/// last asked to move off). The notice only goes while no turn is running, so it interrupts none.
fn due_for_nudge(
    pod_made: Option<chrono::DateTime<chrono::Utc>>,
    running: Option<&str>,
    current: &str,
    nudged: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    running.is_some_and(|image| image != current && nudged != Some(image))
        && pod_made.is_some_and(|made| now - made >= NUDGE_AFTER)
}

const NUDGE: &str = "sloppod: a newer session image is out, and your pod has run the old one for over a day. It's \
                     replaced the next time the session is quiet (idle, nothing queued, no commands running). When it \
                     suits your work, stop what you run in the background so that can happen; whatever still runs \
                     then is ended, and you're told what.";

/// Whether a session's pod is due to be replaced for the current session image: it runs another, and the session
/// is quiet enough that the replacement interrupts nothing. `busy` is [`Hub::busy`](crate::session::Hub::busy).
/// A session whose agent was asked to make room, while its pod runs the image it runs now, is replaced as soon as it's quiet (#416), once its
/// supervisor has had time to report what the last turn left running: a busy one gets a notice every few minutes, so
/// it's never quiet for long. Others have to have been quiet for a while, as their agent might be about to pick work
/// up again.
fn due_for_image(
    session: &db::SessionRow,
    running: Option<&str>,
    current: &str,
    busy: Option<bool>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    // Asked to leave the image its pod runs, whichever image is current now: every merge publishes one.
    let nudged = running.is_some() && session.image_nudged.as_deref() == running;
    let quiet_for = match busy {
        Some(true) => return false,
        Some(false) if nudged => ROLL_AFTER_NUDGE,
        Some(false) => ROLL_AFTER_IDLE,
        None => ROLL_AFTER_IDLE_UNKNOWN,
    };
    session.phase() == sloppod_protocol::api::Phase::Idle
        && now - session.active_at >= quiet_for
        && running.is_some_and(|image| image != current)
}

/// How long a copied workspace's volume may go unprovisioned before the runtime gives up on the copy and places the
/// session fresh (#478). A clone the storage class takes is provisioned in seconds; one it doesn't stays pending
/// forever, and the session would wait on a pod that can never start.
const COPY_MAY_TAKE: chrono::Duration = chrono::Duration::minutes(2);

/// Whether a copied workspace's volume never arrived (#478): the claim is there, nothing has been provisioned for it,
/// and the session has been starting long enough that a clone the cluster takes would have been. A claim that isn't
/// there yet isn't this — the placement is still making it.
fn copy_stuck(
    started: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
    volume: Option<&sloppod_contracts::Volume>,
) -> bool {
    match volume {
        Some(volume) => volume.capacity.is_none() && now - started >= COPY_MAY_TAKE,
        None => false,
    }
}

/// Gives up on a session's copied workspace (#478) and gives back the session as it now is — its row asks for no
/// copy, so the placement that follows asks for a fresh volume — or nothing when there's nothing to give up on. Its
/// objects are removed, the Sandbox taking the unprovisioned claim with it; a removal that fails is tried again by
/// the next sweep, since the session waits for a fresh placement either way.
async fn drop_copy(
    placement: &dyn sloppod_contracts::PlacementBackend,
    db: &sqlx::PgPool,
    session: &db::SessionRow,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<db::SessionRow> {
    let id = session.id;
    let volume = match placement.volume(&id.to_string()).await {
        Ok(volume) => volume,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "reading a copied workspace's volume");
            return None;
        }
    };
    if !copy_stuck(session.created_at, now, volume.as_ref()) {
        return None;
    }
    tracing::warn!(
        session = %id, from = ?session.workspace_copied_from,
        "a copied workspace never provisioned; placing a fresh one"
    );
    if let Err(e) = db::drop_workspace_copy(db, id).await {
        tracing::warn!(session = %id, error = %e, "giving up on a workspace copy that never provisioned");
        return None;
    }
    if let Err(e) = placement.delete(&id.to_string()).await {
        tracing::warn!(session = %id, error = %e, "removing a copied session's objects; the next sweep tries again");
    }
    // Read back rather than handed on: the row is what says what the next placement asks for.
    match db::get_session(db, id).await {
        Ok(Some(row)) => Some(row),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "reading a session after giving up on its copied workspace");
            None
        }
    }
}

/// Where a session whose copied workspace was given up on stands (#478): what the copy left is still being removed,
/// or a fresh workspace is being brought up.
pub const COPY_DROPPING: &str = "dropping";
pub const COPY_PLACING: &str = "placing";

/// Carries a session whose copied workspace was given up on a step further (#478), and says whether it's done with
/// the fallback.
///
/// While it's `dropping`, what the copy left is removed — asked for again by every sweep — and nothing is placed: a
/// placement applied to a Sandbox that's on its way out goes with it, and the session with it. Once the cluster says
/// it's all gone the session moves to `placing`, which is recorded before the placement so a failure or a restart
/// during it is retried without removing anything again. In `placing` the placement is applied — again is fine, it's
/// an apply, and a restart's reconciliation may have placed the session already — and the stage is cleared. The
/// removal is never repeated from `placing` on, so the volume a retry sees is the session's own.
async fn advance_dropped_copy<F, Fut>(
    placement: &dyn sloppod_contracts::PlacementBackend,
    db: &sqlx::PgPool,
    session: &db::SessionRow,
    place: F,
) -> bool
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let id = session.id;
    // Only a session the fallback is under way for: one done with it since it was read isn't removed again.
    let placing = match session.workspace_copy_stage.as_deref() {
        Some(COPY_PLACING) => true,
        Some(COPY_DROPPING) => false,
        _ => return false,
    };
    if !placing {
        match placement.removed(&id.to_string()).await {
            Ok(true) => {
                if let Err(e) = db::begin_workspace_placing(db, id).await {
                    tracing::warn!(session = %id, error = %e, "moving on to placing a session fresh");
                    return false;
                }
            }
            // Still there, or still being deleted: asked for again, and the next sweep looks.
            Ok(false) => {
                if let Err(e) = placement.delete(&id.to_string()).await {
                    tracing::warn!(session = %id, error = %e, "removing what a copied workspace left");
                }
                return false;
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "reading what a copied workspace left");
                return false;
            }
        }
    }
    if let Err(e) = place().await {
        tracing::warn!(session = %id, error = %e, "placing a session whose workspace copy was given up on");
        return false;
    }
    match db::finish_workspace_fresh(db, id).await {
        Ok(()) => true,
        Err(e) => {
            // Placed, but the row still waits: the next sweep places it again, which the placement takes, and
            // removes nothing — the volume there is the session's own by now.
            tracing::warn!(session = %id, error = %e, "finishing a fresh placement after a dropped workspace copy");
            false
        }
    }
}

/// Gives up on the copies that never provisioned (#478) — the storage class doesn't clone, or the clone keeps
/// failing — and places those sessions fresh, telling them: better a fresh workspace they know about than a pod that
/// never starts. Each step is retried until it lands, so a removal or a placement that fails doesn't leave a session
/// with no objects and nothing looking for it.
pub async fn sweep_copied_workspaces(state: &AppState) {
    // Each claimed first (ADR 38): a replica that read a session's stage before another moved it on would remove what
    // the other had just placed.
    let list = |only| async move { Ok(db::copied_workspaces(&state.db, claims::id(only)?).await?) };
    let key = |(id, _): &(Uuid, Uuid)| id.to_string();
    let now = chrono::Utc::now();
    let (db, replica) = (&state.db, state.replica);
    claims::each_claimed(db, replica, kinds::COPIED_WORKSPACE, list, key, |(id, _), _| async move {
        let Ok(Some(session)) = db::get_session(&state.db, id).await else {
            return;
        };
        if drop_copy(&*state.placement, &state.db, &session, now)
            .await
            .is_some()
        {
            tracing::info!(session = %id, "gave up on a copied workspace that never provisioned");
        }
    })
    .await;
    // Listed after the pass above, so a copy dropped just now is placed in this same sweep.
    let list =
        |only| async move { Ok(db::copies_awaiting_fresh(&state.db, claims::id(only)?).await?) };
    let key = |(id, _): &(Uuid, String)| id.to_string();
    let (db, replica) = (&state.db, state.replica);
    claims::each_claimed(db, replica, kinds::COPIED_WORKSPACE, list, key, |(id, _), _| async move {
        let Ok(Some(session)) = db::get_session(&state.db, id).await else {
            return;
        };
        if !advance_dropped_copy(&*state.placement, &state.db, &session, || {
            place(state, &session, "started")
        })
        .await
        {
            return;
        }
        tracing::info!(session = %id, "placed a session fresh: its copied workspace never provisioned");
        state
            .hub
            .notify_or_record(
                id,
                "Workspace",
                "sloppod: this session's workspace couldn't be copied from its parent's, so it starts with a fresh \
                 one; its tools and caches are installed again."
                    .to_owned(),
            )
            .await;
    })
    .await;
}

/// Gives idle sessions whose pods run an older session image a new pod (#28). The pod is deleted and the Sandbox's
/// controller starts a new one from the current spec, the same path an evicted pod takes: the supervisor reports and
/// syncs on its way out, and the agent resumes its conversation in the new pod. Only the sessions this replica owns
/// (ADR 38).
pub async fn roll_images(state: &AppState) {
    // A pod replaced now would take room one that can't be placed is waiting for, or wait itself (#454).
    if crate::room::short_of_room(&state.placement.unschedulable()) {
        return;
    }
    let sessions = match db::active_sessions(&state.db).await {
        Ok(sessions) => sessions,
        Err(e) => {
            tracing::error!(error = %e, "listing sessions to roll onto the new image");
            return;
        }
    };
    let current = &state.config.session_image;
    for session in state.hub.owned(sessions, |s| s.id).await {
        let pod = state.pods.session_pod(session.id);
        let running = pod.as_ref().map(|pod| pod.image.clone());
        let busy = state.hub.busy(session.id).await;
        let now = chrono::Utc::now();
        if !due_for_image(&session, running.as_deref(), current, busy, now) {
            // Recorded only once it's sent: a session busy with a turn now is asked at a later sweep.
            if due_for_nudge(
                pod.and_then(|pod| pod.made),
                running.as_deref(),
                current,
                session.image_nudged.as_deref(),
                now,
            ) && let Some(running) = running.as_deref()
                && state
                    .hub
                    .notify_when_idle(session.id, None, NUDGE.to_owned())
                    .await
                && let Err(e) = db::set_image_nudged(&state.db, session.id, running).await
            {
                tracing::warn!(session = %session.id, error = %e, "recording that a session was asked to make room for an image");
            }
            continue;
        }
        let id = session.id.to_string();
        let replaced = state
            .hub
            .replace_pod(session.id, || async {
                // Its Sandbox is given the current image first: the replica that owns the session may have claimed it
                // as its supervisor linked, placing nothing, rather than placed it since the image changed (ADR 38).
                place(state, &session, "image").await?;
                state.placement.replace_pod(&id).await?;
                Ok(())
            })
            .await;
        match replaced {
            Ok(true) => {
                tracing::info!(session = %session.id, from = ?running, to = %current, "replaced an idle session's pod for the new image");
                state
                    .events
                    .emit(session.id, crate::events::restarted("pod", "image"));
            }
            // Something started meanwhile; the next sweep looks again.
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(session = %session.id, error = %e, "replacing a session's pod")
            }
        }
    }
}

/// How long a work session has to have been quiet, with commands of its agent running, before the agent is asked about
/// them.
const COMMANDS_ASK_AFTER: chrono::Duration = chrono::Duration::minutes(20);

/// Whether a work session has been idle long enough that commands its agent left running may be stuck: a hung test, a
/// server or watcher that never exits. Running commands hold off every automatic park, so the session would keep its
/// pod and its work item's claim until a person noticed.
fn due_to_ask_about_commands(session: &db::SessionRow, now: chrono::DateTime<chrono::Utc>) -> bool {
    session.kind == sloppod_protocol::api::SessionKind::Work
        && session.deleted_at.is_none()
        && session.phase() == sloppod_protocol::api::Phase::Idle
        && now - session.active_at >= COMMANDS_ASK_AFTER
}

fn commands_notice(lines: &[String]) -> String {
    let mut text = format!(
        "sloppod: this session has been idle for over {} minutes with commands of yours running in the background",
        COMMANDS_ASK_AFTER.num_minutes()
    );
    if lines.is_empty() {
        text.push('.');
    } else {
        text.push(':');
        for line in lines {
            text.push_str(&format!("\n- `{line}`"));
        }
    }
    text.push_str(
        "\n\nWhile they run, the session isn't parked, so it keeps its pod and its work items. If they're meant to \
         run this long, leave them and end your turn; if they've hung or aren't needed, stop them, then carry on or say \
         you're stopping. You're asked once about these.",
    );
    text
}

/// Asks the agents of work sessions long idle with commands running about them, once per stretch of them running
/// ([`Hub::ask_about_commands`](crate::session::Hub::ask_about_commands)), among the sessions this replica owns
/// (ADR 38).
pub async fn ask_about_commands(state: &AppState) {
    let sessions = match db::active_sessions(&state.db).await {
        Ok(sessions) => sessions,
        Err(e) => {
            tracing::error!(error = %e, "listing sessions to ask about their commands");
            return;
        }
    };
    let now = chrono::Utc::now();
    for session in state.hub.owned(sessions, |s| s.id).await {
        if due_to_ask_about_commands(&session, now)
            && state
                .hub
                .ask_about_commands(session.id, commands_notice)
                .await
        {
            tracing::info!(session = %session.id, "asked an idle session about the commands it left running");
        }
    }
}

/// Brings a parked session back: its pod starts again and the agent resumes its conversation. Other sessions are
/// left as they are, and a deleted one stays parked until it's restored. `why` is logged, so a wake can be traced to
/// what asked for it.
pub async fn wake(state: &AppState, session: &db::SessionRow, why: &str) -> anyhow::Result<()> {
    wake_as(state, session, why, By::Hand, None)
        .await
        .map(|_| ())
}

/// Wakes a parked session like [`wake`], for news it has to act on (#539): once it has dealt with it and gone quiet,
/// with nothing raised for the user, [`park_settled`] parks it again.
pub async fn wake_for_news(
    state: &AppState,
    session: &db::SessionRow,
    why: &str,
) -> anyhow::Result<()> {
    wake_as(state, session, why, By::News, None)
        .await
        .map(|_| ())
}

/// Wakes a parked session for news about its own work, as [`wake_for_news`] does: a pull request it opened or its
/// proposal decided. Unlike other news, it wakes one held after its autopilot run, so the work the run left all but
/// done can be seen through; the session stays held (ADR 32's note of 2026-12-10).
pub async fn wake_for_own_work(
    state: &AppState,
    session: &db::SessionRow,
    why: &str,
) -> anyhow::Result<()> {
    wake_as(state, session, why, By::OwnWork, None)
        .await
        .map(|_| ())
}

/// Wakes a parked session for its owner's press of Wake on a preview's parked page (ADR 34), unless, by the row read
/// under the transition lock, it's deleted or archived or being archived, or, checked under that lock too, `login` no
/// longer holds: a preview never resumes an archive, which ends its logins, nor wakes for a login ended while it
/// waited for the lock. Whether it woke it.
pub async fn wake_from_preview(
    state: &AppState,
    session: &db::SessionRow,
    login: &sloppod_db::previews::Login,
) -> anyhow::Result<bool> {
    wake_as(
        state,
        session,
        "the user woke it from a preview",
        By::Preview,
        Some(login),
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum By {
    Hand,
    News,
    OwnWork,
    Preview,
}

impl By {
    const ALL: [By; 4] = [By::Hand, By::News, By::OwnWork, By::Preview];

    /// Its name on the peer link (`Call::Wake`).
    fn name(self) -> &'static str {
        match self {
            By::Hand => "hand",
            By::News => "news",
            By::OwnWork => "own_work",
            By::Preview => "preview",
        }
    }
}

/// Wakes session `id` as another replica asked, forwarding it here as the session's owner (ADR 38): `how` is the
/// [`By`] it was asked as, and `login` a preview's login for a wake from a preview. Whether it woke it.
pub async fn wake_forwarded(
    state: &AppState,
    id: Uuid,
    why: &str,
    how: &str,
    login: Option<sloppod_db::previews::Login>,
) -> anyhow::Result<bool> {
    let by = By::ALL
        .into_iter()
        .find(|by| by.name() == how)
        .ok_or_else(|| anyhow::anyhow!("no such way to wake a session: {how}"))?;
    let Some(session) = db::get_session(&state.db, id).await? else {
        anyhow::bail!("the session is gone");
    };
    wake_as(state, &session, why, by, login.as_ref()).await
}

/// Whether a wake `by` gets past autopilot's hold (ADR 32). Once its run has ended, only the owner or the next run wakes
/// a session, and news waits for then; but news about its own work (a pull request it opened or set to merge, its
/// proposal decided) wakes it anyway (the note of 2026-12-10), and the session stays held. Asked once the session is
/// sure to wake otherwise, so only a wake that's attempted is counted, on the run it gives back in [`Past::Noted`].
async fn past_hold(db: &sqlx::PgPool, id: Uuid, by: By, why: &str) -> sqlx::Result<Past> {
    if !matches!(by, By::News | By::OwnWork) || !sloppod_db::autopilot::held(db, id).await? {
        return Ok(Past::Free);
    }
    if by != By::OwnWork {
        tracing::info!(session = %id, why, "not waking a session held after its autopilot run");
        return Ok(Past::Held);
    }
    let noted = sloppod_db::autopilot::note_held_wake(db, id).await?;
    if noted.is_none() {
        tracing::info!(session = %id, why, "not waking a held session that isn't one of its run's, or no longer held");
    }
    Ok(noted.map_or(Past::Held, Past::Noted))
}

/// What [`past_hold`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Past {
    /// Nothing holds the wake back.
    Free,
    /// Held: it doesn't wake.
    Held,
    /// Held, and woken for its own work, counted on this run's row.
    Noted(Uuid),
}

impl Past {
    fn wakes(self) -> bool {
        self != Past::Held
    }
}

async fn wake_as(
    state: &AppState,
    session: &db::SessionRow,
    why: &str,
    by: By,
    login: Option<&sloppod_db::previews::Login>,
) -> anyhow::Result<bool> {
    // At the session's owner, if that's another replica (ADR 38).
    let forwarded = state
        .hub
        .forward(session.id, || Call::Wake {
            why: why.to_owned(),
            how: by.name().to_owned(),
            login: login.cloned(),
        })
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    if let Some(woke) = forwarded {
        return Ok(woke.as_bool().unwrap_or(false));
    }
    let news = matches!(by, By::News | By::OwnWork);
    let requested = chrono::Utc::now();
    // An archived one, or one whose archiving was even asked for, is resumed by the owner or a message, not by news or a
    // preview (ADR 25): the news waits for then, and archiving ends a preview's logins. Decided on the row under the
    // transition lock, so an archive that begins after `session` was read holds it back too.
    let woke = std::sync::atomic::AtomicBool::new(false);
    let may = |current: &db::SessionRow| {
        let archived = current.archived_for_news();
        let may = match by {
            By::Hand => true,
            By::News | By::OwnWork => !archived,
            By::Preview => !archived && current.deleted_at.is_none(),
        };
        if !may {
            tracing::info!(session = %current.id, why, "not waking an archived session");
        }
        may
    };
    let noted = std::sync::Mutex::new(None);
    let check = || async {
        let holds = match login {
            Some(login) => sloppod_db::previews::holds(&state.db, login).await?,
            None => {
                let past = past_hold(&state.db, session.id, by, why).await?;
                if let Past::Noted(run) = past {
                    *noted.lock().unwrap() = Some(run);
                }
                past.wakes()
            }
        };
        woke.store(holds, std::sync::atomic::Ordering::Relaxed);
        Ok(holds)
    };
    let woken = state
        .hub
        .wake_if_checked(session.id, may, check, || async {
            let placed = async {
                tracing::info!(session = %session.id, why, "waking a parked session");
                state.traces.start_requested(session.id, why, requested);
                // Under the session's transition lock, which deleting parks it under too.
                let current = db::get_session(&state.db, session.id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("the session is gone"))?;
                if current.deleted_at.is_some() {
                    anyhow::bail!("the session is deleted; restore it from Settings first");
                }
                // An archived session is resumed: placed afresh, once what archiving removed is gone, its repositories
                // cloned at their session branches and its transcript restored from the runtime's copy (ADR 1). One whose
                // archiving didn't finish is archived first. Either can fail, leaving it archived for another try.
                if current.archive_started_at.is_some() {
                    finish_archive(&*state.placement, &state.db, session.id, |archived| {
                        release_archived(state, archived)
                    })
                    .await?;
                }
                if current.archived_at.is_some() || current.archive_started_at.is_some() {
                    await_removed(&*state.placement, session.id, REMOVAL_MAY_TAKE).await?;
                }
                // Woken by the owner, a held session is theirs again; a run that wakes one has taken it over first.
                if !news {
                    sloppod_db::autopilot::release_held(&state.db, session.id).await?;
                }
                db::set_woken_for_news(&state.db, session.id, news).await?;
                // Woken for news, it parks again for its open waits once it has dealt with it (#72).
                if news {
                    sloppod_db::waits::set_parks(&state.db, session.id, true).await?;
                }
                db::end_archive_quiet(&state.db, session.id).await?;
                // Woken, it has more to do, and declares itself done again once it has: told so with what reaches it next.
                if db::set_finished(&state.db, session.id, None).await? {
                    state.hub.note_finish_taken_back(session.id).await;
                }
                place(state, &current, why).await?;
                db::set_unarchived(&state.db, session.id).await?;
                // Its egress was applied while it still counted as archived: again now, which makes its own namespace afresh
                // (ADR 13, 2026-12-22).
                if current.archived_at.is_some() || current.archive_started_at.is_some() {
                    reapply_egress(state, session.id);
                }
                state
                    .events
                    .emit(session.id, crate::events::woken(why, news));
                Ok::<_, anyhow::Error>(())
            }
            .await;
            // Shown on the session, which stays parked, until a start gets its agent up: a wake for news that keeps
            // failing gives up in time (the hub's `wake_for_news`), and nothing else would say it can't wake. Kept
            // under the transition, so a later wake whose agent comes up clears it after, not before.
            if let Err(e) = &placed {
                crate::link::agent_failed(
                    state,
                    session.id,
                    "The session couldn't wake",
                    &format!("Waking it failed: {e:#}"),
                )
                .await;
            }
            placed
        })
        .await;
    if let Err(e) = woken {
        state.traces.start_failed(session.id, &e);
        // Parked again, a held session's wake for its own work isn't one the controller should leave up.
        let run = noted.lock().unwrap().take();
        if let Some(run) = run
            && let Err(e) =
                sloppod_db::autopilot::unnote_held_wake(&state.db, session.id, run).await
        {
            tracing::warn!(session = %session.id, error = %e, "taking back a held session's failed wake");
        }
        return Err(e);
    }
    Ok(woke.load(std::sync::atomic::Ordering::Relaxed))
}

/// Wakes a parked session for what's queued for its agent, as the hub asks. For news, a deleted session stays as it
/// is, and so does a sub-session whose tree runs as many as ADR 27 allows: the news waits for its next wake.
pub async fn wake_queued(state: &AppState, id: Uuid, why: WakeFor) -> anyhow::Result<()> {
    let Some(session) = db::get_session(&state.db, id).await? else {
        return Ok(());
    };
    match why {
        WakeFor::Message => return wake(state, &session, "a message is queued for it").await,
        WakeFor::LimitReset => {
            return wake(state, &session, "its wait for a usage limit ended").await;
        }
        WakeFor::News | WakeFor::OwnWork => {}
    }
    if session.phase() != sloppod_protocol::api::Phase::Parked || session.deleted_at.is_some() {
        return Ok(());
    }
    let news = || async {
        if why == WakeFor::OwnWork {
            wake_for_own_work(state, &session, "news about its own work").await
        } else {
            wake_for_news(state, &session, "news it has to act on").await
        }
    };
    if session.parent_id.is_none() {
        return news().await;
    }
    let woke = within_tree_limit(&sloppod_base::locks::LOCKS, &state.db, id, news).await?;
    if !woke {
        tracing::info!(session = %id, "not waking a sub-session for news: its tree runs as many as it may");
    }
    Ok(())
}

/// Runs `wake` for sub-session `id` if its tree runs fewer than ADR 27 allows, and says whether it did. Under the lock
/// that spawning and messaging sub-sessions take, the tree's across replicas, so two wakes can't both take its last
/// place.
async fn within_tree_limit<F, Fut>(
    locks: &sloppod_base::locks::Locks,
    db: &sqlx::PgPool,
    id: Uuid,
    wake: F,
) -> anyhow::Result<bool>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let _tree = crate::subsessions::lock_tree(locks, db, id).await?;
    if db::running_in_tree(db, id).await? >= crate::subsessions::MAX_RUNNING {
        return Ok(false);
    }
    wake().await?;
    Ok(true)
}

/// The user wrote to the session: it's theirs again, not one woken for news (#539) to park once it's dealt with it.
pub async fn user_spoke(state: &AppState, id: Uuid) {
    // Nor held after its autopilot run (ADR 32), as waking it would have let it go: one up for news about its own work
    // is written to without a wake.
    if let Err(e) = sloppod_db::autopilot::release_held(&state.db, id).await {
        tracing::warn!(session = %id, error = %e, "letting go of a held session the user wrote to");
    }
    if let Err(e) = db::set_woken_for_news(&state.db, id, false).await {
        tracing::warn!(session = %id, error = %e, "noting the user wrote to a session");
    }
    // Nor does it park for its waits (#72).
    if let Err(e) = sloppod_db::waits::set_parks(&state.db, id, false).await {
        tracing::warn!(session = %id, error = %e, "noting the user wrote to a waiting session");
    }
}

/// How long a session woken for news (#539), or whose work has landed (#509), has to have been quiet before it's
/// parked.
const SETTLED_AFTER: chrono::Duration = chrono::Duration::minutes(5);

/// How long a session that declared itself done has to have been quiet before it settles: its own word stands in for
/// most of [`SETTLED_AFTER`], but a user who answers its last reply straight away still finds it up.
const FINISHED_AFTER: chrono::Duration = chrono::Duration::minutes(1);

/// Parks the work sessions that are done for now, quiet for [`SETTLED_AFTER`] with nothing waiting on the user: those
/// whose pull requests have all merged or closed, or that declared themselves done (quiet for [`FINISHED_AFTER`]),
/// which settle (#509), and those
/// woken for news (#539) that have dealt with it. One that raised something for the user stays up until that's dealt
/// with too. Only the sessions this replica owns (ADR 38).
pub async fn park_settled(state: &AppState) {
    let now = chrono::Utc::now();
    let quiet_since = now - SETTLED_AFTER;
    let landed = db::settled_after_pulls(&state.db, quiet_since, now - FINISHED_AFTER)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "listing sessions whose pull requests have landed");
            Vec::new()
        });
    let landed = state.hub.owned(landed, |s| s.id).await;
    for session in &landed {
        // Noted before it parks, so the parked session as the UIs hear of it is a settled one.
        if let Err(e) = db::set_settled(&state.db, session.id, true).await {
            tracing::warn!(session = %session.id, error = %e, "noting a session settled");
            continue;
        }
        // One that declared itself done parks as `finished`; its pull requests, if any, have landed either way.
        let why = if session.finished_at.is_some() {
            "finished"
        } else {
            "pull_requests_landed"
        };
        let parked = match park_quiet(state, session, why).await {
            Ok(parked) => parked,
            Err(e) => {
                tracing::info!(session = %session.id, error = %e, "not settling a session now");
                false
            }
        };
        if parked {
            tracing::info!(session = %session.id, why, "settled a session");
            // Its status said what it was doing; a settled session is done (ADR 35).
            match db::set_status(&state.db, session.id, None).await {
                Ok(true) => state.hub.broadcast_session(session.id).await,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(session = %session.id, error = %e, "clearing a settled session's status")
                }
            }
        } else if let Err(e) = db::set_settled(&state.db, session.id, false).await {
            tracing::warn!(session = %session.id, error = %e, "taking back a session's settling");
        }
    }
    let settled = match db::settled_after_news(&state.db, quiet_since).await {
        Ok(settled) => state.hub.owned(settled, |s| s.id).await,
        Err(e) => {
            tracing::warn!(error = %e, "listing sessions woken for news");
            return;
        }
    };
    for session in settled {
        if landed.iter().any(|s| s.id == session.id) {
            continue;
        }
        match park_quiet(state, &session, "news_dealt_with").await {
            Ok(true) => {
                tracing::info!(session = %session.id, "parked a session that dealt with its news")
            }
            Ok(false) => {}
            Err(e) => {
                tracing::info!(session = %session.id, error = %e, "not parking a session that dealt with its news now")
            }
        }
    }
}

/// Parks the work sessions idle for longer than the cluster's `session.parkAfter` (ADR 25): no turn, nothing queued,
/// no permission request of the agent's open (an `ask_user` question holds only a sub-session or one its autopilot run holds, whose answer may not wake either), and none of the agent's commands running. Pinned ones too: parking keeps
/// everything, and a message wakes them. No turn is taken for it. Those with nothing at stake park sooner, after
/// `session.parkClearAfter` ([`db::idle_and_clear_since`]): a backstop for an agent that didn't declare its session
/// done. Only the sessions this replica owns (ADR 38).
pub async fn park_idle(state: &AppState) {
    let now = chrono::Utc::now();
    if let Some(after) = state.config.session_park_clear_after.get() {
        match db::idle_and_clear_since(&state.db, now - after).await {
            Ok(sessions) => park_all_idle(state, sessions, "idle_clear").await,
            Err(e) => {
                tracing::warn!(error = %e, "listing idle sessions with nothing at stake to park")
            }
        }
    }
    if let Some(after) = state.config.session_park_after.get() {
        match db::idle_since(&state.db, now - after).await {
            Ok(sessions) => park_all_idle(state, sessions, IDLE).await,
            Err(e) => tracing::warn!(error = %e, "listing idle sessions to park"),
        }
    }
}

async fn park_all_idle(state: &AppState, sessions: Vec<db::SessionRow>, why: &'static str) {
    for session in state.hub.owned(sessions, |s| s.id).await {
        match park_quiet(state, &session, why).await {
            Ok(true) => tracing::info!(session = %session.id, why, "parked an idle session"),
            Ok(false) => {}
            Err(e) => {
                tracing::info!(session = %session.id, error = %e, "not parking an idle session now")
            }
        }
    }
}

/// Archives the parked sessions due for it (ADR 25): those the owner asked to have archived, those whose archiving
/// began and didn't finish, and those parked and quiet for the cluster's `session.archiveAfter` that aren't pinned
/// and whose last checkout report read every checkout and shows no work unpushed. Then checks one that has no such
/// report ([`check_for_archive`]).
pub async fn archive_parked(state: &AppState) {
    let quiet_since = archive_quiet_since(state);
    // Each claimed first, so another replica archiving at the same time archives others (ADR 38).
    let list = |only| async move {
        Ok(db::due_for_archive(&state.db, quiet_since, claims::id(only)?).await?)
    };
    let key = |session: &db::SessionRow| session.id.to_string();
    claims::each_claimed(
        &state.db,
        state.replica,
        kinds::ARCHIVE,
        list,
        key,
        |session, _| async move {
            match archive(state, session.id, quiet_since).await {
                Ok(true) => tracing::info!(session = %session.id, "archived a parked session"),
                // Its pod is still going, it isn't due any more, or it woke meanwhile; the next sweep looks again.
                Ok(false) => {}
                Err(e) => tracing::warn!(session = %session.id, error = %e, "archiving a session"),
            }
        },
    )
    .await;
    if let Some(quiet_since) = quiet_since {
        // By one replica at a time, as one session at a time is checked.
        let list = |_| async move { Ok(vec![quiet_since]) };
        let key = |_: &chrono::DateTime<chrono::Utc>| String::new();
        claims::each_claimed(
            &state.db,
            state.replica,
            kinds::ARCHIVE_CHECK,
            list,
            key,
            |quiet_since, _| check_for_archive(state, quiet_since),
        )
        .await;
    }
}

/// Why a session is woken, and parked again, to check it for archiving.
const ARCHIVE_CHECK: &str = "archive_check";

/// How long a check for archiving holds the next one back: one whose session never comes up holds none back for long.
const ARCHIVE_CHECK_MAY_TAKE: chrono::Duration = chrono::Duration::minutes(10);

/// Takes the final checkout report of parked sessions that would be archived by time but have none (ADR 25), so
/// that the next sweep archives one whose work it shows all pushed: those parked before the report was taken as the
/// pod stops, which would otherwise be left for the owner to archive one by one. Each is woken once, without a turn,
/// and parked again as soon as it's idle, which takes the report. One at a time, so they don't crowd the cluster; and
/// its quiet still counts from before the wake unless a turn or another wake comes meanwhile.
async fn check_for_archive(state: &AppState, quiet_since: chrono::DateTime<chrono::Utc>) {
    log_held_from_archive(state, quiet_since).await;
    match db::checked_for_archive(&state.db).await {
        Ok(checked) => {
            for session in checked {
                match park_quiet(state, &session, ARCHIVE_CHECK).await {
                    Ok(true) => {
                        tracing::info!(session = %session.id, "parked a session checked for archiving")
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::info!(session = %session.id, error = %e, "not parking a session checked for archiving now")
                    }
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "listing sessions checked for archiving"),
    }
    match db::archive_check_running(&state.db, chrono::Utc::now() - ARCHIVE_CHECK_MAY_TAKE).await {
        Ok(false) => {}
        Ok(true) => return,
        Err(e) => {
            tracing::warn!(error = %e, "asking whether a session is being checked for archiving");
            return;
        }
    }
    let due = match db::due_for_archive_check(&state.db, quiet_since).await {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!(error = %e, "listing parked sessions to check for archiving");
            return;
        }
    };
    // A sub-session whose tree runs as many as it may is passed over for the next.
    for session in due {
        let woke = if session.parent_id.is_none() {
            wake_to_check(state, &session).await.map(|()| true)
        } else {
            within_tree_limit(&sloppod_base::locks::LOCKS, &state.db, session.id, || {
                wake_to_check(state, &session)
            })
            .await
        };
        match woke {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(session = %session.id, error = %e, "waking a session to check it for archiving");
                return;
            }
        }
    }
}

/// The holds on archiving logged already, by session, so each is logged once while it lasts rather than every sweep.
/// A replica's own: one that takes the checks over logs what's held again, once.
static LOGGED_HOLDS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<Uuid, std::collections::HashSet<&'static str>>>,
> = std::sync::LazyLock::new(Default::default);

/// Logs, once each, why the parked sessions quiet for long enough are held back from archiving
/// ([`db::held_from_archive`]), so the logs say what keeps their volumes.
async fn log_held_from_archive(state: &AppState, quiet_since: chrono::DateTime<chrono::Utc>) {
    let held = match db::held_from_archive(&state.db, quiet_since).await {
        Ok(held) => held,
        Err(e) => {
            tracing::warn!(error = %e, "listing parked sessions held back from archiving");
            return;
        }
    };
    let logged = LOGGED_HOLDS.lock().unwrap().clone();
    let mut holds = Vec::with_capacity(held.len());
    for h in &held {
        let mut reasons = h.reasons();
        let logged = logged.get(&h.id);
        // Asked only of a hold not logged yet, so not every sweep.
        if waits_for_pod(&reasons, logged)
            && !state
                .placement
                .pod_gone(&h.id.to_string())
                .await
                .unwrap_or(false)
        {
            reasons.retain(|r| !unlogged_report_hold(r, logged));
        }
        holds.push((h.id, reasons));
    }
    let new = new_holds(&mut LOGGED_HOLDS.lock().unwrap(), holds);
    for (session, reason) in new {
        let kind = reason.kind();
        match reason {
            db::HoldReason::NoFinalReport(missing) => {
                let missing = missing.as_str();
                tracing::info!(%session, reason = kind, missing, "a parked session is held back from archiving");
                tracing::warn!(%session, missing, "a parked session has no final checkout report and has had its one check for archiving: it stays parked until it stops again with a final report or its owner archives it");
            }
            db::HoldReason::Unpushed(checkouts) => {
                let checkouts = checkouts.join(", ");
                tracing::info!(%session, reason = kind, checkouts, "a parked session is held back from archiving");
            }
            db::HoldReason::Waiting | db::HoldReason::HeldAfterRun | db::HoldReason::Question => {
                tracing::info!(%session, reason = kind, "a parked session is held back from archiving");
            }
        }
    }
}

/// Whether a hold among `reasons`, not `logged` yet, is about the final checkout report: that arrives as the pod stops,
/// after the session is saved as parked, so what it lacks counts only once the pod is gone, as archiving goes by.
fn waits_for_pod(
    reasons: &[db::HoldReason],
    logged: Option<&std::collections::HashSet<&'static str>>,
) -> bool {
    reasons.iter().any(|r| unlogged_report_hold(r, logged))
}

fn unlogged_report_hold(
    reason: &db::HoldReason,
    logged: Option<&std::collections::HashSet<&'static str>>,
) -> bool {
    matches!(
        reason,
        db::HoldReason::NoFinalReport(_) | db::HoldReason::HeldAfterRun
    ) && !logged.is_some_and(|l| l.contains(reason.kind()))
}

/// The holds in `holds` not in `logged`, which it then holds as they are now: a session or reason no longer held is
/// dropped from it, so it's logged again should it be held again.
fn new_holds(
    logged: &mut std::collections::HashMap<Uuid, std::collections::HashSet<&'static str>>,
    holds: Vec<(Uuid, Vec<db::HoldReason>)>,
) -> Vec<(Uuid, db::HoldReason)> {
    let mut now = std::collections::HashMap::new();
    let mut new = Vec::new();
    for (id, reasons) in holds {
        let before = logged.get(&id);
        let kinds: std::collections::HashSet<_> = reasons.iter().map(|r| r.kind()).collect();
        for reason in reasons {
            if !before.is_some_and(|b| b.contains(reason.kind())) {
                new.push((id, reason));
            }
        }
        if !kinds.is_empty() {
            now.insert(id, kinds);
        }
    }
    *logged = now;
    new
}

/// Wakes a parked session to check it for archiving ([`check_for_archive`]), if it's still one to check.
async fn wake_to_check(state: &AppState, session: &db::SessionRow) -> anyhow::Result<()> {
    let may = |current: &db::SessionRow| {
        !current.pinned
            && current.deleted_at.is_none()
            && current.archived_at.is_none()
            && current.archive_started_at.is_none()
            && current.archive_requested_at.is_none()
    };
    state
        .hub
        .wake_if(session.id, may, || async {
            tracing::info!(session = %session.id, "waking a parked session to take its checkout report before archiving");
            db::begin_archive_check(&state.db, session.id).await?;
            let current = db::get_session(&state.db, session.id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("the session is gone"))?;
            place(state, &current, ARCHIVE_CHECK).await?;
            state
                .events
                .emit(session.id, crate::events::woken(ARCHIVE_CHECK, false));
            Ok(())
        })
        .await
}

/// How long ago a parked session has to have gone quiet to be archived by time; `None` when that's off.
pub fn archive_quiet_since(state: &AppState) -> Option<chrono::DateTime<chrono::Utc>> {
    state
        .config
        .session_archive_after
        .get()
        .map(|after| chrono::Utc::now() - after)
}

/// Archives a parked session if it's due ([`archive_now`]), under its transition and egress locks, so a wake on any
/// replica waits for it: its removals can't land after the wake has placed it again.
async fn archive(
    state: &AppState,
    id: Uuid,
    quiet_since: Option<chrono::DateTime<chrono::Utc>>,
) -> anyhow::Result<bool> {
    let archived = state
        .hub
        .while_parked_held(id, |_, egress| async move {
            let egress = &egress;
            archive_now(
                &*state.placement,
                &state.db,
                id,
                quiet_since,
                |session| async move {
                    egress.remove(&*state.enforcer).await?;
                    crate::kube::release_namespace(state, id).await?;
                    remove_keys(state, &session).await
                },
            )
            .await
        })
        .await?;
    if archived == Some(true) {
        state.events.emit(id, crate::events::archived());
        // Its own namespace went with its volume (ADR 13, 2026-12-22): the reconcile forgets its binding once it's gone.
        reapply_egress(state, id);
        state.hub.broadcast_session(id).await;
    }
    Ok(archived == Some(true))
}

/// Archives a parked session once its pod is gone, if it's still due for it as its row is now ([`db::begin_archive`]):
/// its Sandbox and volume go, then `release` removes its egress policy and keys, and its row, transcript, grants and
/// proposals stay. Archiving is noted as begun before anything is removed, so a step that fails leaves it to be
/// finished, by the next sweep or before the session is placed again, rather than a parked session whose workspace is
/// being deleted under it. Says whether it archived it.
async fn archive_now<R, Fut>(
    placement: &dyn sloppod_contracts::PlacementBackend,
    db: &sqlx::PgPool,
    id: Uuid,
    quiet_since: Option<chrono::DateTime<chrono::Utc>>,
    release: R,
) -> anyhow::Result<bool>
where
    R: FnOnce(db::SessionRow) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    if !placement.pod_gone(&id.to_string()).await? {
        return Ok(false);
    }
    if !db::begin_archive(db, id, quiet_since).await? {
        return Ok(false);
    }
    finish_archive(placement, db, id, release).await?;
    Ok(true)
}

/// The removals of archiving, after it's noted as begun; each can be done again.
async fn finish_archive<R, Fut>(
    placement: &dyn sloppod_contracts::PlacementBackend,
    db: &sqlx::PgPool,
    id: Uuid,
    release: R,
) -> anyhow::Result<()>
where
    R: FnOnce(db::SessionRow) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let session = db::get_session(db, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the session is gone"))?;
    placement.delete(&id.to_string()).await?;
    release(session).await?;
    db::set_archived(db, id).await?;
    Ok(())
}

/// What archiving removes besides the Sandbox and its volume: the egress policy and the keys.
async fn release_archived(state: &AppState, session: db::SessionRow) -> anyhow::Result<()> {
    crate::kube::release_namespace(state, session.id).await?;
    state
        .hub
        .remove_egress(session.id, &*state.enforcer)
        .await?;
    remove_keys(state, &session).await
}

/// How long resuming an archived session waits for what archiving removed to be gone.
const REMOVAL_MAY_TAKE: std::time::Duration = std::time::Duration::from_secs(120);

/// Waits, up to `wait`, until the placement backend holds nothing for an archived session any more: a placement
/// applied to a Sandbox that's still being deleted goes with it. Fails if it isn't gone by then, leaving the session
/// archived for the owner to resume again.
async fn await_removed(
    placement: &dyn sloppod_contracts::PlacementBackend,
    id: Uuid,
    wait: std::time::Duration,
) -> anyhow::Result<()> {
    let gone = async {
        loop {
            match placement.removed(&id.to_string()).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "asking whether an archived session's workspace is gone")
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    };
    tokio::time::timeout(wait, gone).await.map_err(|_| {
        anyhow::anyhow!(
            "the archived session's old workspace is still being removed; resume it again in a minute"
        )
    })
}

/// Stops a session and deletes its pod, volume, egress policy and keys. Its pod may run on for its grace period after
/// its Sandbox is deleted, and a pod no policy selects has no default deny: until it's gone it's fenced in, and its
/// policy and keys stay. Says whether it removed everything; if not, the caller's sweep tries again.
pub async fn remove_session(state: &AppState, session: &db::SessionRow) -> anyhow::Result<bool> {
    let id = session.id;
    state.hub.stop(id).await?;
    state.tool_streams.forget(id);
    state.placement.delete(&id.to_string()).await?;
    trace_stretch(state, id, "stopped", None).await;
    remove_once_gone(
        &*state.placement,
        id,
        || state.hub.release_egress(id, &*state.enforcer),
        || async {
            state.hub.remove_egress(id, &*state.enforcer).await?;
            remove_keys(state, session).await
        },
    )
    .await
}

/// Runs `remove` if the session's pod is gone, as the cluster says now, and `fence` if not. Says whether it removed.
async fn remove_once_gone<F, FFut, R, RFut>(
    placement: &dyn sloppod_contracts::PlacementBackend,
    id: Uuid,
    fence: F,
    remove: R,
) -> anyhow::Result<bool>
where
    F: FnOnce() -> FFut,
    FFut: std::future::Future<Output = anyhow::Result<()>>,
    R: FnOnce() -> RFut,
    RFut: std::future::Future<Output = anyhow::Result<()>>,
{
    if !placement.pod_gone(&id.to_string()).await? {
        fence().await?;
        return Ok(false);
    }
    remove().await?;
    Ok(true)
}

/// Removes what model providers made for sessions that don't hold it any more (#461): a virtual key whose release
/// failed, or whose session was purged while the runtime was down. A session keeps its endpoint key until it stops or
/// is purged, parked or deleted-and-restorable too.
pub async fn sweep_endpoint_keys(state: &AppState) {
    let held = match db::endpoint_grants_held(&state.db).await {
        Ok(held) => held,
        Err(e) => {
            tracing::warn!(error = %e, "listing the endpoint grants sessions hold");
            return;
        }
    };
    state.providers.sweep(&held).await;
}

/// Deletes the keys a session's pod uses: its memini key, its own key (#455), and its endpoint's key (#461). Placing
/// the session mints them again.
pub async fn remove_keys(state: &AppState, session: &db::SessionRow) -> anyhow::Result<()> {
    let id = session.id;
    if crate::capabilities::holds(&session.context(), &crate::capabilities::Part::Memory)
        && let Some((admin, _)) = state.credentials.memini(&session.owner).await?
        && let Err(e) = admin
            .delete_key(&MeminiAdmin::key_name(&id.to_string()))
            .await
    {
        tracing::warn!(session = %id, error = %e, "deleting the session's memini key");
    }
    // What it spent since the last read, and its model's prices if they were never read, before its key goes (#461).
    crate::spend::read_last(state, &session.context()).await;
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        crate::spend::price_missing(state, &session.context(), session.model.as_deref()),
    )
    .await;
    state
        .providers
        .release(&id.to_string(), &session.grants())
        .await?;
    state
        .credentials
        .delete_session_secret(id, SESSION_KEY)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Each hold on archiving is logged once while it lasts, and again if it comes back after it ended.
    #[test]
    fn a_hold_on_archiving_is_logged_once_while_it_lasts() {
        use crate::db::HoldReason;
        let (a, b) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let mut logged = Default::default();
        let new = super::new_holds(
            &mut logged,
            vec![(a, vec![HoldReason::Waiting]), (b, vec![])],
        );
        assert_eq!(new, [(a, HoldReason::Waiting)]);
        let new = super::new_holds(
            &mut logged,
            vec![(a, vec![HoldReason::Waiting, HoldReason::HeldAfterRun])],
        );
        assert_eq!(new, [(a, HoldReason::HeldAfterRun)]);
        let unpushed = HoldReason::Unpushed(vec!["repo".to_owned()]);
        let new = super::new_holds(&mut logged, vec![(a, vec![unpushed.clone()])]);
        assert_eq!(new, [(a, unpushed.clone())]);
        assert!(super::new_holds(&mut logged, vec![(a, vec![unpushed])]).is_empty());
        assert!(super::new_holds(&mut logged, vec![]).is_empty());
        let new = super::new_holds(&mut logged, vec![(a, vec![HoldReason::Waiting])]);
        assert_eq!(new, [(a, HoldReason::Waiting)], "held again after it ended");
    }

    /// A session saved as parked whose pod is still stopping hasn't sent its final report yet: its lack isn't logged
    /// until the pod is gone, and a clean report arriving meanwhile leaves nothing to log.
    #[test]
    fn a_missing_final_report_waits_for_the_pod_to_be_gone() {
        use crate::db::{HoldReason, MissingReport};
        let a = uuid::Uuid::now_v7();
        let mut logged = Default::default();
        let missing = HoldReason::NoFinalReport(MissingReport::NotFinal);
        let mut reasons = vec![missing.clone(), HoldReason::Waiting];
        assert!(super::waits_for_pod(&reasons, None));
        // Its pod isn't gone yet.
        reasons.retain(|r| !super::unlogged_report_hold(r, None));
        let new = super::new_holds(&mut logged, vec![(a, reasons)]);
        assert_eq!(new, [(a, HoldReason::Waiting)]);
        // Its pod is gone and the report didn't come.
        let reasons = vec![missing.clone(), HoldReason::Waiting];
        assert!(super::waits_for_pod(&reasons, logged.get(&a)));
        let new = super::new_holds(&mut logged, vec![(a, reasons)]);
        assert_eq!(new, [(a, missing.clone())]);
        // Logged, it isn't asked about again.
        assert!(!super::waits_for_pod(&[missing], logged.get(&a)));
        assert!(!super::waits_for_pod(&[HoldReason::Waiting], None));
    }

    /// A workspace copied from another session's is given up on only once its claim is there and has stayed
    /// unprovisioned well past the time a clone the storage class takes would have (#478).
    #[test]
    fn a_copied_workspace_that_never_provisions_is_placed_fresh() {
        let now = chrono::Utc::now();
        let volume = |capacity: Option<u64>| sloppod_contracts::Volume {
            name: "workdir-sloppod-x".into(),
            session_id: Some("x".into()),
            capacity,
            requested: Some(20 << 30),
            resizing: false,
        };
        // Provisioned, on its way out, or not made yet: left alone.
        assert!(!super::copy_stuck(
            now - chrono::Duration::minutes(30),
            now,
            Some(&volume(Some(20 << 30)))
        ));
        assert!(!super::copy_stuck(
            now - chrono::Duration::minutes(30),
            now,
            None
        ));
        // There, unprovisioned, and young: the clone may still be arriving.
        assert!(!super::copy_stuck(
            now - chrono::Duration::seconds(30),
            now,
            Some(&volume(None))
        ));
        // There, unprovisioned, and old enough: the cluster isn't going to.
        assert!(super::copy_stuck(
            now - chrono::Duration::minutes(5),
            now,
            Some(&volume(None))
        ));
        assert!(super::copy_stuck(
            now - super::COPY_MAY_TAKE,
            now,
            Some(&volume(None))
        ));
    }

    /// A backend that copies workspaces, or one that can't, for the placement of a copied one (#478).
    struct Copies(bool);

    #[async_trait::async_trait]
    impl sloppod_contracts::PlacementBackend for Copies {
        fn manifest(&self) -> sloppod_contracts::Manifest {
            sloppod_contracts::Manifest::builtin("copies")
        }
        async fn ensure(
            &self,
            _spec: &sloppod_contracts::PlacementSpec,
        ) -> sloppod_contracts::Result<()> {
            unreachable!("nothing places a pod here")
        }
        async fn suspend(&self, _session_id: &str) -> sloppod_contracts::Result<()> {
            unreachable!("nothing suspends a pod here")
        }
        async fn replace_pod(&self, _session_id: &str) -> sloppod_contracts::Result<()> {
            unreachable!("nothing replaces a pod here")
        }
        async fn delete(&self, _session_id: &str) -> sloppod_contracts::Result<()> {
            unreachable!("nothing deletes a pod here")
        }
        async fn can_copy_workspace(&self, _from: &str) -> sloppod_contracts::Result<bool> {
            Ok(self.0)
        }
    }

    /// A placement backend whose session volume is what a test says, and which records the sessions whose objects it
    /// was asked to remove (#478).
    struct Claims {
        volume: Option<sloppod_contracts::Volume>,
        /// Whether the backend holds nothing for the session any more — its pod included, so a claim that's gone
        /// while its Sandbox is still terminating is not this (#478).
        removed: bool,
        deleted: std::sync::Mutex<Vec<String>>,
    }

    impl Claims {
        /// A backend whose session has this claim, and nothing else left when it has none.
        fn new(volume: Option<sloppod_contracts::Volume>) -> Self {
            Self {
                removed: volume.is_none(),
                volume,
                deleted: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl sloppod_contracts::PlacementBackend for Claims {
        fn manifest(&self) -> sloppod_contracts::Manifest {
            sloppod_contracts::Manifest::builtin("claims")
        }
        async fn ensure(
            &self,
            _spec: &sloppod_contracts::PlacementSpec,
        ) -> sloppod_contracts::Result<()> {
            unreachable!("nothing places a pod here")
        }
        async fn suspend(&self, _session_id: &str) -> sloppod_contracts::Result<()> {
            unreachable!("nothing suspends a pod here")
        }
        async fn replace_pod(&self, _session_id: &str) -> sloppod_contracts::Result<()> {
            unreachable!("nothing replaces a pod here")
        }
        async fn delete(&self, session_id: &str) -> sloppod_contracts::Result<()> {
            self.deleted.lock().unwrap().push(session_id.to_owned());
            Ok(())
        }
        async fn volume(
            &self,
            _session_id: &str,
        ) -> sloppod_contracts::Result<Option<sloppod_contracts::Volume>> {
            Ok(self.volume.clone())
        }
        async fn removed(&self, _session_id: &str) -> sloppod_contracts::Result<bool> {
            Ok(self.removed)
        }
    }

    /// A session whose workspace is a copy of `parent`'s, for the sweeps that place it fresh (#478).
    async fn copied_session(
        db: &sqlx::PgPool,
        child: uuid::Uuid,
        parent: uuid::Uuid,
    ) -> crate::db::SessionRow {
        crate::db::insert_session(
            db,
            crate::db::NewSessionRow {
                id: child,
                owner: "dev",
                title: "test",
                custom_title: false,
                pending_prompt: "",
                agent: "claude-code",
                kind: sloppod_protocol::api::SessionKind::Work,
                review: sloppod_protocol::api::ReviewPolicy::Off,
                model: None,
                repo: None,
                grants: &[],
            },
        )
        .await
        .unwrap();
        crate::db::set_workspace_copied_from(db, child, parent)
            .await
            .unwrap();
        crate::db::get_session(db, child).await.unwrap().unwrap()
    }

    /// A copied workspace the cluster never provisions is given up on — the copy forgotten and the session's objects
    /// removed so it can be placed fresh — while one that has provisioned, one whose claim is still on its way, and a
    /// session that has only just started are left alone (#478).
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_copied_workspace_that_never_arrives_is_given_up_on(db: sqlx::PgPool) {
        let parent = uuid::Uuid::new_v4();
        let child = uuid::Uuid::now_v7();
        let row = copied_session(&db, child, parent).await;
        let claim = |capacity: Option<u64>| sloppod_contracts::Volume {
            name: format!("workdir-sloppod-{child}"),
            session_id: Some(child.to_string()),
            capacity,
            requested: Some(20 << 30),
            resizing: false,
        };

        // The claim is there, unprovisioned, and the session has only just started: the clone may still be arriving.
        let waiting = Claims::new(Some(claim(None)));
        assert!(
            super::drop_copy(
                &waiting,
                &db,
                &row,
                row.created_at + chrono::Duration::seconds(30)
            )
            .await
            .is_none()
        );
        assert!(waiting.deleted.lock().unwrap().is_empty());
        assert_eq!(
            crate::db::get_session(&db, child)
                .await
                .unwrap()
                .unwrap()
                .workspace_copied_from,
            Some(parent)
        );

        // Minutes later, with nothing provisioned: given up on, its objects removed, and the copy forgotten so the
        // placement that follows asks for a fresh volume.
        assert!(
            super::drop_copy(
                &waiting,
                &db,
                &row,
                row.created_at + chrono::Duration::minutes(5)
            )
            .await
            .is_some()
        );
        assert_eq!(waiting.deleted.lock().unwrap().len(), 1);
        // The row it gives back is the one to carry on from: no copy on it, and what the copy left on its way out.
        let waiting_row = crate::db::get_session(&db, child).await.unwrap().unwrap();
        assert_eq!(waiting_row.workspace_copied_from, None);
        assert_eq!(
            waiting_row.workspace_copy_stage.as_deref(),
            Some(super::COPY_DROPPING)
        );

        // A claim the cluster did provision, however old the session: left alone.
        let provisioned = Claims::new(Some(claim(Some(20 << 30))));
        assert!(
            super::drop_copy(
                &provisioned,
                &db,
                &row,
                row.created_at + chrono::Duration::hours(1)
            )
            .await
            .is_none()
        );
        assert!(provisioned.deleted.lock().unwrap().is_empty());

        // No claim at all yet — the placement is still making one — is left alone too.
        let none = Claims::new(None);
        assert!(
            super::drop_copy(
                &none,
                &db,
                &row,
                row.created_at + chrono::Duration::hours(1)
            )
            .await
            .is_none()
        );
    }

    /// A session waiting for a fresh placement after its copy was given up on keeps waiting until everything lands:
    /// what the copy left is removed again and the placement is tried again, sweep after sweep, rather than the
    /// session being left with no objects and nothing looking for it (#478).
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_given_up_copy_is_retried_until_the_session_is_placed_fresh(db: sqlx::PgPool) {
        let parent = uuid::Uuid::new_v4();
        let child = uuid::Uuid::now_v7();
        let row = copied_session(&db, child, parent).await;
        let volume = |capacity| sloppod_contracts::Volume {
            name: format!("workdir-sloppod-{child}"),
            session_id: Some(child.to_string()),
            capacity,
            requested: Some(20 << 30),
            resizing: false,
        };
        let stage = |db: &sqlx::PgPool| {
            let db = db.clone();
            async move {
                crate::db::get_session(&db, child)
                    .await
                    .unwrap()
                    .unwrap()
                    .workspace_copy_stage
            }
        };

        // The copy never provisioned and the sweep gives up on it: the copy is forgotten, what it left is asked for,
        // and the session waits in the `dropping` stage.
        let left = Claims::new(Some(volume(None)));
        let dropped = super::drop_copy(
            &left,
            &db,
            &row,
            row.created_at + chrono::Duration::minutes(5),
        )
        .await
        .expect("a copy that never provisioned is given up on");
        assert_eq!(dropped.workspace_copied_from, None);
        assert_eq!(
            dropped.workspace_copy_stage.as_deref(),
            Some(super::COPY_DROPPING)
        );
        assert_eq!(left.deleted.lock().unwrap().len(), 1);

        // The claim is still there: nothing is placed, and the removal is asked for again.
        assert!(
            !super::advance_dropped_copy(&left, &db, &dropped, || async { Ok(()) }).await,
            "a session whose claim is still there isn't placed yet"
        );
        assert_eq!(left.deleted.lock().unwrap().len(), 2);
        assert_eq!(stage(&db).await.as_deref(), Some(super::COPY_DROPPING));

        // The claim is gone but its Sandbox is still terminating: still nothing placed, and the removal asked for
        // again — a placement applied to a Sandbox on its way out goes with it (#478).
        let terminating = Claims {
            volume: None,
            removed: false,
            deleted: Default::default(),
        };
        assert!(
            !super::advance_dropped_copy(&terminating, &db, &dropped, || async { Ok(()) }).await,
            "a session whose Sandbox is still going isn't placed yet"
        );
        assert_eq!(terminating.deleted.lock().unwrap().len(), 1);
        assert_eq!(stage(&db).await.as_deref(), Some(super::COPY_DROPPING));

        // All of it is gone and the placement fails: the session moves on to `placing` and waits there, so the next
        // sweep places it without removing anything again.
        let gone = Claims::new(None);
        assert!(
            !super::advance_dropped_copy(&gone, &db, &dropped, || async {
                anyhow::bail!("the cluster wouldn't place it")
            })
            .await
        );
        assert_eq!(stage(&db).await.as_deref(), Some(super::COPY_PLACING));

        // A restart in the middle of that: the reconciliation has placed the session, so its fresh volume is there.
        // Carrying on from the session as it now is — which is what a sweep reads — places it again, an apply, and
        // removes nothing, since the volume it sees is the session's own now.
        let placing = crate::db::get_session(&db, child).await.unwrap().unwrap();
        assert_eq!(
            placing.workspace_copy_stage.as_deref(),
            Some(super::COPY_PLACING)
        );
        let fresh = Claims::new(Some(volume(Some(20 << 30))));
        let placed = std::sync::atomic::AtomicBool::new(false);
        assert!(
            super::advance_dropped_copy(&fresh, &db, &placing, || async {
                placed.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await
        );
        assert!(placed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            fresh.deleted.lock().unwrap().is_empty(),
            "the session's own volume is never removed"
        );
        assert_eq!(stage(&db).await, None);
    }

    /// A child whose parent asked for a copy gets one where the backend can make it, and where it can't — a backend
    /// that doesn't copy, or a parent's volume that's gone — it starts fresh and its row no longer says otherwise, so
    /// nothing later tries to take over a copy that was never made (#478).
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_copy_a_backend_cannot_make_leaves_the_session_fresh(db: sqlx::PgPool) {
        let parent = uuid::Uuid::new_v4();
        let child = uuid::Uuid::now_v7();
        crate::db::insert_session(
            &db,
            crate::db::NewSessionRow {
                id: child,
                owner: "dev",
                title: "test",
                custom_title: false,
                pending_prompt: "",
                agent: "claude-code",
                kind: sloppod_protocol::api::SessionKind::Work,
                review: sloppod_protocol::api::ReviewPolicy::Off,
                model: None,
                repo: None,
                grants: &[],
            },
        )
        .await
        .unwrap();
        crate::db::set_workspace_copied_from(&db, child, parent)
            .await
            .unwrap();

        let copied = super::copy_from(&Copies(true), &db, child, Some(parent)).await;
        assert_eq!(copied, Some(parent));
        let row = crate::db::get_session(&db, child).await.unwrap().unwrap();
        assert_eq!(row.workspace_copied_from, Some(parent));

        // A backend that can't copy: fresh, and the row says nothing of a copy.
        let refused = super::copy_from(&Copies(false), &db, child, Some(parent)).await;
        assert_eq!(refused, None);
        let row = crate::db::get_session(&db, child).await.unwrap().unwrap();
        assert_eq!(row.workspace_copied_from, None);

        // A session that never asked for a copy isn't one.
        assert_eq!(
            super::copy_from(&Copies(true), &db, child, None).await,
            None
        );
    }

    #[test]
    fn a_sub_session_gets_memory_only_if_its_parent_gave_it() {
        let mut session = crate::db::SessionRow::for_test(uuid::Uuid::new_v4(), "alice");
        assert!(
            super::mints_memory(&session, false),
            "a session of its own gets memory"
        );
        session.parent_id = Some(uuid::Uuid::new_v4());
        assert!(!super::mints_memory(&session, false));
        assert!(super::mints_memory(&session, true));
    }

    #[test]
    fn a_utility_session_gets_no_memory() {
        use sloppod_protocol::api::SessionKind;
        assert!(gets_memory(SessionKind::Work));
        assert!(gets_memory(SessionKind::Review));
        assert!(!gets_memory(SessionKind::Utility));
    }

    #[test]
    fn a_session_long_on_an_old_image_is_nudged_once() {
        let now = chrono::Utc::now();
        let day_ago = Some(now - chrono::Duration::hours(25));
        let due =
            |made, running, current, nudged| due_for_nudge(made, running, current, nudged, now);
        assert!(due(day_ago, Some("session:old"), "session:new", None));
        // Not before a day, not on the current image, not without a pod.
        assert!(!due(
            Some(now - chrono::Duration::hours(2)),
            Some("session:old"),
            "session:new",
            None
        ));
        assert!(!due(day_ago, Some("session:new"), "session:new", None));
        assert!(!due(day_ago, None, "session:new", None));
        // Once asked to move off the image its pod runs, not again for every image published since: every merge to
        // main is one, and one session was asked eight times while it waited on its user.
        assert!(!due(
            day_ago,
            Some("session:old"),
            "session:new",
            Some("session:old")
        ));
        assert!(!due(
            day_ago,
            Some("session:old"),
            "session:newer",
            Some("session:old")
        ));
        // Asked while an earlier pod ran: this pod's image is another.
        assert!(due(
            day_ago,
            Some("session:old"),
            "session:new",
            Some("session:older")
        ));
    }

    #[test]
    fn only_a_work_session_long_idle_is_asked_about_its_commands() {
        let now = chrono::Utc::now();
        let mut session = db::SessionRow::for_test(Uuid::new_v4(), "dev");
        session.phase = sloppod_protocol::api::Phase::Idle;
        session.active_at = now - chrono::Duration::hours(1);
        assert!(due_to_ask_about_commands(&session, now));
        // Not while recently active, nor in a turn, nor a reviewer, which is parked when stuck instead.
        let mut recent = session.clone();
        recent.active_at = now - chrono::Duration::minutes(10);
        assert!(!due_to_ask_about_commands(&recent, now));
        let mut working = session.clone();
        working.phase = sloppod_protocol::api::Phase::Working;
        assert!(!due_to_ask_about_commands(&working, now));
        let mut reviewer = session;
        reviewer.kind = sloppod_protocol::api::SessionKind::Review;
        assert!(!due_to_ask_about_commands(&reviewer, now));
        assert!(commands_notice(&["npm run dev".to_owned()]).contains("\n- `npm run dev`"));
    }

    use chrono::{Duration, Utc};
    use sloppod_protocol::api::Phase;
    use uuid::Uuid;

    use super::*;

    #[test]
    fn only_a_quiet_session_on_an_older_image_gets_a_new_pod() {
        let now = Utc::now();
        let session = |phase: Phase, quiet_minutes: i64| {
            let mut row = db::SessionRow::for_test(Uuid::now_v7(), "dev");
            row.phase = phase;
            row.active_at = now - Duration::minutes(quiet_minutes);
            row
        };
        let due = |row: &db::SessionRow, image: Option<&str>, busy: Option<bool>| {
            due_for_image(row, image, "session:new", busy, now)
        };
        let idle = session(Phase::Idle, 30);
        assert!(due(&idle, Some("session:old"), Some(false)));
        // Already current, no pod, or busy (a turn, queued messages, open requests, running commands).
        assert!(!due(&idle, Some("session:new"), Some(false)));
        assert!(!due(&idle, None, Some(false)));
        assert!(!due(&idle, Some("session:old"), Some(true)));
        // Quiet for too short a time, or not idle.
        assert!(!due(
            &session(Phase::Idle, 5),
            Some("session:old"),
            Some(false)
        ));
        for phase in [
            Phase::Working,
            Phase::Waiting,
            Phase::Starting,
            Phase::Disconnected,
        ] {
            assert!(!due(&session(phase, 30), Some("session:old"), Some(false)));
        }
        // Without word on its commands, only after a long quiet.
        assert!(!due(&idle, Some("session:old"), None));
        assert!(due(&session(Phase::Idle, 150), Some("session:old"), None));
    }

    #[test]
    fn a_session_asked_to_make_room_gets_a_new_pod_as_soon_as_it_is_quiet() {
        let now = Utc::now();
        let session = |nudged: Option<&str>, quiet_minutes: i64| {
            let mut row = db::SessionRow::for_test(Uuid::now_v7(), "dev");
            row.phase = Phase::Idle;
            row.active_at = now - Duration::minutes(quiet_minutes);
            row.image_nudged = nudged.map(str::to_owned);
            row
        };
        let due = |row: &db::SessionRow, busy: Option<bool>| {
            due_for_image(row, Some("session:old"), "session:new", busy, now)
        };
        // Asked to move off the image its pod runs: quiet for a minute is enough.
        assert!(due(&session(Some("session:old"), 1), Some(false)));
        // However many images were published since it was asked: every merge to main is one.
        assert!(due_for_image(
            &session(Some("session:old"), 1),
            Some("session:old"),
            "session:newer",
            Some(false),
            now
        ));
        // Not right after a turn, whose background commands the supervisor may not have counted yet (it reports
        // every 20 seconds), nor while anything is going on, nor when its commands aren't known.
        assert!(!due(&session(Some("session:old"), 0), Some(false)));
        assert!(!due(&session(Some("session:old"), 1), Some(true)));
        assert!(!due(&session(Some("session:old"), 1), None));
        // Never asked, or asked while an earlier pod ran another image: it has to have been quiet a while.
        assert!(!due(&session(None, 0), Some(false)));
        assert!(!due(&session(Some("session:older"), 0), Some(false)));
        assert!(due(&session(Some("session:older"), 20), Some(false)));
    }

    /// A request policy that only names its hosts.
    struct Hosts(&'static [&'static str]);

    #[async_trait::async_trait]
    impl sloppod_contracts::RequestPolicy for Hosts {
        fn manifest(&self) -> sloppod_contracts::Manifest {
            sloppod_contracts::Manifest::builtin("hosts")
        }

        fn hosts(&self) -> Vec<String> {
            self.0.iter().map(|h| (*h).to_owned()).collect()
        }

        async fn decide(
            &self,
            _: &sloppod_contracts::SessionContext,
            _: &sloppod_contracts::HttpRequest,
        ) -> sloppod_contracts::Result<sloppod_contracts::Decision> {
            Ok(sloppod_contracts::Decision::allow())
        }
    }

    /// A request policy whose hosts are the ones its session's grants name, as a Forgejo's is.
    struct HostsOfGrants;

    #[async_trait::async_trait]
    impl sloppod_contracts::RequestPolicy for HostsOfGrants {
        fn manifest(&self) -> sloppod_contracts::Manifest {
            sloppod_contracts::Manifest::builtin("hosts-of-grants")
        }

        fn hosts(&self) -> Vec<String> {
            Vec::new()
        }

        fn session_hosts(&self, session: &sloppod_contracts::SessionContext) -> Vec<String> {
            session
                .repos()
                .filter_map(|repo| sloppod_contracts::forge::RepoName::parse(repo)?.host)
                .map(str::to_owned)
                .collect()
        }

        async fn decide(
            &self,
            _: &sloppod_contracts::SessionContext,
            _: &sloppod_contracts::HttpRequest,
        ) -> sloppod_contracts::Result<sloppod_contracts::Decision> {
            Ok(sloppod_contracts::Decision::allow())
        }
    }

    #[test]
    fn a_host_of_the_session_s_own_policy_is_intercepted_and_never_direct() {
        use sloppod_contracts::{Grant, capability};
        use std::sync::Arc;

        let mut policies = crate::policies::Policies::default();
        policies.register_by_grants(Arc::new(HostsOfGrants));
        let owner = ["git.example.com".to_owned(), "other.example.com".to_owned()];
        let host = Grant::new(
            capability::HOST,
            serde_json::json!({"host": "git.example.com"}),
        );
        let repo = Grant::new(
            capability::REPO,
            serde_json::json!({"repo": "git.example.com/o/r", "access": "ro"}),
        );
        let spec = |grants: &[Grant]| {
            let mut session = crate::db::SessionRow::for_test(uuid::Uuid::new_v4(), "dev");
            session.set_grants(grants);
            let context = session.context();
            let spec = super::egress_spec(
                &session,
                policies.hosts_for(&context),
                crate::grants::direct_hosts(
                    &context,
                    &[],
                    &owner,
                    &super::reserved_in(&policies, &context, "cluster.local"),
                ),
                vec!["git.example.com".to_owned()],
            );
            (spec.intercepted_hosts, spec.direct_hosts, spec.linked_hosts)
        };
        let named = |hosts: &[&str]| hosts.iter().map(|h| (*h).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            spec(&[host.clone(), repo]),
            (
                named(&["git.example.com"]),
                named(&["other.example.com"]),
                vec![]
            )
        );
        // Without the repository, the host is as it was: the owner's for all their sessions.
        assert_eq!(
            spec(&[host]),
            (
                vec![],
                named(&["git.example.com", "other.example.com"]),
                vec![]
            )
        );
    }

    #[test]
    fn a_session_reaches_only_the_hosts_of_the_parts_it_holds() {
        use crate::capabilities::{Part, Provider};
        use sloppod_contracts::{Grant, capability};
        use std::sync::Arc;

        let mut policies = crate::policies::Policies::default();
        policies.register(
            Part::Model(Provider::Anthropic),
            Arc::new(Hosts(&["api.anthropic.com"])),
        );
        policies.register(
            Part::Model(Provider::ChatGpt),
            Arc::new(Hosts(&["chatgpt.com"])),
        );
        policies.register(
            Part::Github,
            Arc::new(Hosts(&["api.github.com", "github.com"])),
        );
        let direct = ["crates.io".to_owned()];
        let spec = |grants: &[&str], owner: &[String]| {
            let mut session = crate::db::SessionRow::for_test(uuid::Uuid::new_v4(), "dev");
            let grants: Vec<Grant> = grants
                .iter()
                .map(|name| match *name {
                    capability::REPO => {
                        Grant::new(name, serde_json::json!({"repo": "o/r", "access": "rw"}))
                    }
                    capability::HOST => {
                        Grant::new(name, serde_json::json!({"host": "git.example.com"}))
                    }
                    _ => Grant::new(name, serde_json::json!({})),
                })
                .collect();
            session.set_grants(&grants);
            let context = session.context();
            let spec = super::egress_spec(
                &session,
                policies.hosts_for(&context),
                crate::grants::direct_hosts(&context, &direct, owner, &policies.hosts()),
                Vec::new(),
            );
            (spec.intercepted_hosts, spec.direct_hosts)
        };

        assert_eq!(
            spec(&[capability::MODEL, capability::DOCS], &[]),
            (vec!["api.anthropic.com".to_owned()], vec![])
        );
        assert_eq!(
            spec(
                &[capability::MODEL, capability::GITHUB, capability::REPO],
                &[]
            ),
            (
                vec![
                    "api.anthropic.com".to_owned(),
                    "api.github.com".to_owned(),
                    "github.com".to_owned()
                ],
                vec![]
            )
        );
        // A repository without github reaches no GitHub host: the repository is a param of github.
        assert_eq!(
            spec(&[capability::MODEL, capability::REPO], &[]),
            (vec!["api.anthropic.com".to_owned()], vec![])
        );
        assert_eq!(
            spec(&[capability::CODEX, capability::PACKAGES], &[]),
            (vec!["chatgpt.com".to_owned()], vec!["crates.io".to_owned()])
        );
        assert_eq!(spec(&[], &[]), (vec![], vec![]));
        // A host granted to the session, and the owner's hosts for all their sessions, with or without packages. One a
        // policy handles never goes direct, however it was stored.
        let owner = ["forgejo.example.org".to_owned(), "github.com".to_owned()];
        assert_eq!(
            spec(&[capability::HOST], &owner).1,
            ["forgejo.example.org", "git.example.com"]
        );
        assert_eq!(
            spec(&[capability::PACKAGES], &owner).1,
            ["crates.io", "forgejo.example.org"]
        );
        // The listeners' certificate still covers every policy's hosts.
        assert_eq!(policies.hosts().len(), 4);
    }

    /// Two news wakes for a tree with one place left (ADR 27), on two replicas (ADR 38), take turns, so only one of them wakes its child (#539).
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn news_wakes_take_a_trees_last_place_one_at_a_time(db: sqlx::PgPool) {
        use sloppod_protocol::api::Phase;
        let session = |phase: Phase| {
            let db = db.clone();
            async move {
                let id = uuid::Uuid::now_v7();
                crate::db::insert_session(
                    &db,
                    crate::db::NewSessionRow {
                        id,
                        owner: "dev",
                        title: "test",
                        custom_title: false,
                        pending_prompt: "",
                        agent: "claude-code",
                        kind: sloppod_protocol::api::SessionKind::Work,
                        review: sloppod_protocol::api::ReviewPolicy::Off,
                        model: None,
                        repo: None,
                        grants: &[],
                    },
                )
                .await
                .unwrap();
                crate::db::set_phase(&db, id, phase).await.unwrap();
                id
            }
        };
        let root = session(Phase::Idle).await;
        for _ in 0..crate::subsessions::MAX_RUNNING - 1 {
            let child = session(Phase::Idle).await;
            crate::db::set_parent(&db, child, root).await.unwrap();
        }
        let mut parked = Vec::new();
        for _ in 0..2 {
            let child = session(Phase::Parked).await;
            crate::db::set_parent(&db, child, root).await.unwrap();
            parked.push(child);
        }

        // Each wake looks first and only then starts its child, a moment later, as placing one does.
        let wake = |id: uuid::Uuid| {
            let db = db.clone();
            async move {
                let replica = sloppod_base::locks::Locks::default();
                super::within_tree_limit(&replica, &db, id, || async {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    crate::db::set_phase(&db, id, Phase::Starting).await?;
                    Ok(())
                })
                .await
                .unwrap()
            }
        };
        let (a, b) = tokio::join!(wake(parked[0]), wake(parked[1]));
        assert!(a ^ b, "exactly one of them woke its child: {a}, {b}");
        assert_eq!(
            crate::db::running_in_tree(&db, root).await.unwrap(),
            crate::subsessions::MAX_RUNNING
        );
    }

    /// A backend whose sessions' pods are gone unless `running`, which records what it deletes and says whether it
    /// holds anything.
    #[derive(Default)]
    struct Archiving {
        deleted: std::sync::Mutex<Vec<String>>,
        removed: std::sync::atomic::AtomicBool,
        running: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl sloppod_contracts::PlacementBackend for Archiving {
        fn manifest(&self) -> sloppod_contracts::Manifest {
            sloppod_contracts::Manifest::builtin("archiving")
        }
        async fn ensure(
            &self,
            _spec: &sloppod_contracts::PlacementSpec,
        ) -> sloppod_contracts::Result<()> {
            unreachable!("nothing places a pod here")
        }
        async fn suspend(&self, _session_id: &str) -> sloppod_contracts::Result<()> {
            unreachable!("nothing suspends a pod here")
        }
        async fn replace_pod(&self, _session_id: &str) -> sloppod_contracts::Result<()> {
            unreachable!("nothing replaces a pod here")
        }
        async fn delete(&self, session_id: &str) -> sloppod_contracts::Result<()> {
            self.deleted.lock().unwrap().push(session_id.to_owned());
            Ok(())
        }
        async fn pod_gone(&self, _session_id: &str) -> sloppod_contracts::Result<bool> {
            Ok(!self.running.load(std::sync::atomic::Ordering::Relaxed))
        }
        async fn removed(&self, _session_id: &str) -> sloppod_contracts::Result<bool> {
            Ok(self.removed.load(std::sync::atomic::Ordering::Relaxed))
        }
    }

    async fn parked_session(db: &sqlx::PgPool) -> uuid::Uuid {
        let id = uuid::Uuid::now_v7();
        crate::db::insert_session(
            db,
            crate::db::NewSessionRow {
                id,
                owner: "dev",
                title: "test",
                custom_title: false,
                pending_prompt: "",
                agent: "claude-code",
                kind: sloppod_protocol::api::SessionKind::Work,
                review: sloppod_protocol::api::ReviewPolicy::Off,
                model: None,
                repo: None,
                grants: &[],
            },
        )
        .await
        .unwrap();
        crate::db::set_phase(db, id, sloppod_protocol::api::Phase::Parked)
            .await
            .unwrap();
        id
    }

    /// Archiving that fails after the Sandbox's deletion was asked for is left begun, not as an ordinary parked
    /// session whose workspace is going: the next sweep finishes it.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn archiving_that_fails_partway_is_finished_later(db: sqlx::PgPool) {
        let placement = Archiving::default();
        let id = parked_session(&db).await;
        crate::db::request_archive(&db, id).await.unwrap();
        let failed = super::archive_now(&placement, &db, id, None, |_| async {
            anyhow::bail!("the enforcer is down")
        })
        .await;
        assert!(failed.is_err());
        assert_eq!(*placement.deleted.lock().unwrap(), [id.to_string()]);
        let row = crate::db::get_session(&db, id).await.unwrap().unwrap();
        assert!(row.archive_started_at.is_some() && row.archived_at.is_none());

        // Begun, it's finished even if the owner's request has gone meanwhile.
        sqlx::query("update sessions set archive_requested_at = null where id = $1")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let due: Vec<_> = crate::db::due_for_archive(&db, None, None)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(due, [id]);
        assert!(
            super::archive_now(&placement, &db, id, None, |_| async { Ok(()) })
                .await
                .unwrap()
        );
        let row = crate::db::get_session(&db, id).await.unwrap().unwrap();
        assert!(row.archived_at.is_some() && row.archive_started_at.is_none());
    }

    /// A session pinned after it was listed for archiving isn't archived: the decision is made on the row as it is.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_session_pinned_after_it_was_listed_is_not_archived(db: sqlx::PgPool) {
        let placement = Archiving::default();
        let id = parked_session(&db).await;
        crate::db::set_checkouts(&db, id, &[], true, true, chrono::Utc::now())
            .await
            .unwrap();
        let quiet_since = Some(chrono::Utc::now() + chrono::Duration::minutes(1));
        assert_eq!(
            crate::db::due_for_archive(&db, quiet_since, None)
                .await
                .unwrap()
                .len(),
            1
        );
        crate::db::set_pinned(&db, id, true).await.unwrap();
        assert!(
            !super::archive_now(&placement, &db, id, quiet_since, |_| async { Ok(()) })
                .await
                .unwrap()
        );
        assert!(placement.deleted.lock().unwrap().is_empty());
    }

    /// Resuming waits for what archiving removed to be gone, and fails, to be tried again, if it isn't.
    #[tokio::test]
    async fn resuming_fails_while_the_old_workspace_is_still_there() {
        let placement = Archiving::default();
        let id = uuid::Uuid::now_v7();
        let wait = std::time::Duration::from_millis(50);
        assert!(super::await_removed(&placement, id, wait).await.is_err());
        placement
            .removed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(super::await_removed(&placement, id, wait).await.is_ok());
    }

    /// Removing a session whose pod is still terminating fences it in and keeps its egress policy, which alone gives
    /// the pod a default deny, until the pod is gone.
    #[tokio::test]
    async fn removal_fences_a_pod_that_is_still_going() {
        /// Whether it removed, and what it did: fenced, removed.
        async fn remove(placement: &Archiving) -> (bool, bool, bool) {
            let (mut fenced, mut removed) = (false, false);
            let (fence, remove) = (&mut fenced, &mut removed);
            let done = super::remove_once_gone(
                placement,
                uuid::Uuid::now_v7(),
                move || async move {
                    *fence = true;
                    Ok(())
                },
                move || async move {
                    *remove = true;
                    Ok(())
                },
            )
            .await
            .unwrap();
            (done, fenced, removed)
        }
        let placement = Archiving::default();
        placement
            .running
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(remove(&placement).await, (false, true, false));
        placement
            .running
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(remove(&placement).await, (true, false, true));
    }

    /// Purging, archiving and dropping copied workspaces each act on a session once, however many replicas sweep at
    /// the same time (ADR 38).
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn two_replicas_sweeping_act_on_a_session_once(db: sqlx::PgPool) {
        use sloppod_db::claims::kinds;
        use sloppod_db::claims::test_util::two_runners;
        let key = |session: &crate::db::SessionRow| session.id.to_string();
        let once = |acted: std::collections::HashMap<String, usize>, id: uuid::Uuid| {
            assert_eq!(acted, [(id.to_string(), 1)].into(), "acted on once");
        };

        let deleted = parked_session(&db).await;
        sqlx::query("update sessions set deleted_at = now() - interval '8 days' where id = $1")
            .bind(deleted)
            .execute(&db)
            .await
            .unwrap();
        let list = |only| {
            let db = db.clone();
            async move {
                Ok(crate::db::claim_purges(
                    &db,
                    super::RESTORABLE_FOR,
                    sloppod_db::claims::id(only)?,
                )
                .await?)
            }
        };
        once(two_runners(&db, kinds::PURGE, list, key).await, deleted);

        let archived = parked_session(&db).await;
        crate::db::request_archive(&db, archived).await.unwrap();
        let list = |only| {
            let db = db.clone();
            async move {
                Ok(crate::db::due_for_archive(&db, None, sloppod_db::claims::id(only)?).await?)
            }
        };
        once(two_runners(&db, kinds::ARCHIVE, list, key).await, archived);

        let copied = copied_session(&db, uuid::Uuid::now_v7(), uuid::Uuid::new_v4()).await;
        let list = |only| {
            let db = db.clone();
            async move { Ok(crate::db::copied_workspaces(&db, sloppod_db::claims::id(only)?).await?) }
        };
        let key = |(id, _): &(uuid::Uuid, uuid::Uuid)| id.to_string();
        once(
            two_runners(&db, kinds::COPIED_WORKSPACE, list, key).await,
            copied.id,
        );
    }

    /// A session read as waiting for a fresh placement whose fallback another replica finished since isn't removed
    /// again: with no stage, nothing of it is deleted, and it isn't placed (ADR 38).
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_copy_fallback_finished_meanwhile_is_left(db: sqlx::PgPool) {
        let row = copied_session(&db, uuid::Uuid::now_v7(), uuid::Uuid::new_v4()).await;
        assert_eq!(row.workspace_copy_stage, None);
        let fresh = Claims::new(Some(sloppod_contracts::Volume {
            name: format!("workdir-sloppod-{}", row.id),
            session_id: Some(row.id.to_string()),
            capacity: Some(20 << 30),
            requested: Some(20 << 30),
            resizing: false,
        }));
        assert!(
            !super::advance_dropped_copy(&fresh, &db, &row, || async { panic!("placed again") })
                .await
        );
        assert!(fresh.deleted.lock().unwrap().is_empty());
    }

    /// A session held after its autopilot run is woken for news about its own work (a conflict on a pull request it
    /// opened, its proposal decided), each time, but not for other news, and each such wake is counted on its row of
    /// the run, which the controller reads (ADR 32's note of 2026-12-10).
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_held_session_wakes_for_its_own_work_but_not_other_news(db: sqlx::PgPool) {
        use super::{By, Past, past_hold};
        use sloppod_db::autopilot::{RunStart, adopt, held, note_held_wake, unnote_held_wake};
        let id = sloppod_db::test_util::session(&db, "dev").await;
        let graph = uuid::Uuid::now_v7();
        sqlx::query("insert into work_graphs (id, owner, name) values ($1, 'dev', 'g')")
            .bind(graph)
            .execute(&db)
            .await
            .unwrap();
        let run = async || {
            let run = uuid::Uuid::now_v7();
            sqlx::query(
                "insert into autopilot_runs (id, graph_id, owner, account, ends_at) \
                 values ($1, $2, 'dev', $3, now() + interval '1 hour')",
            )
            .bind(run)
            .bind(graph)
            .bind(uuid::Uuid::now_v7())
            .execute(&db)
            .await
            .unwrap();
            let start = RunStart {
                id: run,
                excluded_paths: vec![],
                auto_approve: true,
            };
            adopt(&db, "dev", id, &start, None).await.unwrap();
            sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
                .bind(run)
                .execute(&db)
                .await
                .unwrap();
            run
        };
        let wakes = async || -> i32 {
            sqlx::query_scalar(
                "select held_wakes from autopilot_run_sessions where session_id = $1 order by added_at desc limit 1",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
        };
        // While nothing holds it, news wakes it as any parked session.
        assert!(past_hold(&db, id, By::News, "test").await.unwrap().wakes());

        let first = run().await;
        assert!(held(&db, id).await.unwrap());
        assert!(!past_hold(&db, id, By::News, "test").await.unwrap().wakes());
        for woken in 1..=5 {
            assert!(
                past_hold(&db, id, By::OwnWork, "test")
                    .await
                    .unwrap()
                    .wakes()
            );
            assert_eq!(wakes().await, woken);
            // Woken for its own work, it stays held: other news still waits.
            assert!(held(&db, id).await.unwrap());
            assert!(!past_hold(&db, id, By::News, "test").await.unwrap().wakes());
        }
        assert!(past_hold(&db, id, By::Hand, "test").await.unwrap().wakes());
        assert_eq!(wakes().await, 5);

        // A wake whose placement fails takes its count back, on the run it was counted on, though a later run took the
        // session over meanwhile; on which none lands, as it's no longer held.
        let Past::Noted(counted) = past_hold(&db, id, By::OwnWork, "test").await.unwrap() else {
            panic!("not counted");
        };
        assert_eq!((counted, wakes().await), (first, 6));
        let later = uuid::Uuid::now_v7();
        sqlx::query(
            "insert into autopilot_runs (id, graph_id, owner, account, ends_at) \
             values ($1, $2, 'dev', $3, now() + interval '1 hour')",
        )
        .bind(later)
        .bind(graph)
        .bind(uuid::Uuid::now_v7())
        .execute(&db)
        .await
        .unwrap();
        sloppod_db::autopilot::hold(&db, later, id, None, true)
            .await
            .unwrap();
        assert_eq!(note_held_wake(&db, id).await.unwrap(), None);
        unnote_held_wake(&db, id, counted).await.unwrap();
        assert_eq!(wakes().await, 0, "the later run's");
        let first_wakes: i32 = sqlx::query_scalar(
            "select held_wakes from autopilot_run_sessions where session_id = $1 and run_id = $2",
        )
        .bind(id)
        .bind(first)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(first_wakes, 5);
    }

    /// News doesn't wake a session its owner asked to have archived (ADR 25), which the archive asks for before it
    /// parks the session, so news waiting for its agent doesn't wake it once it's parked, which would clear the request.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn news_doesnt_wake_a_session_its_owner_asked_to_archive(db: sqlx::PgPool) {
        let id = sloppod_db::test_util::session(&db, "dev").await;
        let row = async || crate::db::get_session(&db, id).await.unwrap().unwrap();
        assert!(!crate::db::archived_for_news(&db, id).await.unwrap());
        assert!(!row().await.archived_for_news());
        crate::db::request_archive(&db, id).await.unwrap();
        assert!(crate::db::archived_for_news(&db, id).await.unwrap());
        assert!(row().await.archived_for_news());
    }
}
