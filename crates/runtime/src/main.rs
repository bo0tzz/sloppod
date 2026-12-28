mod acp;
mod api;
mod authz;
mod blobs;
mod closing;
mod costs;
#[cfg(test)]
mod credentials_tests;
mod csp;
mod dashboard;
#[cfg(test)]
mod db_tests;
mod debug_bundle;
#[cfg(test)]
mod elicitation_tests;
#[cfg(test)]
mod evals;
mod fanout;
mod highlights;
mod jobs;
mod mcp;
mod metrics;
#[cfg(test)]
mod monitoring_tests;
mod oauth;
mod origin;
mod peers;
#[cfg(test)]
mod peers_tests;
mod presets;
mod previews;
mod publications;
mod reconcile;
mod replicas;
mod secrets;
mod shown;
mod streams;
mod tags;
mod texts;
mod uploads;
mod waits;
mod webhooks;
mod work;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::routing::{any, get, post};
use clap::Parser;
use k8s_openapi::api::core::v1::Service;
use kube::api::Api;
use sloppod_accounts::credentials;
use sloppod_autopilot::autopilot;
use sloppod_base::{capabilities, placement, pods, proxy, toolhive, vault};
use sloppod_board::{board, policies, pulls, rebases, work_done};
use sloppod_db::{db, history, semantic, store};
use sloppod_enforcer::{self as enforcer, tls};
use sloppod_github as github;
use sloppod_lifecycle::{
    endpoint, inference, lifecycle, link, litellm, moves, room, sent_links, starting, storage,
    subsessions, telemetry, transcripts,
};
use sloppod_observe::{config, events, traces};
use sloppod_proposals::{proposals, reviews};
use sloppod_provisions::{
    adapter, checkouts, definitions, fetch, grants, limits, memory, prices, quota, skills, sources,
    spend,
};
use sloppod_session::session;
use sloppod_state::{identity, users};

pub use sloppod_state::{AppState, Inner};

use crate::capabilities::{Part, Provider};
use crate::config::Config;
use crate::credentials::Credentials;
use crate::enforcer::Cilium;
use crate::pods::PodIndex;
use crate::policies::{
    CodexPolicy, EndpointPolicy, ForgejoPolicy, GitHubPolicy, MeminiPolicy, ModelPolicy, Policies,
};
use crate::session::Hub;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let logs = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "info,sloppod=debug".into()),
    );
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        logs.init();
    } else {
        logs.with_ansi(false).init();
    }
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("installing the rustls crypto provider"))?;
    let config = Config::parse().without_an_empty_build();
    let auth = users::Auth::start(&config)?;

    let db = db::connect(&config.database_url)
        .await
        .context("connecting to Postgres")?;
    let blobs: Arc<dyn sloppod_contracts::blob::BlobStore> =
        Arc::new(blobs::S3::new(&config.blobs_s3)?);
    blobs::check(blobs.as_ref()).await?;
    let kube = kube::Client::try_default()
        .await
        .context("connecting to Kubernetes")?;
    let pods = PodIndex::start(kube.clone(), &config.namespace);

    let vault = vault::Vault::from_base64(&config.secret_key).context("loading the master key")?;
    let credentials = Arc::new(
        Credentials::new(db.clone(), vault)
            .await?
            .with_github_api(config.github_api.clone()),
    );

    let mut providers = endpoint::Providers::default();
    providers.register(Arc::new(endpoint::OwnEndpoints::new(credentials.clone())));
    let litellm_namespaces = config.litellm_namespaces();
    if !litellm_namespaces.is_empty() {
        providers.register(Arc::new(litellm::LiteLlm::new(
            litellm::Catalog::watch(&kube, &litellm_namespaces),
            Arc::new(litellm::ClusterKeys::new(&kube, &config.namespace)),
            &config.cluster_domain,
        )));
    }
    let providers = Arc::new(providers);
    let mut sources = sources::Sources::default();
    let toolhive_namespaces = config.toolhive_namespaces();
    if !toolhive_namespaces.is_empty() {
        sources.register(Arc::new(toolhive::ToolHive::new(toolhive::Servers::watch(
            &kube,
            &toolhive_namespaces,
        ))));
    }
    let sources = Arc::new(sources);
    let mut policies = Policies::default();
    policies.register(
        Part::Model(Provider::Anthropic),
        Arc::new(ModelPolicy::new(credentials.clone())),
    );
    policies.register(
        Part::Model(Provider::ChatGpt),
        Arc::new(CodexPolicy::new(credentials.clone())),
    );
    let pushes: Arc<dyn github::PushLog> = Arc::new(rebases::PushLog(db.clone()));
    // This process as one of the runtime's replicas (ADR 38), new each time it starts.
    let replica = uuid::Uuid::now_v7();
    let (rechecks, pushes_to_recheck) = rebases::Rechecks::new(db.clone(), replica);
    let (board_pushes, pushes_to_board) = board::Pushes::new();
    policies.register(
        Part::Github,
        Arc::new(GitHubPolicy::new(
            credentials.clone(),
            pushes.clone(),
            rechecks.clone(),
            board_pushes.clone(),
        )),
    );
    policies.register_by_grants(Arc::new(ForgejoPolicy::new(
        credentials.clone(),
        pushes.clone(),
        board_pushes,
    )));

    let kube_access = sloppod_base::kube_access::KubeAccess::new(
        sloppod_base::kube_access::Settings {
            levels: config.kube_levels(),
            namespaces: config.kube_namespaces(),
            namespace_selector: config
                .kube_namespace_selector
                .clone()
                .filter(|s| !s.trim().is_empty()),
            cluster: config.kube_cluster,
            max_write_hours: config.kube_max_write_hours,
            sensitive: sloppod_base::kube_access::Sensitive {
                sloppod: config.namespace.clone(),
                mcp: toolhive_namespaces.clone(),
                litellm: litellm_namespaces.clone(),
            },
            own: own_namespaces(&config)?,
        },
        Some(kube.clone()),
    );
    sloppod_base::kube_access::watch_levels(&kube_access, &kube);
    sloppod_base::kube_access::watch_aggregated(&kube_access, &kube);
    sloppod_base::kube_access::watch_namespaces(&kube_access, &kube);
    let mut proposals = proposals::builtin(
        &db,
        &credentials,
        &pushes,
        crate::grants::reserved_hosts(policies.hosts(), &config.cluster_domain),
        kube_access.clone(),
    );
    // Made before the rest of the state, for the notices of publications.
    let hub = Arc::new(Hub::new(Arc::new(store::PgStore(db.clone()))));
    proposals.register(Arc::new(publications::Publish::new(
        publications::Publications::new(
            db.clone(),
            blobs.clone(),
            credentials.clone(),
            config.publish_quota,
        )
        .with_links(publications::base(&config))
        .with_notices(Arc::new(publications::HubNotices(hub.clone()))),
    )));

    let mut agents = adapter::Agents::default();
    agents.register(Arc::new(adapter::ClaudeCode));
    agents.register(Arc::new(adapter::Codex));

    let ca = Arc::new(
        tls::Ca::load_or_create(kube.clone(), &config.namespace, &config.ca_secret).await?,
    );
    let service: Service = Api::namespaced(kube.clone(), &config.namespace)
        .get(&config.service)
        .await
        .with_context(|| format!("reading the runtime's Service {}", config.service))?;
    let cluster_ip = service
        .spec
        .and_then(|s| s.cluster_ip)
        .context("runtime Service without a cluster IP")?;
    let cluster_ip: std::net::IpAddr = cluster_ip.parse()?;
    // Pods sessions reach besides the runtime's, which an end-to-end test's fake host is.
    let egress_pods: Vec<sloppod_enforcer::Pod> = config
        .egress_pods
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .context("SLOPPOD_EGRESS_PODS isn't a JSON list of pods")?
        .unwrap_or_default();
    if let Some(refused) = egress_pods.iter().find_map(sloppod_enforcer::Pod::refusal) {
        anyhow::bail!("SLOPPOD_EGRESS_PODS names {refused}");
    }
    let cilium = Arc::new(Cilium::new(
        &kube,
        &config.namespace,
        config.runtime_labels(),
        config.sessions_listen.port(),
        egress_pods,
        &config.cluster_domain,
        ca.clone(),
    ));
    cilium.set_kube_max_stream(config.kube_max_stream_seconds);
    if kube_access.settings.active() {
        // Every replica writes kube listeners, each with an upstream checked against the cluster's CA.
        cilium.set_kube_ca(
            &tokio::fs::read_to_string(CLUSTER_CA)
                .await
                .with_context(|| format!("reading the cluster's CA from {CLUSTER_CA}"))?,
        );
    }
    let authz = sloppod_enforcer::Authz {
        service: config.authz_service.clone(),
        port: config.authz_listen.port(),
    };

    let mut placement = placement::AgentSandbox::new(
        kube.clone(),
        &config.namespace,
        config.session_service_account.clone(),
        config.session_image_pull_policy.clone(),
        pods.clone(),
    );
    if let Some(class) = &config.session_priority_class {
        placement = placement.with_priority_class(class.clone());
    }
    if let (Some(claim), Some(cache_claim)) =
        (&config.tool_store_claim, &config.tool_store_cache_claim)
    {
        placement = placement.with_tool_store(sloppod_base::tool_store::Installer::new(
            kube.clone(),
            &config.namespace,
            sloppod_base::tool_store::Settings {
                claim: claim.clone(),
                cache_claim: cache_claim.clone(),
                image: config.session_image.clone(),
                pull_policy: config.session_image_pull_policy.clone(),
                service_account: config.session_service_account.clone(),
            },
        ));
    }
    let placement = Arc::new(placement);

    // The runtime's own addresses, which servers an owner names can't point back at.
    let own: Vec<std::net::IpAddr> = [Some(cluster_ip), config.pod_ip]
        .into_iter()
        .flatten()
        .collect();
    let meters = metrics::provider(&config);
    let texts = Arc::new(texts::registry(&proposals, config.version.clone()));
    let events = events::Events::new(db.clone(), texts.clone(), &config, meters.clone());
    events.emit_unattached(events::runtime_started(replica, &texts));
    let semantic = semantic::Semantic::start(&db, config.embeddings.settings()).await;
    replicas::register(&db, replica, config.pod_ip).await;
    hub.set_replica(replica);
    let heartbeat = tokio::spawn(replicas::heartbeat(
        db.clone(),
        replica,
        config.pod_ip,
        hub.clone(),
    ));
    let (outbox, outgoing) = sloppod_db::fanout::Outbox::new();
    tokio::spawn(sloppod_db::fanout::send_out(db.clone(), replica, outgoing));
    let state = AppState(Arc::new(Inner {
        hub,
        config: config.clone(),
        auth,
        db,
        kube,
        pods,
        memory: Arc::new(MeminiPolicy::new(credentials.clone())),
        endpoint: Arc::new(EndpointPolicy::new(providers.clone())),
        providers,
        sources,
        credentials,
        policies,
        proposals,
        placement,
        enforcer: cilium.clone(),
        cilium,
        ca,
        reach: proxy::Reach::new(own.clone()),
        inference_reach: proxy::Reach::with_idle(own, endpoint::IDLE),
        inference_streams: Default::default(),
        authz,
        agents,
        inference: inference::Inference::default(),
        tool_streams: mcp::ToolStreams::default(),
        traces: traces::Traces::start(&config),
        rechecks,
        pushes,
        quotas: quota::Quotas::new()?,
        spending: Default::default(),
        events,
        texts,
        semantic,
        github_events: webhooks::Events::default(),
        sealers: secrets::Sealers::builtin(),
        replica,
        fanout: sloppod_state::fanout::Fanout::new(outbox.clone()),
        connections: Default::default(),
        pod_memory: Default::default(),
        blobs,
        dialbacks: Default::default(),
        kube_access,
    }));
    // What's queued for a parked session's absent agent wakes the session: a message, or news it has to act on.
    // Before any session's egress is applied, or the listener written, on every replica alike.
    state.cilium.share(
        &state.policies.hosts(),
        &sloppod_observe::config::PACKAGE_HOSTS,
    );
    let waker = state.clone();
    state.hub.set_proposal_kinds(state.proposals.clone());
    state.hub.set_fanout(outbox.clone());
    state.hub.set_blobs(state.blobs.clone());
    state.quotas.set_fanout(outbox.clone());
    state.spending.set_fanout(outbox.clone());
    state.github_events.set_fanout(outbox);
    tokio::spawn(fanout::listen(state.clone()));
    state
        .traces
        .read_sessions_from(state.db.clone(), state.texts.clone());
    state.traces.count_in(state.events.clone());
    state.hub.set_traces(state.traces.clone());
    state.traces.restore(&state.db).await;
    state.tool_streams.set_tools_changed(Arc::new(|state, id| {
        Box::pin(async move { mcp::tools_changed(&state, id).await })
    }));
    state.hub.set_waker(Arc::new(move |id, why| {
        let state = waker.clone();
        Box::pin(async move { lifecycle::wake_queued(&state, id, why).await })
    }));
    let usage = state.clone();
    state.hub.set_usage_seen(Arc::new(move |id, update| {
        // When the report came is taken as it arrives: which account it's about is the one attached then.
        let (state, at) = (usage.clone(), chrono::Utc::now());
        Box::pin(async move {
            let attached = state.credentials.attached_as_of(&id.to_string(), credentials::CLAUDE, at).await;
            link::keep_context(&state.db, &state.hub, id, &update, at).await;
            match attached {
                Ok(attached) => quota::seen(&state, id, update, at, attached).await,
                // Without it the report could be kept against whichever account would be chosen now.
                Err(e) => tracing::warn!(session = %id, error = %e, "reading the account a usage report is about"),
            }
        })
    }));
    let limited = state.clone();
    state.hub.set_limit_hit(Arc::new(move |id, reset| {
        let state = limited.clone();
        Box::pin(async move {
            let next = limits::hit(&state, id, reset).await;
            if let limits::Next::Wait(reset) = next
                && let Err(e) = autopilot::digest::limited(&state.db, id, limits::wait_until(reset, chrono::Utc::now())).await
            {
                tracing::warn!(session = %id, error = %e, "recording that a digest session hit its usage limit");
            }
            next
        })
    }));
    let failed = state.clone();
    state.hub.set_turn_failed(Arc::new(move |id, error| {
        // When it failed is taken as it's told: which account it's about is the one attached then.
        let (state, at) = (failed.clone(), chrono::Utc::now());
        Box::pin(async move { limits::turn_failed(&state, id, &error, at).await })
    }));
    let mut standing = state.credentials.standing();
    let told = state.clone();
    tokio::spawn(async move {
        loop {
            match standing.recv().await {
                Ok(change) => told.events.emit_unattached(events::credential_standing(
                    &change.owner,
                    change.id,
                    &change.kind,
                    &change.name,
                    change.rejected.as_ref().map(|r| r.reason.as_str()),
                )),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    limits::follow_quotas(&state);
    quota::announce_resets(&state);
    let settled = state.clone();
    state.hub.set_settle_silent_after(
        state
            .config
            .turn_settle_silent_after
            .get()
            .and_then(|after| after.to_std().ok()),
        Some(Arc::new(move |id, silent, how| {
            settled
                .events
                .emit(id, events::turn_force_settled(silent, how));
        })),
    );
    let checker = state.clone();
    state.hub.set_turn_ended(Arc::new(move |id| {
        let state = checker.clone();
        Box::pin(async move {
            // Once a report on the agent's commands covers the turn's end, which a restart waits for.
            let restart = state.clone();
            tokio::spawn(async move {
                tokio::time::sleep(
                    sloppod_protocol::link::COMMANDS_EVERY + std::time::Duration::from_secs(3),
                )
                .await;
                lifecycle::restart_if_due(&restart, id).await;
            });
            // While the prompt cache is warm, so a nudge to push costs little (ADR 25).
            if checkouts::turn_ended(&state, id).await {
                // A sealed file the pod couldn't write before (its checkout wasn't there, say) is tried again.
                secrets::deliver(&state, id).await;
            }
            inference::check_turn_end(&state, id).await
        })
    }));
    // The shared listener is written by the replica that holds its job (ADR 38), as it takes it: at startup, or later
    // once the replica that held it is gone. At startup the replica waits until the listener is there, written by
    // itself if it takes the job (a failure to write it fails the start, as before) or by the replica that holds it,
    // so it isn't ready without it. A later write is tried again until it works.
    let written = loop {
        match jobs::Lease::try_take(&state.db, state.replica, jobs::Job::Listener).await {
            Ok(Some(lease)) => {
                if install_listener(&state, &lease)
                    .await
                    .context("installing the egress listener")?
                {
                    break Some(lease.epoch);
                }
            }
            Ok(None) => match state.cilium.has_listener().await {
                Ok(true) => break None,
                Ok(false) => tracing::info!(
                    "waiting for the replica that holds the listener's job to write it"
                ),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "looking for the egress listener")
                }
            },
            Err(e) => tracing::warn!(error = %e, "taking the egress listener's job; trying again"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    {
        let state = state.clone();
        let schedule = match written {
            Some(epoch) => jobs::Schedule::ran(jobs::Job::Listener, None, epoch),
            None => jobs::Schedule::new(jobs::Job::Listener, None),
        };
        jobs::RUNS.spawn(state.db.clone(), state.replica, schedule, move |lease| {
            let state = state.clone();
            async move {
                // Not written under it, or failed: tried again if it still holds it, and taken by another if not.
                match install_listener(&state, &lease).await {
                    Ok(written) => written,
                    Err(e) => {
                        tracing::error!(error = %format!("{e:#}"), "installing the egress listener; trying again");
                        false
                    }
                }
            }
        });
    }

    reconcile(&state).await;
    // Each session's RBAC bindings follow its live grants, and every grant of a level whose rules changed is suspended
    // (ADR 2, 11).
    if state.kube_access.settings.active() {
        sloppod_lifecycle::kube::follow_levels(&state);
        let state = state.clone();
        tokio::spawn(async move { sloppod_lifecycle::kube::reconcile_all(&state).await });
    } else if let Ok(left) = sloppod_db::kube::sessions(&state.db).await
        && !left.is_empty()
    {
        // Turned off with access left: the chart took back what the runtime would remove it with (docs/deploy.md).
        tracing::warn!(
            sessions = left.len(),
            "Kubernetes access is off, but sessions still have kube grants or bindings: revoke them with it on first"
        );
    }
    {
        let state = state.clone();
        tokio::spawn(async move {
            // From one interval after startup's reconcile on.
            let start = tokio::time::Instant::now() + reconcile::EVERY;
            let mut every = tokio::time::interval_at(start, reconcile::EVERY);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                reconcile::run(&state).await;
            }
        });
    }
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                every.tick().await;
                lifecycle::sweep_expired_grants(&state).await;
                // A workspace copied from another session's that never provisioned is placed fresh (#478).
                lifecycle::sweep_copied_workspaces(&state).await;
                storage::release_unused(&state).await;
                lifecycle::archive_parked(&state).await;
                reviews::withdraw_archived(&state).await;
                reviews::sweep_kept_reviewers(&state).await;
                lifecycle::restart_out_of_date(&state).await;
                let dropped = state.hub.drop_quiet(QUIET);
                if dropped > 0 {
                    tracing::debug!(dropped, "dropped the live state of sessions nothing needs");
                }
            }
        });
    }
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                every.tick().await;
                lifecycle::purge_deleted(&state).await;
                storage::purge_stopped(&state).await;
                lifecycle::sweep_endpoint_keys(&state).await;
                webhooks::purge(&state).await;
                if let Err(e) = sloppod_db::pushes::purge_sources(&state.db).await {
                    tracing::warn!(error = %e, "forgetting where old pushes were sent from");
                }
                uploads::sweep(&state.db, state.blobs.as_ref()).await;
                replicas::forget_dead(&state.db).await;
            }
        });
    }
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                every.tick().await;
                // Sessions nobody owns, e.g. those a replica that died held, before the jobs over the ones this owns.
                reconcile::claim_unowned(&state).await;
                // First, so a review session that ought to be parked isn't given a new pod instead.
                reviews::settle_reviewers(&state).await;
                lifecycle::roll_images(&state).await;
                lifecycle::ask_about_commands(&state).await;
                // Approved proposals a replica that died, or a restart, left behind (ADR 38).
                proposals::resume_approved(&state).await;
                // Merge watches no live replica holds: a dead replica's, or ones it couldn't claim before.
                proposals::resume_merge_watches(&state).await;
                // Review rounds another replica started, which this one follows if it owns the reviewer.
                reviews::resume_round_watches(&state).await;
            }
        });
    }
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(30));
            loop {
                every.tick().await;
                room::say_why(&state).await;
            }
        });
    }
    {
        // Often enough that a pod moving for memory goes soon after its agent ends its turn (ADR 39).
        let state = state.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(10));
            loop {
                every.tick().await;
                moves::sweep(&state).await;
            }
        });
    }
    let told = room::Told::default();
    jobs::every(
        &state,
        jobs::Job::Room,
        Duration::from_secs(30),
        move |state, lease| {
            let told = told.clone();
            async move { room::check(&state, &lease, &told).await }
        },
    );
    jobs::every(
        &state,
        jobs::Job::ChatgptQuota,
        Duration::from_secs(300),
        |state, lease| async move { quota::read_chatgpt(&state, &lease).await },
    );
    jobs::every(
        &state,
        jobs::Job::LitellmSpend,
        Duration::from_secs(300),
        |state, lease| async move { spend::poll(&state, &lease).await },
    );
    jobs::every(
        &state,
        jobs::Job::Transcripts,
        Duration::from_secs(60),
        |state, lease| async move { transcripts::sweep(&state.db, state.blobs.as_ref(), &lease).await },
    );
    jobs::every(
        &state,
        jobs::Job::Leftovers,
        Duration::from_secs(3600),
        |state, lease| async move { storage::sweep_leftovers(&state, &lease).await },
    );
    if state.config.tool_store_dir.is_some() {
        jobs::every(
            &state,
            jobs::Job::ToolLocks,
            sloppod_lifecycle::tool_store::RENEW_EVERY,
            |state, lease| async move { sloppod_lifecycle::tool_store::renew(&state, &lease).await },
        );
    }
    jobs::every(
        &state,
        jobs::Job::GithubTokens,
        credentials::REACH_READ_EVERY,
        |state, lease| async move { state.credentials.refresh_repository_tokens(&lease).await },
    );
    jobs::every(
        &state,
        jobs::Job::ShownCopies,
        Duration::from_secs(3600),
        |state, _lease| async move {
            let published = match publications::Publications::of(&state).sweep().await {
                Ok(removed) => {
                    if removed > 0 {
                        tracing::info!(removed, "swept published files' snapshots nothing needs");
                    }
                    true
                }
                Err(e) => {
                    tracing::warn!(error = %e, "sweeping published files' snapshots");
                    false
                }
            };
            let shown = match shown::Shown::of(&state).sweep().await {
                Ok(removed) => {
                    if removed > 0 {
                        tracing::info!(removed, "swept shown files' copies whose record has gone");
                    }
                    true
                }
                Err(e) => {
                    tracing::warn!(error = %e, "sweeping shown files' copies");
                    false
                }
            };
            shown && published
        },
    );

    tokio::spawn(rebases::run(
        state.clone(),
        pushes_to_recheck,
        Arc::new(proposals::Reapproving),
    ));
    tokio::spawn(board::run(state.clone(), pushes_to_board));
    tokio::spawn(pulls::run(state.clone()));
    tokio::spawn(highlights::run(state.clone()));
    tokio::spawn(waits::run(state.clone()));
    tokio::spawn(waits::check::run_due(state.clone()));
    tokio::spawn(waits::pull::run(state.clone()));
    tokio::spawn(proposals::follow_undecided(state.clone()));
    tokio::spawn(work::poll::run(state.clone()));
    tokio::spawn(costs::run(state.clone()));
    tokio::spawn(autopilot::run_controller(state.clone()));
    tokio::spawn(history::backfill(state.db.clone()));
    // Shared with the drain, which stops it before it frees the replica's claims.
    let embedding =
        Arc::new(tokio::sync::Mutex::new(state.semantic.clone().map(
            |semantic| tokio::spawn(semantic.run(state.db.clone(), state.replica)),
        )));
    metrics::start(&state, meters.clone());
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(120));
            loop {
                every.tick().await;
                inference::park_idle(&state).await;
                subsessions::park_finished(&state).await;
                lifecycle::park_idle(&state).await;
            }
        });
    }
    {
        let state = state.clone();
        tokio::spawn(async move {
            // Often enough that a session that declared itself done parks soon after its minute of grace.
            let mut every = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                every.tick().await;
                lifecycle::park_settled(&state).await;
            }
        });
    }
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(
                state
                    .config
                    .wait_tick
                    .unwrap_or(std::time::Duration::from_secs(30)),
            );
            loop {
                every.tick().await;
                waits::park(&state).await;
            }
        });
    }
    // The servers keep accepting until the replica has drained, then let their requests in flight finish.
    let (close, closed) = closing::channel();
    let mut authz = tokio::spawn(authz::serve(
        config.authz_listen,
        state.clone(),
        meters,
        closed.clone(),
    ));
    // Calls on sessions another replica owns go there, and theirs on this one's come here (ADR 38).
    let peer_tls = peers::Tls::new(&state.ca)?;
    let peer_listener = tokio::net::TcpListener::bind(config.peer_listen).await?;
    let links = peers::Links::new(replica, config.peer_listen.port(), &peer_tls);
    state.hub.set_peers(links.peers());
    let peer_link = peers::serve(
        peer_listener,
        peer_tls,
        replica,
        peers::serve_state(state.clone()),
        state.hub.clone(),
    );
    let ui = csp::ui(&config.ui_dir, config.preview_domain.as_deref());
    let app = Router::new()
        .nest("/api/v1", api::routes())
        .route("/acp", get(acp::handler))
        .route(oauth::CALLBACK_PATH, get(oauth::callback))
        // Users' requests are traced, from here up; GitHub's deliveries, the client document authorization servers
        // read, probes and the UI's files (the fallback) aren't.
        .route_layer(axum::middleware::from_fn_with_state(
            state.traces.clone(),
            traces::requests::layer,
        ))
        .route(webhooks::PATH, post(webhooks::receive))
        .route(webhooks::FORGEJO_PATH, post(webhooks::receive_forgejo))
        .merge(publications::routes(get(publications::serve)))
        .route(oauth::CLIENT_PATH, get(oauth::client_document))
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
        .fallback_service(ui)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            origin::same_origin,
        ))
        .with_state(state.clone());
    let sessions = Router::new()
        .route(sloppod_protocol::link::PATH, get(link::handler))
        .route(
            &format!("{}/{{name}}", sloppod_protocol::link::TRANSCRIPT_PATH),
            get(link::transcript),
        )
        .route(
            &format!("{}/{{id}}", sloppod_protocol::link::STREAM_PATH),
            get(streams::dialback),
        )
        .route("/mcp", post(mcp::handler).get(mcp::stream))
        .route(
            &format!("{}/{{*path}}", endpoint::PREFIX),
            any(endpoint_proxy),
        )
        .route(
            &format!("{}/v1/{{signal}}", telemetry::PREFIX),
            post(telemetry::proxy),
        )
        .route(memory::PREFIX, any(memory::proxy))
        .route(&format!("{}/{{*path}}", memory::PREFIX), any(memory::proxy))
        .route(
            &format!("{}/{{name}}", definitions::PREFIX),
            any(definitions::proxy),
        )
        .route(
            &format!("{}/{{name}}/{{*rest}}", definitions::PREFIX),
            any(definitions::proxy),
        )
        .route("/healthz", get(|| async { "ok" }))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let sessions_listener = tokio::net::TcpListener::bind(config.sessions_listen).await?;
    // Only now may draining replicas hand it sessions (ADR 38, "Deploys"): their supervisors can link here.
    replicas::listening(&state.db, state.replica, &state.hub).await;
    // Preview hosts on a port of their own (ADR 34), only when there's a domain for them.
    let mut previews = match &config.preview_domain {
        Some(domain) => {
            let app = previews::Previews::new(
                domain.clone(),
                state.db.clone(),
                Arc::new(previews::LivePods(state.clone())),
                shown::Shown::of(&state),
                state.blobs.clone(),
            )
            .with_viewers(config.viewers_dir.clone())
            .router();
            let listener = tokio::net::TcpListener::bind(config.previews_listen).await?;
            tracing::info!(listen = %config.previews_listen, %domain, "serving previews");
            tokio::spawn(closing::serve(listener, app, closed.clone()))
        }
        None => tokio::spawn(async { Ok(()) }),
    };
    tracing::info!(
        listen = %config.listen,
        sessions = %config.sessions_listen,
        authz = %config.authz_listen,
        peers = %config.peer_listen,
        "sloppod runtime up"
    );
    let mut http = tokio::spawn(closing::serve(listener, app, closed.clone()));
    let mut sessions = tokio::spawn(closing::serve(sessions_listener, sessions, closed));
    let previewing = config.preview_domain.is_some();
    let mut runs_stopped = true;
    let mut close_by = tokio::time::Instant::now() + closing::CLOSE;
    // A server that ends before the close has failed; the replica exits rather than serving without it.
    tokio::select! {
        result = &mut http => anyhow::bail!("the HTTP server stopped: {:?}", result?),
        result = &mut sessions => anyhow::bail!("the sessions' server stopped: {:?}", result?),
        result = &mut previews, if previewing => anyhow::bail!("the previews' server stopped: {:?}", result?),
        result = &mut authz => anyhow::bail!("the authorizer stopped: {:?}", result?),
        () = peer_link => {}
        (stopped, signalled) = stopping(&state, embedding.clone()) => {
            runs_stopped = stopped;
            close_by = closing::close_by(signalled);
        }
    }
    // Waited for within a bound, so the rest of the stop fits in the pod's grace period; what's still open then goes on
    // until the process exits.
    close.close();
    if tokio::time::timeout_at(close_by, async {
        let _ = tokio::join!(&mut http, &mut sessions, &mut previews, &mut authz);
    })
    .await
    .is_err()
    {
        // Envoy's access log streams don't end by themselves, so this is the usual case with any open.
        tracing::info!(
            "connections still open after the servers closed; they go on until the replica exits"
        );
    }
    // The heartbeat stops first, or it would write the row again after it was deleted.
    stop_embedding(&embedding).await;
    heartbeat.abort();
    let _ = heartbeat.await;
    if runs_stopped {
        replicas::deregister(&state.db, state.replica).await;
    } else {
        // Deregistering would free the leases of the job runs still going; the row lapses once the process is gone.
        tracing::warn!(
            "job runs still going; leaving the replica's row to lapse rather than deregistering"
        );
    }
    // After the model answers in flight have finished, so their spans go too.
    state.traces.shutdown().await;
    Ok(())
}

/// The readiness probe: failed once the replica starts to stop (ADR 38, "Deploys"), so the Service sends it nothing new.
async fn ready(state: axum::extract::State<AppState>) -> axum::http::StatusCode {
    if state.hub.stopping() {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    } else {
        axum::http::StatusCode::OK
    }
}

/// A session's request to its endpoint model, which comes to the runtime rather than through the egress authorizer, so
/// a turn on one doesn't look like egress refused (`SloppodAuthorizerSilent`).
async fn endpoint_proxy(
    state: axum::extract::State<AppState>,
    peer: axum::extract::ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
) -> axum::response::Response {
    metrics::seen();
    endpoint::proxy(state, peer, request).await
}

/// Writes the shared egress listener under the listener job's `lease` (ADR 38); says whether it did, which it doesn't
/// once the lease is gone, or when another write came in between. The lease's row is held for the write, so no other
/// replica can take the job over meanwhile. That lasts only as long as the connection and the timeout do, so the write
/// itself is also conditional on the version it read: one that lingered on the API server past them can't land over a
/// newer holder's, and the newer holder's, if it read before that one landed, is refused and tried again.
async fn install_listener(state: &AppState, lease: &jobs::Lease) -> anyhow::Result<bool> {
    let mut held = state.db.begin().await?;
    if !lease.fence(&mut held).await? {
        return Ok(false);
    }
    let written = tokio::time::timeout(LISTENER_WRITE, state.install_listener())
        .await
        .context("writing the egress listener timed out")??;
    held.commit().await?;
    if !written {
        tracing::info!(
            epoch = lease.epoch,
            "the egress listener changed while writing it; trying again"
        );
        return Ok(false);
    }
    tracing::info!(epoch = lease.epoch, "wrote the egress listener");
    // Only the Helm test needs it, so a failure is no reason to fail the start; the test fails instead.
    match tokio::time::timeout(CANARY_WRITE, state.cilium.install_canary()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(error = %format!("{e:#}"), "writing the egress canary"),
        Err(_) => tracing::warn!("writing the egress canary timed out"),
    }
    if state.kube_access.settings.active() {
        install_kube(state)
            .await
            .context("writing the kube listeners' shared config")?;
    }
    Ok(true)
}

/// The cluster's CA, as the runtime's own pod has it.
const CLUSTER_CA: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";

/// Writes the kube listeners' shared config (ADR 11, 2026-12-10): a certificate for the `kubernetes` Service's names
/// and ClusterIP.
async fn install_kube(state: &AppState) -> anyhow::Result<()> {
    let cluster_ip = std::env::var("KUBERNETES_SERVICE_HOST").unwrap_or_default();
    let hosts = sloppod_enforcer::kube_hosts(&cluster_ip, &state.config.cluster_domain);
    tokio::time::timeout(LISTENER_WRITE, state.cilium.install_kube(&hosts))
        .await
        .context("writing it timed out")??;
    Ok(())
}

/// How long writing the shared listener may hold its job's lease against a takeover.
const LISTENER_WRITE: Duration = Duration::from_secs(30);

/// How long writing the egress canary may hold up the start.
const CANARY_WRITE: Duration = Duration::from_secs(10);

/// The semantic embedding loop, while it runs.
type Embedding = Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>;

/// Stops the embedding loop and waits for it: it claims its rows without their locks, so it stops before its claims are
/// freed, or another replica would embed them again beside it.
async fn stop_embedding(embedding: &Embedding) {
    if let Some(embedding) = embedding.lock().await.take() {
        embedding.abort();
        let _ = embedding.await;
    }
}

/// Waits for the runtime to be told to stop, then lets model answers in flight finish (#461): a deploy would otherwise
/// cut every one of them. The agents try a cut answer again, but that costs the tokens already spent on it. New ones
/// are refused meanwhile, and the agents try those again against the next runtime.
async fn stopping(state: &AppState, embedding: Embedding) -> (bool, tokio::time::Instant) {
    let mut terminate = match tokio::signal::unix::signal(
        tokio::signal::unix::SignalKind::terminate(),
    ) {
        Ok(signal) => signal,
        Err(e) => {
            tracing::warn!(error = %e, "listening for SIGTERM; a stop won't wait for model answers");
            return std::future::pending().await;
        }
    };
    tokio::select! {
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    let signalled = tokio::time::Instant::now();
    // The drain (ADR 38, "Deploys"), alongside, so a slow database doesn't eat into the time model answers have to
    // finish. Draining first, so the replica takes no job, row or session back, and fails its readiness; its job runs
    // and claimed work stop before their leases and claims go, so the next holder's don't overlap them.
    let held = state.clone();
    let handoff = tokio::spawn(async move {
        let (state, db, replica) = (&held, &held.db, held.replica);
        replicas::start_draining(&state.hub, db, replica).await;
        let marked = replicas::drain(db.clone(), replica).await;
        // Before any lease goes: the replica that takes the gauges over reports them from then on.
        let gauges = metrics::stop_reporting(Duration::from_secs(5)).await;
        // Embedding claims its rows without a worker's count, so it stops before its claims can go.
        stop_embedding(&embedding).await;
        let (runs, claimed, pushes) = tokio::join!(
            jobs::RUNS.stop(Duration::from_secs(20)),
            sloppod_db::claims::stop(replica, Duration::from_secs(20)),
            // The board's updates aren't resumed elsewhere, and a recheck resumed elsewhere starts over, so they're waited
            // for alongside, though they hold no lease or claim.
            rebases::settle(Duration::from_secs(20)),
        );
        if !pushes {
            tracing::warn!(
                "rechecks or board updates after pushes didn't finish in time; they stop with the process, and another replica resumes the rechecks"
            );
        }
        // A run or a worker still going keeps its lease and claims until the process is gone, as does a claim of the
        // gauges' that didn't end, so nothing taken over overlaps it.
        let stopped = runs && claimed && gauges;
        if stopped {
            jobs::release(db, replica).await;
            sloppod_db::claims::release_replica(db, replica).await;
        } else {
            tracing::warn!(
                "job runs or claimed work didn't finish in time; their leases and claims lapse once the process is gone"
            );
        }
        // Bounded, so the rest of the drain fits in the pod's grace period: sessions not handed off by then are kept,
        // and their leases go as the replica deregisters.
        // A replica whose row isn't marked draining hands nothing off: the replica a supervisor is sent to wouldn't know
        // to wait for the lease, and would send it straight back. Its sessions stay until it exits, as with one replica.
        let handed = if marked {
            state
                .hub
                .hand_off_all(
                    |at| {
                        at.parse()
                            .ok()
                            .map(|ip: std::net::IpAddr| state.config.replica_url(ip))
                    },
                    tokio::time::Instant::now() + Duration::from_secs(20),
                )
                .await
        } else {
            tracing::warn!(
                "this replica couldn't mark itself draining; its sessions stay until it exits"
            );
            session::HandOffs {
                kept: state.hub.entries(),
                ..Default::default()
            }
        };
        tracing::info!(
            handed = handed.handed,
            released = handed.released,
            kept = handed.kept,
            "handed the replica's sessions off"
        );
        // Its UIs reconnect to another replica, and resume there.
        state.hub.go_away();
        // The redirects and closes are sent by each connection's own writer: the process waits for them, or a stop
        // with nothing else to wait for would cut them off. Links the replica kept stay open until it exits.
        let sent = tokio::time::timeout(Duration::from_secs(5), async {
            while state.connections.acp.get() > 0 || state.connections.links.get() > handed.kept {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        if sent.is_err() {
            tracing::warn!(
                acp = state.connections.acp.get(),
                links = state.connections.links.get(),
                "connections still open after the drain; they're cut as the replica exits"
            );
        }
        stopped
    });
    let open = state.inference_streams.open();
    tracing::info!(open, "stopping; letting model answers in flight finish");
    let left = state.inference_streams.drain(endpoint::DRAIN).await;
    if left > 0 {
        tracing::warn!(
            left,
            "stopping with model answers still in flight; their agents try them again"
        );
    }
    // Before the replica deregisters, which frees its leases too.
    let stopped = handoff.await.unwrap_or(false);
    // The proxies in front may still send it requests until its endpoint's removal reaches them.
    tokio::time::sleep_until(signalled + closing::LINGER).await;
    (stopped, signalled)
}

/// How long nothing needs a session before the hub drops its live state (ADR 38).
const QUIET: std::time::Duration = std::time::Duration::from_secs(300);

/// Brings session pods and policies back in line with the database after a restart. The sessions themselves are taken
/// on one by one as this replica claims them (ADR 38): the ones nobody owns by the sweep here and every minute after
/// ([`reconcile::claim_unowned`]), and running ones as their supervisors connect again.
async fn reconcile(state: &AppState) {
    // Parking releases a session's egress, but one that failed to, or was parked before it did, still holds it.
    match db::parked_sessions(&state.db).await {
        Ok(parked) => {
            for session in parked {
                // The fence it puts back is the parked session's policy again, which the storage sweep removes once its
                // pod is confirmed gone (#455), so it's no longer released. Only while it's still parked: in a rolling
                // deploy the other replica may be waking it.
                let fenced = state
                    .hub
                    .while_parked_held(session.id, |_, egress| async move {
                        egress.release(&*state.enforcer).await?;
                        db::set_released(&state.db, session.id, false).await?;
                        Ok(())
                    })
                    .await;
                if let Err(e) = fenced {
                    tracing::warn!(session = %session.id, error = %e, "releasing a parked session's egress");
                }
            }
        }
        Err(e) => tracing::error!(error = %e, "listing parked sessions"),
    }
    reconcile::claim_unowned(state).await;
    proposals::resume_approved(state).await;
    reviews::resume_round_watches(state).await;
    proposals::resume_merge_watches(state).await;
}

/// The `namespace` capability's settings (ADR 13, 2026-12-22), where the chart names its ClusterRole.
fn own_namespaces(
    config: &crate::config::Config,
) -> anyhow::Result<Option<sloppod_base::namespaces::Settings>> {
    use sloppod_base::namespaces::{LEVEL, Quota, Settings, resources};
    let Some(role) = config
        .namespace_role
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return Ok(None);
    };
    if config.kube_levels().iter().any(|(name, _)| name == LEVEL) {
        anyhow::bail!(
            "`{LEVEL}` is the namespace capability's own level; give the kube level another name"
        );
    }
    let bad = |what: &'static str| move |e: String| anyhow::anyhow!("{what}: {e}");
    let default = Quota::from_spec(&config.namespace_quota_default)
        .map_err(bad("SLOPPOD_NAMESPACE_QUOTA_DEFAULT"))?;
    let max = Quota::from_spec(&config.namespace_quota_max)
        .map_err(bad("SLOPPOD_NAMESPACE_QUOTA_MAX"))?;
    if let Some((part, most)) = default.over(&max) {
        anyhow::bail!("the namespace quota's default {part} is above its maximum, {most}");
    }
    Ok(Some(Settings {
        cluster_role: role.to_owned(),
        default,
        max,
        default_request: resources(&config.namespace_default_request)
            .map_err(bad("SLOPPOD_NAMESPACE_DEFAULT_REQUEST"))?,
        default_limit: resources(&config.namespace_default_limit)
            .map_err(bad("SLOPPOD_NAMESPACE_DEFAULT_LIMIT"))?,
    }))
}
