//! An MCP Registry API catalog as a definition source (#580, ADR 2, ADR 7): the official registry, a subregistry or a
//! curated list, read through `GET /v0.1/servers` (frozen in October 2025). A catalog is searched rather than listed.
//! It offers each hosted server (its `remotes`), not those that only come as `packages`, which would need running
//! locally. A server is named by its registry, its name and its version, and a definition added from it follows that
//! version, whose remotes a registry doesn't change.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::{StatusCode, Url};
use serde_json::Value;
use sloppod_contracts::{
    DefinitionSource, Error, Manifest, OfferedServer, Result, ServerPage, ServerState,
};

/// How long a registry's answer is kept: its listings change slowly, and every search would otherwise ask again.
const KEEP: Duration = Duration::from_secs(300);
/// How many servers a page asks for.
const PAGE: usize = 20;
/// Where a registry keeps its own word on a server version: whether it's active, deprecated or deleted.
const OFFICIAL: &str = "io.modelcontextprotocol.registry/official";

/// One registry, at its base URL.
pub struct Registry {
    base: Url,
    /// What it's called when searched and in what it offers: its host, and path if it has one.
    name: String,
    /// How its references start: `registry/<its base URL, encoded>/`, then the server's name and version.
    prefix: String,
    http: reqwest::Client,
    kept: Mutex<HashMap<String, (Instant, Option<Value>)>>,
    /// Whether it failed last time it was asked, so a registry that's down is said once rather than on every search.
    failing: AtomicBool,
}

/// What a reference encodes of a name: all but what URLs leave as it is, so a reference reads like its parts.
const KEPT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'.').remove(b'-').remove(b'_').remove(b'~');

fn encode(s: &str) -> String {
    utf8_percent_encode(s, KEPT).to_string()
}

impl Registry {
    /// A registry at `base`, e.g. `https://registry.modelcontextprotocol.io`: the deployment's, so trusted.
    pub fn new(base: &str) -> anyhow::Result<Self> {
        let base = Url::parse(base.trim().trim_end_matches('/'))?;
        anyhow::ensure!(
            matches!(base.scheme(), "http" | "https") && base.host_str().is_some(),
            "an MCP registry is an http(s) URL"
        );
        let name = format!(
            "{}{}",
            base.host_str().unwrap_or_default(),
            base.path().trim_end_matches('/')
        );
        let prefix = format!("registry/{}/", encode(base.as_str()));
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            base,
            name,
            prefix,
            http,
            kept: Mutex::default(),
            failing: AtomicBool::new(false),
        })
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("an http(s) URL has a path")
            .pop_if_empty()
            .extend(segments);
        url
    }

    fn reference(&self, name: &str, version: &str) -> String {
        format!("{}{}/{}", self.prefix, encode(name), encode(version))
    }

    /// The server name and version a reference of this registry's names.
    fn parse(&self, reference: &str) -> Option<(String, String)> {
        let (name, version) = reference.strip_prefix(&self.prefix)?.split_once('/')?;
        let decode = |s: &str| percent_decode_str(s).decode_utf8().ok().map(|s| s.into_owned());
        Some((decode(name)?, decode(version)?))
    }

    /// What the registry answers at `url`, kept for a while; `None` for a `404`.
    async fn get(&self, url: Url) -> Result<Option<Value>> {
        let key = url.to_string();
        if let Some((at, value)) = self.kept.lock().unwrap().get(&key)
            && at.elapsed() < KEEP
        {
            return Ok(value.clone());
        }
        let answer = self.fetch(url).await;
        self.report(&answer);
        let value = answer?;
        let mut kept = self.kept.lock().unwrap();
        kept.retain(|_, (at, _)| at.elapsed() < KEEP);
        kept.insert(key, (Instant::now(), value.clone()));
        Ok(value)
    }

    async fn fetch(&self, url: Url) -> Result<Option<Value>> {
        let response = self
            .http
            .get(url)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| Error::new(format!("{e:#}")))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response
            .error_for_status()
            .map_err(|e| Error::new(e.to_string()))?;
        response
            .json()
            .await
            .map(Some)
            .map_err(|e| Error::new(format!("an answer that isn't the registry API's: {e}")))
    }

    /// Says once that the registry fails, and again once it answers.
    fn report<T>(&self, answer: &Result<T>) {
        match answer {
            Err(e) if !self.failing.swap(true, Ordering::Relaxed) => {
                tracing::warn!(registry = %self.name, error = %e.0, "an MCP registry isn't answering; its servers can't be searched or added until it does");
            }
            Ok(_) if self.failing.swap(false, Ordering::Relaxed) => {
                tracing::info!(registry = %self.name, "an MCP registry answers again");
            }
            _ => {}
        }
    }

    /// A server version from the registry's `{server, _meta}`, as offered; `None` for one that only comes as packages,
    /// or that the registry deleted.
    fn offer(&self, entry: &Value) -> Option<OfferedServer> {
        let server = &entry["server"];
        if entry["_meta"][OFFICIAL]["status"].as_str() == Some("deleted") {
            return None;
        }
        let name = server["name"].as_str()?;
        let version = server["version"].as_str()?;
        let remote = choose(server["remotes"].as_array()?)?;
        Some(OfferedServer {
            reference: self.reference(name, version),
            name: name.to_owned(),
            kind: "registry server".into(),
            object: format!("{name} {version} ({})", self.name),
            url: remote.url,
            // A listing doesn't say whether a server is up.
            available: true,
            headers: remote.headers,
            description: server["description"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            unsupported: remote.unsupported,
        })
    }
}

/// The remote a server is added at.
#[derive(Debug, PartialEq)]
struct Remote {
    url: String,
    headers: Vec<String>,
    unsupported: Option<String>,
}

/// Which of a server's remotes to reach it at: one sloppod can use, rather than one it can't; then one that takes a
/// secret header, since one that takes none may well take only OAuth; then streamable HTTP over SSE. `None` when it
/// has none (it's only `packages`).
fn choose(remotes: &[Value]) -> Option<Remote> {
    remotes
        .iter()
        .filter(|r| matches!(r["type"].as_str(), Some("streamable-http" | "sse")))
        .map(|r| {
            let url = r["url"].as_str().unwrap_or_default().to_owned();
            let headers = r["headers"].as_array().map(Vec::as_slice).unwrap_or_default();
            // Headers the owner gives the value of: those required without a fixed value.
            let needed: Vec<String> = headers
                .iter()
                .filter(|h| h["isRequired"].as_bool() == Some(true) && h["value"].is_null())
                .filter_map(|h| h["name"].as_str().map(str::to_owned))
                .collect();
            let fixed: Vec<&str> = headers
                .iter()
                .filter(|h| h["isRequired"].as_bool() == Some(true) && !h["value"].is_null())
                .filter_map(|h| h["name"].as_str())
                .collect();
            let secret = headers.iter().any(|h| h["isSecret"].as_bool() == Some(true));
            let unsupported = if url.contains('{') {
                Some("its URL takes variables, which sloppod can't fill in yet".to_owned())
            } else if !fixed.is_empty() {
                Some(format!(
                    "it takes {} with a set value, which sloppod can't send yet",
                    fixed.join(" and ")
                ))
            } else if needed.len() > 1 {
                Some(format!(
                    "it takes {}, and sloppod attaches one credential to a server",
                    needed.join(" and ")
                ))
            } else {
                None
            };
            let rank = (
                unsupported.is_some(),
                !secret,
                r["type"].as_str() != Some("streamable-http"),
            );
            (
                rank,
                Remote {
                    url,
                    headers: needed,
                    unsupported,
                },
            )
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, remote)| remote)
}

#[async_trait]
impl DefinitionSource for Registry {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("definitions-registry")
    }

    fn owns(&self, reference: &str) -> bool {
        reference.starts_with(&self.prefix)
    }

    async fn servers(&self) -> Result<Vec<OfferedServer>> {
        Ok(Vec::new())
    }

    fn catalog(&self) -> Option<String> {
        Some(self.name.clone())
    }

    async fn search(&self, query: &str, cursor: Option<&str>) -> Result<ServerPage> {
        let mut url = self.url(&["v0.1", "servers"]);
        {
            let mut pairs = url.query_pairs_mut();
            pairs
                .append_pair("version", "latest")
                .append_pair("limit", &PAGE.to_string());
            let query = query.trim();
            if !query.is_empty() {
                pairs.append_pair("search", query);
            }
            if let Some(cursor) = cursor {
                pairs.append_pair("cursor", cursor);
            }
        }
        let listed = self
            .get(url)
            .await?
            .ok_or_else(|| Error::new("no /v0.1/servers there"))?;
        Ok(ServerPage {
            servers: listed["servers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| self.offer(entry))
                .collect(),
            next: listed["metadata"]["nextCursor"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
        })
    }

    async fn find(&self, reference: &str) -> Result<Option<OfferedServer>> {
        let Some((name, version)) = self.parse(reference) else {
            return Ok(None);
        };
        let entry = self
            .get(self.url(&["v0.1", "servers", &name, "versions", &version]))
            .await?;
        Ok(entry.and_then(|entry| self.offer(&entry)))
    }

    async fn resolve(&self, reference: &str) -> Result<Option<ServerState>> {
        Ok(self.find(reference).await?.map(|server| ServerState {
            url: server.url,
            available: server.unsupported.is_none(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use axum::Json;
    use axum::extract::{Path, Query, State};
    use axum::routing::get;
    use serde_json::json;

    use super::*;

    fn entry(name: &str, version: &str, remotes: Value) -> Value {
        json!({
            "server": {"name": name, "version": version, "description": format!("{name} does things"), "remotes": remotes},
            "_meta": {OFFICIAL: {"status": "active", "isLatest": true}},
        })
    }

    fn catalog() -> Vec<Value> {
        vec![
            entry(
                "com.example/acme",
                "2.0.0",
                json!([{"type": "streamable-http", "url": "https://acme.example/mcp",
                    "headers": [{"name": "X-API-Key", "isRequired": true, "isSecret": true},
                                {"name": "X-Region", "default": "eu"}]}]),
            ),
            entry(
                "com.example/open",
                "1.0.0",
                json!([{"type": "sse", "url": "https://open.example/sse"},
                       {"type": "streamable-http", "url": "https://open.example/mcp"}]),
            ),
            json!({"server": {"name": "com.example/local", "version": "1.0.0",
                "packages": [{"registryType": "npm", "identifier": "local"}]}}),
            entry(
                "com.example/tenant",
                "1.0.0",
                json!([{"type": "streamable-http", "url": "https://{tenant}.example/mcp"}]),
            ),
        ]
    }

    #[derive(Clone, Default)]
    struct Mock {
        asked: Arc<AtomicUsize>,
        down: Arc<AtomicBool>,
    }

    async fn list(
        State(mock): State<Mock>,
        Query(q): Query<HashMap<String, String>>,
    ) -> std::result::Result<Json<Value>, StatusCode> {
        mock.asked.fetch_add(1, Ordering::Relaxed);
        if mock.down.load(Ordering::Relaxed) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        assert_eq!(q.get("version").map(String::as_str), Some("latest"));
        let matching: Vec<Value> = catalog()
            .into_iter()
            .filter(|e| {
                q.get("search")
                    .is_none_or(|s| e["server"]["name"].as_str().unwrap().contains(s.as_str()))
            })
            .collect();
        // Two to a page, whatever the limit, so paging shows.
        let from: usize = q.get("cursor").map_or(0, |c| c.parse().unwrap());
        let page: Vec<Value> = matching.iter().skip(from).take(2).cloned().collect();
        let next = (from + 2 < matching.len()).then(|| (from + 2).to_string());
        Ok(Json(json!({"servers": page, "metadata": {"count": page.len(), "nextCursor": next}})))
    }

    async fn version(
        State(mock): State<Mock>,
        Path((name, version)): Path<(String, String)>,
    ) -> std::result::Result<Json<Value>, StatusCode> {
        mock.asked.fetch_add(1, Ordering::Relaxed);
        catalog()
            .into_iter()
            .find(|e| e["server"]["name"] == name && e["server"]["version"] == version)
            .map(Json)
            .ok_or(StatusCode::NOT_FOUND)
    }

    /// A registry under `/catalog` on loopback, as one with a path in its URL.
    async fn serve() -> (Registry, Mock) {
        let mock = Mock::default();
        let app = axum::Router::new()
            .route("/catalog/v0.1/servers", get(list))
            .route(
                "/catalog/v0.1/servers/{name}/versions/{version}",
                get(version),
            )
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (
            Registry::new(&format!("http://{at}/catalog/")).unwrap(),
            mock,
        )
    }

    #[tokio::test]
    async fn a_search_pages_through_hosted_servers_only() {
        let (registry, _) = serve().await;
        assert!(registry.servers().await.unwrap().is_empty());
        assert!(registry.catalog().unwrap().ends_with("/catalog"));

        let first = registry.search("", None).await.unwrap();
        // The packages-only server on the first page is left out.
        assert_eq!(
            first.servers.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["com.example/acme", "com.example/open"]
        );
        let acme = &first.servers[0];
        assert_eq!(acme.url, "https://acme.example/mcp");
        assert_eq!(acme.headers, ["X-API-Key"]);
        assert_eq!(acme.description, "com.example/acme does things");
        assert!(acme.unsupported.is_none());
        assert!(registry.owns(&acme.reference));
        // Streamable HTTP over SSE.
        assert_eq!(first.servers[1].url, "https://open.example/mcp");
        assert!(first.servers[1].headers.is_empty());

        let second = registry.search("", first.next.as_deref()).await.unwrap();
        assert_eq!(second.servers.len(), 1);
        let tenant = &second.servers[0];
        assert_eq!(tenant.name, "com.example/tenant");
        assert!(tenant.unsupported.as_deref().unwrap().contains("variables"));
        assert_eq!(second.next, None);

        let found = registry.search("open", None).await.unwrap();
        assert_eq!(found.servers.len(), 1);
        assert_eq!(found.servers[0].name, "com.example/open");
    }

    #[tokio::test]
    async fn a_reference_finds_its_version_and_resolves_to_its_remote() {
        let (registry, _) = serve().await;
        let acme = registry.search("acme", None).await.unwrap().servers.remove(0);
        assert_eq!(registry.find(&acme.reference).await.unwrap(), Some(acme.clone()));
        assert_eq!(
            registry.resolve(&acme.reference).await.unwrap(),
            Some(ServerState {
                url: "https://acme.example/mcp".into(),
                available: true
            })
        );
        // Another version, or one that only comes as packages, isn't found.
        let other = registry.reference("com.example/acme", "1.0.0");
        assert_eq!(registry.resolve(&other).await.unwrap(), None);
        assert_eq!(
            registry
                .find(&registry.reference("com.example/local", "1.0.0"))
                .await
                .unwrap(),
            None
        );
        assert!(!registry.owns("registry/elsewhere/x/1"));
        assert_eq!(registry.find("toolhive/MCPServer/a/b").await.unwrap(), None);
    }

    #[tokio::test]
    async fn answers_are_kept_and_a_registry_that_fails_says_so() {
        let (registry, mock) = serve().await;
        registry.search("acme", None).await.unwrap();
        registry.search("acme", None).await.unwrap();
        assert_eq!(mock.asked.load(Ordering::Relaxed), 1);

        mock.down.store(true, Ordering::Relaxed);
        assert!(registry.search("open", None).await.is_err());
        assert!(registry.failing.load(Ordering::Relaxed));
        // What was kept is still answered from.
        assert!(registry.search("acme", None).await.is_ok());
        mock.down.store(false, Ordering::Relaxed);
        registry.search("open", None).await.unwrap();
        assert!(!registry.failing.load(Ordering::Relaxed));
    }

    #[test]
    fn a_remote_that_takes_a_secret_header_is_chosen_over_one_that_may_take_only_oauth() {
        let chosen = choose(&[
            json!({"type": "streamable-http", "url": "https://x/oauth"}),
            json!({"type": "sse", "url": "https://x/sse",
                "headers": [{"name": "Authorization", "isRequired": true, "isSecret": true}]}),
        ])
        .unwrap();
        assert_eq!(chosen.url, "https://x/sse");
        assert_eq!(chosen.headers, ["Authorization"]);

        let two = choose(&[json!({"type": "streamable-http", "url": "https://x/mcp",
            "headers": [{"name": "A", "isRequired": true, "isSecret": true},
                        {"name": "B", "isRequired": true},
                        {"name": "C", "value": "fixed"}]})])
        .unwrap();
        assert_eq!(two.headers, ["A", "B"]);
        assert!(two.unsupported.unwrap().contains("A and B"));
        let fixed = choose(&[json!({"type": "streamable-http", "url": "https://x/mcp",
            "headers": [{"name": "C", "isRequired": true, "value": "fixed"}]})])
        .unwrap();
        assert!(fixed.headers.is_empty());
        assert!(fixed.unsupported.unwrap().contains("set value"));
        assert_eq!(choose(&[json!({"type": "stdio"})]), None);
    }
}
