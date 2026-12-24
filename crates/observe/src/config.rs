use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

/// The hosts a session holding `packages` reaches directly, without the authorizer (ADR 11): language package
/// registries and toolchain downloads, GitHub's release and raw hosts, and the public container and chart registries
/// with the hosts their downloads redirect to. A `*` matches within one DNS label, and a leading `**.` any number of
/// labels. Hosts beyond these are the users' own, kept in the database (#95).
pub static PACKAGE_HOSTS: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(|| PACKAGE_HOSTS_LIST.split(',').map(str::to_owned).collect());

const PACKAGE_HOSTS_LIST: &str = "static.rust-lang.org,sh.rustup.rs,index.crates.io,static.crates.io,crates.io,\
objects.githubusercontent.com,release-assets.githubusercontent.com,raw.githubusercontent.com,codeload.github.com,\
registry.npmjs.org,nodejs.org,pypi.org,files.pythonhosted.org,mise.jdx.dev,mise-versions.jdx.dev,\
dl.k8s.io,get.helm.sh,proxy.golang.org,sum.golang.org,storage.googleapis.com,dl.google.com,go.dev,golang.org,\
ghcr.io,pkg-containers.githubusercontent.com,\
registry.k8s.io,*-docker.pkg.dev,gcr.io,mirror.gcr.io,\
quay.io,cdn*.quay.io,quayio-production-s3.s3.amazonaws.com,\
docker.io,index.docker.io,registry-1.docker.io,auth.docker.io,production.cloudflare.docker.com,\
docker-images-prod.6aa30f8b08e16409b46e0173d6de2f56.r2.cloudflarestorage.com,docker-images-prod.s3.dualstack.us-east-1.amazonaws.com,\
public.ecr.aws,d2glxqk2uabbnd.cloudfront.net,d5l0dvt14r5h8.cloudfront.net,\
factory.talos.dev,artifacthub.io,\
results-receiver.actions.githubusercontent.com,pipelines.actions.githubusercontent.com,productionresultssa*.blob.core.windows.net,\
cdn.playwright.dev,playwright.download.prss.microsoft.com,tuf-repo-cdn.sigstore.dev";

#[derive(Debug, Clone, Parser)]
#[command(version, about)]
pub struct Config {
    #[arg(long, env = "SLOPPOD_LISTEN", default_value = "0.0.0.0:8080")]
    pub listen: SocketAddr,

    /// The supervisor link and the MCP endpoint, the only things session pods may reach. Kept off the API's port
    /// so an agent can't use the API, e.g. to approve its own proposals.
    #[arg(long, env = "SLOPPOD_SESSIONS_LISTEN", default_value = "0.0.0.0:8081")]
    pub sessions_listen: SocketAddr,

    /// What sessions serve, on hosts under `preview_domain` (ADR 34). Never the API or the UI, which stay on `listen`.
    #[arg(long, env = "SLOPPOD_PREVIEWS_LISTEN", default_value = "0.0.0.0:8082")]
    pub previews_listen: SocketAddr,

    /// The domain whose hosts serve what sessions serve (ADR 34), e.g. `preview.sloppod.example`: a port's host is
    /// `<first 12 hex digits of the session id>-<port>.<domain>`. Unset, previews are off.
    #[arg(long, env = "SLOPPOD_PREVIEW_DOMAIN", value_parser = preview_domain)]
    pub preview_domain: Option<String>,

    /// Envoy `ext_authz` gRPC listener.
    #[arg(long, env = "SLOPPOD_AUTHZ_LISTEN", default_value = "0.0.0.0:9001")]
    pub authz_listen: SocketAddr,

    /// The peer link (ADR 38): the other replicas forward calls on the sessions this one owns here, over mutual TLS
    /// from the runtime's CA. Every replica serves it on the same port, where the others dial it.
    #[arg(long, env = "SLOPPOD_PEER_LISTEN", default_value = "0.0.0.0:8083")]
    pub peer_listen: SocketAddr,

    #[arg(long, env = "DATABASE_URL")]
    pub database_url: String,

    /// Namespace the runtime and its session pods live in.
    #[arg(long, env = "SLOPPOD_NAMESPACE", default_value = "sloppod")]
    pub namespace: String,

    /// The runtime's Service, used by session pods.
    #[arg(long, env = "SLOPPOD_SERVICE", default_value = "sloppod")]
    pub service: String,

    /// The authorizer's Service, whose endpoints (every ready replica) Envoy spreads its calls over (ADR 38).
    #[arg(long, env = "SLOPPOD_AUTHZ_SERVICE", default_value = "sloppod-authz")]
    pub authz_service: String,

    /// The runtime pod's own IP, which servers an owner names can't be (the chart sets it from the downward API).
    #[arg(long, env = "SLOPPOD_POD_IP")]
    pub pod_ip: Option<std::net::IpAddr>,

    /// The cluster's DNS domain. Sessions may look up names under it, and otherwise only hosts they may reach.
    #[arg(long, env = "SLOPPOD_CLUSTER_DOMAIN", default_value = "cluster.local")]
    pub cluster_domain: String,

    /// Labels selecting runtime pods, for session egress policy (`k=v,k=v`).
    #[arg(
        long,
        env = "SLOPPOD_RUNTIME_SELECTOR",
        default_value = "app.kubernetes.io/name=sloppod"
    )]
    pub runtime_selector: String,

    /// Secret holding the egress CA; created on first start.
    #[arg(long, env = "SLOPPOD_CA_SECRET", default_value = "sloppod-egress-ca")]
    pub ca_secret: String,

    #[arg(
        long,
        env = "SLOPPOD_SESSION_IMAGE",
        default_value = "ghcr.io/bo0tzz/sloppod-session:latest"
    )]
    pub session_image: String,

    #[arg(
        long,
        env = "SLOPPOD_SESSION_IMAGE_PULL_POLICY",
        default_value = "IfNotPresent"
    )]
    pub session_image_pull_policy: String,

    #[arg(
        long,
        env = "SLOPPOD_SESSION_SERVICE_ACCOUNT",
        default_value = "sloppod-session"
    )]
    pub session_service_account: String,

    #[arg(long, env = "SLOPPOD_SESSION_STORAGE_SIZE", default_value = "20Gi")]
    pub session_storage_size: String,

    #[arg(long, env = "SLOPPOD_SESSION_STORAGE_CLASS")]
    pub session_storage_class: Option<String>,

    /// The tool store's claim (ADR 12), ReadWriteMany: its installer mounts it read-write. Without it the runtime has
    /// no tool store.
    #[arg(
        long,
        env = "SLOPPOD_TOOL_STORE_CLAIM",
        requires = "tool_store_cache_claim"
    )]
    pub tool_store_claim: Option<String>,

    /// The tool store installer's own download cache.
    #[arg(long, env = "SLOPPOD_TOOL_STORE_CACHE_CLAIM")]
    pub tool_store_cache_claim: Option<String>,

    /// Where the runtime has the tool store mounted read-only, to answer for tools the store serves as they are without
    /// starting the installer (ADR 12). Without it, every request with a tool for the store starts the installer.
    #[arg(long, env = "SLOPPOD_TOOL_STORE_DIR")]
    pub tool_store_dir: Option<std::path::PathBuf>,

    /// How full a session's workspace volume may get before the runtime grows it, as a fraction (#479).
    #[arg(
        long,
        env = "SLOPPOD_SESSION_STORAGE_GROW_AT",
        default_value = "0.85",
        value_parser = fraction
    )]
    pub session_storage_grow_at: f64,

    /// How much bigger each growth makes it, as a fraction of its size (`0.5` is half again), never less than
    /// the runtime's `storage::LEAST_GROWTH` (#479).
    #[arg(
        long,
        env = "SLOPPOD_SESSION_STORAGE_GROW_BY",
        default_value = "0.5",
        value_parser = fraction
    )]
    pub session_storage_grow_by: f64,

    /// The largest a session's workspace volume may grow to, a Kubernetes quantity like `100Gi` (#479).
    #[arg(
        long,
        env = "SLOPPOD_SESSION_STORAGE_MAX_SIZE",
        default_value = "100Gi",
        value_parser = quantity
    )]
    pub session_storage_max_size: u64,

    /// How long a session stays idle before it's parked (ADR 25), e.g. `4h`; `off` never parks one for that.
    #[arg(long, env = "SLOPPOD_SESSION_PARK_AFTER", default_value = "4h", value_parser = period)]
    pub session_park_after: Period,

    /// How long a session with nothing at stake stays idle before it's parked (ADR 25): its work all pushed, no pull
    /// request open, nothing in review or waiting on the user. `off` leaves those to `session_park_after`.
    #[arg(long, env = "SLOPPOD_SESSION_PARK_CLEAR_AFTER", default_value = "30m", value_parser = period)]
    pub session_park_clear_after: Period,

    /// How long a turn may stay silent after its last model call, with nothing of the agent's in flight, before the
    /// runtime cancels it so the session settles (#633); `off` never does.
    #[arg(long, env = "SLOPPOD_TURN_SETTLE_SILENT_AFTER", default_value = "3m", value_parser = period)]
    pub turn_settle_silent_after: Period,

    /// How long a session stays parked, and quiet, before it's archived (ADR 25), e.g. `14d`; `off` never archives one
    /// for that.
    #[arg(long, env = "SLOPPOD_SESSION_ARCHIVE_AFTER", default_value = "14d", value_parser = period)]
    pub session_archive_after: Period,

    /// GitHub's REST API as the runtime calls it, for end-to-end tests: dev/e2e.sh points it at a fake (`dev/mock-model.js`).
    /// Unset, it's GitHub's own.
    #[arg(long, env = "SLOPPOD_GITHUB_API", hide = true)]
    pub github_api: Option<String>,

    /// The git host the repositories sessions are given are cloned from
    /// ([`sloppod_contracts::clone_url`]), for end-to-end tests: dev/e2e.sh points it at a fake (`dev/mock-model.js`,
    /// which serves a repository over dumb HTTP), so a run installs tools from a repository of its own.
    #[arg(
        long,
        env = "SLOPPOD_GIT_BASE",
        default_value = "https://github.com",
        hide = true
    )]
    pub git_base: String,

    /// Pods sessions reach besides the runtime's, for an end-to-end test whose fake host is one of the deployment's
    /// pods: a JSON list of `{"namespace", "labels", "port"}`, e.g.
    /// `[{"namespace": "sloppod", "labels": {"app": "mock-model"}, "port": 8000}]`. Unset, sessions reach only the
    /// runtime's pods.
    #[arg(long, env = "SLOPPOD_EGRESS_PODS", hide = true)]
    pub egress_pods: Option<String>,

    /// The runtime's address outside the cluster, `https` (ADR 21, 2026-12-08), e.g. `https://sloppod.example.com`.
    /// Signing in to an MCP server that only takes OAuth needs it: the client ID metadata document is served at
    /// `<public_url>/oauth/client` and the sign-in comes back to `<public_url>/oauth/callback`. It's never taken from a
    /// request. Unset, signing in is off.
    #[arg(long, env = "SLOPPOD_PUBLIC_URL", value_parser = public_url)]
    pub public_url: Option<String>,

    /// Where published files' public links point (ADR 34, 2026-12-21), `https`, when `/public/` is routed on another
    /// host than `SLOPPOD_PUBLIC_URL`'s, e.g. on an external gateway. Unset, links are on `SLOPPOD_PUBLIC_URL`, or
    /// without either, on the UI's own origin, which the UI fills in. On a host of its own, published pages run their
    /// own inline scripts there (ADR 34, 2026-12-22).
    #[arg(long, env = "SLOPPOD_PUBLISH_URL", value_parser = public_url)]
    pub publish_url: Option<String>,

    /// The most an owner's published files' snapshots may hold together, a Kubernetes quantity like `500Mi`: a proposal
    /// to publish above it is refused.
    #[arg(
        long,
        env = "SLOPPOD_PUBLISH_QUOTA",
        default_value = "500Mi",
        value_parser = quantity
    )]
    pub publish_quota: u64,

    /// What an authorization server's consent screen calls sloppod: the client ID metadata document's `client_name`.
    #[arg(long, env = "SLOPPOD_OAUTH_CLIENT_NAME", default_value = "sloppod")]
    pub oauth_client_name: String,

    /// Lets authorization servers' endpoints be plain `http`, for end-to-end tests: dev/e2e.sh's mock authorization
    /// server (`dev/mock-oauth.js`) has no certificate. Never for a real deployment: the spec requires `https`.
    #[arg(long, env = "SLOPPOD_OAUTH_INSECURE_HTTP", hide = true)]
    pub oauth_insecure_http: bool,

    /// How long an open pull request the runtime watches may go without activity, while it isn't in a state to merge,
    /// before its session is told it looks stuck (#706), e.g. `1h`; `off` never tells it.
    #[arg(long, env = "SLOPPOD_PULL_STUCK_AFTER", default_value = "15m", value_parser = period)]
    pub pull_stuck_after: Period,

    /// How soon a wait's timer may run out at the earliest (`wait_for`, #72), e.g. `10m`.
    #[arg(long, env = "SLOPPOD_WAIT_MIN", default_value = "10m", value_parser = span)]
    pub wait_min: chrono::Duration,

    /// When a wait's timer runs out if the agent gives it none (#72): every wait has one, since webhooks get missed.
    #[arg(long, env = "SLOPPOD_WAIT_DEFAULT", default_value = "7d", value_parser = span)]
    pub wait_default: chrono::Duration,

    /// How far off a wait's timer may be at the latest (#72).
    #[arg(long, env = "SLOPPOD_WAIT_MAX", default_value = "30d", value_parser = span)]
    pub wait_max: chrono::Duration,

    /// How often a wait's check may run at the most (#72): a run every this long at the shortest, e.g. `15m`.
    #[arg(long, env = "SLOPPOD_WAIT_CHECK_EVERY_MIN", default_value = "15m", value_parser = span)]
    pub wait_check_every_min: chrono::Duration,

    /// How long a session with an open wait has to have been quiet before it parks (#72).
    #[arg(long, env = "SLOPPOD_WAIT_PARK_AFTER", default_value = "1m", value_parser = span, hide = true)]
    pub wait_park_after: chrono::Duration,

    /// How often the runtime fires waits whose timers ran out, runs the checks that are due and parks waiting
    /// sessions, for end-to-end tests: dev/e2e.sh sets it to seconds. Unset, every minute for timers and every half
    /// minute for checks and parking.
    #[arg(long, env = "SLOPPOD_WAIT_TICK", value_parser = tick, hide = true)]
    pub wait_tick: Option<std::time::Duration>,

    /// How long one run of a wait's check may take, its requests included, e.g. `10s`.
    #[arg(long, env = "SLOPPOD_WAIT_CHECK_TIMEOUT", default_value = "10s", value_parser = span)]
    pub wait_check_timeout: chrono::Duration,

    /// How much memory one run of a wait's check may use, in MiB.
    #[arg(long, env = "SLOPPOD_WAIT_CHECK_MEMORY_MIB", default_value_t = 64)]
    pub wait_check_memory_mib: u32,

    /// How many requests one run of a wait's check may make.
    #[arg(long, env = "SLOPPOD_WAIT_CHECK_REQUESTS", default_value_t = 10)]
    pub wait_check_requests: u32,

    /// How large a response a wait's check may read, in KiB.
    #[arg(long, env = "SLOPPOD_WAIT_CHECK_RESPONSE_KIB", default_value_t = 1024)]
    pub wait_check_response_kib: u32,

    /// How many wait checks run at once.
    #[arg(long, env = "SLOPPOD_WAIT_CHECK_CONCURRENCY", default_value_t = 2)]
    pub wait_check_concurrency: u32,

    #[arg(long, env = "SLOPPOD_SESSION_CPU")]
    pub session_cpu: Option<String>,

    /// The most memory a session pod grows to (ADR 39), a Kubernetes quantity; the size it's placed at when it isn't
    /// resized.
    #[arg(long, env = "SLOPPOD_SESSION_MEMORY", default_value = "4Gi")]
    pub session_memory: Option<String>,

    /// The memory a session pod starts with (ADR 39), clamped to `session_memory`: at or above it, pods are placed at
    /// that fixed size and never resized.
    #[arg(
        long,
        env = "SLOPPOD_SESSION_MEMORY_FLOOR",
        default_value = "1Gi",
        value_parser = some_quantity
    )]
    pub session_memory_floor: u64,

    /// How much each growth of a session pod's memory adds, and each shrink takes off (ADR 39).
    #[arg(
        long,
        env = "SLOPPOD_SESSION_MEMORY_STEP",
        default_value = "1Gi",
        value_parser = some_quantity
    )]
    pub session_memory_step: u64,

    /// The fraction of its limit a session pod's memory use grows it at (ADR 39).
    #[arg(
        long,
        env = "SLOPPOD_SESSION_MEMORY_GROW_AT",
        default_value = "0.7",
        value_parser = fraction
    )]
    pub session_memory_grow_at: f64,

    /// The memory of an owner's utility session pod (ADR 26), which only runs one-shot `claude -p` judgements.
    #[arg(long, env = "SLOPPOD_UTILITY_MEMORY", default_value = "1Gi")]
    pub utility_memory: Option<String>,

    /// The PriorityClass every session pod runs at. It has to exist already.
    #[arg(long, env = "SLOPPOD_SESSION_PRIORITY_CLASS")]
    pub session_priority_class: Option<String>,

    /// 32 bytes, base64: encrypts stored credentials (ADR 21). Losing it makes them unreadable.
    #[arg(long, env = "SLOPPOD_SECRET_KEY", hide_env_values = true)]
    pub secret_key: String,

    /// Header the authenticating proxy puts the user's name in (ADR 23).
    #[arg(long, env = "SLOPPOD_USER_HEADER", default_value = "x-forwarded-user")]
    pub user_header: String,

    /// Origins besides the runtime's own a browser may write or open `/acp` from, e.g. `https://ui.example.com`.
    #[arg(long, env = "SLOPPOD_ALLOWED_ORIGINS", value_delimiter = ',')]
    pub allowed_origins: Vec<String>,

    /// Namespaces whose LiteLLM operator proxies and models sessions are offered (#461), separated by commas: unset,
    /// the runtime's own (`namespace`); empty, none, which leaves the operator alone. Each session on one of their
    /// models gets a `LiteLLMVirtualKey` of its own, in `namespace`.
    #[arg(long, env = "SLOPPOD_LITELLM_NAMESPACES")]
    pub litellm_namespaces: Option<String>,

    /// Namespaces whose ToolHive operator MCP servers owners are offered to add as definitions (#405), separated by
    /// commas: unset or empty, none, which leaves the operator alone.
    #[arg(long, env = "SLOPPOD_TOOLHIVE_NAMESPACES", value_delimiter = ',')]
    pub toolhive_namespaces: Vec<String>,

    /// The `kube` capability's levels (ADR 2, 2026-12-10), each `name=ClusterRole`, separated by commas, in the order
    /// offered. Unset or empty, sessions aren't offered Kubernetes access.
    #[arg(long, env = "SLOPPOD_KUBE_LEVELS", value_delimiter = ',')]
    pub kube_levels: Vec<String>,

    /// The namespaces a `kube` grant may name, separated by commas.
    #[arg(long, env = "SLOPPOD_KUBE_NAMESPACES", value_delimiter = ',')]
    pub kube_namespaces: Vec<String>,

    /// Also the namespaces whose labels match this selector.
    #[arg(long, env = "SLOPPOD_KUBE_NAMESPACE_SELECTOR")]
    pub kube_namespace_selector: Option<String>,

    /// Whether a `kube` grant may be at `cluster` scope.
    #[arg(long, env = "SLOPPOD_KUBE_CLUSTER")]
    pub kube_cluster: bool,

    /// The longest a `kube` grant that writes may run for, in hours, before its owner extends it.
    #[arg(long, env = "SLOPPOD_KUBE_MAX_WRITE_HOURS", default_value_t = 8)]
    pub kube_max_write_hours: u32,

    /// The longest a stream to the API server may stay open, in seconds: an `exec`, `attach`, port-forward, proxy,
    /// watch or followed log. One under a grant that's since been revoked ends by then, and one reopened is checked again.
    /// At least 1: Envoy reads 0 as no limit.
    #[arg(long, env = "SLOPPOD_KUBE_MAX_STREAM_SECONDS", default_value_t = 600, value_parser = clap::value_parser!(u32).range(1..))]
    pub kube_max_stream_seconds: u32,

    /// Where the kube listeners send the API server's traffic, as `ip:port`, instead of where each connection was
    /// headed, such as Talos's KubePrism, `127.0.0.1:7445`, on every node's host network, where Envoy runs.
    #[arg(long, env = "SLOPPOD_KUBE_UPSTREAM")]
    pub kube_upstream: Option<std::net::SocketAddr>,

    /// The ClusterRole the `namespace` capability binds in a session's own namespace (ADR 13, 2026-12-22). Unset, sessions
    /// aren't offered namespaces of their own.
    #[arg(long, env = "SLOPPOD_NAMESPACE_ROLE")]
    pub namespace_role: Option<String>,

    /// The quota a `namespace` grant gets for what it leaves out, as `cpu=2,memory=4Gi,storage=10Gi,pods=10`.
    #[arg(
        long,
        env = "SLOPPOD_NAMESPACE_QUOTA_DEFAULT",
        default_value = "cpu=2,memory=4Gi,storage=10Gi,pods=10"
    )]
    pub namespace_quota_default: String,

    /// The most a `namespace` grant may ask for of each part of its quota.
    #[arg(
        long,
        env = "SLOPPOD_NAMESPACE_QUOTA_MAX",
        default_value = "cpu=8,memory=16Gi,storage=50Gi,pods=50"
    )]
    pub namespace_quota_max: String,

    /// What a container in a session's namespace that sets none requests, as `cpu=100m,memory=128Mi`.
    #[arg(
        long,
        env = "SLOPPOD_NAMESPACE_DEFAULT_REQUEST",
        default_value = "cpu=100m,memory=128Mi,ephemeral-storage=256Mi"
    )]
    pub namespace_default_request: String,

    /// The limits of a container in a session's namespace that sets none.
    #[arg(
        long,
        env = "SLOPPOD_NAMESPACE_DEFAULT_LIMIT",
        default_value = "cpu=500m,memory=512Mi,ephemeral-storage=1Gi"
    )]
    pub namespace_default_limit: String,

    /// Issue labels the work graphs' sweep leaves alone (#611), separated by commas, e.g. `wontfix`: an open issue with
    /// one of them gets no item in the Inbox. Unset or empty, none.
    #[arg(long, env = "SLOPPOD_WORK_SKIP_LABELS", value_delimiter = ',')]
    pub work_skip_labels: Vec<String>,

    /// User for requests without the header, for dev clusters: it can't be set with an OIDC issuer (ADR 23). Unset,
    /// such requests are refused.
    #[arg(long, env = "SLOPPOD_DEFAULT_USER")]
    pub default_user: Option<String>,

    #[command(flatten)]
    pub oidc: Oidc,

    /// Prefix for every memory namespace, e.g. `dev/` to keep a test install's memories apart.
    #[arg(long, env = "SLOPPOD_MEMINI_NAMESPACE_PREFIX", default_value = "")]
    pub memini_namespace_prefix: String,

    /// What this runtime was built from (a release tag or commit): the image sets it, from the build it was made in
    /// ([#448](https://github.com/bo0tzz/sloppod/issues/448)). Agents can read it in their pod.
    #[arg(long, env = "SLOPPOD_BUILD")]
    pub build: Option<String>,

    /// The public GitHub repository the runtime is built from, whose history says which commits a build has (a wait
    /// for a deploy, ADR 5).
    #[arg(long, env = "SLOPPOD_SOURCE_REPO", default_value = "bo0tzz/sloppod")]
    pub source_repo: String,

    /// The version this runtime was released as, e.g. `0.1.2`, or `0.1.2-main.153` for a build of main.
    #[arg(long, env = "SLOPPOD_VERSION")]
    pub version: Option<String>,

    #[arg(long, env = "SLOPPOD_UI_DIR", default_value = "/usr/share/sloppod/ui")]
    pub ui_dir: PathBuf,

    /// The viewers' build (`ui/vite.viewers.config.ts`), which the files host serves to render shown files of their kind
    /// (ADR 34, 2026-12-24).
    #[arg(
        long,
        env = "SLOPPOD_VIEWERS_DIR",
        default_value = "/usr/share/sloppod/viewers"
    )]
    pub viewers_dir: PathBuf,

    #[command(flatten)]
    pub otlp: Otlp,

    #[command(flatten)]
    pub embeddings: Embeddings,

    #[command(flatten)]
    pub blobs_s3: BlobsS3,

    /// A Prometheus-compatible query API the runtime reads its own metrics back from, e.g. VictoriaMetrics'
    /// `http://vm:8428` (#487). Graph autopilot (#543) reads its per-session rate there to pace a run on
    /// an account with usage windows, and can't start one without it.
    #[arg(long, env = "SLOPPOD_METRICS_QUERY")]
    pub metrics_query: Option<String>,

    /// CA bundle inside Cilium's Envoy for verifying real upstreams.
    #[arg(
        long,
        env = "SLOPPOD_ENVOY_TRUSTED_CA",
        default_value = "/etc/ssl/certs/ca-certificates.crt"
    )]
    pub envoy_trusted_ca: String,
}

/// Where sessions' agents export their OpenTelemetry metrics, logs and traces (#487): an OTLP/HTTP URL for each, e.g.
/// VictoriaMetrics' `http://vm:8428/opentelemetry/v1/metrics`. Agents send to the runtime's sessions port, which
/// forwards to these; the runtime sends its own metrics and events there too. Unset or empty, that signal isn't
/// collected.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Otlp {
    #[arg(long = "otlp-metrics", env = "SLOPPOD_OTLP_METRICS")]
    pub metrics: Option<String>,

    #[arg(long = "otlp-logs", env = "SLOPPOD_OTLP_LOGS")]
    pub logs: Option<String>,

    #[arg(long = "otlp-traces", env = "SLOPPOD_OTLP_TRACES")]
    pub traces: Option<String>,
}

/// The S3-compatible bucket the runtime keeps blobs in (ADR 34), such as the copies of files sessions show: Garage,
/// MinIO or SeaweedFS in the cluster, or a cloud provider's bucket. Required, like the database: the runtime checks at
/// startup that it can write there, and doesn't start otherwise.
#[derive(Clone, clap::Args)]
pub struct BlobsS3 {
    /// The S3 API's URL, e.g. `http://garage:3900`. Unset, AWS's own for the region.
    #[arg(long = "blobs-s3-endpoint", env = "SLOPPOD_BLOBS_S3_ENDPOINT")]
    pub endpoint: Option<String>,

    #[arg(long = "blobs-s3-bucket", env = "SLOPPOD_BLOBS_S3_BUCKET")]
    pub bucket: String,

    #[arg(
        long = "blobs-s3-region",
        env = "SLOPPOD_BLOBS_S3_REGION",
        default_value = "us-east-1"
    )]
    pub region: String,

    /// Name the bucket in the path (`{endpoint}/{bucket}/{key}`) rather than the host (`{bucket}.{endpoint}`), as most
    /// servers in a cluster need.
    #[arg(
        long = "blobs-s3-path-style",
        env = "SLOPPOD_BLOBS_S3_PATH_STYLE",
        default_value_t = false,
        action = clap::ArgAction::Set
    )]
    pub path_style: bool,

    #[arg(
        long = "blobs-s3-access-key-id",
        env = "SLOPPOD_BLOBS_S3_ACCESS_KEY_ID",
        hide_env_values = true
    )]
    pub access_key_id: Option<String>,

    #[arg(
        long = "blobs-s3-secret-access-key",
        env = "SLOPPOD_BLOBS_S3_SECRET_ACCESS_KEY",
        hide_env_values = true
    )]
    pub secret_access_key: Option<String>,
}

impl std::fmt::Debug for BlobsS3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobsS3")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("path_style", &self.path_style)
            .field("access_key_id", &self.access_key_id)
            .field(
                "secret_access_key",
                &self.secret_access_key.as_ref().map(|_| "…"),
            )
            .finish()
    }
}

/// The identity provider whose ID tokens, forwarded by the gateway, say who a request is from (ADR 23). Without an
/// issuer, the user header or `default_user` does.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Oidc {
    /// The issuer, e.g. `https://id.example.com/realms/main`: its keys are found from
    /// `{issuer}/.well-known/openid-configuration`, and a token's `iss` must be it.
    #[arg(long = "oidc-issuer", env = "SLOPPOD_OIDC_ISSUER")]
    pub issuer: Option<String>,

    /// What a token's `aud` must contain: the gateway's client id. Needed with an issuer.
    #[arg(long = "oidc-audience", env = "SLOPPOD_OIDC_AUDIENCE")]
    pub audience: Option<String>,

    /// The claim that names the user.
    #[arg(
        long = "oidc-user-claim",
        env = "SLOPPOD_OIDC_USER_CLAIM",
        default_value = "preferred_username"
    )]
    pub user_claim: String,

    /// The key set's URL, to skip discovery.
    #[arg(long = "oidc-jwks-url", env = "SLOPPOD_OIDC_JWKS_URL")]
    pub jwks_url: Option<String>,

    /// The header the token comes in, as `Bearer` or bare.
    #[arg(
        long = "oidc-token-header",
        env = "SLOPPOD_OIDC_TOKEN_HEADER",
        default_value = "authorization"
    )]
    pub token_header: String,

    /// The cookie the token comes in instead, e.g. Envoy Gateway's `IdToken-<suffix>`.
    #[arg(long = "oidc-token-cookie", env = "SLOPPOD_OIDC_TOKEN_COOKIE")]
    pub token_cookie: Option<String>,
}

impl Oidc {
    /// The issuer, when one is set.
    pub fn issuer(&self) -> Option<&str> {
        self.issuer.as_deref().filter(|issuer| !issuer.is_empty())
    }

    /// The token cookie, when one is set.
    pub fn token_cookie(&self) -> Option<&str> {
        self.token_cookie.as_deref().filter(|name| !name.is_empty())
    }
}

/// An OpenAI-compatible embeddings endpoint, with which `sessions_search` also matches related wording: one for the
/// install, since vectors from different models can't be compared. Unset, search matches text alone. It needs pgvector
/// (or VectorChord) in the database too.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Embeddings {
    /// The API's base, e.g. `http://litellm:4000/v1`: requests go to `{url}/embeddings`.
    #[arg(long = "embeddings-url", env = "SLOPPOD_EMBEDDINGS_URL")]
    pub url: Option<String>,

    #[arg(long = "embeddings-model", env = "SLOPPOD_EMBEDDINGS_MODEL")]
    pub model: Option<String>,

    /// How many dimensions the model's vectors have.
    #[arg(long = "embeddings-dimensions", env = "SLOPPOD_EMBEDDINGS_DIMENSIONS")]
    pub dimensions: Option<usize>,

    #[arg(
        long = "embeddings-key",
        env = "SLOPPOD_EMBEDDINGS_KEY",
        hide_env_values = true
    )]
    pub key: Option<String>,
}

impl Embeddings {
    pub fn settings(&self) -> Option<crate::semantic::Settings> {
        crate::semantic::Settings::from_parts(
            self.url.as_deref(),
            self.model.as_deref(),
            self.dimensions,
            self.key.as_deref(),
        )
    }
}

impl Config {
    /// The config with an empty build read as none. An image built without a build arg has `SLOPPOD_BUILD=` set, empty
    /// (the Containerfile sets it from the arg), and that's no name for the runtime to report (#448).
    pub fn without_an_empty_build(mut self) -> Self {
        self.build = build_name(self.build.take());
        self
    }

    /// How session pods reach the runtime.
    pub fn runtime_url(&self) -> String {
        format!(
            "http://{}.{}.svc:{}",
            self.service,
            self.namespace,
            self.sessions_listen.port()
        )
    }

    /// Where session pods reach the replica at `ip` directly (ADR 38), rather than through the Service: every replica
    /// listens for them on the same port.
    pub fn replica_url(&self, ip: std::net::IpAddr) -> String {
        format!(
            "http://{}",
            SocketAddr::new(ip, self.sessions_listen.port())
        )
    }

    /// Where session pods reach this replica directly; `None` when it doesn't know its pod's IP.
    pub fn own_url(&self) -> Option<String> {
        self.pod_ip.map(|ip| self.replica_url(ip))
    }

    pub fn runtime_labels(&self) -> Vec<(String, String)> {
        self.runtime_selector
            .split(',')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect()
    }

    /// The namespaces LiteLLM operator resources are watched in: as given, or the runtime's own when nothing is.
    pub fn litellm_namespaces(&self) -> Vec<String> {
        litellm_namespaces(self.litellm_namespaces.as_deref(), &self.namespace)
    }

    /// The headers that say who a request is from (ADR 23): the user header, and the token's header or, for a token in
    /// a cookie, `cookie`. Requests the runtime sends on for sessions never keep them.
    pub fn identity_headers(&self) -> Vec<String> {
        let mut headers = vec![
            self.user_header.to_ascii_lowercase(),
            self.oidc.token_header.to_ascii_lowercase(),
        ];
        if self.oidc.token_cookie().is_some() {
            headers.push("cookie".to_owned());
        }
        headers
    }

    /// The namespaces ToolHive operator resources are watched in, without blanks.
    /// The `kube` levels, as (name, ClusterRole), in the order given; an entry without `=` names a ClusterRole of its
    /// own name.
    pub fn kube_levels(&self) -> Vec<(String, String)> {
        self.kube_levels
            .iter()
            .map(|level| level.trim())
            .filter(|level| !level.is_empty())
            .map(|level| match level.split_once('=') {
                Some((name, role)) => (name.trim().to_owned(), role.trim().to_owned()),
                None => (level.to_owned(), level.to_owned()),
            })
            .collect()
    }

    /// The namespaces a `kube` grant may name, listed.
    pub fn kube_namespaces(&self) -> Vec<String> {
        self.kube_namespaces
            .iter()
            .map(|ns| ns.trim().to_owned())
            .filter(|ns| !ns.is_empty())
            .collect()
    }

    pub fn toolhive_namespaces(&self) -> Vec<String> {
        self.toolhive_namespaces
            .iter()
            .map(|ns| ns.trim().to_owned())
            .filter(|ns| !ns.is_empty())
            .collect()
    }
}

/// What a runtime was built from, where an empty name is no name.
fn build_name(build: Option<String>) -> Option<String> {
    build.filter(|build| !build.is_empty())
}

/// A fraction of a volume, e.g. `0.85` for 85% full or `0.5` for half again (#479).
/// The public URL as it's kept: `https`, with a host and at most a path, without a trailing slash.
fn public_url(given: &str) -> Result<String, String> {
    let url = url::Url::parse(given).map_err(|e| format!("not a URL: {e}"))?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err("the public URL must be https, with a host".into());
    }
    if url.query().is_some() || url.fragment().is_some() || !url.username().is_empty() {
        return Err("the public URL is a scheme, a host and at most a path".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// A preview domain: a DNS name of at least two labels, without a scheme, port or trailing dot, lowercased.
fn preview_domain(given: &str) -> Result<String, String> {
    let domain = given.trim().to_ascii_lowercase();
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if domain.len() > 200 || domain.split('.').count() < 2 || !domain.split('.').all(label) {
        return Err(format!(
            "the preview domain is a DNS name, e.g. preview.sloppod.example: {given}"
        ));
    }
    Ok(domain)
}

fn fraction(given: &str) -> Result<f64, String> {
    match given.parse::<f64>() {
        Ok(fraction) if fraction > 0.0 => Ok(fraction),
        _ => Err(format!("a fraction above zero, e.g. 0.85: {given}")),
    }
}

/// A Kubernetes quantity above zero, e.g. `1Gi`, as bytes.
fn some_quantity(given: &str) -> Result<u64, String> {
    match quantity(given)? {
        0 => Err(format!("a quantity above zero, e.g. 1Gi: {given}")),
        bytes => Ok(bytes),
    }
}

/// A Kubernetes quantity of storage, e.g. `100Gi`, as bytes (#479).
fn quantity(given: &str) -> Result<u64, String> {
    sloppod_contracts::storage_bytes(given)
        .ok_or_else(|| format!("a storage quantity, e.g. 100Gi: {given}"))
}

/// A length of time a runtime setting waits, or none where it's turned off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period(Option<chrono::Duration>);

impl Period {
    pub fn get(self) -> Option<chrono::Duration> {
        self.0
    }
}

/// A period like `30m`, `4h` or `14d`; `off`, `0` or nothing for none.
fn period(given: &str) -> Result<Period, String> {
    let given = given.trim();
    if matches!(given, "" | "0" | "off") {
        return Ok(Period(None));
    }
    let wrong = || format!("a period like 30m, 4h or 14d, or off: {given}");
    let unit = given.len() - given.chars().last().map_or(0, char::len_utf8);
    let amount = given[..unit]
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(wrong)?;
    let duration = match &given[unit..] {
        "s" => chrono::Duration::seconds(amount),
        "m" => chrono::Duration::minutes(amount),
        "h" => chrono::Duration::hours(amount),
        "d" => chrono::Duration::days(amount),
        _ => return Err(wrong()),
    };
    Ok(Period(Some(duration)))
}

/// A period like [`period`]'s that can't be off.
fn span(given: &str) -> Result<chrono::Duration, String> {
    period(given)?
        .get()
        .ok_or_else(|| format!("a period like 30m, 4h or 14d: {given}"))
}

/// A [`span`] as a `std` duration, for an interval.
fn tick(given: &str) -> Result<std::time::Duration, String> {
    span(given)?.to_std().map_err(|e| format!("{given}: {e}"))
}

fn litellm_namespaces(given: Option<&str>, own: &str) -> Vec<String> {
    match given {
        None => vec![own.to_owned()],
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|ns| !ns.is_empty())
            .map(str::to_owned)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_preview_domain_is_a_bare_dns_name() {
        use super::preview_domain;
        assert_eq!(
            preview_domain("Preview.Sloppod.Example").unwrap(),
            "preview.sloppod.example"
        );
        for bad in [
            "",
            "localhost",
            "https://preview.example",
            "preview.example:443",
            "preview.example.",
            "*.preview.example",
            "-a.example",
        ] {
            assert!(preview_domain(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn litellm_is_watched_in_the_runtime_s_namespace_unless_told_otherwise() {
        use super::litellm_namespaces;
        assert_eq!(litellm_namespaces(None, "sloppod"), ["sloppod"]);
        assert_eq!(
            litellm_namespaces(Some("ai, models"), "sloppod"),
            ["ai", "models"]
        );
        assert!(
            litellm_namespaces(Some(""), "sloppod").is_empty(),
            "empty turns it off"
        );
    }

    #[test]
    fn a_period_is_minutes_hours_or_days_or_off() {
        use super::period;
        assert_eq!(
            period("4h").unwrap().get(),
            Some(chrono::Duration::hours(4))
        );
        assert_eq!(
            period("14d").unwrap().get(),
            Some(chrono::Duration::days(14))
        );
        assert_eq!(
            period("30m").unwrap().get(),
            Some(chrono::Duration::minutes(30))
        );
        for off in ["", "0", "off"] {
            assert_eq!(period(off).unwrap().get(), None, "{off:?} turns it off");
        }
        for wrong in ["4", "h", "-1h", "4w", "1.5h", "4hé"] {
            assert!(period(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn the_public_url_is_https_with_nothing_after_its_path() {
        use super::public_url;
        assert_eq!(
            public_url("https://Sloppod.example.com/").as_deref(),
            Ok("https://sloppod.example.com")
        );
        assert_eq!(
            public_url("https://example.com/sloppod/").as_deref(),
            Ok("https://example.com/sloppod")
        );
        for refused in [
            "http://sloppod.example.com",
            "https://sloppod.example.com/?x=1",
            "https://user@sloppod.example.com",
            "sloppod.example.com",
        ] {
            assert!(public_url(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_kube_stream_lifetime_is_at_least_a_second() {
        use clap::{CommandFactory, error::ErrorKind};
        // Values are checked as they're parsed, before the arguments other settings require.
        let kind = |v: &str| {
            super::Config::command()
                .disable_version_flag(true)
                .try_get_matches_from(["sloppod", "--kube-max-stream-seconds", v])
                .err()
                .map(|e| e.kind())
        };
        assert_eq!(
            kind("0"),
            Some(ErrorKind::ValueValidation),
            "Envoy reads 0 as no limit"
        );
        assert_ne!(kind("1"), Some(ErrorKind::ValueValidation));
    }
    #[test]
    fn an_empty_build_is_no_build() {
        use super::build_name;
        assert_eq!(build_name(None), None);
        assert_eq!(build_name(Some(String::new())), None);
        assert_eq!(build_name(Some("4f1a32e".into())), Some("4f1a32e".into()));
    }

    #[test]
    fn a_bucket_is_required_and_the_rest_has_defaults() {
        use clap::Parser;

        #[derive(Parser)]
        struct Only {
            #[command(flatten)]
            blobs: super::BlobsS3,
        }
        assert!(Only::try_parse_from(["sloppod"]).is_err(), "no bucket");
        let blobs = Only::try_parse_from(["sloppod", "--blobs-s3-bucket", "sloppod"])
            .unwrap()
            .blobs;
        assert_eq!(blobs.bucket, "sloppod");
        assert_eq!(blobs.region, "us-east-1");
        assert!(!blobs.path_style);
        assert_eq!(blobs.endpoint, None);
        let blobs = Only::try_parse_from([
            "sloppod",
            "--blobs-s3-bucket",
            "b",
            "--blobs-s3-path-style",
            "true",
            "--blobs-s3-secret-access-key",
            "hunter2",
        ])
        .unwrap()
        .blobs;
        assert!(blobs.path_style, "the chart sets it as true or false");
        assert!(
            !format!("{blobs:?}").contains("hunter2"),
            "the secret isn't logged"
        );
    }
}
