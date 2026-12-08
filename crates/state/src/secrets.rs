//! The sealers the runtime has (ADR 36); asking for and delivering secrets stays in the runtime.

use std::sync::Arc;

use sloppod_contracts::sealer::Sealer;

/// The sealers the runtime has, by name: the built-ins register here as a plugin's would.
pub struct Sealers(Vec<Arc<dyn Sealer>>);

impl Sealers {
    pub fn builtin() -> Self {
        Self(sloppod_base::sealers::builtin())
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Sealer>> {
        self.0.iter().find(|s| s.manifest().name == name)
    }

    pub fn names(&self) -> Vec<String> {
        self.0.iter().map(|s| s.manifest().name).collect()
    }
}
