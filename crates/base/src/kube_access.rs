//! The `kube` capability's rules (ADR 2 and 11, 2026-12-10): the levels the operator lists and what their ClusterRoles
//! allow, whether a level or a grant writes, what a grant crossing one of sloppod's sensitive namespaces would get
//! around, a request to the API server parsed into what RBAC judges, and RBAC's own matching. The parse and the
//! matching are the one copy the authorizer and the grant checks share.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sloppod_contracts::{Grant, capability};

/// One rule, as a ClusterRole's `rules` hold it, or as a grant's `rules` narrow its level (with `namespaces`, which a
/// ClusterRole's rule doesn't have). A grant's rule names what it allows outright: no `*`.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Rule {
    #[serde(default, rename = "apiGroups")]
    pub api_groups: Vec<String>,
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default)]
    pub verbs: Vec<String>,
    #[serde(
        default,
        rename = "resourceNames",
        alias = "names",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub resource_names: Vec<String>,
    #[serde(
        default,
        rename = "nonResourceURLs",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub non_resource_urls: Vec<String>,
    /// Only in a grant's rules: the namespaces of its scope the rule is for; empty, all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<String>,
}

/// The verbs that only read, for approval and expiry (ADR 2): every other verb writes.
const READ_VERBS: [&str; 3] = ["get", "list", "watch"];

/// Subresources that act on a workload whatever the verb: a WebSocket `exec` is a `GET`, but it runs commands.
const ACTING_SUBRESOURCES: [&str; 4] = ["exec", "attach", "portforward", "proxy"];

impl Rule {
    /// Whether this rule writes, as ADR 2 judges it: any verb but `get`, `list` and `watch`, or any verb on a
    /// subresource that acts on a workload, or on every resource of a group that may serve one: the core group, every
    /// group, or one of the `aggregated` groups (a CRD's group serves only `status` and `scale`).
    pub fn writes(&self, aggregated: &BTreeSet<String>) -> bool {
        if !self.non_resource_urls.is_empty() && self.resources.is_empty() {
            return false;
        }
        self.verbs
            .iter()
            .any(|verb| !READ_VERBS.contains(&verb.as_str()))
            || self.resources.iter().any(|resource| {
                (resource == "*" && self.wildcards_acting_group(aggregated))
                    || resource
                        .rsplit_once('/')
                        .is_some_and(|(_, sub)| ACTING_SUBRESOURCES.contains(&sub))
            })
    }

    fn wildcards_acting_group(&self, aggregated: &BTreeSet<String>) -> bool {
        self.api_groups
            .iter()
            .any(|g| g.is_empty() || g == "*" || aggregated.contains(g))
    }

    /// Whether this rule allows `verb` on `group`'s `resource` (`resource/subresource` combined), RBAC's way, named
    /// `name` or no name (`None` matches a rule's names only when it lists none, as RBAC does). A grant's rule with
    /// namespaces also has to be for `namespace`.
    fn allows(
        &self,
        verb: &str,
        group: &str,
        resource: &str,
        name: Option<&str>,
        namespace: Option<&str>,
    ) -> bool {
        let any = |list: &[String], value: &str| list.iter().any(|v| v == "*" || v == value);
        let subresource = resource.split_once('/').map(|(_, sub)| sub);
        any(&self.verbs, verb)
            && any(&self.api_groups, group)
            && self.resources.iter().any(|r| {
                r == "*"
                    || r == resource
                    || subresource.is_some_and(|sub| r.strip_prefix("*/") == Some(sub))
            })
            && (self.resource_names.is_empty()
                || name.is_some_and(|n| self.resource_names.iter().any(|r| r == n)))
            && (self.namespaces.is_empty()
                || namespace.is_some_and(|ns| self.namespaces.iter().any(|n| n == ns)))
    }
}

/// Whether any of `rules` allows `request`, as RBAC would.
pub fn allows(rules: &[Rule], request: &ApiRequest) -> bool {
    let resource = request.combined_resource();
    rules.iter().any(|rule| {
        rule.allows(
            &request.verb,
            &request.group,
            &resource,
            request.name.as_deref(),
            request.namespace.as_deref(),
        )
    })
}

/// Whether any of `rules` allows `verb` on `resource` in `namespace`, whatever the object's name: for warnings, which
/// would rather say too much.
fn covers(rules: &[Rule], verb: &str, group: &str, resource: &str, namespace: &str) -> bool {
    rules.iter().any(|rule| {
        let unnamed = Rule {
            resource_names: Vec::new(),
            ..rule.clone()
        };
        unnamed.allows(verb, group, resource, None, Some(namespace))
    })
}

/// A hash of a level's rules, in an order of their own, which a grant records as approved: when its level's
/// ClusterRole shows other rules, the grant is suspended (ADR 2).
pub fn rules_hash(rules: &[Rule]) -> String {
    let mut sorted: Vec<Rule> = rules
        .iter()
        .map(|rule| {
            let mut rule = rule.clone();
            for list in [
                &mut rule.api_groups,
                &mut rule.resources,
                &mut rule.verbs,
                &mut rule.resource_names,
                &mut rule.non_resource_urls,
                &mut rule.namespaces,
            ] {
                list.sort();
                list.dedup();
            }
            rule
        })
        .collect();
    sorted.sort();
    sorted.dedup();
    let canonical = serde_json::to_vec(&sorted).expect("rules serialize");
    Sha256::digest(&canonical)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The hash a grant records of its level: [`rules_hash`], and the aggregated groups the level's rules allow every
/// resource of by name, where there are any, so one such group appearing or going changes it. A rule on every group
/// isn't counted: it writes whatever is aggregated.
pub fn level_hash(rules: &[Rule], aggregated: &BTreeSet<String>) -> String {
    let reached: BTreeSet<&String> = rules
        .iter()
        .filter(|rule| rule.resources.iter().any(|r| r == "*"))
        .flat_map(|rule| &rule.api_groups)
        .filter(|g| aggregated.contains(*g))
        .collect();
    let hash = rules_hash(rules);
    if reached.is_empty() {
        return hash;
    }
    let canonical = serde_json::to_vec(&(hash, reached)).expect("hash serializes");
    Sha256::digest(&canonical)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What a level's ClusterRole allows, as the runtime last read it.
#[derive(Debug, Clone, PartialEq)]
pub struct LevelRules {
    pub rules: Vec<Rule>,
    pub hash: String,
    /// Whether any of its rules writes, which decides how `cluster` scope is bound: a ClusterRoleBinding only for a
    /// level that doesn't.
    pub writes: bool,
}

/// A level's ClusterRole as the API server gave it (`None`: it isn't there), read into its rules and judged with the
/// cluster's `aggregated` API groups, or why it can't be granted: an aggregated ClusterRole gains rules whenever a
/// chart with CRDs installs, so none is a level.
pub fn read_level(
    cluster_role: &str,
    object: Option<&Value>,
    aggregated: &BTreeSet<String>,
) -> Result<LevelRules, String> {
    let Some(object) = object else {
        return Err(format!("its ClusterRole {cluster_role} isn't there"));
    };
    if !object["aggregationRule"].is_null() {
        return Err(format!(
            "its ClusterRole {cluster_role} is aggregated, so its rules change whenever something installs; a level \
             names one with rules of its own"
        ));
    }
    let rules: Vec<Rule> = match &object["rules"] {
        Value::Null => Vec::new(),
        rules => serde_json::from_value(rules.clone())
            .map_err(|e| format!("its ClusterRole {cluster_role}'s rules can't be read: {e}"))?,
    };
    Ok(LevelRules {
        hash: level_hash(&rules, aggregated),
        writes: rules.iter().any(|rule| rule.writes(aggregated)),
        rules,
    })
}

/// A request to the API server, as RBAC judges it (Kubernetes' `RequestInfo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiRequest {
    pub verb: String,
    pub group: String,
    pub resource: String,
    pub subresource: Option<String>,
    pub namespace: Option<String>,
    pub name: Option<String>,
}

impl ApiRequest {
    /// `resource/subresource`, as RBAC rules name it.
    pub fn combined_resource(&self) -> String {
        match &self.subresource {
            Some(sub) => format!("{}/{sub}", self.resource),
            None => self.resource.clone(),
        }
    }

    /// The request in words, for a refusal that says what it would need.
    pub fn describe(&self) -> String {
        let group = if self.group.is_empty() {
            String::new()
        } else {
            format!(" (API group {})", self.group)
        };
        let name = self
            .name
            .as_ref()
            .map_or(String::new(), |name| format!(" named {name}"));
        let place = match &self.namespace {
            Some(ns) => format!(" in the namespace {ns}"),
            None => " at cluster scope".to_owned(),
        };
        format!(
            "`{}` on `{}`{group}{name}{place}",
            self.verb,
            self.combined_resource()
        )
    }
}

/// What a request to the API server is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Discovery (`/api`, `/apis`, `/version`, `/openapi`), which clients need before anything else and which reveals
    /// nothing a grant protects.
    Discovery,
    Resource(ApiRequest),
    /// Any other path, which no grant reaches.
    Other,
}

/// `value` with its `%XX` escapes decoded, or `None` when one is malformed or doesn't decode to UTF-8.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes.get(i + 1..i + 3)?;
                if !hex.iter().all(u8::is_ascii_hexdigit) {
                    return None;
                }
                let hex = std::str::from_utf8(hex).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// A path segment Kubernetes would take as a name: not empty, not `.` or `..`, no `/` or `%`.
fn plain_segment(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".." && !segment.contains(['%', '/'])
}

/// Parses `method` and `path` (with its query) the way the API server does before it authorizes a request.
pub fn parse(method: &str, path: &str) -> Request {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    // A query parameter's name as sent, so the kube listener's routes, which match names undecoded (its stream cap on
    // `watch` and `follow`), see what the API server decodes.
    if query
        .split('&')
        .any(|p| p.split_once('=').map_or(p, |(k, _)| k).contains(['%', '+']))
    {
        return Request::Other;
    }
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let read = matches!(method, "GET" | "HEAD");
    match parts.as_slice() {
        [] => return Request::Other,
        ["api"] | ["apis"] | ["api", _] | ["apis", _] | ["apis", _, _] | ["version"] if read => {
            return Request::Discovery;
        }
        ["openapi", ..] if read => return Request::Discovery,
        _ => {}
    }
    if parts.iter().any(|p| !plain_segment(p)) {
        return Request::Other;
    }
    let (group, rest) = match parts.as_slice() {
        ["api", _version, rest @ ..] if !rest.is_empty() => ("", rest),
        ["apis", group, _version, rest @ ..] if !rest.is_empty() => (*group, rest),
        _ => return Request::Other,
    };
    let mut rest = rest;
    let mut verb = match rest {
        ["watch" | "proxy", tail @ ..] if !tail.is_empty() => {
            let verb = rest[0];
            rest = tail;
            verb.to_owned()
        }
        ["watch" | "proxy"] => return Request::Other,
        _ => match method {
            "POST" => "create",
            "GET" | "HEAD" => "get",
            "PUT" => "update",
            "PATCH" => "patch",
            "DELETE" => "delete",
            _ => return Request::Other,
        }
        .to_owned(),
    };
    let mut namespace = None;
    if rest[0] == "namespaces" && rest.len() > 1 {
        namespace = Some(rest[1].to_owned());
        if rest.len() > 2 && !matches!(rest[2], "status" | "finalize") {
            rest = &rest[2..];
        }
    }
    let resource = rest[0].to_owned();
    let mut name = rest.get(1).map(|n| (*n).to_owned());
    let subresource = if verb != "proxy" {
        rest.get(2).map(|s| (*s).to_owned())
    } else {
        None
    };
    // One that doesn't decode is refused: the API server would read bytes this can't, such as a `watch` it takes as true.
    let Some(params) = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            Some((percent_decode(k)?, percent_decode(v)?))
        })
        .collect::<Option<Vec<(String, String)>>>()
    else {
        return Request::Other;
    };
    let param = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    if name.is_none() && verb == "get" {
        // As the API server converts it: any value but `0` or `false` (in any case) is true, an empty one too.
        verb = if param("watch").is_some_and(|v| v != "0" && !v.eq_ignore_ascii_case("false")) {
            "watch"
        } else {
            "list"
        }
        .to_owned();
        // A watch or list of one object by name is judged as that object, which RBAC's resourceNames can then allow.
        if let Some(selector) = param("fieldSelector") {
            let selector = selector.trim();
            let named = selector
                .strip_prefix("metadata.name==")
                .or_else(|| selector.strip_prefix("metadata.name="));
            if let Some(n) = named.filter(|n| plain_segment(n) && !n.contains([',', '=', '!'])) {
                name = Some(n.to_owned());
            }
        }
    }
    if name.is_none() && verb == "delete" {
        verb = "deletecollection".to_owned();
    }
    Request::Resource(ApiRequest {
        verb,
        group: group.to_owned(),
        resource,
        subresource,
        namespace,
        name,
    })
}

/// Workloads, and what makes them: creating or changing one runs code as the namespace's accounts.
const WORKLOADS: [(&str, &str); 10] = [
    ("", "pods"),
    ("", "pods/exec"),
    ("", "pods/attach"),
    ("", "pods/ephemeralcontainers"),
    ("", "replicationcontrollers"),
    ("apps", "deployments"),
    ("apps", "replicasets"),
    ("apps", "statefulsets"),
    ("apps", "daemonsets"),
    ("batch", "jobs"),
];
const MORE_WORKLOADS: [(&str, &str); 1] = [("batch", "cronjobs")];

/// What a sensitive namespace is to sloppod.
#[derive(Debug, Clone, Default)]
pub struct Sensitive {
    /// sloppod's own: the runtime's and the sessions'.
    pub sloppod: String,
    /// Where the MCP definition source's servers run (ToolHive's, #405).
    pub mcp: Vec<String>,
    /// The LiteLLM operator's, whose Secrets are model keys.
    pub litellm: Vec<String>,
}

impl Sensitive {
    /// Whether a scope that covers what `covered` says crosses any of them, whatever it would get there.
    pub fn crossed(&self, covered: impl Fn(&str) -> bool) -> bool {
        std::iter::once(&self.sloppod)
            .chain(&self.mcp)
            .chain(&self.litellm)
            .any(|ns| !ns.is_empty() && covered(ns))
    }
}

const LEAVES_BEHIND: &str = "; a workload it makes, or a token it mints, outlives the grant, and revoking it doesn't take that back";

/// What a grant with `rules` (its own where it has them, its level's otherwise) would get around sloppod in the
/// sensitive namespaces its scope covers (`covered`), in plain words, each naming its namespace (ADR 2). Empty when
/// it crosses none of them.
pub fn warnings(
    rules: &[Rule],
    covered: impl Fn(&str) -> bool,
    sensitive: &Sensitive,
    aggregated: &BTreeSet<String>,
) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut say = |ns: &str, what: String| {
        let line = format!("in {ns}: {what}");
        if !found.contains(&line) {
            found.push(line);
        }
    };
    let reads_secrets = |ns: &str| {
        READ_VERBS
            .iter()
            .any(|verb| covers(rules, verb, "", "secrets", ns))
    };
    let runs_code = |ns: &str| {
        WORKLOADS
            .iter()
            .chain(&MORE_WORKLOADS)
            .any(|(group, resource)| {
                ["create", "update", "patch"]
                    .iter()
                    .any(|verb| covers(rules, verb, group, resource, ns))
            })
            || (resource_any_verb(rules, "", "pods/exec", ns))
            || covers(rules, "impersonate", "", "serviceaccounts", ns)
            || covers(rules, "create", "", "serviceaccounts/token", ns)
    };
    let ns = sensitive.sloppod.as_str();
    if !ns.is_empty() && covered(ns) {
        if reads_secrets(ns) {
            say(
                ns,
                "can read sloppod's database password and master key".into(),
            );
        }
        if runs_code(ns) {
            say(
                ns,
                format!(
                    "can act as the runtime and as any session's Kubernetes identity{LEAVES_BEHIND}"
                ),
            );
        }
        if rules.iter().any(|rule| {
            rule.writes(aggregated)
                && (rule.namespaces.is_empty() || rule.namespaces.iter().any(|n| n == ns))
        }) {
            say(
                ns,
                format!("can change other sessions' pods and network policies{LEAVES_BEHIND}"),
            );
        }
    }
    for ns in sensitive.mcp.iter().filter(|ns| covered(ns)) {
        if [
            "services/proxy",
            "pods/proxy",
            "pods/portforward",
            "pods/exec",
        ]
        .iter()
        .any(|resource| resource_any_verb(rules, "", resource, ns))
        {
            say(
                ns,
                "can reach the ToolHive servers without a grant of them".into(),
            );
        }
        if reads_secrets(ns) {
            say(ns, "can read the servers' credentials".into());
        }
        if runs_code(ns) {
            say(
                ns,
                format!(
                    "can run code there that reads its credentials or acts as its accounts{LEAVES_BEHIND}"
                ),
            );
        }
    }
    for ns in sensitive.litellm.iter().filter(|ns| covered(ns)) {
        if reads_secrets(ns) {
            say(ns, "can read the model keys".into());
        }
        if runs_code(ns) {
            say(
                ns,
                format!(
                    "can run code there that reads its credentials or acts as its accounts{LEAVES_BEHIND}"
                ),
            );
        }
    }
    found
}

/// Whether any of `rules` allows any verb on `resource` in `ns`.
fn resource_any_verb(rules: &[Rule], group: &str, resource: &str, ns: &str) -> bool {
    [
        "get", "create", "list", "watch", "update", "patch", "delete",
    ]
    .iter()
    .any(|verb| covers(rules, verb, group, resource, ns))
}

/// The operator's settings for the capability, from chart values (`kube.*`).
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// Each level's name and the ClusterRole it binds, in the order offered.
    pub levels: Vec<(String, String)>,
    /// The namespaces that may be granted, listed.
    pub namespaces: Vec<String>,
    /// Or those whose labels match this selector.
    pub namespace_selector: Option<String>,
    /// Whether `cluster` scope is offered at all.
    pub cluster: bool,
    /// The longest a grant that writes may run before it's extended.
    pub max_write_hours: u32,
    pub sensitive: Sensitive,
    /// The `namespace` capability's settings, where it's offered (ADR 13, 2026-12-22): its level binds like these.
    pub own: Option<crate::namespaces::Settings>,
}

impl Settings {
    /// Whether the capability is offered: a level, and somewhere to grant it.
    pub fn enabled(&self) -> bool {
        !self.levels.is_empty()
            && (!self.namespaces.is_empty() || self.namespace_selector.is_some() || self.cluster)
    }

    /// Whether the runtime keeps anything of Kubernetes access for sessions: `kube`, or their own namespaces.
    pub fn active(&self) -> bool {
        self.enabled() || self.own.is_some()
    }

    /// The ClusterRole a level binds: one of `levels`, or the `namespace` capability's.
    pub fn cluster_role(&self, level: &str) -> Option<&str> {
        self.listed_role(level).or_else(|| {
            self.own
                .as_ref()
                .filter(|_| level == crate::namespaces::LEVEL)
                .map(|own| own.cluster_role.as_str())
        })
    }

    /// The ClusterRole of one of `levels`, which a `kube` grant may name.
    pub fn listed_role(&self, level: &str) -> Option<&str> {
        self.levels
            .iter()
            .find(|(name, _)| name == level)
            .map(|(_, role)| role.as_str())
    }
}

/// The capability's state in the runtime: its settings, and each level's ClusterRole as last read, which a watch keeps
/// up to date.
/// A cached token's session, and which of its ServiceAccounts it's for.
type TokenKey = (String, Option<chrono::DateTime<chrono::Utc>>);

pub struct KubeAccess {
    pub settings: Settings,
    levels: RwLock<BTreeMap<String, Result<LevelRules, String>>>,
    client: Option<kube::Client>,
    /// Each session's token for its ServiceAccount, and when to mint another: two minutes before it runs out.
    /// By session and which ServiceAccount of its, the time its oldest binding was recorded: a token of one deleted since is
    /// no good, whichever replica deleted it.
    tokens: std::sync::Mutex<BTreeMap<TokenKey, (String, std::time::Instant)>>,
    /// Counts the changes to levels' rules, for the bindings to follow.
    changes: tokio::sync::watch::Sender<u64>,
    /// When each level's rules, by hash, were last seen to give way to others (or to the ClusterRole going): a grant
    /// checked under them before then is changed, even once they're back, until the runtime restarts.
    retired: std::sync::Mutex<BTreeMap<(String, String), chrono::DateTime<chrono::Utc>>>,
    /// The levels whose ClusterRoles the watch has read since the runtime started, there or not: one seen missing
    /// or unusable is changed for its grants, where one not yet read isn't.
    observed: RwLock<BTreeSet<String>>,
    /// The namespaces the selector matches, as the watch last saw them; `None` until it has read them.
    selected: RwLock<Option<BTreeSet<String>>>,
    /// When each namespace was last seen to stop matching the selector: a grant checked before then is changed for it,
    /// even once it matches again.
    unmatched: std::sync::Mutex<BTreeMap<String, chrono::DateTime<chrono::Utc>>>,
    /// The API groups the cluster's aggregated APIs serve, as the watch last saw them; `None` until it has read them,
    /// and levels aren't judged until then, since a level's hash covers those its rules reach.
    aggregated: RwLock<Option<BTreeSet<String>>>,
    /// Each level's ClusterRole as the watch last saw it, to judge again when the aggregated groups change.
    roles: RwLock<BTreeMap<String, Option<Value>>>,
    /// Held from recording a ClusterRole or the aggregated groups through judging with them, so the two watches
    /// can't publish a verdict from an older snapshot over a newer one.
    judging: std::sync::Mutex<()>,
}

/// A `kube` grant checked: its params as they're stored, and whether it writes.
#[derive(Debug, Clone)]
pub struct Checked {
    pub grant: Grant,
    pub writes: bool,
    /// Its scope crosses a sensitive namespace, even where what it would get there needs no warning.
    pub sensitive: bool,
    pub warnings: Vec<String>,
}

impl Checked {
    /// Whether a person has to approve this grant on its own (ADR 2): it writes outside a namespace the runtime made
    /// for the session (none yet), crosses a sensitive namespace, or has warnings. No standing approval covers it; one
    /// that writes must also run out.
    pub fn one_at_a_time(&self) -> bool {
        self.writes || self.sensitive || !self.warnings.is_empty()
    }
}

/// When a stored grant was checked, if it says.
fn checked_at(params: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    params["checked_at"]
        .as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
}
/// Whether a stored `kube` grant has to be approved one at a time, by what it recorded when it was checked.
pub fn one_at_a_time(params: &Value) -> bool {
    params["writes"] != false
        || params["sensitive"] == true
        || params["warnings"].as_array().is_some_and(|w| !w.is_empty())
}

impl KubeAccess {
    pub fn new(settings: Settings, client: Option<kube::Client>) -> Arc<Self> {
        let levels = settings
            .levels
            .iter()
            .map(|(name, _)| name.clone())
            .chain(
                settings
                    .own
                    .as_ref()
                    .map(|_| crate::namespaces::LEVEL.to_owned()),
            )
            .map(|name| (name, Err("its ClusterRole hasn't been read yet".to_owned())))
            .collect();
        let client_none = client.is_none();
        Arc::new(Self {
            settings,
            levels: RwLock::new(levels),
            client,
            tokens: Default::default(),
            changes: tokio::sync::watch::Sender::new(0),
            retired: Default::default(),
            observed: Default::default(),
            selected: Default::default(),
            unmatched: Default::default(),
            // Without a client there's no API server to serve any.
            aggregated: RwLock::new(client_none.then(BTreeSet::new)),
            roles: Default::default(),
            judging: Default::default(),
        })
    }

    /// The aggregated API groups as last read; none before then, when no level has been judged either.
    fn aggregated(&self) -> BTreeSet<String> {
        self.aggregated
            .read()
            .expect("aggregated lock")
            .clone()
            .unwrap_or_default()
    }

    /// A level's rules as last read, or why it can't be granted.
    pub fn level(&self, name: &str) -> Option<Result<LevelRules, String>> {
        self.levels.read().expect("levels lock").get(name).cloned()
    }

    /// Records what a level's ClusterRole is now, as the watch saw it.
    pub fn set_level(&self, name: &str, object: Option<&Value>) {
        if self.settings.cluster_role(name).is_none() {
            return;
        }
        let _judging = self.judging.lock().expect("judging lock");
        self.roles
            .write()
            .expect("roles lock")
            .insert(name.to_owned(), object.cloned());
        self.judge(name);
    }

    /// Records the API groups the cluster's aggregated APIs serve now, as the watch saw them, and judges the levels
    /// again with them.
    pub fn set_aggregated(&self, groups: BTreeSet<String>) {
        let _judging = self.judging.lock().expect("judging lock");
        let before = self
            .aggregated
            .write()
            .expect("aggregated lock")
            .replace(groups.clone());
        if before.as_ref() == Some(&groups) {
            return;
        }
        let names: Vec<String> = self
            .roles
            .read()
            .expect("roles lock")
            .keys()
            .cloned()
            .collect();
        for name in names {
            self.judge(&name);
        }
    }

    /// Judges a level's ClusterRole as last seen, once both it and the aggregated groups have been read.
    fn judge(&self, name: &str) {
        let Some(role) = self.settings.cluster_role(name) else {
            return;
        };
        let Some(aggregated) = self.aggregated.read().expect("aggregated lock").clone() else {
            return;
        };
        let Some(object) = self.roles.read().expect("roles lock").get(name).cloned() else {
            return;
        };
        let read = read_level(role, object.as_ref(), &aggregated);
        if let Err(why) = &read {
            tracing::warn!(level = name, "the kube level can't be granted: {why}");
        }
        let before = self
            .levels
            .write()
            .expect("levels lock")
            .insert(name.to_owned(), read.clone());
        // After the level, so it never counts as seen missing on the placeholder it had before it was read.
        let first = self
            .observed
            .write()
            .expect("observed lock")
            .insert(name.to_owned());
        let hash = |level: &Option<Result<LevelRules, String>>| match level {
            Some(Ok(rules)) => Some(rules.hash.clone()),
            _ => None,
        };
        // A first read counts as a change even when it finds the level missing: the grants of it are changed now.
        if first || hash(&before) != hash(&Some(read)) {
            if let Some(old) = hash(&before) {
                self.retired
                    .lock()
                    .expect("retired lock")
                    .insert((name.to_owned(), old), chrono::Utc::now());
            }
            self.changes.send_modify(|n| *n += 1);
        }
    }

    /// The namespaces that may be granted now: those listed, and those the selector matches. Where sessions have
    /// namespaces of their own, none of those is ever one (ADR 13, 2026-12-22): the chart's admission refuses them.
    pub async fn grantable_namespaces(&self) -> anyhow::Result<Vec<String>> {
        let mut namespaces: BTreeSet<String> = self.settings.namespaces.iter().cloned().collect();
        if let (Some(selector), Some(client)) = (&self.settings.namespace_selector, &self.client) {
            let api: kube::Api<k8s_openapi::api::core::v1::Namespace> =
                kube::Api::all(client.clone());
            let listed = api
                .list(&kube::api::ListParams::default().labels(selector))
                .await?;
            namespaces.extend(listed.items.into_iter().filter_map(|ns| ns.metadata.name));
        }
        if self.settings.own.is_some() {
            namespaces.retain(|ns| !ns.starts_with(crate::namespaces::PREFIX));
        }
        Ok(namespaces.into_iter().collect())
    }

    /// The rules `params` were approved under, if they're the level's rules as last read and the deployment still
    /// offers what they reach: the level as the same ClusterRole, `cluster` scope, and the namespaces where they're
    /// listed outright (a selector's are read when a grant is checked, not here). One snapshot, so what's checked
    /// against a request is what was checked against the approval.
    pub fn approved_rules(&self, params: &Value) -> Option<LevelRules> {
        let level = params["level"].as_str().unwrap_or_default();
        // A `namespace` grant isn't tied to the rules it was approved under (ADR 13, 2026-12-22): its level's rules as
        // they are now.
        if own(params) {
            return match self.scope_held(params) {
                Some(true) => self.level(level).and_then(Result::ok),
                _ => None,
            };
        }
        if self.scope_held(params) != Some(true) || self.retired(params) {
            return None;
        }
        match self.level(level) {
            Some(Ok(rules)) if Some(rules.hash.as_str()) == params["rules_hash"].as_str() => {
                Some(rules)
            }
            _ => None,
        }
    }

    /// Whether `params` are still as approved ([`Self::approved_rules`]).
    pub fn as_approved(&self, params: &Value) -> bool {
        self.approved_rules(params).is_some()
    }

    /// Whether `params` are known to be no longer as approved: their level's rules were read and differ, the rules
    /// they were checked under were seen to give way since (to other rules, or to the ClusterRole going), even if
    /// they're back, or the deployment withdrew their level or scope. Not while the level's rules haven't been read
    /// since the runtime started, which only keeps the grant from counting until they are. Such a grant is revoked,
    /// so restoring the old rules or scope doesn't bring it back without another approval (ADR 2).
    pub fn changed(&self, params: &Value) -> bool {
        if own(params) {
            return self.scope_held(params) == Some(false);
        }
        let level = params["level"].as_str().unwrap_or_default();
        let hash = params["rules_hash"].as_str().unwrap_or_default();
        let seen_missing = self.observed.read().expect("observed lock").contains(level)
            && matches!(self.level(level), Some(Err(_)));
        self.scope_held(params) == Some(false)
            || self.retired(params)
            || seen_missing
            || matches!(self.level(level), Some(Ok(rules)) if rules.hash != hash)
    }

    /// Whether the rules `params` were checked under were seen to give way after they were checked.
    fn retired(&self, params: &Value) -> bool {
        let level = params["level"].as_str().unwrap_or_default();
        let hash = params["rules_hash"].as_str().unwrap_or_default();
        let checked_at = checked_at(params);
        self.retired
            .lock()
            .expect("retired lock")
            .get(&(level.to_owned(), hash.to_owned()))
            .is_some_and(|at| checked_at.is_none_or(|checked| checked < *at))
    }

    /// Whether `ns` was seen to stop matching the selector after `params` were checked.
    fn unmatched_since_checked(&self, ns: &str, params: &Value) -> bool {
        let checked_at = checked_at(params);
        self.unmatched
            .lock()
            .expect("unmatched lock")
            .get(ns)
            .is_some_and(|at| checked_at.is_none_or(|checked| checked < *at))
    }

    /// Whether `params`' level is one the deployment lists that the watch hasn't read since the runtime started:
    /// until it has, whether the grants of it still stand isn't known, so the bindings they hold are left as they are
    /// (and the authorizer, which goes by [`Self::approved_rules`], refuses their requests meanwhile).
    pub fn pending(&self, params: &Value) -> bool {
        if own(params) {
            return false;
        }
        let level = params["level"].as_str().unwrap_or_default();
        (self.settings.cluster_role(level).is_some()
            && !self.observed.read().expect("observed lock").contains(level))
            || self.scope_held(params).is_none()
    }

    /// Whether the deployment still offers what `params` reach: the level as the same ClusterRole, `cluster` scope, and
    /// each namespace, listed or matched by the selector now. Not known (`None`) while a namespace that isn't listed
    /// waits on the selector's first read.
    fn scope_held(&self, params: &Value) -> Option<bool> {
        let level = params["level"].as_str().unwrap_or_default();
        let role_held = self.settings.cluster_role(level) == params["cluster_role"].as_str();
        if own(params) {
            let in_own = bound_in(params).is_some_and(|namespaces| {
                namespaces.len() == 1 && namespaces[0].starts_with(crate::namespaces::PREFIX)
            });
            return Some(role_held && in_own && params["cluster"] != true);
        }
        let cluster_held = params["cluster"] != true || self.settings.cluster;
        if !(role_held && cluster_held) {
            return Some(false);
        }
        // Sessions' own namespaces are never a `kube` grant's once they're offered (ADR 13, 2026-12-22), even one granted before.
        let reserved = self.settings.own.is_some()
            && params["namespaces"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|ns| {
                    ns.as_str()
                        .is_some_and(|ns| ns.starts_with(crate::namespaces::PREFIX))
                });
        if reserved {
            return Some(false);
        }
        let selected = self.selected.read().expect("selected lock");
        let mut held = Some(true);
        for ns in params["namespaces"].as_array().into_iter().flatten() {
            let ns = ns.as_str().unwrap_or_default();
            if self.settings.namespaces.iter().any(|n| n == ns) {
                continue;
            }
            match (&self.settings.namespace_selector, selected.as_ref()) {
                (Some(_), Some(matched))
                    if matched.contains(ns) && !self.unmatched_since_checked(ns, params) => {}
                (Some(_), None) => held = None,
                _ => return Some(false),
            }
        }
        held
    }

    /// Records the namespaces the selector matches now, as the watch saw them.
    pub fn set_selected(&self, matched: BTreeSet<String>) {
        let before = self
            .selected
            .write()
            .expect("selected lock")
            .replace(matched.clone());
        let now = chrono::Utc::now();
        let mut unmatched = self.unmatched.lock().expect("unmatched lock");
        for gone in before.iter().flatten().filter(|ns| !matched.contains(*ns)) {
            unmatched.insert(gone.clone(), now);
        }
        drop(unmatched);
        if before.as_ref() != Some(&matched) {
            self.changes.send_modify(|n| *n += 1);
        }
    }

    /// The `kube` grant `params` ask for, checked and as it's stored (ADR 2): `{level, namespaces: [...]}` or `{level,
    /// cluster: true}`, with `rules` optionally. The level has to be one the operator lists whose rules the runtime
    /// could read; the namespaces grantable; `cluster` offered. A level that writes asked for at `cluster` scope is
    /// bound in every namespace grantable now, which the stored grant lists. A grant's rules name verbs, resources
    /// and API groups outright, each allowed by the level, and namespaces of its scope.
    pub async fn check(&self, params: &Value) -> Result<Checked, String> {
        if !self.settings.enabled() {
            return Err("Kubernetes access isn't offered on this deployment".into());
        }
        let level = params["level"].as_str().unwrap_or_default();
        let Some(role) = self.settings.listed_role(level) else {
            let names: Vec<&str> = self
                .settings
                .levels
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();
            return Err(format!("`level` is one of {}", names.join(", ")));
        };
        let rules = match self.level(level) {
            Some(Ok(rules)) => rules,
            Some(Err(why)) => return Err(format!("the level {level} can't be granted now: {why}")),
            None => return Err(format!("the level {level} isn't one of this deployment's")),
        };
        let grantable = self
            .grantable_namespaces()
            .await
            .map_err(|e| format!("couldn't list the namespaces that may be granted: {e}"))?;
        let cluster = match &params["cluster"] {
            Value::Null => false,
            Value::Bool(cluster) => *cluster,
            _ => return Err("`cluster` is true or false".into()),
        };
        let namespaces: Vec<String> = if cluster {
            if !self.settings.cluster {
                return Err(
                    "`cluster` scope isn't offered on this deployment; name the namespaces".into(),
                );
            }
            if !params["namespaces"].is_null() {
                return Err("give `namespaces` or `cluster: true`, not both".into());
            }
            Vec::new()
        } else {
            let Some(listed) = params["namespaces"].as_array().filter(|l| !l.is_empty()) else {
                return Err(format!(
                    "name the `namespaces`, from {}{}",
                    if grantable.is_empty() {
                        "none listed".to_owned()
                    } else {
                        grantable.join(", ")
                    },
                    if self.settings.cluster {
                        ", or ask for `cluster: true`"
                    } else {
                        ""
                    }
                ));
            };
            let mut namespaces = Vec::new();
            for ns in listed {
                let Some(ns) = ns.as_str() else {
                    return Err("`namespaces` is a list of names".into());
                };
                if !grantable.iter().any(|g| g == ns) {
                    return Err(format!(
                        "the namespace {ns} can't be granted; these can: {}",
                        grantable.join(", ")
                    ));
                }
                if !namespaces.iter().any(|n| n == ns) {
                    namespaces.push(ns.to_owned());
                }
            }
            namespaces
        };
        let narrowed: Option<Vec<Rule>> = match &params["rules"] {
            Value::Null => None,
            Value::Array(list) if !list.is_empty() => {
                let mut checked = Vec::new();
                for raw in list {
                    let mut rule: Rule = serde_json::from_value(raw.clone()).map_err(|e| {
                        format!("each of `rules` is {{verbs, resources, apiGroups, names?, namespaces?}}: {e}")
                    })?;
                    if rule.api_groups.is_empty() {
                        rule.api_groups.push(String::new());
                    }
                    if rule.verbs.is_empty()
                        || rule.resources.is_empty()
                        || !rule.non_resource_urls.is_empty()
                    {
                        return Err("each of `rules` names its `verbs` and `resources`".into());
                    }
                    if [&rule.verbs, &rule.resources, &rule.api_groups]
                        .iter()
                        .any(|list| list.iter().any(|v| v.contains('*')))
                    {
                        return Err("a rule names its verbs, resources and API groups outright, without `*`".into());
                    }
                    for ns in &rule.namespaces {
                        let in_scope = if cluster {
                            grantable.contains(ns) || !rules.writes
                        } else {
                            namespaces.contains(ns)
                        };
                        if !in_scope {
                            return Err(format!(
                                "a rule's namespace {ns} isn't in the grant's scope"
                            ));
                        }
                    }
                    for verb in &rule.verbs {
                        for group in &rule.api_groups {
                            for resource in &rule.resources {
                                if !rules.rules.iter().any(|r| {
                                    Rule {
                                        resource_names: Vec::new(),
                                        ..r.clone()
                                    }
                                    .allows(verb, group, resource, None, None)
                                }) {
                                    let group = if group.is_empty() {
                                        "the core group"
                                    } else {
                                        group
                                    };
                                    return Err(format!(
                                        "the level {level} doesn't allow `{verb}` on `{resource}` ({group}); ask for a \
                                         level that does"
                                    ));
                                }
                            }
                        }
                    }
                    checked.push(rule);
                }
                Some(checked)
            }
            _ => return Err("`rules` is a list of rules, or left out".into()),
        };
        // A level that writes is never bound cluster-wide: that would include sloppod's own namespace with no chance
        // to warn. It's bound in each namespace grantable now instead.
        let bound: Vec<String> = if cluster && rules.writes {
            grantable.clone()
        } else {
            namespaces.clone()
        };
        if cluster && rules.writes && bound.is_empty() {
            return Err(format!(
                "the level {level} writes, so at `cluster` scope it's bound in each grantable namespace, and there are \
                 none: the deployment lists them in `kube.namespaces` or `kube.namespaceSelector`"
            ));
        }
        let aggregated = self.aggregated();
        let judged = narrowed.as_deref().unwrap_or(&rules.rules);
        let writes = judged.iter().any(|rule| rule.writes(&aggregated));
        let covered = |ns: &str| (cluster && !rules.writes) || bound.iter().any(|b| b == ns);
        let warnings = warnings(judged, covered, &self.settings.sensitive, &aggregated);
        let sensitive = self.settings.sensitive.crossed(covered);
        let mut stored = json!({
            "level": level,
            "cluster_role": role,
            "rules_hash": rules.hash,
            "writes": writes,
            "warnings": warnings,
            "sensitive": sensitive,
            "checked_at": chrono::Utc::now().to_rfc3339(),
        });
        if cluster {
            stored["cluster"] = json!(true);
            if rules.writes {
                stored["namespaces"] = json!(bound);
            }
        } else {
            stored["namespaces"] = json!(namespaces);
        }
        if let Some(narrowed) = &narrowed {
            stored["rules"] = json!(narrowed);
        }
        Ok(Checked {
            grant: Grant::new(capability::KUBE, stored),
            writes,
            sensitive,
            warnings,
        })
    }

    /// What the deployment offers of `kube` for its owner to grant from the grants list: each level, whether it writes
    /// as last read or why it can't be granted now, the namespaces that may be granted, whether `cluster` is offered
    /// and the most hours a grant that writes runs at a time. `None` where Kubernetes access isn't offered.
    pub async fn offer(&self) -> anyhow::Result<Option<Value>> {
        if !self.settings.enabled() {
            return Ok(None);
        }
        let levels: Vec<Value> = self
            .settings
            .levels
            .iter()
            .map(|(name, role)| match self.level(name) {
                Some(Ok(rules)) => {
                    json!({"name": name, "cluster_role": role, "writes": rules.writes})
                }
                Some(Err(why)) => json!({"name": name, "cluster_role": role, "unavailable": why}),
                None => {
                    json!({"name": name, "cluster_role": role, "unavailable": "it hasn't been read"})
                }
            })
            .collect();
        Ok(Some(json!({
            "levels": levels,
            "namespaces": self.grantable_namespaces().await?,
            "cluster": self.settings.cluster,
            "max_write_hours": self.settings.max_write_hours,
        })))
    }

    /// The `kube` grant `params` ask for, checked as [`Self::check`] does but not made: what it reaches in words
    /// (without its warnings, which come apart), whether it writes, and so has to run out within `max_write_hours`,
    /// whether it crosses a sensitive namespace, and its warnings; and `checked`, the hash of what it was checked as
    /// ([`params_hash`]), which granting it compares so the owner grants only what they saw.
    pub async fn preview(&self, params: &Value) -> Result<Value, String> {
        let checked = self.check(params).await?;
        let mut unwarned = checked.grant.params.clone();
        unwarned["warnings"] = json!([]);
        Ok(json!({
            "description": describe(&unwarned),
            "writes": checked.writes,
            "sensitive": checked.sensitive,
            "warnings": checked.warnings,
            "checked": params_hash(&checked.grant.params),
        }))
    }
}

/// Watches each level's ClusterRole by name (the runtime may `get` and `watch` only those), keeping `access`'s copy of
/// its rules up to date: one that changes under live grants suspends them, which the authorizer and the reconcile
/// read from it.
pub fn watch_levels(access: &Arc<KubeAccess>, client: &kube::Client) {
    use futures::StreamExt;
    use k8s_openapi::api::rbac::v1::ClusterRole;
    use kube::runtime::{WatchStreamExt, watcher};

    let own = access.settings.own.as_ref().map(|own| {
        (
            crate::namespaces::LEVEL.to_owned(),
            own.cluster_role.clone(),
        )
    });
    for (level, role) in access.settings.levels.clone().into_iter().chain(own) {
        let api: kube::Api<ClusterRole> = kube::Api::all(client.clone());
        let config = watcher::Config::default().fields(&format!("metadata.name={role}"));
        let access = access.clone();
        tokio::spawn(async move {
            let stream = watcher(api, config).default_backoff();
            futures::pin_mut!(stream);
            // Whether the list that's under way found the ClusterRole: one that doesn't is gone.
            let mut seen = false;
            while let Some(event) = stream.next().await {
                match event {
                    Ok(watcher::Event::Init) => seen = false,
                    Ok(watcher::Event::InitApply(object) | watcher::Event::Apply(object)) => {
                        seen = true;
                        let value = serde_json::to_value(&object).ok();
                        access.set_level(&level, value.as_ref());
                    }
                    Ok(watcher::Event::InitDone) if !seen => access.set_level(&level, None),
                    Ok(watcher::Event::InitDone) => {}
                    Ok(watcher::Event::Delete(_)) => access.set_level(&level, None),
                    Err(e) => {
                        tracing::warn!(level, role, error = %e, "watching a kube level's ClusterRole")
                    }
                }
            }
        });
    }
}

/// Watches the cluster's APIServices, keeping `access`'s copy of the groups served by an aggregated API (one with a
/// `service`): those may serve subresources that act on workloads, as kubevirt's `portforward` does, so a level's
/// rule on every resource of one writes. A CRD's group has an APIService too, without a `service`.
pub fn watch_aggregated(access: &Arc<KubeAccess>, client: &kube::Client) {
    use futures::StreamExt;
    use k8s_openapi::kube_aggregator::pkg::apis::apiregistration::v1::APIService;
    use kube::runtime::{WatchStreamExt, watcher};

    if access.settings.levels.is_empty() && access.settings.own.is_none() {
        return;
    }
    let api: kube::Api<APIService> = kube::Api::all(client.clone());
    let access = access.clone();
    tokio::spawn(async move {
        let stream = watcher(api, watcher::Config::default()).default_backoff();
        futures::pin_mut!(stream);
        // By APIService name, since several versions of one group are each an APIService.
        let mut served: BTreeMap<String, String> = BTreeMap::new();
        let mut listing: BTreeMap<String, String> = BTreeMap::new();
        let aggregated = |object: &APIService| {
            let spec = object.spec.as_ref()?;
            spec.service.as_ref()?;
            Some((
                object.metadata.name.clone().unwrap_or_default(),
                spec.group.clone().unwrap_or_default(),
            ))
        };
        let groups = |served: &BTreeMap<String, String>| served.values().cloned().collect();
        while let Some(event) = stream.next().await {
            match event {
                Ok(watcher::Event::Init) => listing.clear(),
                Ok(watcher::Event::InitApply(object)) => listing.extend(aggregated(&object)),
                Ok(watcher::Event::InitDone) => {
                    served = std::mem::take(&mut listing);
                    access.set_aggregated(groups(&served));
                }
                Ok(watcher::Event::Apply(object)) => {
                    let name = object.metadata.name.clone().unwrap_or_default();
                    served.remove(&name);
                    served.extend(aggregated(&object));
                    access.set_aggregated(groups(&served));
                }
                Ok(watcher::Event::Delete(object)) => {
                    served.remove(&object.metadata.name.clone().unwrap_or_default());
                    access.set_aggregated(groups(&served));
                }
                Err(e) => tracing::warn!(error = %e, "watching the cluster's APIServices"),
            }
        }
    });
}

/// Watches the namespaces `kube.namespaceSelector` matches, so a grant in one that stops matching stops counting and
/// is revoked, as one in a namespace no longer listed is.
pub fn watch_namespaces(access: &Arc<KubeAccess>, client: &kube::Client) {
    use futures::StreamExt;
    use k8s_openapi::api::core::v1::Namespace;
    use kube::runtime::{WatchStreamExt, watcher};

    let Some(selector) = access.settings.namespace_selector.clone() else {
        return;
    };
    let api: kube::Api<Namespace> = kube::Api::all(client.clone());
    let config = watcher::Config::default().labels(&selector);
    let access = access.clone();
    tokio::spawn(async move {
        let stream = watcher(api, config).default_backoff();
        futures::pin_mut!(stream);
        let mut matched = BTreeSet::new();
        // The list under way, which replaces what was matched once it's done.
        let mut listing = BTreeSet::new();
        while let Some(event) = stream.next().await {
            let name = |ns: &Namespace| ns.metadata.name.clone().unwrap_or_default();
            match event {
                Ok(watcher::Event::Init) => listing.clear(),
                Ok(watcher::Event::InitApply(ns)) => {
                    listing.insert(name(&ns));
                }
                Ok(watcher::Event::InitDone) => {
                    matched = std::mem::take(&mut listing);
                    access.set_selected(matched.clone());
                }
                // One whose labels stop matching comes as a deletion.
                Ok(watcher::Event::Apply(ns)) => {
                    matched.insert(name(&ns));
                    access.set_selected(matched.clone());
                }
                Ok(watcher::Event::Delete(ns)) => {
                    matched.remove(&name(&ns));
                    access.set_selected(matched.clone());
                }
                Err(e) => {
                    tracing::warn!(selector, error = %e, "watching the kube namespace selector's namespaces")
                }
            }
        }
    });
}

/// When a `kube` grant may run until, given when it was asked to (ADR 2): one that writes runs out, within
/// `max_hours` of `now`, by default at that; any other runs as asked.
pub fn bounded_expiry(
    params: &Value,
    asked: Option<chrono::DateTime<chrono::Utc>>,
    max_hours: u32,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    if params["writes"] == false {
        return Ok(asked);
    }
    let latest = now + chrono::Duration::hours(i64::from(max_hours));
    match asked {
        None => Ok(Some(latest)),
        Some(at) if at <= latest + chrono::Duration::minutes(1) => Ok(Some(at.min(latest))),
        Some(_) => Err(format!(
            "Kubernetes access that writes runs for at most {max_hours} hours at a time; its owner can extend it from \
             the grants list"
        )),
    }
}

/// Whether stored params are a `namespace` grant's (ADR 13, 2026-12-22), bound in the session's own namespace and not
/// tied to the rules approved. Only the runtime writes a grant's params, so a session can't claim it.
pub fn own(params: &Value) -> bool {
    params["own"] == true && params["level"] == crate::namespaces::LEVEL
}

/// Whether a stored grant's binding should be there: a `namespace` grant's while the deployment offers it, whatever
/// its level's rules are now (the authorizer refuses its requests while they can't be read, but the namespace stays);
/// a `kube` grant's while it's as approved.
pub fn holds(access: &KubeAccess, params: &Value) -> bool {
    if own(params) {
        access.scope_held(params) == Some(true)
    } else {
        access.as_approved(params)
    }
}

/// Where a stored `kube` grant's level is bound: a ClusterRoleBinding (`None`), or a RoleBinding in each namespace.
pub fn bound_in(params: &Value) -> Option<Vec<String>> {
    params["namespaces"].as_array().map(|list| {
        list.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

/// Whether a stored `kube` grant, under its level's `level_rules`, covers `request` on its own: its scope covers the
/// namespace, its level allows it, and its rules, where it has them, match (ADR 11). The authorizer allows a request
/// only when one live grant covers all of it.
pub fn grant_covers(params: &Value, level_rules: &[Rule], request: &ApiRequest) -> bool {
    let in_scope = match (bound_in(params), &request.namespace) {
        (None, _) => params["cluster"] == true,
        (Some(namespaces), Some(ns)) => namespaces.iter().any(|n| n == ns),
        (Some(_), None) => false,
    };
    if !in_scope || !allows(level_rules, request) {
        return false;
    }
    match params.get("rules") {
        Some(rules) => serde_json::from_value::<Vec<Rule>>(rules.clone())
            .is_ok_and(|rules| allows(&rules, request)),
        None => true,
    }
}

/// A `kube` grant in words, for its owner and its agent.
pub fn describe(params: &Value) -> String {
    let level = params["level"].as_str().unwrap_or("?");
    let scope = match (params["cluster"] == true, bound_in(params)) {
        (true, None) => "across the cluster".to_owned(),
        (true, Some(namespaces)) => format!(
            "in every namespace that could be granted when it was approved ({}), since a level that writes is never bound cluster-wide",
            namespaces.join(", ")
        ),
        (false, Some(namespaces)) => format!("in {}", namespaces.join(", ")),
        (false, None) => "nowhere".to_owned(),
    };
    let only = match params
        .get("rules")
        .and_then(|r| serde_json::from_value::<Vec<Rule>>(r.clone()).ok())
    {
        Some(rules) => format!(
            ", and only {}",
            rules.iter().map(rule_words).collect::<Vec<_>>().join("; ")
        ),
        None => String::new(),
    };
    let warnings = match params["warnings"].as_array().filter(|w| !w.is_empty()) {
        Some(warnings) => format!(
            " Beware: it {}.",
            warnings
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        ),
        None => String::new(),
    };
    format!(
        "The Kubernetes API with the level {level} ({}) {scope}{only}, through kubectl (`~/.kube/config`) or any client \
         that reads it (mise installs kubectl with `mise install`); no token enters the pod.{warnings}",
        params["cluster_role"].as_str().unwrap_or("?"),
    )
}

/// One of a grant's rules in plain words: "`patch` `deployments` (apps) named web in app".
pub fn rule_words(rule: &Rule) -> String {
    let groups: Vec<&str> = rule
        .api_groups
        .iter()
        .filter(|g| !g.is_empty())
        .map(String::as_str)
        .collect();
    let groups = if groups.is_empty() {
        String::new()
    } else {
        format!(" ({})", groups.join(", "))
    };
    let names = if rule.resource_names.is_empty() {
        String::new()
    } else {
        format!(" named {}", rule.resource_names.join(", "))
    };
    let namespaces = if rule.namespaces.is_empty() {
        String::new()
    } else {
        format!(" in {}", rule.namespaces.join(", "))
    };
    format!(
        "`{}` `{}`{groups}{names}{namespaces}",
        rule.verbs.join("`, `"),
        rule.resources.join("`, `")
    )
}

/// The ServiceAccount a session's `kube` grants act as, in sloppod's own namespace (ADR 11). The pod never runs as it.
pub fn service_account(session: &str) -> String {
    format!("sloppod-session-{session}")
}

/// The name of every binding made for a grant: its RoleBindings in each namespace, or its ClusterRoleBinding.
pub fn binding_name(grant: &uuid::Uuid) -> String {
    format!("sloppod-kube-{grant}")
}

/// A hash of what a grant was approved as, which its bindings are recorded with: narrowed, or approved again under
/// other rules, it's another grant to them.
pub fn params_hash(params: &Value) -> String {
    let approved: BTreeMap<&str, &Value> = [
        "level",
        "cluster_role",
        "rules_hash",
        "namespaces",
        "cluster",
        "rules",
    ]
    .into_iter()
    .filter_map(|key| params.get(key).map(|value| (key, value)))
    .collect();
    let canonical = serde_json::to_vec(&approved).expect("params serialize");
    Sha256::digest(&canonical)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// How long a token for a session's ServiceAccount is asked for, and how long before it runs out another is minted.
const TOKEN_SECONDS: i64 = 600;
const TOKEN_MARGIN: std::time::Duration = std::time::Duration::from_secs(120);

impl KubeAccess {
    /// Told each time a level's rules change, for the bindings and listeners to follow.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// A token for `session`'s ServiceAccount, from TokenRequest with the API server's default audience, valid for 10
    /// minutes and cached until two minutes before it runs out, for the account `identity` names. Only the authorizer
    /// uses it, on the way out.
    pub async fn token(
        &self,
        session: &str,
        identity: Option<chrono::DateTime<chrono::Utc>>,
    ) -> anyhow::Result<String> {
        let now = std::time::Instant::now();
        let key = (session.to_owned(), identity);
        if let Some((token, until)) = self.tokens.lock().expect("tokens lock").get(&key)
            && *until > now
        {
            return Ok(token.clone());
        }
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no Kubernetes client"))?;
        let api: kube::Api<k8s_openapi::api::core::v1::ServiceAccount> =
            kube::Api::namespaced(client.clone(), &self.settings.sensitive.sloppod);
        let request = k8s_openapi::api::authentication::v1::TokenRequest {
            spec: k8s_openapi::api::authentication::v1::TokenRequestSpec {
                expiration_seconds: Some(TOKEN_SECONDS),
                ..Default::default()
            },
            ..Default::default()
        };
        let made = api
            .create_token_request(
                &service_account(session),
                &kube::api::PostParams::default(),
                &request,
            )
            .await?;
        let token = made
            .status
            .map(|status| status.token)
            .ok_or_else(|| anyhow::anyhow!("TokenRequest answered without a token"))?;
        let until = now + std::time::Duration::from_secs(TOKEN_SECONDS as u64) - TOKEN_MARGIN;
        let mut tokens = self.tokens.lock().expect("tokens lock");
        tokens.retain(|(held, _), _| held != session);
        tokens.insert(key, (token.clone(), until));
        Ok(token)
    }

    /// Forgets a session's cached token, once its ServiceAccount is gone.
    pub fn forget_token(&self, session: &str) {
        self.tokens
            .lock()
            .expect("tokens lock")
            .retain(|(held, _), _| held != session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(groups: &[&str], resources: &[&str], verbs: &[&str]) -> Rule {
        Rule {
            api_groups: groups.iter().map(|s| (*s).to_owned()).collect(),
            resources: resources.iter().map(|s| (*s).to_owned()).collect(),
            verbs: verbs.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        }
    }

    fn resource(method: &str, path: &str) -> ApiRequest {
        match parse(method, path) {
            Request::Resource(request) => request,
            other => panic!("{method} {path}: {other:?}"),
        }
    }

    #[test]
    fn parses_requests_as_the_api_server_does() {
        let r = resource("GET", "/api/v1/namespaces/app/pods");
        assert_eq!(
            (
                r.verb.as_str(),
                r.resource.as_str(),
                r.namespace.as_deref(),
                r.name.as_deref()
            ),
            ("list", "pods", Some("app"), None)
        );
        let r = resource(
            "GET",
            "/api/v1/namespaces/app/pods?watch=true&resourceVersion=1",
        );
        assert_eq!(r.verb, "watch");
        // The API server's boolean: only `0` and `false` (any case) aren't a watch.
        for (query, verb) in [
            ("watch=yes", "watch"),
            ("watch=TRUE", "watch"),
            ("watch=", "watch"),
            ("watch", "watch"),
            ("watch=0", "list"),
            ("watch=False", "list"),
            ("watch=0&watch=1", "list"),
        ] {
            let r = resource("GET", &format!("/api/v1/namespaces/app/pods?{query}"));
            assert_eq!(r.verb, verb, "{query}");
        }
        // A parameter's name encoded would get past the kube listener's stream cap, which matches names as sent; a value
        // that doesn't decode could be a `watch` the API server takes as true.
        for query in [
            "w%61tch=true",
            "follow%3D=1",
            "a+b=c",
            "watch=%FF",
            "watch=%zz",
            "watch=%+1",
        ] {
            assert_eq!(
                parse("GET", &format!("/api/v1/namespaces/app/pods?{query}")),
                Request::Other,
                "{query}"
            );
        }
        let r = resource("GET", "/api/v1/watch/namespaces/app/pods");
        assert_eq!(r.verb, "watch");
        let r = resource("GET", "/apis/apps/v1/namespaces/app/deployments/web");
        assert_eq!(
            (r.verb.as_str(), r.group.as_str(), r.name.as_deref()),
            ("get", "apps", Some("web"))
        );
        let r = resource(
            "POST",
            "/api/v1/namespaces/app/pods/web-1/exec?command=sh&stdin=true",
        );
        assert_eq!(
            (r.verb.as_str(), r.combined_resource().as_str()),
            ("create", "pods/exec")
        );
        // WebSocket exec is a GET.
        let r = resource("GET", "/api/v1/namespaces/app/pods/web-1/exec?command=sh");
        assert_eq!(
            (r.verb.as_str(), r.combined_resource().as_str()),
            ("get", "pods/exec")
        );
        let r = resource(
            "GET",
            "/api/v1/namespaces/app/services/web:80/proxy/healthz/deep",
        );
        assert_eq!(
            (r.combined_resource().as_str(), r.name.as_deref()),
            ("services/proxy", Some("web:80"))
        );
        let r = resource("DELETE", "/api/v1/namespaces/app/configmaps");
        assert_eq!(r.verb, "deletecollection");
        let r = resource("GET", "/api/v1/namespaces/app");
        assert_eq!(
            (
                r.resource.as_str(),
                r.namespace.as_deref(),
                r.name.as_deref()
            ),
            ("namespaces", Some("app"), Some("app"))
        );
        let r = resource("PUT", "/api/v1/namespaces/app/finalize");
        assert_eq!(
            (r.resource.as_str(), r.subresource.as_deref()),
            ("namespaces", Some("finalize"))
        );
        let r = resource("GET", "/api/v1/nodes");
        assert_eq!((r.verb.as_str(), r.namespace.as_deref()), ("list", None));
        let r = resource(
            "GET",
            "/api/v1/namespaces/app/configmaps?fieldSelector=metadata.name%3Dsettings&watch=1",
        );
        assert_eq!(
            (r.verb.as_str(), r.name.as_deref()),
            ("watch", Some("settings"))
        );
        for discovery in [
            "/api",
            "/api/v1",
            "/apis",
            "/apis/apps",
            "/apis/apps/v1",
            "/version",
            "/openapi/v3/apis/apps/v1",
        ] {
            assert_eq!(parse("GET", discovery), Request::Discovery, "{discovery}");
        }
        assert_eq!(parse("POST", "/api/v1"), Request::Other);
        for other in [
            "/healthz",
            "/metrics",
            "/",
            "/api/v1/namespaces/a%2Fb/pods",
            "/logs/x",
        ] {
            assert_eq!(parse("GET", other), Request::Other, "{other}");
        }
        assert_eq!(
            parse("CONNECT", "/api/v1/namespaces/app/pods"),
            Request::Other
        );
    }

    #[test]
    fn matches_as_rbac_does() {
        let view = vec![rule(
            &[""],
            &["pods", "pods/log"],
            &["get", "list", "watch"],
        )];
        assert!(allows(
            &view,
            &resource("GET", "/api/v1/namespaces/app/pods/x/log")
        ));
        assert!(!allows(
            &view,
            &resource("GET", "/api/v1/namespaces/app/pods/x/exec")
        ));
        assert!(!allows(
            &view,
            &resource("DELETE", "/api/v1/namespaces/app/pods/x")
        ));
        let star_sub = vec![rule(&[""], &["*/status"], &["get"])];
        assert!(allows(
            &star_sub,
            &resource("GET", "/api/v1/namespaces/app/pods/x/status")
        ));
        assert!(!allows(
            &star_sub,
            &resource("GET", "/api/v1/namespaces/app/pods/x")
        ));
        let named = vec![Rule {
            resource_names: vec!["web".into()],
            ..rule(&["apps"], &["deployments"], &["patch"])
        }];
        assert!(allows(
            &named,
            &resource("PATCH", "/apis/apps/v1/namespaces/app/deployments/web")
        ));
        assert!(!allows(
            &named,
            &resource("PATCH", "/apis/apps/v1/namespaces/app/deployments/api")
        ));
        assert!(!allows(
            &named,
            &resource("PATCH", "/apis/v1/namespaces/app/deployments/web")
        ));
    }

    fn none() -> BTreeSet<String> {
        BTreeSet::new()
    }

    #[test]
    fn every_resource_of_a_group_writes_only_where_the_group_may_serve_exec_or_proxy() {
        let kubevirt: BTreeSet<String> = ["subresources.kubevirt.io".to_owned()].into();
        let flux = rule(
            &["helm.toolkit.fluxcd.io"],
            &["*"],
            &["get", "list", "watch"],
        );
        assert!(!flux.writes(&none()));
        assert!(!flux.writes(&kubevirt));
        assert!(rule(&["*"], &["*"], &["get"]).writes(&none()));
        assert!(rule(&["apps", ""], &["*"], &["get"]).writes(&none()));
        let virt = rule(&["subresources.kubevirt.io"], &["*"], &["get"]);
        assert!(!virt.writes(&none()));
        assert!(virt.writes(&kubevirt));
        assert!(rule(&["helm.toolkit.fluxcd.io"], &["*/proxy"], &["get"]).writes(&none()));
    }

    #[test]
    fn a_level_s_hash_changes_when_a_group_it_wildcards_is_aggregated() {
        let object = json!({"rules": [
            {"apiGroups": ["subresources.kubevirt.io"], "resources": ["*"], "verbs": ["get"]},
            {"apiGroups": ["*"], "resources": ["*"], "verbs": ["get"]},
        ]});
        let before = read_level("r", Some(&object), &none()).unwrap();
        assert_eq!(before.hash, rules_hash(&before.rules));
        let metrics: BTreeSet<String> = ["metrics.k8s.io".to_owned()].into();
        assert_eq!(
            read_level("r", Some(&object), &metrics).unwrap().hash,
            before.hash
        );
        let kubevirt: BTreeSet<String> = ["subresources.kubevirt.io".to_owned()].into();
        assert_ne!(
            read_level("r", Some(&object), &kubevirt).unwrap().hash,
            before.hash
        );
    }

    #[tokio::test]
    async fn levels_wait_for_the_aggregated_groups_and_follow_them() {
        let access = KubeAccess::new(access(true).settings.clone(), None);
        *access.aggregated.write().unwrap() = None;
        let flux = json!({"rules": [{"apiGroups": ["subresources.kubevirt.io", "helm.toolkit.fluxcd.io"], "resources": ["*"], "verbs": ["get", "list", "watch"]}]});
        access.set_level("read", Some(&flux));
        let stored = json!({"level": "read", "cluster_role": "sloppod-kube-read", "cluster": true, "rules_hash": "x"});
        assert!(access.pending(&stored));
        access.set_aggregated(BTreeSet::new());
        let read = access.level("read").unwrap().unwrap();
        assert!(!read.writes);
        let checked = access
            .check(&json!({"level": "read", "cluster": true}))
            .await
            .unwrap();
        assert!(!checked.writes && checked.warnings.is_empty());
        assert!(checked.grant.params["namespaces"].is_null());
        assert!(access.as_approved(&checked.grant.params));
        access.set_aggregated(["subresources.kubevirt.io".to_owned()].into());
        assert!(access.level("read").unwrap().unwrap().writes);
        assert!(access.changed(&checked.grant.params));
    }

    #[test]
    fn exec_and_proxy_write_whatever_the_verb() {
        assert!(!rule(&[""], &["pods", "pods/log"], &["get", "list", "watch"]).writes(&none()));
        assert!(rule(&[""], &["pods/exec"], &["get"]).writes(&none()));
        assert!(rule(&[""], &["services/proxy"], &["get"]).writes(&none()));
        assert!(rule(&[""], &["*"], &["get"]).writes(&none()));
        assert!(rule(&[""], &["configmaps"], &["create"]).writes(&none()));
        assert!(rule(&[""], &["configmaps"], &["*"]).writes(&none()));
        let discovery = Rule {
            non_resource_urls: vec!["/healthz".into()],
            verbs: vec!["get".into()],
            ..Default::default()
        };
        assert!(!discovery.writes(&none()));
    }

    #[test]
    fn a_level_is_never_aggregated_and_its_hash_ignores_order() {
        assert!(read_level("view", None, &none()).is_err());
        let aggregated = json!({"aggregationRule": {"clusterRoleSelectors": []}, "rules": []});
        assert!(
            read_level("view", Some(&aggregated), &none())
                .unwrap_err()
                .contains("aggregated")
        );
        let a = json!({"rules": [{"apiGroups": [""], "resources": ["pods", "configmaps"], "verbs": ["get", "list"]}]});
        let b = json!({"rules": [{"apiGroups": [""], "resources": ["configmaps", "pods"], "verbs": ["list", "get"]}]});
        let (a, b) = (
            read_level("r", Some(&a), &none()).unwrap(),
            read_level("r", Some(&b), &none()).unwrap(),
        );
        assert_eq!(a.hash, b.hash);
        assert!(!a.writes);
        let c = json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get", "list"]}]});
        assert_ne!(read_level("r", Some(&c), &none()).unwrap().hash, a.hash);
    }

    fn sensitive() -> Sensitive {
        Sensitive {
            sloppod: "sloppod".into(),
            mcp: vec!["mcp".into()],
            litellm: vec!["llm".into()],
        }
    }

    #[test]
    fn reading_sloppod_s_namespace_without_secrets_crosses_no_line() {
        let view = vec![rule(
            &[""],
            &["pods", "pods/log", "events"],
            &["get", "list", "watch"],
        )];
        assert!(warnings(&view, |_| true, &sensitive(), &none()).is_empty());
    }

    #[test]
    fn sensitive_namespaces_say_what_they_d_get_around() {
        let secrets = vec![rule(&[""], &["secrets"], &["get"])];
        let said = warnings(&secrets, |_| true, &sensitive(), &none());
        assert_eq!(
            said,
            vec![
                "in sloppod: can read sloppod's database password and master key",
                "in mcp: can read the servers' credentials",
                "in llm: can read the model keys",
            ]
        );
        // Only where the scope reaches.
        assert!(warnings(&secrets, |ns| ns == "app", &sensitive(), &none()).is_empty());
        let edit = vec![
            rule(
                &[""],
                &["pods", "pods/exec"],
                &["create", "update", "patch", "get"],
            ),
            rule(&["apps"], &["deployments"], &["create"]),
        ];
        let said = warnings(&edit, |ns| ns == "sloppod", &sensitive(), &none());
        assert_eq!(said.len(), 2);
        assert!(
            said[0].contains("can act as the runtime") && said[0].contains("outlives the grant")
        );
        assert!(said[1].contains("other sessions' pods"));
        let forward = vec![rule(&[""], &["pods/portforward"], &["get"])];
        assert_eq!(
            warnings(&forward, |ns| ns == "mcp", &sensitive(), &none()),
            vec!["in mcp: can reach the ToolHive servers without a grant of them"]
        );
        let token = vec![rule(&[""], &["serviceaccounts/token"], &["create"])];
        assert!(
            warnings(&token, |ns| ns == "llm", &sensitive(), &none())[0]
                .contains("acts as its accounts")
        );
        // A grant's rule for another namespace doesn't count here.
        let elsewhere = vec![Rule {
            namespaces: vec!["app".into()],
            ..rule(&[""], &["secrets"], &["get"])
        }];
        assert!(warnings(&elsewhere, |_| true, &sensitive(), &none()).is_empty());
    }

    fn access(cluster: bool) -> Arc<KubeAccess> {
        let access = KubeAccess::new(
            Settings {
                levels: vec![
                    ("read".into(), "sloppod-kube-read".into()),
                    ("write".into(), "sloppod-kube-write".into()),
                ],
                namespaces: vec!["app".into(), "sloppod".into()],
                cluster,
                max_write_hours: 8,
                sensitive: sensitive(),
                ..Default::default()
            },
            None,
        );
        access.set_level(
            "read",
            Some(&json!({"rules": [{"apiGroups": ["", "apps"], "resources": ["pods", "pods/log", "deployments"], "verbs": ["get", "list", "watch"]}]})),
        );
        access.set_level(
            "write",
            Some(&json!({"rules": [
                {"apiGroups": ["", "apps"], "resources": ["pods", "pods/exec", "deployments", "secrets"], "verbs": ["get", "list", "watch", "create", "patch", "delete"]},
            ]})),
        );
        access
    }

    #[tokio::test]
    async fn offers_its_levels_and_scope_and_previews_a_grant() {
        let off = KubeAccess::new(Settings::default(), None);
        assert!(off.offer().await.unwrap().is_none());
        let access = access(true);
        let offer = access.offer().await.unwrap().unwrap();
        assert_eq!(
            offer["levels"][0],
            json!({"name": "read", "cluster_role": "sloppod-kube-read", "writes": false})
        );
        assert_eq!(offer["levels"][1]["writes"], true);
        assert_eq!(offer["namespaces"], json!(["app", "sloppod"]));
        assert_eq!(offer["cluster"], true);
        assert_eq!(offer["max_write_hours"], 8);

        let read = access
            .preview(&json!({"level": "read", "namespaces": ["app"]}))
            .await
            .unwrap();
        assert_eq!(read["writes"], false);
        assert_eq!(read["sensitive"], false);
        assert_eq!(read["warnings"], json!([]));
        assert!(read["description"].as_str().unwrap().contains("in app"));
        let crossing = access
            .preview(&json!({"level": "write", "namespaces": ["sloppod"]}))
            .await
            .unwrap();
        assert_eq!(crossing["writes"], true);
        assert_eq!(crossing["sensitive"], true);
        assert!(!crossing["warnings"].as_array().unwrap().is_empty());
        assert!(!crossing["description"].as_str().unwrap().contains("Beware"));
        assert!(access.preview(&json!({"level": "read"})).await.is_err());
        // What it was checked as follows the level's rules: once they change, so does it.
        let checked = access
            .check(&json!({"level": "read", "namespaces": ["app"]}))
            .await
            .unwrap();
        assert_eq!(read["checked"], params_hash(&checked.grant.params));
        access.set_level(
            "read",
            Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]}]})),
        );
        let again = access
            .preview(&json!({"level": "read", "namespaces": ["app"]}))
            .await
            .unwrap();
        assert_ne!(again["checked"], read["checked"]);
    }

    #[tokio::test]
    async fn sessions_own_namespaces_are_never_granted_as_kube_once_they_are_offered() {
        let listed = |own: Option<crate::namespaces::Settings>| {
            let access = KubeAccess::new(
                Settings {
                    levels: vec![("read".into(), "sloppod-kube-read".into())],
                    namespaces: vec!["app".into(), "sloppod-s-x".into()],
                    own,
                    ..Default::default()
                },
                None,
            );
            access.set_level(
                "read",
                Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]}]})),
            );
            access
        };
        // Without them, a listed namespace is one like any other.
        let plain = listed(None);
        assert_eq!(
            plain.grantable_namespaces().await.unwrap(),
            ["app", "sloppod-s-x"]
        );
        let held = plain
            .check(&json!({"level": "read", "namespaces": ["sloppod-s-x"]}))
            .await
            .unwrap()
            .grant
            .params;
        assert!(!plain.changed(&held));
        let offered = crate::namespaces::Settings {
            cluster_role: "sloppod-namespace".into(),
            default: crate::namespaces::Quota::from_spec("cpu=2,memory=4Gi,storage=10Gi,pods=10")
                .unwrap(),
            max: crate::namespaces::Quota::from_spec("cpu=8,memory=16Gi,storage=50Gi,pods=50")
                .unwrap(),
            default_request: json!({}),
            default_limit: json!({}),
        };
        let fenced = listed(Some(offered));
        // A grant made before they were offered goes once they are.
        assert!(fenced.changed(&held));
        assert_eq!(fenced.grantable_namespaces().await.unwrap(), ["app"]);
        assert!(
            fenced
                .check(&json!({"level": "read", "namespaces": ["sloppod-s-x"]}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn checks_a_grant_s_level_scope_and_rules() {
        let access = access(false);
        let read = access
            .check(&json!({"level": "read", "namespaces": ["app"]}))
            .await
            .unwrap();
        assert!(!read.writes && read.warnings.is_empty() && !read.one_at_a_time());
        assert_eq!(read.grant.params["cluster_role"], "sloppod-kube-read");
        assert_eq!(read.grant.params["namespaces"], json!(["app"]));
        assert!(access.as_approved(&read.grant.params));
        let write = access
            .check(&json!({"level": "write", "namespaces": ["app"]}))
            .await
            .unwrap();
        assert!(write.writes && write.one_at_a_time());
        let crossing = access
            .check(&json!({"level": "write", "namespaces": ["sloppod"]}))
            .await
            .unwrap();
        assert!(!crossing.warnings.is_empty());
        // A read there needs no warning, but crossing a sensitive namespace is approved one at a time still.
        let sensitive_read = access
            .check(&json!({"level": "read", "namespaces": ["sloppod"]}))
            .await
            .unwrap();
        assert!(!sensitive_read.writes && sensitive_read.warnings.is_empty());
        assert!(sensitive_read.one_at_a_time());
        assert!(one_at_a_time(&sensitive_read.grant.params));
        assert!(!one_at_a_time(&read.grant.params));
        // Narrowed to one patch, it's judged as that patch.
        let narrow = access
            .check(&json!({"level": "write", "namespaces": ["app"], "rules": [{"verbs": ["get"], "apiGroups": ["apps"], "resources": ["deployments"], "names": ["web"]}]}))
            .await
            .unwrap();
        assert!(!narrow.writes);
        assert_eq!(
            narrow.grant.params["rules"][0]["resourceNames"],
            json!(["web"])
        );
        for (params, says) in [
            (
                json!({"level": "root", "namespaces": ["app"]}),
                "`level` is one of read, write",
            ),
            (
                json!({"level": "read", "namespaces": ["kube-system"]}),
                "can't be granted",
            ),
            (json!({"level": "read"}), "name the `namespaces`"),
            (json!({"level": "read", "cluster": true}), "isn't offered"),
            (
                json!({"level": "read", "namespaces": ["app"], "rules": [{"verbs": ["delete"], "resources": ["pods"]}]}),
                "doesn't allow `delete`",
            ),
            (
                json!({"level": "read", "namespaces": ["app"], "rules": [{"verbs": ["*"], "resources": ["pods"]}]}),
                "without `*`",
            ),
            (
                json!({"level": "read", "namespaces": ["app"], "rules": [{"verbs": ["get"], "resources": ["pods"], "namespaces": ["sloppod"]}]}),
                "isn't in the grant's scope",
            ),
        ] {
            let why = access.check(&params).await.unwrap_err();
            assert!(why.contains(says), "{params}: {why}");
        }
        // A level whose rules can't be read can't be granted.
        access.set_level("read", None);
        assert!(
            access
                .check(&json!({"level": "read", "namespaces": ["app"]}))
                .await
                .unwrap_err()
                .contains("isn't there")
        );
        assert!(!access.as_approved(&read.grant.params));
        // Seen to go, it's changed, and revoked rather than waiting for the old rules to come back; so is one read and
        // different. Not yet read since the runtime started, it only doesn't count.
        assert!(access.changed(&read.grant.params));
        let restarted = KubeAccess::new(access.settings.clone(), None);
        assert!(
            !restarted.changed(&read.grant.params) && !restarted.as_approved(&read.grant.params)
        );
        access.set_level(
            "read",
            Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]}]})),
        );
        assert!(access.changed(&read.grant.params));
        assert!(!access.changed(&write.grant.params));
    }

    #[tokio::test]
    async fn rules_seen_to_go_stay_gone_for_the_grants_checked_under_them() {
        let access = access(false);
        let original = access.level("write").unwrap().unwrap();
        let object = json!({"rules": original.rules});
        let write = access
            .check(&json!({"level": "write", "namespaces": ["app"]}))
            .await
            .unwrap();
        // The ClusterRole deleted and made again with the same rules.
        access.set_level("write", None);
        access.set_level("write", Some(&object));
        assert_eq!(access.level("write").unwrap().unwrap().hash, original.hash);
        assert!(access.changed(&write.grant.params) && !access.as_approved(&write.grant.params));
        // A level the first read finds missing is changed for the grants of it; one not yet read isn't.
        let restarted = KubeAccess::new(access.settings.clone(), None);
        // Not yet read, it binds what it bound and is refused meanwhile; read missing, it's changed, and the bindings
        // are told.
        assert!(restarted.pending(&write.grant.params) && !restarted.changed(&write.grant.params));
        assert!(!restarted.as_approved(&write.grant.params));
        let changes = restarted.subscribe();
        restarted.set_level("write", None);
        assert!(changes.has_changed().unwrap());
        assert!(!restarted.pending(&write.grant.params) && restarted.changed(&write.grant.params));
        // Edited and put back before anything reconciled.
        let read = access
            .check(&json!({"level": "read", "namespaces": ["app"]}))
            .await
            .unwrap();
        let before = access.level("read").unwrap().unwrap();
        let before = json!({"rules": before.rules});
        access.set_level(
            "read",
            Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]}]})),
        );
        access.set_level("read", Some(&before));
        // Changed for the reconcile, and refused by the authorizer before the reconcile revokes it.
        assert!(access.changed(&read.grant.params) && !access.as_approved(&read.grant.params));
        // Approved again under the rules that are back, it holds.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let again = access
            .check(&json!({"level": "read", "namespaces": ["app"]}))
            .await
            .unwrap();
        assert!(!access.changed(&again.grant.params) && access.as_approved(&again.grant.params));
    }

    #[test]
    fn a_grant_in_a_namespace_the_selector_stops_matching_is_changed() {
        let access = KubeAccess::new(
            Settings {
                levels: vec![("read".into(), "sloppod-kube-read".into())],
                namespaces: vec!["app".into()],
                namespace_selector: Some("team=a".into()),
                ..Default::default()
            },
            None,
        );
        access.set_level("read", Some(&json!({"rules": []})));
        let params = json!({"level": "read", "cluster_role": "sloppod-kube-read", "rules_hash": rules_hash(&[]), "namespaces": ["app", "x"]});
        // Before the selector's first read: kept as it is, and refused.
        assert!(
            access.pending(&params) && !access.changed(&params) && !access.as_approved(&params)
        );
        let changes = access.subscribe();
        access.set_selected(["x".to_owned()].into());
        assert!(changes.has_changed().unwrap());
        assert!(
            !access.pending(&params) && !access.changed(&params) && access.as_approved(&params)
        );
        access.set_selected(BTreeSet::new());
        assert!(access.changed(&params) && !access.as_approved(&params));
        // Matched again before anything reconciled, it stays changed; a grant checked since holds.
        access.set_selected(["x".to_owned()].into());
        assert!(access.changed(&params) && !access.as_approved(&params));
        let mut since = params.clone();
        since["checked_at"] =
            json!((chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339());
        assert!(!access.changed(&since) && access.as_approved(&since));
    }

    #[tokio::test]
    async fn a_level_that_writes_at_cluster_scope_needs_a_namespace_to_bind_in() {
        let access = KubeAccess::new(
            Settings {
                levels: vec![("write".into(), "sloppod-kube-write".into())],
                cluster: true,
                ..Default::default()
            },
            None,
        );
        access.set_level(
            "write",
            Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["create"]}]})),
        );
        let why = access
            .check(&json!({"level": "write", "cluster": true}))
            .await
            .unwrap_err();
        assert!(why.contains("kube.namespaces"), "{why}");
    }

    #[tokio::test]
    async fn a_level_that_writes_at_cluster_scope_is_bound_in_each_grantable_namespace() {
        let access = access(true);
        let read = access
            .check(&json!({"level": "read", "cluster": true}))
            .await
            .unwrap();
        assert_eq!(bound_in(&read.grant.params), None);
        let write = access
            .check(&json!({"level": "write", "cluster": true}))
            .await
            .unwrap();
        assert_eq!(
            bound_in(&write.grant.params),
            Some(vec!["app".to_owned(), "sloppod".to_owned()])
        );
        assert!(!write.warnings.is_empty());
        assert!(describe(&write.grant.params).contains("never bound cluster-wide"));
    }

    #[tokio::test]
    async fn a_request_is_covered_by_one_grant_whole() {
        let access = access(true);
        let Some(Ok(write)) = access.level("write") else {
            panic!()
        };
        let narrow = access
            .check(&json!({"level": "write", "namespaces": ["app"], "rules": [{"verbs": ["patch"], "apiGroups": ["apps"], "resources": ["deployments"], "names": ["web"]}]}))
            .await
            .unwrap();
        let params = &narrow.grant.params;
        assert!(grant_covers(
            params,
            &write.rules,
            &resource("PATCH", "/apis/apps/v1/namespaces/app/deployments/web")
        ));
        assert!(!grant_covers(
            params,
            &write.rules,
            &resource("PATCH", "/apis/apps/v1/namespaces/app/deployments/api")
        ));
        assert!(!grant_covers(
            params,
            &write.rules,
            &resource("PATCH", "/apis/apps/v1/namespaces/other/deployments/web")
        ));
        let Some(Ok(read)) = access.level("read") else {
            panic!()
        };
        // Narrowed to `list` from a level that also watches: a watch, however it's spelled, isn't covered, while
        // its RoleBinding, which carries the whole level, would let it through.
        let list_only = access
            .check(&json!({"level": "read", "namespaces": ["app"], "rules": [{"verbs": ["list"], "resources": ["pods"]}]}))
            .await
            .unwrap();
        let pods = "/api/v1/namespaces/app/pods";
        assert!(grant_covers(
            &list_only.grant.params,
            &read.rules,
            &resource("GET", pods)
        ));
        for query in ["watch=true", "watch=yes", "watch="] {
            assert!(
                !grant_covers(
                    &list_only.grant.params,
                    &read.rules,
                    &resource("GET", &format!("{pods}?{query}"))
                ),
                "{query}"
            );
        }
        let cluster = access
            .check(&json!({"level": "read", "cluster": true}))
            .await
            .unwrap();
        assert!(grant_covers(
            &cluster.grant.params,
            &read.rules,
            &resource("GET", "/api/v1/pods")
        ));
        assert!(!grant_covers(
            &cluster.grant.params,
            &read.rules,
            &resource("DELETE", "/api/v1/namespaces/a/pods/x")
        ));
        let ns = access
            .check(&json!({"level": "read", "namespaces": ["app"]}))
            .await
            .unwrap();
        assert!(!grant_covers(
            &ns.grant.params,
            &read.rules,
            &resource("GET", "/api/v1/pods")
        ));
    }

    #[test]
    fn a_namespace_grant_follows_its_level_s_rules_as_they_are_and_only_its_scope_revokes_it() {
        let offered = crate::namespaces::Settings {
            cluster_role: "sloppod-namespace".into(),
            default: crate::namespaces::Quota::from_spec("cpu=2,memory=4Gi,storage=10Gi,pods=10")
                .unwrap(),
            max: crate::namespaces::Quota::from_spec("cpu=8,memory=16Gi,storage=50Gi,pods=50")
                .unwrap(),
            default_request: json!({}),
            default_limit: json!({}),
        };
        let access = KubeAccess::new(
            Settings {
                own: Some(offered.clone()),
                ..Default::default()
            },
            None,
        );
        assert!(access.settings.active() && !access.settings.enabled());
        // Not one of `kube`'s levels, so no `kube` grant names it.
        assert_eq!(access.settings.listed_role(crate::namespaces::LEVEL), None);
        let grant = crate::namespaces::check(Some(&offered), "abc", &json!({}), None).unwrap();
        let params = &grant.params;
        assert!(own(params) && holds(&access, params));
        // Unread, its binding stays but nothing is allowed; read, its rules are the level's now, whatever they were.
        assert!(!access.pending(params) && access.approved_rules(params).is_none());
        access.set_level(
            crate::namespaces::LEVEL,
            Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["create"]}]})),
        );
        assert!(access.approved_rules(params).is_some());
        access.set_level(
            crate::namespaces::LEVEL,
            Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods", "services"], "verbs": ["create"]}]})),
        );
        assert!(!access.changed(params));
        let rules = access.approved_rules(params).unwrap();
        assert!(grant_covers(
            params,
            &rules.rules,
            &resource("POST", "/api/v1/namespaces/sloppod-s-abc/services")
        ));
        assert!(!grant_covers(
            params,
            &rules.rules,
            &resource("POST", "/api/v1/namespaces/default/services")
        ));
        // Gone from the deployment, or pointed anywhere but a session's namespace, it's revoked.
        let off = KubeAccess::new(Settings::default(), None);
        assert!(off.changed(params) && !holds(&off, params));
        let mut elsewhere = params.clone();
        elsewhere["namespaces"] = json!(["default"]);
        assert!(access.changed(&elsewhere) && !holds(&access, &elsewhere));
    }
}
