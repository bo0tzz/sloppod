//! The definition sources registered (ADR 7): the core lists what they offer, searches the catalogs among them and
//! resolves a server by its reference, and never knows which source it's talking to.

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sloppod_contracts::{DefinitionSource, OfferedServer, ServerState};
use sloppod_protocol::api;

#[derive(Default)]
pub struct Sources(Vec<Arc<dyn DefinitionSource>>);

/// What a source says of a server a definition follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    At(ServerState),
    /// Its source doesn't know it any more, or no source owns it.
    Gone,
    /// Its source couldn't say (a registry that's down): the definition is served where it was last.
    Unknown,
}

/// What a search of the catalogs found.
#[derive(Debug, Default)]
pub struct Found {
    pub servers: Vec<OfferedServer>,
    /// Where the next page starts: each catalog's own cursor, by its place among the sources.
    pub next: Option<String>,
    /// The catalogs searched, and those of them that didn't answer.
    pub catalogs: Vec<String>,
    pub failing: Vec<String>,
}

impl Sources {
    pub fn register(&mut self, source: Arc<dyn DefinitionSource>) {
        self.0.push(source);
    }

    /// The servers every source offers. A source that fails to say is left out, and logged.
    pub async fn offered(&self) -> Vec<OfferedServer> {
        let mut offered = Vec::new();
        for source in &self.0 {
            match source.servers().await {
                Ok(servers) => offered.extend(servers),
                Err(e) => {
                    tracing::warn!(source = %source.manifest().name, error = %e.0, "listing a definition source's servers")
                }
            }
        }
        offered
    }

    /// Searches every catalog for `query`, a page from each, from where `cursor` (a `next` before) left off; `None`
    /// for a cursor that isn't one. A catalog that fails is named in `failing`, and left out of the pages after.
    pub async fn search(&self, query: &str, cursor: Option<&str>) -> Option<Found> {
        let from: Option<BTreeMap<usize, String>> = match cursor {
            None => None,
            Some(cursor) => Some(
                URL_SAFE_NO_PAD
                    .decode(cursor)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())?,
            ),
        };
        let mut found = Found::default();
        let mut next = BTreeMap::new();
        for (index, source) in self.0.iter().enumerate() {
            let Some(catalog) = source.catalog() else {
                continue;
            };
            let at = match &from {
                None => None,
                Some(from) => match from.get(&index) {
                    Some(at) => Some(at.as_str()),
                    // Searched to its end already.
                    None => continue,
                },
            };
            found.catalogs.push(catalog.clone());
            match source.search(query, at).await {
                Ok(page) => {
                    found.servers.extend(page.servers);
                    if let Some(at) = page.next {
                        next.insert(index, at);
                    }
                }
                Err(_) => found.failing.push(catalog),
            }
        }
        if !next.is_empty() {
            let json = serde_json::to_vec(&next).expect("a map of strings serializes");
            found.next = Some(URL_SAFE_NO_PAD.encode(json));
        }
        Some(found)
    }

    /// The offered server a reference names, if a source offers it now.
    pub async fn find(&self, reference: &str) -> Option<OfferedServer> {
        let source = self.0.iter().find(|s| s.owns(reference))?;
        match source.find(reference).await {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(source = %source.manifest().name, error = %e.0, "finding a definition source's server");
                None
            }
        }
    }

    /// Where the server a reference names is now.
    pub async fn resolve(&self, reference: &str) -> Resolved {
        let Some(source) = self.0.iter().find(|s| s.owns(reference)) else {
            return Resolved::Gone;
        };
        match source.resolve(reference).await {
            Ok(Some(state)) => Resolved::At(state),
            Ok(None) => Resolved::Gone,
            Err(e) => {
                tracing::debug!(source = %source.manifest().name, error = %e.0, "resolving a server");
                Resolved::Unknown
            }
        }
    }
}

/// An offered server as the API shows it.
pub fn shown(server: OfferedServer) -> api::OfferedServer {
    let OfferedServer {
        reference,
        name,
        kind,
        object,
        url,
        available,
        headers,
        description,
        unsupported,
    } = server;
    api::OfferedServer {
        reference,
        // A registry's names are namespaced (`io.github.someone/server`): the last part is the server's own.
        grant_as: crate::definitions::suggested_name(name.rsplit('/').next().unwrap_or(&name)),
        name,
        kind,
        object,
        url,
        available,
        headers,
        description,
        unsupported,
    }
}

/// A source whose servers a test sets, under references starting `fake/`.
#[cfg(test)]
#[derive(Default)]
pub struct Fake(std::sync::Mutex<Vec<OfferedServer>>);

#[cfg(test)]
impl Fake {
    /// Offers a server as `fake/<name>`, or changes it: `None` for no address yet.
    pub fn set(&self, name: &str, url: Option<&str>, available: bool, headers: &[&str]) {
        let reference = format!("fake/{name}");
        let mut servers = self.0.lock().unwrap();
        servers.retain(|s| s.reference != reference);
        servers.push(OfferedServer {
            reference,
            name: name.into(),
            kind: "MCPServer".into(),
            object: format!("tools/{name}"),
            url: url.unwrap_or_default().into(),
            available,
            headers: headers.iter().map(|h| (*h).to_owned()).collect(),
            description: String::new(),
            unsupported: None,
        });
    }

    pub fn remove(&self, name: &str) {
        let reference = format!("fake/{name}");
        self.0.lock().unwrap().retain(|s| s.reference != reference);
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl DefinitionSource for Fake {
    fn manifest(&self) -> sloppod_contracts::Manifest {
        sloppod_contracts::Manifest::builtin("fake")
    }
    fn owns(&self, reference: &str) -> bool {
        reference.starts_with("fake/")
    }
    async fn servers(&self) -> sloppod_contracts::Result<Vec<OfferedServer>> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn resolve(&self, reference: &str) -> sloppod_contracts::Result<Option<ServerState>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.reference == reference)
            .map(|s| ServerState {
                url: s.url.clone(),
                available: s.available,
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sloppod_contracts::{Manifest, Result, ServerPage};

    struct Fixed(&'static str);

    #[async_trait]
    impl DefinitionSource for Fixed {
        fn manifest(&self) -> Manifest {
            Manifest::builtin(self.0)
        }
        fn owns(&self, reference: &str) -> bool {
            reference.starts_with(self.0)
        }
        async fn servers(&self) -> Result<Vec<OfferedServer>> {
            Ok(vec![OfferedServer {
                reference: format!("{}/one", self.0),
                name: "one".into(),
                kind: "K".into(),
                object: "ns/one".into(),
                url: "http://one".into(),
                available: true,
                headers: Vec::new(),
                description: String::new(),
                unsupported: None,
            }])
        }
        async fn resolve(&self, reference: &str) -> Result<Option<ServerState>> {
            Ok(
                (reference == format!("{}/one", self.0)).then(|| ServerState {
                    url: "http://one".into(),
                    available: true,
                }),
            )
        }
    }

    #[tokio::test]
    async fn the_core_dispatches_by_reference() {
        let mut sources = Sources::default();
        sources.register(Arc::new(Fixed("a")));
        sources.register(Arc::new(Fixed("b")));
        assert_eq!(sources.offered().await.len(), 2);
        assert!(matches!(sources.resolve("b/one").await, Resolved::At(_)));
        assert_eq!(sources.resolve("b/two").await, Resolved::Gone);
        assert_eq!(sources.resolve("c/one").await, Resolved::Gone);
        // Neither is a catalog.
        let found = sources.search("", None).await.unwrap();
        assert!(found.catalogs.is_empty() && found.servers.is_empty());
    }

    /// A catalog of `n` servers, a page of two at a time, that fails while `down`.
    struct Catalog {
        name: &'static str,
        n: usize,
        down: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl DefinitionSource for Catalog {
        fn manifest(&self) -> Manifest {
            Manifest::builtin(self.name)
        }
        fn owns(&self, reference: &str) -> bool {
            reference.starts_with(self.name)
        }
        async fn servers(&self) -> Result<Vec<OfferedServer>> {
            Ok(Vec::new())
        }
        fn catalog(&self) -> Option<String> {
            Some(self.name.into())
        }
        async fn search(&self, query: &str, cursor: Option<&str>) -> Result<ServerPage> {
            if self.down.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(sloppod_contracts::Error::new("down"));
            }
            let from: usize = cursor.map_or(0, |c| c.parse().unwrap());
            let servers = (from..self.n.min(from + 2))
                .map(|i| OfferedServer {
                    reference: format!("{}/{query}{i}", self.name),
                    name: format!("{query}{i}"),
                    kind: "registry server".into(),
                    object: format!("{query}{i}"),
                    url: "https://x/mcp".into(),
                    available: true,
                    headers: Vec::new(),
                    description: String::new(),
                    unsupported: None,
                })
                .collect();
            let next = (from + 2 < self.n).then(|| (from + 2).to_string());
            Ok(ServerPage { servers, next })
        }
        async fn resolve(&self, _reference: &str) -> Result<Option<ServerState>> {
            Err(sloppod_contracts::Error::new("down"))
        }
    }

    #[tokio::test]
    async fn a_search_pages_through_every_catalog_until_each_is_done() {
        let catalog = |name, n| Catalog {
            name,
            n,
            down: false.into(),
        };
        let mut sources = Sources::default();
        sources.register(Arc::new(Fixed("listed")));
        sources.register(Arc::new(catalog("small", 3)));
        sources.register(Arc::new(catalog("big", 5)));
        let names = |found: &Found| -> Vec<String> {
            found.servers.iter().map(|s| s.reference.clone()).collect()
        };

        let first = sources.search("q", None).await.unwrap();
        assert_eq!(first.catalogs, ["small", "big"]);
        assert_eq!(names(&first), ["small/q0", "small/q1", "big/q0", "big/q1"]);
        let second = sources.search("q", first.next.as_deref()).await.unwrap();
        assert_eq!(names(&second), ["small/q2", "big/q2", "big/q3"]);
        // The small one is done, so only the big one is searched on.
        let third = sources.search("q", second.next.as_deref()).await.unwrap();
        assert_eq!(third.catalogs, ["big"]);
        assert_eq!(names(&third), ["big/q4"]);
        assert_eq!(third.next, None);

        assert!(sources.search("q", Some("not a cursor")).await.is_none());
        // A source that can't say where a server is says it doesn't know, rather than that it's gone.
        assert_eq!(sources.resolve("big/q0").await, Resolved::Unknown);
    }

    #[tokio::test]
    async fn a_catalog_that_fails_is_named_and_the_others_still_searched() {
        let mut sources = Sources::default();
        sources.register(Arc::new(Catalog {
            name: "down",
            n: 5,
            down: true.into(),
        }));
        sources.register(Arc::new(Catalog {
            name: "up",
            n: 1,
            down: false.into(),
        }));
        let found = sources.search("", None).await.unwrap();
        assert_eq!(found.failing, ["down"]);
        assert_eq!(found.servers.len(), 1);
        assert_eq!(found.next, None);
    }
}
