#!/usr/bin/env bash
# Prints the spike's CiliumEnvoyConfig: a listener like a session's (crates/enforcer), terminating TLS with the spike
# CA's certificate, attaching the session ServiceAccount's token (where the runtime's authorizer would, through
# ext_authz), and re-originating TLS to the API server it was headed for, checked against the cluster's CA.
# Usage: envoy.sh <dir with cert.pem key.pem cluster-ca.crt token> <upgrade types, comma-separated or ""> <idle timeout>
set -euo pipefail
dir=$1 upgrades=$2 idle=$3
jq -n \
  --rawfile cert "$dir/cert.pem" --rawfile key "$dir/key.pem" --rawfile ca "$dir/cluster-ca.crt" \
  --rawfile token "$dir/token" --arg upgrades "$upgrades" --arg idle "$idle" '
{
  apiVersion: "cilium.io/v2",
  kind: "CiliumEnvoyConfig",
  metadata: {
    name: "spike-kube", namespace: "sessions",
    annotations: {"cec.cilium.io/use-original-source-address": "false"}
  },
  spec: {resources: [
    {
      "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.Secret",
      name: "spike-cert",
      tls_certificate: {certificate_chain: {inline_string: $cert}, private_key: {inline_string: $key}}
    },
    {
      "@type": "type.googleapis.com/envoy.config.listener.v3.Listener",
      name: "spike-kube",
      filter_chains: [{
        transport_socket: {
          name: "envoy.transport_sockets.tls",
          typed_config: {
            "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.DownstreamTlsContext",
            common_tls_context: {
              alpn_protocols: ["http/1.1"],
              tls_certificate_sds_secret_configs: [{name: "sessions/spike-kube/spike-cert"}]
            }
          }
        },
        filters: [{
          name: "envoy.filters.network.http_connection_manager",
          typed_config: {
            "@type": "type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager",
            stat_prefix: "spike-kube",
            normalize_path: true,
            merge_slashes: true,
            stream_idle_timeout: $idle,
            request_timeout: "0s",
            upgrade_configs: ($upgrades | split(",") | map(select(. != "") | {upgrade_type: .})),
            route_config: {
              name: "spike-kube",
              virtual_hosts: [{
                name: "all",
                domains: ["*"],
                request_headers_to_add: [{
                  header: {key: "authorization", value: ("Bearer " + ($token | rtrimstr("\n")))},
                  append_action: "OVERWRITE_IF_EXISTS_OR_ADD"
                }],
                routes: [{match: {prefix: "/"}, route: {cluster: "sessions/spike-kube/kube-api", timeout: "0s"}}]
              }]
            },
            http_filters: [{
              name: "envoy.filters.http.router",
              typed_config: {"@type": "type.googleapis.com/envoy.extensions.filters.http.router.v3.Router"}
            }]
          }
        }]
      }]
    },
    {
      "@type": "type.googleapis.com/envoy.config.cluster.v3.Cluster",
      name: "kube-api",
      type: "ORIGINAL_DST",
      lb_policy: "CLUSTER_PROVIDED",
      connect_timeout: "10s",
      typed_extension_protocol_options: {
        "envoy.extensions.upstreams.http.v3.HttpProtocolOptions": {
          "@type": "type.googleapis.com/envoy.extensions.upstreams.http.v3.HttpProtocolOptions",
          explicit_http_config: {http_protocol_options: {}}
        }
      },
      transport_socket: {
        name: "envoy.transport_sockets.tls",
        typed_config: {
          "@type": "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.UpstreamTlsContext",
          sni: "kubernetes.default.svc",
          common_tls_context: {
            validation_context: {
              trusted_ca: {inline_string: $ca},
              match_typed_subject_alt_names: [{san_type: "DNS", matcher: {exact: "kubernetes.default.svc"}}]
            }
          }
        }
      }
    }
  ]}
}'
