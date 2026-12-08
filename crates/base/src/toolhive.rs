//! ToolHive's MCP servers as a definition source (#405, ADR 2, ADR 7): the runtime watches the operator's `MCPServer`,
//! `MCPRemoteProxy`, `VirtualMCPServer` and `MCPServerEntry` resources in the namespaces it's configured for, and
//! offers each to every user as a server to add. The first three run a proxy that gives its in-cluster URL in
//! `status.url`; an entry is a remote server nobody here runs, at `spec.remoteUrl`.

use std::sync::Arc;

use async_trait::async_trait;
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind};
use kube::runtime::reflector::Store;
use sloppod_contracts::{DefinitionSource, Manifest, OfferedServer, Result, ServerState};

use crate::watches::{self, Operator};

const GROUP: &str = "toolhive.stacklok.dev";
const VERSION: &str = "v1beta1";
/// How a server's reference starts: `toolhive/<kind>/<namespace>/<name>`.
const PREFIX: &str = "toolhive/";

const OPERATOR: Operator = Operator {
    name: "ToolHive operator",
    offers: "ToolHive servers",
};

/// A kind of server resource, with where its URL and availability are.
struct Kind {
    kind: &'static str,
    plural: &'static str,
    /// The phase that makes it available: `Ready` for the kinds that run a proxy; `Valid` for an entry, which has none.
    available: &'static str,
    /// Whether it runs a proxy that gives its URL in `status.url`, rather than declaring a remote one.
    proxied: bool,
}

const KINDS: [Kind; 4] = [
    Kind {
        kind: "MCPServer",
        plural: "mcpservers",
        available: "Ready",
        proxied: true,
    },
    Kind {
        kind: "MCPRemoteProxy",
        plural: "mcpremoteproxies",
        available: "Ready",
        proxied: true,
    },
    Kind {
        kind: "VirtualMCPServer",
        plural: "virtualmcpservers",
        available: "Ready",
        proxied: true,
    },
    Kind {
        kind: "MCPServerEntry",
        plural: "mcpserverentries",
        available: "Valid",
        proxied: false,
    },
];

impl Kind {
    fn resource(&self) -> ApiResource {
        ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk(GROUP, VERSION, self.kind),
            self.plural,
        )
    }

    fn reference(&self, object: &DynamicObject) -> String {
        format!(
            "{PREFIX}{}/{}/{}",
            self.kind,
            object.metadata.namespace.as_deref().unwrap_or_default(),
            object.metadata.name.as_deref().unwrap_or_default()
        )
    }

    fn url(&self, object: &DynamicObject) -> String {
        let at = if self.proxied {
            &object.data["status"]["url"]
        } else {
            &object.data["spec"]["remoteUrl"]
        };
        at.as_str().unwrap_or_default().to_owned()
    }

    fn state(&self, object: &DynamicObject) -> ServerState {
        let url = self.url(object);
        let available =
            !url.is_empty() && object.data["status"]["phase"].as_str() == Some(self.available);
        ServerState { url, available }
    }

    /// An entry's headers that come from Secrets, which the runtime doesn't read: the owner gives the value as a
    /// credential that carries the header. Plaintext headers are the operator's own business.
    fn headers(&self, object: &DynamicObject) -> Vec<String> {
        if self.proxied {
            return Vec::new();
        }
        object.data["spec"]["headerForward"]["addHeadersFromSecret"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| h["headerName"].as_str())
            .map(str::to_owned)
            .collect()
    }

    fn offer(&self, object: &DynamicObject) -> OfferedServer {
        let namespace = object.metadata.namespace.as_deref().unwrap_or_default();
        let name = object.metadata.name.as_deref().unwrap_or_default();
        let ServerState { url, available } = self.state(object);
        OfferedServer {
            reference: self.reference(object),
            name: name.to_owned(),
            kind: self.kind.to_owned(),
            object: format!("{namespace}/{name}"),
            url,
            available,
            headers: self.headers(object),
            description: String::new(),
            unsupported: None,
        }
    }
}

/// The server resources the runtime watches: each kind's, in each namespace it's configured for.
#[derive(Clone)]
pub struct Servers(Vec<Store<DynamicObject>>);

impl Servers {
    /// Watches the operator's servers in `namespaces`.
    pub fn watch(client: &kube::Client, namespaces: &[String]) -> Self {
        let mut stores = Vec::new();
        for kind in &KINDS {
            let resource = kind.resource();
            for namespace in namespaces {
                let api = Api::namespaced_with(client.clone(), namespace, &resource);
                stores.push(watches::watch(api, &resource, kind.kind, &OPERATOR));
            }
        }
        Self(stores)
    }

    /// One store per kind, in `KINDS` order, for tests.
    #[cfg(test)]
    fn of(stores: Vec<Store<DynamicObject>>) -> Self {
        Self(stores)
    }

    /// Each kind with the objects of it that there are. `stores` holds a kind's namespaces together, in `KINDS` order.
    fn objects(&self) -> Vec<(&'static Kind, Arc<DynamicObject>)> {
        let per_kind = self.0.len() / KINDS.len();
        KINDS
            .iter()
            .zip(self.0.chunks(per_kind.max(1)))
            .flat_map(|(kind, stores)| {
                stores
                    .iter()
                    .flat_map(|s| s.state())
                    .map(move |object| (kind, object))
            })
            .collect()
    }
}

/// ToolHive's servers, as a definition source.
pub struct ToolHive(Servers);

impl ToolHive {
    pub fn new(servers: Servers) -> Self {
        Self(servers)
    }
}

#[async_trait]
impl DefinitionSource for ToolHive {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("definitions-toolhive")
    }

    fn owns(&self, reference: &str) -> bool {
        reference.starts_with(PREFIX)
    }

    /// The same for every user: the servers are the deployment's.
    async fn servers(&self) -> Result<Vec<OfferedServer>> {
        Ok(self
            .0
            .objects()
            .into_iter()
            .map(|(kind, object)| kind.offer(&object))
            .collect())
    }

    async fn resolve(&self, reference: &str) -> Result<Option<ServerState>> {
        Ok(self
            .0
            .objects()
            .into_iter()
            .find(|(kind, object)| kind.reference(object) == reference)
            .map(|(kind, object)| kind.state(&object)))
    }
}

#[cfg(test)]
mod tests {
    use kube::runtime::reflector;
    use kube::runtime::watcher::Event;
    use serde_json::{Value, json};

    use super::*;

    fn object(kind: &Kind, namespace: &str, name: &str, rest: Value) -> DynamicObject {
        let mut object: DynamicObject = serde_json::from_value(json!({
            "apiVersion": format!("{GROUP}/{VERSION}"),
            "kind": kind.kind,
            "metadata": {"name": name, "namespace": namespace},
        }))
        .unwrap();
        object.data = rest;
        object
    }

    fn store(kind: &Kind, objects: Vec<DynamicObject>) -> Store<DynamicObject> {
        let mut writer = reflector::store::Writer::new(kind.resource());
        for object in objects {
            writer.apply_watcher_event(&Event::Apply(object));
        }
        writer.as_reader()
    }

    /// A source over one namespace's worth of each kind, in `KINDS` order.
    fn source(per_kind: [Vec<(&str, Value)>; 4]) -> ToolHive {
        ToolHive::new(Servers::of(
            KINDS
                .iter()
                .zip(per_kind)
                .map(|(kind, objects)| {
                    store(
                        kind,
                        objects
                            .into_iter()
                            .map(|(name, rest)| object(kind, "tools", name, rest))
                            .collect(),
                    )
                })
                .collect(),
        ))
    }

    fn proxy(phase: &str, url: &str) -> Value {
        json!({"status": {"phase": phase, "url": url}})
    }

    #[tokio::test]
    async fn a_proxy_is_available_while_ready_at_its_status_url() {
        let toolhive = source([
            vec![
                ("github", proxy("Ready", "http://github.tools.svc:8080/mcp")),
                ("slow", proxy("Pending", "")),
                ("down", proxy("Failed", "http://down.tools.svc:8080/mcp")),
            ],
            vec![("remote", proxy("Ready", "http://remote.tools.svc:8080/mcp"))],
            vec![("all", proxy("Ready", "http://all.tools.svc:4483/mcp"))],
            vec![],
        ]);
        let offered = toolhive.servers().await.unwrap();
        let by_name = |name: &str| offered.iter().find(|s| s.name == name).unwrap();
        assert_eq!(
            by_name("github"),
            &OfferedServer {
                reference: "toolhive/MCPServer/tools/github".into(),
                name: "github".into(),
                kind: "MCPServer".into(),
                object: "tools/github".into(),
                url: "http://github.tools.svc:8080/mcp".into(),
                available: true,
                headers: Vec::new(),
                description: String::new(),
                unsupported: None,
            }
        );
        assert!(!by_name("slow").available);
        assert!(!by_name("down").available);
        assert_eq!(by_name("remote").kind, "MCPRemoteProxy");
        assert_eq!(by_name("all").kind, "VirtualMCPServer");
        assert!(by_name("all").available);
    }

    #[tokio::test]
    async fn an_entry_is_available_while_valid_at_its_remote_url_with_its_secret_headers() {
        let entry = |phase: &str| {
            json!({
                "spec": {
                    "remoteUrl": "https://beta.kubesearch.dev/mcp",
                    "headerForward": {
                        "addPlaintextHeaders": {"x-plain": "1"},
                        "addHeadersFromSecret": [
                            {"headerName": "X-API-Key", "valueSecretRef": {"name": "s", "key": "k"}},
                        ],
                    },
                },
                "status": {"phase": phase},
            })
        };
        let toolhive = source([
            vec![],
            vec![],
            vec![],
            vec![
                ("kubesearch", entry("Valid")),
                ("pending", entry("Pending")),
                ("failed", entry("Failed")),
                ("bare", json!({"spec": {"remoteUrl": "https://x.dev/mcp"}})),
            ],
        ]);
        let offered = toolhive.servers().await.unwrap();
        let by_name = |name: &str| offered.iter().find(|s| s.name == name).unwrap();
        let kubesearch = by_name("kubesearch");
        assert_eq!(kubesearch.url, "https://beta.kubesearch.dev/mcp");
        assert!(kubesearch.available);
        assert_eq!(kubesearch.headers, ["X-API-Key"]);
        assert_eq!(
            kubesearch.reference,
            "toolhive/MCPServerEntry/tools/kubesearch"
        );
        assert!(!by_name("pending").available);
        assert!(!by_name("failed").available);
        // No status yet: ToolHive hasn't looked at it.
        assert!(!by_name("bare").available);
        assert!(by_name("bare").headers.is_empty());
    }

    #[tokio::test]
    async fn a_reference_resolves_to_the_object_s_current_state_until_it_s_gone() {
        let toolhive = source([
            vec![(
                "github",
                proxy("Pending", "http://github.tools.svc:8080/mcp"),
            )],
            vec![],
            vec![],
            vec![],
        ]);
        assert!(toolhive.owns("toolhive/MCPServer/tools/github"));
        assert!(!toolhive.owns("registry/x"));
        assert_eq!(
            toolhive
                .resolve("toolhive/MCPServer/tools/github")
                .await
                .unwrap(),
            Some(ServerState {
                url: "http://github.tools.svc:8080/mcp".into(),
                available: false
            })
        );
        assert_eq!(
            toolhive
                .resolve("toolhive/MCPServer/tools/gone")
                .await
                .unwrap(),
            None
        );
        // The same name under another kind is another server.
        assert_eq!(
            toolhive
                .resolve("toolhive/MCPRemoteProxy/tools/github")
                .await
                .unwrap(),
            None
        );
    }
}
