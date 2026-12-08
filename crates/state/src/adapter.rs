//! The agents sessions can run (ADR 9), by name; their adapters stay in the runtime.

use std::collections::HashMap;
use std::sync::Arc;

use sloppod_contracts::AgentAdapter;

/// Credentials in the pod are placeholders; the authorizer attaches the real ones (ADR 11).
pub const PLACEHOLDER: &str = "sloppod-placeholder";

/// The agents sessions can run, by name.
#[derive(Default, Clone)]
pub struct Agents {
    by_name: HashMap<String, Arc<dyn AgentAdapter>>,
}

impl Agents {
    pub fn register(&mut self, adapter: Arc<dyn AgentAdapter>) {
        self.by_name.insert(adapter.agent(), adapter);
    }

    pub fn get(&self, agent: &str) -> Option<&Arc<dyn AgentAdapter>> {
        self.by_name.get(agent)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }
}
