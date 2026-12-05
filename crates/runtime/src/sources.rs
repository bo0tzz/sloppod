//! The definition sources registered (ADR 7): the core lists what they offer and resolves a server by its reference,
//! and never knows which source it's talking to.

use std::sync::Arc;

use sloppod_contracts::{DefinitionSource, OfferedServer, ServerState};
use sloppod_protocol::api;

#[derive(Default)]
pub struct Sources(Vec<Arc<dyn DefinitionSource>>);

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

    /// The offered server a reference names, if a source offers it now.
    pub async fn find(&self, reference: &str) -> Option<OfferedServer> {
        let source = self.0.iter().find(|s| s.owns(reference))?;
        match source.servers().await {
            Ok(servers) => servers.into_iter().find(|s| s.reference == reference),
            Err(e) => {
                tracing::warn!(source = %source.manifest().name, error = %e.0, "listing a definition source's servers");
                None
            }
        }
    }

    /// Where the server a reference names is now; `None` when its source doesn't know it any more, or no source owns it.
    pub async fn resolve(&self, reference: &str) -> Option<ServerState> {
        let source = self.0.iter().find(|s| s.owns(reference))?;
        match source.resolve(reference).await {
            Ok(state) => state,
            Err(e) => {
                tracing::warn!(source = %source.manifest().name, error = %e.0, "resolving a server");
                None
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
    } = server;
    api::OfferedServer {
        reference,
        grant_as: crate::definitions::suggested_name(&name),
        name,
        kind,
        object,
        url,
        available,
        headers,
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
    use sloppod_contracts::{Manifest, Result};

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
        assert!(sources.resolve("b/one").await.is_some());
        assert!(sources.resolve("b/two").await.is_none());
        assert!(sources.resolve("c/one").await.is_none());
    }
}
