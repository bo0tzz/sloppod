//! Cilium as the enforcer (ADR 11): per session, an Envoy listener whose `ext_authz` calls the runtime and names the
//! session, and a default-deny CiliumNetworkPolicy that redirects the session's intercepted hosts to it. The clusters
//! and the listeners' certificate are shared, in one CiliumEnvoyConfig the session ones refer to (#196).

pub mod tls;

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use kube::api::{
    Api, ApiResource, DeleteParams, DynamicObject, GroupVersionKind, Patch, PatchParams, PostParams,
};
use serde_json::{Value, json};
use sloppod_contracts::{EgressSpec, Enforcer, Error, Manifest, Result};

use std::sync::Arc;

use crate::tls::Ca;

/// The shared CiliumEnvoyConfig: the upstream and authorizer clusters, and the listeners' certificate.
const SHARED: &str = "sloppod-egress";
const CERT: &str = "sloppod-egress-cert";
/// The shared clusters requests go on to their original destination by: over TLS, and as they came (port 80).
const UPSTREAM: &str = "sloppod-upstream";
const PLAIN_UPSTREAM: &str = "sloppod-upstream-plain";

/// The status Envoy refuses a request with when it couldn't ask the authorizer, before its listener rewrites that to a
/// 503 that says so. The authorizer never decides with it, so the rewrite can't catch one of its own refusals.
pub const AUTHZ_UNAVAILABLE: u16 = 502;

/// What the agent reads when the authorizer couldn't be asked.
const AUTHZ_UNAVAILABLE_BODY: &str = "sloppod: this request wasn't sent: sloppod's egress authorizer (the runtime) \
didn't answer, so the upstream was never reached. The outage is sloppod's, not the upstream's; try again in a while.\n";

/// A session's CiliumEnvoyConfig, and its one listener.
pub fn listener_name(session_id: &str) -> String {
    format!("sloppod-egress-{session_id}")
}

/// A resource in the shared config, as another CiliumEnvoyConfig names it: Cilium prefixes every resource with
/// `<namespace>/<config>/`, and leaves a name that already has slashes alone.
fn shared(namespace: &str, name: &str) -> String {
    format!("{namespace}/{SHARED}/{name}")
}

/// Where Envoy reaches the authorizer: every ready replica behind the Service `service`, at its port `port`, spread
/// over by Envoy itself (ADR 38). Through the Service's ClusterIP, each listener's long-lived gRPC connection would
/// stick to one replica. The Service mustn't be headless: Cilium doesn't watch those Services' endpoints unless its
/// Gateway API or Ingress controller is on, and then gives Envoy none.
#[derive(Debug, Clone)]
pub struct Authz {
    pub service: String,
    pub port: u16,
}

/// A pod sessions reach besides the runtime's, for an end-to-end test whose fake host is one of the deployment's pods:
/// its namespace, labels and port. They're reached by identity (`toEndpoints`), not by a host: Cilium's DNS-based rules
/// don't select Cilium's own endpoints, and a Service's address is translated to an endpoint's, on the endpoint's
/// port, before a session's egress policy sees the connection.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pod {
    pub namespace: String,
    /// The pod's own labels; without one the rule would be its namespace's, so [`Pod::refusal`] refuses that.
    pub labels: BTreeMap<String, String>,
    pub port: u16,
}

impl Pod {
    /// Why the pod isn't one to reach, if it isn't: labels that name none would reach every pod of its namespace,
    /// and port 0 is any port to Cilium, not none.
    pub fn refusal(&self) -> Option<String> {
        if self.labels.is_empty() {
            return Some(format!(
                "a pod with no labels: every pod in {} would be reached",
                self.namespace
            ));
        }
        if self.port == 0 {
            return Some("a pod on port 0, which is any port".to_owned());
        }
        // The rule sets it from `namespace`, which would leave such a pod with no labels of its own.
        if self.labels.contains_key(NAMESPACE_LABEL) {
            return Some(format!(
                "a pod labelled {NAMESPACE_LABEL}, which is its namespace"
            ));
        }
        None
    }
}

/// Cilium's label for a pod's namespace.
const NAMESPACE_LABEL: &str = "k8s:io.kubernetes.pod.namespace";

/// The rule that lets a session reach `pod`, on its port.
fn pod_rule(pod: &Pod) -> Value {
    let mut labels: serde_json::Map<String, Value> = pod
        .labels
        .iter()
        .map(|(name, value)| (name.clone(), json!(value)))
        .collect();
    labels.insert(NAMESPACE_LABEL.to_owned(), json!(pod.namespace));
    json!({
        "toEndpoints": [{"matchLabels": labels}],
        "toPorts": [{"ports": [{"port": pod.port.to_string(), "protocol": "TCP"}]}],
    })
}

pub struct Cilium {
    client: kube::Client,
    namespace: String,
    policies: Api<DynamicObject>,
    envoy_configs: Api<DynamicObject>,
    runtime_labels: Vec<(String, String)>,
    runtime_port: u16,
    pods: Vec<Pod>,
    cluster_domain: String,
    ca: Arc<Ca>,
    /// The cluster's CA, which each kube listener's upstream checks the API server against: set at startup, on
    /// every replica, by `set_kube_ca`.
    kube_ca: std::sync::RwLock<String>,
    /// The longest a stream to the API server stays open, in seconds.
    kube_max_stream: std::sync::atomic::AtomicU32,
    /// Where the kube listeners send the API server's traffic; `None`, where each connection was headed.
    kube_upstream: std::sync::RwLock<Option<std::net::SocketAddr>>,
    /// The names the shared certificate covers, once this replica has written or read it.
    shared_names: std::sync::RwLock<Vec<String>>,
}

fn api(client: &kube::Client, namespace: &str, kind: &str, plural: &str) -> Api<DynamicObject> {
    let gvk = GroupVersionKind::gvk("cilium.io", "v2", kind);
    Api::namespaced_with(
        client.clone(),
        namespace,
        &ApiResource::from_gvk_with_plural(&gvk, plural),
    )
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::new(e.to_string())
}

impl Cilium {
    pub fn new(
        client: &kube::Client,
        namespace: &str,
        runtime_labels: Vec<(String, String)>,
        runtime_port: u16,
        pods: Vec<Pod>,
        cluster_domain: &str,
        ca: Arc<Ca>,
    ) -> Self {
        Self {
            client: client.clone(),
            namespace: namespace.to_owned(),
            policies: api(
                client,
                namespace,
                "CiliumNetworkPolicy",
                "ciliumnetworkpolicies",
            ),
            envoy_configs: api(client, namespace, "CiliumEnvoyConfig", "ciliumenvoyconfigs"),
            runtime_labels,
            runtime_port,
            pods,
            cluster_domain: cluster_domain.to_owned(),
            ca,
            kube_ca: Default::default(),
            kube_max_stream: std::sync::atomic::AtomicU32::new(600),
            kube_upstream: Default::default(),
            shared_names: Default::default(),
        }
    }

    /// Writes the shared config: the certificate the session listeners terminate TLS with, issued by the runtime's
    /// CA, the cluster their `ext_authz` reaches the runtime at `authz` by, and the one TLS is re-originated to the
    /// original destination by.
    ///
    /// The write is conditional on the config being as it was read just before (ADR 38): created only if it isn't
    /// there, replaced only at the version read. Says `false`, writing nothing, when another write came in between, so
    /// a write that lingered on the API server can't land over a newer one.
    /// The certificate covers the hosts [`Cilium::share`] was given.
    pub async fn install_listener(&self, authz: &Authz, trusted_ca: &str) -> anyhow::Result<bool> {
        let current = self.envoy_configs.get_opt(SHARED).await?;
        let names = self.shared_names.read().expect("the shared names").clone();
        anyhow::ensure!(
            !names.is_empty(),
            "the shared certificate's hosts weren't set"
        );
        let (cert, key) = self.ca.issue(&names)?;
        let mut config = shared_config(&self.namespace, &cert, &key, authz, trusted_ca);
        let written = match current.and_then(|c| c.metadata.resource_version) {
            Some(version) => {
                config["metadata"]["resourceVersion"] = json!(version);
                self.envoy_configs
                    .patch(
                        SHARED,
                        &PatchParams::apply("sloppod").force(),
                        &Patch::Apply(&config),
                    )
                    .await
                    .map(drop)
            }
            None => {
                let object: DynamicObject = serde_json::from_value(config)?;
                self.envoy_configs
                    .create(&PostParams::default(), &object)
                    .await
                    .map(drop)
            }
        };
        match written {
            Ok(()) => Ok(true),
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Sets what the shared certificate covers, on every replica alike, before the listener is written or a session's
    /// egress applied: `hosts`, the request policies', and `direct`, the built-in package hosts, as far as a
    /// certificate can name them ([`cert_name`]).
    pub fn share(&self, hosts: &[String], direct: &[String]) {
        *self.shared_names.write().expect("the shared names") =
            cert_names(hosts.iter().chain(direct));
    }

    /// Whether the shared certificate covers every one of `hosts`.
    fn shared_covers(&self, hosts: &[String]) -> bool {
        let names = self.shared_names.read().expect("the shared names");
        hosts
            .iter()
            .all(|host| cert_name(host).is_none_or(|name| names.contains(&name)))
    }

    /// Whether the shared config is there, as another replica wrote it.
    pub async fn has_listener(&self) -> anyhow::Result<bool> {
        Ok(self.envoy_configs.get_opt(SHARED).await?.is_some())
    }
}

/// The runtime's gRPC services, the authorizer and the access log, through the shared cluster.
fn authz_service(namespace: &str) -> Value {
    // The authority must not contain the qualified name's slashes: HTTP/2 servers reject it.
    json!({
        "envoy_grpc": {
            "cluster_name": shared(namespace, "sloppod-authz"),
            "authority": "sloppod-authz",
        },
    })
}

/// The HTTP side of a session's listener: paths normalised, every request authorized by the runtime with the
/// session named in `context_extensions`, then sent on to its original destination. A `plain` one is plain HTTP on
/// port 80, sent on as it came: nothing ties its `Host` to where it goes, so its `context_extensions` say so, and the
/// authorizer gives it only `web:read`'s rule.
fn connection_manager(namespace: &str, session_id: &str, plain: bool) -> Value {
    let mut authz_check_service = authz_service(namespace);
    authz_check_service["timeout"] = json!("10s");
    let (route_name, upstream, extensions) = if plain {
        (
            format!("{}-plain", listener_name(session_id)),
            PLAIN_UPSTREAM,
            json!({"session": session_id, "plain": "true"}),
        )
    } else {
        (
            listener_name(session_id),
            UPSTREAM,
            json!({"session": session_id}),
        )
    };
    json!({
        "@type": "type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager",
        "stat_prefix": listener_name(session_id),
        // One canonical path for the authorizer and the upstream alike: dot segments resolved and repeated slashes
        // merged before any policy looks, so no policy has to get that right itself. Escaped slashes are left as
        // sent.
        "normalize_path": true,
        "merge_slashes": true,
        "stream_idle_timeout": "900s",
        "request_timeout": "0s",
        // Each request's times and sizes, to the runtime's access-log service beside the authorizer, which reads the
        // authorizer's decision back from the `ext_authz` dynamic metadata. One log name for every listener, so each
        // Envoy worker keeps one stream for them all.
        "access_log": [{
            "name": "envoy.access_loggers.http_grpc",
            "typed_config": {
                "@type": "type.googleapis.com/envoy.extensions.access_loggers.grpc.v3.HttpGrpcAccessLogConfig",
                "common_config": {
                    "log_name": "sloppod-egress",
                    "transport_api_version": "V3",
                    "grpc_service": authz_service(namespace),
                },
            },
        }],
        "route_config": {
            "name": route_name,
            "virtual_hosts": [{
                "name": "all",
                "domains": ["*"],
                "routes": [{
                    "match": {"prefix": "/"},
                    "route": {"cluster": shared(namespace, upstream), "timeout": "0s"},
                }],
                // Which session this is: the listener is the session's own, chosen by Cilium from the session's
                // policy, so the pod can't pick another.
                "typed_per_filter_config": {
                    "envoy.filters.http.ext_authz": {
                        "@type": "type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute",
                        "check_settings": {"context_extensions": extensions},
                    },
                },
            }],
        },
        // When the authorizer can't be asked (the outage of 2026-12-09), Envoy refuses with `AUTHZ_UNAVAILABLE`,
        // which no decision of the authorizer's uses, and this turns it into a 503 that says whose fault it is: an
        // empty 503 read as the upstream's.
        "local_reply_config": {
            "mappers": [{
                "filter": {"and_filter": {"filters": [
                    {"response_flag_filter": {"flags": ["UAEX"]}},
                    {"status_code_filter": {"comparison": {
                        "op": "EQ",
                        "value": {"default_value": AUTHZ_UNAVAILABLE, "runtime_key": "sloppod.authz_unavailable"},
                    }}},
                ]}},
                "status_code": 503,
                "headers_to_add": [{
                    "header": {"key": "retry-after", "value": "30"},
                    "append_action": "OVERWRITE_IF_EXISTS_OR_ADD",
                }],
                "body": {"inline_string": AUTHZ_UNAVAILABLE_BODY},
            }],
        },
        "http_filters": [
            {
                "name": "envoy.filters.http.ext_authz",
                "typed_config": {
                    "@type": "type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthz",
                    "transport_api_version": "V3",
                    "failure_mode_allow": false,
                    "status_on_error": {"code": AUTHZ_UNAVAILABLE},
                    "with_request_body": {
                        "max_request_bytes": 65536,
                        "allow_partial_message": true,
                        "pack_as_bytes": true,
                    },
                    "grpc_service": authz_check_service,
                },
            },
            {
                "name": "envoy.filters.http.router",
                "typed_config": {"@type": "type.googleapis.com/envoy.extensions.filters.http.router.v3.Router"},
            },
        ],
    })
}

/// A filter chain of `manager`: plain HTTP, or terminating TLS with `transport_socket`, for the connections `matching`
/// (all, without it).
fn chain(manager: Value, transport_socket: Option<Value>, matching: Option<Value>) -> Value {
    let mut chain = json!({
        "filters": [{
            "name": "envoy.filters.network.http_connection_manager",
            "typed_config": manager,
        }],
    });
    if let Some(socket) = transport_socket {
        chain["transport_socket"] = socket;
    }
    if let Some(matching) = matching {
        chain["filter_chain_match"] = matching;
    }
    chain
}

/// A CiliumEnvoyConfig with one listener, `session_id`'s, labelled `labels`, with `chains`, told apart by
/// `listener_filters`.
fn listener_config(
    session_id: &str,
    labels: Value,
    chains: Vec<Value>,
    listener_filters: Option<Value>,
) -> Value {
    let mut listener = json!({
        "@type": "type.googleapis.com/envoy.config.listener.v3.Listener",
        "name": listener_name(session_id),
        "filter_chains": chains,
    });
    if let Some(filters) = listener_filters {
        listener["listener_filters"] = filters;
    }
    json!({
        "apiVersion": "cilium.io/v2",
        "kind": "CiliumEnvoyConfig",
        "metadata": {
            "name": listener_name(session_id),
            "labels": labels,
            // Upstream connections come from Envoy itself, as in the ADR 11 spike.
            "annotations": {"cec.cilium.io/use-original-source-address": "false"},
        },
        "spec": {"resources": [listener]},
    })
}

/// A session's CiliumEnvoyConfig: one listener, with a chain for each way a session's connections arrive (ADR 11,
/// 2026-12-05), told apart by the TLS inspector:
/// - plain HTTP to port 443, which nothing of the pod's sends (the supervisor's proxy speaks TLS to the listener): sent on
///   over TLS to the original destination, which has to prove it's the request's host before the request leaves;
/// - plain HTTP to port 80: sent on as it came, and marked `plain` for the authorizer;
/// - TLS to 443, from clients that ignore the proxy (matched on the port too: Envoy picks by port before transport, so
///   a chain without one is never tried for 443): terminated with the shared certificate, or with `own`, a certificate of
///   the session's own as (cert, key) PEM, for a session the shared one doesn't cover all the hosts of (links the
///   user sent it, #507, or direct hosts of its own), then sent on as the first.
fn session_config(namespace: &str, session_id: &str, own: Option<(String, String)>) -> Value {
    let certificate = match &own {
        Some(_) => format!("{namespace}/{}/{CERT}", listener_name(session_id)),
        None => shared(namespace, CERT),
    };
    let tls = json!({
        "name": "envoy.transport_sockets.tls",
        "typed_config": {
            "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.DownstreamTlsContext",
            "common_tls_context": {
                "alpn_protocols": ["http/1.1"],
                "tls_certificate_sds_secret_configs": [{"name": certificate}],
            },
        },
    });
    let plain_to =
        |port: u16| json!({"destination_port": port, "transport_protocol": "raw_buffer"});
    let chains = vec![
        chain(
            connection_manager(namespace, session_id, false),
            None,
            Some(plain_to(443)),
        ),
        chain(
            connection_manager(namespace, session_id, true),
            None,
            Some(plain_to(80)),
        ),
        chain(
            connection_manager(namespace, session_id, false),
            Some(tls),
            Some(json!({"destination_port": 443, "transport_protocol": "tls"})),
        ),
    ];
    // Cilium appends its own `cilium.bpf_metadata` after these.
    let inspector = json!([{
        "name": "envoy.filters.listener.tls_inspector",
        "typed_config": {
            "@type": "type.googleapis.com/envoy.extensions.filters.listener.tls_inspector.v3.TlsInspector",
        },
    }]);
    let mut config = listener_config(
        session_id,
        json!({"sloppod.dev/session": session_id}),
        chains,
        Some(inspector),
    );
    if let Some((cert, key)) = own {
        config["spec"]["resources"]
            .as_array_mut()
            .expect("the config's resources")
            .push(certificate_secret(&cert, &key));
    }
    config
}

/// A session's listener owned by its policy (`uid`), so deleting the policy takes the listener with it (#71). Not the
/// other way round, nor by the session's Sandbox: the policy is the pod's fence, which has to outlast the pod.
fn owned_by_policy(mut config: Value, session_id: &str, uid: &str) -> Value {
    config["metadata"]["ownerReferences"] = json!([{
        "apiVersion": "cilium.io/v2",
        "kind": "CiliumNetworkPolicy",
        "name": policy_name(session_id),
        "uid": uid,
    }]);
    config
}

/// A listener certificate, as (cert, key) PEM, served to listeners over SDS by the name [`CERT`].
fn certificate_secret(cert: &str, key: &str) -> Value {
    json!({
        "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.Secret",
        "name": CERT,
        "tls_certificate": {
            "certificate_chain": {"inline_string": cert},
            "private_key": {"inline_string": key},
        },
    })
}

/// The shared CiliumEnvoyConfig: the listeners' certificate and the clusters they send to.
fn shared_config(namespace: &str, cert: &str, key: &str, authz: &Authz, trusted_ca: &str) -> Value {
    // Cilium gives the authorizer's EDS cluster the ready endpoints of the Service's port, by this name.
    let endpoints = format!("{namespace}/{}:{}", authz.service, authz.port);
    json!({
        "apiVersion": "cilium.io/v2",
        "kind": "CiliumEnvoyConfig",
        "metadata": {
            "name": SHARED,
            "annotations": {"cec.cilium.io/use-original-source-address": "false"},
        },
        "spec": {
            "backendServices": [{
                "name": authz.service,
                "namespace": namespace,
                "number": [authz.port.to_string()],
            }],
            "resources": [
            certificate_secret(cert, key),
            {
                "@type": "type.googleapis.com/envoy.config.cluster.v3.Cluster",
                "name": UPSTREAM,
                "type": "ORIGINAL_DST",
                "connect_timeout": "10s",
                "lb_policy": "CLUSTER_PROVIDED",
                "typed_extension_protocol_options": {
                    "envoy.extensions.upstreams.http.v3.HttpProtocolOptions": {
                        "@type": "type.googleapis.com/envoy.extensions.upstreams.http.v3.HttpProtocolOptions",
                        "upstream_http_protocol_options": {"auto_sni": true, "auto_san_validation": true},
                        "explicit_http_config": {"http_protocol_options": {}},
                    },
                },
                "transport_socket": {
                    "name": "envoy.transport_sockets.tls",
                    "typed_config": {
                        "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.UpstreamTlsContext",
                        "common_tls_context": {
                            "validation_context": {"trusted_ca": {"filename": trusted_ca}},
                            "tls_params": upstream_tls_params(),
                        },
                        // One context serves every upstream, and its session cache isn't keyed by SNI: a resumed
                        // session can carry another host's certificate, which then fails the SAN check.
                        "max_session_keys": 0,
                    },
                },
            },
            {
                "@type": "type.googleapis.com/envoy.config.cluster.v3.Cluster",
                "name": PLAIN_UPSTREAM,
                "type": "ORIGINAL_DST",
                "connect_timeout": "10s",
                "lb_policy": "CLUSTER_PROVIDED",
                "typed_extension_protocol_options": {
                    "envoy.extensions.upstreams.http.v3.HttpProtocolOptions": {
                        "@type": "type.googleapis.com/envoy.extensions.upstreams.http.v3.HttpProtocolOptions",
                        "explicit_http_config": {"http_protocol_options": {}},
                    },
                },
            },
            {
                "@type": "type.googleapis.com/envoy.config.cluster.v3.Cluster",
                "name": "sloppod-authz",
                "type": "EDS",
                "eds_cluster_config": {"service_name": endpoints},
                "lb_policy": "ROUND_ROBIN",
                "connect_timeout": "5s",
                "typed_extension_protocol_options": {
                    "envoy.extensions.upstreams.http.v3.HttpProtocolOptions": {
                        "@type": "type.googleapis.com/envoy.extensions.upstreams.http.v3.HttpProtocolOptions",
                        "explicit_http_config": {"http2_protocol_options": {}},
                    },
                },
            },
        ]},
    })
}

pub fn policy_name(session_id: &str) -> String {
    format!("sloppod-session-{session_id}")
}

/// The name a certificate covers `host` by, if one can: the host itself, or for a pattern, the wildcard of the domain
/// its first label's `*` is in (`productionresultssa*.blob.core.windows.net` and `**.github.io` by
/// `*.blob.core.windows.net` and `*.github.io`). That's wider than the pattern, but the certificate decides nothing:
/// the authorizer does. A certificate can't name the names deeper than one label under `**.`, nor a pattern with a
/// `*` further in.
pub fn cert_name(host: &str) -> Option<String> {
    let host = host.to_ascii_lowercase();
    let (first, parent) = host.split_once('.')?;
    if !first.contains('*') {
        return (!parent.contains('*')).then_some(host);
    }
    (!parent.contains('*') && parent.contains('.')).then(|| format!("*.{parent}"))
}

/// The names a certificate covers `hosts` by, each once.
fn cert_names<'a>(hosts: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut names: Vec<String> = hosts.filter_map(|h| cert_name(h)).collect();
    names.sort();
    names.dedup();
    names
}

/// A Cilium `toFQDNs` selector; hosts with a `*` are patterns.
fn fqdn_selector(host: &str) -> Value {
    if host.contains('*') {
        json!({"matchPattern": host})
    } else {
        json!({"matchName": host})
    }
}

/// A session's egress rules but its link to the runtime (ADR 11): DNS for the names it may look up; port 443 of every
/// host it reaches redirected to its listener, direct hosts too, since the pod's proxy sends them plain HTTP; port 80
/// of its direct hosts straight out; and with `web:read`, any name looked up and every address outside the cluster on
/// ports 443 and 80 through its listener, port 80 of the direct hosts included. `world` rather than `toFQDNs` `*`, so
/// resolved addresses don't each become an identity.
fn egress_rules(egress: &EgressSpec, cluster_domain: &str) -> Vec<Value> {
    let fqdns = |hosts: &[String]| hosts.iter().map(|h| fqdn_selector(h)).collect::<Vec<_>>();
    let port = |port: &str| json!({"port": port, "protocol": "TCP"});
    let redirected =
        |ports: Vec<Value>| json!([{"ports": ports, "listener": redirect(&egress.session_id)}]);
    let mut rules = vec![
        json!({
            "toEndpoints": [{"matchLabels": {"k8s:io.kubernetes.pod.namespace": "kube-system", "k8s-app": "kube-dns"}}],
            "toPorts": [{"ports": [{"port": "53", "protocol": "ANY"}], "rules": {"dns": dns_rules(egress, cluster_domain)}}],
        }),
        json!({
            "toFQDNs": fqdns(&[
                egress.intercepted_hosts.as_slice(),
                &egress.direct_hosts,
                &egress.linked_hosts,
            ].concat()),
            "toPorts": redirected(vec![port("443")]),
        }),
    ];
    if egress.kube {
        rules.push(kube_rule(&egress.session_id, &egress.kube_epoch));
    }
    if let Some(namespace) = &egress.workload_namespace {
        // Its own namespace's pods, on any port (ADR 13, 2026-12-22); they answer only the session and each other.
        rules.push(json!({"toEndpoints": [{"matchLabels": {"k8s:io.kubernetes.pod.namespace": namespace}}]}));
    }
    if egress.web_read {
        rules.push(json!({
            "toEntities": ["world"],
            "toPorts": redirected(vec![port("443"), port("80")]),
        }));
    } else if !egress.direct_hosts.is_empty() {
        rules.push(json!({
            "toFQDNs": fqdns(&egress.direct_hosts),
            "toPorts": [{"ports": [port("80")]}],
        }));
    }
    rules
}

/// Names a session may look up: the hosts it may reach, and in-cluster names, which cluster DNS answers itself, or with
/// `web:read` any name. The
/// latter cover the runtime's Service and the resolver's search-list expansions (`github.com.<ns>.svc.cluster.local`),
/// which have to come back NXDOMAIN rather than refused, or resolvers give up before trying the name as given.
fn dns_rules(egress: &EgressSpec, cluster_domain: &str) -> Vec<Value> {
    if egress.web_read {
        return vec![json!({"matchPattern": "*"})];
    }
    egress
        .intercepted_hosts
        .iter()
        .chain(&egress.direct_hosts)
        .chain(&egress.linked_hosts)
        .map(|h| fqdn_selector(h))
        .chain([json!({"matchPattern": format!("**.{cluster_domain}")})])
        .collect()
}

/// Marks a session's policy as a release's fence rather than what `apply` makes.
const FENCE_LABEL: &str = "sloppod.dev/fence";

/// A stopping session's fence: no egress but to the runtime, so the supervisor's last messages on the link it has
/// open (the checkout report, the transcript's tail) still arrive; and no listener to redirect to. No DNS: the
/// runtime refuses a stopping session's new link anyway.
fn fence_policy(
    session_id: &str,
    pod_labels: &BTreeMap<String, String>,
    runtime_labels: &[(String, String)],
    runtime_port: u16,
) -> Value {
    let rules = vec![runtime_rule(runtime_labels, runtime_port)];
    let mut policy = session_policy(session_id, pod_labels, "egress", rules);
    policy["metadata"]["labels"][FENCE_LABEL] = json!("true");
    policy
}

/// A delete's outcome: done, or already gone.
fn gone_or_deleted<T>(result: kube::Result<T>) -> Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
        Err(e) => Err(err(e)),
    }
}

/// Reaching the runtime: the supervisor's link and the streams it dials back.
fn runtime_rule(runtime_labels: &[(String, String)], runtime_port: u16) -> Value {
    let runtime: serde_json::Map<String, Value> = runtime_labels
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    json!({
        "toEndpoints": [{"matchLabels": runtime}],
        "toPorts": [{"ports": [{"port": runtime_port.to_string(), "protocol": "TCP"}]}],
    })
}

impl Cilium {
    /// Applies the session's policy, and says its uid.
    async fn patch_policy(&self, session_id: &str, policy: Value) -> Result<Option<String>> {
        let applied = self
            .policies
            .patch(
                &policy_name(session_id),
                &PatchParams::apply("sloppod").force(),
                &Patch::Apply(&policy),
            )
            .await
            .map_err(err)?;
        Ok(applied.metadata.uid)
    }

    async fn patch_listener(&self, session_id: &str, config: &Value) -> Result<()> {
        self.envoy_configs
            .patch(
                &listener_name(session_id),
                &PatchParams::apply("sloppod").force(),
                &Patch::Apply(config),
            )
            .await
            .map_err(err)?;
        Ok(())
    }
}

/// A policy rule's redirect to the session's listener.
fn redirect(session_id: &str) -> Value {
    json!({
        "envoyConfig": {"kind": "CiliumEnvoyConfig", "name": listener_name(session_id)},
        "name": listener_name(session_id),
    })
}

/// The egress canary's pseudo-session (`docs/deploy.md`, "Rolling back"): a session's listener and policy, written with
/// the shared config, for the chart's Helm test to send a request through. The authorizer answers every request on it
/// with a fixed refusal, so a test that gets the authorizer's answer back knows Envoy reached the authorizer; Envoy's
/// own 503, or no answer, means sessions' egress is down.
pub const CANARY: &str = "canary";

/// The label the canary's pods carry, which its policy selects: the chart's Helm test pod.
pub const CANARY_LABEL: &str = "sloppod.dev/egress-canary";

/// Where the canary's request goes: an address in TEST-NET-1, which nothing routes. The listener takes the connection
/// before it leaves the node, so nothing needs to be there.
pub const CANARY_ADDRESS: &str = "192.0.2.1";

/// The canary's listener: a session's, on plain HTTP, so the test needs no CA.
fn canary_config(namespace: &str) -> Value {
    let manager = connection_manager(namespace, CANARY, false);
    listener_config(
        CANARY,
        json!({CANARY_LABEL: "true"}),
        vec![chain(manager, None, None)],
        None,
    )
}

/// The canary's policy: a session's, whose only way out is port 80 of [`CANARY_ADDRESS`], redirected to its listener.
fn canary_policy() -> Value {
    let pod = BTreeMap::from([(CANARY_LABEL.to_owned(), "true".to_owned())]);
    let rules = vec![json!({
        "toCIDR": [format!("{CANARY_ADDRESS}/32")],
        "toPorts": [{
            "ports": [{"port": "80", "protocol": "TCP"}],
            "listener": redirect(CANARY),
        }],
    })];
    let mut policy = session_policy(CANARY, &pod, "egress", rules);
    // Not a session's: reconcile and `in_force` go by this label.
    policy["metadata"]["labels"] = json!({CANARY_LABEL: "true"});
    policy
}

impl Cilium {
    /// Writes the canary's listener, then its policy.
    pub async fn install_canary(&self) -> anyhow::Result<()> {
        self.patch_listener(CANARY, &canary_config(&self.namespace))
            .await?;
        self.patch_policy(CANARY, canary_policy()).await?;
        Ok(())
    }
}

/// A session's CiliumNetworkPolicy: the pod is denied all egress but what `rules` (under `key`) allow, and all
/// ingress.
fn session_policy(
    session_id: &str,
    pod_labels: &BTreeMap<String, String>,
    key: &str,
    rules: Vec<Value>,
) -> Value {
    let mut policy = json!({
        "apiVersion": "cilium.io/v2",
        "kind": "CiliumNetworkPolicy",
        "metadata": {"name": policy_name(session_id), "labels": {"sloppod.dev/session": session_id}},
        "spec": {
            "endpointSelector": {"matchLabels": pod_labels},
            "enableDefaultDeny": {"egress": true, "ingress": true},
            // With Cilium's `policyDenyResponse: icmp`, refused connections get a Destination Unreachable that
            // has to pass ingress policy; otherwise they still hang until the client times out.
            "ingress": [{
                "fromEntities": ["all"],
                "icmps": [{"fields": [
                    {"family": "IPv4", "type": "DestinationUnreachable"},
                    {"family": "IPv6", "type": "DestinationUnreachable"},
                ]}],
            }],
        },
    });
    policy["spec"][key] = Value::from(rules);
    policy
}

/// The network policy of a session's own namespace (ADR 13, 2026-12-22): ingress only from its own pods and the
/// session's pod, egress only to its own pods and cluster DNS for in-cluster names, which cluster DNS answers itself.
/// So a pod there reaches less than the session does: no runtime, no API server, no listener, nothing outside.
fn namespace_policy(
    sloppod_namespace: &str,
    namespace: &str,
    pod_labels: &BTreeMap<String, String>,
    cluster_domain: &str,
) -> Value {
    let mut session: serde_json::Map<String, Value> = pod_labels
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    session.insert(
        "k8s:io.kubernetes.pod.namespace".into(),
        json!(sloppod_namespace),
    );
    json!({
        "apiVersion": "cilium.io/v2",
        "kind": "CiliumNetworkPolicy",
        "metadata": {"name": NAMESPACE_POLICY, "namespace": namespace},
        "spec": {
            "endpointSelector": {},
            "enableDefaultDeny": {"egress": true, "ingress": true},
            "ingress": [
                {"fromEndpoints": [{}]},
                {"fromEndpoints": [{"matchLabels": session}]},
                {
                    "fromEntities": ["all"],
                    "icmps": [{"fields": [
                        {"family": "IPv4", "type": "DestinationUnreachable"},
                        {"family": "IPv6", "type": "DestinationUnreachable"},
                    ]}],
                },
            ],
            "egress": [
                {"toEndpoints": [{}]},
                {
                    "toEndpoints": [{"matchLabels": {"k8s:io.kubernetes.pod.namespace": "kube-system", "k8s-app": "kube-dns"}}],
                    "toPorts": [{
                        "ports": [{"port": "53", "protocol": "ANY"}],
                        "rules": {"dns": [{"matchPattern": format!("**.{cluster_domain}")}]},
                    }],
                },
            ],
        },
    })
}

/// The name of a session namespace's policy.
const NAMESPACE_POLICY: &str = "sloppod";

#[async_trait]
impl Enforcer for Cilium {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("enforcer-cilium")
    }

    async fn apply(&self, egress: &EgressSpec) -> Result<()> {
        // The shared certificate covers the policies' hosts and the deployment's direct hosts, but not those of links
        // the user sent (#507), nor a session's own direct hosts.
        let hosts = [
            egress.intercepted_hosts.as_slice(),
            &egress.direct_hosts,
            &egress.linked_hosts,
        ]
        .concat();
        let own = if self.shared_covers(&hosts) {
            None
        } else {
            let names = cert_names(hosts.iter());
            Some(self.ca.issue(&names).map_err(err)?)
        };
        let id = &egress.session_id;
        let config = session_config(&self.namespace, id, own);
        // Every apply names the owner, or applying drops it again.
        let owner = self
            .policies
            .get_opt(&policy_name(id))
            .await
            .map_err(err)?
            .and_then(|policy| policy.metadata.uid);
        let listener = |owner: Option<&str>| match owner {
            Some(uid) => owned_by_policy(config.clone(), id, uid),
            None => config.clone(),
        };
        // The listener first, so the policy that redirects to it never points at nothing.
        self.patch_listener(id, &listener(owner.as_deref())).await?;
        let kube = |owner: Option<&str>| {
            let ca = self.kube_ca.read().expect("kube CA lock").clone();
            let max_stream = self
                .kube_max_stream
                .load(std::sync::atomic::Ordering::Relaxed);
            let upstream = *self.kube_upstream.read().expect("kube upstream lock");
            let config = kube_config(
                &self.namespace,
                id,
                &egress.kube_epoch,
                &ca,
                max_stream,
                upstream,
            );
            match owner {
                Some(uid) => owned_by_policy(config, id, uid),
                None => config,
            }
        };
        if egress.kube {
            self.envoy_configs
                .patch(
                    &kube_listener_name(id, &egress.kube_epoch),
                    &PatchParams::apply("sloppod").force(),
                    &Patch::Apply(&kube(owner.as_deref())),
                )
                .await
                .map_err(err)?;
        }
        let mut rules = vec![runtime_rule(&self.runtime_labels, self.runtime_port)];
        rules.extend(egress_rules(egress, &self.cluster_domain));
        // Pods the deployment lets sessions reach besides the runtime's (an end-to-end test's fake host).
        for pod in &self.pods {
            rules.push(pod_rule(pod));
        }
        let applied = self
            .patch_policy(id, session_policy(id, &egress.pod_labels, "egress", rules))
            .await?;
        // A policy made just now, or made again, owns the listener from here on.
        if applied.is_some() && applied != owner {
            self.patch_listener(id, &listener(applied.as_deref()))
                .await?;
            if egress.kube {
                self.envoy_configs
                    .patch(
                        &kube_listener_name(id, &egress.kube_epoch),
                        &PatchParams::apply("sloppod").force(),
                        &Patch::Apply(&kube(applied.as_deref())),
                    )
                    .await
                    .map_err(err)?;
            }
        }
        // After the policy stopped redirecting to them: the session's kube listeners but the one for what it holds now.
        // A session with no epoch has had none since its access was last cut, which deleted them: nothing to look for.
        if egress.kube || !egress.kube_epoch.is_empty() {
            let keep = egress
                .kube
                .then(|| kube_listener_name(id, &egress.kube_epoch));
            self.delete_kube_but(id, keep.as_deref()).await?;
        }
        Ok(())
    }

    async fn release(&self, session_id: &str, pod_labels: &BTreeMap<String, String>) -> Result<()> {
        // The pod may run on for a while after it's told to stop, so it's fenced in before its listener goes. Its link
        // stays open: the supervisor reports as it stops, and the runtime is no way out.
        let fence = fence_policy(
            session_id,
            pod_labels,
            &self.runtime_labels,
            self.runtime_port,
        );
        self.patch_policy(session_id, fence).await?;
        self.delete_kube(session_id).await?;
        gone_or_deleted(
            self.envoy_configs
                .delete(&listener_name(session_id), &DeleteParams::default())
                .await,
        )
    }

    async fn remove(&self, session_id: &str) -> Result<()> {
        // The policy first, so nothing is redirected to a listener that's gone.
        gone_or_deleted(
            self.policies
                .delete(&policy_name(session_id), &DeleteParams::default())
                .await,
        )?;
        self.delete_kube(session_id).await?;
        gone_or_deleted(
            self.envoy_configs
                .delete(&listener_name(session_id), &DeleteParams::default())
                .await,
        )
    }

    async fn fence_namespace(
        &self,
        namespace: &str,
        pod_labels: &BTreeMap<String, String>,
    ) -> Result<()> {
        let policies = api(
            &self.client,
            namespace,
            "CiliumNetworkPolicy",
            "ciliumnetworkpolicies",
        );
        let policy = namespace_policy(&self.namespace, namespace, pod_labels, &self.cluster_domain);
        policies
            .patch(
                NAMESPACE_POLICY,
                &PatchParams::apply("sloppod").force(),
                &Patch::Apply(&policy),
            )
            .await
            .map_err(err)?;
        Ok(())
    }

    async fn cut_kube(&self, session_id: &str) -> Result<()> {
        // The redirect goes first, then the listener, as the spike did. Neither ends what's open (Envoy keeps the
        // connections a listener accepted): the streaming routes' `max_stream_duration` does (ADR 11).
        if let Some(policy) = self
            .policies
            .get_opt(&policy_name(session_id))
            .await
            .map_err(err)?
        {
            let egress = policy.data["spec"]["egress"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let kept: Vec<Value> = egress
                .iter()
                .filter(|rule| !is_kube_rule(rule))
                .cloned()
                .collect();
            if kept.len() != egress.len() {
                self.policies
                    .patch(
                        &policy_name(session_id),
                        &PatchParams::default(),
                        &Patch::Merge(&json!({"spec": {"egress": kept}})),
                    )
                    .await
                    .map_err(err)?;
                // For the agents to take the redirect away before the listener goes.
                tokio::time::sleep(KUBE_CUT_SETTLE).await;
            }
        }
        self.delete_kube(session_id).await
    }

    async fn in_force(&self) -> Result<Option<Vec<String>>> {
        let labelled = kube::api::ListParams::default().labels("sloppod.dev/session");
        let policies = self.policies.list(&labelled).await.map_err(err)?;
        let listeners: BTreeSet<String> = self
            .envoy_configs
            .list(&kube::api::ListParams::default())
            .await
            .map_err(err)?
            .items
            .iter()
            .filter(|config| config.metadata.deletion_timestamp.is_none())
            .filter_map(|config| {
                listener_session(config.metadata.name.as_deref()?).map(str::to_owned)
            })
            .collect();
        Ok(Some(
            policies
                .items
                .iter()
                .filter(|policy| enforces(policy))
                .filter_map(|policy| {
                    policy
                        .metadata
                        .labels
                        .as_ref()?
                        .get("sloppod.dev/session")
                        .cloned()
                })
                .filter(|session| listeners.contains(session))
                .collect(),
        ))
    }

    async fn sessions(&self) -> Result<Vec<String>> {
        let labelled = kube::api::ListParams::default().labels("sloppod.dev/session");
        let mut sessions: Vec<String> = self
            .policies
            .list(&labelled)
            .await
            .map_err(err)?
            .items
            .iter()
            .filter_map(|policy| {
                policy
                    .metadata
                    .labels
                    .as_ref()?
                    .get("sloppod.dev/session")
                    .cloned()
            })
            .collect();
        let configs = self
            .envoy_configs
            .list(&kube::api::ListParams::default())
            .await
            .map_err(err)?;
        sessions.extend(configs.items.iter().filter_map(|config| {
            listener_session(config.metadata.name.as_deref()?).map(str::to_owned)
        }));
        sessions.sort();
        sessions.dedup();
        Ok(sessions)
    }
}

/// The kube listeners' shared part (ADR 11, 2026-12-10): their certificate, for the `kubernetes` Service's names and
/// ClusterIP, in a CiliumEnvoyConfig of its own, so the web listener's shared config is left as it is.
const KUBE_SHARED: &str = "sloppod-kube";
const KUBE_CERT: &str = "sloppod-kube-cert";

/// The API server's paths that open a stream which runs as long as its client wants: `exec`, `attach`, port-forward and
/// proxying, to pods, services and nodes, and the legacy `watch/` and `proxy/` paths. Envoy matches the path without
/// its query. Each is a route of its own: Envoy refuses a regex past RE2's program size of 100, and the whole
/// listener with it.
const STREAMING_PATHS: [&str; 2] = [
    "^/api/v1/(namespaces/[^/]+/)?(pods|services|nodes)/[^/]+/(exec|attach|portforward|proxy)(/.*)?$",
    "^/(api/[^/]+|apis/[^/]+/[^/]+)/(watch|proxy)/.*$",
];

/// The name the API server's certificate is checked for, and the SNI it's sent.
const KUBE_SERVER_NAME: &str = "kubernetes.default.svc";

/// The API server's ports a session's policy redirects to its kube listener: the `kubernetes` Service's, and the
/// endpoints' on most clusters. A connection to a node's own address lands on the listener too.
const KUBE_PORTS: [&str; 2] = ["443", "6443"];

/// A session's kube listener, and the CiliumEnvoyConfig it's alone in, for its access as of `epoch`.
pub fn kube_listener_name(session_id: &str, epoch: &str) -> String {
    if epoch.is_empty() {
        format!("sloppod-kube-{session_id}")
    } else {
        format!("sloppod-kube-{session_id}-{epoch}")
    }
}

/// The names (and address) the kube listener's certificate covers: how a client in the pod reaches the API server.
pub fn kube_hosts(cluster_ip: &str, cluster_domain: &str) -> Vec<String> {
    let mut hosts: Vec<String> = ["kubernetes", "kubernetes.default", KUBE_SERVER_NAME]
        .into_iter()
        .map(str::to_owned)
        .collect();
    hosts.push(format!("{KUBE_SERVER_NAME}.{cluster_domain}"));
    if !cluster_ip.is_empty() {
        hosts.push(cluster_ip.to_owned());
    }
    hosts
}

/// The kube listener's connection manager: a session's, but carrying `exec`'s and `port-forward`'s upgrades, idle for
/// up to an hour (past the API server's own watch timeout, so it's what ends a watch), with no request body for the
/// authorizer, to the API server's upstream, and naming the session's kube listener to the authorizer.
fn kube_connection_manager(
    namespace: &str,
    session_id: &str,
    name: &str,
    max_stream: u32,
) -> Value {
    let mut manager = connection_manager(namespace, session_id, false);
    manager["stat_prefix"] = json!(name);
    manager["stream_idle_timeout"] = json!("3600s");
    manager["upgrade_configs"] =
        json!([{"upgrade_type": "websocket"}, {"upgrade_type": "spdy/3.1"}]);
    manager["route_config"]["name"] = json!(name);
    let host = &mut manager["route_config"]["virtual_hosts"][0];
    host["routes"][0]["route"]["cluster"] = json!(format!("{namespace}/{name}/{name}-upstream"));
    // Streams end by `max_stream`, so one opened under a grant revoked since can't outlast it by more; reopened, it's
    // checked again. Envoy keeps the connections a listener accepted when the listener goes, so deleting it doesn't
    // end them (CI on #898).
    let any = host["routes"][0].clone();
    let mut streaming = any["route"].clone();
    streaming["max_stream_duration"] = json!({"max_stream_duration": format!("{max_stream}s")});
    let mut routes: Vec<Value> = STREAMING_PATHS
        .iter()
        .map(|regex| json!({"match": {"safe_regex": {"regex": regex}}, "route": streaming}))
        .collect();
    for param in ["watch", "follow"] {
        routes.push(json!({"match": {"prefix": "/", "query_parameters": [{"name": param, "present_match": true}]}, "route": streaming}));
    }
    routes.push(any);
    host["routes"] = Value::Array(routes);
    host["typed_per_filter_config"]["envoy.filters.http.ext_authz"]["check_settings"]["context_extensions"]
        ["kube"] = json!("true");
    if let Some(filter) = manager["http_filters"][0]["typed_config"].as_object_mut() {
        filter.remove("with_request_body");
    }
    manager
}

/// A session's kube listener and its upstream, which re-originates TLS to the API server checked against `cluster_ca`,
/// in a CiliumEnvoyConfig of their own, apart from its web listener (ADR 11), with its streams ending by `max_stream`
/// seconds. The upstream is `upstream_address` where it's set, else where each connection was headed.
fn kube_config(
    namespace: &str,
    session_id: &str,
    epoch: &str,
    cluster_ca: &str,
    max_stream: u32,
    upstream_address: Option<std::net::SocketAddr>,
) -> Value {
    let name = kube_listener_name(session_id, epoch);
    let upstream = format!("{name}-upstream");
    json!({
        "apiVersion": "cilium.io/v2",
        "kind": "CiliumEnvoyConfig",
        "metadata": {
            "name": name,
            "labels": {"sloppod.dev/session": session_id, "sloppod.dev/kube": "true"},
            "annotations": {"cec.cilium.io/use-original-source-address": "false"},
        },
        "spec": {"resources": [{
            "@type": "type.googleapis.com/envoy.config.listener.v3.Listener",
            "name": name,
            "filter_chains": [{
                "filters": [{
                    "name": "envoy.filters.network.http_connection_manager",
                    "typed_config": kube_connection_manager(namespace, session_id, &name, max_stream),
                }],
                "transport_socket": {
                    "name": "envoy.transport_sockets.tls",
                    "typed_config": {
                        "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.DownstreamTlsContext",
                        "common_tls_context": {
                            "alpn_protocols": ["http/1.1"],
                            "tls_certificate_sds_secret_configs": [{"name": format!("{namespace}/{KUBE_SHARED}/{KUBE_CERT}")}],
                        },
                    },
                },
            }],
        }, kube_upstream(&upstream, cluster_ca, upstream_address)]},
    })
}

/// The kube listeners' shared config: their certificate (cert, key PEM).
fn kube_shared_config(cert: &str, key: &str) -> Value {
    let mut secret = certificate_secret(cert, key);
    secret["name"] = json!(KUBE_CERT);
    json!({
        "apiVersion": "cilium.io/v2",
        "kind": "CiliumEnvoyConfig",
        "metadata": {
            "name": KUBE_SHARED,
            "annotations": {"cec.cilium.io/use-original-source-address": "false"},
        },
        "spec": {"resources": [secret]},
    })
}

/// TLS parameters for every upstream connection Envoy originates. Envoy before 1.40 stops at TLS 1.2 and offers only
/// X25519 and P-256, which a TLS 1.3-only server (an API server with `--tls-min-version=VersionTLS13`) or a TLS 1.2
/// server with a P-384 certificate (aur.archlinux.org) refuses.
fn upstream_tls_params() -> Value {
    json!({
        "tls_maximum_protocol_version": "TLSv1_3",
        "ecdh_curves": ["X25519", "P-256", "P-384"],
    })
}

/// A kube listener's upstream, `name`: the API server, with TLS re-originated and checked against `cluster_ca` (PEM),
/// at `address` or else where each connection was headed.
fn kube_upstream(name: &str, cluster_ca: &str, address: Option<std::net::SocketAddr>) -> Value {
    let mut cluster = json!(
            {
                "@type": "type.googleapis.com/envoy.config.cluster.v3.Cluster",
                "name": name,
                "type": "ORIGINAL_DST",
                "connect_timeout": "10s",
                "lb_policy": "CLUSTER_PROVIDED",
                "typed_extension_protocol_options": {
                    "envoy.extensions.upstreams.http.v3.HttpProtocolOptions": {
                        "@type": "type.googleapis.com/envoy.extensions.upstreams.http.v3.HttpProtocolOptions",
                        "explicit_http_config": {"http_protocol_options": {}},
                    },
                },
                "transport_socket": {
                    "name": "envoy.transport_sockets.tls",
                    "typed_config": {
                        "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.UpstreamTlsContext",
                        "sni": KUBE_SERVER_NAME,
                        "common_tls_context": {
                            "validation_context": {
                                "trusted_ca": {"inline_string": cluster_ca},
                                "match_typed_subject_alt_names": [
                                    {"san_type": "DNS", "matcher": {"exact": KUBE_SERVER_NAME}},
                                ],
                            },
                            "tls_params": upstream_tls_params(),
                        },
                    },
                },
            }
    );
    if let Some(address) = address {
        cluster["type"] = json!("STATIC");
        cluster["lb_policy"] = json!("ROUND_ROBIN");
        cluster["load_assignment"] = json!({
            "cluster_name": name,
            "endpoints": [{"lb_endpoints": [{"endpoint": {"address": {"socket_address": {
                "address": address.ip().to_string(),
                "port_value": address.port(),
            }}}}]}],
        });
    }
    cluster
}

/// A session's policy rule sending the API server to its kube listener.
fn kube_rule(session_id: &str, epoch: &str) -> Value {
    let name = kube_listener_name(session_id, epoch);
    let ports: Vec<Value> = KUBE_PORTS
        .iter()
        .map(|port| json!({"port": port, "protocol": "TCP"}))
        .collect();
    json!({
        "toEntities": ["kube-apiserver"],
        "toPorts": [{
            "ports": ports,
            "listener": {
                "envoyConfig": {"kind": "CiliumEnvoyConfig", "name": name},
                "name": name,
            },
        }],
    })
}

/// How long a cut waits between taking a session's kube redirect away and deleting its listener.
const KUBE_CUT_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a policy's egress rule is a session's redirect to its kube listener ([`kube_rule`]).
fn is_kube_rule(rule: &Value) -> bool {
    rule["toEntities"]
        .as_array()
        .is_some_and(|e| e.iter().any(|e| e == "kube-apiserver"))
}

impl Cilium {
    /// Sets the cluster's CA, which each kube listener's upstream checks the API server against.
    pub fn set_kube_ca(&self, cluster_ca: &str) {
        *self.kube_ca.write().expect("kube CA lock") = cluster_ca.to_owned();
    }

    /// Sets the longest a stream to the API server stays open, in seconds.
    pub fn set_kube_max_stream(&self, seconds: u32) {
        self.kube_max_stream
            .store(seconds, std::sync::atomic::Ordering::Relaxed);
    }

    /// Sets where the kube listeners send the API server's traffic; `None`, where each connection was headed.
    pub fn set_kube_upstream(&self, address: Option<std::net::SocketAddr>) {
        *self.kube_upstream.write().expect("kube upstream lock") = address;
    }

    /// Writes the kube listeners' shared config, with a certificate for `hosts` ([`kube_hosts`]).
    pub async fn install_kube(&self, hosts: &[String]) -> anyhow::Result<()> {
        let (cert, key) = self.ca.issue(hosts)?;
        self.envoy_configs
            .patch(
                KUBE_SHARED,
                &PatchParams::apply("sloppod").force(),
                &Patch::Apply(&kube_shared_config(&cert, &key)),
            )
            .await?;
        Ok(())
    }

    async fn delete_kube(&self, session_id: &str) -> Result<()> {
        self.delete_kube_but(session_id, None).await
    }

    /// Deletes the session's kube listeners, but `keep`, found by their labels.
    async fn delete_kube_but(&self, session_id: &str, keep: Option<&str>) -> Result<()> {
        let labelled = kube::api::ListParams::default().labels(&format!(
            "sloppod.dev/session={session_id},sloppod.dev/kube=true"
        ));
        for config in self.envoy_configs.list(&labelled).await.map_err(err)?.items {
            let Some(name) = config.metadata.name else {
                continue;
            };
            if Some(name.as_str()) != keep {
                gone_or_deleted(
                    self.envoy_configs
                        .delete(&name, &DeleteParams::default())
                        .await,
                )?;
            }
        }
        Ok(())
    }
}

/// Whether a session's policy is the one `apply` makes, not a release's fence, and isn't being deleted. Fences made
/// before they let the link through denied all egress (`egressDeny`) instead of carrying the label.
fn enforces(policy: &DynamicObject) -> bool {
    let fenced = policy
        .metadata
        .labels
        .as_ref()
        .is_some_and(|labels| labels.contains_key(FENCE_LABEL));
    policy.metadata.deletion_timestamp.is_none()
        && !fenced
        && policy.data["spec"].get("egressDeny").is_none()
}

/// The session a CiliumEnvoyConfig is the listener of, by its name; not the shared one.
fn listener_session(name: &str) -> Option<&str> {
    name.strip_prefix("sloppod-egress-")
        .filter(|rest| rest.parse::<uuid::Uuid>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_names_and_patterns() {
        assert_eq!(
            fqdn_selector("crates.io"),
            json!({"matchName": "crates.io"})
        );
        assert_eq!(
            fqdn_selector("productionresultssa*.blob.core.windows.net"),
            json!({"matchPattern": "productionresultssa*.blob.core.windows.net"})
        );
    }

    #[test]
    fn a_reachable_pod_is_selected_by_identity_on_its_port() {
        let pod = Pod {
            namespace: "slop".into(),
            labels: BTreeMap::from([("app".into(), "mock".into())]),
            port: 8000,
        };
        assert_eq!(
            pod_rule(&pod),
            json!({
                "toEndpoints": [{"matchLabels": {
                    "app": "mock",
                    "k8s:io.kubernetes.pod.namespace": "slop",
                }}],
                "toPorts": [{"ports": [{"port": "8000", "protocol": "TCP"}]}],
            })
        );
        // Read the way the runtime's setting gives it.
        let read: Pod = serde_json::from_str(
            r#"{"namespace": "slop", "labels": {"app": "mock"}, "port": 8000}"#,
        )
        .unwrap();
        assert_eq!(read, pod);
    }

    #[test]
    fn a_pod_that_names_nothing_is_refused() {
        let named = |labels: &str, port: u16| -> Pod {
            serde_json::from_str(&format!(
                r#"{{"namespace": "slop", "labels": {labels}, "port": {port}}}"#
            ))
            .unwrap()
        };
        assert_eq!(named(r#"{"app": "mock"}"#, 8000).refusal(), None);
        // An empty map would select every pod of the namespace, and port 0 is every port.
        assert!(named("{}", 8000).refusal().is_some());
        assert!(named(r#"{"app": "mock"}"#, 0).refusal().is_some());
        // The namespace's own label names no pod in it.
        assert!(
            named(r#"{"k8s:io.kubernetes.pod.namespace": "slop"}"#, 8000)
                .refusal()
                .is_some()
        );
        // A label map that isn't there, or a field that isn't one, doesn't read at all.
        assert!(serde_json::from_str::<Pod>(r#"{"namespace": "slop", "port": 8000}"#).is_err());
        assert!(
            serde_json::from_str::<Pod>(
                r#"{"namespace": "slop", "label": {"app": "mock"}, "port": 8000}"#
            )
            .is_err()
        );
    }

    fn spec(web_read: bool) -> EgressSpec {
        EgressSpec {
            session_id: "s".into(),
            pod_labels: Default::default(),
            intercepted_hosts: vec!["api.anthropic.com".into()],
            direct_hosts: vec!["crates.io".into()],
            linked_hosts: vec!["example.com".into()],
            kube: false,
            kube_epoch: String::new(),
            web_read,
            workload_namespace: None,
        }
    }

    #[test]
    fn a_session_s_namespace_is_reached_only_by_it_and_reaches_only_itself() {
        let mut egress = spec(false);
        assert!(
            !egress_rules(&egress, "cluster.local")
                .iter()
                .any(|r| r.to_string().contains("sloppod-s-"))
        );
        egress.workload_namespace = Some("sloppod-s-s".into());
        assert!(egress_rules(&egress, "cluster.local").contains(&json!(
            {"toEndpoints": [{"matchLabels": {"k8s:io.kubernetes.pod.namespace": "sloppod-s-s"}}]}
        )));
        let labels = BTreeMap::from([("sloppod.dev/session".to_owned(), "s".to_owned())]);
        let policy = namespace_policy("sloppod", "sloppod-s-s", &labels, "cluster.local");
        assert_eq!(policy["metadata"]["namespace"], "sloppod-s-s");
        assert_eq!(
            policy["spec"]["ingress"][1],
            json!({"fromEndpoints": [{"matchLabels": {"sloppod.dev/session": "s", "k8s:io.kubernetes.pod.namespace": "sloppod"}}]})
        );
        let egress = policy["spec"]["egress"].as_array().unwrap();
        assert_eq!(egress.len(), 2);
        assert_eq!(egress[0], json!({"toEndpoints": [{}]}));
        assert_eq!(
            egress[1]["toPorts"][0]["rules"]["dns"],
            json!([{"matchPattern": "**.cluster.local"}])
        );
    }

    #[test]
    fn resolves_only_reachable_and_cluster_names() {
        assert_eq!(
            dns_rules(&spec(false), "cluster.local"),
            vec![
                json!({"matchName": "api.anthropic.com"}),
                json!({"matchName": "crates.io"}),
                json!({"matchName": "example.com"}),
                json!({"matchPattern": "**.cluster.local"}),
            ]
        );
        // With web:read, any name.
        assert_eq!(
            dns_rules(&spec(true), "cluster.local"),
            vec![json!({"matchPattern": "*"})]
        );
    }

    /// Port 443 of every host goes through the listener, direct hosts too: the pod's proxy sends them plain HTTP.
    /// Port 80 of direct hosts goes straight out, unless `web:read` sends all of port 80 through the listener.
    #[test]
    fn every_host_s_port_443_goes_through_the_listener() {
        let listener = json!({
            "envoyConfig": {"kind": "CiliumEnvoyConfig", "name": "sloppod-egress-s"},
            "name": "sloppod-egress-s",
        });
        let tcp = |port: &str| json!({"port": port, "protocol": "TCP"});
        let rules = egress_rules(&spec(false), "cluster.local");
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules[1],
            json!({
                "toFQDNs": [
                    {"matchName": "api.anthropic.com"},
                    {"matchName": "crates.io"},
                    {"matchName": "example.com"},
                ],
                "toPorts": [{"ports": [tcp("443")], "listener": listener}],
            })
        );
        assert_eq!(
            rules[2],
            json!({"toFQDNs": [{"matchName": "crates.io"}], "toPorts": [{"ports": [tcp("80")]}]})
        );
        let rules = egress_rules(&spec(true), "cluster.local");
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules[2],
            json!({
                "toEntities": ["world"],
                "toPorts": [{"ports": [tcp("443"), tcp("80")], "listener": listener}],
            })
        );
        assert!(!rules.iter().any(|rule| {
            rule.get("listener").is_none()
                && rule["toPorts"][0]["ports"]
                    .as_array()
                    .is_some_and(|ports| ports.contains(&tcp("80")))
                && rule.get("toFQDNs").is_some()
        }));
    }

    #[test]
    fn a_certificate_names_a_pattern_by_its_parent_s_wildcard() {
        assert_eq!(cert_name("Crates.io").as_deref(), Some("crates.io"));
        assert_eq!(
            cert_name("productionresultssa*.blob.core.windows.net").as_deref(),
            Some("*.blob.core.windows.net")
        );
        assert_eq!(cert_name("**.github.io").as_deref(), Some("*.github.io"));
        assert_eq!(cert_name("*.io"), None);
        assert_eq!(cert_name("a.*.example.com"), None);
        assert_eq!(
            cert_names(["b.io".to_owned(), "a.io".to_owned(), "B.io".to_owned()].iter()),
            ["a.io", "b.io"]
        );
    }

    fn manager(config: &Value, chain: usize) -> &Value {
        &config["spec"]["resources"][0]["filter_chains"][chain]["filters"][0]["typed_config"]
    }

    fn extensions(manager: &Value) -> &Value {
        &manager["route_config"]["virtual_hosts"][0]["typed_per_filter_config"]["envoy.filters.http.ext_authz"]
            ["check_settings"]["context_extensions"]
    }

    #[test]
    fn a_session_listener_names_its_session_and_uses_the_shared_parts() {
        let config = session_config("slop", "s1", None);
        assert_eq!(config["metadata"]["name"], "sloppod-egress-s1");
        let listener = &config["spec"]["resources"][0];
        assert_eq!(
            listener["listener_filters"][0]["name"],
            "envoy.filters.listener.tls_inspector"
        );
        let chains = listener["filter_chains"].as_array().unwrap();
        assert_eq!(chains.len(), 3);
        // Plain HTTP from the pod's proxy on 443, sent on over TLS; plain HTTP on 80, sent on as it came and marked;
        // and TLS from clients that ignore the proxy.
        assert_eq!(
            chains[0]["filter_chain_match"],
            json!({"destination_port": 443, "transport_protocol": "raw_buffer"})
        );
        assert!(chains[0].get("transport_socket").is_none());
        assert_eq!(
            chains[1]["filter_chain_match"],
            json!({"destination_port": 80, "transport_protocol": "raw_buffer"})
        );
        assert!(chains[1].get("transport_socket").is_none());
        assert_eq!(
            chains[2]["filter_chain_match"],
            json!({"destination_port": 443, "transport_protocol": "tls"})
        );
        assert_eq!(
            chains[2]["transport_socket"]["typed_config"]["common_tls_context"]["tls_certificate_sds_secret_configs"]
                [0]["name"],
            "slop/sloppod-egress/sloppod-egress-cert"
        );
        for (chain, upstream, marked) in [
            (
                0,
                "slop/sloppod-egress/sloppod-upstream",
                json!({"session": "s1"}),
            ),
            (
                1,
                "slop/sloppod-egress/sloppod-upstream-plain",
                json!({"session": "s1", "plain": "true"}),
            ),
            (
                2,
                "slop/sloppod-egress/sloppod-upstream",
                json!({"session": "s1"}),
            ),
        ] {
            let manager = manager(&config, chain);
            assert_eq!(manager["normalize_path"], true);
            assert_eq!(manager["merge_slashes"], true);
            assert_eq!(
                manager["route_config"]["virtual_hosts"][0]["routes"][0]["route"]["cluster"],
                upstream
            );
            assert_eq!(extensions(manager), &marked);
            assert_eq!(
                manager["http_filters"][0]["typed_config"]["grpc_service"]["envoy_grpc"]["cluster_name"],
                "slop/sloppod-egress/sloppod-authz"
            );
            let logger = &manager["access_log"][0]["typed_config"]["common_config"];
            assert_eq!(
                logger["grpc_service"]["envoy_grpc"],
                json!({"cluster_name": "slop/sloppod-egress/sloppod-authz", "authority": "sloppod-authz"})
            );
            assert_eq!(logger["log_name"], "sloppod-egress");
        }
        assert_ne!(
            manager(&config, 0)["route_config"]["name"],
            manager(&config, 1)["route_config"]["name"]
        );
    }

    /// The canary's listener is a session's plain chain from the pod's proxy: what breaks between Envoy and the
    /// authorizer breaks for both.
    #[test]
    fn the_canary_listener_is_a_session_s_on_plain_http() {
        let canary = canary_config("slop");
        let session = session_config("slop", CANARY, None);
        let chain = &canary["spec"]["resources"][0]["filter_chains"][0];
        assert!(chain.get("transport_socket").is_none());
        assert!(chain.get("filter_chain_match").is_none());
        assert_eq!(
            chain["filters"],
            session["spec"]["resources"][0]["filter_chains"][0]["filters"]
        );
        assert_eq!(canary["metadata"]["labels"], json!({CANARY_LABEL: "true"}));
        assert_eq!(extensions(manager(&canary, 0))["session"], "canary");
    }

    /// Only the canary's own pods are selected, and only port 80 of an unrouted address goes out, through its listener.
    /// It isn't labelled as a session's, so reconcile leaves it alone.
    #[test]
    fn the_canary_policy_lets_out_only_port_80_through_its_listener() {
        let policy = canary_policy();
        assert_eq!(policy["metadata"]["name"], "sloppod-session-canary");
        assert_eq!(
            policy["metadata"]["labels"],
            json!({"sloppod.dev/egress-canary": "true"})
        );
        assert_eq!(
            policy["spec"]["endpointSelector"],
            json!({"matchLabels": {"sloppod.dev/egress-canary": "true"}})
        );
        assert_eq!(
            policy["spec"]["enableDefaultDeny"],
            json!({"egress": true, "ingress": true})
        );
        assert_eq!(
            policy["spec"]["egress"],
            json!([{
                "toCIDR": ["192.0.2.1/32"],
                "toPorts": [{
                    "ports": [{"port": "80", "protocol": "TCP"}],
                    "listener": {
                        "envoyConfig": {"kind": "CiliumEnvoyConfig", "name": "sloppod-egress-canary"},
                        "name": "sloppod-egress-canary",
                    },
                }],
            }])
        );
        assert_eq!(listener_session("sloppod-egress-canary"), None);
    }

    #[test]
    fn an_authorizer_that_cant_be_asked_is_a_503_that_says_so() {
        let config = session_config("slop", "s1", None);
        let manager =
            &config["spec"]["resources"][0]["filter_chains"][0]["filters"][0]["typed_config"];
        let authz = &manager["http_filters"][0]["typed_config"];
        assert_eq!(authz["failure_mode_allow"], false);
        assert_eq!(authz["status_on_error"]["code"], AUTHZ_UNAVAILABLE);
        let mapper = &manager["local_reply_config"]["mappers"][0];
        let filters = &mapper["filter"]["and_filter"]["filters"];
        assert_eq!(filters[0]["response_flag_filter"]["flags"], json!(["UAEX"]));
        assert_eq!(
            filters[1]["status_code_filter"]["comparison"]["value"]["default_value"],
            AUTHZ_UNAVAILABLE
        );
        assert_eq!(mapper["status_code"], 503);
        assert!(
            mapper["body"]["inline_string"]
                .as_str()
                .unwrap()
                .contains("sloppod's egress authorizer")
        );
    }

    #[test]
    fn a_session_with_links_terminates_tls_with_its_own_certificate() {
        let config = session_config("slop", "s1", Some(("cert".into(), "key".into())));
        let resources = config["spec"]["resources"].as_array().unwrap();
        assert_eq!(
            resources[0]["filter_chains"][2]["transport_socket"]["typed_config"]["common_tls_context"]
                ["tls_certificate_sds_secret_configs"][0]["name"],
            "slop/sloppod-egress-s1/sloppod-egress-cert"
        );
        assert_eq!(resources[1]["name"], "sloppod-egress-cert");
        assert_eq!(
            resources[1]["tls_certificate"]["certificate_chain"]["inline_string"],
            "cert"
        );
    }

    fn fence(session_id: &str) -> Value {
        let labels = BTreeMap::from([("sloppod.dev/session".to_owned(), session_id.to_owned())]);
        let runtime = [("app.kubernetes.io/name".to_owned(), "sloppod".to_owned())];
        fence_policy(session_id, &labels, &runtime, 8080)
    }

    #[test]
    fn a_released_session_reaches_only_the_runtime() {
        let policy = fence("s1");
        let spec = &policy["spec"];
        assert_eq!(policy["metadata"]["name"], policy_name("s1"));
        assert_eq!(
            spec["endpointSelector"]["matchLabels"]["sloppod.dev/session"],
            "s1"
        );
        assert_eq!(spec["enableDefaultDeny"]["egress"], true);
        // Its supervisor's link stays open, so its last report as it stops arrives.
        assert_eq!(
            spec["egress"],
            json!([
                {
                    "toEndpoints": [{"matchLabels": {"app.kubernetes.io/name": "sloppod"}}],
                    "toPorts": [{"ports": [{"port": "8080", "protocol": "TCP"}]}],
                },
            ])
        );
        // Nothing else, and no listener left to redirect to.
        assert!(!policy.to_string().contains("listener"));
        assert!(!policy.to_string().contains("toFQDNs"));
    }

    #[test]
    fn only_an_applied_policy_counts_as_in_force() {
        let labels = BTreeMap::from([("sloppod.dev/session".to_owned(), "s1".to_owned())]);
        let object = |policy: Value| serde_json::from_value::<DynamicObject>(policy).unwrap();
        let applied = session_policy("s1", &labels, "egress", vec![]);
        // As fences were before they let the link through.
        let old_fence = session_policy(
            "s1",
            &labels,
            "egressDeny",
            vec![json!({"toEntities": ["all"]})],
        );
        assert!(enforces(&object(applied.clone())));
        assert!(!enforces(&object(fence("s1"))));
        assert!(!enforces(&object(old_fence)));
        let mut deleting = applied;
        deleting["metadata"]["deletionTimestamp"] = json!("2026-12-08T16:00:00Z");
        assert!(!enforces(&object(deleting)));
    }

    #[test]
    fn a_session_listener_is_owned_by_its_policy() {
        let config = owned_by_policy(session_config("slop", "s1", None), "s1", "uid-1");
        assert_eq!(
            config["metadata"]["ownerReferences"],
            json!([{
                "apiVersion": "cilium.io/v2",
                "kind": "CiliumNetworkPolicy",
                "name": policy_name("s1"),
                "uid": "uid-1",
            }])
        );
        assert_eq!(config["metadata"]["name"], listener_name("s1"));
    }

    #[test]
    fn the_shared_config_has_no_listener_of_its_own() {
        let config = shared_config("slop", "cert", "key", &authz(), "/ca.crt");
        let resources = config["spec"]["resources"].as_array().unwrap();
        assert!(
            resources
                .iter()
                .all(|r| !r["@type"].as_str().unwrap().ends_with(".Listener"))
        );
        assert!(resources.iter().any(|r| r["name"] == "sloppod-egress-cert"));
    }

    fn authz() -> Authz {
        Authz {
            service: "sloppod-authz".into(),
            port: 9001,
        }
    }

    #[test]
    fn envoy_reaches_every_replica_s_authorizer_through_its_service_s_endpoints() {
        let config = shared_config("slop", "cert", "key", &authz(), "/ca.crt");
        assert_eq!(
            config["spec"]["backendServices"],
            json!([{"name": "sloppod-authz", "namespace": "slop", "number": ["9001"]}])
        );
        let cluster = config["spec"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "sloppod-authz")
            .unwrap();
        assert_eq!(cluster["type"], "EDS");
        // The name Cilium gives the Service port's endpoints.
        assert_eq!(
            cluster["eds_cluster_config"]["service_name"],
            "slop/sloppod-authz:9001"
        );
        assert!(cluster.get("load_assignment").is_none());
    }

    #[test]
    fn upstream_connections_never_resume_tls_sessions() {
        let config = shared_config("slop", "cert", "key", &authz(), "/ca.crt");
        let upstream = config["spec"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "sloppod-upstream")
            .unwrap();
        assert_eq!(
            upstream["transport_socket"]["typed_config"]["max_session_keys"],
            0
        );
    }

    #[test]
    fn upstream_connections_reach_tls_1_3_and_p384_servers() {
        let config = shared_config("slop", "cert", "key", &authz(), "/ca.crt");
        let upstream = config["spec"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "sloppod-upstream")
            .unwrap();
        let params =
            &upstream["transport_socket"]["typed_config"]["common_tls_context"]["tls_params"];
        assert_eq!(params["tls_maximum_protocol_version"], "TLSv1_3");
        assert_eq!(params["ecdh_curves"], json!(["X25519", "P-256", "P-384"]));
    }

    #[test]
    fn a_kube_listener_carries_upgrades_to_the_api_server_and_names_itself() {
        let config = kube_config("slop", "s1", "e1", "CA", 600, None);
        assert_eq!(config["metadata"]["name"], "sloppod-kube-s1-e1");
        assert_eq!(config["spec"]["resources"][0]["name"], "sloppod-kube-s1-e1");
        let chain = &config["spec"]["resources"][0]["filter_chains"][0];
        assert_eq!(
            chain["transport_socket"]["typed_config"]["common_tls_context"]["tls_certificate_sds_secret_configs"]
                [0]["name"],
            "slop/sloppod-kube/sloppod-kube-cert"
        );
        let manager = &chain["filters"][0]["typed_config"];
        assert_eq!(
            manager["upgrade_configs"],
            json!([{"upgrade_type": "websocket"}, {"upgrade_type": "spdy/3.1"}])
        );
        assert_eq!(manager["stream_idle_timeout"], "3600s");
        let host = &manager["route_config"]["virtual_hosts"][0];
        assert_eq!(
            host["routes"][0]["route"]["cluster"],
            "slop/sloppod-kube-s1-e1/sloppod-kube-s1-e1-upstream"
        );
        // Streams (exec, port-forward, watches, followed logs) end by the cap, so one opened under a grant since revoked doesn't
        // outlive it for long; plain requests don't carry it.
        let routes = host["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 5);
        for streaming in &routes[..4] {
            assert_eq!(
                streaming["route"]["max_stream_duration"]["max_stream_duration"],
                "600s"
            );
            assert_eq!(streaming["route"]["cluster"], routes[4]["route"]["cluster"]);
        }
        assert_eq!(routes[2]["match"]["query_parameters"][0]["name"], "watch");
        assert_eq!(routes[3]["match"]["query_parameters"][0]["name"], "follow");
        assert!(routes[4]["route"].get("max_stream_duration").is_none());
        assert_eq!(routes[4]["match"]["prefix"], "/");
        // RE2's program size can't be measured here; the longest that Envoy took in the kind e2e is about this long.
        assert!(STREAMING_PATHS.iter().all(|regex| regex.len() <= 100));
        let paths = regex::RegexSet::new(STREAMING_PATHS).unwrap();
        for path in [
            "/api/v1/namespaces/a/pods/p/exec",
            "/api/v1/namespaces/a/pods/p/attach",
            "/api/v1/namespaces/a/pods/p/portforward",
            "/api/v1/namespaces/a/services/s/proxy/x/y",
            "/api/v1/nodes/n/proxy",
            "/api/v1/watch/namespaces/a/pods",
            "/api/v1/watch/pods",
            "/apis/apps/v1/watch/namespaces/a/deployments/d",
            "/api/v1/proxy/namespaces/a/pods/p/x",
        ] {
            assert!(paths.is_match(path), "{path}");
        }
        for path in [
            "/api/v1/namespaces/a/pods/p",
            "/api/v1/namespaces/a/pods/p/log",
            "/api/v1/namespaces/watch/pods",
            "/apis/apps/v1/namespaces/a/deployments",
        ] {
            assert!(!paths.is_match(path), "{path}");
        }
        let extensions = &host["typed_per_filter_config"]["envoy.filters.http.ext_authz"]["check_settings"]
            ["context_extensions"];
        assert_eq!(extensions, &json!({"session": "s1", "kube": "true"}));
        let authz = &manager["http_filters"][0]["typed_config"];
        assert!(authz.get("with_request_body").is_none());
        assert_eq!(authz["failure_mode_allow"], false);
        // The web listener is as it was.
        let web = session_config("slop", "s1", None);
        let web_manager =
            &web["spec"]["resources"][0]["filter_chains"][0]["filters"][0]["typed_config"];
        assert!(web_manager.get("upgrade_configs").is_none());
    }

    #[test]
    fn a_set_kube_upstream_replaces_the_original_destination_and_keeps_the_checks() {
        let address = "127.0.0.1:7445".parse().unwrap();
        let config = kube_config("slop", "s1", "e1", "CA", 600, Some(address));
        let upstream = &config["spec"]["resources"][1];
        assert_eq!(upstream["type"], "STATIC");
        assert_eq!(upstream["lb_policy"], "ROUND_ROBIN");
        assert_eq!(
            upstream["load_assignment"]["endpoints"][0]["lb_endpoints"][0]["endpoint"]["address"]["socket_address"],
            json!({"address": "127.0.0.1", "port_value": 7445})
        );
        let tls = &upstream["transport_socket"]["typed_config"];
        assert_eq!(tls["sni"], "kubernetes.default.svc");
        assert_eq!(
            tls["common_tls_context"]["validation_context"]["trusted_ca"]["inline_string"],
            "CA"
        );
        assert_eq!(
            config["spec"]["resources"][0]["filter_chains"][0]["filters"][0]["typed_config"]["route_config"]
                ["virtual_hosts"][0]["routes"][4]["route"]["cluster"],
            "slop/sloppod-kube-s1-e1/sloppod-kube-s1-e1-upstream"
        );
    }

    #[test]
    fn the_api_server_is_checked_against_the_cluster_s_ca_and_redirected_on_both_ports() {
        assert_eq!(
            kube_shared_config("cert", "key")["spec"]["resources"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let config = kube_config("slop", "s1", "e1", "CA", 600, None);
        let upstream = &config["spec"]["resources"][1];
        assert_eq!(upstream["name"], "sloppod-kube-s1-e1-upstream");
        assert_eq!(upstream["type"], "ORIGINAL_DST");
        let tls = &upstream["transport_socket"]["typed_config"];
        assert_eq!(tls["sni"], "kubernetes.default.svc");
        assert_eq!(
            tls["common_tls_context"]["validation_context"]["trusted_ca"]["inline_string"],
            "CA"
        );
        assert_eq!(
            tls["common_tls_context"]["tls_params"]["tls_maximum_protocol_version"],
            "TLSv1_3"
        );
        let rule = kube_rule("s1", "e1");
        assert_eq!(rule["toEntities"], json!(["kube-apiserver"]));
        assert_eq!(
            rule["toPorts"][0]["ports"],
            json!([{"port": "443", "protocol": "TCP"}, {"port": "6443", "protocol": "TCP"}])
        );
        assert_eq!(rule["toPorts"][0]["listener"]["name"], "sloppod-kube-s1-e1");
        assert_eq!(
            kube_hosts("10.96.0.1", "cluster.local"),
            vec![
                "kubernetes",
                "kubernetes.default",
                "kubernetes.default.svc",
                "kubernetes.default.svc.cluster.local",
                "10.96.0.1"
            ]
        );
    }
}
