//! The runtime's state, shared by every request and task ([`AppState`]), and the types it holds: the registries of
//! extension points, the small state structs the runtime's modules keep in it, and what every module that serves a
//! request needs of it (who a request is from, which session calls).

pub mod adapter;
pub mod connections;
pub mod endpoint;
pub mod fanout;
pub mod identity;
pub mod inference;
pub mod mcp;
mod oidc;
pub mod pod_memory;
pub mod policies;
pub mod quota;
pub mod rebases;
pub mod secrets;
pub mod sources;
pub mod spend;
pub mod streams;
pub mod users;
pub mod webhooks;

use std::ops::Deref;
use std::sync::Arc;

use sloppod_accounts::credentials::Credentials;
use sloppod_base::pods::PodIndex;
use sloppod_base::proxy;
use sloppod_contracts::blob::BlobStore;
use sloppod_contracts::{Enforcer, PlacementBackend, RequestPolicy};
use sloppod_db::semantic;
use sloppod_enforcer::{Cilium, tls};
use sloppod_github as github;
use sloppod_observe::config::Config;
use sloppod_observe::{events, texts, traces};
use sloppod_session::proposal_kinds::ProposalKinds;
use sloppod_session::session::Hub;
use sqlx::PgPool;

use crate::policies::Policies;
pub struct Inner {
    pub config: Config,
    /// Who a request to the user API is from (ADR 23).
    pub auth: users::Auth,
    pub db: PgPool,
    pub kube: kube::Client,
    pub pods: PodIndex,
    pub hub: Arc<Hub>,
    pub credentials: Arc<Credentials>,
    pub policies: Policies,
    /// Decides session requests to memini, which reach it through the runtime rather than the egress listener.
    pub memory: Arc<dyn RequestPolicy>,
    /// Decides session requests to the endpoint their model is on (#461), which reach it through the runtime.
    pub endpoint: Arc<dyn RequestPolicy>,
    /// The model providers for endpoint models (#461): the owner's own endpoints, and the LiteLLM operator's proxies.
    pub providers: Arc<endpoint::Providers>,
    /// The definition sources (#405): where owners find MCP servers to add, such as the ToolHive operator's.
    pub sources: Arc<sources::Sources>,
    pub proposals: ProposalKinds,
    pub placement: Arc<dyn PlacementBackend>,
    pub enforcer: Arc<dyn Enforcer>,
    pub cilium: Arc<Cilium>,
    /// Where requests to owners' MCP servers may go: not back to the runtime.
    pub reach: proxy::Reach,
    /// The same, for model endpoints: no total timeout, only an idle one, since answers stream for minutes.
    pub inference_reach: proxy::Reach,
    /// Model answers streaming through the runtime, which a stopping runtime lets finish.
    pub inference_streams: Arc<endpoint::Streams>,
    pub ca: Arc<tls::Ca>,
    /// Where Envoy reaches the authorizer.
    pub authz: sloppod_enforcer::Authz,
    pub agents: adapter::Agents,
    /// The runtime's own small model calls (ADR 26).
    pub inference: inference::Inference,
    /// Pushes to heads of pull requests set to merge themselves, waiting to be rechecked (#106).
    pub rechecks: Arc<rebases::Rechecks>,
    /// When the authorizer let pushes through, for work that needs branches to hold still.
    pub pushes: Arc<dyn github::PushLog>,
    /// What's left of each inference credential's usage limits (#140).
    pub quotas: quota::Quotas,
    /// What sessions on endpoint models spend changes for each owner (#461).
    pub spending: spend::Spending,
    /// What each session's agent was last told its tools are, to tell it when they change (#323).
    pub tool_streams: mcp::ToolStreams,
    /// What happens to sessions, to the deployment's logs and metrics (#487).
    pub events: events::Events,
    /// The runtime's traces (#487).
    pub traces: traces::Traces,
    /// The version of each text agents are given, for telemetry to name (#564).
    pub texts: Arc<texts::Texts>,
    /// Semantic matching for `sessions_search`, when an embeddings endpoint is configured and the database keeps vectors.
    pub semantic: Option<Arc<semantic::Semantic>>,
    /// GitHub's webhook deliveries, passed on to what watches GitHub (#204).
    pub github_events: webhooks::Events,
    /// The sealers secrets a session asks for are sealed with (ADR 36).
    pub sealers: secrets::Sealers,
    /// This process as one of the runtime's replicas (ADR 38), new each time it starts.
    pub replica: uuid::Uuid,
    /// What this replica tells the other replicas of, and hears went unheard from them (ADR 38).
    pub fanout: fanout::Fanout,
    /// The connections this replica holds open, for its gauges.
    pub connections: connections::Connections,
    /// What the session pods linked here last said of their memory (ADR 39).
    pub pod_memory: pod_memory::PodMemory,
    /// Where large bytes the runtime can lose are kept, such as copies of shown files (ADR 34).
    pub blobs: Arc<dyn BlobStore>,
    /// Streams asked of session pods (ADR 34), awaiting their dial-backs.
    pub dialbacks: streams::Dialbacks<axum::extract::ws::WebSocket>,
    /// The `kube` capability: its levels as their ClusterRoles are now, and where it may be granted (ADR 2).
    pub kube_access: Arc<sloppod_base::kube_access::KubeAccess>,
}

#[derive(Clone)]
pub struct AppState(pub Arc<Inner>);

impl Deref for AppState {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl Inner {
    /// The memory namespace for a session about `repo`; sessions without a project get a holding namespace (ADR 8).
    /// A repository's namespace is shared by everyone working on it; other sessions stay under their owner's home.
    pub fn memory_namespace(&self, repo: Option<&str>, home: &str) -> String {
        let prefix = &self.config.memini_namespace_prefix;
        match repo {
            Some(repo) => format!("{prefix}{repo}"),
            None => format!("{prefix}{home}/unsorted"),
        }
    }

    /// (Re)writes the egress listener; its certificate covers every intercepted host and the deployment's direct hosts
    /// (`Cilium::share`). Says `false` when another write came in between (see `Cilium::install_listener`).
    pub async fn install_listener(&self) -> anyhow::Result<bool> {
        self.cilium
            .install_listener(&self.authz, &self.config.envoy_trusted_ca)
            .await
    }
}
